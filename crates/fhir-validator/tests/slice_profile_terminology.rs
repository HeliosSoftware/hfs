//! Profile and binding slice matching that consults terminology and
//! invariants (#3404).
//!
//! Two profiles of one type are often told apart only by a required binding
//! or an invariant. Matching that ignores those puts a laboratory Observation
//! in every Observation slice it fits structurally. Terminology that cannot
//! judge a code leaves the answer unknown: that is not an error, and it does
//! not fail a slice's `min`.
//!
//! Embedded core ValueSets cover the cases CI can expand offline. Codes from
//! SNOMED CT and LOINC are answered by a stub: those systems are not shipped
//! here.

#![cfg(feature = "R4")]

use async_trait::async_trait;
use helios_fhir::FhirVersion;
use helios_fhir_validator::converter::{ConvertOptions, convert_with};
use helios_fhir_validator::packs::core_registry;
use helios_fhir_validator::{
    CodedValue, CompositeResolver, ConstraintEvaluator, ConstraintOutcome, DeferredConstraint,
    EffectHandlers, ErrorKind, Membership, SchemaRegistry, TerminologyError, TerminologyProvider,
    UnknownProfilePolicy, ValidationOptions, Validator, core_terminology,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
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

fn coded(system: &str, code: &str) -> Value {
    json!({ "coding": [{ "system": system, "code": code }] })
}

/// An Observation profile told apart from its siblings only by a required
/// binding on `code`.
fn observation_bound(id: &str, value_set: &str) -> Value {
    sd(
        id,
        "Observation",
        json!([{
            "id": "Observation.code", "path": "Observation.code",
            "binding": { "strength": "required", "valueSet": value_set }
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

/// A Bundle with one entry slot for each of two Observation profiles.
fn bundle_of_two_profiles(min: u64, max: &str) -> Value {
    let slot = |name: &str, profile: &str| {
        json!([
            { "id": format!("Bundle.entry:{name}"), "path": "Bundle.entry",
              "sliceName": name, "min": min, "max": max },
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

fn observation(system: &str, code: &str) -> Value {
    json!({
        "resourceType": "Observation", "id": "o", "status": "final",
        "code": coded(system, code)
    })
}

fn bundle(entries: &[Value]) -> Value {
    let entries: Vec<Value> = entries
        .iter()
        .enumerate()
        .map(|(index, resource)| {
            json!({
                "fullUrl": format!("urn:uuid:00000000-0000-0000-0000-00000000000{index}"),
                "resource": resource
            })
        })
        .collect();
    json!({ "resourceType": "Bundle", "type": "collection", "entry": entries })
}

fn resolver(sds: &[Value]) -> Arc<dyn helios_fhir_validator::SchemaResolver> {
    let mut overlay = SchemaRegistry::new();
    for sd in sds {
        let conversion = convert_with(sd, &ConvertOptions::default()).expect("converts");
        assert!(overlay.insert(conversion.schema));
    }
    Arc::new(CompositeResolver::new(vec![
        Arc::new(overlay),
        core_registry(FhirVersion::R4),
    ]))
}

fn kinds(errors: &[helios_fhir_validator::ValidationError]) -> Vec<(ErrorKind, String)> {
    errors
        .iter()
        .filter(|e| e.severity == helios_fhir_validator::Severity::Error)
        .map(|e| (e.kind, format!("{} {}", e.path, e.message)))
        .collect()
}

/// Invariants pass. These tests are about bindings; without an evaluator a
/// profile's invariants leave conformance unknown.
struct PassAll;

impl ConstraintEvaluator for PassAll {
    fn evaluate_all(
        &self,
        _resource: &Value,
        _version: FhirVersion,
        constraints: &[DeferredConstraint<'_>],
    ) -> Vec<ConstraintOutcome> {
        vec![ConstraintOutcome::Passed; constraints.len()]
    }
}

/// Evaluates the `code.coding.where(code = '…').exists()` invariants the
/// test profiles declare. Any other expression passes.
struct CodeInvariant;

impl ConstraintEvaluator for CodeInvariant {
    fn evaluate_all(
        &self,
        resource: &Value,
        _version: FhirVersion,
        constraints: &[DeferredConstraint<'_>],
    ) -> Vec<ConstraintOutcome> {
        constraints
            .iter()
            .map(|constraint| {
                let Some(wanted) = constraint
                    .expression
                    .split("code = '")
                    .nth(1)
                    .and_then(|rest| rest.split('\'').next())
                else {
                    return ConstraintOutcome::Passed;
                };
                let holds = resource
                    .pointer("/code/coding")
                    .and_then(Value::as_array)
                    .is_some_and(|codings| {
                        codings.iter().any(|coding| {
                            coding.get("code").and_then(Value::as_str) == Some(wanted)
                        })
                    });
                if holds {
                    ConstraintOutcome::Passed
                } else {
                    ConstraintOutcome::Failed
                }
            })
            .collect()
    }
}

/// A terminology source that holds a fixed map of ValueSet → codes.
///
/// SNOMED CT and LOINC are not shipped with the validator. This stub answers
/// for those systems the way a terminology server that holds them would,
/// without copying licensed content. A ValueSet or system the stub does not
/// hold is unknown, not "not in the set".
struct StubTerminology {
    sets: HashMap<String, HashSet<(String, String)>>,
    unknown_systems: HashSet<String>,
}

impl StubTerminology {
    fn new() -> Self {
        Self {
            sets: HashMap::new(),
            unknown_systems: HashSet::new(),
        }
    }

    fn with_set(mut self, value_set: &str, codes: &[(&str, &str)]) -> Self {
        self.sets.insert(
            value_set.to_string(),
            codes
                .iter()
                .map(|(system, code)| ((*system).to_string(), (*code).to_string()))
                .collect(),
        );
        self
    }

    fn lacking_system(mut self, system: &str) -> Self {
        self.unknown_systems.insert(system.to_string());
        self
    }
}

fn coded_pair(coded: &CodedValue) -> Option<(Option<String>, String)> {
    match coded {
        CodedValue::Code(code) => Some((None, code.clone())),
        CodedValue::Coding(coding) => Some((
            coding
                .get("system")
                .and_then(Value::as_str)
                .map(str::to_string),
            coding.get("code")?.as_str()?.to_string(),
        )),
        CodedValue::CodeableConcept(concept) => {
            let coding = concept.get("coding")?.as_array()?.first()?;
            Some((
                coding
                    .get("system")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                coding.get("code")?.as_str()?.to_string(),
            ))
        }
    }
}

#[async_trait]
impl TerminologyProvider for StubTerminology {
    async fn validate_code(
        &self,
        value_set: &str,
        coded: &CodedValue,
    ) -> Result<bool, TerminologyError> {
        match self.membership(value_set, coded).await {
            Membership::InSet | Membership::Unknown(_) => Ok(true),
            Membership::NotInSet => Ok(false),
        }
    }

    async fn membership(&self, value_set: &str, coded: &CodedValue) -> Membership {
        let Some((system, code)) = coded_pair(coded) else {
            return Membership::Unknown("the stub needs a code".into());
        };
        if let Some(system) = &system
            && self.unknown_systems.contains(system)
        {
            return Membership::Unknown(format!(
                "A definition for CodeSystem '{system}' could not be found, so the code cannot be validated"
            ));
        }
        let Some(set) = self.sets.get(value_set) else {
            return Membership::Unknown(format!("the stub does not hold '{value_set}'"));
        };
        let held = match &system {
            Some(system) => set.contains(&(system.clone(), code)),
            None => set.iter().any(|(_, held)| held == &code),
        };
        if held {
            Membership::InSet
        } else {
            Membership::NotInSet
        }
    }
}

const GENDER: &str = "http://hl7.org/fhir/ValueSet/administrative-gender";
const STATUS: &str = "http://hl7.org/fhir/ValueSet/observation-status";
const GENDER_SYSTEM: &str = "http://hl7.org/fhir/administrative-gender";
const LOINC: &str = "http://loinc.org";
const EDD: &str = "http://example.org/fhir/ValueSet/edd-method";
const OUTCOME: &str = "http://example.org/fhir/ValueSet/pregnancy-outcome";
const LAB: &str = "http://example.org/fhir/ValueSet/laboratory";

fn gender_status_profiles() -> [Value; 3] {
    [
        bundle_of_two_profiles(1, "1"),
        observation_bound("obs-a", GENDER),
        observation_bound("obs-b", STATUS),
    ]
}

async fn validate_with(
    sds: &[Value],
    resource: &Value,
    opts: ValidationOptions,
    terminology: Option<&dyn TerminologyProvider>,
) -> Vec<(ErrorKind, String)> {
    let validator = Validator::new(resolver(sds));
    let handlers = EffectHandlers {
        terminology,
        constraints: opts.slice_constraints.as_deref(),
        ..Default::default()
    };
    kinds(
        &validator
            .validate(resource, FhirVersion::R4, &opts, &handlers)
            .await,
    )
}

fn judged_opts() -> ValidationOptions {
    ValidationOptions {
        profiles: vec![profile_url("two-obs-bundle")],
        unknown_profile: UnknownProfilePolicy::Error,
        slice_binding_version: Some(FhirVersion::R4),
        slice_constraints: Some(Arc::new(PassAll)),
        fhir_version: FhirVersion::R4,
        ..Default::default()
    }
}

#[tokio::test]
async fn core_value_sets_are_available_for_the_offline_cases() {
    let tx = core_terminology(FhirVersion::R4);
    assert_eq!(
        tx.membership(
            GENDER,
            &CodedValue::Coding(coded_coding(GENDER_SYSTEM, "male"))
        )
        .await,
        Membership::InSet
    );
    assert_eq!(
        tx.membership(
            STATUS,
            &CodedValue::Coding(coded_coding(
                "http://hl7.org/fhir/observation-status",
                "final"
            ))
        )
        .await,
        Membership::InSet,
        "observation-status must be in the embedded core pack for these tests"
    );
}

fn coded_coding(system: &str, code: &str) -> Value {
    json!({ "system": system, "code": code })
}

/// `male` is an administrative gender and not an observation status, so the
/// entry belongs only in the gender slice. The status slice is then empty.
#[tokio::test]
async fn terminology_places_an_item_in_the_profile_whose_binding_holds() {
    let found = validate_with(
        &gender_status_profiles(),
        &bundle(&[observation(GENDER_SYSTEM, "male")]),
        judged_opts(),
        None,
    )
    .await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, ErrorKind::SliceCardinality);
    assert!(found[0].1.contains("min cardinality"), "{found:?}");
    assert!(found[0].1.contains("actual cardinality: '0'"), "{found:?}");
}

/// Two gender codes fill the gender slice twice and leave the status slice
/// empty: `max` and `min` both follow the membership terminology decided.
#[tokio::test]
async fn terminology_counts_items_in_the_slices_they_belong_to() {
    let found = validate_with(
        &gender_status_profiles(),
        &bundle(&[
            observation(GENDER_SYSTEM, "male"),
            observation(GENDER_SYSTEM, "female"),
        ]),
        judged_opts(),
        None,
    )
    .await;
    let cardinality: Vec<_> = found
        .iter()
        .filter(|(kind, _)| *kind == ErrorKind::SliceCardinality)
        .collect();
    assert_eq!(cardinality.len(), 2, "{found:?}");
    assert!(
        cardinality
            .iter()
            .any(|(_, m)| m.contains("max cardinality")),
        "{found:?}"
    );
    assert!(
        cardinality
            .iter()
            .any(|(_, m)| m.contains("min cardinality")),
        "{found:?}"
    );
}

/// Without a terminology source the bindings cannot be judged. The item is
/// counted in both slices, so `max` still applies, and `min` does not.
#[tokio::test]
async fn unknown_membership_does_not_fail_a_slice_minimum() {
    let opts = ValidationOptions {
        slice_binding_version: None,
        ..judged_opts()
    };
    let found = validate_with(
        &gender_status_profiles(),
        &bundle(&[observation(GENDER_SYSTEM, "male")]),
        opts,
        None,
    )
    .await;
    assert!(
        found
            .iter()
            .all(|(kind, _)| *kind != ErrorKind::SliceCardinality
                && *kind != ErrorKind::SliceAmbiguous),
        "{found:?}"
    );
}

/// A stub that holds the ValueSets places a LOINC code the way a terminology
/// server that holds LOINC would. 882-1 is in neither pregnancy set.
#[tokio::test]
async fn a_stub_places_loinc_codes_the_core_pack_cannot_expand() {
    let stub = StubTerminology::new()
        .with_set(EDD, &[(LOINC, "11778-8")])
        .with_set(OUTCOME, &[(LOINC, "11636-8")])
        .with_set(LAB, &[(LOINC, "882-1")]);
    let sds = [
        bundle_of_two_profiles(1, "*"),
        observation_bound("obs-a", EDD),
        observation_bound("obs-b", OUTCOME),
    ];
    let mut opts = judged_opts();
    opts.slice_terminology_provider = Some(Arc::new(stub));

    let edd = validate_with(
        &sds,
        &bundle(&[observation(LOINC, "11778-8")]),
        opts.clone(),
        None,
    )
    .await;
    assert_eq!(edd.len(), 1, "{edd:?}");
    assert_eq!(edd[0].0, ErrorKind::SliceCardinality);
    assert!(edd[0].1.contains("min cardinality"), "{edd:?}");

    let lab = validate_with(&sds, &bundle(&[observation(LOINC, "882-1")]), opts, None).await;
    let mins: Vec<_> = lab
        .iter()
        .filter(|(kind, message)| {
            *kind == ErrorKind::SliceCardinality && message.contains("min cardinality")
        })
        .collect();
    assert_eq!(mins.len(), 2, "{lab:?}");
}

/// When the stub holds both pregnancy sets, a code that is in both would be
/// ambiguous. A laboratory code is in neither, so it matches neither slice.
#[tokio::test]
async fn a_code_in_both_stub_sets_is_ambiguous() {
    let stub = StubTerminology::new()
        .with_set(EDD, &[(LOINC, "11778-8"), (LOINC, "shared")])
        .with_set(OUTCOME, &[(LOINC, "11636-8"), (LOINC, "shared")]);
    let sds = [
        bundle_of_two_profiles(0, "*"),
        observation_bound("obs-a", EDD),
        observation_bound("obs-b", OUTCOME),
    ];
    let mut opts = judged_opts();
    opts.slice_terminology_provider = Some(Arc::new(stub));
    let found = validate_with(&sds, &bundle(&[observation(LOINC, "shared")]), opts, None).await;
    assert_eq!(
        found,
        vec![(
            ErrorKind::SliceAmbiguous,
            "Bundle.entry.0 item matches more than one slice: 'a', 'b'".to_string()
        )]
    );
}

/// HTS answers `result: false` when it lacks the CodeSystem. That is unknown,
/// so the pregnancy slices' minima are not enforced and the item is not
/// reported as ambiguous.
#[tokio::test]
async fn a_code_in_a_system_the_source_lacks_is_unknown() {
    let stub = StubTerminology::new()
        .with_set(EDD, &[(LOINC, "11778-8")])
        .with_set(OUTCOME, &[(LOINC, "11636-8")])
        .lacking_system(LOINC);
    let sds = [
        bundle_of_two_profiles(1, "1"),
        observation_bound("obs-a", EDD),
        observation_bound("obs-b", OUTCOME),
    ];
    let mut opts = judged_opts();
    opts.slice_terminology_provider = Some(Arc::new(stub));
    let found = validate_with(&sds, &bundle(&[observation(LOINC, "11778-8")]), opts, None).await;
    assert!(
        found.iter().all(|(kind, _)| {
            *kind != ErrorKind::SliceCardinality && *kind != ErrorKind::SliceAmbiguous
        }),
        "{found:?}"
    );
}

/// An invariant that fails rules the item out of that profile's slice.
#[tokio::test]
async fn an_invariant_failure_rules_an_item_out_of_a_profile_slice() {
    let sds = [
        bundle_of_two_profiles(1, "1"),
        observation_with_invariant("obs-a", "a"),
        observation_with_invariant("obs-b", "b"),
    ];
    let mut opts = judged_opts();
    opts.slice_constraints = Some(Arc::new(CodeInvariant));
    let found = validate_with(
        &sds,
        &bundle(&[observation("http://example.org/cs", "a")]),
        opts,
        None,
    )
    .await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, ErrorKind::SliceCardinality);
    assert!(found[0].1.contains("min cardinality"), "{found:?}");
}

/// Two profiles whose invariants both hold on the same item: the item is in
/// both slices.
#[tokio::test]
async fn two_invariants_that_both_hold_make_the_item_ambiguous() {
    let sds = [
        bundle_of_two_profiles(0, "*"),
        observation_with_invariant("obs-a", "a"),
        observation_with_invariant("obs-b", "a"),
    ];
    let mut opts = judged_opts();
    opts.slice_constraints = Some(Arc::new(CodeInvariant));
    let found = validate_with(
        &sds,
        &bundle(&[observation("http://example.org/cs", "a")]),
        opts,
        None,
    )
    .await;
    assert_eq!(
        found,
        vec![(
            ErrorKind::SliceAmbiguous,
            "Bundle.entry.0 item matches more than one slice: 'a', 'b'".to_string()
        )]
    );
}

/// A binding discriminator consults the same terminology. An IG ValueSet the
/// stub holds fills the slice; one it does not hold leaves `min` unenforced.
#[tokio::test]
async fn a_binding_slice_asks_the_terminology_provider() {
    let sd = sd(
        "bound-category",
        "Observation",
        json!([
            { "id": "Observation.category", "path": "Observation.category",
              "slicing": { "discriminator": [{ "type": "value", "path": "$this" }], "rules": "open" } },
            { "id": "Observation.category:fromVs", "path": "Observation.category",
              "sliceName": "fromVs", "min": 1, "type": [{ "code": "CodeableConcept" }],
              "binding": { "strength": "required", "valueSet": LAB } }
        ]),
    );
    let mut overlay = SchemaRegistry::new();
    let conversion = convert_with(
        &sd,
        &ConvertOptions {
            binding_matchers: true,
            ..Default::default()
        },
    )
    .expect("converts");
    assert!(overlay.insert(conversion.schema));
    let resolver = Arc::new(CompositeResolver::new(vec![
        Arc::new(overlay),
        core_registry(FhirVersion::R4),
    ]));
    let resource = json!({
        "resourceType": "Observation", "status": "final",
        "code": { "text": "o" },
        "category": [coded(LOINC, "882-1")]
    });
    let stub = StubTerminology::new().with_set(LAB, &[(LOINC, "882-1")]);
    let opts = ValidationOptions {
        profiles: vec![profile_url("bound-category")],
        unknown_profile: UnknownProfilePolicy::Error,
        slice_terminology_provider: Some(Arc::new(stub)),
        slice_constraints: Some(Arc::new(PassAll)),
        fhir_version: FhirVersion::R4,
        ..Default::default()
    };
    let validator = Validator::new(resolver);
    let found = kinds(
        &validator
            .validate(
                &resource,
                FhirVersion::R4,
                &opts,
                &EffectHandlers::default(),
            )
            .await,
    );
    assert_eq!(found, vec![], "{found:?}");

    let unknown = ValidationOptions {
        slice_terminology_provider: Some(Arc::new(StubTerminology::new())),
        ..opts
    };
    let found = kinds(
        &validator
            .validate(
                &resource,
                FhirVersion::R4,
                &unknown,
                &EffectHandlers::default(),
            )
            .await,
    );
    assert!(
        found
            .iter()
            .all(|(kind, _)| *kind != ErrorKind::SliceCardinality),
        "{found:?}"
    );
}
