//! Integration tests for `Reference.resolve()` in SQL-on-FHIR ViewDefinitions.
//!
//! These tests pin the behaviour of bundle-level reference resolution: a
//! `ViewDefinition` processing one resource type (e.g. `Encounter`) can follow a
//! `Reference` (`subject.resolve()`) to a *different* resource that lives
//! elsewhere in the same input bundle (e.g. a `Patient`).
//!
//! Background: previously `resolve()` only saw the single resource being
//! processed plus its `contained` children, so `Encounter.subject.resolve()`
//! against a sibling `Patient` returned a typed stub with no fields (null
//! columns). SOF now exposes the whole bundle as the resolution scope, so
//! cross-resource resolution works. See `build_resolution_scope` in
//! `crates/sof/src/lib.rs` and `EvaluationContext::set_resolution_scope`.

use helios_sof::{ContentType, SofBundle, SofViewDefinition, run_view_definition};

fn create_test_bundle(
    resources: &[serde_json::Value],
) -> Result<SofBundle, Box<dyn std::error::Error>> {
    let mut bundle_json = serde_json::json!({
        "resourceType": "Bundle",
        "id": "test-bundle",
        "type": "collection",
        "entry": []
    });

    if let Some(entry_array) = bundle_json["entry"].as_array_mut() {
        for resource in resources {
            entry_array.push(serde_json::json!({ "resource": resource }));
        }
    }

    let bundle: helios_fhir::r4::Bundle = serde_json::from_value(bundle_json)?;
    Ok(SofBundle::R4(bundle))
}

fn parse_view_definition(
    view_json: &serde_json::Value,
) -> Result<SofViewDefinition, Box<dyn std::error::Error>> {
    let mut view_def = view_json.clone();
    if let Some(obj) = view_def.as_object_mut() {
        obj.insert(
            "resourceType".to_string(),
            serde_json::Value::String("ViewDefinition".to_string()),
        );
        obj.insert(
            "status".to_string(),
            serde_json::Value::String("active".to_string()),
        );
    }

    let view_definition: helios_fhir::r4::ViewDefinition = serde_json::from_value(view_def)?;
    Ok(SofViewDefinition::R4(view_definition))
}

fn run(view: &serde_json::Value, bundle: SofBundle) -> Vec<serde_json::Value> {
    let view_definition = parse_view_definition(view).expect("Failed to parse ViewDefinition");
    let result = run_view_definition(view_definition, bundle, ContentType::Json)
        .expect("Failed to run ViewDefinition");
    serde_json::from_slice(&result).expect("Failed to parse result as JSON")
}

/// `Encounter.subject.resolve()` should reach a `Patient` that is a *separate*
/// resource elsewhere in the bundle. This is the core gap the fix addresses.
#[test]
fn resolve_basic_cross_resource() {
    let bundle = create_test_bundle(&[
        serde_json::json!({
            "resourceType": "Patient",
            "id": "pat-1",
            "name": [{ "family": "Sibling", "given": ["Bundle"] }]
        }),
        serde_json::json!({
            "resourceType": "Encounter",
            "id": "enc-1",
            "status": "finished",
            "subject": { "reference": "Patient/pat-1" }
        }),
    ])
    .expect("bundle");

    let view = serde_json::json!({
        "resource": "Encounter",
        "select": [
            { "column": [{ "name": "encounter_id", "path": "id" }] },
            {
                "forEach": "subject.resolve()",
                "column": [
                    { "name": "patient_id", "path": "id" },
                    { "name": "patient_family", "path": "name.family" }
                ]
            }
        ]
    });

    let rows = run(&view, bundle);
    assert_eq!(rows.len(), 1, "expected one row, got {rows:#?}");
    assert_eq!(rows[0]["encounter_id"], serde_json::json!("enc-1"));
    assert_eq!(
        rows[0]["patient_id"],
        serde_json::json!("pat-1"),
        "subject.resolve() must dereference the sibling Patient, not a stub"
    );
    assert_eq!(rows[0]["patient_family"], serde_json::json!("Sibling"));
}

