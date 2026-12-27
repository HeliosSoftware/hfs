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
//!   names: in a parameter that carries a canonical or a system (a uri- or
//!   canonical-typed value, a Coding, or one of the reference parameters
//!   such as `url` and `system`), or in a resource already in use;
//! - what a stored ValueSet the request names references, and so on from
//!   there: the systems and value sets its `compose` includes or excludes
//!   and the canonical of an extension such as `valueset-supplement`.
//!
//! A `$translate` that names no map is the one place where the server, not
//! the request, picks the stored resources: the backends leave refused
//! ConceptMaps out of the candidates.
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
//! into a [`RefusedIndex`] with one indexed statement, one load at a time
//! ([`RefusedIndexCache::get_or_load`]), and drop it with their other caches
//! after a write.
//!
//! - Nothing refused in the store, which is the normal case: a request runs
//!   no statement here, and does nothing beyond looking for
//!   `modifierExtension` on its parameters and walking the resources it
//!   carries.
//! - Something refused: the stored ValueSets a request names are followed
//!   forward, one statement per round for all ValueSets of the round
//!   ([`MAX_REFERENCE_DEPTH`] rounds at most), and the index remembers what
//!   each one references. The cost depends on what the request names, never
//!   on how many resources are refused or how many depend on them.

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

/// Most stored ValueSets one request is followed through. Only ValueSets
/// the store holds count, not the URLs a request names. A request that
/// reaches more is refused as too costly: answering it would use content
/// nobody checked.
pub const MAX_FOLLOWED_VALUE_SETS: usize = 10_000;

/// Most rounds of following: the depth of ValueSet-includes-ValueSet chains
/// that is checked. Deeper levels are not looked at, and need not be: the
/// expander stops following imports long before (four levels down, six on
/// SQLite), so nothing at level 33 is ever used.
pub const MAX_REFERENCE_DEPTH: usize = 32;

/// Most bytes a [`RefusedIndex`] keeps of what it remembers about the URLs
/// requests have named (keys, references and a fixed charge per entry).
/// Reaching it empties the memo.
pub const MAX_REMEMBERED_BYTES: usize = 8 * 1024 * 1024;

/// Longest URL the memo keeps an answer for. A canonical is far shorter;
/// longer names come from requests and are asked for again each time.
pub const MAX_REMEMBERED_URL_BYTES: usize = 2048;

/// What one memo entry is charged on top of its strings: the map slot and
/// the allocations' headers, rounded up.
const REMEMBERED_ENTRY_OVERHEAD: usize = 96;

/// Why a resource cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RefusalKind {
    /// A `modifierExtension` whose URL is not in
    /// [`UNDERSTOOD_MODIFIER_EXTENSIONS`].
    ModifierExtension,
    /// An `implicitRules` value that is not in [`UNDERSTOOD_IMPLICIT_RULES`].
    ImplicitRules,
    /// A CodeSystem supplement that has the URL of the code system it
    /// supplements. A supplement needs a canonical URL of its own: with the
    /// code system's, its `url|version` claims to be a version of the code
    /// system, so nothing at that URL can be used, whatever version is asked
    /// for.
    SupplementUrl,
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
            RefusalKind::SupplementUrl => return "CODESYSTEM_CS_SUPP_SAME_URL".to_string(),
            RefusalKind::ModifierExtension => "MODIFIER_EXTENSION",
            RefusalKind::ImplicitRules => "IMPLICIT_RULES",
        };
        format!("{}_{kind}_UNKNOWN", self.resource_type.to_ascii_uppercase())
    }

    /// The issue code: `invalid` for content that is wrong in itself,
    /// `business-rule` for content this server may not interpret.
    pub fn issue_code(&self) -> &'static str {
        match self.kind {
            RefusalKind::SupplementUrl => "invalid",
            RefusalKind::ModifierExtension | RefusalKind::ImplicitRules => "business-rule",
        }
    }

    /// Whether the refusal holds for every version of the URL: a request for
    /// another version of the code system is refused as well.
    pub fn any_version(&self) -> bool {
        self.kind == RefusalKind::SupplementUrl
    }

    /// The refusal for a supplement at `url` (and `version`) that supplements
    /// the code system at the same URL.
    pub fn supplement_url(url: &str, version: Option<&str>) -> Self {
        Self {
            resource_type: "CodeSystem".to_string(),
            kind: RefusalKind::SupplementUrl,
            url: match version {
                Some(version) => format!("{url}|{version}"),
                None => url.to_string(),
            },
            // Not one element: the url and what it supplements together.
            path: String::new(),
        }
    }

    /// The tx-issue-type code of the issue, if it has one: `vs-invalid` for
    /// an unknown modifier extension in a ValueSet, `version-error` for a
    /// supplement with the URL of its code system.
    pub fn tx_issue_type(&self) -> Option<&'static str> {
        if self.kind == RefusalKind::SupplementUrl {
            return Some("version-error");
        }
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
            RefusalKind::SupplementUrl => write!(
                f,
                "The {resource_type} supplement '{url}' has the same URL as the code system \
                 it supplements. A supplement needs a URL of its own, so the code system \
                 cannot be used until the supplement is corrected or removed"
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
    if mentions_modifier_extension(resource, false) {
        if let Some(refusal) = first_modifier_extension(resource, resource_type, false) {
            return Some(refusal);
        }
    }
    supplement_url_refusal(resource)
}

