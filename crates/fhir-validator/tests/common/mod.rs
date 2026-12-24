//! Shared fixture runner for the conformance-style suites.
//!
//! Fixture shape (upstream FHIR Schema contract, reused verbatim for the
//! Helios extended suite):
//! - the file's `schemas` map becomes the resolver, keyed by name/url
//! - each case validates `data` with the root schema auto-resolved from
//!   `data.resourceType`, plus the case's extra `schemas` as profiles
//! - the emitted error list must equal the expected `errors` (or `[]` when
//!   the key is absent) under exact ordered deep-equality
//! - `skip: true` cases are skipped; `focus: true` is ignored

use helios_fhir_validator::{
    FhirSchema, SchemaRegistry, UnknownProfilePolicy, ValidationOptions, Validator,
};
use serde::Deserialize;
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Deserialize)]
struct FixtureFile {
    #[allow(dead_code)]
    desc: Option<String>,
    schemas: serde_json::Map<String, Value>,
    tests: Vec<FixtureCase>,
}

#[derive(Deserialize)]
struct FixtureCase {
    desc: Option<String>,
    /// Extra profile schema names to layer on top of the auto-resolved root.
    #[serde(default)]
    schemas: Vec<String>,
    data: Value,
    /// Absent ⇒ the case must validate clean.
    errors: Option<Value>,
    #[serde(default)]
    skip: bool,
}

/// Runs every case in one fixture file; panics with a per-case diff report on
/// any mismatch.
pub fn run_fixture_file(sub: &str, name: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(sub)
        .join(name);
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read fixture {}: {e}", path.display()));
    let file: FixtureFile =
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("cannot parse fixture {name}: {e}"));

    // FHIR Schema fixtures omit `kind` and `type` on resource schemas. The
    // engine accepts a `resourceType` only when those fields name a resource
    // type (#3975), so fill them in for every type name the cases carry,
    // including nested `contained` and Bundle entries.
    let mut root_types = std::collections::HashSet::new();
    for case in &file.tests {
        collect_resource_types(&case.data, &mut root_types);
    }

    let mut registry = SchemaRegistry::new();
    for (key, def) in &file.schemas {
        let mut schema: FhirSchema = serde_json::from_value(def.clone())
            .unwrap_or_else(|e| panic!("fixture {name}: schema '{key}' failed to parse: {e}"));
        if root_types.contains(key.as_str()) {
            if schema.kind.is_none() {
                schema.kind = Some("resource".to_string());
            }
            if schema.type_.is_none() {
                schema.type_ = Some(key.clone());
            }
        }
        registry.insert_named(key.clone(), schema);
    }
    let validator = Validator::new(Arc::new(registry));

    let mut failures: Vec<String> = Vec::new();
    let mut ran = 0usize;
    for (i, case) in file.tests.iter().enumerate() {
        if case.skip {
            continue;
        }
        ran += 1;
        let desc = case.desc.clone().unwrap_or_else(|| format!("case #{i}"));
        let opts = ValidationOptions {
            profiles: case.schemas.clone(),
            // Fixtures never carry meta.profile, and unresolvable references
            // in fixtures are fixture bugs — surface them as errors.
            use_meta_profiles: true,
            unknown_profile: UnknownProfilePolicy::Error,
            ..Default::default()
        };
        let outcome = validator.validate_sync(&case.data, &opts);
        let actual = serde_json::to_value(&outcome.errors).expect("errors serialize");
        let expected = case.errors.clone().unwrap_or_else(|| Value::Array(vec![]));
        if actual != expected {
            failures.push(format!(
                "  ✗ {desc}\n    expected: {expected}\n    actual:   {actual}"
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "{name}: {}/{} cases failed:\n{}",
        failures.len(),
        ran,
        failures.join("\n")
    );
}

fn collect_resource_types(value: &Value, out: &mut std::collections::HashSet<String>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(resource_type)) = map.get("resourceType") {
                out.insert(resource_type.clone());
            }
            for child in map.values() {
                collect_resource_types(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_resource_types(item, out);
            }
        }
        _ => {}
    }
}
