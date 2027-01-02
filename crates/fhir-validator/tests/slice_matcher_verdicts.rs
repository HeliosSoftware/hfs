//! `type`, `binding` and `profile` slice matchers on resources that are valid:
//! a slice must not come up short because the matcher misread the item.
#![cfg(feature = "R4")]

use helios_fhir::FhirVersion;
use helios_fhir_validator::converter::{ConvertOptions, convert_with};
use helios_fhir_validator::packs::core_registry;
use helios_fhir_validator::{
    CompositeResolver, ErrorKind, SchemaRegistry, UnknownProfilePolicy, ValidationOptions,
    Validator,
};
use serde_json::{Value, json};
use std::sync::Arc;

fn profile_url(id: &str) -> String {
    format!("http://example.org/StructureDefinition/{id}")
}

fn sd(id: &str, ty: &str, elements: Value) -> Value {
    let mut all = vec![json!({ "id": ty, "path": ty })];
    all.extend(elements.as_array().expect("element list").iter().cloned());
    json!({
        "resourceType": "StructureDefinition", "id": id,
        "url": profile_url(id),
        "name": id.replace('-', ""), "status": "active", "kind": "resource",
        "abstract": false, "type": ty,
        "baseDefinition": format!("http://hl7.org/fhir/StructureDefinition/{ty}"),
        "derivation": "constraint",
        "differential": { "element": all }
    })
}

/// Validate `resource` against `profile`, with `sds` converted under
/// `options` and the core R4 value sets behind binding slices.
fn issues(
    sds: &[Value],
    options: ConvertOptions,
    profile: &str,
    resource: &Value,
) -> Vec<(ErrorKind, String)> {
    let mut overlay = SchemaRegistry::new();
    for sd in sds {
        let conversion = convert_with(sd, &options).expect("the profile converts");
        assert!(overlay.insert(conversion.schema));
    }
    let resolver = Arc::new(CompositeResolver::new(vec![
        Arc::new(overlay),
        core_registry(FhirVersion::R4),
    ]));
    let opts = ValidationOptions {
        profiles: vec![profile_url(profile)],
        unknown_profile: UnknownProfilePolicy::Error,
        slice_binding_version: Some(FhirVersion::R4),
        ..Default::default()
    };
    issues_with(resolver, opts, resource)
}

fn issues_with(
    resolver: Arc<dyn helios_fhir_validator::SchemaResolver>,
    opts: ValidationOptions,
    resource: &Value,
) -> Vec<(ErrorKind, String)> {
    Validator::new(resolver)
        .validate_sync(resource, &opts)
        .errors
        .into_iter()
        .map(|e| (e.kind, format!("{} {}", e.path, e.message)))
        .collect()
}

/// An invariant evaluator that passes every constraint: these tests are
/// about bindings, and without an evaluator a profile's invariants leave
/// conformance unknown.
struct PassAll;