/// A reference that points at a resource not present in the bundle must not
/// error or hang; the resolved-resource columns are simply null.
#[test]
fn resolve_missing_ref_yields_nulls() {
    let bundle = create_test_bundle(&[serde_json::json!({
        "resourceType": "Encounter",
        "id": "enc-1",
        "status": "finished",
        "subject": { "reference": "Patient/does-not-exist" }
    })])
    .expect("bundle");

    let view = serde_json::json!({
        "resource": "Encounter",
        "select": [
            { "column": [{ "name": "encounter_id", "path": "id" }] },
            {
                "forEach": "subject.resolve()",
                "column": [{ "name": "patient_family", "path": "name.family" }]
            }
        ]
    });

    let rows = run(&view, bundle);
    // A typed stub is produced for the unresolved Type/id reference, so the
    // forEach still yields one row, but the target field is null.
    assert_eq!(rows.len(), 1, "expected one row, got {rows:#?}");
    assert_eq!(rows[0]["encounter_id"], serde_json::json!("enc-1"));
    assert!(
        rows[0]["patient_family"].is_null(),
        "missing reference must produce a null column, got {:#?}",
        rows[0]["patient_family"]
    );
}

/// `contained` resolution (the previously-supported case) must keep working
/// alongside the new bundle-level resolution.
#[test]
fn resolve_contained_still_works() {
    let bundle = create_test_bundle(&[serde_json::json!({
        "resourceType": "Encounter",
        "id": "enc-1",
        "status": "finished",
        "contained": [{
            "resourceType": "Patient",
            "id": "pat-1",
            "name": [{ "family": "Contained" }]
        }],
        "subject": { "reference": "#pat-1" }
    })])
    .expect("bundle");

    let view = serde_json::json!({
        "resource": "Encounter",
        "select": [
            { "column": [{ "name": "encounter_id", "path": "id" }] },
            {
                "forEach": "subject.resolve()",
                "column": [
                    { "name": "patient_id", "path": "id" },
                    { "name": "patient_family", "path": "name.family" }
                ]
            }
        ]
    });

    let rows = run(&view, bundle);
    assert_eq!(rows.len(), 1, "expected one row, got {rows:#?}");
    assert_eq!(rows[0]["patient_id"], serde_json::json!("pat-1"));
    assert_eq!(rows[0]["patient_family"], serde_json::json!("Contained"));
}

/// Resolution must work across the *full* bundle: resources are filtered to the
/// ViewDefinition's target type for row generation, but references still resolve
/// to resources of other types. Multiple Encounters resolve to distinct Patients.
#[test]
fn resolve_full_bundle_scope() {
    let bundle = create_test_bundle(&[
        serde_json::json!({
            "resourceType": "Patient",
            "id": "pat-1",
            "name": [{ "family": "Alpha" }]
        }),
        serde_json::json!({
            "resourceType": "Patient",
            "id": "pat-2",
            "name": [{ "family": "Beta" }]
        }),
        serde_json::json!({
            "resourceType": "Encounter",
            "id": "enc-1",
            "status": "finished",
            "subject": { "reference": "Patient/pat-1" }
        }),
        serde_json::json!({
            "resourceType": "Encounter",
            "id": "enc-2",
            "status": "finished",
            "subject": { "reference": "Patient/pat-2" }
        }),
    ])
    .expect("bundle");

    let view = serde_json::json!({
        "resource": "Encounter",
        "select": [
            { "column": [{ "name": "encounter_id", "path": "id" }] },
            {
                "forEach": "subject.resolve()",
                "column": [{ "name": "patient_family", "path": "name.family" }]
            }
        ]
    });

    let mut rows = run(&view, bundle);
    assert_eq!(rows.len(), 2, "expected two rows, got {rows:#?}");
    rows.sort_by(|a, b| a["encounter_id"].as_str().cmp(&b["encounter_id"].as_str()));
    assert_eq!(rows[0]["encounter_id"], serde_json::json!("enc-1"));
    assert_eq!(rows[0]["patient_family"], serde_json::json!("Alpha"));
    assert_eq!(rows[1]["encounter_id"], serde_json::json!("enc-2"));
    assert_eq!(rows[1]["patient_family"], serde_json::json!("Beta"));
}

