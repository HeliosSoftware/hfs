//! Reference target types: the `refers` keyword (#3612).
//!
//! An element of type `Reference` or `CodeableReference` lists the resource
//! types it may point to (`ElementDefinition.type.targetProfile`, carried as
//! `refers`). The type a reference points to is written in the reference
//! itself — `Appointment/x`, or `Reference.type` — so it is compared with
//! that list here, with no lookup of the target.
//!
//! The check reports only what it can read with certainty, and stays silent
//! otherwise:
//!
//! - A reference that names no type is not judged: a contained reference
//!   (`#id`), a `urn:uuid:` / `urn:oid:` reference, a logical reference with
//!   only an `identifier`, or an absolute URL whose path does not end in a
//!   known resource type and an id.
//! - A target list is not judged when it allows any resource (`Resource` or
//!   another abstract type) or names a profile the resolver does not know,
//!   because the type that profile constrains is then unknown.
//!
//! Whether the target exists is not checked.

use super::errors::{self, ErrorKind};
use super::walk::WalkCtx;
use crate::resolver::SchemaResolver;
use crate::schema::{FhirSchema, kind};
use serde_json::Value;

const REFERENCE: &str = "Reference";
const CODEABLE_REFERENCE: &str = "CodeableReference";
/// Where the core resource types are published; `Reference.type` may give a
/// type as a bare name or as this URL.
const CORE_SD_PREFIX: &str = "http://hl7.org/fhir/StructureDefinition/";
/// Abstract types: a target list naming one allows every resource (or a
/// family of them the schema does not spell out), so it is not judged.
const ABSTRACT_TYPES: [&str; 4] = [
    "Resource",
    "DomainResource",
    "CanonicalResource",
    "MetadataResource",
];

/// Check the reference(s) in `data` against the element schema's `refers`.
pub(super) fn validate_reference_target(ctx: &mut WalkCtx<'_>, schema: &FhirSchema, data: &Value) {
    let Some(refers) = schema.refers.as_deref() else {
        return;
    };
    match schema.type_.as_deref() {
        Some(REFERENCE) => check_reference(ctx, refers, data),
        Some(CODEABLE_REFERENCE) => {
            if let Some(reference) = data.get("reference") {
                ctx.path.push_key("reference");
                check_reference(ctx, refers, reference);
                ctx.path.pop();
            }
        }
        // `canonical` targets are not written in the value.
        _ => {}
    }
}

fn check_reference(ctx: &mut WalkCtx<'_>, refers: &[String], reference: &Value) {
    let mut named: Vec<String> = Vec::with_capacity(2);
    if let Some(literal) = reference.get("reference").and_then(Value::as_str)
        && let Some(target) = literal_target_type(ctx.resolver, literal)
    {
        named.push(target);
    }
    if let Some(declared) = reference.get("type").and_then(Value::as_str)
        && let Some(target) = declared_target_type(declared)
        && !named.contains(&target)
    {
        named.push(target);
    }
    if named.is_empty() {
        return;
    }
    let Some(allowed) = allowed_target_types(ctx.resolver, refers) else {
        return;
    };
    for target in named {
        if !allowed.contains(&target) {
            ctx.error(
                ErrorKind::ReferenceTarget,
                errors::msg_reference_target(&target, &allowed),
            );
        }
    }
}

/// The resource types a `refers` list allows, or `None` when the list cannot
/// be judged (see the module docs).
fn allowed_target_types(resolver: &dyn SchemaResolver, refers: &[String]) -> Option<Vec<String>> {
    let mut allowed: Vec<String> = Vec::with_capacity(refers.len());
    for target in refers {
        let schema = resolver.resolve(target)?;
        if schema.kind.as_deref() != Some(kind::RESOURCE) {
            return None;
        }
        // A profile allows the type it constrains.
        let type_name = schema.type_.as_deref().or(schema.name.as_deref())?;
        if ABSTRACT_TYPES.contains(&type_name) {
            return None;
        }
        if !allowed.iter().any(|t| t == type_name) {
            allowed.push(type_name.to_string());
        }
    }
    Some(allowed)
}

