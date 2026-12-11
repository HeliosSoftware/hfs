//! Referential integrity on write (#3609), configured by
//! `HFS_REFERENCE_POLICY` ([`ReferencePolicyConfig`]).
//!
//! By default HFS stores a literal reference as it was sent. A reference to a
//! resource that does not exist then stays unnoticed until someone creates a
//! resource under that id, and from that moment searches attribute the
//! referencing resource to it. The two switches are the
//! `CapabilityStatement.rest.resource.referencePolicy` codes of the same
//! names, and `/metadata` advertises the ones that are on:
//!
//! - `enforced`: a literal reference to a resource of this server
//!   (`Type/id`, `Type/id/_history/vid`, or the same under this server's own
//!   base URL) must name a resource that exists, is not deleted, and lives in
//!   **the request's own tenant**. A reference that cannot be resolved at all
//!   (a `urn:uuid:` that no entry of the same transaction carries, a
//!   conditional reference outside a transaction, a literal that is none of
//!   the forms above) is refused as well. A reference to another server is
//!   not looked at.
//! - `local`: a literal reference to another server (an absolute URL that is
//!   not under this server's base) is refused.
//!
//! A refused write answers `422` with one `OperationOutcome` issue per broken
//! reference, each naming the element that holds it
//! (`Encounter.serviceProvider`).
//!
//! # What is checked
//!
//! Create, update, patch, and every write entry of a batch or transaction.
//! A create or update is checked whole. A patch is checked for the references
//! it introduces: the ones whose literal the patch document itself carries.
//! A transaction is checked before any entry executes, so one broken
//! reference stores nothing; a reference to another entry of the bundle (its
//! `fullUrl`, or the `Type/id` an instance `PUT` entry writes) resolves, and
//! a reference to a resource the same bundle deletes does not.
//!
//! Logical references (`identifier` without `reference`), contained
//! references (`#id`) and canonicals are not literal references to another
//! resource and are left alone. Bulk ingestion (`$bulk-submit`) and deletes
//! are not checked: a delete can still leave a stored reference dangling.
//!
//! # Tenancy and scopes
//!
//! Every lookup is a read through the request's [`TenantExtractor`], so an id
//! that exists only in another tenant is a missing resource, and a write can
//! not be used to learn which ids another tenant holds.
//!
//! Inside the tenant the check answers whether a resource exists, which is
//! what a read of it answers. It is therefore judged as the same token's
//! read: a referenced type the token may neither read nor search refuses the
//! write with `403` before anything is looked up, and under a `patient/`
//! grant a resource outside the launch patient's compartment is answered
//! exactly as a missing one. Without a [`Principal`] (authentication
//! disabled) nothing is judged.
//!
//! # Which elements are references
//!
//! As the transaction resolver does, the walk takes a JSON object with a
//! string `reference` for a `Reference`, provided every key of the object is
//! one a `Reference` has. That leaves out the elements of other types that
//! are also named `reference` (`DetectedIssue.reference`,
//! `Immunization.education.reference`, `Expression.reference`), all of which
//! are URIs.
//!
//! The lookups run before the write, not inside it: a resource deleted
//! between the check and the write leaves the reference dangling, as a later
//! delete does.

use std::collections::{HashMap, HashSet};

use helios_auth::{FhirOperation, Principal, SmartScopePolicy};
use helios_persistence::core::{PatchFormat, ResourceStorage, SearchProvider};
use helios_persistence::error::{ResourceError, StorageError};
use serde_json::{Value, json};

use crate::config::ReferencePolicyConfig;
use crate::error::{RestError, RestResult};
use crate::extractors::TenantExtractor;
use crate::patient_compartment::PatientCompartment;
use crate::state::AppState;

/// How many broken references one refusal lists. A bundle can hold thousands.
const MAX_REPORTED: usize = 20;

