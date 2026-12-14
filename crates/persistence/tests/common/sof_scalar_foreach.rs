//! Views whose `forEach` / `forEachOrNull` path crosses a `0..1` element
//! (`Condition.code`, `Patient.contact.name`,
//! `Encounter.hospitalization.dischargeDisposition`), the conformant and
//! non-conformant resources they run over, and the rows they must return.
//!
//! Shared across the SQLite, PostgreSQL, and MongoDB in-DB runner tests so
//! every backend preserves base row semantics on both conformant FHIR data and
//! non-conformant stored shapes (arrays in `0..1` fields, JSON `null` in
//! `0..1`/`0..*` fields, singleton objects in `0..*` arrays under
//! `forEachOrNull`, and nested arrays when write validation is off).

#![allow(dead_code)]

use std::collections::BTreeMap;

use serde_json::{Value, json};

/// One view and its expected rows (order-insensitive).
pub struct Case {
    pub name: &'static str,
    pub view: Value,
    /// Expected rows on SQLite and PostgreSQL (identical to base).
    pub expected: Vec<Value>,
    /// Optional MongoDB-specific expected rows when base MongoDB aggregation
    /// semantics differ from SQL (e.g. `$unwind` natively drops BSON `null`,
    /// and MongoDB dot-navigation flattens arrays differently on non-conformant
    /// shapes). `None` means identical to `expected`.
    pub mongo_expected: Option<Vec<Value>>,
}

impl Case {
    pub fn expected_for_mongo(&self) -> &[Value] {
        self.mongo_expected.as_deref().unwrap_or(&self.expected)
    }
}

/// `rows` with each row's keys sorted and the rows in a canonical order, so
/// the rows a runner returns compare equal to a case's expected rows whatever
/// order either comes in.
pub fn sorted_rows(rows: &[Value]) -> Vec<BTreeMap<String, Value>> {
    let mut sorted: Vec<BTreeMap<String, Value>> = rows
        .iter()
        .map(|row| row.as_object().expect("row").clone().into_iter().collect())
        .collect();
    sorted.sort_by_key(|row| serde_json::to_string(row).unwrap_or_default());
    sorted
}

/// Pairs each resource with its `resourceType`, the form the backends' `create`
/// takes.
fn with_resource_types(resources: impl IntoIterator<Item = Value>) -> Vec<(String, Value)> {
    resources
        .into_iter()
        .map(|resource| {
            let resource_type = resource["resourceType"].as_str().expect("type").to_string();
            (resource_type, resource)
        })
        .collect()
}