/// Builds an R4 collection bundle whose entries carry the given `fullUrl`s.
fn bundle_with_full_urls(entries: &[(Option<&str>, serde_json::Value)]) -> SofBundle {
    let entries: Vec<serde_json::Value> = entries
        .iter()
        .map(|(full_url, resource)| match full_url {
            Some(url) => serde_json::json!({ "fullUrl": url, "resource": resource }),
            None => serde_json::json!({ "resource": resource }),
        })
        .collect();
    let bundle: helios_fhir::r4::Bundle = serde_json::from_value(serde_json::json!({
        "resourceType": "Bundle", "id": "test-bundle", "type": "collection", "entry": entries
    }))
    .expect("valid R4 bundle");
    SofBundle::R4(bundle)
}

fn subject_family_view() -> serde_json::Value {
    serde_json::json!({
        "resource": "Observation",
        "select": [{ "column": [
            { "name": "id", "path": "id" },
            { "name": "family", "path": "subject.resolve().name.family.first()" },
            { "name": "resolved", "path": "subject.resolve().id.exists()" }
        ] }]
    })
}

fn observation_about(id: &str, subject: &str) -> serde_json::Value {
    serde_json::json!({
        "resourceType": "Observation", "id": id, "status": "final",
        "code": { "text": "x" },
        "subject": { "reference": subject }
    })
}

/// An absolute reference to another server does not resolve to the local
/// resource that shares its trailing `Type/id` (#3214): the run knows no base
/// URL and no entry has that `fullUrl`, so the reference gets only the
/// data-free typed stub.
#[test]
fn an_absolute_reference_to_another_server_does_not_resolve_to_the_local_resource() {
    let bundle = create_test_bundle(&[
        observation_about("obs", "https://other-hospital.example/fhir/Patient/123"),
        serde_json::json!({
            "resourceType": "Patient", "id": "123", "name": [{ "family": "LocalNotRemote" }]
        }),
    ])
    .expect("bundle");

    let rows = run(&subject_family_view(), bundle);
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0]["family"], serde_json::Value::Null, "{rows:#?}");
    assert_eq!(rows[0]["resolved"], serde_json::json!(false), "{rows:#?}");
}

/// An absolute reference equal to an entry's `fullUrl` resolves to that
/// entry, even next to a same-`Type/id` entry without that `fullUrl`. A
/// relative `Type/id` reference keeps resolving by type and id.
#[test]
fn an_absolute_reference_equal_to_an_entry_full_url_resolves() {
    let bundle = bundle_with_full_urls(&[
        (
            None,
            observation_about(
                "obs-absolute",
                "https://other-hospital.example/fhir/Patient/123",
            ),
        ),
        (None, observation_about("obs-relative", "Patient/123")),
        (
            None,
            serde_json::json!({
                "resourceType": "Patient", "id": "123", "name": [{ "family": "Local" }]
            }),
        ),
        (
            Some("https://other-hospital.example/fhir/Patient/123"),
            serde_json::json!({
                "resourceType": "Patient", "id": "123", "name": [{ "family": "Remote" }]
            }),
        ),
    ]);

    let rows = run(&subject_family_view(), bundle);
    let family_of = |id: &str| {
        rows.iter()
            .find(|row| row["id"] == id)
            .map(|row| row["family"].clone())
    };
    assert_eq!(
        family_of("obs-absolute"),
        Some(serde_json::json!("Remote")),
        "{rows:#?}"
    );
    assert_eq!(
        family_of("obs-relative"),
        Some(serde_json::json!("Local")),
        "{rows:#?}"
    );
}