/// The refusal for a CodeSystem supplement whose `supplements` names its own
/// `url` (with or without a version).
///
/// Stored resources are not found through the `use_refusal` column for this:
/// the backends select them when they load the [`RefusedIndex`], so that rows
/// assessed before the rule existed are covered too.
pub fn supplement_url_refusal(resource: &Value) -> Option<Refusal> {
    let text = |name: &str| resource.get(name).and_then(Value::as_str);
    if text("resourceType") != Some("CodeSystem") || text("content") != Some("supplement") {
        return None;
    }
    let url = text("url")?;
    let (supplemented, _) = split_reference(text("supplements")?);
    (supplemented == url).then(|| Refusal::supplement_url(url, text("version")))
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

// ── Detection in JSON text ────────────────────────────────────────────────────

/// One step of a path: an object member or an array position.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    Key(String),
    Index(usize),
}

/// What a streaming pass over a resource's JSON text has found so far.
#[derive(Default)]
struct TextScan {
    path: Vec<Step>,
    /// `path` as [`find_refusal`] orders it: a member by its name, or by its
    /// position in the text when this build of `serde_json` keeps members in
    /// the order they were written ([`members_keep_text_order`]).
    order: Vec<Step>,
    resource_type: Option<String>,
    implicit_rules: Option<String>,
    /// The unknown modifier extension [`find_refusal`] would report: the
    /// smallest path in its order (a parent before its children), whatever
    /// the order of the members in the text. `(order, path, url)`.
    first: Option<(Vec<Step>, Vec<Step>, String)>,
}

/// Whether `serde_json::Map` iterates in text order (its `preserve_order`
/// feature, which any crate of the build can switch on) rather than by name.
fn members_keep_text_order() -> bool {
    static KEEPS: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        serde_json::from_str::<serde_json::Map<String, Value>>(r#"{"b":0,"a":0}"#)
            .is_ok_and(|map| map.keys().next().is_some_and(|key| key == "b"))
    });
    *KEEPS
}

struct TextNode<'s>(&'s mut TextScan);

impl<'de> serde::de::DeserializeSeed<'de> for TextNode<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for TextNode<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }
    fn visit_bool<E>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_str<E>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let mut index = 0;
        loop {
            self.0.path.push(Step::Index(index));
            self.0.order.push(Step::Index(index));
            let element = seq.next_element_seed(TextNode(&mut *self.0));
            self.0.path.pop();
            self.0.order.pop();
            if element?.is_none() {
                return Ok(());
            }
            index += 1;
        }
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let mut member = 0;
        while let Some(key) = map.next_key::<String>()? {
            member += 1;
            let at_root = self.0.path.is_empty();
            if key == "modifierExtension" {
                // Small: a list of extensions.
                let value: Value = map.next_value()?;
                if let Some(url) = unknown_modifier_url(&value) {
                    let earlier = self
                        .0
                        .first
                        .as_ref()
                        .is_some_and(|(order, ..)| *order <= self.0.order);
                    if !earlier {
                        self.0.first =
                            Some((self.0.order.clone(), self.0.path.clone(), url.to_string()));
                    }
                }
            } else if at_root && key == "implicitRules" {
                let value: Value = map.next_value()?;
                if !value.is_null() {
                    self.0.implicit_rules = Some(value.as_str().unwrap_or_default().to_string());
                }
            } else if at_root && key == "resourceType" {
                let value: Value = map.next_value()?;
                self.0.resource_type = value.as_str().map(str::to_string);
            } else {
                self.0.order.push(if members_keep_text_order() {
                    Step::Index(member)
                } else {
                    Step::Key(key.clone())
                });
                self.0.path.push(Step::Key(key));
                let value = map.next_value_seed(TextNode(&mut *self.0));
                self.0.path.pop();
                self.0.order.pop();
                value?;
            }
        }
        Ok(())
    }
}

/// [`find_refusal`] over a resource's JSON text, without building the value:
/// memory stays proportional to the nesting depth, not to the resource. For
/// assessing stored resources, which can be tens of megabytes.
///
/// Reports what [`find_refusal`] reports for the parsed text.
///
/// ## Errors
///
/// The parse error, when `text` is not JSON.
pub fn find_refusal_in_text(text: &str) -> Result<Option<Refusal>, serde_json::Error> {
    use serde::de::DeserializeSeed;

    let mut scan = TextScan::default();
    let mut deserializer = serde_json::Deserializer::from_str(text);
    TextNode(&mut scan).deserialize(&mut deserializer)?;
    deserializer.end()?;

    let resource_type = scan.resource_type.unwrap_or_else(|| "Resource".to_string());
    if let Some(url) = scan.implicit_rules {
        if !UNDERSTOOD_IMPLICIT_RULES.contains(&url.as_str()) {
            return Ok(Some(Refusal {
                path: format!("{resource_type}.implicitRules"),
                resource_type,
                kind: RefusalKind::ImplicitRules,
                url,
            }));
        }
    }
    Ok(scan.first.map(|(_, steps, url)| {
        let mut path = resource_type.clone();
        for step in steps {
            match step {
                Step::Key(key) => {
                    path.push('.');
                    path.push_str(&key);
                }
                Step::Index(index) => path.push_str(&format!("[{index}]")),
            }
        }
        Refusal {
            resource_type,
            kind: RefusalKind::ModifierExtension,
            url,
            path,
        }
    }))
}

/// [`column_value`] for a stored resource's JSON text. Text that is not JSON
/// is not usable as a resource anyway and is recorded as assessed.
pub fn column_value_of_text(text: &str) -> String {
    match find_refusal_in_text(text) {
        Ok(Some(refusal)) => refusal.to_column(),
        Ok(None) | Err(_) => String::new(),
    }
}

// ── Stored resources ──────────────────────────────────────────────────────────

