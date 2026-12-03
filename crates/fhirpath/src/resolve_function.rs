//! # FHIRPath `resolve()` Function
//!
//! Implements the FHIR-flavored FHIRPath `resolve()` function, which dereferences
//! a `Reference` (or a reference/canonical string) to the resource it points to.
//!
//! Resolution is **in-scope only** — it searches resources already available to the
//! evaluation context, with no external/database I/O:
//!
//! 1. `contained` resources of the resources in [`EvaluationContext::resources`]
//!    (matched by fragment `#id` or bare `id`).
//! 2. The context resources themselves, matched by relative `ResourceType/id`.
//! 3. An absolute reference (a URL or a URN) matches a context resource only
//!    when it equals the full URL that resource is known by (a Bundle entry's
//!    `fullUrl`, see [`EvaluationContext::set_resolution_full_urls`]), or when
//!    it is `<base>/Type/id` under the server's own base URL
//!    ([`EvaluationContext::set_local_base_url`]), which reads as `Type/id`.
//!    An absolute reference to any other server never picks a local resource
//!    by its trailing `Type/id` (#3214).
//!
//! When a `Type/id`-shaped reference (relative, or an absolute URL whose tail
//! is `Type/id`) cannot be resolved, a *typed stub* object
//! `{ resourceType: Type }`, carrying no data, is returned so that
//! type filters such as `resolve() is Observation` still behave correctly. Bare or
//! fragment references that cannot be resolved produce [`EvaluationResult::Empty`].
//!
//! A reference of any other shape (a non-FHIR URL, most canonical URLs) is
//! never matched by type and id and produces [`EvaluationResult::Empty`].

use crate::evaluator::EvaluationContext;
use helios_fhirpath_support::{
    EvaluationError, EvaluationResult, IntoEvaluationResult, TypeInfoResult,
};
use std::collections::HashMap;

/// Implementation of the FHIRPath `resolve()` function.
///
/// Operates on the invocation base, which may be a single `Reference`/string or a
/// collection of them. Each item is resolved independently and the results are
/// flattened, mirroring FHIRPath collection semantics.
pub fn resolve_function(
    invocation_base: &EvaluationResult,
    context: &EvaluationContext,
) -> Result<EvaluationResult, EvaluationError> {
    // Build the candidate pool once and reuse it for every reference being resolved.
    let candidates = build_candidate_pool(context);
    let scope = Scope {
        root: context.resolution_root.as_ref(),
        local_base: context.local_base_url.as_deref(),
    };

    match invocation_base {
        EvaluationResult::Empty => Ok(EvaluationResult::Empty),
        EvaluationResult::Collection { items, .. } => {
            let mut resolved = Vec::new();
            for item in items {
                match resolve_one_in(item, &candidates, scope) {
                    EvaluationResult::Empty => {}
                    other => resolved.push(other),
                }
            }
            match resolved.len() {
                0 => Ok(EvaluationResult::Empty),
                1 => Ok(resolved.into_iter().next().unwrap()),
                _ => Ok(EvaluationResult::Collection {
                    items: resolved,
                    has_undefined_order: false,
                    type_info: None,
                }),
            }
        }
        single => Ok(resolve_one_in(single, &candidates, scope)),
    }
}

/// What a reference is resolved relative to, besides the candidate pool.
#[derive(Clone, Copy, Default)]
struct Scope<'a> {
    /// The record under evaluation in a pooled scope (see [`ParsedReference::find`]).
    root: Option<&'a RecordIdentity>,
    /// The server's own base URL, if the context knows it.
    local_base: Option<&'a str>,
}

/// A single candidate resource available for resolution.
struct Candidate<'a> {
    resource_type: Option<String>,
    id: Option<String>,
    /// Whether this candidate came from a `contained` array (eligible for
    /// fragment / bare-id matching).
    is_contained: bool,
    /// For a contained resource, the `(resourceType, id)` of the top-level
    /// resource that contains it.
    container: Option<RecordIdentity>,
    /// For a top-level resource, the absolute URL it is known by.
    full_url: Option<&'a str>,
    value: EvaluationResult,
}

/// The `(resourceType, id)` of a top-level record.
type RecordIdentity = (Option<String>, Option<String>);