impl helios_fhir_validator::ConstraintEvaluator for PassAll {
    fn evaluate_all(
        &self,
        _resource: &Value,
        _version: FhirVersion,
        constraints: &[helios_fhir_validator::DeferredConstraint<'_>],
    ) -> Vec<helios_fhir_validator::ConstraintOutcome> {
        vec![helios_fhir_validator::ConstraintOutcome::Passed; constraints.len()]
    }
}

/// `Observation.component` sliced by the type of `value[x]`, one slice
/// (1..*) for `type_code`.
fn component_typed(type_code: &str) -> Value {
    sd(
        "typed-component",
        "Observation",
        json!([
            { "id": "Observation.component", "path": "Observation.component",
              "slicing": { "discriminator": [{ "type": "type", "path": "value" }], "rules": "open" } },
            { "id": "Observation.component:typed", "path": "Observation.component",
              "sliceName": "typed", "min": 1 },
            { "id": "Observation.component:typed.value[x]", "path": "Observation.component.value[x]",
              "min": 1, "type": [{ "code": type_code }] }
        ]),
    )
}

fn observation_with_component(value_key: &str, value: Value) -> Value {
    let mut component = json!({ "code": { "text": "c" } });
    component[value_key] = value;
    json!({
        "resourceType": "Observation", "status": "final", "code": { "text": "o" },
        "component": [component]
    })
}

#[test]
fn a_type_slice_takes_every_valid_value_of_its_type() {
    let ucum =
        json!({ "value": 5, "unit": "mm", "system": "http://unitsofmeasure.org", "code": "mm" });
    let cases = [
        ("Quantity", "valueQuantity", json!({ "value": 5 })),
        (
            "Quantity",
            "valueQuantity",
            json!({ "value": 5, "unit": "mg" }),
        ),
        ("Quantity", "valueQuantity", ucum),
        (
            "Quantity",
            "valueQuantity",
            json!({ "value": 5, "code": "mg" }),
        ),
        (
            "CodeableConcept",
            "valueCodeableConcept",
            json!({ "text": "x" }),
        ),
        (
            "CodeableConcept",
            "valueCodeableConcept",
            json!({ "text": "x", "id": "a", "extension": [{ "url": "http://e", "valueString": "s" }] }),
        ),
        ("string", "valueString", json!("x")),
        ("boolean", "valueBoolean", json!(true)),
        ("integer", "valueInteger", json!(3)),
    ];
    for (type_code, key, value) in cases {
        let resource = observation_with_component(key, value);
        let found = issues(
            &[component_typed(type_code)],
            ConvertOptions::default(),
            "typed-component",
            &resource,
        );
        assert_eq!(found, vec![], "{type_code} slice on {resource}");
    }
}

#[test]
fn a_type_slice_leaves_out_a_value_of_another_type() {
    // A dateTime is a JSON string too; the choice key says it is no `string`.
    for (type_code, key, value) in [
        ("string", "valueDateTime", json!("2020-01-01")),
        ("Quantity", "valueString", json!("5 mg")),
    ] {
        let resource = observation_with_component(key, value);
        let found = issues(
            &[component_typed(type_code)],
            ConvertOptions::default(),
            "typed-component",
            &resource,
        );
        assert!(
            found
                .iter()
                .any(|(kind, _)| *kind == ErrorKind::SliceCardinality),
            "{type_code} slice on {resource}: {found:?}"
        );
    }
}

/// `Observation.category` with a slice `bound` (1..*) told apart only by a
/// required binding to `value_set`.
fn category_bound_to(value_set: &str) -> Value {
    sd(
        "bound-category",
        "Observation",
        json!([
            { "id": "Observation.category", "path": "Observation.category",
              "slicing": { "discriminator": [{ "type": "value", "path": "$this" }], "rules": "open" } },
            { "id": "Observation.category:bound", "path": "Observation.category",
              "sliceName": "bound", "min": 1, "type": [{ "code": "CodeableConcept" }],
              "binding": { "strength": "required", "valueSet": value_set } }
        ]),
    )
}

fn binding_issues(value_set: &str, category: Value) -> Vec<(ErrorKind, String)> {
    let resource = json!({
        "resourceType": "Observation", "status": "final", "code": { "text": "o" },
        "category": [category]
    });
    issues(
        &[category_bound_to(value_set)],
        ConvertOptions {
            binding_matchers: true,
            ..Default::default()
        },
        "bound-category",
        &resource,
    )
}

fn coded(system: &str, code: &str) -> Value {
    json!({ "coding": [{ "system": system, "code": code }] })
}

const CATEGORY_SYSTEM: &str = "http://terminology.hl7.org/CodeSystem/observation-category";
const CORE_VALUE_SET: &str = "http://hl7.org/fhir/ValueSet/observation-category";

#[test]
fn a_binding_slice_on_a_known_value_set_is_held_to_its_minimum() {
    assert_eq!(
        binding_issues(CORE_VALUE_SET, coded(CATEGORY_SYSTEM, "laboratory")),
        vec![]
    );
    let short = binding_issues(CORE_VALUE_SET, coded(CATEGORY_SYSTEM, "not-a-category"));
    assert!(
        short
            .iter()
            .any(|(kind, _)| *kind == ErrorKind::SliceCardinality),
        "{short:?}"
    );
}

/// The core pack holds none of an implementation guide's value sets. A slice
/// bound to one cannot be filled, and must not fail every instance for it.
#[test]
fn a_binding_slice_on_a_value_set_nothing_can_expand_is_not_enforced() {
    for value_set in [
        "http://example.org/fhir/ValueSet/defined-by-an-ig",
        "http://hl7.org/fhir/us/core/ValueSet/us-core-problem-or-health-concern",
    ] {
        assert_eq!(
            binding_issues(value_set, coded("http://example.org/cs", "a")),
            vec![],
            "{value_set}"
        );
    }
}

/// An item with no code is in no value set, whichever it is.
#[test]
fn a_binding_slice_is_short_when_no_item_carries_a_code() {
    let short = binding_issues(
        "http://example.org/fhir/ValueSet/defined-by-an-ig",
        json!({ "text": "free text only" }),
    );
    assert!(
        short
            .iter()
            .any(|(kind, _)| *kind == ErrorKind::SliceCardinality),
        "{short:?}"
    );
}

/// An Observation profile that fixes `code` to `code` in a test system.
fn observation_coded(id: &str, code: &str) -> Value {
    sd(
        id,
        "Observation",
        json!([{
            "id": "Observation.code", "path": "Observation.code",
            "patternCodeableConcept": { "coding": [{ "system": "http://example.org/cs", "code": code }] }
        }]),
    )
}

/// A Bundle with one entry slot (1..1) for each of two Observation profiles.
fn bundle_of_two_profiles() -> Value {
    let slot = |name: &str, profile: &str| {
        json!([
            { "id": format!("Bundle.entry:{name}"), "path": "Bundle.entry",
              "sliceName": name, "min": 1, "max": "1" },
            { "id": format!("Bundle.entry:{name}.resource"), "path": "Bundle.entry.resource",
              "min": 1, "type": [{ "code": "Observation", "profile": [profile_url(profile)] }] }
        ])
    };
    let mut elements = vec![json!({
        "id": "Bundle.entry", "path": "Bundle.entry",
        "slicing": { "discriminator": [{ "type": "profile", "path": "resource" }], "rules": "open" }
    })];
    for (name, profile) in [("a", "obs-a"), ("b", "obs-b")] {
        elements.extend(
            slot(name, profile)
                .as_array()
                .expect("slot")
                .iter()
                .cloned(),
        );
    }
    sd("two-obs-bundle", "Bundle", Value::Array(elements))
}

fn bundle_issues(codes: &[&str]) -> Vec<(ErrorKind, String)> {
    bundle_issues_with(
        codes,
        &[
            bundle_of_two_profiles(),
            observation_coded("obs-a", "a"),
            observation_coded("obs-b", "b"),
        ],
    )
}

/// The same Bundle, validated with only `sds` loaded.
fn bundle_issues_with(codes: &[&str], sds: &[Value]) -> Vec<(ErrorKind, String)> {
    let entries: Vec<Value> = codes
        .iter()
        .enumerate()
        .map(|(index, code)| {
            json!({
                "fullUrl": format!("urn:uuid:00000000-0000-0000-0000-00000000000{index}"),
                "resource": {
                    "resourceType": "Observation", "id": format!("o{index}"), "status": "final",
                    "code": coded("http://example.org/cs", code)
                }
            })
        })
        .collect();
    issues(
        sds,
        ConvertOptions::default(),
        "two-obs-bundle",
        &json!({ "resourceType": "Bundle", "type": "collection", "entry": entries }),
    )
}

/// Neither Observation claims a profile in `meta.profile`; each fits one.
#[test]
fn a_profile_slice_takes_the_resources_that_fit_its_profile() {
    assert_eq!(bundle_issues(&["a", "b"]), vec![]);
}

#[test]
fn a_profile_slice_does_not_take_another_profile_of_the_same_type() {
    // Two `a` and no `b`: slice a is over its maximum, slice b is empty.
    let found = bundle_issues(&["a", "a"]);
    let cardinality: Vec<&String> = found
        .iter()
        .filter(|(kind, _)| *kind == ErrorKind::SliceCardinality)
        .map(|(_, message)| message)
        .collect();
    assert_eq!(cardinality.len(), 2, "{found:?}");
    assert!(
        cardinality.iter().any(|m| m.contains("max cardinality")),
        "{found:?}"
    );
    assert!(
        cardinality.iter().any(|m| m.contains("min cardinality")),
        "{found:?}"
    );

    // Only `a`: slice b is empty, slice a is satisfied.
    let found = bundle_issues(&["a"]);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(found[0].1.contains("min cardinality"), "{found:?}");
}

/// An Observation profile told apart from its siblings only by a required
/// binding on `code`, to a value set an implementation guide defines.
fn observation_bound(id: &str) -> Value {
    sd(
        id,
        "Observation",
        json!([{
            "id": "Observation.code", "path": "Observation.code",
            "binding": { "strength": "required",
                         "valueSet": format!("http://example.org/fhir/ValueSet/{id}") }
        }]),
    )
}

/// An Observation profile told apart from its siblings only by an invariant.
fn observation_with_invariant(id: &str, code: &str) -> Value {
    sd(
        id,
        "Observation",
        json!([{
            "id": "Observation", "path": "Observation",
            "constraint": [{
                "key": format!("{id}-1"), "severity": "error", "human": "the code is fixed",
                "expression": format!("code.coding.where(code = '{code}').exists()")
            }]
        }]),
    )
}

/// One entry, claiming `claims`, in the Bundle of two Observation profiles.
fn one_entry_issues(profiles: [Value; 2], claims: &[&str]) -> Vec<(ErrorKind, String)> {
    let [a, b] = profiles;
    let mut observation = json!({
        "resourceType": "Observation", "id": "o", "status": "final",
        "code": coded("http://example.org/cs", "a")
    });
    if !claims.is_empty() {
        let urls: Vec<String> = claims.iter().map(|id| profile_url(id)).collect();
        observation["meta"] = json!({ "profile": urls });
    }
    issues(
        &[bundle_of_two_profiles(), a, b],
        ConvertOptions::default(),
        "two-obs-bundle",
        &json!({ "resourceType": "Bundle", "type": "collection", "entry": [{
            "fullUrl": "urn:uuid:00000000-0000-0000-0000-000000000000",
            "resource": observation
        }] }),
    )
}

/// The slice matcher evaluates neither bindings nor invariants. An entry that
/// fits two profiles as far as it can tell is not known to be in both slices,
/// and is not reported as ambiguous (#3404: a laboratory result in an IPS
/// Bundle fits the pregnancy profiles that way).
#[test]
fn an_unclaimed_fit_with_two_profiles_is_not_ambiguous() {
    for profiles in [
        [observation_bound("obs-a"), observation_bound("obs-b")],
        [
            observation_with_invariant("obs-a", "a"),
            observation_with_invariant("obs-b", "b"),
        ],
    ] {
        assert_eq!(one_entry_issues(profiles.clone(), &[]), vec![]);
        // One claim puts it in one slice; the other is still only a fit.
        assert_eq!(one_entry_issues(profiles, &["obs-a"]), vec![]);
    }
}

/// A claim the entry does not live up to is not a second membership, and
/// neither is a claim on a profile that is not loaded.
#[test]
fn a_claim_the_entry_does_not_meet_is_not_ambiguous() {
    let claims = ["obs-a", "obs-b"];
    let false_claim = [
        observation_coded("obs-a", "a"),
        observation_coded("obs-b", "b"),
    ];
    let not_loaded = [
        observation_coded("obs-a", "a"),
        observation_coded("obs-other", "b"),
    ];
    for profiles in [false_claim, not_loaded] {
        let found = one_entry_issues(profiles, &claims);
        assert!(
            found
                .iter()
                .all(|(kind, _)| *kind != ErrorKind::SliceAmbiguous),
            "{found:?}"
        );
    }
}

/// An entry that claims both profiles, and fits both, is in both slices.
#[test]
fn an_entry_that_claims_two_sliced_profiles_is_ambiguous() {
    // Both profiles fix the code the entry carries, so it fits both.
    let found = one_entry_issues_judged(
        [
            observation_coded("obs-a", "a"),
            observation_coded("obs-b", "a"),
        ],
        &["obs-a", "obs-b"],
    );
    assert_eq!(
        found,
        vec![(
            ErrorKind::SliceAmbiguous,
            "Bundle.entry.0 item matches more than one slice: 'a', 'b'".to_string()
        )]
    );
}

/// One entry, claiming `claims`, validated with invariants evaluated.
fn one_entry_issues_judged(profiles: [Value; 2], claims: &[&str]) -> Vec<(ErrorKind, String)> {
    let [a, b] = profiles;
    let mut overlay = SchemaRegistry::new();
    for sd in [bundle_of_two_profiles(), a, b] {
        let conversion = convert_with(&sd, &ConvertOptions::default()).expect("converts");
        assert!(overlay.insert(conversion.schema));
    }
    let resolver = Arc::new(CompositeResolver::new(vec![
        Arc::new(overlay),
        core_registry(FhirVersion::R4),
    ]));
    let urls: Vec<String> = claims.iter().map(|id| profile_url(id)).collect();
    let opts = ValidationOptions {
        profiles: vec![profile_url("two-obs-bundle")],
        unknown_profile: UnknownProfilePolicy::Error,
        slice_binding_version: Some(FhirVersion::R4),
        slice_constraints: Some(Arc::new(PassAll)),
        fhir_version: FhirVersion::R4,
        ..Default::default()
    };
    issues_with(
        resolver,
        opts,
        &json!({ "resourceType": "Bundle", "type": "collection", "entry": [{
            "fullUrl": "urn:uuid:00000000-0000-0000-0000-000000000000",
            "resource": {
                "resourceType": "Observation", "id": "o", "status": "final",
                "code": coded("http://example.org/cs", "a"),
                "meta": { "profile": urls }
            }
        }] }),
    )
}

/// Without an evaluator for invariants, a claim cannot be confirmed: the
/// core Observation invariants alone leave conformance unknown.
#[test]
fn a_claim_is_not_confirmed_while_invariants_are_not_evaluated() {
    let found = one_entry_issues(
        [
            observation_coded("obs-a", "a"),
            observation_coded("obs-b", "a"),
        ],
        &["obs-a", "obs-b"],
    );
    assert!(
        found
            .iter()
            .all(|(kind, _)| *kind != ErrorKind::SliceAmbiguous),
        "{found:?}"
    );
}

/// The profiles' ValueSets cannot be judged here, so the claims cannot be
/// confirmed, and the entry is not reported as ambiguous.
#[test]
fn claims_on_profiles_bound_to_unjudged_value_sets_are_not_ambiguous() {
    let found = one_entry_issues(
        [observation_bound("obs-a"), observation_bound("obs-b")],
        &["obs-a", "obs-b"],
    );
    assert!(
        found
            .iter()
            .all(|(kind, _)| *kind != ErrorKind::SliceAmbiguous),
        "{found:?}"
    );
}

/// The entry's code is `a`, which `obs-b` (fixed to `b`) rules out, so the
/// claim on `obs-b` does not put it in that slice.
#[test]
fn a_claim_its_profile_rules_out_is_not_a_match() {
    let found = one_entry_issues(
        [
            observation_coded("obs-a", "a"),
            observation_coded("obs-b", "b"),
        ],
        &["obs-a", "obs-b"],
    );
    assert_eq!(found, vec![]);
}

/// The profile of slice b is not loaded, so nothing can say which entries
/// fit it: its `min` is not enforced. Slice a, whose profile is loaded, is.
#[test]
fn a_profile_slice_on_a_profile_that_is_not_loaded_is_not_enforced() {
    let loaded = [bundle_of_two_profiles(), observation_coded("obs-a", "a")];
    assert_eq!(bundle_issues_with(&["a"], &loaded), vec![]);
    assert_eq!(bundle_issues_with(&["a", "b"], &loaded), vec![]);

    let found = bundle_issues_with(&["b"], &loaded);
    let cardinality: Vec<&String> = found
        .iter()
        .filter(|(kind, _)| *kind == ErrorKind::SliceCardinality)
        .map(|(_, message)| message)
        .collect();
    assert_eq!(cardinality.len(), 1, "{found:?}");
    assert!(cardinality[0].contains("min cardinality"), "{found:?}");
}

/// `Observation.referenceRange` sliced by the profile of `low`, one slice
/// (1..*) whose `low` is a SimpleQuantity (#3978).
fn reference_range_by_low_profile() -> Value {
    sd(
        "low-profiled-range",
        "Observation",
        json!([
            { "id": "Observation.referenceRange", "path": "Observation.referenceRange",
              "slicing": { "discriminator": [{ "type": "profile", "path": "low" }], "rules": "open" } },
            { "id": "Observation.referenceRange:a", "path": "Observation.referenceRange",
              "sliceName": "a", "min": 1 },
            { "id": "Observation.referenceRange:a.low", "path": "Observation.referenceRange.low",
              "type": [{ "code": "Quantity",
                         "profile": ["http://hl7.org/fhir/StructureDefinition/SimpleQuantity"] }] }
        ]),
    )
}

fn low_issues(low: Value) -> Vec<(ErrorKind, String)> {
    issues(
        &[reference_range_by_low_profile()],
        ConvertOptions::default(),
        "low-profiled-range",
        &json!({
            "resourceType": "Observation", "status": "final", "code": { "text": "o" },
            "referenceRange": [{ "low": low }]
        }),
    )
}

/// Every Quantity element is optional, so a `low` with only `system` and
/// `code` is a SimpleQuantity, though its shape is that of a Coding.
#[test]
fn a_profile_slice_takes_a_data_type_value_whatever_its_shape() {
    for low in [
        json!({ "value": 1, "unit": "mg" }),
        json!({ "system": "http://unitsofmeasure.org", "code": "mg" }),
        json!({ "code": "mg" }),
    ] {
        assert_eq!(low_issues(low.clone()), vec![], "low = {low}");
    }
}

/// The profile is still checked: a `comparator` is not allowed in a
/// SimpleQuantity, so that `low` is outside the slice.
#[test]
fn a_profile_slice_leaves_out_a_data_type_value_that_breaks_the_profile() {
    let found = low_issues(json!({ "value": 1, "comparator": "<", "code": "mg" }));
    assert!(
        found
            .iter()
            .any(|(kind, message)| *kind == ErrorKind::SliceCardinality
                && message.contains("min cardinality")),
        "{found:?}"
    );
}

/// `Patient.name.given` sliced by `discriminator` (of type `disc_type`) on
/// `path`, one slice `a` (1..*) whose items carry extension `e`, fixed to
/// `"hi"` (#3974).
fn given_sliced_by_extension(disc_type: &str, path: &str) -> Value {
    let url = "http://example.org/fhir/StructureDefinition/e";
    sd(
        "given-by-extension",
        "Patient",
        json!([
            { "id": "Patient.name.given", "path": "Patient.name.given",
              "slicing": { "discriminator": [{ "type": disc_type, "path": path }], "rules": "open" } },
            { "id": "Patient.name.given:a", "path": "Patient.name.given", "sliceName": "a", "min": 1 },
            { "id": "Patient.name.given:a.extension:e", "path": "Patient.name.given.extension",
              "sliceName": "e", "min": 1,
              "type": [{ "code": "Extension", "profile": [url] }] },
            { "id": "Patient.name.given:a.extension:e.value[x]",
              "path": "Patient.name.given.extension.value[x]",
              "min": 1, "type": [{ "code": "string" }], "fixedString": "hi" }
        ]),
    )
}

fn patient_with_given(name: Value) -> Value {
    json!({ "resourceType": "Patient", "name": [name] })
}

fn given_ext(value: &str) -> Value {
    json!({ "extension": [{
        "url": "http://example.org/fhir/StructureDefinition/e", "valueString": value
    }] })
}

fn slice_cardinality(found: &[(ErrorKind, String)]) -> usize {
    found
        .iter()
        .filter(|(kind, _)| *kind == ErrorKind::SliceCardinality)
        .count()
}

/// In JSON the extensions of a repeating primitive live in the parallel
/// `_given` array: the matcher reads the entry at the item's index there.
#[test]
fn an_extension_slice_on_a_primitive_reads_the_sidecar() {
    let profiles = [
        given_sliced_by_extension(
            "value",
            "extension('http://example.org/fhir/StructureDefinition/e').value",
        ),
        given_sliced_by_extension(
            "exists",
            "extension('http://example.org/fhir/StructureDefinition/e').value",
        ),
    ];
    for profile in profiles {
        let check = |name: Value| {
            issues(
                std::slice::from_ref(&profile),
                ConvertOptions::default(),
                "given-by-extension",
                &patient_with_given(name),
            )
        };

        // The one `given` carries the extension: it is in slice a.
        let found = check(json!({ "given": ["Al"], "_given": [given_ext("hi")] }));
        assert_eq!(found, vec![], "{profile}");

        // The extension is on the second item; the first has a null gap.
        let found = check(json!({ "given": ["Al", "Bo"], "_given": [null, given_ext("hi")] }));
        assert_eq!(found, vec![], "{profile}");

        // No sidecar: slice a is empty.
        let found = check(json!({ "given": ["Al"] }));
        assert_eq!(slice_cardinality(&found), 1, "{profile} {found:?}");

        // A sidecar entry without the extension: slice a is empty.
        let found = check(json!({ "given": ["Al"], "_given": [{ "id": "g1" }] }));
        assert_eq!(slice_cardinality(&found), 1, "{profile} {found:?}");
    }

    // The value discriminator also reads the extension's value.
    let found = issues(
        &[given_sliced_by_extension(
            "value",
            "extension('http://example.org/fhir/StructureDefinition/e').value",
        )],
        ConvertOptions::default(),
        "given-by-extension",
        &patient_with_given(json!({ "given": ["Al"], "_given": [given_ext("bye")] })),
    );
    assert_eq!(slice_cardinality(&found), 1, "{found:?}");
}

const EXT_E: &str = "http://example.org/fhir/StructureDefinition/e";

fn ext_e(value_key: &str, value: Value) -> Value {
    json!({ "extension": [{ "url": EXT_E, value_key: value }] })
}

/// A `type` discriminator through `extension('url')` on a sliced primitive:
/// the typed matchers read the `_given` entry at the item's index, as the
/// `extension` and `exists` matchers do.
#[test]
fn a_type_slice_through_an_extension_on_a_primitive_reads_the_sidecar() {
    let profile = given_sliced_by_extension("type", &format!("extension('{EXT_E}').value"));
    let check = |name: Value| {
        issues(
            std::slice::from_ref(&profile),
            ConvertOptions::default(),
            "given-by-extension",
            &patient_with_given(name),
        )
    };

    // The one `given` carries the extension with a string: it is in slice a.
    let found = check(json!({ "given": ["Al"], "_given": [ext_e("valueString", json!("hi"))] }));
    assert_eq!(found, vec![]);

    // The extension is on the second item; the first has a null gap.
    let found = check(json!({
        "given": ["Al", "Bo"], "_given": [null, ext_e("valueString", json!("hi"))]
    }));
    assert_eq!(found, vec![]);

    // No sidecar, a sidecar entry without the extension, or the extension
    // with a value of another type: slice a is empty.
    for name in [
        json!({ "given": ["Al"] }),
        json!({ "given": ["Al"], "_given": [{ "id": "g1" }] }),
        json!({ "given": ["Al"], "_given": [ext_e("valueBoolean", json!(true))] }),
    ] {
        let found = check(name.clone());
        assert_eq!(slice_cardinality(&found), 1, "{name} {found:?}");
    }
}

/// `Patient.name` sliced by the type of `family.extension('e').value`, one
/// slice `a` (1..*) whose `family` carries extension `e` with a string.
fn name_sliced_by_family_extension() -> Value {
    sd(
        "name-by-family-extension",
        "Patient",
        json!([
            { "id": "Patient.name", "path": "Patient.name",
              "slicing": { "discriminator": [{
                  "type": "type", "path": format!("family.extension('{EXT_E}').value")
              }], "rules": "open" } },
            { "id": "Patient.name:a", "path": "Patient.name", "sliceName": "a", "min": 1 },
            { "id": "Patient.name:a.family.extension:e", "path": "Patient.name.family.extension",
              "sliceName": "e", "min": 1,
              "type": [{ "code": "Extension", "profile": [EXT_E] }] },
            { "id": "Patient.name:a.family.extension:e.value[x]",
              "path": "Patient.name.family.extension.value[x]",
              "type": [{ "code": "string" }] }
        ]),
    )
}

/// A path that goes through a primitive before `extension('url')`: the
/// extensions of `family` are in its `_family` sibling, with or without a
/// value beside it.
#[test]
fn a_type_slice_through_an_extension_of_a_primitive_child_reads_its_sidecar() {
    let profile = name_sliced_by_family_extension();
    let check = |name: Value| {
        issues(
            std::slice::from_ref(&profile),
            ConvertOptions::default(),
            "name-by-family-extension",
            &patient_with_given(name),
        )
    };

    let found = check(json!({
        "family": "Smith", "_family": ext_e("valueString", json!("hi"))
    }));
    assert_eq!(found, vec![]);

    // `family` has no value, only its Element part.
    let found = check(json!({ "_family": ext_e("valueString", json!("hi")) }));
    assert_eq!(found, vec![]);

    // No sidecar, a sidecar without the extension, or the extension with a
    // value of another type: slice a is empty.
    for name in [
        json!({ "family": "Smith" }),
        json!({ "family": "Smith", "_family": { "id": "f1" } }),
        json!({ "family": "Smith", "_family": ext_e("valueBoolean", json!(true)) }),
    ] {
        let found = check(name.clone());
        assert_eq!(slice_cardinality(&found), 1, "{name} {found:?}");
    }
}