/// One stored resource that operations refuse to use.
#[derive(Debug, Clone)]
pub struct RefusedResource {
    /// `CodeSystem`, `ValueSet` or `ConceptMap`.
    pub resource_type: String,
    /// Business version of the stored resource.
    pub version: Option<String>,
    /// What to answer.
    pub refusal: Arc<Refusal>,
}

/// The stored resources that operations refuse to use, by canonical URL: the
/// rows whose `use_refusal` column holds a refusal.
///
/// It also remembers, for the stored ValueSets requests have named, which
/// canonicals they reference ([`RefusedIndex::remember`]), so that following
/// a ValueSet to a refused resource costs a statement only the first time.
/// Both parts live and die together: a backend drops the whole index after a
/// write.
#[derive(Debug)]
pub struct RefusedIndex {
    by_url: HashMap<String, Vec<RefusedResource>>,
    references: RwLock<Memo>,
    memo_budget: usize,
}

impl Default for RefusedIndex {
    fn default() -> Self {
        Self {
            by_url: HashMap::new(),
            references: RwLock::default(),
            memo_budget: MAX_REMEMBERED_BYTES,
        }
    }
}

/// What the stored ValueSets at one URL reference; `None` when the store
/// holds no ValueSet at that URL.
type StoredReferences = Option<Arc<[String]>>;

/// The remembered answers and what they are charged.
#[derive(Debug, Default)]
struct Memo {
    entries: HashMap<String, StoredReferences>,
    bytes: usize,
}

/// What an entry is charged against the memo's budget.
fn remembered_bytes(url: &str, references: &StoredReferences) -> usize {
    let strings: usize = references
        .iter()
        .flat_map(|references| references.iter())
        .map(|reference| reference.len() + std::mem::size_of::<String>())
        .sum();
    REMEMBERED_ENTRY_OVERHEAD + url.len() + strings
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

    fn get(&self, url: &str) -> Option<&[RefusedResource]> {
        self.by_url.get(url).map(Vec::as_slice)
    }

    /// The refused CodeSystem or ValueSet a ValueSet's `reference` selects.
    fn refused_dependency(&self, reference: &str) -> Option<&RefusedResource> {
        let (base, version) = split_reference(reference);
        self.get(base)?.iter().find(|entry| {
            entry.resource_type != "ConceptMap"
                && (version.is_none()
                    || entry.refusal.any_version()
                    || entry.version.is_none()
                    || entry.version.as_deref() == version)
        })
    }

    /// What a request found out about `url` before, if the memo still has
    /// it. The memo is a cache that may lose any entry at any time: nothing
    /// may depend on finding here what it stored.
    fn remembered(&self, url: &str) -> Option<StoredReferences> {
        self.references.read().ok()?.entries.get(url).cloned()
    }

    /// Keeps what the stored ValueSets at `url` reference.
    ///
    /// Requests choose the URLs, so what is kept is bounded in bytes whatever
    /// they send: a URL over [`MAX_REMEMBERED_URL_BYTES`], or an entry over an
    /// eighth of the budget, is not kept, and the memo is emptied when the
    /// next entry would take it past its budget ([`MAX_REMEMBERED_BYTES`]).
    fn remember(&self, url: &str, references: &StoredReferences) {
        let bytes = remembered_bytes(url, references);
        if url.len() > MAX_REMEMBERED_URL_BYTES || bytes > self.memo_budget / 8 {
            return;
        }
        let Ok(mut memo) = self.references.write() else {
            return;
        };
        if memo.entries.contains_key(url) {
            return;
        }
        if memo.bytes + bytes > self.memo_budget {
            // Dropped whole, so the allocation goes back too.
            *memo = Memo::default();
        }
        memo.bytes += bytes;
        memo.entries.insert(url.to_string(), references.clone());
    }

    /// (entries, bytes charged) of the memo.
    pub fn remembered_size(&self) -> (usize, usize) {
        self.references
            .read()
            .map(|memo| (memo.entries.len(), memo.bytes))
            .unwrap_or_default()
    }
}

/// A backend's cached [`RefusedIndex`].
///
/// [`Self::clear`] belongs in the backend's
/// [`invalidate_caches`](crate::traits::TerminologyCaches::invalidate_caches).
/// [`Self::get_or_load`] runs one load at a time, on a task of its own.
#[derive(Debug, Default)]
pub struct RefusedIndexCache {
    slot: RwLock<Option<Arc<RefusedIndex>>>,
    generation: AtomicU64,
    loading: Arc<tokio::sync::Mutex<()>>,
    loads: AtomicU64,
    reference_statements: AtomicU64,
}