/// The keys a `Reference` can have, with the `_`-prefixed siblings its
/// primitives' extensions use.
const REFERENCE_KEYS: [&str; 9] = [
    "id",
    "extension",
    "reference",
    "_reference",
    "type",
    "_type",
    "identifier",
    "display",
    "_display",
];

/// Elements whose value is not a `Reference` although it can consist of a
/// `reference` string alone: `Immunization.education`,
/// `MedicationKnowledge...storageGuideline`, and the usual homes of an
/// `Expression`.
const NOT_REFERENCE_PARENTS: [&str; 7] = [
    "education",
    "storageGuideline",
    "expression",
    "criteria",
    "valueExpression",
    "defaultValueExpression",
    "definitionExpression",
];

/// One literal reference found in a resource.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    /// The element holding it, as a FHIRPath expression.
    expression: String,
    literal: String,
}

/// Collects the literal references of `resource`.
fn collect(resource: &Value) -> Vec<Found> {
    fn visit(value: &Value, parent: &str, path: &mut String, out: &mut Vec<Found>) {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(literal)) = map.get("reference")
                    && !NOT_REFERENCE_PARENTS.contains(&parent)
                    && map.keys().all(|key| REFERENCE_KEYS.contains(&key.as_str()))
                {
                    out.push(Found {
                        expression: path.clone(),
                        literal: literal.clone(),
                    });
                }
                for (key, nested) in map {
                    let len = path.len();
                    if !path.is_empty() {
                        path.push('.');
                    }
                    path.push_str(key);
                    visit(nested, key, path, out);
                    path.truncate(len);
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    let len = path.len();
                    path.push_str(&format!("[{index}]"));
                    visit(item, parent, path, out);
                    path.truncate(len);
                }
            }
            _ => {}
        }
    }

    let mut out = Vec::new();
    let mut path = resource
        .get("resourceType")
        .and_then(Value::as_str)
        .unwrap_or("Resource")
        .to_string();
    let Value::Object(map) = resource else {
        return out;
    };
    for (key, nested) in map {
        let len = path.len();
        path.push('.');
        path.push_str(key);
        visit(nested, key, &mut path, &mut out);
        path.truncate(len);
    }
    out
}

/// What a reference literal points at.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// `#id`: a contained resource, or the container.
    Internal,
    /// A resource of this server: `Type/id`.
    Local { resource_type: String, id: String },
    /// `urn:uuid:` or `urn:oid:`, which only another entry of the same
    /// transaction can resolve.
    Urn,
    /// `Type?criteria`, which only a transaction resolves.
    Conditional,
    /// An absolute URL that is not under this server's base.
    External,
    /// None of the above.
    Malformed,
}

impl Target {
    fn key(&self) -> Option<String> {
        match self {
            Target::Local { resource_type, id } => Some(format!("{resource_type}/{id}")),
            _ => None,
        }
    }
}

fn is_type_name(value: &str) -> bool {
    value.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && value.chars().all(|c| c.is_ascii_alphanumeric())
}

fn is_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}

/// Reads `Type/id` or `Type/id/_history/vid`.
fn parse_relative(value: &str) -> Option<(String, String)> {
    let mut parts = value.split('/');
    let resource_type = parts.next()?;
    let id = parts.next()?;
    match (parts.next(), parts.next(), parts.next()) {
        (None, _, _) => {}
        (Some("_history"), Some(version), None) if is_id(version) => {}
        _ => return None,
    }
    (is_type_name(resource_type) && is_id(id)).then(|| (resource_type.to_string(), id.to_string()))
}

