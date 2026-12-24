//! Refusal of resources this server cannot interpret safely.
//!
//! A `modifierExtension` changes the meaning of the element that carries it,
//! and `Resource.implicitRules` may change the meaning of anything in the
//! resource. A server that does not understand one must not use the resource
//! (FHIR "Extensibility", and the `modifiers` and `implicit-rules` suites of
//! the tx-ecosystem IG). This module is the one place that decides:
//!
//! - [`find_refusal`] walks one resource and reports the first unknown
//!   `implicitRules` or `modifierExtension`, with the path of the element.
//! - [`find_parameters_refusal`] does the same for a request's `Parameters`
//!   resource and its `parameter` entries, without the resources they carry.
//! - [`ensure_request_usable`] refuses an operation that would *use* such a
//!   resource: one supplied in the request, or one in the store.
//!
//! # What "use" means
//!
//! Storing and reading a resource is not use: CRUD and import keep these
//! resources and return them unchanged. An operation uses
//!
//! - every resource a request parameter other than `tx-resource` carries
//!   (`valueSet`, `codeSystem`, `conceptMap`, …);
//! - a `tx-resource`, or a stored resource, whose canonical URL the request
//!   names: in a parameter value, or anywhere in a resource already in use.
//!   A stored ValueSet whose `compose` names a refused stored resource is
//!   itself refused; [`value_set_taint`] is the test the backends apply when
//!   they build the [`RefusedIndex`].
//!
//! The match is by canonical URL. A reference `url|version` selects that
//! version only; a reference without a version matches every version, because
//! which version an operation ends up selecting is decided far from here.
//! Refusing is the safe direction: the alternative is an answer computed from
//! content whose meaning the server did not understand.
//!
//! # Cost
//!
//! The verdict for a stored resource is computed when it is written and kept
//! in the `use_refusal` column of its table. Backends load the refused rows
//! into a [`RefusedIndex`] once and drop it with their other caches after a
//! write, so a request costs no statement and no JSON parse for it. A request
//! that carries no resource against a store that holds no refused resource
//! does nothing here beyond looking for `modifierExtension` on its parameters.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use helios_persistence::tenant::TenantContext;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::HtsError;
use crate::state::AppState;
use crate::traits::TerminologyBackend;

/// Modifier extensions this server interprets. A resource that carries only
/// these stays usable.
///
/// Empty: none of the extensions HTS reads (`valueset-supplement`,
/// `codesystem-conceptOrder`, `structuredefinition-standards-status`, the
/// R5 cross-version extensions, …) is a modifier extension. Add a URL here
/// only together with the code that honours it.
pub const UNDERSTOOD_MODIFIER_EXTENSIONS: &[&str] = &[];

/// `implicitRules` values this server accepts.
///
/// `omitted-mandatory-interversion-code` marks content converted between FHIR
/// versions that left out a code the other version requires; the tx-ecosystem
/// IG requires servers to accept it.
pub const UNDERSTOOD_IMPLICIT_RULES: &[&str] =
    &["https://hl7.org/fhir/implicit-rules/omitted-mandatory-interversion-code"];

/// Most stored ValueSets a [`RefusedIndex`] marks as depending on a refused
/// resource. Past it the index stops following references.
pub const MAX_TAINTED_VALUE_SETS: usize = 10_000;

/// Why a resource cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RefusalKind {
    /// A `modifierExtension` whose URL is not in
    /// [`UNDERSTOOD_MODIFIER_EXTENSIONS`].
    ModifierExtension,
    /// An `implicitRules` value that is not in [`UNDERSTOOD_IMPLICIT_RULES`].
    ImplicitRules,
}

/// The first reason found for not using a resource.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    /// `ValueSet`, `CodeSystem`, `ConceptMap`, `Parameters`, ….
    pub resource_type: String,
    /// What was found.
    pub kind: RefusalKind,
    /// The extension URL, or the `implicitRules` value. Empty when a
    /// `modifierExtension` entry has no `url`.
    pub url: String,
    /// FHIRPath-style location: the element that carries the modifier
    /// extension (`ValueSet.compose.include[0]`), or `<Type>.implicitRules`.
    pub path: String,
}

impl Refusal {
    /// The `operationoutcome-message-id` of the issue, in the form the
    /// tx-ecosystem IG uses (`VALUESET_MODIFIER_EXTENSION_UNKNOWN`).
    pub fn message_id(&self) -> String {
        let kind = match self.kind {
            RefusalKind::ModifierExtension => "MODIFIER_EXTENSION",
            RefusalKind::ImplicitRules => "IMPLICIT_RULES",
        };
        format!("{}_{kind}_UNKNOWN", self.resource_type.to_ascii_uppercase())
    }

