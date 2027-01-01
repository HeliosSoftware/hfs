//! CodeSystems a request supplies as `tx-resource`, used for that request.
//!
//! A request may carry the code systems (and supplements) it wants an
//! operation to use, without storing them. [`Overlay`] is a backend for one
//! such request: it answers for the supplied code systems from memory
//! ([`model::MemoryCodeSystem`]) and hands everything else to the stored
//! backend, so both SQL backends behave the same by construction and none of
//! their statements changes.
//!
//! # What a reference resolves to
//!
//! The store answers for what it holds; the request adds to it:
//!
//! - a supplied code system whose url **and** version the store holds is
//!   not used: the stored one answers, as if it had not been sent, whether
//!   or not the two say the same (a request cannot redefine stored
//!   content, and a client may send what the server already has);
//! - `url|version` is otherwise the supplied code system with that url and
//!   version;
//! - `url` alone is the highest version the request supplies for the url
//!   and the store does not hold (the first on a tie), else what the store
//!   resolves it to.
//!
//! Two supplied resources with one url and version must be equal; a request
//! that uses a url supplied twice with different content is refused. A
//! supplied supplement is used the same way: unless the store holds its url
//! and version.
//!
//! # What stays private to the request
//!
//! Nothing is written. The request runs on an [`AppState`] of its own whose
//! response caches are empty and dropped with it
//! ([`AppState::for_request`]), so no answer computed from a supplied
//! resource can be served to another request. The stored backend is only
//! asked about stored content.
//!
//! # Bounds
//!
//! A request that supplies nothing does not come here. One that does is
//! bounded by count, whatever its content: [`MAX_SUPPLIED_CODE_SYSTEMS`]
//! resources, [`MAX_SUPPLIED_CONCEPTS`], [`MAX_SUPPLIED_PROPERTIES`] and
//! [`MAX_SUPPLIED_DESIGNATIONS`] in all of them together (checked before
//! anything is built), [`MAX_SUPPLIED_WORK`] concept visits while it is
//! answered, and [`MAX_SUPPLIED_STORE_READS`] reads of the store made on its
//! behalf. No transitive closure is built: a hierarchy question walks the
//! edges, each concept once. A value set is evaluated once for the request,
//! however many clauses name it, and every mention of one counts as
//! [`REFERENCE_WORK`] visits even when it brings nothing in. What stays in
//! memory until the request is answered is bounded as well: one copy of each
//! definition and the codes of each evaluated value set, at most
//! [`MAX_SUPPLIED_KEPT`] of both together. The body size
//! limit bounds the bytes, and the JSON parser the nesting depth.
//!
//! What loops over concepts, clauses or references runs on a blocking
//! thread, not on one that serves other requests, and ends when the request
//! is dropped: [`Budget::charge`] is also where that is noticed.
//!
//! [`AppState`]: crate::state::AppState
//! [`AppState::for_request`]: crate::state::AppState::for_request

pub(crate) mod compose;
pub(crate) mod model;
mod overlay;
mod validate;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::error::HtsError;
use crate::traits::SupplementInfo;
use crate::types::{ExpandResponse, ExpansionContains};
use model::MemoryCodeSystem;
pub use overlay::Overlay;

/// Most CodeSystem resources (supplements included) one request may supply.
pub const MAX_SUPPLIED_CODE_SYSTEMS: usize = 256;
/// Most concepts in all the CodeSystems one request supplies.
pub const MAX_SUPPLIED_CONCEPTS: usize = 100_000;
/// Most concept properties in all the CodeSystems one request supplies.
pub const MAX_SUPPLIED_PROPERTIES: usize = 200_000;
/// Most concept designations in all the CodeSystems one request supplies.
pub const MAX_SUPPLIED_DESIGNATIONS: usize = 200_000;
/// Most concept visits (filter evaluations, hierarchy steps, codes listed)
/// spent on the supplied code systems of one request.
pub const MAX_SUPPLIED_WORK: usize = 2_000_000;
/// Concept visits one mention of a value set (`compose.include.valueSet`)
/// counts as, whatever that value set holds.
pub const REFERENCE_WORK: usize = 100;
/// Most of a request's value sets kept in memory until it is answered: the
/// codes of each one evaluated, and the JSON values of each definition read.
/// One takes some 150 bytes.
pub const MAX_SUPPLIED_KEPT: usize = 1_000_000;
/// JSON values of a definition read for one concept visit.
const VALUES_PER_VISIT: usize = 8;
/// Most reads of the store one request causes beyond those the same request
/// would make without supplied code systems: comparing a supplied resource
/// with the stored one, reading a stored value set to see what it includes,
/// and expanding the stored part of a value set.
pub const MAX_SUPPLIED_STORE_READS: usize = 64;
/// A request that supplies more than this many concepts, properties and
/// designations together is a large one: at most
/// [`MAX_LARGE_SUPPLIED_REQUESTS`] of those are answered at once.
pub const LARGE_SUPPLIED_REQUEST: usize = 10_000;
/// Most large requests ([`LARGE_SUPPLIED_REQUEST`]) answered at once. Another
/// one waits for a slot, and is refused as busy (503) when none frees up.
pub const MAX_LARGE_SUPPLIED_REQUESTS: usize = 4;