/// Classifies `literal`. `own_base` is this server's base for the request's
/// tenant, without a trailing slash.
fn classify(literal: &str, own_base: &str) -> Target {
    if literal.starts_with('#') {
        return Target::Internal;
    }
    let relative = literal
        .strip_prefix(own_base)
        .and_then(|rest| rest.strip_prefix('/'));
    let has_scheme = literal.split_once(':').is_some_and(|(scheme, _)| {
        scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    });
    let candidate = match relative {
        Some(relative) => relative,
        None if has_scheme => {
            return if literal.starts_with("urn:") {
                Target::Urn
            } else {
                Target::External
            };
        }
        None => literal,
    };
    if let Some((resource_type, id)) = parse_relative(candidate) {
        return Target::Local { resource_type, id };
    }
    match candidate.split_once('?') {
        Some((head, query)) if is_type_name(head) && !query.is_empty() => Target::Conditional,
        _ => Target::Malformed,
    }
}

/// What the request's tenant holds under a `Type/id`, as the caller may know
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lookup {
    Found,
    /// Not there, deleted, or outside the caller's patient compartment.
    Missing,
    /// The caller may neither read nor search the type. Nothing was looked
    /// up.
    Forbidden,
}

/// What a transaction itself settles about its entries' references.
#[derive(Debug, Default)]
pub(crate) struct BundleScope {
    /// The `fullUrl` of every entry that writes a resource.
    full_urls: HashSet<String>,
    /// `Type/id` of every resource an instance `PUT` entry writes.
    written: HashSet<String>,
    /// `Type/id` of every resource an instance `DELETE` entry removes.
    deleted: HashSet<String>,
}

impl BundleScope {
    /// An entry that creates or updates a resource, known in the bundle by
    /// `full_url`.
    pub(crate) fn writes_full_url(&mut self, full_url: &str) {
        self.full_urls.insert(full_url.to_string());
    }

    /// An instance `PUT` entry.
    pub(crate) fn writes(&mut self, resource_type: &str, id: &str) {
        self.written.insert(format!("{resource_type}/{id}"));
    }

    /// An instance `DELETE` entry.
    pub(crate) fn deletes(&mut self, resource_type: &str, id: &str) {
        self.deleted.insert(format!("{resource_type}/{id}"));
    }
}

/// One write whose references are checked.
pub(crate) struct Write<'a> {
    pub(crate) resource_type: &'a str,
    /// The id the write stores under, when the client names it.
    pub(crate) id: Option<&'a str>,
    pub(crate) content: &'a Value,
    /// Names the write in a refusal that covers several (`Entry 3`).
    pub(crate) label: Option<String>,
}

/// A broken reference.
#[derive(Debug)]
struct Broken {
    code: &'static str,
    expression: String,
    text: String,
}

fn outcome(broken: &[Broken]) -> Value {
    let mut issues: Vec<Value> = broken
        .iter()
        .take(MAX_REPORTED)
        .map(|b| {
            json!({
                "severity": "error",
                "code": b.code,
                "details": {"text": b.text},
                "expression": [b.expression],
            })
        })
        .collect();
    if broken.len() > MAX_REPORTED {
        issues.push(json!({
            "severity": "information",
            "code": "informational",
            "details": {"text": format!(
                "{} more references were refused and are not listed",
                broken.len() - MAX_REPORTED
            )},
        }));
    }
    json!({"resourceType": "OperationOutcome", "issue": issues})
}