/// Resources every main case runs over, as `(resourceType, resource)`.
///
/// Covers both conformant shapes and non-conformant shapes that can be stored
/// when write validation is disabled:
/// - `Condition.code` as an array of 2 (`c-code-array`)
/// - `Condition.code` as JSON `null` (`c-code-null`)
/// - `Condition.code.coding` as JSON `null` (`c-coding-null`)
/// - `Condition.code` as a mixed array containing `null`, a nested array, a
///   valid `coding` array, and an empty `coding` array (`c-code-array-tricky`)
/// - `Patient.contact.name` as an array of 2 (`p-contact-name-array`)
/// - 3-step `Encounter.hospitalization.dischargeDisposition.coding` with
///   conformant objects and array intermediates (`e-conformant`,
///   `e-hosp-array`, `e-disp-array`, `e-missing`).
pub fn resources() -> Vec<(String, Value)> {
    with_resource_types([
        json!({
            "resourceType": "Condition",
            "id": "c-multi",
            "code": {
                "text": "Hypertension",
                "coding": [
                    {"system": "http://snomed.info/sct", "code": "38341003", "display": "HTN"},
                    {"system": "http://hl7.org/fhir/sid/icd-10-cm", "code": "I10", "display": "Essential HTN"}
                ]
            }
        }),
        json!({
            "resourceType": "Condition",
            "id": "c-text-only",
            "code": {"text": "Free text only"}
        }),
        json!({
            "resourceType": "Condition",
            "id": "c-empty-coding",
            "code": {"text": "Empty coding", "coding": []}
        }),
        json!({
            "resourceType": "Condition",
            "id": "c-empty-code",
            "code": {}
        }),
        json!({
            "resourceType": "Condition",
            "id": "c-no-code"
        }),
        // Non-conformant: `Condition.code` stored as an array of 2 (with two
        // codings in the first element and one in the second so `%rowIndex`
        // restart semantics differ from a flattened index).
        json!({
            "resourceType": "Condition",
            "id": "c-code-array",
            "code": [
                {"text": "First", "coding": [
                    {"code": "A1", "display": "Alpha"},
                    {"code": "A2", "display": "AlphaTwo"}
                ]},
                {"text": "Second", "coding": [{"code": "B1", "display": "Beta"}]}
            ]
        }),
        // Non-conformant: `Condition.code` array where a keyless object
        // precedes a keyed object (guards against strict-mode JSONPath
        // aborting on the first object lacking `coding`).
        json!({
            "resourceType": "Condition",
            "id": "c-code-array-keyless-first",
            "code": [
                {"text": "No coding here"},
                {"coding": [{"code": "AFTER", "display": "After Keyless"}]}
            ]
        }),
        // Non-conformant: `Condition.code` stored as JSON `null`.
        json!({
            "resourceType": "Condition",
            "id": "c-code-null",
            "code": null
        }),
        // Non-conformant: `Condition.code.coding` stored as JSON `null`.
        json!({
            "resourceType": "Condition",
            "id": "c-coding-null",
            "code": {
                "text": "Null coding",
                "coding": null
            }
        }),
        // Non-conformant: `Condition.code` array with null, nested array,
        // valid coding array, and empty coding array.
        json!({
            "resourceType": "Condition",
            "id": "c-code-array-tricky",
            "code": [
                null,
                [{"coding": [{"code": "NESTED"}]}],
                {"coding": [{"code": "ARR_OK", "display": "In Array"}]},
                {"coding": []}
            ]
        }),
        json!({
            "resourceType": "Patient",
            "id": "p-contacts",
            "contact": [
                {"name": {"family": "First"}},
                {"relationship": [{"text": "NoName"}]},
                {"name": {"family": "Third"}}
            ]
        }),
        json!({
            "resourceType": "Patient",
            "id": "p-no-contacts"
        }),
        // Non-conformant: `Patient.contact.name` stored as an array of 2.
        json!({
            "resourceType": "Patient",
            "id": "p-contact-name-array",
            "contact": [
                {"name": [{"family": "ArrOne"}, {"family": "ArrTwo"}]}
            ]
        }),
        // 3-step `Encounter.hospitalization.dischargeDisposition.coding`:
        // conformant, array at step 0, array at step 1, and missing.
        json!({
            "resourceType": "Encounter",
            "id": "e-conformant",
            "hospitalization": {
                "dischargeDisposition": {
                    "coding": [{"code": "home"}, {"code": "snf"}]
                }
            }
        }),
        json!({
            "resourceType": "Encounter",
            "id": "e-hosp-array",
            "hospitalization": [
                {"dischargeDisposition": {"coding": [{"code": "hosp-a"}]}},
                {"dischargeDisposition": {"coding": [{"code": "hosp-b"}]}}
            ]
        }),
        json!({
            "resourceType": "Encounter",
            "id": "e-disp-array",
            "hospitalization": {
                "dischargeDisposition": [
                    {"coding": [{"code": "disp-a"}]},
                    {"coding": [{"code": "disp-b"}]}
                ]
            }
        }),
        json!({
            "resourceType": "Encounter",
            "id": "e-hosp-keyless-first",
            "hospitalization": [
                {},
                {"dischargeDisposition": {"coding": [{"code": "hosp-late"}]}}
            ]
        }),
        json!({
            "resourceType": "Encounter",
            "id": "e-disp-keyless-first",
            "hospitalization": {
                "dischargeDisposition": [
                    {},
                    {"coding": [{"code": "disp-late"}]}
                ]
            }
        }),
        json!({
            "resourceType": "Encounter",
            "id": "e-missing"
        }),
        // Choice-type `Observation.value.ofType(CodeableConcept).coding`:
        // conformant, multi-element array (tests `%rowIndex` restart), and
        // array with a keyless object before a keyed object.
        json!({
            "resourceType": "Observation",
            "id": "o-valuecc-conformant",
            "status": "final",
            "valueCodeableConcept": {
                "coding": [{"code": "V1"}]
            }
        }),
        json!({
            "resourceType": "Observation",
            "id": "o-valuecc-array",
            "status": "final",
            "valueCodeableConcept": [
                {"coding": [{"code": "VA1"}, {"code": "VA2"}]},
                {"coding": [{"code": "VB1"}]}
            ]
        }),
        json!({
            "resourceType": "Observation",
            "id": "o-valuecc-keyless-first",
            "status": "final",
            "valueCodeableConcept": [
                {},
                {"coding": [{"code": "V_AFTER"}]}
            ]
        }),
    ])
}