/// Flattens the context resources and their `contained` children into a pool of
/// candidates that can be matched against a reference.
///
/// `context.resources` is shared via `Arc` and survives cloning, so lambda bodies
/// (`where()`, `select()`, …) — which run in child contexts — still see the root
/// resources here. Without that sharing, `reference.where(resolve() is X)` would
/// resolve to nothing.
fn build_candidate_pool(context: &EvaluationContext) -> Vec<Candidate<'_>> {
    let mut candidates = Vec::new();
    for (index, resource) in context.resources.iter().enumerate() {
        let result = resource.to_evaluation_result();
        let full_url = context
            .resolution_full_urls
            .get(index)
            .and_then(|url| url.as_deref());
        collect_candidates(&result, None, full_url, &mut candidates);
    }
    candidates
}

/// Adds `value` (if it is a resource object) and its `contained` children to the pool.
/// `container` is `None` for a top-level resource and the identity of its
/// top-level ancestor for a contained one. `full_url` is the URL the
/// top-level resource is known by.
fn collect_candidates<'a>(
    value: &EvaluationResult,
    container: Option<&RecordIdentity>,
    full_url: Option<&'a str>,
    out: &mut Vec<Candidate<'a>>,
) {
    if let EvaluationResult::Object { map, .. } = value {
        let resource_type = string_field(map, "resourceType");
        let id = string_field(map, "id");
        let is_contained = container.is_some();
        let own_identity = (resource_type.clone(), id.clone());
        let children_container = container.unwrap_or(&own_identity).clone();
        // Only treat objects that look like resources (have a resourceType) as candidates.
        if resource_type.is_some() {
            out.push(Candidate {
                resource_type: resource_type.clone(),
                id: id.clone(),
                is_contained,
                container: container.cloned(),
                full_url: if is_contained { None } else { full_url },
                value: value.clone(),
            });
        }

        // Recurse into contained resources (one level is all FHIR allows, but
        // iterating defensively is cheap).
        if let Some(contained) = map.get("contained") {
            match contained {
                EvaluationResult::Collection { items, .. } => {
                    for item in items {
                        collect_candidates(item, Some(&children_container), None, out);
                    }
                }
                obj @ EvaluationResult::Object { .. } => {
                    collect_candidates(obj, Some(&children_container), None, out);
                }
                _ => {}
            }
        }
    }
}

/// Resolves a single reference item against the candidate pool.
#[cfg(test)]
fn resolve_one(item: &EvaluationResult, candidates: &[Candidate]) -> EvaluationResult {
    resolve_one_in(item, candidates, Scope::default())
}

/// [`resolve_one`] within `scope`: the record under evaluation of a pooled
/// scope (see [`ParsedReference::find`]) and the local base URL.
fn resolve_one_in(
    item: &EvaluationResult,
    candidates: &[Candidate],
    scope: Scope<'_>,
) -> EvaluationResult {
    let Some(reference) = extract_reference_string(item) else {
        return EvaluationResult::Empty;
    };

    let parsed = ParsedReference::parse(&reference, scope.local_base);

    if let Some(found) = parsed.find(candidates, scope.root) {
        return found.clone();
    }

    // Unresolved fallback: a typed stub for Type/id-shaped references so that
    // `resolve() is Type` continues to work.
    if let Some(resource_type) = parsed.target_type() {
        return typed_stub(resource_type);
    }

    EvaluationResult::Empty
}