/// Judges one reference. `lookups` holds an answer for every local target
/// the caller resolved; a local target without one passes.
fn judge(
    policy: ReferencePolicyConfig,
    found: &Found,
    target: &Target,
    own: Option<&str>,
    scope: Option<&BundleScope>,
    lookups: &HashMap<String, Lookup>,
    label: Option<&str>,
) -> Option<Broken> {
    let literal = &found.literal;
    let (code, why) = match target {
        Target::Internal => return None,
        Target::External if policy.local => (
            "business-rule",
            "points to another server, and this server stores references to its own resources \
             only (HFS_REFERENCE_POLICY=local)"
                .to_string(),
        ),
        Target::External => return None,
        _ if !policy.enforced => return None,
        Target::Local { .. } => {
            let key = target.key().expect("a local target has a key");
            if own == Some(key.as_str()) {
                return None;
            }
            if let Some(scope) = scope {
                if scope.deleted.contains(&key) {
                    return Some(broken(
                        found,
                        label,
                        "not-found",
                        "names a resource this bundle deletes",
                    ));
                }
                if scope.written.contains(&key) {
                    return None;
                }
            }
            match lookups.get(&key) {
                Some(Lookup::Missing) => (
                    "not-found",
                    "does not resolve to a resource in this tenant".to_string(),
                ),
                Some(Lookup::Forbidden) => (
                    "forbidden",
                    format!(
                        "cannot be checked: the token may not read {}",
                        key.split('/').next().unwrap_or_default()
                    ),
                ),
                Some(Lookup::Found) | None => return None,
            }
        }
        Target::Urn => {
            // The transaction executors rewrite `urn:uuid:` only.
            if literal.starts_with("urn:uuid:")
                && scope.is_some_and(|scope| scope.full_urls.contains(literal))
            {
                return None;
            }
            (
                "not-found",
                if scope.is_some() {
                    "matches the fullUrl of no entry that writes a resource in this bundle"
                        .to_string()
                } else {
                    "can only be resolved against the entries of a transaction".to_string()
                },
            )
        }
        Target::Conditional => (
            "not-found",
            "is a conditional reference, which only a transaction resolves".to_string(),
        ),
        Target::Malformed => (
            "value",
            "is not a reference this server can resolve (expected [type]/[id])".to_string(),
        ),
    };
    Some(broken(found, label, code, &why))
}

fn broken(found: &Found, label: Option<&str>, code: &'static str, why: &str) -> Broken {
    let prefix = label.map(|label| format!("{label}: ")).unwrap_or_default();
    Broken {
        code,
        expression: found.expression.clone(),
        text: format!(
            "{prefix}{}: reference '{}' {why}",
            found.expression, found.literal
        ),
    }
}

/// Checks the references of writes against the request's tenant.
pub(crate) struct ReferenceGuard<'a, S> {
    state: &'a AppState<S>,
    tenant: &'a TenantExtractor,
    principal: Option<&'a Principal>,
    policy: ReferencePolicyConfig,
    own_base: String,
}