/// A `urn:uuid:` reference resolves to the entry with that `fullUrl`.
#[test]
fn a_urn_reference_resolves_to_the_entry_with_that_full_url() {
    let urn = "urn:uuid:0c3151bd-1cbf-4d64-b04d-cd9187a4c6e0";
    let bundle = bundle_with_full_urls(&[
        (None, observation_about("obs", urn)),
        (
            Some(urn),
            serde_json::json!({
                "resourceType": "Patient", "id": "p1", "name": [{ "family": "ByUrn" }]
            }),
        ),
    ]);

    let rows = run(&subject_family_view(), bundle);
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0]["family"], serde_json::json!("ByUrn"), "{rows:#?}");
}

/// With the server's own base URL set, an absolute reference under it
/// resolves as the relative `Type/id`; one under another base does not.
#[test]
fn an_absolute_reference_under_the_local_base_resolves() {
    use helios_sof::{PreparedViewDefinition, ResourceChunk};

    let view = parse_view_definition(&subject_family_view()).expect("view");
    let prepared = PreparedViewDefinition::new(view)
        .expect("prepare")
        .with_local_base_url("https://hfs.example/fhir/");
    let chunk = ResourceChunk {
        resources: vec![
            observation_about("obs-own", "https://hfs.example/fhir/Patient/123"),
            observation_about(
                "obs-other",
                "https://other-hospital.example/fhir/Patient/123",
            ),
            observation_about("obs-relative", "Patient/123"),
            serde_json::json!({
                "resourceType": "Patient", "id": "123", "name": [{ "family": "Local" }]
            }),
        ],
        chunk_index: 0,
        is_last: true,
    };

    let result = prepared.process_chunk(chunk).expect("process chunk");
    let column = |name: &str| {
        result
            .columns
            .iter()
            .position(|column| column == name)
            .expect("column")
    };
    let (id, family) = (column("id"), column("family"));
    let family_of = |wanted: &str| {
        result
            .rows
            .iter()
            .find(|row| row.values[id] == Some(serde_json::json!(wanted)))
            .map(|row| row.values[family].clone())
    };
    assert_eq!(family_of("obs-own"), Some(Some(serde_json::json!("Local"))));
    assert_eq!(
        family_of("obs-relative"),
        Some(Some(serde_json::json!("Local")))
    );
    assert!(
        matches!(
            family_of("obs-other"),
            Some(None) | Some(Some(serde_json::Value::Null))
        ),
        "{:?}",
        family_of("obs-other")
    );
}

/// `resolve()` used inside a `where` clause must see the whole bundle too.
#[test]
fn resolve_in_where_clause() {
    let bundle = create_test_bundle(&[
        serde_json::json!({
            "resourceType": "Patient",
            "id": "pat-1",
            "gender": "female"
        }),
        serde_json::json!({
            "resourceType": "Encounter",
            "id": "enc-1",
            "status": "finished",
            "subject": { "reference": "Patient/pat-1" }
        }),
        serde_json::json!({
            "resourceType": "Patient",
            "id": "pat-2",
            "gender": "male"
        }),
        serde_json::json!({
            "resourceType": "Encounter",
            "id": "enc-2",
            "status": "finished",
            "subject": { "reference": "Patient/pat-2" }
        }),
    ])
    .expect("bundle");

    let view = serde_json::json!({
        "resource": "Encounter",
        "where": [{ "path": "subject.resolve().gender = 'female'" }],
        "select": [{ "column": [{ "name": "encounter_id", "path": "id" }] }]
    });

    let rows = run(&view, bundle);
    assert_eq!(
        rows.len(),
        1,
        "only the Encounter whose Patient is female should match, got {rows:#?}"
    );
    assert_eq!(rows[0]["encounter_id"], serde_json::json!("enc-1"));
}