/// Extracts the reference string from a `Reference` object (its `reference` field)
/// or from a bare string (canonical / already-a-reference-string).
fn extract_reference_string(item: &EvaluationResult) -> Option<String> {
    match item {
        EvaluationResult::String(s, _, _) => Some(s.clone()),
        EvaluationResult::Object { map, .. } => match map.get("reference") {
            Some(EvaluationResult::String(s, _, _)) => Some(s.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// A parsed FHIR reference, classified by form.
enum ParsedReference {
    /// `#id` fragment or bare `id` (no slash) — resolves only against contained resources.
    Fragment(String),
    /// Relative `ResourceType/id`.
    Typed { resource_type: String, id: String },
    /// An absolute URL or URN. It matches the resource whose full URL equals
    /// `url`; `local` is its `Type/id` when `url` is `<base>/Type/id` under the
    /// local base URL, and is then matched like a relative reference.
    /// `tail_type` is the type of its trailing `Type/id`, used only for the
    /// typed stub when nothing matches.
    Absolute {
        url: String,
        local: Option<(String, String)>,
        tail_type: Option<String>,
    },
    /// Anything else (a relative path whose tail is not `Type/id`, `Type/` with
    /// an empty id). It names no local resource and never resolves.
    Other,
}

impl ParsedReference {
    fn parse(reference: &str, local_base: Option<&str>) -> ParsedReference {
        if let Some(fragment) = reference.strip_prefix('#') {
            return ParsedReference::Fragment(fragment.to_string());
        }

        // `Type/id/_history/vid` names a version of `Type/id`.
        let reference = match reference.split_once("/_history/") {
            Some((unversioned, _version)) => unversioned,
            None => reference,
        };

        if is_absolute(reference) {
            return ParsedReference::Absolute {
                url: reference.to_string(),
                local: local_type_id(reference, local_base),
                tail_type: split_type_id(reference).map(|(resource_type, _)| resource_type),
            };
        }

        // Find the last `Type/id` pair.
        if let Some((resource_type, id)) = split_type_id(reference) {
            return ParsedReference::Typed { resource_type, id };
        }

        // No slash at all → a bare local id (contained reference, as in the FHIR
        // patient-container example where `reference` is just "1").
        if !reference.contains('/') {
            return ParsedReference::Fragment(reference.to_string());
        }

        ParsedReference::Other
    }

    /// The resource type implied by this reference, if any (used for the typed stub).
    fn target_type(&self) -> Option<&str> {
        match self {
            ParsedReference::Typed { resource_type, .. }
            | ParsedReference::Absolute {
                tail_type: Some(resource_type),
                ..
            } => Some(resource_type),
            _ => None,
        }
    }

    /// Finds the matching candidate, if any.
    ///
    /// A `#id` (or bare id) matches a resource contained in the record under
    /// evaluation (`root`), never one contained in another record of a pooled
    /// scope; without a root (a single-resource context) any contained one. A
    /// `Type/id` only matches a top-level resource of that type and id: a
    /// contained resource is addressed by `#id`, so another record's contained
    /// resource must not stand in for a real one. An absolute reference
    /// matches the top-level resource known by that full URL, else, under the
    /// local base URL, as `Type/id`; its trailing `Type/id` alone never
    /// matches, as it may name a resource on another server (#3214). A
    /// reference of any other shape matches nothing; in particular its last
    /// path segment is not compared with the `id` of resources of arbitrary
    /// type.
    fn find<'a>(
        &self,
        candidates: &'a [Candidate],
        root: Option<&RecordIdentity>,
    ) -> Option<&'a EvaluationResult> {
        match self {
            ParsedReference::Fragment(id) => candidates
                .iter()
                .find(|c| {
                    c.is_contained
                        && c.id.as_deref() == Some(id.as_str())
                        && root.is_none_or(|root| c.container.as_ref() == Some(root))
                })
                .map(|c| &c.value),
            ParsedReference::Typed { resource_type, id } => {
                find_typed(candidates, resource_type, id)
            }
            ParsedReference::Absolute { url, local, .. } => candidates
                .iter()
                .find(|c| !c.is_contained && c.full_url == Some(url.as_str()))
                .map(|c| &c.value)
                .or_else(|| {
                    local
                        .as_ref()
                        .and_then(|(resource_type, id)| find_typed(candidates, resource_type, id))
                }),
            ParsedReference::Other => None,
        }
    }
}

/// The top-level candidate of type `resource_type` and id `id`, if any.
fn find_typed<'a>(
    candidates: &'a [Candidate],
    resource_type: &str,
    id: &str,
) -> Option<&'a EvaluationResult> {
    candidates
        .iter()
        .find(|c| {
            !c.is_contained
                && c.resource_type.as_deref() == Some(resource_type)
                && c.id.as_deref() == Some(id)
        })
        .map(|c| &c.value)
}

/// Whether `reference` is absolute: a URL with a scheme (`https://…`) or a URN.
fn is_absolute(reference: &str) -> bool {
    reference.contains("://") || reference.starts_with("urn:")
}

/// The `(ResourceType, id)` an absolute `url` names on this server: `url` is
/// `<local_base>/Type/id`, with nothing between the base and `Type/id`.
fn local_type_id(url: &str, local_base: Option<&str>) -> Option<(String, String)> {
    let base = local_base?.trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let path = url.strip_prefix(base)?.strip_prefix('/')?;
    if path.matches('/').count() != 1 {
        return None;
    }
    split_type_id(path)
}

/// Splits a `ResourceType/id` reference (taking the final two segments of a path)
/// into `(ResourceType, id)`. Returns `None` unless the type segment looks like a
/// FHIR resource type (starts uppercase).
fn split_type_id(reference: &str) -> Option<(String, String)> {
    let mut segments = reference.rsplitn(3, '/');
    let id = segments.next()?;
    let resource_type = segments.next()?;
    if id.is_empty() || resource_type.is_empty() {
        return None;
    }
    // A FHIR resource type is a capitalized token without scheme separators.
    if !resource_type
        .chars()
        .next()
        .map(|c| c.is_ascii_uppercase())
        .unwrap_or(false)
    {
        return None;
    }
    Some((resource_type.to_string(), id.to_string()))
}