impl<'a, S> ReferenceGuard<'a, S>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    /// The guard for a request, or `None` when `HFS_REFERENCE_POLICY` is off
    /// and there is nothing to check.
    pub(crate) fn for_request(
        state: &'a AppState<S>,
        tenant: &'a TenantExtractor,
        principal: Option<&'a Principal>,
    ) -> Option<Self> {
        let policy = state.config().reference_policy;
        (!policy.is_off()).then(|| Self {
            state,
            tenant,
            principal,
            policy,
            own_base: state
                .public_base_url_for_request(tenant)
                .trim_end_matches('/')
                .to_string(),
        })
    }

    /// The compartment a lookup of `resource_type` is confined to, or `None`
    /// when the token may neither read nor search the type.
    fn grant(&self, resource_type: &str) -> Option<PatientCompartment> {
        let Some(principal) = self.principal else {
            return Some(PatientCompartment::unconfined());
        };
        [FhirOperation::Read, FhirOperation::Search]
            .into_iter()
            .find_map(|operation| SmartScopePolicy::check(principal, resource_type, operation).ok())
            .map(|scope| PatientCompartment::from_access_scope(Some(&scope)))
    }

    /// Looks every key of `targets` (`Type/id`) up once.
    async fn resolve(&self, targets: HashSet<String>) -> RestResult<HashMap<String, Lookup>> {
        let mut grants: HashMap<String, Option<PatientCompartment>> = HashMap::new();
        let mut lookups = HashMap::with_capacity(targets.len());
        for key in targets {
            let (resource_type, id) = key.split_once('/').expect("keys are Type/id");
            let grant = grants
                .entry(resource_type.to_string())
                .or_insert_with(|| self.grant(resource_type));
            let lookup = match grant {
                None => Lookup::Forbidden,
                Some(compartment) => {
                    let read = self
                        .state
                        .storage()
                        .read(self.tenant.context(), resource_type, id)
                        .await;
                    match read {
                        Ok(Some(stored))
                            if compartment.is_member(
                                || {
                                    self.state
                                        .storage()
                                        .search_param_registry(self.tenant.context())
                                },
                                stored.fhir_version(),
                                stored.content(),
                            ) =>
                        {
                            Lookup::Found
                        }
                        Ok(_) | Err(StorageError::Resource(ResourceError::Gone { .. })) => {
                            Lookup::Missing
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            };
            lookups.insert(key, lookup);
        }
        Ok(lookups)
    }

    /// The local targets among `literals` that a lookup has to settle.
    fn pending<'l>(
        &self,
        literals: impl Iterator<Item = &'l str>,
        scope: Option<&BundleScope>,
    ) -> HashSet<String> {
        if !self.policy.enforced {
            return HashSet::new();
        }
        literals
            .filter_map(|literal| classify(literal, &self.own_base).key())
            .filter(|key| {
                !scope
                    .is_some_and(|scope| scope.written.contains(key) || scope.deleted.contains(key))
            })
            .collect()
    }

    /// Checks every reference of `writes`. `scope` is given for a
    /// transaction, whose entries may refer to each other.
    pub(crate) async fn check(
        &self,
        writes: &[Write<'_>],
        scope: Option<&BundleScope>,
    ) -> RestResult<()> {
        let found: Vec<(&Write<'_>, Vec<Found>)> = writes
            .iter()
            .map(|write| (write, collect(write.content)))
            .collect();
        let lookups = self
            .resolve(
                self.pending(
                    found
                        .iter()
                        .flat_map(|(_, refs)| refs.iter().map(|r| r.literal.as_str())),
                    scope,
                ),
            )
            .await?;
        let mut all = Vec::new();
        for (write, refs) in &found {
            let own = write.id.map(|id| format!("{}/{id}", write.resource_type));
            for reference in refs {
                let target = classify(&reference.literal, &self.own_base);
                all.extend(judge(
                    self.policy,
                    reference,
                    &target,
                    own.as_deref(),
                    scope,
                    &lookups,
                    write.label.as_deref(),
                ));
            }
        }
        refusal(all)
    }

    /// Checks one write outside a transaction.
    pub(crate) async fn check_one(
        &self,
        resource_type: &str,
        id: Option<&str>,
        content: &Value,
    ) -> RestResult<()> {
        self.check(
            &[Write {
                resource_type,
                id,
                content,
                label: None,
            }],
            None,
        )
        .await
    }

    /// Resolves what the patch documents of a request can introduce, ahead
    /// of the patches being applied. A transaction applies them inside its
    /// storage transaction, where nothing can be looked up.
    pub(crate) async fn introduced_by<'p>(
        &self,
        patches: impl IntoIterator<Item = &'p PatchFormat>,
        scope: Option<BundleScope>,
    ) -> RestResult<IntroducedReferences> {
        let mut literals = HashSet::new();
        for patch in patches {
            let (PatchFormat::JsonPatch(document)
            | PatchFormat::FhirPathPatch(document)
            | PatchFormat::MergePatch(document)) = patch;
            strings(document, &mut literals);
        }
        let lookups = self
            .resolve(self.pending(literals.iter().map(String::as_str), scope.as_ref()))
            .await?;
        Ok(IntroducedReferences {
            policy: self.policy,
            own_base: self.own_base.clone(),
            literals,
            lookups,
            scope,
        })
    }

    /// Checks the references `patch` introduces into `candidate`.
    pub(crate) async fn check_patch(
        &self,
        patch: &PatchFormat,
        resource_type: &str,
        candidate: &Value,
    ) -> RestResult<()> {
        self.introduced_by([patch], None)
            .await?
            .check(resource_type, candidate)
    }
}

/// Checks one create or update against `HFS_REFERENCE_POLICY`. `id` is the
/// id the write stores under, when the client names it.
pub(crate) async fn check_write<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    principal: Option<&Principal>,
    resource_type: &str,
    id: Option<&str>,
    content: &Value,
) -> RestResult<()>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    match ReferenceGuard::for_request(state, tenant, principal) {
        Some(guard) => guard.check_one(resource_type, id, content).await,
        None => Ok(()),
    }
}