/// The work spent on supplied code systems, against its limits.
#[derive(Default)]
pub(crate) struct Budget {
    work: AtomicUsize,
    store_reads: AtomicUsize,
    kept: AtomicUsize,
}

impl Budget {
    /// Counts `more` codes or JSON values that stay in memory until the
    /// request is answered.
    pub(crate) fn keep(&self, more: usize) -> Result<(), HtsError> {
        let kept = self.kept.fetch_add(more, Ordering::Relaxed) + more;
        if kept > MAX_SUPPLIED_KEPT {
            self.release(more);
            return Err(HtsError::TooCostly(format!(
                "The value sets the request uses with the code systems it supplies \
                 (tx-resource) hold more than {MAX_SUPPLIED_KEPT} codes and elements together; \
                 store the code systems on the server, or ask for less at once"
            )));
        }
        Ok(())
    }

    /// Takes back what [`Self::keep`] counted, when it is dropped before the
    /// request is answered.
    pub(crate) fn release(&self, kept: usize) {
        self.kept.fetch_sub(kept, Ordering::Relaxed);
    }

    /// Charges `visits` concept visits, and fails when the request has been
    /// dropped in the meantime.
    pub(crate) fn charge(&self, visits: usize) -> Result<(), HtsError> {
        crate::backends::request_scope::check()?;
        let spent = self.work.fetch_add(visits, Ordering::Relaxed) + visits;
        if spent > MAX_SUPPLIED_WORK {
            return Err(HtsError::TooCostly(format!(
                "The code systems supplied with the request (tx-resource) take more than \
                 {MAX_SUPPLIED_WORK} concept visits to evaluate; store them on the server, or \
                 ask for less at once"
            )));
        }
        Ok(())
    }

    /// The concept visits charged so far.
    #[cfg(test)]
    pub(crate) fn spent(&self) -> usize {
        self.work.load(Ordering::Relaxed)
    }

    /// Charges one read of the store.
    pub(crate) fn charge_store_read(&self) -> Result<(), HtsError> {
        let spent = self.store_reads.fetch_add(1, Ordering::Relaxed) + 1;
        if spent > MAX_SUPPLIED_STORE_READS {
            return Err(HtsError::TooCostly(format!(
                "Using the code systems supplied with the request (tx-resource) takes more \
                 than {MAX_SUPPLIED_STORE_READS} reads of stored resources; store the code \
                 systems on the server, or supply fewer of them"
            )));
        }
        Ok(())
    }
}

/// One supplied CodeSystem resource with a url.
pub(crate) struct SuppliedResource {
    pub(crate) url: String,
    pub(crate) version: Option<String>,
    pub(crate) resource: Arc<Value>,
}

impl SuppliedResource {
    fn is_supplement(&self) -> bool {
        self.resource["content"].as_str() == Some("supplement")
    }
}

/// What a code system url means for the request, once resolved.
#[derive(Default)]
pub(crate) struct UrlState {
    /// The supplied versions that are used from memory, highest first.
    pub(crate) memory: Vec<Arc<MemoryCodeSystem>>,
    /// Whether the store has a code system with the url.
    pub(crate) stored: bool,
    /// The versions the store has under the url, the one an unversioned
    /// reference means there first.
    pub(crate) stored_versions: Vec<Option<String>>,
}

impl UrlState {
    /// The supplied code system a clause of a value set that names `version`
    /// is on, if any. In a compose the stored backends read a version with a
    /// dot as the start of one, or as a pattern, and any other as the very
    /// version: `1` is not `1.0.0` there, as it is for [`pick`](Self::pick).
    pub(crate) fn pick_for_clause(&self, version: Option<&str>) -> Option<&Arc<MemoryCodeSystem>> {
        let Some(asked) = version.filter(|v| !v.is_empty()) else {
            return self.memory.first();
        };
        let exact = |held: Option<&str>| held == Some(asked);
        if let Some(code_system) = self.memory.iter().find(|cs| exact(cs.version.as_deref())) {
            return Some(code_system);
        }
        if self.stored_versions.iter().any(|v| exact(v.as_deref())) {
            return None;
        }
        // SNOMED CT edition URIs, edition-only URIs and bare release dates.
        if let Some(chosen) =
            crate::snomed_edition::select(&self.memory, |cs| cs.version.as_deref(), asked)
        {
            return chosen;
        }
        if !(asked.contains('.') || asked == "x") {
            return None;
        }
        self.matching(asked)
    }