/// The type `Reference.type` declares: a bare type name, or the core
/// StructureDefinition URL of one. Any other URL (a logical model) is not
/// judged.
fn declared_target_type(declared: &str) -> Option<String> {
    let name = declared.strip_prefix(CORE_SD_PREFIX).unwrap_or(declared);
    is_type_name(name).then(|| name.to_string())
}

/// The resource type a literal reference names, if it names one.
///
/// - Relative: `Type/id`, `Type/id/_history/vid`, and the conditional form
///   `Type?query` used in transactions. The type is taken as written, so a
///   type that does not exist is reported like one that is not allowed.
/// - Absolute (`scheme://…/Type/id[/_history/vid]`): only when `Type` is a
///   resource type the resolver knows, since any URL may be written here.
fn literal_target_type(resolver: &dyn SchemaResolver, literal: &str) -> Option<String> {
    if literal.starts_with('#') {
        return None;
    }
    // The conditional form first: its query may hold a URL of its own.
    if let Some((head, _query)) = literal.split_once('?')
        && !head.contains("://")
    {
        return is_type_name(head).then(|| head.to_string());
    }
    if !literal.contains("://") {
        let segments: Vec<&str> = literal.split('/').collect();
        let type_name = match segments.as_slice() {
            [type_name, id] if is_id(id) => type_name,
            [type_name, id, "_history", vid] if is_id(id) && is_id(vid) => type_name,
            _ => return None,
        };
        return is_type_name(type_name).then(|| type_name.to_string());
    }

    let (_scheme, rest) = literal.split_once("://")?;
    if rest.contains(['?', '#']) {
        return None;
    }
    let segments: Vec<&str> = rest.split('/').collect();
    let type_name = match segments.as_slice() {
        [_host, .., type_name, id, "_history", vid] if is_id(id) && is_id(vid) => type_name,
        [_host, .., type_name, id] if is_id(id) => type_name,
        _ => return None,
    };
    is_known_resource_type(resolver, type_name).then(|| type_name.to_string())
}

/// The shape of a FHIR type name. A `urn:` reference, a path, or a URL is
/// not one.
pub(crate) fn is_type_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_uppercase()) && chars.all(|c| c.is_ascii_alphanumeric())
}

/// The FHIR `id` shape: `[A-Za-z0-9\-\.]{1,64}`.
fn is_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
}