/// Separate resource set containing non-conformant object-valued `coding`
/// (`"coding": {"code": "OBJ1"}` inside both conformant object `code` and
/// array `code`). Tested in its own tenant with `forEachOrNull: code.coding`
/// across SQLite, PostgreSQL, and MongoDB — guarding against SQLite's
/// unguarded two-argument `json_each` regression ("malformed JSON") — and with
/// `forEach: code.coding` on PostgreSQL and MongoDB.
pub fn object_coding_resources() -> Vec<(String, Value)> {
    with_resource_types([
        json!({
            "resourceType": "Condition",
            "id": "c-coding-object",
            "code": {
                "text": "Obj coding",
                "coding": {"code": "OBJ1", "display": "Single Object"}
            }
        }),
        json!({
            "resourceType": "Condition",
            "id": "c-code-array-coding-object",
            "code": [
                {"coding": {"code": "ARR_OBJ", "display": "In Array"}}
            ]
        }),
        json!({
            "resourceType": "Condition",
            "id": "c-obj-missing"
        }),
    ])
}

pub fn object_coding_for_each_or_null_case() -> Case {
    Case {
        name: "forEachOrNull code.coding with object coding",
        view: view(
            "Condition",
            json!({"forEachOrNull": "code.coding", "column": [{"name": "coding_code", "path": "code"}]}),
        ),
        expected: vec![
            json!({"id": "c-coding-object", "coding_code": "OBJ1"}),
            json!({"id": "c-code-array-coding-object", "coding_code": "ARR_OBJ"}),
            json!({"id": "c-obj-missing", "coding_code": null}),
        ],
        mongo_expected: None,
    }
}

pub fn object_coding_for_each_case() -> Case {
    Case {
        name: "forEach code.coding with object coding",
        view: view(
            "Condition",
            json!({"forEach": "code.coding", "column": [{"name": "coding_code", "path": "code"}]}),
        ),
        expected: vec![
            json!({"id": "c-coding-object", "coding_code": "OBJ1"}),
            json!({"id": "c-code-array-coding-object", "coding_code": "ARR_OBJ"}),
        ],
        mongo_expected: None,
    }
}

/// A view over `resource` that selects `id` and then `select`.
fn view(resource: &str, select: Value) -> Value {
    json!({
        "resourceType": "ViewDefinition",
        "resource": resource,
        "status": "active",
        "select": [{"column": [{"name": "id", "path": "id"}]}, select]
    })
}