/// Builds a typed stub object `{ resourceType: Type }` carrying FHIR type info so
/// that `resolve() is Type` matches.
fn typed_stub(resource_type: &str) -> EvaluationResult {
    let mut map = HashMap::new();
    map.insert(
        "resourceType".to_string(),
        EvaluationResult::String(resource_type.to_string(), None, None),
    );
    EvaluationResult::Object {
        map,
        type_info: Some(TypeInfoResult::new("FHIR", resource_type)),
    }
}

/// Reads a string field from an object map.
fn string_field(map: &HashMap<String, EvaluationResult>, key: &str) -> Option<String> {
    match map.get(key) {
        Some(EvaluationResult::String(s, _, _)) => Some(s.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(s: &str) -> EvaluationResult {
        EvaluationResult::String(s.to_string(), None, None)
    }

    fn reference(r: &str) -> EvaluationResult {
        let mut map = HashMap::new();
        map.insert("reference".to_string(), string(r));
        EvaluationResult::Object {
            map,
            type_info: None,
        }
    }

    fn obj(pairs: &[(&str, EvaluationResult)]) -> EvaluationResult {
        let map = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        EvaluationResult::Object {
            map,
            type_info: None,
        }
    }

    /// Builds a candidate pool directly from EvaluationResult objects (bypassing
    /// FhirResource conversion) so the matching logic can be unit-tested in isolation.
    fn pool(roots: &[EvaluationResult]) -> Vec<Candidate<'static>> {
        let mut out = Vec::new();
        for root in roots {
            collect_candidates(root, None, None, &mut out);
        }
        out
    }

    /// [`pool`] for top-level resources known by a full URL (a Bundle entry's
    /// `fullUrl`).
    fn pool_with_urls(
        roots: &[(EvaluationResult, Option<&'static str>)],
    ) -> Vec<Candidate<'static>> {
        let mut out = Vec::new();
        for (root, full_url) in roots {
            collect_candidates(root, None, *full_url, &mut out);
        }
        out
    }

    fn resolve_under(
        item: &EvaluationResult,
        candidates: &[Candidate],
        local_base: &str,
    ) -> EvaluationResult {
        resolve_one_in(
            item,
            candidates,
            Scope {
                root: None,
                local_base: Some(local_base),
            },
        )
    }

    fn family(resolved: &EvaluationResult) -> Option<String> {
        match resolved {
            EvaluationResult::Object { map, .. } => string_field(map, "family"),
            _ => None,
        }
    }

    fn patient(id: &str, family: &str) -> EvaluationResult {
        obj(&[
            ("resourceType", string("Patient")),
            ("id", string(id)),
            ("family", string(family)),
        ])
    }

    #[test]
    fn resolves_bare_id_against_contained() {
        // Patient with a contained Organization/1, referenced by bare "1".
        let patient = obj(&[
            ("resourceType", string("Patient")),
            ("id", string("example-container")),
            (
                "contained",
                EvaluationResult::Collection {
                    items: vec![obj(&[
                        ("resourceType", string("Organization")),
                        ("id", string("1")),
                    ])],
                    has_undefined_order: false,
                    type_info: None,
                },
            ),
        ]);
        let candidates = pool(&[patient]);
        let resolved = resolve_one(&reference("1"), &candidates);
        match resolved {
            EvaluationResult::Object { map, .. } => {
                assert_eq!(
                    string_field(&map, "resourceType").as_deref(),
                    Some("Organization")
                );
                assert_eq!(string_field(&map, "id").as_deref(), Some("1"));
            }
            other => panic!("expected Organization object, got {other:?}"),
        }
    }

    #[test]
    fn resolves_fragment_against_contained() {
        let patient = obj(&[
            ("resourceType", string("Patient")),
            ("id", string("p")),
            (
                "contained",
                obj(&[
                    ("resourceType", string("Practitioner")),
                    ("id", string("pr1")),
                ]),
            ),
        ]);
        let candidates = pool(&[patient]);
        let resolved = resolve_one(&reference("#pr1"), &candidates);
        assert!(matches!(resolved, EvaluationResult::Object { .. }));
    }

    #[test]
    fn resolves_relative_reference_in_context() {
        let observation = obj(&[
            ("resourceType", string("Observation")),
            ("id", string("obs-1")),
        ]);
        let candidates = pool(&[observation]);
        let resolved = resolve_one(&reference("Observation/obs-1"), &candidates);
        match resolved {
            EvaluationResult::Object { map, .. } => {
                assert_eq!(string_field(&map, "id").as_deref(), Some("obs-1"));
            }
            other => panic!("expected Observation object, got {other:?}"),
        }
    }

    #[test]
    fn absolute_url_of_another_server_is_only_a_typed_stub() {
        let candidates = pool(&[patient("123", "LocalNotRemote")]);
        let remote = "https://other-hospital.example/fhir/Patient/123";
        for resolved in [
            resolve_one(&reference(remote), &candidates),
            resolve_one(&string(remote), &candidates),
            resolve_under(&reference(remote), &candidates, "https://hfs.example/fhir"),
        ] {
            assert_typed_stub(&resolved, "Patient");
        }
    }

    #[test]
    fn absolute_url_under_the_local_base_resolves_as_type_id() {
        let candidates = pool(&[patient("123", "Local")]);
        for base in ["https://hfs.example/fhir", "https://hfs.example/fhir/"] {
            let resolved = resolve_under(
                &reference("https://hfs.example/fhir/Patient/123"),
                &candidates,
                base,
            );
            assert_eq!(family(&resolved).as_deref(), Some("Local"), "base {base}");
        }
        let versioned = resolve_under(
            &reference("https://hfs.example/fhir/Patient/123/_history/2"),
            &candidates,
            "https://hfs.example/fhir",
        );
        assert_eq!(family(&versioned).as_deref(), Some("Local"));
    }

    #[test]
    fn missing_resource_under_the_local_base_is_a_typed_stub() {
        let resolved = resolve_under(
            &reference("https://hfs.example/fhir/Patient/missing"),
            &[],
            "https://hfs.example/fhir",
        );
        assert_typed_stub(&resolved, "Patient");
    }

    /// `resolved` is the data-free stub `{ resourceType }`, not a resource.
    fn assert_typed_stub(resolved: &EvaluationResult, resource_type: &str) {
        match resolved {
            EvaluationResult::Object { map, .. } => {
                assert_eq!(
                    string_field(map, "resourceType").as_deref(),
                    Some(resource_type)
                );
                assert_eq!(string_field(map, "id"), None);
                assert_eq!(family(resolved), None);
            }
            other => panic!("expected typed stub, got {other:?}"),
        }
    }

    #[test]
    fn absolute_url_only_shares_a_prefix_with_the_local_base() {
        let candidates = pool(&[patient("123", "Local")]);
        for url in [
            "https://hfs.example/fhir-other/Patient/123",
            "https://hfs.example/fhir/tenant-b/Patient/123",
            "http://hfs.example/fhir/Patient/123",
        ] {
            let resolved = resolve_under(&reference(url), &candidates, "https://hfs.example/fhir");
            assert_typed_stub(&resolved, "Patient");
        }
    }

    #[test]
    fn absolute_url_matching_a_full_url_resolves_without_a_base() {
        let candidates = pool_with_urls(&[
            (patient("123", "Local"), None),
            (
                patient("123", "Remote"),
                Some("https://other-hospital.example/fhir/Patient/123"),
            ),
            (
                patient("u1", "Uuid"),
                Some("urn:uuid:0c3151bd-1cbf-4d64-b04d-cd9187a4c6e0"),
            ),
        ]);
        let resolved = resolve_one(
            &reference("https://other-hospital.example/fhir/Patient/123"),
            &candidates,
        );
        assert_eq!(family(&resolved).as_deref(), Some("Remote"));
        let resolved = resolve_one(
            &reference("urn:uuid:0c3151bd-1cbf-4d64-b04d-cd9187a4c6e0"),
            &candidates,
        );
        assert_eq!(family(&resolved).as_deref(), Some("Uuid"));
        let relative = resolve_one(&reference("Patient/123"), &candidates);
        assert_eq!(family(&relative).as_deref(), Some("Local"));
    }

    #[test]
    fn full_url_match_wins_over_the_local_base() {
        let candidates = pool_with_urls(&[
            (patient("123", "ByTypeId"), None),
            (
                patient("123", "ByFullUrl"),
                Some("https://hfs.example/fhir/Patient/123"),
            ),
        ]);
        let resolved = resolve_under(
            &reference("https://hfs.example/fhir/Patient/123"),
            &candidates,
            "https://hfs.example/fhir",
        );
        assert_eq!(family(&resolved).as_deref(), Some("ByFullUrl"));
    }

    #[test]
    fn typed_stub_when_unresolved() {
        let candidates: Vec<Candidate> = Vec::new();
        let resolved = resolve_one(&reference("Observation/missing"), &candidates);
        match &resolved {
            EvaluationResult::Object { map, type_info } => {
                assert_eq!(
                    string_field(map, "resourceType").as_deref(),
                    Some("Observation")
                );
                assert_eq!(
                    type_info.as_ref().map(|t| t.name.as_str()),
                    Some("Observation")
                );
            }
            other => panic!("expected typed stub, got {other:?}"),
        }
        // The stub carries FHIR/Observation type info and a resourceType field, both
        // of which `is_of_type_with_context` consults — so `resolve() is Observation`
        // is satisfied (verified end-to-end via the CLI integration check).
    }

    #[test]
    fn unresolvable_bare_reference_is_empty() {
        let candidates: Vec<Candidate> = Vec::new();
        let resolved = resolve_one(&reference("nope"), &candidates);
        assert!(matches!(resolved, EvaluationResult::Empty));
    }

    #[test]
    fn untyped_reference_does_not_resolve_by_trailing_id() {
        let organization = obj(&[
            ("resourceType", string("Organization")),
            ("id", string("abc")),
        ]);
        let candidates = pool(&[organization]);
        for untyped in [
            "https://elsewhere.example/records/abc",
            "http://loinc.org/vs/abc",
            "records/abc",
            "abc/",
            "Organization/",
            "/abc",
        ] {
            let resolved = resolve_one(&reference(untyped), &candidates);
            assert!(
                matches!(resolved, EvaluationResult::Empty),
                "{untyped} resolved to {resolved:?}"
            );
            let resolved = resolve_one(&string(untyped), &candidates);
            assert!(
                matches!(resolved, EvaluationResult::Empty),
                "{untyped} (string) resolved to {resolved:?}"
            );
        }
    }

    #[test]
    fn untyped_reference_does_not_resolve_in_a_single_record_pool_with_root() {
        let organization = obj(&[
            ("resourceType", string("Organization")),
            ("id", string("abc")),
        ]);
        let candidates = pool(&[organization]);
        let root = (Some("Organization".to_string()), Some("abc".to_string()));
        let resolved = resolve_one_in(
            &reference("https://elsewhere.example/records/abc"),
            &candidates,
            Scope {
                root: Some(&root),
                local_base: None,
            },
        );
        assert!(matches!(resolved, EvaluationResult::Empty));
    }

    #[test]
    fn typed_reference_still_resolves_next_to_a_same_id_resource_of_another_type() {
        let organization = obj(&[
            ("resourceType", string("Organization")),
            ("id", string("abc")),
        ]);
        let patient = obj(&[("resourceType", string("Patient")), ("id", string("abc"))]);
        let candidates = pool(&[organization, patient]);
        let resolved = resolve_one(&reference("Patient/abc"), &candidates);
        match resolved {
            EvaluationResult::Object { map, .. } => {
                assert_eq!(
                    string_field(&map, "resourceType").as_deref(),
                    Some("Patient")
                );
            }
            other => panic!("expected Patient object, got {other:?}"),
        }
    }

    #[test]
    fn resolves_collection_of_references() {
        let patient = obj(&[
            ("resourceType", string("Patient")),
            ("id", string("p")),
            (
                "contained",
                EvaluationResult::Collection {
                    items: vec![
                        obj(&[
                            ("resourceType", string("Organization")),
                            ("id", string("1")),
                        ]),
                        obj(&[
                            ("resourceType", string("Organization")),
                            ("id", string("2")),
                        ]),
                    ],
                    has_undefined_order: false,
                    type_info: None,
                },
            ),
        ]);
        let candidates = pool(&[patient]);
        // Map resolve over each reference (the same flattening resolve_function performs).
        let out: Vec<EvaluationResult> = [reference("1"), reference("2")]
            .iter()
            .map(|r| resolve_one(r, &candidates))
            .collect();
        assert_eq!(out.len(), 2);
        assert!(
            out.iter()
                .all(|r| matches!(r, EvaluationResult::Object { .. }))
        );
        assert_eq!(
            out.iter()
                .filter_map(|r| match r {
                    EvaluationResult::Object { map, .. } => string_field(map, "id"),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            vec!["1".to_string(), "2".to_string()]
        );
    }
}