    /// The highest supplied version the pattern `version` matches: each `x`
    /// is a wildcard, and a shorter pattern matches what starts with it.
    fn matching(&self, version: &str) -> Option<&Arc<MemoryCodeSystem>> {
        let pattern: Vec<&str> = version.split('.').collect();
        self.memory.iter().find(|cs| {
            cs.version.as_deref().is_some_and(|actual| {
                let actual: Vec<&str> = actual.split('.').collect();
                pattern.len() <= actual.len()
                    && pattern
                        .iter()
                        .zip(&actual)
                        .all(|(p, a)| *p == "x" || p == a)
            })
        })
    }

    /// The supplied code system a reference to `version` means, if any.
    pub(crate) fn pick(&self, version: Option<&str>) -> Option<&Arc<MemoryCodeSystem>> {
        let Some(version) = version.filter(|v| !v.is_empty()) else {
            return self.memory.first();
        };
        if version.eq_ignore_ascii_case("current") {
            return self.memory.first();
        }
        if let Some(exact) = self
            .memory
            .iter()
            .find(|cs| cs.version.as_deref() == Some(version))
        {
            return Some(exact);
        }
        // The very version is a stored one, whatever pattern it also reads as.
        if self
            .stored_versions
            .iter()
            .any(|stored| stored.as_deref() == Some(version))
        {
            return None;
        }
        // `1.x`, `1.0.x`, and a bare number as the first segment: the
        // highest supplied version the pattern matches.
        let short = !version.contains('.') && version.chars().all(|c| c.is_ascii_digit());
        if !(version.contains(".x") || version == "x" || short) {
            return None;
        }
        self.matching(version)
    }
}

/// What names a stored value set: its url and version, or the id of its
/// resource in place of the url.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum DefinitionKey {
    Url(String, Option<String>),
    Id(String),
}

/// What a request has spent of its limits; for tests.
#[derive(Debug, Clone, Copy)]
pub struct SuppliedUsage {
    /// Of [`MAX_SUPPLIED_WORK`].
    pub work: usize,
    /// Of [`MAX_SUPPLIED_STORE_READS`].
    pub store_reads: usize,
    /// Of [`MAX_SUPPLIED_KEPT`].
    pub kept: usize,
    /// What `$validate-code` still holds of what was kept.
    pub held: usize,
}

/// The JSON values in `value`, long texts counting for several.
fn values_in(value: &Value) -> usize {
    let mut count = 0;
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        count += 1;
        match value {
            Value::String(text) => count += text.len() / 128,
            Value::Array(items) => pending.extend(items),
            Value::Object(entries) => pending.extend(entries.values()),
            _ => {}
        }
    }
    count
}

/// The CodeSystems of one request's `tx-resource` parameters.
pub struct Supplied {
    /// Those that are not supplements.
    code_systems: Vec<SuppliedResource>,
    supplements: Vec<SuppliedResource>,
    code_system_urls: HashSet<String>,
    /// What each url used so far means, or why it cannot be used.
    states: Mutex<HashMap<String, Result<Arc<UrlState>, HtsError>>>,
    /// The versions the store has of the code systems asked about so far.
    stored_versions: Mutex<HashMap<String, Arc<Vec<Option<String>>>>>,
    /// The stored value sets read so far, by the url and version asked for:
    /// one copy each, whatever refers to them.
    definitions: Mutex<HashMap<DefinitionKey, Option<Arc<Value>>>>,
    /// What validation needs to know of them, by the address of the
    /// definition, which it keeps alive.
    requested: Mutex<HashMap<usize, Arc<validate::Requested>>>,
    /// The value sets evaluated so far; see [`compose::Memos`].
    pub(crate) memos: compose::Memos,
    /// The expansions made so far, by a digest of what was asked: a batch
    /// may ask about many codes of one inline value set.
    expansions: Mutex<HashMap<String, Arc<ExpandResponse>>>,
    /// The version the request's `useSupplement` names for a supplement url.
    supplement_pins: HashMap<String, String>,
    /// For each supplement url resolved: the supplied supplement used from
    /// memory, or `None` when the stored one answers.
    supplement_states: Mutex<HashMap<String, Option<Arc<MemoryCodeSystem>>>>,
    /// What those used from memory supplement, or why one cannot be used.
    supplement_infos: Mutex<HashMap<String, Result<Option<SupplementInfo>, HtsError>>>,
    /// The urls of the supplements that are marked global.
    global_supplements: Vec<String>,
    pub(crate) budget: Budget,
    /// Concepts, properties and designations supplied, together.
    weight: usize,
    /// The slot a large request holds while it is answered.
    slot: Option<tokio::sync::OwnedSemaphorePermit>,
}

