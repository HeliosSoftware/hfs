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

/// The snapshot element `id` of `sd`, to adjust its cardinality.
fn element_mut<'a>(sd: &'a mut Value, id: &str) -> &'a mut Value {
    sd["snapshot"]["element"]
        .as_array_mut()
        .expect("snapshot elements")
        .iter_mut()
        .find(|element| element["id"] == id)
        .expect("snapshot element")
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
    element_mut(&mut sd, "Patient.name.given.extension")["min"] = json!(1);
    sd
}

/// `Observation.value[x]:valueString` expanded.
fn string_value_profile() -> Value {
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
    profile(OBSERVATION_PROFILE, "Observation", elements)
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

fn patient_with_names(names: Vec<Value>) -> Value {
    json!({ "resourceType": "Patient", "name": names })
}

/// The errors of a patient with this one `name`, against [`given_profile`].
fn given_errors(name: Value) -> Vec<(ErrorKind, String)> {
    errors(
        &validator(vec![converted(&given_profile())]),
        GIVEN_PROFILE,
        patient_with_names(vec![name]),
    )
}

/// One `required` error at each of `paths`, in order.
fn required(paths: &[&str]) -> Vec<(ErrorKind, String)> {
    paths
        .iter()
        .map(|path| (ErrorKind::Required, path.to_string()))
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
/// present and no sidecar at all, the required extension is still missing. A
/// `null` sidecar is the same as none (#4038).
#[test]
fn a_required_extension_on_a_primitive_needs_its_sidecar() {
    let mut sd = birth_date_profile();
    element_mut(&mut sd, "Patient.birthDate.extension")["min"] = json!(1);
    let schema = converted(&sd);
    let birth_date = &serde_json::to_value(&schema).unwrap()["elements"]["birthDate"];
    assert!(birth_date.get("required").is_none(), "{birth_date}");
    assert_eq!(
        birth_date["elementPart"]["required"],
        json!(["extension"]),
        "{birth_date}"
    );

    let validator = validator(vec![schema]);
    let missing = required(&["Patient._birthDate.extension"]);
    for (patient, expected) in [
        (
            json!({ "resourceType": "Patient", "birthDate": "2000-01-01" }),
            &missing,
        ),
        (
            json!({ "resourceType": "Patient", "birthDate": "2000-01-01", "_birthDate": null }),
            &missing,
        ),
        (
            json!({ "resourceType": "Patient", "birthDate": "2000-01-01",
                    "_birthDate": accuracy_sidecar() }),
            &vec![],
        ),
    ] {
        let found = errors(&validator, PATIENT_PROFILE, patient.clone());
        assert_eq!(&found, expected, "{patient}");
    }
}

#[test]
fn every_required_child_is_reported_on_a_null_sidecar() {
    let mut sd = birth_date_profile();
    element_mut(&mut sd, "Patient.birthDate.id")["min"] = json!(1);
    element_mut(&mut sd, "Patient.birthDate.extension")["min"] = json!(1);
    let found = errors(
        &validator(vec![converted(&sd)]),
        PATIENT_PROFILE,
        json!({ "resourceType": "Patient", "birthDate": "2000-01-01", "_birthDate": null }),
    );
    assert_eq!(
        found,
        required(&["Patient._birthDate.id", "Patient._birthDate.extension"])
    );
}

#[test]
fn a_null_sidecar_on_an_expanded_choice_branch_is_required() {
    let mut sd = string_value_profile();
    element_mut(&mut sd, "Observation.value[x]:valueString.extension")["min"] = json!(1);
    let found = errors(
        &validator(vec![converted(&sd)]),
        OBSERVATION_PROFILE,
        json!({
            "resourceType": "Observation",
            "status": "final",
            "code": { "text": "x" },
            "valueString": "q",
            "_valueString": null
        }),
    );
    assert_eq!(found, required(&["Observation._valueString.extension"]));
}

/// A repeating primitive's required Element child is judged per item (#4038):
/// a value whose sidecar entry is `null`, or that lies past a shorter sidecar,
/// is missing it. With no sidecar at all it is reported once, on `_given`.
#[test]
fn a_required_extension_on_a_repeating_primitive_is_checked_per_item() {
    let schema = serde_json::to_value(converted(&given_profile())).unwrap();
    let given = &schema["elements"]["name"]["elements"]["given"];
    assert_eq!(
        given["elementPart"]["required"],
        json!(["extension"]),
        "{given}"
    );

    let accuracy = accuracy_sidecar;
    let none = "Patient.name.0._given.extension";
    let first = "Patient.name.0._given.0.extension";
    let second = "Patient.name.0._given.1.extension";
    for (name, missing) in [
        (json!({ "given": ["a", "b"] }), vec![none]),
        (
            json!({ "given": ["a", "b"], "_given": [accuracy(), accuracy()] }),
            vec![],
        ),
        (
            json!({ "given": ["a", "b"], "_given": [null, accuracy()] }),
            vec![first],
        ),
        (
            json!({ "given": ["a", "b"], "_given": [accuracy(), null] }),
            vec![second],
        ),
        (
            json!({ "given": ["a", "b"], "_given": [accuracy()] }),
            vec![second],
        ),
        (
            json!({ "given": ["a", "b"], "_given": [null, null] }),
            vec![first, second],
        ),
        // An entry that is there but lacks the extension.
        (
            json!({ "given": ["a", "b"], "_given": [{ "id": "g0" }, accuracy()] }),
            vec![first],
        ),
    ] {
        assert_eq!(given_errors(name.clone()), required(&missing), "{name}");
    }
}

/// A position with neither a value nor a sidecar entry is not an element, so
/// it is not missing a required child. The other positions are still judged.
#[test]
fn a_position_null_in_both_arrays_is_not_missing_a_required_child() {
    for (name, missing) in [
        (
            json!({ "given": [null, "b"], "_given": [null, accuracy_sidecar()] }),
            vec![],
        ),
        (
            json!({ "given": ["a", null], "_given": [accuracy_sidecar()] }),
            vec![],
        ),
        (
            json!({ "given": [null, "b"], "_given": [null, null] }),
            vec!["Patient.name.0._given.1.extension"],
        ),
    ] {
        assert_eq!(given_errors(name.clone()), required(&missing), "{name}");
    }
}

/// A sidecar entry without a value is an element of its own and is judged; a
/// `null` there is nothing.
#[test]
fn a_sidecar_entry_without_a_value_is_judged_only_when_present() {
    let accuracy = accuracy_sidecar;
    for (name, missing) in [
        (
            json!({ "given": ["a"], "_given": [accuracy(), accuracy()] }),
            vec![],
        ),
        (
            json!({ "given": ["a"], "_given": [accuracy(), { "id": "g1" }] }),
            vec!["Patient.name.0._given.1.extension"],
        ),
        (
            json!({ "given": ["a"], "_given": [accuracy(), null] }),
            vec![],
        ),
        (json!({ "_given": [accuracy()] }), vec![]),
        (json!({ "_given": [null] }), vec![]),
    ] {
        assert_eq!(given_errors(name.clone()), required(&missing), "{name}");
    }
}

/// A sidecar that is not an array of entries is reported for its shape and is
/// not judged per item.
#[test]
fn a_misshapen_sidecar_on_a_repeating_primitive_is_not_judged_per_item() {
    let sidecar = "Patient.name.0._given".to_string();
    let extension = "Patient.name.0._given.extension".to_string();
    for (name, expected) in [
        (
            json!({ "given": ["a", "b"], "_given": null }),
            vec![
                (ErrorKind::Required, extension.clone()),
                (ErrorKind::NotArray, sidecar.clone()),
            ],
        ),
        (
            json!({ "given": ["a", "b"], "_given": { "id": "g" } }),
            vec![
                (ErrorKind::NotArray, sidecar.clone()),
                (ErrorKind::Required, extension),
            ],
        ),
        (
            json!({ "given": ["a", "b"], "_given": [] }),
            vec![(ErrorKind::EmptyArray, sidecar)],
        ),
    ] {
        assert_eq!(given_errors(name.clone()), expected, "{name}");
    }
}

#[test]
fn each_name_is_judged_on_its_own_given_sidecar() {
    let found = errors(
        &validator(vec![converted(&given_profile())]),
        GIVEN_PROFILE,
        patient_with_names(vec![
            json!({ "given": ["a", "b"], "_given": [null, accuracy_sidecar()] }),
            json!({ "given": ["c"], "_given": [accuracy_sidecar()] }),
        ]),
    );
    assert_eq!(found, required(&["Patient.name.0._given.0.extension"]));
}

#[test]
fn every_required_child_is_checked_per_item() {
    let mut sd = given_profile();
    element_mut(&mut sd, "Patient.name.given.id")["min"] = json!(1);
    let found = errors(
        &validator(vec![converted(&sd)]),
        GIVEN_PROFILE,
        patient_with_names(vec![json!({
            "given": ["a", "b"],
            "_given": [null, accuracy_sidecar()]
        })]),
    );
    assert_eq!(
        found,
        required(&[
            "Patient.name.0._given.0.id",
            "Patient.name.0._given.0.extension",
            "Patient.name.0._given.1.id",
        ])
    );
}

/// Two layers that both expand the primitive each contribute their Element
/// part to the sidecar: the base profile prohibits `birthDate.id`, the derived
/// profile requires `birthDate.extension`, and both are judged.
#[test]
fn every_layers_element_part_judges_the_sidecar() {
    let mut base = birth_date_profile();
    element_mut(&mut base, "Patient.birthDate.id")["max"] = json!("0");
    let mut derived = birth_date_profile();
    derived["url"] = json!(DERIVED_PROFILE);
    derived["baseDefinition"] = json!(PATIENT_PROFILE);
    element_mut(&mut derived, "Patient.birthDate.extension")["min"] = json!(1);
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
    let profile_schema = converted(&string_value_profile());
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