    /// The tx-issue-type code of the issue, if it has one. Only an unknown
    /// modifier extension in a ValueSet has: `vs-invalid`.
    pub fn tx_issue_type(&self) -> Option<&'static str> {
        (self.resource_type == "ValueSet" && self.kind == RefusalKind::ModifierExtension)
            .then_some("vs-invalid")
    }

    /// The compact form kept in the `use_refusal` column.
    pub fn to_column(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Reads [`Self::to_column`] back. `None` for the empty string (usable)
    /// and for text that is not a refusal.
    pub fn from_column(text: &str) -> Option<Self> {
        if text.is_empty() {
            return None;
        }
        serde_json::from_str(text).ok()
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            resource_type,
            kind,
            url,
            path,
        } = self;
        match kind {
            RefusalKind::ModifierExtension if url.is_empty() => write!(
                f,
                "The {resource_type} cannot be used: {path} carries a modifier extension \
                 without a url"
            ),
            RefusalKind::ModifierExtension => write!(
                f,
                "The {resource_type} cannot be used: {path} carries the modifier extension \
                 '{url}', which this server does not understand"
            ),
            RefusalKind::ImplicitRules => write!(
                f,
                "The {resource_type} cannot be used: {path} is '{url}', a set of rules this \
                 server does not understand"
            ),
        }
    }
}

/// The value to keep in a `use_refusal` column for `resource`: the empty
/// string when it is usable, [`Refusal::to_column`] otherwise.
pub fn column_value(resource: &Value) -> String {
    find_refusal(resource)
        .map(|refusal| refusal.to_column())
        .unwrap_or_default()
}

/// The first unknown `implicitRules` or `modifierExtension` in `resource`.
///
/// `implicitRules` is checked first; modifier extensions are then reported in
/// document order (object members in the order `serde_json` keeps them). The
/// walk is iterative, so its depth is bounded by the parser that produced the
/// value, not by the call stack.
pub fn find_refusal(resource: &Value) -> Option<Refusal> {
    let resource_type = resource
        .get("resourceType")
        .and_then(Value::as_str)
        .unwrap_or("Resource");
    if let Some(refusal) = implicit_rules_refusal(resource, resource_type) {
        return Some(refusal);
    }
    // Nearly every resource has no modifier extension at all; find that out
    // without building a path for each element.
    if !mentions_modifier_extension(resource, false) {
        return None;
    }
    first_modifier_extension(resource, resource_type, false)
}

/// [`find_refusal`] for a request's `Parameters` resource: its
/// `implicitRules`, and a `modifierExtension` on any `parameter` or `part`.
///
/// The resources the parameters carry are not inspected; whether one of them
/// is used is for [`ensure_request_usable`] to decide.
pub fn find_parameters_refusal(parameters: &Value) -> Option<Refusal> {
    if let Some(refusal) = implicit_rules_refusal(parameters, "Parameters") {
        return Some(refusal);
    }
    if !mentions_modifier_extension(parameters, true) {
        return None;
    }
    first_modifier_extension(parameters, "Parameters", true)
}

fn implicit_rules_refusal(resource: &Value, resource_type: &str) -> Option<Refusal> {
    let rules = resource.get("implicitRules")?;
    if rules.is_null() {
        return None;
    }
    let url = rules.as_str().unwrap_or_default();
    if UNDERSTOOD_IMPLICIT_RULES.contains(&url) {
        return None;
    }
    Some(Refusal {
        resource_type: resource_type.to_string(),
        kind: RefusalKind::ImplicitRules,
        url: url.to_string(),
        path: format!("{resource_type}.implicitRules"),
    })
}

/// The URL of the first entry of a `modifierExtension` value that this server
/// does not understand. A value that is not an array of extensions counts as
/// one extension without a url.
fn unknown_modifier_url(value: &Value) -> Option<&str> {
    match value {
        Value::Null => None,
        Value::Array(entries) => entries.iter().find_map(|entry| {
            let url = entry.get("url").and_then(Value::as_str).unwrap_or_default();
            (!UNDERSTOOD_MODIFIER_EXTENSIONS.contains(&url)).then_some(url)
        }),
        _ => Some(""),
    }
}

/// Whether a member is skipped: the resource a `Parameters.parameter` (or
/// `part`) carries, when walking the `Parameters` resource itself.
fn skipped(key: &str, skip_resources: bool) -> bool {
    skip_resources && key == "resource"
}