/// True when the two resources say the same, whatever their `id`, `meta`
/// and `text`.
pub(crate) fn same_content(a: &Value, b: &Value) -> bool {
    let (Some(a), Some(b)) = (a.as_object(), b.as_object()) else {
        return a == b;
    };
    let local = |key: &str| matches!(key, "id" | "meta" | "text");
    let count = |o: &serde_json::Map<String, Value>| o.keys().filter(|k| !local(k)).count();
    count(a) == count(b)
        && a.iter()
            .filter(|(key, _)| !local(key))
            .all(|(key, value)| b.get(key) == Some(value))
}

impl Supplied {
    /// The supplied CodeSystems of `params`, or `None` when there are none
    /// (the request then runs as it always did).
    ///
    /// # Errors
    ///
    /// [`HtsError::TooCostly`] when the request supplies more than the
    /// bounds of this module allow.
    pub fn from_params(params: &[Value]) -> Result<Option<Self>, HtsError> {
        let mut resources = params
            .iter()
            .filter(|p| p.get("name").and_then(Value::as_str) == Some("tx-resource"))
            .filter_map(|p| p.get("resource"))
            .filter(|r| r.get("resourceType").and_then(Value::as_str) == Some("CodeSystem"))
            .peekable();
        if resources.peek().is_none() {
            return Ok(None);
        }
        let too_many = |what: &str, limit: usize| {
            HtsError::TooCostly(format!(
                "The request supplies more than {limit} {what} as tx-resource; store the code \
                 systems on the server instead"
            ))
        };
        let mut code_systems: Vec<SuppliedResource> = Vec::new();
        let mut supplements: Vec<SuppliedResource> = Vec::new();
        let (mut count, mut concepts, mut properties, mut designations) = (0usize, 0, 0, 0);
        for resource in resources {
            count += 1;
            if count > MAX_SUPPLIED_CODE_SYSTEMS {
                return Err(too_many("CodeSystem resources", MAX_SUPPLIED_CODE_SYSTEMS));
            }
            // Counted before anything is copied or built.
            let mut pending: Vec<&Value> = vec![resource];
            while let Some(node) = pending.pop() {
                let size =
                    |name: &str| node.get(name).and_then(Value::as_array).map_or(0, Vec::len);
                properties += size("property");
                designations += size("designation");
                if let Some(children) = node.get("concept").and_then(Value::as_array) {
                    concepts += children.len();
                    pending.extend(children);
                }
                if concepts > MAX_SUPPLIED_CONCEPTS {
                    return Err(too_many("concepts", MAX_SUPPLIED_CONCEPTS));
                }
                if properties > MAX_SUPPLIED_PROPERTIES {
                    return Err(too_many("concept properties", MAX_SUPPLIED_PROPERTIES));
                }
                if designations > MAX_SUPPLIED_DESIGNATIONS {
                    return Err(too_many("concept designations", MAX_SUPPLIED_DESIGNATIONS));
                }
            }
            let Some(url) = resource.get("url").and_then(Value::as_str) else {
                continue;
            };
            let supplied = SuppliedResource {
                url: url.to_string(),
                version: resource
                    .get("version")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                resource: Arc::new(resource.clone()),
            };
            if supplied.is_supplement() {
                supplements.push(supplied);
            } else {
                code_systems.push(supplied);
            }
        }
        if code_systems.is_empty() && supplements.is_empty() {
            return Ok(None);
        }
        let mut supplied = Self {
            code_system_urls: code_systems.iter().map(|r| r.url.clone()).collect(),
            code_systems,
            supplements,
            states: Mutex::default(),
            stored_versions: Mutex::default(),
            definitions: Mutex::default(),
            requested: Mutex::default(),
            memos: compose::Memos::default(),
            expansions: Mutex::default(),
            supplement_pins: params
                .iter()
                .filter(|p| p.get("name").and_then(Value::as_str) == Some("useSupplement"))
                .filter_map(|p| p.get("valueCanonical").or_else(|| p.get("valueUri")))
                .filter_map(Value::as_str)
                .filter_map(|canonical| canonical.split_once('|'))
                .filter(|(_, version)| !version.is_empty())
                .map(|(url, version)| (url.to_string(), version.to_string()))
                .collect(),
            supplement_states: Mutex::default(),
            supplement_infos: Mutex::default(),
            global_supplements: Vec::new(),
            budget: Budget::default(),
            weight: concepts + properties + designations,
            slot: None,
        };
        supplied.global_supplements = supplied.find_global_supplements();
        Ok(Some(supplied))
    }