/// Checks the references `patch` introduces into `candidate` against
/// `HFS_REFERENCE_POLICY`.
pub(crate) async fn check_patch<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    principal: Option<&Principal>,
    patch: &PatchFormat,
    resource_type: &str,
    candidate: &Value,
) -> RestResult<()>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    match ReferenceGuard::for_request(state, tenant, principal) {
        Some(guard) => guard.check_patch(patch, resource_type, candidate).await,
        None => Ok(()),
    }
}

/// Every string of a patch document: a reference a patch introduces is one
/// of them, whichever way the patch writes it.
fn strings(value: &Value, out: &mut HashSet<String>) {
    match value {
        Value::String(text) => {
            out.insert(text.clone());
        }
        Value::Array(items) => items.iter().for_each(|item| strings(item, out)),
        Value::Object(map) => map.values().for_each(|nested| strings(nested, out)),
        _ => {}
    }
}

fn refusal(broken: Vec<Broken>) -> RestResult<()> {
    if broken.is_empty() {
        return Ok(());
    }
    // A type the token may not read is an authorization refusal, and says
    // nothing about the references that were looked up.
    if let Some(forbidden) = broken.iter().find(|b| b.code == "forbidden") {
        return Err(RestError::Forbidden {
            message: forbidden.text.clone(),
        });
    }
    Err(RestError::ValidationFailed {
        outcome: outcome(&broken),
    })
}

/// The references the patch documents of a request can introduce, already
/// looked up, so a patched candidate can be judged without storage.
pub(crate) struct IntroducedReferences {
    policy: ReferencePolicyConfig,
    own_base: String,
    literals: HashSet<String>,
    lookups: HashMap<String, Lookup>,
    scope: Option<BundleScope>,
}