/// A concrete resource type known to the resolver. Profiles resolve by name
/// too (`ActualGroup`), so the schema has to be the type it names.
///
/// The same test decides whether a `resourceType` value is a resource type
/// (#3975): the registry also holds canonical URLs, datatype names, profile
/// names and, after the `|version` fallback, `Name|version`.
pub(crate) fn is_known_resource_type(resolver: &dyn SchemaResolver, name: &str) -> bool {
    is_type_name(name)
        && resolver.resolve(name).is_some_and(|schema| {
            schema.kind.as_deref() == Some(kind::RESOURCE)
                && schema.type_.as_deref() == Some(name)
                && schema.derivation.as_deref() != Some("constraint")
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ValidationOptions;
    use crate::engine::Validator;
    use crate::engine::errors::ValidationError;
    use helios_fhir::FhirVersion;
    use serde_json::json;

    fn target_errors(version: FhirVersion, resource: &Value) -> Vec<ValidationError> {
        Validator::new(crate::packs::core_registry(version))
            .validate_sync(resource, &ValidationOptions::default())
            .errors
            .into_iter()
            .filter(|e| e.kind == ErrorKind::ReferenceTarget)
            .collect()
    }

    fn observation(subject: Value) -> Value {
        json!({
            "resourceType": "Observation", "status": "final", "code": {"text": "demo"},
            "subject": subject
        })
    }

    /// The case from #3612: R5 `Observation.subject` does not allow an
    /// Appointment.
    #[cfg(feature = "R5")]
    #[test]
    fn disallowed_target_type_is_an_error() {
        let found = target_errors(
            FhirVersion::R5,
            &observation(json!({"reference": "Appointment/x"})),
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].path, "Observation.subject");
        assert_eq!(found[0].severity, crate::Severity::Error);
        assert!(
            found[0].message.starts_with(
                "a reference to Appointment is not allowed here; allowed target types are: Patient, Group, "
            ),
            "{}",
            found[0].message
        );
    }

    #[test]
    fn every_literal_form_is_read() {
        for reference in [
            "Appointment/x",
            "Appointment/x/_history/2",
            "http://example.org/fhir/Appointment/x",
            "https://example.org/a/b/Appointment/x/_history/2",
            "Appointment?identifier=http://example.org|1",
            // A type that does not exist is not an allowed type either.
            "Appointmnt/x",
        ] {
            let found = target_errors(
                FhirVersion::default(),
                &observation(json!({"reference": reference})),
            );
            assert_eq!(found.len(), 1, "{reference}: {found:?}");
        }
    }

    #[test]
    fn allowed_and_unjudgeable_references_pass() {
        for subject in [
            json!({"reference": "Patient/x"}),
            json!({"reference": "Patient/x/_history/2"}),
            json!({"reference": "http://example.org/fhir/Group/g1"}),
            json!({"reference": "Patient?identifier=http://example.org|1"}),
            json!({"reference": "Patient/x", "type": "Patient"}),
            json!({"type": "http://hl7.org/fhir/StructureDefinition/Patient",
                   "identifier": {"value": "1"}}),
            // No type is written in these.
            json!({"reference": "#p1"}),
            json!({"reference": "urn:uuid:0c3151bd-1cbf-4d64-b04d-cd9187a4c6e0"}),
            json!({"reference": "urn:oid:1.2.3.4"}),
            json!({"identifier": {"system": "http://example.org", "value": "1"}}),
            json!({"display": "Somebody"}),
            // An absolute URL that is not a FHIR resource address.
            json!({"reference": "http://example.org/people/42"}),
            json!({"reference": "http://example.org/Patient/x?download=1"}),
            json!({"type": "http://example.org/StructureDefinition/Person",
                   "identifier": {"value": "1"}}),
        ] {
            let found = target_errors(FhirVersion::default(), &observation(subject.clone()));
            assert!(found.is_empty(), "{subject}: {found:?}");
        }
    }

    #[test]
    fn reference_type_is_checked_too() {
        // A logical reference names its target only through `type`.
        let logical = observation(json!({"type": "Appointment", "identifier": {"value": "1"}}));
        assert_eq!(target_errors(FhirVersion::default(), &logical).len(), 1);

        // `type` and the literal disagreeing reports the one not allowed.
        let mixed = observation(json!({"reference": "Patient/x", "type": "Appointment"}));
        let found = target_errors(FhirVersion::default(), &mixed);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].message.contains("Appointment"));
    }

    #[test]
    fn repeating_references_are_checked_per_item() {
        let resource = json!({
            "resourceType": "Observation", "status": "final", "code": {"text": "demo"},
            "performer": [{"reference": "Practitioner/a"}, {"reference": "Appointment/x"}]
        });
        let found = target_errors(FhirVersion::default(), &resource);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].path, "Observation.performer.1");
    }

    /// A target list of `Resource` allows anything.
    #[test]
    fn any_resource_target_is_not_judged() {
        let resource = json!({
            "resourceType": "Provenance",
            "recorded": "2024-01-01T00:00:00Z",
            "target": [{"reference": "Appointment/x"}, {"reference": "Nonsense/y"}],
            "agent": [{"who": {"reference": "Practitioner/a"}}]
        });
        assert!(target_errors(FhirVersion::default(), &resource).is_empty());
    }

    /// R5 `CodeableReference`: the list sits on the element, the reference
    /// one level down.
    #[cfg(feature = "R5")]
    #[test]
    fn codeable_reference_targets_are_checked() {
        let encounter = |reason: Value| {
            json!({
                "resourceType": "Encounter", "status": "planned",
                "reason": [{"value": [reason]}]
            })
        };
        let ok = encounter(json!({"reference": {"reference": "Condition/c"}}));
        assert!(target_errors(FhirVersion::R5, &ok).is_empty());
        assert!(
            target_errors(
                FhirVersion::R5,
                &encounter(json!({"concept": {"text": "t"}}))
            )
            .is_empty()
        );

        let wrong = encounter(json!({"reference": {"reference": "Appointment/x"}}));
        let found = target_errors(FhirVersion::R5, &wrong);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].path, "Encounter.reason.0.value.0.reference");
    }

    /// A profile narrows the list, and a profile target allows the type the
    /// profile constrains. One the resolver cannot find is not judged.
    #[test]
    fn profile_layers_narrow_cooperatively() {
        use crate::resolver::SchemaRegistry;
        use std::sync::Arc;

        let schema = |v: Value| -> FhirSchema { serde_json::from_value(v).unwrap() };
        let mut registry = SchemaRegistry::new();
        for name in ["Patient", "Group", "Appointment"] {
            registry.insert(schema(json!({
                "url": format!("{CORE_SD_PREFIX}{name}"), "name": name, "type": name,
                "kind": "resource", "derivation": "specialization"
            })));
        }
        registry.insert(schema(json!({
            "url": "http://example.org/StructureDefinition/my-patient", "name": "MyPatient",
            "type": "Patient", "kind": "resource", "derivation": "constraint",
            "base": "Patient"
        })));
        registry.insert(schema(json!({
            "name": "Reference", "kind": "complex-type",
            "elements": {"reference": {"type": "string"}, "type": {"type": "uri"}}
        })));
        for name in ["string", "uri"] {
            registry.insert(schema(json!({"name": name, "kind": "primitive-type"})));
        }
        registry.insert(schema(json!({
            "name": "Thing", "type": "Thing", "kind": "resource",
            "elements": {
                "resourceType": {"type": "string"},
                "subject": {"type": "Reference", "refers": [
                    format!("{CORE_SD_PREFIX}Patient"), format!("{CORE_SD_PREFIX}Group")
                ]},
                "other": {"type": "Reference", "refers": [
                    "http://example.org/StructureDefinition/not-loaded"
                ]}
            }
        })));
        registry.insert(schema(json!({
            "url": "http://example.org/StructureDefinition/narrow-thing",
            "name": "NarrowThing", "type": "Thing", "kind": "resource",
            "derivation": "constraint", "base": "Thing",
            "elements": {"subject": {"type": "Reference", "refers": [
                "http://example.org/StructureDefinition/my-patient"
            ]}}
        })));
        let validator = Validator::new(Arc::new(registry));
        let errors = |resource: Value, profile: Option<&str>| {
            let opts = ValidationOptions {
                profiles: profile.iter().map(|p| p.to_string()).collect(),
                ..Default::default()
            };
            validator
                .validate_sync(&resource, &opts)
                .errors
                .into_iter()
                .filter(|e| e.kind == ErrorKind::ReferenceTarget)
                .collect::<Vec<_>>()
        };
        let thing = |field: &str, reference: &str| json!({"resourceType": "Thing", field: {"reference": reference}});
        let narrow = Some("http://example.org/StructureDefinition/narrow-thing");

        assert!(errors(thing("subject", "Group/g"), None).is_empty());
        assert!(errors(thing("subject", "Patient/p"), narrow).is_empty());
        // The base allows a Group; the profile does not.
        let found = errors(thing("subject", "Group/g"), narrow);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].message,
            "a reference to Group is not allowed here; allowed target types are: Patient"
        );
        // Both layers refuse an Appointment.
        assert_eq!(errors(thing("subject", "Appointment/a"), narrow).len(), 2);
        // The target profile is not loaded: nothing to compare with.
        assert!(errors(thing("other", "Appointment/a"), None).is_empty());
    }
}
