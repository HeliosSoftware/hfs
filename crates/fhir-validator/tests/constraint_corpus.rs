//! The core invariants, evaluated over the official FHIR example corpus
//! (feature `fhirpath`).
//!
//! `spec_examples.rs` sweeps the same corpus with structural validation
//! only. This file runs the deferred FHIRPath invariants over it and pins
//! which of them the engine fails to evaluate, and how:
//!
//! - **No example may carry an error-severity "could not be evaluated"
//!   issue.** An invariant whose expression raises an error on the resource
//!   is reported at the invariant's own severity (#3147), so in
//!   `HFS_VALIDATION_MODE=enforce` such an issue refuses the write. The
//!   published examples are valid resources: one of them refused that way is
//!   an engine defect, or an invariant the specification publishes with a
//!   defective expression (`DEFECTIVE_AS_PUBLISHED` in `fhirpath_effects.rs`).
//! - **The set of invariants reported as not evaluable is pinned** per
//!   version, with whether each is on that list. The test fails when an
//!   invariant joins the set, and when one leaves it: an entry of
//!   `DEFECTIVE_AS_PUBLISHED` that no example needs any more must be removed,
//!   and an invariant the engine now evaluates must leave the expectation
//!   here (#3163 tracks making them evaluate).
//!
//! Failed invariants are not asserted: some published examples do violate
//! the invariants they are subject to.
//!
//! Files over [`MAX_FILE_BYTES`] are skipped. The multi-megabyte definition
//! bundles take hours in a debug build, and the invariants that fail to
//! evaluate show on small resources, but for one that needs a file named
//! in its sweep. R6 is not swept: its corpus is
//! refreshed from the specification's build, so a pinned set would not hold.
//!
//! Run with: `cargo test -p helios-fhir-validator --features fhirpath --test constraint_corpus`

#![cfg(feature = "fhirpath")]

use helios_fhir::FhirVersion;
use helios_fhir_validator::fhirpath_effects::FhirPathConstraintEvaluator;
use helios_fhir_validator::packs::core_registry;
use helios_fhir_validator::{EffectHandlers, ErrorKind, Severity, ValidationOptions, Validator};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// Larger files are skipped (see the module docs).
const MAX_FILE_BYTES: u64 = 100_000;

/// A sweep that validated fewer resources than this did not see the corpus.
const MIN_RESOURCES: usize = 2000;

/// How the message of a not-evaluable issue marks an invariant that is on
/// `DEFECTIVE_AS_PUBLISHED`.
const DEFECTIVE_MARK: &str = "defective as published";

/// What the sweep observed for one invariant that was not evaluable.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum NotEvaluable {
    /// No resource can make the expression evaluate: it does not parse, or
    /// it calls a function the engine lacks.
    Never,
    /// The expression raises an error on valid data and is listed in
    /// `DEFECTIVE_AS_PUBLISHED`.
    DefectiveAsPublished,
}