impl IntroducedReferences {
    /// Judges the references of `candidate` that a patch document carries.
    /// A reference the stored resource already held is not looked at.
    pub(crate) fn check(&self, resource_type: &str, candidate: &Value) -> RestResult<()> {
        let own = candidate
            .get("id")
            .and_then(Value::as_str)
            .map(|id| format!("{resource_type}/{id}"));
        let broken = collect(candidate)
            .iter()
            .filter(|found| self.literals.contains(&found.literal))
            .filter_map(|found| {
                judge(
                    self.policy,
                    found,
                    &classify(&found.literal, &self.own_base),
                    own.as_deref(),
                    self.scope.as_ref(),
                    &self.lookups,
                    None,
                )
            })
            .collect();
        refusal(broken)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://fhir.example/acme";

    fn local(resource_type: &str, id: &str) -> Target {
        Target::Local {
            resource_type: resource_type.to_string(),
            id: id.to_string(),
        }
    }

    #[test]
    fn a_literal_is_classified_by_its_form() {
        for (literal, expected) in [
            ("Patient/1", local("Patient", "1")),
            ("Patient/1/_history/3", local("Patient", "1")),
            ("https://fhir.example/acme/Patient/1", local("Patient", "1")),
            ("#p1", Target::Internal),
            ("#", Target::Internal),
            ("urn:uuid:4a8c7d2e-0000-4000-8000-000000000001", Target::Urn),
            ("urn:oid:1.2.3", Target::Urn),
            ("Patient?identifier=a|b", Target::Conditional),
            ("https://other.example/fhir/Patient/1", Target::External),
            // Another tenant of this server is not this tenant.
            ("https://fhir.example/other/Patient/1", Target::External),
            ("https://fhir.example/acmePatient/1", Target::External),
            ("Patient", Target::Malformed),
            ("Patient/", Target::Malformed),
            ("patient/1", Target::Malformed),
            ("Patient/a b", Target::Malformed),
            ("Patient/1/_history", Target::Malformed),
            ("Patient/1/extra/2", Target::Malformed),
            ("", Target::Malformed),
        ] {
            assert_eq!(classify(literal, BASE), expected, "{literal:?}");
        }
    }

    #[test]
    fn references_are_found_with_the_element_that_holds_them() {
        let resource = json!({
            "resourceType": "Observation",
            "subject": {"reference": "Patient/1", "display": "A"},
            "performer": [{"reference": "Practitioner/2"}, {"identifier": {"value": "x"}}],
            "contained": [{"resourceType": "Specimen", "id": "s", "subject": {"reference": "Patient/3"}}],
            "specimen": {"reference": "#s"},
            "extension": [{"url": "u", "valueReference": {"reference": "Group/4", "type": "Group"}}],
        });
        let mut found: Vec<(String, String)> = collect(&resource)
            .into_iter()
            .map(|f| (f.expression, f.literal))
            .collect();
        found.sort();
        assert_eq!(
            found,
            [
                ("Observation.contained[0].subject", "Patient/3"),
                ("Observation.extension[0].valueReference", "Group/4"),
                ("Observation.performer[0]", "Practitioner/2"),
                ("Observation.specimen", "#s"),
                ("Observation.subject", "Patient/1"),
            ]
            .map(|(e, l)| (e.to_string(), l.to_string()))
        );
    }

    /// `reference` is also the name of URI elements that are not references.
    #[test]
    fn an_element_named_reference_that_is_not_a_reference_is_left_alone() {
        for resource in [
            json!({"resourceType": "DetectedIssue", "status": "final", "reference": "http://x"}),
            json!({"resourceType": "Immunization", "education": [{"reference": "http://x"}]}),
            json!({"resourceType": "PlanDefinition", "action": [{"condition": [{
                "kind": "applicability",
                "expression": {"reference": "http://x"}
            }]}]}),
            json!({"resourceType": "Measure", "group": [{"population": [{
                "criteria": {"language": "text/cql", "reference": "http://x"}
            }]}]}),
            json!({"resourceType": "Claim", "related": [{"reference": {"value": "x"}}]}),
        ] {
            assert_eq!(collect(&resource), [], "{resource}");
        }
    }

    fn found(literal: &str) -> Found {
        Found {
            expression: "Encounter.serviceProvider".to_string(),
            literal: literal.to_string(),
        }
    }

    fn verdict(
        policy: ReferencePolicyConfig,
        literal: &str,
        scope: Option<&BundleScope>,
        lookups: &[(&str, Lookup)],
    ) -> Option<&'static str> {
        let lookups = lookups
            .iter()
            .map(|(key, lookup)| (key.to_string(), *lookup))
            .collect();
        judge(
            policy,
            &found(literal),
            &classify(literal, BASE),
            Some("Encounter/self"),
            scope,
            &lookups,
            None,
        )
        .map(|b| b.code)
    }

    const ENFORCED: ReferencePolicyConfig = ReferencePolicyConfig {
        enforced: true,
        local: false,
    };
    const LOCAL: ReferencePolicyConfig = ReferencePolicyConfig {
        enforced: false,
        local: true,
    };