impl RefusedIndexCache {
    /// The cached index, if one is loaded.
    pub fn get(&self) -> Option<Arc<RefusedIndex>> {
        self.slot.read().ok()?.clone()
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Keeps `index`, unless the cache was cleared since `generation`: a load
    /// that began before a write must not outlive it.
    fn store(&self, generation: u64, index: Arc<RefusedIndex>) {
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

    /// The cached index, loading it with `load` when there is none.
    ///
    /// Requests that arrive while a load runs wait for it instead of starting
    /// their own. The load runs on its own task and holds the turn until it
    /// ends, so a request that is dropped (timeout, client gone) neither
    /// cancels it nor lets a second one start beside it.
    ///
    /// ## Errors
    ///
    /// The error of `load`, or [`HtsError::Internal`] if its task panicked.
    pub async fn get_or_load<F, Fut>(
        self: &Arc<Self>,
        load: F,
    ) -> Result<Arc<RefusedIndex>, HtsError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<RefusedIndex, HtsError>> + Send + 'static,
    {
        if let Some(index) = self.get() {
            return Ok(index);
        }
        let turn = self.loading.clone().lock_owned().await;
        if let Some(index) = self.get() {
            return Ok(index);
        }
        let cache = self.clone();
        tokio::spawn(async move {
            let _turn = turn;
            let generation = cache.generation();
            cache.loads.fetch_add(1, Ordering::Relaxed);
            let index = Arc::new(load().await?);
            cache.store(generation, index.clone());
            Ok(index)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Refused-resource index task error: {e}")))?
    }

    /// Counts one statement run to read what stored ValueSets reference.
    pub fn count_reference_statement(&self) {
        self.reference_statements.fetch_add(1, Ordering::Relaxed);
    }

    /// (index loads, reference statements) since the backend was opened.
    /// Each load is one statement; tests bound the cost of a request by it.
    pub fn statement_counts(&self) -> (u64, u64) {
        (
            self.loads.load(Ordering::Relaxed),
            self.reference_statements.load(Ordering::Relaxed),
        )
    }
}

/// The canonicals a stored ValueSet references, from its `compose` and its
/// root `extension` (both as JSON text, as the backends store them):
/// included and excluded systems and value sets, and the canonical or uri
/// value of an extension such as `valueset-supplement`.
pub fn value_set_references(
    compose_json: Option<&str>,
    extension_json: Option<&str>,
) -> Vec<String> {
    let mut references: Vec<String> = Vec::new();
    for text in [compose_json, extension_json].into_iter().flatten() {
        if let Ok(value) = serde_json::from_str::<Value>(text) {
            resource_references(&value, &mut |reference| {
                if !references.iter().any(|known| known == reference) {
                    references.push(reference.to_string());
                }
            });
        }
    }
    references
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

/// [`canonical_base`] and the version the reference names, if any.
fn split_reference(reference: &str) -> (&str, Option<&str>) {
    let version = reference
        .split_once('|')
        .map(|(_, version)| version)
        .filter(|version| !version.is_empty());
    (canonical_base(reference), version)
}

/// Members of a resource whose value is a reference to a CodeSystem or a
/// ValueSet: `include.system`, `include.valueSet`, `Coding.system`,
/// `CodeSystem.supplements`, and the value of an extension.
const REFERENCE_MEMBERS: [&str; 5] = [
    "system",
    "valueSet",
    "supplements",
    "valueCanonical",
    "valueUri",
];

/// Parameters whose value is a canonical or a system URL even when it
/// arrives as a string, as every query-string parameter does.
const REFERENCE_PARAMETERS: [&str; 15] = [
    "url",
    "system",
    "valueSet",
    "useSupplement",
    "conceptMap",
    "source",
    "target",
    "sourceSystem",
    "targetSystem",
    "targetsystem",
    "context",
    "system-version",
    "check-system-version",
    "force-system-version",
    "default-valueset-version",
];

/// Visits the references a resource in use makes ([`REFERENCE_MEMBERS`]).
fn resource_references<'a>(root: &'a Value, visit: &mut impl FnMut(&'a str)) {
    let mut stack = vec![root];
    while let Some(value) = stack.pop() {
        match value {
            Value::Array(items) => stack.extend(items.iter().filter(|v| !v.is_string())),
            Value::Object(map) => {
                for (key, child) in map {
                    match child {
                        Value::String(s) if REFERENCE_MEMBERS.contains(&key.as_str()) => visit(s),
                        Value::Array(items) if REFERENCE_MEMBERS.contains(&key.as_str()) => {
                            items.iter().filter_map(Value::as_str).for_each(&mut *visit);
                            stack.push(child);
                        }
                        Value::Array(_) | Value::Object(_) => stack.push(child),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

/// Visits the references one request parameter makes: a `valueUri`,
/// `valueCanonical` or `valueUrl`, the system of a Coding or of a
/// CodeableConcept's codings, any string value of a parameter listed in
/// [`REFERENCE_PARAMETERS`], and the same in its parts. A `display`, a
/// `filter` or a code that happens to equal a canonical URL is no reference.
/// The resource a parameter carries is not looked at.
fn parameter_references<'a>(param: &'a Value, visit: &mut impl FnMut(&'a str)) {
    let Some(map) = param.as_object() else {
        return;
    };
    let named = map
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| REFERENCE_PARAMETERS.contains(&name));
    for (key, value) in map {
        match (key.as_str(), value) {
            ("resource" | "name", _) => {}
            ("part", Value::Array(parts)) => {
                for part in parts {
                    parameter_references(part, visit);
                }
            }
            ("valueUri" | "valueCanonical" | "valueUrl", Value::String(s)) => visit(s),
            ("valueCoding" | "valueCodeableConcept", _) => resource_references(value, visit),
            (key, Value::String(s)) if named && key.starts_with("value") => visit(s),
            _ => {}
        }
    }
}

/// How the request refers to canonical URLs.
#[derive(Default)]
struct References<'a> {
    /// For each canonical the request names: whether some reference has no
    /// version, and the versions the others name.
    seen: HashMap<&'a str, (bool, Vec<&'a str>)>,
}

impl<'a> References<'a> {
    fn record(&mut self, reference: &'a str) {
        let (base, version) = split_reference(reference);
        let entry = self.seen.entry(base).or_default();
        match version {
            Some(version) => entry.1.push(version),
            None => entry.0 = true,
        }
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

/// What [`scan_request`] found.
#[derive(Debug, Default)]
pub struct RequestScan {
    /// The first resource the request would use that cannot be used.
    pub refusal: Option<Refusal>,
    /// The canonical URLs the request names that may be stored ValueSets,
    /// for [`ensure_request_usable`] to follow. Empty when nothing is refused
    /// in the store.
    pub named: Vec<String>,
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
/// request names, stored resources reached through stored ValueSets. A
/// storage error if the backend cannot be read.
pub async fn ensure_request_usable<B: TerminologyBackend>(
    state: &AppState<B>,
    params: &[Value],
) -> Result<(), HtsError> {
    // Query-string requests and entries of a batch arrive here without having
    // passed `extract_parameter_array`.
    if let Some(refusal) = parameter_list_refusal(params) {
        return Err(refusal.into());
    }
    let ctx = TenantContext::system();
    let stored = state.backend().refused_resources(&ctx).await?;
    let scan = scan_request(params, &stored);
    if let Some(refusal) = scan.refusal {
        return Err(refusal.into());
    }
    follow_stored_value_sets(state.backend(), &ctx, &stored, scan.named).await
}

/// Follows the stored ValueSets among `named` through what they reference,
/// and refuses when a refused CodeSystem or ValueSet is reached.
async fn follow_stored_value_sets<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    stored: &RefusedIndex,
    named: Vec<String>,
) -> Result<(), HtsError> {
    follow_references(stored, named, |urls| async move {
        backend.value_set_references(ctx, &urls).await
    })
    .await
}

/// The walk of [`follow_stored_value_sets`], with `fetch` reading what the
/// stored ValueSets at a list of URLs reference (a URL that is no stored
/// ValueSet is left out of its answer).
///
/// One `fetch` per round asks for all URLs of the round the memo of `stored`
/// does not know. What was learned is kept for this request in a map of its
/// own: the memo is shared and lossy, and an answer it dropped must never
/// read as "references nothing".
///
/// ## Errors
///
/// [`HtsError::UnknownModifier`] when a refused resource is reached;
/// [`HtsError::ExpansionTooCostly`] when the request reaches more than
/// [`MAX_FOLLOWED_VALUE_SETS`] stored ValueSets, because going on would
/// answer from content that was not checked. Chains are followed for
/// [`MAX_REFERENCE_DEPTH`] rounds, see there for why that is enough.
async fn follow_references<F, Fut>(
    stored: &RefusedIndex,
    named: Vec<String>,
    mut fetch: F,
) -> Result<(), HtsError>
where
    F: FnMut(Vec<String>) -> Fut,
    Fut: std::future::Future<Output = Result<HashMap<String, Vec<String>>, HtsError>>,
{
    let mut visited: HashSet<String> = named.iter().cloned().collect();
    let mut frontier = named;
    let mut followed = 0usize;
    for _ in 0..MAX_REFERENCE_DEPTH {
        if frontier.is_empty() {
            break;
        }
        // This round's answers, for this request only.
        let mut known: HashMap<String, StoredReferences> = HashMap::new();
        let mut unknown: Vec<String> = Vec::new();
        for url in &frontier {
            match stored.remembered(url) {
                Some(references) => {
                    known.insert(url.clone(), references);
                }
                None => unknown.push(url.clone()),
            }
        }
        if !unknown.is_empty() {
            let mut fetched = fetch(unknown.clone()).await?;
            for url in unknown {
                let references: StoredReferences = fetched.remove(&url).map(Arc::from);
                stored.remember(&url, &references);
                known.insert(url, references);
            }
        }
        let mut next = Vec::new();
        for url in &frontier {
            let Some(Some(references)) = known.get(url) else {
                continue;
            };
            followed += 1;
            if followed > MAX_FOLLOWED_VALUE_SETS {
                return Err(HtsError::ExpansionTooCostly(format!(
                    "The request reaches more than {MAX_FOLLOWED_VALUE_SETS} stored value sets \
                     through the value sets it names, which is more than the server checks for \
                     modifier extensions and implicit rules it does not understand, so it \
                     cannot be answered"
                )));
            }
            for reference in references.iter() {
                if let Some(entry) = stored.refused_dependency(reference) {
                    return Err((*entry.refusal).clone().into());
                }
                let base = canonical_base(reference);
                if !visited.contains(base) {
                    visited.insert(base.to_string());
                    next.push(base.to_string());
                }
            }
        }
        frontier = next;
    }
    Ok(())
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
/// the request, or listed in `stored`. Does not follow stored ValueSets.
pub fn request_refusal(params: &[Value], stored: &RefusedIndex) -> Option<Refusal> {
    scan_request(params, stored).refusal
}

/// Checks the resources of the request and the stored resources it names
/// directly, and lists the URLs whose stored ValueSets remain to be followed.
pub fn scan_request(params: &[Value], stored: &RefusedIndex) -> RequestScan {
    let refused = |refusal| RequestScan {
        refusal: Some(refusal),
        named: Vec::new(),
    };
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
        return RequestScan::default();
    }

    for resource in &principals {
        if let Some(refusal) = find_refusal(resource) {
            return refused(refusal);
        }
    }
    if tx_resources.is_empty() && stored.is_empty() {
        return RequestScan::default();
    }

    // What the request names directly: its parameters, and the resources it
    // uses for certain.
    let mut references = References::default();
    for param in params {
        parameter_references(param, &mut |reference| references.record(reference));
    }
    for resource in &principals {
        resource_references(resource, &mut |reference| references.record(reference));
    }

    fn resource_url<'r>(resource: &&'r Value) -> Option<&'r str> {
        resource.get("url").and_then(Value::as_str)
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
            // A supplement with the URL of its code system is in the way of
            // every version of it.
            let version = resource
                .get("version")
                .and_then(Value::as_str)
                .filter(|_| supplement_url_refusal(resource).is_none());
            if !references.names(url, version) {
                continue;
            }
            used[index] = true;
            progressed = true;
            if let Some(refusal) = find_refusal(resource) {
                return refused(refusal);
            }
            if resource.get("resourceType").and_then(Value::as_str) == Some("ValueSet") {
                // Only its definition: the codes of an expansion are not
                // references.
                for member in ["compose", "extension"] {
                    if let Some(value) = resource.get(member) {
                        resource_references(value, &mut |reference| references.record(reference));
                    }
                }
            }
        }
        if !progressed {
            break;
        }
    }

    if stored.is_empty() {
        return RequestScan::default();
    }
    // A `tx-resource` ValueSet stands in for the stored one of the same URL.
    let shadowed: HashSet<&str> = tx_resources
        .iter()
        .filter(|r| r.get("resourceType").and_then(Value::as_str) == Some("ValueSet"))
        .filter_map(resource_url)
        .collect();
    let mut named: Vec<&str> = references.seen.keys().copied().collect();
    named.sort_unstable();
    let direct = named.iter().find_map(|url| {
        stored.get(url)?.iter().find_map(|entry| {
            let is_shadowed = entry.resource_type == "ValueSet" && shadowed.contains(url);
            let version = entry
                .version
                .as_deref()
                .filter(|_| !entry.refusal.any_version());
            (!is_shadowed && references.names(url, version)).then(|| (*entry.refusal).clone())
        })
    });
    RequestScan {
        refusal: direct,
        named: named
            .into_iter()
            .filter(|url| !shadowed.contains(url))
            .map(str::to_string)
            .collect(),
    }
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
        let entry = RefusedResource {
            resource_type: "CodeSystem".into(),
            version: Some("1.0.0".into()),
            refusal,
        };
        assert!(index.add("http://example.org/cs", entry.clone()));
        assert!(!index.add("http://example.org/cs", entry));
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
    fn only_parameters_that_carry_a_canonical_are_references() {
        let index = stored_index();
        let cs = "http://example.org/cs";
        // Query-string parameters arrive as strings.
        let string = |name: &str| vec![json!({"name": name, "valueString": cs})];
        for name in ["system", "url", "useSupplement", "targetsystem"] {
            assert!(request_refusal(&string(name), &index).is_some(), "{name}");
        }
        for name in ["filter", "display", "code", "displayLanguage", "property"] {
            assert_eq!(request_refusal(&string(name), &index), None, "{name}");
        }
        let code = vec![json!({"name": "code", "valueCode": cs})];
        assert_eq!(request_refusal(&code, &index), None);
        // A uri-typed value, a Coding and a part are references under any name.
        let typed = vec![json!({"name": "x-other", "valueCanonical": cs})];
        assert!(request_refusal(&typed, &index).is_some());
        let concept = vec![json!({"name": "codeableConcept", "valueCodeableConcept": {
            "text": "t", "coding": [{"system": cs, "code": "a"}]}})];
        assert!(request_refusal(&concept, &index).is_some());
        let part = vec![json!({"name": "validation", "part": [
            {"name": "system", "valueUri": cs}]})];
        assert!(request_refusal(&part, &index).is_some());
        // The display of a Coding is not.
        let display = vec![json!({"name": "coding", "valueCoding": {
            "system": "http://example.org/other", "code": "a", "display": cs}})];
        assert_eq!(request_refusal(&display, &index), None);
    }

    #[test]
    fn a_scan_lists_what_remains_to_be_followed() {
        let index = stored_index();
        let params = vec![
            json!({"name": "url", "valueUri": "http://example.org/vs|3"}),
            json!({"name": "filter", "valueString": "http://example.org/not-a-reference"}),
            tx(json!({
                "resourceType": "ValueSet",
                "url": "http://example.org/vs",
                "compose": {"include": [{"valueSet": ["http://example.org/vs/stored"]}]}
            })),
        ];
        let scan = scan_request(&params, &index);
        assert_eq!(scan.refusal, None);
        // The tx-resource stands in for the stored value set of its URL; what
        // it includes is still followed.
        assert_eq!(scan.named, ["http://example.org/vs/stored"]);
        // Nothing to follow when the store refuses nothing.
        assert!(
            scan_request(&params, &RefusedIndex::default())
                .named
                .is_empty()
        );
    }

    #[test]
    fn value_set_references_are_the_systems_value_sets_and_extension_canonicals() {
        let compose = json!({"include": [
            {"system": "http://example.org/cs", "version": "1",
             "concept": [{"code": "http://example.org/a-code", "display": "http://example.org/d"}]},
            {"valueSet": ["http://example.org/vs|2", "http://example.org/vs3"]}
        ], "exclude": [{"system": "http://example.org/cs"}]})
        .to_string();
        let extension = json!([
            {"url": "http://hl7.org/fhir/StructureDefinition/valueset-supplement",
             "valueCanonical": "http://example.org/supplement|1"}
        ])
        .to_string();
        let mut references = value_set_references(Some(&compose), Some(&extension));
        references.sort();
        assert_eq!(
            references,
            [
                "http://example.org/cs",
                "http://example.org/supplement|1",
                "http://example.org/vs3",
                "http://example.org/vs|2",
            ]
        );
        assert!(value_set_references(Some("not json"), None).is_empty());

        let index = stored_index();
        assert!(index.refused_dependency("http://example.org/cs").is_some());
        assert!(
            index
                .refused_dependency("http://example.org/cs|1.0.0")
                .is_some()
        );
        assert!(
            index
                .refused_dependency("http://example.org/cs|2")
                .is_none()
        );
        assert!(index.refused_dependency("http://example.org/c").is_none());
    }

    fn small_memo(budget: usize) -> RefusedIndex {
        RefusedIndex {
            memo_budget: budget,
            ..stored_index()
        }
    }

    /// What the test store answers a round with.
    type Fetched = std::future::Ready<Result<HashMap<String, Vec<String>>, HtsError>>;

    /// A store for [`follow_references`]: URL to references, counting calls.
    fn store<'a>(
        value_sets: &'a HashMap<String, Vec<String>>,
        calls: &'a std::cell::Cell<usize>,
    ) -> impl FnMut(Vec<String>) -> Fetched + 'a {
        move |urls| {
            calls.set(calls.get() + 1);
            std::future::ready(Ok(urls
                .into_iter()
                .filter_map(|url| value_sets.get(&url).map(|refs| (url, refs.clone())))
                .collect()))
        }
    }

    fn chain_to_the_refused_code_system() -> HashMap<String, Vec<String>> {
        HashMap::from([
            (
                "http://example.org/vs/a".to_string(),
                vec!["http://example.org/vs/b|1".to_string()],
            ),
            (
                "http://example.org/vs/b".to_string(),
                vec!["http://example.org/vs/c".to_string()],
            ),
            (
                "http://example.org/vs/c".to_string(),
                vec!["http://example.org/cs".to_string()],
            ),
            (
                "http://example.org/vs/clean".to_string(),
                vec!["http://example.org/other".to_string()],
            ),
        ])
    }

    fn is_refused(result: &Result<(), HtsError>) -> bool {
        matches!(result, Err(HtsError::UnknownModifier(..)))
    }

    #[tokio::test]
    async fn the_memo_answers_again_and_is_bounded_in_bytes() {
        let value_sets = chain_to_the_refused_code_system();
        let calls = std::cell::Cell::new(0);
        let index = stored_index();
        let clean = vec!["http://example.org/vs/clean".to_string()];
        assert!(
            follow_references(&index, clean.clone(), store(&value_sets, &calls))
                .await
                .is_ok()
        );
        let asked = calls.get();
        assert!(asked >= 1);
        assert!(
            follow_references(&index, clean, store(&value_sets, &calls))
                .await
                .is_ok()
        );
        assert_eq!(calls.get(), asked, "the second request reads the memo");

        // Names a request chooses: long ones are not kept, and many distinct
        // ones never take the memo past its budget.
        let budget = 64 * 1024;
        let index = small_memo(budget);
        index.remember(&"x".repeat(MAX_REMEMBERED_URL_BYTES + 1), &None);
        assert_eq!(index.remembered_size(), (0, 0));
        let wide: StoredReferences = Some(vec!["r".repeat(budget / 8)].into());
        index.remember("http://example.org/wide", &wide);
        assert_eq!(index.remembered_size(), (0, 0));
        let mut most = 0;
        for n in 0..5_000 {
            index.remember(
                &format!("http://example.org/{n}/{}", "n".repeat(1500)),
                &None,
            );
            let (entries, bytes) = index.remembered_size();
            assert!(bytes <= budget, "{bytes} bytes");
            assert!(entries * 1500 <= bytes);
            most = most.max(entries);
        }
        assert!(most > 1 && most < 5_000);
    }

    #[tokio::test]
    async fn an_answer_the_memo_dropped_is_not_read_as_no_references() {
        let value_sets = chain_to_the_refused_code_system();
        let calls = std::cell::Cell::new(0);
        // A memo with room for a handful of entries: every round of the
        // request below overflows it and loses what the request just stored.
        let index = small_memo(8 * 200);
        let mut named = vec!["http://example.org/vs/a".to_string()];
        named.extend((0..500).map(|n| format!("http://example.org/unrelated/{n}")));
        let result = follow_references(&index, named.clone(), store(&value_sets, &calls)).await;
        assert!(is_refused(&result), "{result:?}");

        // And when another task empties the memo between the rounds.
        let index = small_memo(MAX_REMEMBERED_BYTES);
        let result = follow_references(&index, named, |urls| {
            if let Ok(mut memo) = index.references.write() {
                *memo = Memo::default();
            }
            store(&value_sets, &calls)(urls)
        })
        .await;
        assert!(is_refused(&result), "{result:?}");
    }

    #[tokio::test]
    async fn names_of_the_request_do_not_use_up_the_budget_and_the_budget_fails_closed() {
        let mut value_sets = chain_to_the_refused_code_system();
        let calls = std::cell::Cell::new(0);
        // More unrelated names than the budget of followed ValueSets.
        let mut named: Vec<String> = (0..MAX_FOLLOWED_VALUE_SETS + 50)
            .map(|n| format!("http://example.org/unrelated/{n}"))
            .collect();
        named.push("http://example.org/vs/a".to_string());
        let index = stored_index();
        let result = follow_references(&index, named, store(&value_sets, &calls)).await;
        assert!(is_refused(&result), "{result:?}");

        // A ValueSet that imports more stored ValueSets than are followed,
        // the refused chain last: refused as too costly, not answered.
        let mut imports: Vec<String> = (0..MAX_FOLLOWED_VALUE_SETS)
            .map(|n| format!("http://example.org/many/{n}"))
            .collect();
        for url in &imports {
            value_sets.insert(url.clone(), Vec::new());
        }
        imports.push("http://example.org/vs/a".to_string());
        value_sets.insert("http://example.org/vs/huge".to_string(), imports);
        let index = stored_index();
        let named = vec!["http://example.org/vs/huge".to_string()];
        let result = follow_references(&index, named.clone(), store(&value_sets, &calls)).await;
        assert!(
            matches!(result, Err(HtsError::ExpansionTooCostly(_))),
            "{result:?}"
        );
        // The same from the memo.
        let result = follow_references(&index, named, store(&value_sets, &calls)).await;
        assert!(
            matches!(result, Err(HtsError::ExpansionTooCostly(_))),
            "{result:?}"
        );

        // Just inside the budget, everything is followed.
        let within: Vec<String> = (0..MAX_FOLLOWED_VALUE_SETS - 5)
            .map(|n| format!("http://example.org/many/{n}"))
            .chain(["http://example.org/vs/a".to_string()])
            .collect();
        value_sets.insert("http://example.org/vs/large".to_string(), within);
        let index = stored_index();
        let named = vec!["http://example.org/vs/large".to_string()];
        let result = follow_references(&index, named, store(&value_sets, &calls)).await;
        assert!(is_refused(&result), "{result:?}");
    }

    #[test]
    fn a_tx_resource_value_set_stands_in_for_the_stored_one() {
        let mut index = RefusedIndex::default();
        let refusal = Arc::new(Refusal {
            resource_type: "ValueSet".into(),
            kind: RefusalKind::ModifierExtension,
            url: UNKNOWN.into(),
            path: "ValueSet.compose".into(),
        });
        index.add(
            "http://example.org/vs",
            RefusedResource {
                resource_type: "ValueSet".into(),
                version: None,
                refusal,
            },
        );
        let url = json!({"name": "url", "valueUri": "http://example.org/vs"});
        assert!(request_refusal(std::slice::from_ref(&url), &index).is_some());
        let params = vec![
            url,
            tx(json!({
                "resourceType": "ValueSet",
                "url": "http://example.org/vs",
                "compose": {"include": [{"system": "http://example.org/clean"}]}
            })),
        ];
        assert_eq!(request_refusal(&params, &index), None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_requests_share_one_load_and_a_dropped_one_does_not_cancel_it() {
        let cache = Arc::new(RefusedIndexCache::default());
        let (release, gate) = tokio::sync::watch::channel(false);
        let load = |gate: tokio::sync::watch::Receiver<bool>| {
            move || async move {
                let mut gate = gate;
                while !*gate.borrow_and_update() {
                    gate.changed().await.unwrap();
                }
                Ok(stored_index())
            }
        };

        // The request that starts the load goes away while it runs.
        let first = tokio::spawn({
            let (cache, load) = (cache.clone(), load(gate.clone()));
            async move { cache.get_or_load(load).await }
        });
        while cache.statement_counts().0 == 0 {
            tokio::task::yield_now().await;
        }
        first.abort();
        let waiting: Vec<_> = (0..16)
            .map(|_| {
                let (cache, load) = (cache.clone(), load(gate.clone()));
                tokio::spawn(async move { cache.get_or_load(load).await })
            })
            .collect();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(cache.get().is_none());
        release.send(true).unwrap();
        for request in waiting {
            assert!(!request.await.unwrap().unwrap().is_empty());
        }
        assert_eq!(cache.statement_counts().0, 1, "one load for all of them");

        // A load that began before a write is not kept.
        cache.clear();
        assert!(cache.get().is_none());
        let generation = cache.generation();
        cache.clear();
        cache.store(generation, Arc::new(stored_index()));
        assert!(cache.get().is_none());
    }

    #[test]
    fn the_text_scan_reports_what_the_value_walk_reports() {
        let m = r#""modifierExtension":[{"url":"http://example.org/m"}]"#;
        let texts = [
            r#"{"resourceType":"CodeSystem","url":"u"}"#.to_string(),
            format!(r#"{{"resourceType":"CodeSystem",{m}}}"#),
            // Members out of name order: the walk over the parsed value
            // reports them by name or as written, depending on the build.
            format!(
                r#"{{"property":[{{"code":"p",{m}}}],"concept":[{{"code":"x"}},{{"z":{{{m}}},"a":[1,{{"k":{{{m}}}}}]}}],"resourceType":"CodeSystem"}}"#
            ),
            format!(r#"{{"concept":[{{"concept":[{{{m}}}],{m}}}],"resourceType":"CodeSystem"}}"#),
            format!(r#"{{{m},"implicitRules":"http://example.org/rules","resourceType":"ValueSet"}}"#),
            format!(
                r#"{{"implicitRules":"{}","compose":{{"include":[{{"filter":[{{{m}}}]}}]}},"resourceType":"ValueSet"}}"#,
                UNDERSTOOD_IMPLICIT_RULES[0]
            ),
            r#"{"resourceType":"ConceptMap","modifierExtension":[],"group":[{"modifierExtension":null}]}"#
                .to_string(),
            r#"{"modifierExtension":[{"valueBoolean":true}]}"#.to_string(),
            r#"{"resourceType":"CodeSystem","description":"\"modifierExtension\" and implicitRules","n":[1.5,-2,true,null]}"#
                .to_string(),
        ];
        for text in &texts {
            let value: Value = serde_json::from_str(text).unwrap();
            assert_eq!(
                find_refusal_in_text(text).unwrap(),
                find_refusal(&value),
                "{text}"
            );
            assert_eq!(column_value_of_text(text), column_value(&value), "{text}");
        }
        let expected = if members_keep_text_order() {
            "CodeSystem.property[0]"
        } else {
            "CodeSystem.concept[1].a[1].k"
        };
        let found = find_refusal_in_text(&texts[2]).unwrap().unwrap();
        assert_eq!(found.path, expected);
        assert!(find_refusal_in_text("{").is_err());
        assert_eq!(column_value_of_text("{"), "");
    }
}