/// `also` names files swept whatever their size.
async fn sweep(
    version: FhirVersion,
    version_dir: &str,
    also: &[&str],
    expected: &[(&str, NotEvaluable)],
) {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../fhir/tests/data/json")
        .join(version_dir);
    let validator = Validator::new(core_registry(version));
    let evaluator = FhirPathConstraintEvaluator::new();
    // dom-6 (a narrative is present) is suppressed as the server does by default.
    let suppress = vec!["dom-6".to_string()];
    let handlers = EffectHandlers {
        constraints: Some(&evaluator),
        suppress_constraints: &suppress,
        ..Default::default()
    };

    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("cannot read corpus dir {}: {e}", dir.display()))
        .map(|entry| entry.expect("readdir entry").path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    files.sort();

    let mut resources = 0usize;
    // Error-severity "could not be evaluated" issues: `file: message`.
    let mut refused: Vec<String> = Vec::new();
    // Invariant id -> how it was not evaluable, with one sample message.
    let mut observed: BTreeMap<(String, NotEvaluable), String> = BTreeMap::new();

    for path in &files {
        let small = std::fs::metadata(path).is_ok_and(|m| m.len() <= MAX_FILE_BYTES);
        let named = path
            .file_name()
            .is_some_and(|name| also.iter().any(|a| name == *a));
        if !small && !named {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let Ok(resource) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        if resource
            .get("resourceType")
            .and_then(|t| t.as_str())
            .is_none()
        {
            continue;
        }
        resources += 1;

        let issues = validator
            .validate(&resource, version, &ValidationOptions::default(), &handlers)
            .await;
        for issue in issues.iter().filter(|i| {
            i.kind == ErrorKind::FhirpathConstraint && i.message.contains("could not be evaluated")
        }) {
            let file = path.file_name().unwrap_or_default().to_string_lossy();
            if issue.severity == Severity::Error {
                if refused.len() < 20 {
                    refused.push(format!("{file}: {}", issue.message));
                }
                continue;
            }
            // exs-1 and opd-3 call a terminology operation. Whether that
            // works depends on the environment (`FHIRPATH_TERMINOLOGY_SERVER`),
            // so it is not part of what this test pins.
            if issue.message.to_lowercase().contains("terminology") {
                continue;
            }
            let id = issue
                .extra
                .get("constraint")
                .and_then(|c| c.as_str())
                .unwrap_or("?")
                .to_string();
            let how = if issue.message.contains(DEFECTIVE_MARK) {
                NotEvaluable::DefectiveAsPublished
            } else {
                NotEvaluable::Never
            };
            observed
                .entry((id, how))
                .or_insert_with(|| format!("{file}: {}", issue.message));
        }
    }

    assert!(
        resources >= MIN_RESOURCES,
        "{version_dir}: only {resources} resources swept from {}; the corpus is missing or short",
        dir.display()
    );
    assert!(
        refused.is_empty(),
        "{version_dir}: published examples carry an error-severity issue for an invariant that \
         raised an evaluation error; enforce mode would refuse them. Fix the evaluation, or, if \
         the published expression is the defect, list it in DEFECTIVE_AS_PUBLISHED \
         (fhirpath_effects.rs). First {}:\n{}",
        refused.len(),
        refused.join("\n")
    );

    let expected: BTreeSet<(String, NotEvaluable)> = expected
        .iter()
        .map(|(id, how)| (id.to_string(), how.clone()))
        .collect();
    let seen: BTreeSet<(String, NotEvaluable)> = observed.keys().cloned().collect();
    let new: Vec<String> = seen
        .difference(&expected)
        .map(|key| format!("{} ({:?}): {}", key.0, key.1, observed[key]))
        .collect();
    let gone: Vec<String> = expected
        .difference(&seen)
        .map(|(id, how)| format!("{id} ({how:?})"))
        .collect();
    assert!(
        new.is_empty() && gone.is_empty(),
        "{version_dir}: the invariants reported as not evaluable changed.\n\
         Not expected (add to this test once understood):\n  {}\n\
         Expected but not seen (remove from this test, and from DEFECTIVE_AS_PUBLISHED if \
         listed there):\n  {}",
        new.join("\n  "),
        gone.join("\n  ")
    );
}

#[cfg(feature = "R4")]
#[tokio::test]
async fn r4_core_invariants_over_the_spec_examples() {
    sweep(
        FhirVersion::R4,
        "R4",
        &[],
        &[
            ("dom-3", NotEvaluable::DefectiveAsPublished),
            ("txt-1", NotEvaluable::Never),
            ("txt-2", NotEvaluable::Never),
        ],
    )
    .await;
}

#[cfg(feature = "R4B")]
#[tokio::test]
async fn r4b_core_invariants_over_the_spec_examples() {
    sweep(
        FhirVersion::R4B,
        "R4B",
        // Over the size limit, and one of the few examples sdf-24 raises an
        // error on: a StructureDefinition with a CodeableReference element.
        &["careplan.profile.json"],
        &[
            ("dom-3", NotEvaluable::DefectiveAsPublished),
            ("sdf-24", NotEvaluable::DefectiveAsPublished),
            ("txt-1", NotEvaluable::Never),
            ("txt-2", NotEvaluable::Never),
        ],
    )
    .await;
}

#[cfg(feature = "R5")]
#[tokio::test]
async fn r5_core_invariants_over_the_spec_examples() {
    sweep(
        FhirVersion::R5,
        "R5",
        &[],
        &[
            ("eld-11", NotEvaluable::Never),
            ("txt-1", NotEvaluable::Never),
            ("txt-2", NotEvaluable::Never),
        ],
    )
    .await;
}