/// The views, each with the rows it returns over [`resources`].
pub fn cases() -> Vec<Case> {
    vec![
        Case {
            name: "forEach code.coding",
            view: json!({
                "resourceType": "ViewDefinition",
                "resource": "Condition",
                "status": "active",
                "select": [
                    {"column": [{"name": "id", "path": "id"}, {"name": "code_text", "path": "code.text"}]},
                    {"forEach": "code.coding", "column": [
                        {"name": "coding_code", "path": "code"},
                        {"name": "coding_display", "path": "display"}
                    ]}
                ]
            }),
            expected: vec![
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "38341003", "coding_display": "HTN"}),
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "I10", "coding_display": "Essential HTN"}),
                json!({"id": "c-code-array", "code_text": null, "coding_code": "A1", "coding_display": "Alpha"}),
                json!({"id": "c-code-array", "code_text": null, "coding_code": "A2", "coding_display": "AlphaTwo"}),
                json!({"id": "c-code-array", "code_text": null, "coding_code": "B1", "coding_display": "Beta"}),
                json!({"id": "c-code-array-keyless-first", "code_text": null, "coding_code": "AFTER", "coding_display": "After Keyless"}),
                json!({"id": "c-coding-null", "code_text": "Null coding", "coding_code": null, "coding_display": null}),
                json!({"id": "c-code-array-tricky", "code_text": null, "coding_code": "ARR_OK", "coding_display": "In Array"}),
            ],
            mongo_expected: Some(vec![
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "38341003", "coding_display": "HTN"}),
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "I10", "coding_display": "Essential HTN"}),
                json!({"id": "c-code-array", "code_text": "First", "coding_code": "A1", "coding_display": "Alpha"}),
                json!({"id": "c-code-array", "code_text": "First", "coding_code": "A2", "coding_display": "AlphaTwo"}),
                json!({"id": "c-code-array", "code_text": "First", "coding_code": "B1", "coding_display": "Beta"}),
                json!({"id": "c-code-array-keyless-first", "code_text": "No coding here", "coding_code": "AFTER", "coding_display": "After Keyless"}),
                json!({"id": "c-code-array-tricky", "code_text": null, "coding_code": "ARR_OK", "coding_display": "In Array"}),
            ]),
        },
        // `%rowIndex` inside a multi-step `forEach` must restart for each
        // intermediate element (`(A1, 0), (A2, 1), (B1, 0)`), not number the
        // flattened collection (`0, 1, 2`).
        Case {
            name: "forEach code.coding with %rowIndex",
            view: view(
                "Condition",
                json!({"forEach": "code.coding", "column": [
                    {"name": "coding_code", "path": "code"},
                    {"name": "idx", "path": "%rowIndex"}
                ]}),
            ),
            expected: vec![
                json!({"id": "c-multi", "coding_code": "38341003", "idx": 0}),
                json!({"id": "c-multi", "coding_code": "I10", "idx": 1}),
                json!({"id": "c-code-array", "coding_code": "A1", "idx": 0}),
                json!({"id": "c-code-array", "coding_code": "A2", "idx": 1}),
                json!({"id": "c-code-array", "coding_code": "B1", "idx": 0}),
                json!({"id": "c-code-array-keyless-first", "coding_code": "AFTER", "idx": 0}),
                json!({"id": "c-coding-null", "coding_code": null, "idx": 0}),
                json!({"id": "c-code-array-tricky", "coding_code": "ARR_OK", "idx": 0}),
            ],
            mongo_expected: Some(vec![
                json!({"id": "c-multi", "coding_code": "38341003", "idx": 0}),
                json!({"id": "c-multi", "coding_code": "I10", "idx": 1}),
                json!({"id": "c-code-array", "coding_code": "A1", "idx": 0}),
                json!({"id": "c-code-array", "coding_code": "A2", "idx": 1}),
                json!({"id": "c-code-array", "coding_code": "B1", "idx": 0}),
                json!({"id": "c-code-array-keyless-first", "coding_code": "AFTER", "idx": 0}),
                json!({"id": "c-code-array-tricky", "coding_code": "ARR_OK", "idx": 0}),
            ]),
        },
        Case {
            name: "nested forEach code -> coding",
            view: view(
                "Condition",
                json!({"forEach": "code", "column": [{"name": "code_text", "path": "text"}],
                    "select": [{"forEach": "coding", "column": [{"name": "coding_code", "path": "code"}]}]}),
            ),
            expected: vec![
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "38341003"}),
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "I10"}),
                json!({"id": "c-code-array", "code_text": "First", "coding_code": "A1"}),
                json!({"id": "c-code-array", "code_text": "First", "coding_code": "A2"}),
                json!({"id": "c-code-array", "code_text": "Second", "coding_code": "B1"}),
                json!({"id": "c-code-array-keyless-first", "code_text": null, "coding_code": "AFTER"}),
                json!({"id": "c-coding-null", "code_text": "Null coding", "coding_code": null}),
                json!({"id": "c-code-array-tricky", "code_text": null, "coding_code": "ARR_OK"}),
            ],
            mongo_expected: Some(vec![
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "38341003"}),
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "I10"}),
                json!({"id": "c-code-array", "code_text": "First", "coding_code": "A1"}),
                json!({"id": "c-code-array", "code_text": "First", "coding_code": "A2"}),
                json!({"id": "c-code-array", "code_text": "Second", "coding_code": "B1"}),
                json!({"id": "c-code-array-keyless-first", "code_text": null, "coding_code": "AFTER"}),
                json!({"id": "c-code-array-tricky", "code_text": null, "coding_code": "ARR_OK"}),
            ]),
        },
        Case {
            name: "forEachOrNull code.coding",
            view: view(
                "Condition",
                json!({"forEachOrNull": "code.coding", "column": [{"name": "coding_code", "path": "code"}]}),
            ),
            expected: vec![
                json!({"id": "c-multi", "coding_code": "38341003"}),
                json!({"id": "c-multi", "coding_code": "I10"}),
                json!({"id": "c-text-only", "coding_code": null}),
                json!({"id": "c-empty-coding", "coding_code": null}),
                json!({"id": "c-empty-code", "coding_code": null}),
                json!({"id": "c-no-code", "coding_code": null}),
                json!({"id": "c-code-array", "coding_code": "A1"}),
                json!({"id": "c-code-array", "coding_code": "A2"}),
                json!({"id": "c-code-array", "coding_code": "B1"}),
                json!({"id": "c-code-array-keyless-first", "coding_code": "AFTER"}),
                json!({"id": "c-code-null", "coding_code": null}),
                json!({"id": "c-coding-null", "coding_code": null}),
                json!({"id": "c-code-array-tricky", "coding_code": "ARR_OK"}),
            ],
            mongo_expected: None,
        },
        // An empty `code`, JSON `null` `code`, and array-of-2 `code` all keep
        // base lateral-unnest semantics on SQL backends.
        Case {
            name: "standalone forEach code",
            view: view(
                "Condition",
                json!({"forEach": "code", "column": [
                    {"name": "code_text", "path": "text"},
                    {"name": "idx", "path": "%rowIndex"}
                ]}),
            ),
            expected: vec![
                json!({"id": "c-multi", "code_text": "Hypertension", "idx": 0}),
                json!({"id": "c-text-only", "code_text": "Free text only", "idx": 0}),
                json!({"id": "c-empty-coding", "code_text": "Empty coding", "idx": 0}),
                json!({"id": "c-empty-code", "code_text": null, "idx": 0}),
                json!({"id": "c-code-array", "code_text": "First", "idx": 0}),
                json!({"id": "c-code-array", "code_text": "Second", "idx": 1}),
                json!({"id": "c-code-array-keyless-first", "code_text": "No coding here", "idx": 0}),
                json!({"id": "c-code-array-keyless-first", "code_text": null, "idx": 1}),
                json!({"id": "c-code-null", "code_text": null, "idx": 0}),
                json!({"id": "c-coding-null", "code_text": "Null coding", "idx": 0}),
                json!({"id": "c-code-array-tricky", "code_text": null, "idx": 0}),
                json!({"id": "c-code-array-tricky", "code_text": null, "idx": 1}),
                json!({"id": "c-code-array-tricky", "code_text": null, "idx": 2}),
                json!({"id": "c-code-array-tricky", "code_text": null, "idx": 3}),
            ],
            mongo_expected: Some(vec![
                json!({"id": "c-multi", "code_text": "Hypertension", "idx": 0}),
                json!({"id": "c-text-only", "code_text": "Free text only", "idx": 0}),
                json!({"id": "c-empty-coding", "code_text": "Empty coding", "idx": 0}),
                json!({"id": "c-empty-code", "code_text": null, "idx": 0}),
                json!({"id": "c-code-array", "code_text": "First", "idx": 0}),
                json!({"id": "c-code-array", "code_text": "Second", "idx": 1}),
                json!({"id": "c-code-array-keyless-first", "code_text": "No coding here", "idx": 0}),
                json!({"id": "c-code-array-keyless-first", "code_text": null, "idx": 1}),
                json!({"id": "c-coding-null", "code_text": "Null coding", "idx": 0}),
                json!({"id": "c-code-array-tricky", "code_text": null, "idx": 0}),
                json!({"id": "c-code-array-tricky", "code_text": null, "idx": 1}),
                json!({"id": "c-code-array-tricky", "code_text": null, "idx": 2}),
                json!({"id": "c-code-array-tricky", "code_text": null, "idx": 3}),
            ]),
        },
        Case {
            name: "standalone forEachOrNull code",
            view: view(
                "Condition",
                json!({"forEachOrNull": "code", "column": [{"name": "code_text", "path": "text"}]}),
            ),
            expected: vec![
                json!({"id": "c-multi", "code_text": "Hypertension"}),
                json!({"id": "c-text-only", "code_text": "Free text only"}),
                json!({"id": "c-empty-coding", "code_text": "Empty coding"}),
                json!({"id": "c-empty-code", "code_text": null}),
                json!({"id": "c-no-code", "code_text": null}),
                json!({"id": "c-code-array", "code_text": "First"}),
                json!({"id": "c-code-array", "code_text": "Second"}),
                json!({"id": "c-code-array-keyless-first", "code_text": "No coding here"}),
                json!({"id": "c-code-array-keyless-first", "code_text": null}),
                json!({"id": "c-code-null", "code_text": null}),
                json!({"id": "c-coding-null", "code_text": "Null coding"}),
                json!({"id": "c-code-array-tricky", "code_text": null}),
                json!({"id": "c-code-array-tricky", "code_text": null}),
                json!({"id": "c-code-array-tricky", "code_text": null}),
                json!({"id": "c-code-array-tricky", "code_text": null}),
            ],
            mongo_expected: None,
        },
        Case {
            name: "forEach code -> forEachOrNull coding",
            view: view(
                "Condition",
                json!({"forEach": "code", "column": [{"name": "code_text", "path": "text"}],
                    "select": [{"forEachOrNull": "coding", "column": [{"name": "coding_code", "path": "code"}]}]}),
            ),
            expected: vec![
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "38341003"}),
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "I10"}),
                json!({"id": "c-text-only", "code_text": "Free text only", "coding_code": null}),
                json!({"id": "c-empty-coding", "code_text": "Empty coding", "coding_code": null}),
                json!({"id": "c-empty-code", "code_text": null, "coding_code": null}),
                json!({"id": "c-code-array", "code_text": "First", "coding_code": "A1"}),
                json!({"id": "c-code-array", "code_text": "First", "coding_code": "A2"}),
                json!({"id": "c-code-array", "code_text": "Second", "coding_code": "B1"}),
                json!({"id": "c-code-array-keyless-first", "code_text": "No coding here", "coding_code": null}),
                json!({"id": "c-code-array-keyless-first", "code_text": null, "coding_code": "AFTER"}),
                json!({"id": "c-code-null", "code_text": null, "coding_code": null}),
                json!({"id": "c-coding-null", "code_text": "Null coding", "coding_code": null}),
                json!({"id": "c-code-array-tricky", "code_text": null, "coding_code": null}),
                json!({"id": "c-code-array-tricky", "code_text": null, "coding_code": null}),
                json!({"id": "c-code-array-tricky", "code_text": null, "coding_code": "ARR_OK"}),
                json!({"id": "c-code-array-tricky", "code_text": null, "coding_code": null}),
            ],
            mongo_expected: Some(vec![
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "38341003"}),
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "I10"}),
                json!({"id": "c-text-only", "code_text": "Free text only", "coding_code": null}),
                json!({"id": "c-empty-coding", "code_text": "Empty coding", "coding_code": null}),
                json!({"id": "c-empty-code", "code_text": null, "coding_code": null}),
                json!({"id": "c-code-array", "code_text": "First", "coding_code": "A1"}),
                json!({"id": "c-code-array", "code_text": "First", "coding_code": "A2"}),
                json!({"id": "c-code-array", "code_text": "Second", "coding_code": "B1"}),
                json!({"id": "c-code-array-keyless-first", "code_text": "No coding here", "coding_code": null}),
                json!({"id": "c-code-array-keyless-first", "code_text": null, "coding_code": "AFTER"}),
                json!({"id": "c-coding-null", "code_text": "Null coding", "coding_code": null}),
                json!({"id": "c-code-array-tricky", "code_text": null, "coding_code": null}),
                json!({"id": "c-code-array-tricky", "code_text": null, "coding_code": null}),
                json!({"id": "c-code-array-tricky", "code_text": null, "coding_code": "ARR_OK"}),
                json!({"id": "c-code-array-tricky", "code_text": null, "coding_code": null}),
            ]),
        },
        Case {
            name: "forEachOrNull code -> forEach coding",
            view: view(
                "Condition",
                json!({"forEachOrNull": "code", "column": [{"name": "code_text", "path": "text"}],
                    "select": [{"forEach": "coding", "column": [{"name": "coding_code", "path": "code"}]}]}),
            ),
            expected: vec![
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "38341003"}),
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "I10"}),
                json!({"id": "c-no-code", "code_text": null, "coding_code": null}),
                json!({"id": "c-code-array", "code_text": "First", "coding_code": "A1"}),
                json!({"id": "c-code-array", "code_text": "First", "coding_code": "A2"}),
                json!({"id": "c-code-array", "code_text": "Second", "coding_code": "B1"}),
                json!({"id": "c-code-array-keyless-first", "code_text": null, "coding_code": "AFTER"}),
                json!({"id": "c-coding-null", "code_text": "Null coding", "coding_code": null}),
                json!({"id": "c-code-array-tricky", "code_text": null, "coding_code": "ARR_OK"}),
            ],
            mongo_expected: Some(vec![
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "38341003"}),
                json!({"id": "c-multi", "code_text": "Hypertension", "coding_code": "I10"}),
                json!({"id": "c-no-code", "code_text": null, "coding_code": null}),
                json!({"id": "c-code-array", "code_text": "First", "coding_code": "A1"}),
                json!({"id": "c-code-array", "code_text": "First", "coding_code": "A2"}),
                json!({"id": "c-code-array", "code_text": "Second", "coding_code": "B1"}),
                json!({"id": "c-code-array-keyless-first", "code_text": null, "coding_code": "AFTER"}),
                json!({"id": "c-code-null", "code_text": null, "coding_code": null}),
                json!({"id": "c-code-array-tricky", "code_text": null, "coding_code": "ARR_OK"}),
                json!({"id": "c-code-array-tricky", "code_text": null, "coding_code": null}),
            ]),
        },
        // A `0..1` step after a repeating one: `contact` repeats, `name` does
        // not, and an array stored in `contact.name` still yields both rows.
        Case {
            name: "forEach contact.name",
            view: view(
                "Patient",
                json!({"forEach": "contact.name", "column": [{"name": "family", "path": "family"}]}),
            ),
            expected: vec![
                json!({"id": "p-contacts", "family": "First"}),
                json!({"id": "p-contacts", "family": "Third"}),
                json!({"id": "p-contact-name-array", "family": "ArrOne"}),
                json!({"id": "p-contact-name-array", "family": "ArrTwo"}),
            ],
            mongo_expected: None,
        },
        Case {
            name: "forEachOrNull contact -> forEach name",
            view: view(
                "Patient",
                json!({"forEachOrNull": "contact",
                    "select": [{"forEach": "name", "column": [{"name": "family", "path": "family"}]}]}),
            ),
            expected: vec![
                json!({"id": "p-contacts", "family": "First"}),
                json!({"id": "p-contacts", "family": "Third"}),
                json!({"id": "p-no-contacts", "family": null}),
                json!({"id": "p-contact-name-array", "family": "ArrOne"}),
                json!({"id": "p-contact-name-array", "family": "ArrTwo"}),
            ],
            mongo_expected: None,
        },
        // Multi-step scalar prefix (`hospitalization.dischargeDisposition`)
        // before `coding`: conformant objects and array intermediates at either
        // intermediate step all match base rows.
        Case {
            name: "forEach hospitalization.dischargeDisposition.coding",
            view: view(
                "Encounter",
                json!({"forEach": "hospitalization.dischargeDisposition.coding",
                    "column": [{"name": "code", "path": "code"}]}),
            ),
            expected: vec![
                json!({"id": "e-conformant", "code": "home"}),
                json!({"id": "e-conformant", "code": "snf"}),
                json!({"id": "e-hosp-array", "code": "hosp-a"}),
                json!({"id": "e-hosp-array", "code": "hosp-b"}),
                json!({"id": "e-disp-array", "code": "disp-a"}),
                json!({"id": "e-disp-array", "code": "disp-b"}),
                json!({"id": "e-hosp-keyless-first", "code": "hosp-late"}),
                json!({"id": "e-disp-keyless-first", "code": "disp-late"}),
            ],
            mongo_expected: None,
        },
        Case {
            name: "forEachOrNull hospitalization.dischargeDisposition.coding",
            view: view(
                "Encounter",
                json!({"forEachOrNull": "hospitalization.dischargeDisposition.coding",
                    "column": [{"name": "code", "path": "code"}]}),
            ),
            expected: vec![
                json!({"id": "e-conformant", "code": "home"}),
                json!({"id": "e-conformant", "code": "snf"}),
                json!({"id": "e-hosp-array", "code": "hosp-a"}),
                json!({"id": "e-hosp-array", "code": "hosp-b"}),
                json!({"id": "e-disp-array", "code": "disp-a"}),
                json!({"id": "e-disp-array", "code": "disp-b"}),
                json!({"id": "e-hosp-keyless-first", "code": "hosp-late"}),
                json!({"id": "e-disp-keyless-first", "code": "disp-late"}),
                json!({"id": "e-missing", "code": null}),
            ],
            mongo_expected: None,
        },
        // Choice-type `ofType(CodeableConcept).coding` fuses on PostgreSQL;
        // keyless objects before keyed objects and `%rowIndex` restarts must
        // preserve base rows across all backends.
        Case {
            name: "forEach value.ofType(CodeableConcept).coding",
            view: view(
                "Observation",
                json!({"forEach": "value.ofType(CodeableConcept).coding",
                    "column": [{"name": "code", "path": "code"}]}),
            ),
            expected: vec![
                json!({"id": "o-valuecc-conformant", "code": "V1"}),
                json!({"id": "o-valuecc-array", "code": "VA1"}),
                json!({"id": "o-valuecc-array", "code": "VA2"}),
                json!({"id": "o-valuecc-array", "code": "VB1"}),
                json!({"id": "o-valuecc-keyless-first", "code": "V_AFTER"}),
            ],
            mongo_expected: None,
        },
        Case {
            name: "forEach value.ofType(CodeableConcept).coding with %rowIndex",
            view: view(
                "Observation",
                json!({"forEach": "value.ofType(CodeableConcept).coding",
                "column": [
                    {"name": "code", "path": "code"},
                    {"name": "idx", "path": "%rowIndex"}
                ]}),
            ),
            expected: vec![
                json!({"id": "o-valuecc-conformant", "code": "V1", "idx": 0}),
                json!({"id": "o-valuecc-array", "code": "VA1", "idx": 0}),
                json!({"id": "o-valuecc-array", "code": "VA2", "idx": 1}),
                json!({"id": "o-valuecc-array", "code": "VB1", "idx": 0}),
                json!({"id": "o-valuecc-keyless-first", "code": "V_AFTER", "idx": 0}),
            ],
            mongo_expected: None,
        },
    ]
}