fn mentions_modifier_extension(root: &Value, skip_resources: bool) -> bool {
    let mut stack = vec![root];
    while let Some(value) = stack.pop() {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    if key == "modifierExtension" {
                        if unknown_modifier_url(child).is_some() {
                            return true;
                        }
                    } else if !skipped(key, skip_resources)
                        && (child.is_object() || child.is_array())
                    {
                        stack.push(child);
                    }
                }
            }
            Value::Array(items) => {
                stack.extend(items.iter().filter(|v| v.is_object() || v.is_array()));
            }
            _ => {}
        }
    }
    false
}

fn first_modifier_extension(
    root: &Value,
    resource_type: &str,
    skip_resources: bool,
) -> Option<Refusal> {
    // Depth-first in document order: children are pushed in reverse.
    let mut stack: Vec<(&Value, String)> = vec![(root, resource_type.to_string())];
    while let Some((value, path)) = stack.pop() {
        match value {
            Value::Object(map) => {
                if let Some(url) = map.get("modifierExtension").and_then(unknown_modifier_url) {
                    return Some(Refusal {
                        resource_type: resource_type.to_string(),
                        kind: RefusalKind::ModifierExtension,
                        url: url.to_string(),
                        path,
                    });
                }
                for (key, child) in map.iter().rev() {
                    if key != "modifierExtension"
                        && !skipped(key, skip_resources)
                        && (child.is_object() || child.is_array())
                    {
                        stack.push((child, format!("{path}.{key}")));
                    }
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate().rev() {
                    if child.is_object() || child.is_array() {
                        stack.push((child, format!("{path}[{index}]")));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

// ── Stored resources ──────────────────────────────────────────────────────────

/// One stored resource that operations refuse to use.
#[derive(Debug, Clone)]
pub struct RefusedResource {
    /// Type of the stored resource: of the refused resource itself, or
    /// `ValueSet` for a value set that depends on one.
    pub resource_type: String,
    /// Business version of the stored resource.
    pub version: Option<String>,
    /// What to answer. For a dependent ValueSet, the refusal of the resource
    /// it depends on.
    pub refusal: Arc<Refusal>,
}

/// The stored resources that operations refuse to use, by canonical URL.
///
/// Built by a backend from the `use_refusal` columns ([`RefusedIndex::add`]),
/// then extended with the stored ValueSets that depend on those resources
/// ([`RefusedIndex::pending_references`], [`value_set_taint`]).
#[derive(Debug, Default)]
pub struct RefusedIndex {
    by_url: HashMap<String, Vec<RefusedResource>>,
    tainted: usize,
}

impl RefusedIndex {
    /// Whether no stored resource is refused.
    pub fn is_empty(&self) -> bool {
        self.by_url.is_empty()
    }

    /// Records a stored resource. Returns `false` when this (type, url,
    /// version) is already recorded.
    pub fn add(&mut self, url: &str, resource: RefusedResource) -> bool {
        let entries = self.by_url.entry(url.to_string()).or_default();
        if entries
            .iter()
            .any(|e| e.resource_type == resource.resource_type && e.version == resource.version)
        {
            return false;
        }
        entries.push(resource);
        true
    }

    /// Records a stored ValueSet that depends on a refused resource. Returns
    /// `false` when it is already recorded or [`MAX_TAINTED_VALUE_SETS`] is
    /// reached, so the caller stops following it.
    pub fn add_tainted_value_set(
        &mut self,
        url: &str,
        version: Option<String>,
        refusal: Arc<Refusal>,
    ) -> bool {
        if self.tainted >= MAX_TAINTED_VALUE_SETS {
            return false;
        }
        let added = self.add(
            url,
            RefusedResource {
                resource_type: "ValueSet".into(),
                version,
                refusal,
            },
        );
        if added {
            self.tainted += 1;
        }
        added
    }

    /// The (url, refusal) pairs a ValueSet `compose` can reach: CodeSystems
    /// and ValueSets. The starting work list for following references.
    pub fn pending_references(&self) -> Vec<(String, Arc<Refusal>)> {
        let mut pending: Vec<(String, Arc<Refusal>)> = self
            .by_url
            .iter()
            .filter_map(|(url, entries)| {
                entries
                    .iter()
                    .find(|e| e.resource_type != "ConceptMap")
                    .map(|e| (url.clone(), e.refusal.clone()))
            })
            .collect();
        pending.sort_by(|a, b| a.0.cmp(&b.0));
        pending
    }

    fn get(&self, url: &str) -> Option<&[RefusedResource]> {
        self.by_url.get(url).map(Vec::as_slice)
    }
}

/// A backend's cached [`RefusedIndex`].
///
/// [`Self::clear`] belongs in the backend's
/// [`invalidate_caches`](crate::traits::TerminologyCaches::invalidate_caches).
/// A load that began before a clear does not overwrite it: [`Self::store`]
/// takes the generation the load started from.
#[derive(Debug, Default)]
pub struct RefusedIndexCache {
    slot: RwLock<Option<Arc<RefusedIndex>>>,
    generation: AtomicU64,
}

impl RefusedIndexCache {
    /// The cached index, if one is loaded.
    pub fn get(&self) -> Option<Arc<RefusedIndex>> {
        self.slot.read().ok()?.clone()
    }

    /// The generation to hand to [`Self::store`]; read it before loading.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Keeps `index`, unless the cache was cleared since `generation`.
    pub fn store(&self, generation: u64, index: Arc<RefusedIndex>) {
        if let Ok(mut slot) = self.slot.write() {
            if self.generation() == generation {
                *slot = Some(index);
            }
        }
    }

    /// Drops the cached index.
    pub fn clear(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut slot) = self.slot.write() {
            *slot = None;
        }
    }
}

/// Whether a stored ValueSet's `compose` (as JSON text) names the canonical
/// `url`, with or without a `|version`.
///
/// Backends pre-select candidates with a substring search in SQL; this is the
/// exact test, so `…/CodeSystem/a` does not match `…/CodeSystem/ab`.
pub fn value_set_taint(compose_json: &str, url: &str) -> bool {
    let Ok(compose) = serde_json::from_str::<Value>(compose_json) else {
        return false;
    };
    let mut found = false;
    for_each_string(&compose, &mut |s| {
        found = found || canonical_base(s) == url;
    });
    found
}

// ── Requests ──────────────────────────────────────────────────────────────────

/// The canonical URL of a reference: without `|version`, and without the
/// query of an implicit ValueSet URL (`<system>?fhir_vs=…`).
fn canonical_base(reference: &str) -> &str {
    let base = reference
        .split_once('|')
        .map_or(reference, |(base, _)| base);
    match base.split_once("?fhir_vs") {
        Some((system, _)) => system,
        None => base,
    }
}

fn for_each_string<'a>(root: &'a Value, visit: &mut impl FnMut(&'a str)) {
    let mut stack = vec![root];
    while let Some(value) = stack.pop() {
        match value {
            Value::String(s) => visit(s),
            Value::Array(items) => stack.extend(items),
            Value::Object(map) => stack.extend(map.values()),
            _ => {}
        }
    }
}

/// How the request refers to the canonical URLs it could be refused for.
#[derive(Default)]
struct References<'a> {
    /// The URLs worth recording: of the `tx-resource`s and the refused
    /// stored resources.
    targets: HashSet<&'a str>,
    /// For each target the request names: whether some reference has no
    /// version, and the versions the others name.
    seen: HashMap<&'a str, (bool, Vec<&'a str>)>,
}

impl<'a> References<'a> {
    fn record(&mut self, reference: &'a str) {
        let base = canonical_base(reference);
        let Some(target) = self.targets.get(base) else {
            return;
        };
        let entry = self.seen.entry(target).or_default();
        match reference.split_once('|') {
            Some((_, version)) if !version.is_empty() => entry.1.push(version),
            _ => entry.0 = true,
        }
    }

    fn record_all(&mut self, value: &'a Value) {
        for_each_string(value, &mut |s| self.record(s));
    }

    /// Whether the request names `url`, in a way that selects `version`.
    fn names(&self, url: &str, version: Option<&str>) -> bool {
        match (self.seen.get(url), version) {
            (None, _) => false,
            (Some(_), None) => true,
            (Some((unversioned, versions)), Some(version)) => {
                *unversioned || versions.contains(&version)
            }
        }
    }
}

/// Refuses an operation whose request would use a resource that carries an
/// unknown modifier extension or unknown implicit rules.
///
/// `params` is the request's `Parameters.parameter` array (or the query
/// string in that shape). See the module documentation for what counts as
/// use.
///
/// ## Errors
///
/// [`HtsError::UnknownModifier`] for the first such resource, in this order:
/// the parameters themselves, resources carried by parameters other than
/// `tx-resource`, `tx-resource`s the request names, stored resources the
/// request names. A storage error if the backend cannot load its index.
pub async fn ensure_request_usable<B: TerminologyBackend>(
    state: &AppState<B>,
    params: &[Value],
) -> Result<(), HtsError> {
    // Query-string requests and entries of a batch arrive here without having
    // passed `extract_parameter_array`.
    if let Some(refusal) = parameter_list_refusal(params) {
        return Err(refusal.into());
    }
    let stored = state
        .backend()
        .refused_resources(&TenantContext::system())
        .await?;
    match request_refusal(params, &stored) {
        Some(refusal) => Err(refusal.into()),
        None => Ok(()),
    }
}

/// A `modifierExtension` on one of `params`, or on one of their parts.
fn parameter_list_refusal(params: &[Value]) -> Option<Refusal> {
    params.iter().enumerate().find_map(|(index, param)| {
        if !mentions_modifier_extension(param, true) {
            return None;
        }
        // Walk the one parameter as if it were the resource, then put its
        // position in front.
        let mut refusal = first_modifier_extension(param, "", true)?;
        refusal.resource_type = "Parameters".into();
        refusal.path = format!("Parameters.parameter[{index}]{}", refusal.path);
        Some(refusal)
    })
}

/// The first resource `params` would use that cannot be used: supplied in
/// the request, or listed in `stored`.
pub fn request_refusal(params: &[Value], stored: &RefusedIndex) -> Option<Refusal> {
    let mut principals: Vec<&Value> = Vec::new();
    let mut tx_resources: Vec<&Value> = Vec::new();
    for param in params {
        let Some(resource) = param.get("resource").filter(|r| r.is_object()) else {
            continue;
        };
        if param.get("name").and_then(Value::as_str) == Some("tx-resource") {
            tx_resources.push(resource);
        } else {
            principals.push(resource);
        }
    }
    if principals.is_empty() && tx_resources.is_empty() && stored.is_empty() {
        return None;
    }

    for resource in &principals {
        if let Some(refusal) = find_refusal(resource) {
            return Some(refusal);
        }
    }

    fn resource_url<'r>(resource: &&'r Value) -> Option<&'r str> {
        resource.get("url").and_then(Value::as_str)
    }
    let mut references = References::default();
    references
        .targets
        .extend(tx_resources.iter().filter_map(resource_url));
    references
        .targets
        .extend(stored.by_url.keys().map(String::as_str));
    if references.targets.is_empty() {
        return None;
    }

    // What the request names directly: parameter values, and everything in
    // the resources it uses for certain.
    for param in params {
        if let Some(map) = param.as_object() {
            for (key, value) in map {
                if key != "resource" {
                    references.record_all(value);
                }
            }
        }
    }
    for resource in &principals {
        references.record_all(resource);
    }

    // Follow the references through the `tx-resource`s: one that is named is
    // used, and what a used ValueSet names is used too.
    let mut used = vec![false; tx_resources.len()];
    loop {
        let mut progressed = false;
        for (index, resource) in tx_resources.iter().enumerate() {
            if used[index] {
                continue;
            }
            let Some(url) = resource_url(resource) else {
                continue;
            };
            let version = resource.get("version").and_then(Value::as_str);
            if !references.names(url, version) {
                continue;
            }
            used[index] = true;
            progressed = true;
            if let Some(refusal) = find_refusal(resource) {
                return Some(refusal);
            }
            if resource.get("resourceType").and_then(Value::as_str) == Some("ValueSet") {
                // Only its definition: the codes of an expansion are not
                // references.
                if let Some(compose) = resource.get("compose") {
                    references.record_all(compose);
                }
                if let Some(extension) = resource.get("extension") {
                    references.record_all(extension);
                }
            }
        }
        if !progressed {
            break;
        }
    }

    if stored.is_empty() {
        return None;
    }
    // A `tx-resource` ValueSet stands in for the stored one of the same URL.
    let shadowed: HashSet<&str> = tx_resources
        .iter()
        .filter(|r| r.get("resourceType").and_then(Value::as_str) == Some("ValueSet"))
        .filter_map(resource_url)
        .collect();
    let mut named: Vec<&str> = references.seen.keys().copied().collect();
    named.sort_unstable();
    named.into_iter().find_map(|url| {
        stored.get(url)?.iter().find_map(|entry| {
            let is_shadowed = entry.resource_type == "ValueSet" && shadowed.contains(url);
            (!is_shadowed && references.names(url, entry.version.as_deref()))
                .then(|| (*entry.refusal).clone())
        })
    })
}

impl From<Refusal> for HtsError {
    fn from(refusal: Refusal) -> Self {
        let message = refusal.to_string();
        HtsError::UnknownModifier(Box::new(refusal), message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const UNKNOWN: &str = "http://example.org/StructureDefinition/unknown-modifier";

    fn modifier() -> Value {
        json!([{"url": UNKNOWN, "valueString": "changes the meaning"}])
    }

    fn code_system(url: &str) -> Value {
        json!({
            "resourceType": "CodeSystem",
            "url": url,
            "version": "1.0.0",
            "content": "complete",
            "concept": [
                {"code": "A", "designation": [{"value": "a"}], "concept": [{"code": "A1"}]},
                {"code": "B", "property": [{"code": "p", "valueCode": "x"}]}
            ]
        })
    }

    #[test]
    fn a_plain_resource_is_usable() {
        assert_eq!(find_refusal(&code_system("http://example.org/cs")), None);
        assert_eq!(column_value(&code_system("http://example.org/cs")), "");
    }

    #[test]
    fn reports_the_element_that_carries_the_modifier_extension() {
        for (pointer, path) in [
            ("", "CodeSystem"),
            ("/concept/0", "CodeSystem.concept[0]"),
            ("/concept/0/concept/0", "CodeSystem.concept[0].concept[0]"),
            (
                "/concept/0/designation/0",
                "CodeSystem.concept[0].designation[0]",
            ),
            ("/concept/1/property/0", "CodeSystem.concept[1].property[0]"),
        ] {
            let mut resource = code_system("http://example.org/cs");
            resource.pointer_mut(pointer).unwrap()["modifierExtension"] = modifier();
            let refusal = find_refusal(&resource).expect(path);
            assert_eq!(refusal.path, path);
            assert_eq!(refusal.url, UNKNOWN);
            assert_eq!(refusal.kind, RefusalKind::ModifierExtension);
            assert_eq!(refusal.resource_type, "CodeSystem");
            assert_eq!(
                refusal.message_id(),
                "CODESYSTEM_MODIFIER_EXTENSION_UNKNOWN"
            );
            assert_eq!(refusal.tx_issue_type(), None);
            assert!(refusal.to_string().contains(UNKNOWN));
            assert_eq!(
                Refusal::from_column(&column_value(&resource)),
                Some(refusal)
            );
        }
    }

    #[test]
    fn value_set_modifier_extensions_are_vs_invalid() {
        let resource = json!({
            "resourceType": "ValueSet",
            "compose": {"include": [
                {"system": "http://example.org/cs"},
                {"system": "http://example.org/cs2",
                 "filter": [{"modifierExtension": modifier(), "property": "p", "op": "=", "value": "x"}]}
            ]}
        });
        let refusal = find_refusal(&resource).unwrap();
        assert_eq!(refusal.path, "ValueSet.compose.include[1].filter[0]");
        assert_eq!(refusal.tx_issue_type(), Some("vs-invalid"));
        assert_eq!(refusal.message_id(), "VALUESET_MODIFIER_EXTENSION_UNKNOWN");
    }

    #[test]
    fn the_first_in_document_order_is_reported() {
        let mut resource = code_system("http://example.org/cs");
        resource["concept"][1]["modifierExtension"] = modifier();
        resource["concept"][0]["concept"][0]["modifierExtension"] = modifier();
        assert_eq!(
            find_refusal(&resource).unwrap().path,
            "CodeSystem.concept[0].concept[0]"
        );
    }

    #[test]
    fn empty_and_null_modifier_extensions_are_nothing() {
        let mut resource = code_system("http://example.org/cs");
        resource["modifierExtension"] = json!([]);
        resource["concept"][0]["modifierExtension"] = Value::Null;
        assert_eq!(find_refusal(&resource), None);
    }

    #[test]
    fn a_modifier_extension_without_a_url_is_refused() {
        let mut resource = code_system("http://example.org/cs");
        resource["modifierExtension"] = json!([{"valueBoolean": true}]);
        let refusal = find_refusal(&resource).unwrap();
        assert_eq!(refusal.url, "");
        assert!(refusal.to_string().contains("without a url"));
        resource["modifierExtension"] = json!({"url": UNKNOWN});
        assert!(find_refusal(&resource).is_some());
    }

    #[test]
    fn unknown_implicit_rules_are_refused_and_the_interversion_rules_accepted() {
        let mut resource = code_system("http://example.org/cs");
        resource["implicitRules"] = json!("http://example.org/rules");
        resource["modifierExtension"] = modifier();
        let refusal = find_refusal(&resource).unwrap();
        assert_eq!(refusal.kind, RefusalKind::ImplicitRules);
        assert_eq!(refusal.path, "CodeSystem.implicitRules");
        assert_eq!(refusal.url, "http://example.org/rules");
        assert_eq!(refusal.message_id(), "CODESYSTEM_IMPLICIT_RULES_UNKNOWN");

        let mut resource = code_system("http://example.org/cs");
        resource["implicitRules"] = json!(UNDERSTOOD_IMPLICIT_RULES[0]);
        assert_eq!(find_refusal(&resource), None);
    }

    #[test]
    fn a_deeply_nested_resource_is_walked_to_the_bottom() {
        // As deep as `serde_json` parses (its recursion limit is 128).
        let mut concept = json!({"code": "leaf", "modifierExtension": modifier()});
        for depth in 0..100 {
            concept = json!({"code": format!("c{depth}"), "concept": [concept]});
        }
        let resource = json!({"resourceType": "CodeSystem", "concept": [concept]});
        let refusal = find_refusal(&resource).unwrap();
        assert_eq!(refusal.path.matches(".concept[0]").count(), 101);
    }

    #[test]
    fn parameters_are_checked_without_the_resources_they_carry() {
        let mut carried = code_system("http://example.org/cs");
        carried["modifierExtension"] = modifier();
        let mut body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/other"},
                {"name": "tx-resource", "resource": carried},
                {"name": "property", "part": [{"name": "code", "valueCode": "x"}]}
            ]
        });
        assert_eq!(find_parameters_refusal(&body), None);

        body["parameter"][2]["part"][0]["modifierExtension"] = modifier();
        let refusal = find_parameters_refusal(&body).unwrap();
        assert_eq!(refusal.path, "Parameters.parameter[2].part[0]");
        assert_eq!(
            refusal.message_id(),
            "PARAMETERS_MODIFIER_EXTENSION_UNKNOWN"
        );
        assert_eq!(
            parameter_list_refusal(body["parameter"].as_array().unwrap()),
            Some(refusal)
        );

        body["parameter"][1]["modifierExtension"] = modifier();
        assert_eq!(
            find_parameters_refusal(&body).unwrap().path,
            "Parameters.parameter[1]"
        );

        body["implicitRules"] = json!("http://example.org/rules");
        let refusal = find_parameters_refusal(&body).unwrap();
        assert_eq!(refusal.path, "Parameters.implicitRules");
        assert_eq!(refusal.message_id(), "PARAMETERS_IMPLICIT_RULES_UNKNOWN");
    }

    fn refused_cs(url: &str) -> Value {
        let mut cs = code_system(url);
        cs["concept"][0]["modifierExtension"] = modifier();
        cs
    }

    fn tx(resource: Value) -> Value {
        json!({"name": "tx-resource", "resource": resource})
    }

    #[test]
    fn a_tx_resource_is_refused_only_when_the_request_names_it() {
        let empty = RefusedIndex::default();
        let params = vec![
            json!({"name": "system", "valueUri": "http://example.org/cs"}),
            json!({"name": "code", "valueCode": "A"}),
            tx(refused_cs("http://example.org/cs")),
        ];
        let refusal = request_refusal(&params, &empty).unwrap();
        assert_eq!(refusal.path, "CodeSystem.concept[0]");

        let params = vec![
            json!({"name": "system", "valueUri": "http://example.org/other"}),
            json!({"name": "code", "valueCode": "A"}),
            tx(refused_cs("http://example.org/cs")),
        ];
        assert_eq!(request_refusal(&params, &empty), None);
    }

    #[test]
    fn a_tx_resource_named_inside_a_coding_or_with_a_version_is_used() {
        let empty = RefusedIndex::default();
        let coding = vec![
            json!({"name": "coding", "valueCoding": {"system": "http://example.org/cs", "code": "A"}}),
            tx(refused_cs("http://example.org/cs")),
        ];
        assert!(request_refusal(&coding, &empty).is_some());

        let this_version = vec![
            json!({"name": "useSupplement", "valueCanonical": "http://example.org/cs|1.0.0"}),
            tx(refused_cs("http://example.org/cs")),
        ];
        assert!(request_refusal(&this_version, &empty).is_some());

        let other_version = vec![
            json!({"name": "useSupplement", "valueCanonical": "http://example.org/cs|2.0.0"}),
            tx(refused_cs("http://example.org/cs")),
        ];
        assert_eq!(request_refusal(&other_version, &empty), None);
    }

    #[test]
    fn references_are_followed_through_value_sets() {
        let empty = RefusedIndex::default();
        let outer = json!({
            "resourceType": "ValueSet",
            "url": "http://example.org/vs/outer",
            "compose": {"include": [{"valueSet": ["http://example.org/vs/inner"]}]}
        });
        let inner = json!({
            "resourceType": "ValueSet",
            "url": "http://example.org/vs/inner",
            "compose": {"include": [{"system": "http://example.org/cs"}]}
        });
        // Listed before the value sets that lead to it.
        let params = vec![
            tx(refused_cs("http://example.org/cs")),
            tx(inner.clone()),
            tx(outer.clone()),
            json!({"name": "url", "valueUri": "http://example.org/vs/outer"}),
        ];
        let refusal = request_refusal(&params, &empty).unwrap();
        assert_eq!(refusal.resource_type, "CodeSystem");

        // The same resources, with a request for an unrelated value set.
        let params = vec![
            tx(refused_cs("http://example.org/cs")),
            tx(inner),
            tx(outer),
            json!({"name": "url", "valueUri": "http://example.org/vs/unrelated"}),
        ];
        assert_eq!(request_refusal(&params, &empty), None);
    }

    #[test]
    fn a_resource_in_another_parameter_is_always_used() {
        let empty = RefusedIndex::default();
        let mut value_set = json!({
            "resourceType": "ValueSet",
            "compose": {"include": [{"system": "http://example.org/cs"}]}
        });
        let params = vec![
            json!({"name": "valueSet", "resource": value_set.clone()}),
            tx(refused_cs("http://example.org/cs")),
        ];
        // Through the code system its compose names.
        assert_eq!(
            request_refusal(&params, &empty).unwrap().resource_type,
            "CodeSystem"
        );

        value_set["expansion"] = json!({"modifierExtension": modifier(), "contains": []});
        let params = vec![json!({"name": "valueSet", "resource": value_set})];
        let refusal = request_refusal(&params, &empty).unwrap();
        assert_eq!(refusal.path, "ValueSet.expansion");
    }

    fn stored_index() -> RefusedIndex {
        let mut index = RefusedIndex::default();
        let refusal = Arc::new(find_refusal(&refused_cs("http://example.org/cs")).unwrap());
        assert!(index.add(
            "http://example.org/cs",
            RefusedResource {
                resource_type: "CodeSystem".into(),
                version: Some("1.0.0".into()),
                refusal: refusal.clone(),
            },
        ));
        assert!(index.add_tainted_value_set("http://example.org/vs", None, refusal.clone()));
        assert!(!index.add_tainted_value_set("http://example.org/vs", None, refusal));
        index
    }

    #[test]
    fn a_stored_resource_is_refused_when_the_request_names_it() {
        let index = stored_index();
        let named = |name: &str, value: &str| vec![json!({"name": name, "valueUri": value})];

        for (name, value) in [
            ("system", "http://example.org/cs"),
            ("system", "http://example.org/cs|1.0.0"),
            ("url", "http://example.org/cs?fhir_vs"),
            ("url", "http://example.org/vs"),
            ("url", "http://example.org/vs|3"),
        ] {
            let refusal = request_refusal(&named(name, value), &index);
            assert_eq!(
                refusal.map(|r| r.path).as_deref(),
                Some("CodeSystem.concept[0]"),
                "{value}"
            );
        }
        for value in [
            "http://example.org/cs|2.0.0",
            "http://example.org/cs2",
            "http://example.org/c",
        ] {
            assert_eq!(request_refusal(&named("system", value), &index), None);
        }
        assert_eq!(request_refusal(&[], &index), None);
    }

    #[test]
    fn a_tx_resource_value_set_stands_in_for_the_stored_one() {
        let index = stored_index();
        let params = vec![
            json!({"name": "url", "valueUri": "http://example.org/vs"}),
            tx(json!({
                "resourceType": "ValueSet",
                "url": "http://example.org/vs",
                "compose": {"include": [{"system": "http://example.org/clean"}]}
            })),
        ];
        assert_eq!(request_refusal(&params, &index), None);
    }

    #[test]
    fn pending_references_leave_out_concept_maps() {
        let mut index = stored_index();
        let refusal = Arc::new(Refusal {
            resource_type: "ConceptMap".into(),
            kind: RefusalKind::ImplicitRules,
            url: "http://example.org/rules".into(),
            path: "ConceptMap.implicitRules".into(),
        });
        index.add(
            "http://example.org/cm",
            RefusedResource {
                resource_type: "ConceptMap".into(),
                version: None,
                refusal,
            },
        );
        let urls: Vec<String> = index
            .pending_references()
            .into_iter()
            .map(|p| p.0)
            .collect();
        assert_eq!(urls, ["http://example.org/cs", "http://example.org/vs"]);
    }

    #[test]
    fn a_load_that_began_before_a_clear_is_not_kept() {
        let cache = RefusedIndexCache::default();
        assert!(cache.get().is_none());
        let generation = cache.generation();
        cache.clear();
        cache.store(generation, Arc::new(stored_index()));
        assert!(cache.get().is_none());

        cache.store(cache.generation(), Arc::new(stored_index()));
        assert!(cache.get().is_some_and(|index| !index.is_empty()));
        cache.clear();
        assert!(cache.get().is_none());
    }

    #[test]
    fn value_set_taint_matches_whole_canonicals() {
        let compose = json!({"include": [
            {"system": "http://example.org/cs", "version": "1"},
            {"valueSet": ["http://example.org/vs|2"]}
        ]})
        .to_string();
        assert!(value_set_taint(&compose, "http://example.org/cs"));
        assert!(value_set_taint(&compose, "http://example.org/vs"));
        assert!(!value_set_taint(&compose, "http://example.org/c"));
        assert!(!value_set_taint(&compose, "http://example.org/vs|2"));
        assert!(!value_set_taint("not json", "http://example.org/cs"));
    }
}