    /// Takes one of `slots` for the time of the request when it is a large
    /// one ([`LARGE_SUPPLIED_REQUEST`]): what it supplies is copied into
    /// memory, so only so many are held at once.
    ///
    /// # Errors
    ///
    /// [`HtsError::Busy`] when no slot frees up in time.
    pub(crate) async fn admit(
        &mut self,
        slots: &crate::slots::RequestSlots,
    ) -> Result<(), HtsError> {
        if self.weight > LARGE_SUPPLIED_REQUEST && self.slot.is_none() {
            self.slot = Some(slots.acquire().await?);
        }
        Ok(())
    }

    /// What an evaluation reads of `value_set`, for the rest of the request.
    /// An `expansion` and the narrative are not part of it.
    pub(crate) fn definition(&self, value_set: &Value) -> Result<Arc<Value>, HtsError> {
        self.definition_and_size(value_set).map(|(it, _)| it)
    }

    /// [`Self::definition`] for one that is dropped with an evaluation, with
    /// what it counts for ([`Budget::release`]).
    pub(crate) fn definition_and_size(
        &self,
        value_set: &Value,
    ) -> Result<(Arc<Value>, usize), HtsError> {
        let mut size = 1;
        self.budget.keep(1)?;
        let mut definition = serde_json::Map::new();
        for name in [
            "resourceType",
            "url",
            "version",
            "date",
            "status",
            "extension",
            "compose",
            "contained",
        ] {
            if let Some(value) = value_set.get(name) {
                let values = values_in(value);
                self.budget.charge(1 + values / VALUES_PER_VISIT)?;
                self.budget.keep(values)?;
                size += values;
                definition.insert(name.to_string(), value.clone());
            }
        }
        Ok((Arc::new(Value::Object(definition)), size))
    }

    /// The stored value set `key` names, as [`Self::remember_definition`]
    /// has it.
    pub(crate) fn known_definition(&self, key: &DefinitionKey) -> Option<Option<Arc<Value>>> {
        self.definitions.lock().ok()?.get(key).cloned()
    }

    pub(crate) fn remember_definition(&self, key: DefinitionKey, definition: Option<Arc<Value>>) {
        if let Ok(mut definitions) = self.definitions.lock() {
            definitions.insert(key, definition);
        }
    }

    pub(crate) fn known_expansion(&self, digest: &str) -> Option<Arc<ExpandResponse>> {
        self.expansions.lock().ok()?.get(digest).cloned()
    }

    /// Keeps an expansion for the rest of the request, if there is room.
    pub(crate) fn remember_expansion(&self, digest: String, expansion: &ExpandResponse) {
        let mut entries = 0;
        let mut pending: Vec<&[ExpansionContains]> = vec![&expansion.contains];
        while let Some(level) = pending.pop() {
            entries += level.len();
            pending.extend(level.iter().map(|entry| entry.contains.as_slice()));
        }
        // An entry takes the room of a few values.
        if self.budget.keep(1 + entries * 2).is_ok()
            && let Ok(mut expansions) = self.expansions.lock()
        {
            expansions.insert(digest, Arc::new(expansion.clone()));
        }
    }

    /// What validating codes against `definition` needs to know of it.
    pub(crate) fn requested(
        &self,
        definition: Arc<Value>,
    ) -> Result<Arc<validate::Requested>, HtsError> {
        let address = Arc::as_ptr(&definition) as usize;
        if let Ok(requested) = self.requested.lock()
            && let Some(known) = requested.get(&address)
        {
            return Ok(Arc::clone(known));
        }
        let new = Arc::new(validate::Requested::new(definition));
        self.budget.charge(new.clauses)?;
        if let Ok(mut requested) = self.requested.lock() {
            requested.insert(address, Arc::clone(&new));
        }
        Ok(new)
    }

    /// What the request has spent so far.
    pub(crate) fn usage(&self) -> SuppliedUsage {
        SuppliedUsage {
            work: self.budget.work.load(Ordering::Relaxed),
            store_reads: self.budget.store_reads.load(Ordering::Relaxed),
            kept: self.budget.kept.load(Ordering::Relaxed),
            held: self.memos.held(),
        }
    }