/// Two records that each contain a resource under the same local id resolve
/// their `#id` reference to their own contained resource, not to the first
/// record's. In the bundle every record shares one resolution pool.
#[test]
fn a_fragment_resolves_within_its_own_record_only() {
    let observation = |id: &str, family: &str| {
        serde_json::json!({
            "resourceType": "Observation", "id": id, "status": "final",
            "code": { "text": "x" },
            "contained": [{ "resourceType": "Patient", "id": "p", "name": [{ "family": family }] }],
            "subject": { "reference": "#p" }
        })
    };
    let bundle = create_test_bundle(&[
        observation("obs-a", "First"),
        observation("obs-b", "Second"),
    ])
    .expect("bundle");
    let view = serde_json::json!({
        "resource": "Observation",
        "select": [{ "column": [
            { "name": "id", "path": "id" },
            { "name": "family", "path": "subject.resolve().name.family.first()" }
        ] }]
    });

    let rows = run(&view, bundle);
    let family_of = |id: &str| {
        rows.iter()
            .find(|row| row["id"] == id)
            .map(|row| row["family"].clone())
    };
    assert_eq!(
        family_of("obs-a"),
        Some(serde_json::json!("First")),
        "{rows:#?}"
    );
    assert_eq!(
        family_of("obs-b"),
        Some(serde_json::json!("Second")),
        "{rows:#?}"
    );
}

/// A `Type/id` reference resolves to the top-level resource of that id, never
/// to a resource that another record contains under the same type and id,
/// even when that record comes first in the pool.
#[test]
fn a_typed_reference_never_resolves_to_another_records_contained_resource() {
    let bundle = create_test_bundle(&[
        serde_json::json!({
            "resourceType": "Observation", "id": "obs-a", "status": "final",
            "code": { "text": "x" },
            "contained": [{ "resourceType": "Patient", "id": "other", "name": [{ "family": "Planted" }] }],
            "performer": [{ "reference": "#other" }]
        }),
        serde_json::json!({
            "resourceType": "Observation", "id": "obs-b", "status": "final",
            "code": { "text": "x" },
            "subject": { "reference": "Patient/other" }
        }),
        serde_json::json!({
            "resourceType": "Patient", "id": "other", "name": [{ "family": "Real" }]
        }),
    ])
    .expect("bundle");
    let view = serde_json::json!({
        "resource": "Observation",
        "where": [{ "path": "id = 'obs-b'" }],
        "select": [{ "column": [
            { "name": "family", "path": "subject.resolve().name.family.first()" }
        ] }]
    });

    let rows = run(&view, bundle);
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0]["family"], serde_json::json!("Real"), "{rows:#?}");
}

/// A reference that is neither `#id`, a bare id nor `Type/id` does not resolve
/// locally: a resource of any type whose id equals the reference's last path
/// segment must not stand in for it.
#[test]
fn an_untyped_reference_never_resolves_by_its_trailing_segment() {
    let bundle = create_test_bundle(&[
        serde_json::json!({
            "resourceType": "Organization", "id": "abc", "name": "PlantedByIdOnly"
        }),
        serde_json::json!({
            "resourceType": "Observation", "id": "obs", "status": "final",
            "code": { "text": "x" },
            "subject": { "reference": "https://elsewhere.example/records/abc" }
        }),
        serde_json::json!({
            "resourceType": "Observation", "id": "obs-canonical", "status": "final",
            "code": { "text": "x" },
            "subject": { "reference": "http://loinc.org/vs/abc" }
        }),
    ])
    .expect("bundle");
    let view = serde_json::json!({
        "resource": "Observation",
        "select": [{ "column": [
            { "name": "id", "path": "id" },
            { "name": "name", "path": "subject.resolve().name" },
            { "name": "resolved", "path": "subject.resolve().exists()" }
        ] }]
    });

    let rows = run(&view, bundle);
    assert_eq!(rows.len(), 2, "{rows:#?}");
    for row in &rows {
        assert_eq!(row["name"], serde_json::Value::Null, "{rows:#?}");
        assert_eq!(row["resolved"], serde_json::json!(false), "{rows:#?}");
    }
}