    #[test]
    fn enforced_refuses_what_does_not_resolve() {
        let missing = [("Organization/1", Lookup::Missing)];
        let present = [("Organization/1", Lookup::Found)];
        assert_eq!(
            verdict(ENFORCED, "Organization/1", None, &missing),
            Some("not-found")
        );
        assert_eq!(verdict(ENFORCED, "Organization/1", None, &present), None);
        assert_eq!(
            verdict(
                ENFORCED,
                "Organization/1",
                None,
                &[("Organization/1", Lookup::Forbidden)]
            ),
            Some("forbidden")
        );
        // A resource may refer to itself, also on the PUT that creates it.
        assert_eq!(verdict(ENFORCED, "Encounter/self", None, &[]), None);
        assert_eq!(verdict(ENFORCED, "#org", None, &[]), None);
        assert_eq!(
            verdict(ENFORCED, "urn:uuid:a", None, &[]),
            Some("not-found")
        );
        assert_eq!(
            verdict(ENFORCED, "Organization?name=a", None, &[]),
            Some("not-found")
        );
        assert_eq!(verdict(ENFORCED, "nonsense", None, &[]), Some("value"));
        // Another server is `local`'s business.
        assert_eq!(
            verdict(ENFORCED, "https://other.example/Org/1", None, &[]),
            None
        );
    }

    #[test]
    fn local_refuses_another_server_and_nothing_else() {
        assert_eq!(
            verdict(
                LOCAL,
                "https://other.example/fhir/Organization/1",
                None,
                &[]
            ),
            Some("business-rule")
        );
        for literal in [
            "Organization/1",
            "urn:uuid:a",
            "nonsense",
            "Organization?name=a",
        ] {
            assert_eq!(
                verdict(LOCAL, literal, None, &[("Organization/1", Lookup::Missing)]),
                None,
                "{literal}"
            );
        }
    }

    #[test]
    fn a_transaction_resolves_references_to_its_own_entries() {
        let mut scope = BundleScope::default();
        scope.writes_full_url("urn:uuid:a");
        scope.writes("Organization", "put");
        scope.deletes("Organization", "gone");
        assert_eq!(verdict(ENFORCED, "urn:uuid:a", Some(&scope), &[]), None);
        assert_eq!(
            verdict(ENFORCED, "urn:uuid:b", Some(&scope), &[]),
            Some("not-found")
        );
        assert_eq!(
            verdict(
                ENFORCED,
                "Organization/put",
                Some(&scope),
                &[("Organization/put", Lookup::Missing)]
            ),
            None
        );
        // Deleted by the bundle, though it is there when the check runs.
        assert_eq!(
            verdict(
                ENFORCED,
                "Organization/gone",
                Some(&scope),
                &[("Organization/gone", Lookup::Found)]
            ),
            Some("not-found")
        );
    }

    #[test]
    fn a_refusal_lists_a_bounded_number_of_references() {
        let broken: Vec<Broken> = (0..MAX_REPORTED + 5)
            .map(|i| super::broken(&found(&format!("Organization/{i}")), None, "not-found", "x"))
            .collect();
        let outcome = outcome(&broken);
        let issues = outcome["issue"].as_array().unwrap();
        assert_eq!(issues.len(), MAX_REPORTED + 1);
        assert_eq!(issues[0]["expression"][0], "Encounter.serviceProvider");
        assert_eq!(issues[MAX_REPORTED]["severity"], "information");
    }

    #[test]
    fn only_a_patch_documents_own_references_are_judged() {
        let mut literals = HashSet::new();
        strings(
            &json!([{"op": "replace", "path": "/subject/reference", "value": "Patient/new"}]),
            &mut literals,
        );
        let introduced = IntroducedReferences {
            policy: ENFORCED,
            own_base: BASE.to_string(),
            literals,
            lookups: HashMap::from([("Patient/new".to_string(), Lookup::Missing)]),
            scope: None,
        };
        let stale = json!({"resourceType": "Observation", "id": "o",
            "subject": {"reference": "Patient/old-and-gone"}});
        assert!(introduced.check("Observation", &stale).is_ok());
        let patched = json!({"resourceType": "Observation", "id": "o",
            "subject": {"reference": "Patient/new"}});
        let Err(RestError::ValidationFailed { outcome }) =
            introduced.check("Observation", &patched)
        else {
            panic!("the introduced reference must be refused");
        };
        assert_eq!(outcome["issue"][0]["expression"][0], "Observation.subject");
    }
}