    /// True when the request supplies a code system (not a supplement).
    pub(crate) fn has_code_systems(&self) -> bool {
        !self.code_systems.is_empty()
    }

    /// True when the request supplies a code system (not a supplement) with
    /// this url.
    pub(crate) fn names(&self, url: &str) -> bool {
        self.code_system_urls.contains(url)
    }

    /// The supplied code systems with `url`, one per version, highest
    /// version first.
    ///
    /// # Errors
    ///
    /// A url the request cannot use: supplied twice in one version with
    /// different content, or also the url of a supplied supplement that
    /// supplements it ([`crate::modifiers::supplement_url_refusal`]).
    pub(crate) fn versions_of(&self, url: &str) -> Result<Vec<&SuppliedResource>, HtsError> {
        if let Some(refusal) = self
            .supplements
            .iter()
            .filter(|s| s.url == url)
            .find_map(|s| crate::modifiers::supplement_url_refusal(&s.resource))
        {
            return Err(refusal.into());
        }
        let mut out: Vec<&SuppliedResource> = Vec::new();
        for candidate in self.code_systems.iter().filter(|r| r.url == url) {
            match out.iter().find(|kept| kept.version == candidate.version) {
                Some(kept) if same_content(&kept.resource, &candidate.resource) => {}
                Some(_) => {
                    let canonical = match &candidate.version {
                        Some(version) => format!("{url}|{version}"),
                        None => url.to_string(),
                    };
                    return Err(HtsError::InvalidRequest(format!(
                        "The request supplies the CodeSystem '{canonical}' more than once \
                         (tx-resource), with different content"
                    )));
                }
                None => out.push(candidate),
            }
        }
        // Stable: the first supplied of two equal versions stays first.
        out.sort_by(|a, b| b.version.cmp(&a.version));
        Ok(out)
    }

    /// What `url` means, when that is known by now and can be used.
    pub(crate) fn state(&self, url: &str) -> Option<Arc<UrlState>> {
        self.known_state(url)?.ok()
    }

    /// What `url` means, or why it cannot be used, when that is known by now.
    pub(crate) fn known_state(&self, url: &str) -> Option<Result<Arc<UrlState>, HtsError>> {
        self.states.lock().ok()?.get(url).cloned()
    }

    pub(crate) fn remember(&self, url: &str, state: Result<Arc<UrlState>, HtsError>) {
        if let Ok(mut states) = self.states.lock() {
            states.insert(url.to_string(), state);
        }
    }

    pub(crate) fn known_stored_versions(&self, url: &str) -> Option<Arc<Vec<Option<String>>>> {
        self.stored_versions.lock().ok()?.get(url).cloned()
    }

    pub(crate) fn remember_stored_versions(&self, url: &str, versions: Arc<Vec<Option<String>>>) {
        if let Ok(mut known) = self.stored_versions.lock() {
            known.insert(url.to_string(), versions);
        }
    }

    /// The supplied supplement the request means by `url`: the version its
    /// `useSupplement` parameter names, when it names one, else the highest
    /// version supplied (the first on a tie). `None` when the request
    /// supplies no such supplement; the stored one is then used.
    pub(crate) fn supplement(&self, url: &str) -> Option<&SuppliedResource> {
        let pin = self.supplement_pins.get(url).map(String::as_str);
        self.supplements
            .iter()
            .filter(|s| s.url == url && pin.is_none_or(|v| s.version.as_deref() == Some(v)))
            .reduce(|best, s| if s.version > best.version { s } else { best })
    }

    /// True when the request supplies a supplement.
    pub(crate) fn has_supplements(&self) -> bool {
        !self.supplements.is_empty()
    }

    pub(crate) fn supplement_state(&self, url: &str) -> Option<Option<Arc<MemoryCodeSystem>>> {
        self.supplement_states.lock().ok()?.get(url).cloned()
    }

    pub(crate) fn remember_supplement(&self, url: &str, state: Option<Arc<MemoryCodeSystem>>) {
        if let Ok(mut states) = self.supplement_states.lock() {
            states.insert(url.to_string(), state);
        }
    }

    pub(crate) fn supplement_info(
        &self,
        url: &str,
    ) -> Option<Result<Option<SupplementInfo>, HtsError>> {
        self.supplement_infos.lock().ok()?.get(url).cloned()
    }

    pub(crate) fn remember_supplement_info(
        &self,
        url: &str,
        info: Result<Option<SupplementInfo>, HtsError>,
    ) {
        if let Ok(mut infos) = self.supplement_infos.lock() {
            infos.insert(url.to_string(), info);
        }
    }

    /// The urls of the supplied supplements that are marked global.
    pub(crate) fn global_supplements(&self) -> &[String] {
        &self.global_supplements
    }

    fn find_global_supplements(&self) -> Vec<String> {
        let mut urls: Vec<&str> = Vec::new();
        for supplement in &self.supplements {
            if !urls.contains(&supplement.url.as_str()) {
                urls.push(&supplement.url);
            }
        }
        urls.into_iter()
            .filter_map(|url| self.supplement(url))
            .filter(|s| {
                s.resource["extension"].as_array().is_some_and(|exts| {
                    exts.iter().any(|e| {
                        e["url"].as_str() == Some(crate::traits::SUPPLEMENT_GLOBAL_EXTENSION_URL)
                            && e["valueBoolean"].as_bool() == Some(true)
                    })
                })
            })
            .map(|s| s.url.clone())
            .collect()
    }
}

/// What a supplied supplement supplements.
pub(crate) fn supplement_info(supplement: &SuppliedResource) -> Option<SupplementInfo> {
    let target = supplement.resource["supplements"].as_str()?;
    Some(SupplementInfo::from_canonical(
        target,
        &supplement.url,
        supplement.version.as_deref(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tx(resource: Value) -> Value {
        json!({"name": "tx-resource", "resource": resource})
    }

    fn code_system(url: &str, version: &str, concepts: usize) -> Value {
        let concepts: Vec<Value> = (0..concepts)
            .map(|i| json!({"code": format!("c{i}")}))
            .collect();
        json!({"resourceType": "CodeSystem", "url": url, "version": version,
               "content": "complete", "concept": concepts})
    }

    #[test]
    fn a_request_without_supplied_code_systems_has_none() {
        let params = vec![
            json!({"name": "url", "valueUri": "http://x"}),
            tx(json!({"resourceType": "ValueSet", "url": "http://vs"})),
        ];
        assert!(Supplied::from_params(&params).unwrap().is_none());
    }

    /// Only so many large requests are held in memory at once, counted, and
    /// a small one never waits for them.
    #[tokio::test]
    async fn large_requests_are_answered_a_few_at_a_time() {
        let slots =
            crate::slots::RequestSlots::new(2, std::time::Duration::from_millis(20), "busy");
        let supply = |concepts: usize| {
            Supplied::from_params(&[tx(code_system("http://cs", "1", concepts))])
                .unwrap()
                .unwrap()
        };
        let mut first = supply(LARGE_SUPPLIED_REQUEST + 1);
        let mut second = supply(LARGE_SUPPLIED_REQUEST + 1);
        let mut third = supply(LARGE_SUPPLIED_REQUEST + 1);
        first.admit(&slots).await.unwrap();
        second.admit(&slots).await.unwrap();
        assert!(matches!(third.admit(&slots).await, Err(HtsError::Busy(_))));
        // At the threshold a request is not a large one.
        let mut small = supply(LARGE_SUPPLIED_REQUEST);
        small.admit(&slots).await.unwrap();
        assert!(small.slot.is_none());
        // The slot goes with the request.
        drop(first);
        third.admit(&slots).await.unwrap();
        assert!(third.slot.is_some());
        drop(second);
    }

    #[test]
    fn the_resource_count_is_bounded() {
        let at: Vec<Value> = (0..MAX_SUPPLIED_CODE_SYSTEMS)
            .map(|i| tx(code_system(&format!("http://cs/{i}"), "1", 0)))
            .collect();
        assert!(Supplied::from_params(&at).unwrap().is_some());
        let mut over = at;
        over.push(tx(code_system("http://cs/more", "1", 0)));
        assert!(matches!(
            Supplied::from_params(&over),
            Err(HtsError::TooCostly(_))
        ));
    }

    #[test]
    fn the_concept_count_is_bounded_over_all_resources_and_levels() {
        let half = MAX_SUPPLIED_CONCEPTS / 2;
        let nested = |extra: usize| {
            let mut cs = code_system("http://cs/b", "1", half - 1);
            // One concept that nests `extra` more.
            let inner: Vec<Value> = (0..extra)
                .map(|i| json!({"code": format!("n{i}")}))
                .collect();
            cs["concept"]
                .as_array_mut()
                .unwrap()
                .push(json!({"code": "p", "concept": inner}));
            cs
        };
        let at = vec![tx(code_system("http://cs/a", "1", half)), tx(nested(0))];
        assert!(Supplied::from_params(&at).unwrap().is_some());
        let over = vec![tx(code_system("http://cs/a", "1", half)), tx(nested(1))];
        assert!(matches!(
            Supplied::from_params(&over),
            Err(HtsError::TooCostly(_))
        ));
    }

    #[test]
    fn properties_and_designations_are_bounded() {
        let with = |name: &str, per_concept: usize, concepts: usize| {
            let entries: Vec<Value> = (0..per_concept)
                .map(|i| json!({"code": "p", "valueString": i.to_string(), "value": "d"}))
                .collect();
            let concepts: Vec<Value> = (0..concepts)
                .map(|i| json!({"code": format!("c{i}"), name: entries}))
                .collect();
            vec![tx(json!({"resourceType": "CodeSystem", "url": "http://cs",
                           "content": "complete", "concept": concepts}))]
        };
        for (name, limit) in [
            ("property", MAX_SUPPLIED_PROPERTIES),
            ("designation", MAX_SUPPLIED_DESIGNATIONS),
        ] {
            assert!(
                Supplied::from_params(&with(name, 100, limit / 100))
                    .unwrap()
                    .is_some()
            );
            assert!(matches!(
                Supplied::from_params(&with(name, 100, limit / 100 + 1)),
                Err(HtsError::TooCostly(_))
            ));
        }
    }

    #[test]
    fn versions_are_listed_highest_first_and_equal_copies_once() {
        let params = vec![
            tx(code_system("http://cs", "1.0.0", 1)),
            tx(code_system("http://cs", "2.0.0", 1)),
            tx(code_system("http://cs", "2.0.0", 1)),
        ];
        let supplied = Supplied::from_params(&params).unwrap().unwrap();
        let versions: Vec<_> = supplied
            .versions_of("http://cs")
            .unwrap()
            .iter()
            .map(|r| r.version.clone().unwrap())
            .collect();
        assert_eq!(versions, ["2.0.0", "1.0.0"]);
    }

    #[test]
    fn one_version_supplied_twice_with_different_content_is_refused() {
        let params = vec![
            tx(code_system("http://cs", "1.0.0", 1)),
            tx(code_system("http://cs", "1.0.0", 2)),
        ];
        let supplied = Supplied::from_params(&params).unwrap().unwrap();
        assert!(matches!(
            supplied.versions_of("http://cs"),
            Err(HtsError::InvalidRequest(_))
        ));
    }

    #[test]
    fn same_content_ignores_what_a_server_assigns() {
        let a = json!({"resourceType": "CodeSystem", "id": "a", "url": "http://cs",
                       "meta": {"versionId": "3"}, "concept": [{"code": "x"}]});
        let b = json!({"resourceType": "CodeSystem", "url": "http://cs",
                       "text": {"status": "generated"}, "concept": [{"code": "x"}]});
        assert!(same_content(&a, &b));
        let c = json!({"resourceType": "CodeSystem", "url": "http://cs",
                       "concept": [{"code": "y"}]});
        assert!(!same_content(&a, &c));
    }

    /// A supplied version wins over a higher stored one that the same pin
    /// matches, as it does for a url without a version.
    #[test]
    fn a_wildcard_pin_prefers_the_supplied_versions() {
        let supplied = |version: &str| {
            let mut resource = code_system("http://cs", version, 1);
            resource["version"] = json!(version);
            Arc::new(MemoryCodeSystem::build(Arc::new(resource)))
        };
        let state = UrlState {
            memory: vec![supplied("1.4.0"), supplied("1.2.0")],
            stored: true,
            stored_versions: vec![Some("1.9.0".into()), Some("2.0.0".into())],
        };
        let picked = |version| {
            let code_system = state.pick_for_clause(Some(version));
            code_system.and_then(|cs| cs.version.clone())
        };
        assert_eq!(picked("1.x").as_deref(), Some("1.4.0"));
        assert_eq!(picked("1.2").as_deref(), Some("1.2.0"));
        assert_eq!(picked("1.9.0"), None);
        assert_eq!(picked("2.x"), None);
    }

    #[test]
    fn the_work_budget_refuses_past_its_limit() {
        let budget = Budget::default();
        budget.charge(MAX_SUPPLIED_WORK).unwrap();
        assert!(matches!(budget.charge(1), Err(HtsError::TooCostly(_))));
        let budget = Budget::default();
        for _ in 0..MAX_SUPPLIED_STORE_READS {
            budget.charge_store_read().unwrap();
        }
        assert!(matches!(
            budget.charge_store_read(),
            Err(HtsError::TooCostly(_))
        ));
    }
}
