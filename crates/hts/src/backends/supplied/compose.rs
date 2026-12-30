//! Evaluating a value set that includes a supplied code system.
//!
//! A value set that names no supplied code system, directly or through the
//! value sets it imports, is expanded by the stored backend exactly as
//! without the overlay. One that does is put together here:
//!
//! - the clauses on a supplied code system are selected in memory
//!   ([`MemoryCodeSystem::select`]);
//! - all the clauses that need nothing supplied are expanded by the stored
//!   backend, as **one** inline value set, with the request's text filter,
//!   restrictions, hierarchy and paging: a large stored code system is paged
//!   there, not loaded;
//! - a clause that imports a value set which itself uses a supplied code
//!   system is expanded in the request and intersected.
//!
//! The codes selected in memory before the first stored clause come first,
//! then the stored part, then the rest. `total` counts all three and
//! `count` / `offset` page through them in that order.
//!
//! # Excludes
//!
//! `compose.exclude` applies to the result of all the includes together. An
//! exclude the request evaluates is handed to the store as a list of codes,
//! for the stored part; one the store evaluates is also applied to the codes
//! that were selected here ([`Evaluation::deny_what_the_store_excludes`]).
//! What an exclude means for the versions of a code is what it means to the
//! stored backends; see [`Denied`].
//!
//! # Every value set once
//!
//! The value sets that lead to one another are walked once and without
//! recursion ([`Evaluation::explore`]), which tells those that use a supplied
//! code system. Each of those is evaluated at most once for the request
//! ([`Memo`]). A mention is charged [`REFERENCE_WORK`](super::REFERENCE_WORK)
//! when the walk meets it, and the codes it brings in every time they are
//! used, so a request cannot grow its cost without spending its budget.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use helios_persistence::tenant::TenantContext;
use serde_json::{Value, json};

use super::model::MemoryCodeSystem;
use super::overlay::Overlay;
use super::validate::{Members, Requested};
use super::{DefinitionKey, REFERENCE_WORK};
use crate::backends::compose_parameters;
use crate::backends::expansion_restriction::ExpansionRestriction;
use crate::backends::hierarchy::{ConceptKey, nest_expansion};
use crate::backends::request_rows;
use crate::backends::supplement_filters;
use crate::backends::validate_answer::resolve_ver_against_candidates;
use crate::backends::{NOTHING_RESOLVED, sha256_hex};
use crate::error::HtsError;
use crate::traits::{CodeSystemOperations, TerminologyBackend};
use crate::tx_resources::TxValueSets;
use crate::types::{ExpandRequest, ExpandResponse, ExpansionContains};

/// Deepest chain of value set imports followed for a supplied code system.
/// The stored backend has its own bound for the imports it follows.
const MAX_IMPORT_DEPTH: usize = 8;

/// How the refusal of a code system version nobody has starts, until the
/// operations layer words it.
pub(super) const UNKNOWN_VERSION: &str = "__UNKNOWN_CS_VERSION_EXP__:";

type Boxed<'a, T> = Pin<Box<dyn Future<Output = Result<T, HtsError>> + Send + 'a>>;

// ── Codes ───────────────────────────────────────────────────────────────────

/// One code of an evaluated value set. A supplied one is its place in the
/// code system: only what is returned is copied out.
#[derive(Clone)]
pub(super) enum Code {
    Supplied(Arc<MemoryCodeSystem>, u32),
    Stored(Arc<StoredCode>),
}

impl Code {
    pub(super) fn system(&self) -> &str {
        match self {
            Code::Supplied(code_system, _) => &code_system.url,
            Code::Stored(entry) => &entry.system,
        }
    }

    pub(super) fn version(&self) -> Option<&str> {
        match self {
            Code::Supplied(code_system, _) => code_system.version.as_deref(),
            Code::Stored(entry) => entry.version.as_deref(),
        }
    }

    pub(super) fn code(&self) -> &str {
        match self {
            Code::Supplied(code_system, index) => code_system.code(*index),
            Code::Stored(entry) => &entry.code,
        }
    }

    pub(super) fn display(&self) -> Option<&str> {
        match self {
            Code::Supplied(code_system, index) => code_system.display(*index),
            Code::Stored(entry) => entry.display.as_deref(),
        }
    }

    pub(super) fn entry(&self) -> ExpansionContains {
        match self {
            Code::Supplied(code_system, index) => code_system.entry(*index),
            Code::Stored(entry) => match &entry.rest {
                Some(whole) => (**whole).clone(),
                None => ExpansionContains {
                    system: entry.system.to_string(),
                    version: entry.version.as_deref().map(str::to_string),
                    code: entry.code.to_string(),
                    display: entry.display.as_deref().map(str::to_string),
                    is_abstract: None,
                    inactive: None,
                    designations: Vec::new(),
                    properties: Vec::new(),
                    extensions: Vec::new(),
                    contains: Vec::new(),
                },
            },
        }
    }

    fn key(&self) -> (&str, &str) {
        (self.system(), self.code())
    }
}

/// A code the store gave. Many are held at once, so what they share is
/// shared.
pub(super) struct StoredCode {
    system: Arc<str>,
    version: Option<Arc<str>>,
    code: Box<str>,
    display: Option<Box<str>>,
    /// The entry itself, when it says more than the above.
    rest: Option<Box<ExpansionContains>>,
}

fn stored_codes(entries: Vec<ExpansionContains>) -> Vec<Code> {
    let mut texts: HashSet<Arc<str>> = HashSet::new();
    let mut shared = |text: &str| -> Arc<str> {
        if let Some(known) = texts.get(text) {
            return Arc::clone(known);
        }
        let new: Arc<str> = text.into();
        texts.insert(Arc::clone(&new));
        new
    };
    entries
        .into_iter()
        .map(|entry| {
            let plain = entry.is_abstract.is_none()
                && entry.inactive.is_none()
                && entry.designations.is_empty()
                && entry.properties.is_empty()
                && entry.extensions.is_empty()
                && entry.contains.is_empty();
            Code::Stored(Arc::new(StoredCode {
                system: shared(&entry.system),
                version: entry.version.as_deref().map(&mut shared),
                code: entry.code.as_str().into(),
                display: entry.display.as_deref().map(Into::into),
                rest: (!plain).then(|| Box::new(entry)),
            }))
        })
        .collect()
}

/// Codes listed once each, by the rule of
/// [`dedupe_expansion`](crate::backends::expansion_restriction::dedupe_expansion):
/// two versions of one code are two entries, and an entry without a version
/// stands for whichever version the others name.
#[derive(Default)]
struct Distinct {
    seen: HashMap<String, HashMap<String, Vec<Option<String>>>>,
}

impl Distinct {
    /// True the first time `code` comes by.
    fn first(&mut self, code: &Code) -> bool {
        let version = code.version();
        let codes = match self.seen.get_mut(code.system()) {
            Some(codes) => codes,
            None => self.seen.entry(code.system().to_string()).or_default(),
        };
        match codes.get_mut(code.code()) {
            Some(versions) => {
                let repeat = versions
                    .iter()
                    .any(|v| v.is_none() || version.is_none() || v.as_deref() == version);
                if !repeat {
                    versions.push(version.map(str::to_string));
                }
                !repeat
            }
            None => {
                codes.insert(code.code().to_string(), vec![version.map(str::to_string)]);
                true
            }
        }
    }
}

/// What the excludes of a value set leave out.
///
/// As in the stored backends: a code goes whatever version of its code system
/// it is from, except that a clause that lists codes of one version takes out
/// those of that version (unless the value set says `versionsMatch=true`),
/// and so does any clause that names a version when it says
/// `versionsMatch=false`.
#[derive(Default)]
struct Denied {
    /// Codes by system, of any version.
    any: BTreeMap<String, HashSet<String>>,
    /// Codes by system and version.
    at: BTreeMap<String, BTreeMap<String, HashSet<String>>>,
}

impl Denied {
    /// Leaves out `code`; of `version` only, when one is given.
    fn add(&mut self, system: &str, version: Option<&str>, code: &str) {
        let codes = match version {
            None => self.any.entry(system.to_string()).or_default(),
            Some(version) => self
                .at
                .entry(system.to_string())
                .or_default()
                .entry(version.to_string())
                .or_default(),
        };
        codes.insert(code.to_string());
    }

    fn denies(&self, code: &Code) -> bool {
        self.any
            .get(code.system())
            .is_some_and(|codes| codes.contains(code.code()))
            || code.version().is_some_and(|version| {
                self.at
                    .get(code.system())
                    .and_then(|versions| versions.get(version))
                    .is_some_and(|codes| codes.contains(code.code()))
            })
    }

    fn len(&self) -> usize {
        self.any.values().map(HashSet::len).sum::<usize>()
            + self
                .at
                .values()
                .flat_map(BTreeMap::values)
                .map(HashSet::len)
                .sum::<usize>()
    }

    /// The same as exclude clauses that list the codes, for the systems
    /// `wanted` accepts. In order, so that the same request asks the store
    /// for the same value set.
    fn clauses(&self, wanted: impl Fn(&str) -> bool) -> Vec<Value> {
        let listed = |codes: &HashSet<String>| -> Vec<Value> {
            let mut codes: Vec<&String> = codes.iter().collect();
            codes.sort_unstable();
            codes.iter().map(|code| json!({"code": code})).collect()
        };
        let mut out = Vec::new();
        for (system, codes) in self.any.iter().filter(|(system, _)| wanted(system)) {
            out.push(json!({"system": system, "concept": listed(codes)}));
        }
        for (system, versions) in self.at.iter().filter(|(system, _)| wanted(system)) {
            for (version, codes) in versions {
                out.push(json!({"system": system, "version": version, "concept": listed(codes)}));
            }
        }
        out
    }
}

// ── What the clauses say ────────────────────────────────────────────────────

fn clauses<'v>(value_set: &'v Value, name: &str) -> &'v [Value] {
    value_set["compose"][name]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn references(clause: &Value) -> impl Iterator<Item = &str> {
    clause["valueSet"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn has_references(clause: &Value) -> bool {
    references(clause).next().is_some()
}

fn text<'v>(clause: &'v Value, name: &str) -> Option<&'v str> {
    clause[name].as_str().filter(|text| !text.is_empty())
}

fn filled(clause: &Value, name: &str) -> bool {
    clause[name].as_array().is_some_and(|a| !a.is_empty())
}

/// `compose` for the store, which gets the codes of an exclude listed by
/// version: with `versionsMatch=true` it would take them out in every
/// version. What the parameter says is written into the clauses instead.
fn without_versions_match(compose: &mut Value) {
    if compose_parameters::versions_match(compose) != Some(true) {
        return;
    }
    if let Some(extensions) = compose["extension"].as_array_mut() {
        extensions.retain(|extension| {
            let of_one = json!({"extension": [extension]});
            compose_parameters::texts(&of_one, "versionsMatch")
                .next()
                .is_none()
        });
    }
    for clause in compose["exclude"].as_array_mut().into_iter().flatten() {
        if filled(clause, "concept")
            && !has_references(clause)
            && let Some(object) = clause.as_object_mut()
        {
            object.remove("version");
        }
    }
}

/// Bytes of a request read for one concept visit.
const BYTES_PER_VISIT: usize = 512;

// ── What the request has found out ──────────────────────────────────────────

/// Which clauses of a value set count, by their positions.
#[derive(Default)]
pub(super) struct Selection {
    pub(super) include: Vec<u32>,
    pub(super) exclude: Vec<u32>,
}

/// Where a value set is, and what of it counts. A selection does not copy
/// the clauses.
#[derive(Clone)]
struct Place {
    root: Arc<Value>,
    /// Where in `root` it is: positions in `contained`, outermost first.
    path: Vec<usize>,
    /// Only these of its clauses, when it is not the whole value set.
    only: Option<Arc<Selection>>,
}

impl Place {
    fn value_set(&self) -> &Value {
        self.path
            .iter()
            .fold(&self.root, |value, &index| &value["contained"][index])
    }

    /// The clauses `name` (`include` or `exclude`) of it that count.
    fn clauses(&self, name: &str) -> Vec<&Value> {
        let all = clauses(self.value_set(), name);
        match self.only.as_deref() {
            None => all.iter().collect(),
            Some(only) => {
                let picked = if name == "include" {
                    &only.include
                } else {
                    &only.exclude
                };
                picked.iter().map(|&at| &all[at as usize]).collect()
            }
        }
    }
}

/// A value set met on the way.
struct Node {
    place: Place,
    /// The node of the whole value set, for one of which only some clauses
    /// count. What it contains is found there.
    whole: Option<usize>,
    /// The value set that contains this one.
    container: Option<usize>,
    /// What the messages call it.
    name: String,
    /// The value sets it contains, by id. Filled when first asked for.
    contained: Option<HashMap<String, usize>>,
    /// The `system-version` defaults its compose declares, by system.
    system_versions: Arc<HashMap<String, String>>,
    explored: bool,
    /// It uses a supplied code system from memory, itself or through what it
    /// imports. Known once it is explored.
    touches: bool,
    /// A filter in it, or in what it imports, can read the properties of a
    /// supplement: its codes depend on the supplements asked for. Known once
    /// it is explored.
    reads_supplements: bool,
    /// It takes codes, itself or through what it imports, from a stored
    /// version of a code system that the request also supplies, or can: it
    /// imports a value set not found here. Known once it is explored.
    beside_supplied: bool,
    /// The supplements it asks for that declare properties.
    asks: Option<Asked>,
    /// The value sets that import it.
    importers: Vec<usize>,
    /// Its codes are being put together: coming here again is a cycle.
    evaluating: bool,
    /// Its codes, by the supplements asked for where it is evaluated; one
    /// entry unless [`Self::reads_supplements`].
    codes: HashMap<Asked, Evaluated>,
    /// Known once it is evaluated; see [`Memo::unknown_pins`].
    unknown_pins: BTreeSet<String>,
}

/// The URLs of the supplements asked for on the way to a value set: by the
/// request, by the value set and by those that import it. Only those that
/// declare properties, since nothing else of a supplement decides what a
/// value set holds; in order.
type Asked = Arc<BTreeSet<String>>;

struct Evaluated {
    codes: Arc<Vec<Code>>,
    /// The longest chain of imports below it that lead to a supplied code
    /// system.
    height: usize,
}

/// What the evaluations of one request with the same parameters share.
#[derive(Default)]
pub(super) struct Memo {
    nodes: Vec<Node>,
    /// The value set each canonical reference names.
    canonical: HashMap<String, Option<usize>>,
    /// The value sets codes are validated against, by the address of the
    /// definition, which the node keeps alive.
    validated: HashMap<usize, usize>,
    /// The same with only the clauses for one code system, by the node of
    /// the whole value set and that code system. One stands for all those
    /// that no clause names.
    narrowed: HashMap<(usize, Option<String>), usize>,
    /// Whether the store has a code system.
    stored_systems: HashMap<String, bool>,
    /// Of the value set being evaluated: `system|version` of the clauses, its
    /// own and those of what it imports, that pin a version nobody has.
    unknown_pins: BTreeSet<String>,
    /// What the store has resolved for the evaluations, and whether the value
    /// set being evaluated was before, for other supplements: the reads the
    /// store repeats count as they do within one expansion.
    part: request_rows::EvaluationPart,
    /// What the request asks for itself, once known.
    asked: Option<Asked>,
    /// What this holds of the limit on what a request keeps, apart from the
    /// stored definitions, which the request keeps in any case.
    kept: usize,
    /// The codes of the value sets codes are validated against, by node.
    pub(super) members: HashMap<usize, Arc<Members>>,
}

impl Memo {
    fn add(
        &mut self,
        root: Arc<Value>,
        path: Vec<usize>,
        container: Option<usize>,
        name: String,
    ) -> usize {
        let place = Place {
            root,
            path,
            only: None,
        };
        let compose = &place.value_set()["compose"];
        let mut system_versions = HashMap::new();
        for (system, version) in compose_parameters::system_version_defaults(compose) {
            system_versions.entry(system).or_insert(version);
        }
        self.push(place, None, container, name, Arc::new(system_versions))
    }

    fn push(
        &mut self,
        place: Place,
        whole: Option<usize>,
        container: Option<usize>,
        name: String,
        system_versions: Arc<HashMap<String, String>>,
    ) -> usize {
        self.nodes.push(Node {
            place,
            whole,
            container,
            name,
            contained: None,
            system_versions,
            explored: false,
            touches: false,
            reads_supplements: false,
            beside_supplied: false,
            asks: None,
            importers: Vec::new(),
            evaluating: false,
            codes: HashMap::new(),
            unknown_pins: BTreeSet::new(),
        });
        self.nodes.len() - 1
    }

    /// A node for `value_set`, the one the request names.
    pub(super) fn root(&mut self, value_set: Arc<Value>) -> usize {
        let label = value_set["url"].as_str().unwrap_or("(inline)").to_string();
        self.add(value_set, Vec::new(), None, label)
    }

    /// The node of the value set codes are validated against, with only the
    /// clauses that can hold a code of `system`: a large stored code system
    /// beside them is not expanded.
    pub(super) fn validated(&mut self, requested: &Requested, system: Option<&str>) -> usize {
        let address = Arc::as_ptr(&requested.value_set) as usize;
        let whole = match self.validated.get(&address) {
            Some(&node) => node,
            None => {
                let node = self.root(Arc::clone(&requested.value_set));
                self.validated.insert(address, node);
                node
            }
        };
        let Some(system) = system else {
            return whole;
        };
        let named = requested.names(system).then(|| system.to_string());
        let key = (whole, named);
        if let Some(&node) = self.narrowed.get(&key) {
            return node;
        }
        let of = &self.nodes[whole];
        let place = Place {
            only: Some(Arc::new(requested.selection(system))),
            ..of.place.clone()
        };
        let name = of.name.clone();
        let system_versions = Arc::clone(&of.system_versions);
        let node = self.push(place, Some(whole), None, name, system_versions);
        self.narrowed.insert(key, node);
        node
    }

    /// `node`, or the whole value set when it stands for a part of one.
    fn whole(&self, node: usize) -> usize {
        self.nodes[node].whole.unwrap_or(node)
    }

    /// The contained value set `id` for a clause of `holder`: the one it
    /// contains itself, else that of the resource it is contained in.
    fn contained(&mut self, holder: usize, id: &str) -> Option<usize> {
        let mut at = Some(self.whole(holder));
        while let Some(node) = at {
            if self.nodes[node].contained.is_none() {
                let place = self.place(node);
                let mut by_id: HashMap<String, usize> = HashMap::new();
                let resources = place.value_set()["contained"].as_array();
                for (index, resource) in resources.into_iter().flatten().enumerate() {
                    if resource["resourceType"].as_str() != Some("ValueSet") {
                        continue;
                    }
                    let Some(resource_id) = resource["id"].as_str() else {
                        continue;
                    };
                    if by_id.contains_key(resource_id) {
                        continue;
                    }
                    let mut inner = place.path.clone();
                    inner.push(index);
                    let child = self.add(
                        Arc::clone(&place.root),
                        inner,
                        Some(node),
                        format!("#{resource_id}"),
                    );
                    by_id.insert(resource_id.to_string(), child);
                }
                self.nodes[node].contained = Some(by_id);
            }
            let known = self.nodes[node].contained.as_ref();
            if let Some(&child) = known.and_then(|by_id| by_id.get(id)) {
                return Some(child);
            }
            at = self.nodes[node].container;
        }
        None
    }

    fn place(&self, node: usize) -> Place {
        self.nodes[node].place.clone()
    }

    pub(super) fn touches(&self, node: usize) -> bool {
        self.nodes[node].touches
    }

    /// The clauses that pin a version nobody has, of an evaluated `node`.
    pub(super) fn unknown_pins(&self, node: usize) -> Vec<String> {
        self.nodes[node].unknown_pins.iter().cloned().collect()
    }
}

/// The parameters of a request that decide what a value set holds. Value sets
/// are evaluated once for those that agree on them.
#[derive(Clone, PartialEq, Eq, Hash, Default)]
pub(super) struct Scope {
    /// Codes are validated: a clause on a version nobody has is noted and
    /// selects nothing, as in the stored backends.
    validating: bool,
    value_set_versions: BTreeMap<String, String>,
    force_system_versions: BTreeMap<String, String>,
    system_versions: BTreeMap<String, String>,
    use_supplements: BTreeSet<String>,
}

impl Scope {
    pub(super) fn of(req: &ExpandRequest, validating: bool) -> Self {
        let sorted = |map: &HashMap<String, String>| -> BTreeMap<String, String> {
            map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        Self {
            validating,
            value_set_versions: sorted(&req.default_value_set_versions),
            force_system_versions: sorted(&req.force_system_versions),
            system_versions: sorted(&req.system_version_defaults),
            use_supplements: req.use_supplements.iter().cloned().collect(),
        }
    }
}

/// The [`Memo`] of each [`Scope`] of a request.
#[derive(Default)]
pub(crate) struct Memos(Mutex<HashMap<Scope, Arc<tokio::sync::Mutex<Memo>>>>);

impl Memos {
    /// The JSON values of the definitions and the codes held by the
    /// evaluations, each counted once however many share it.
    pub(super) fn held(&self) -> usize {
        let memos: Vec<_> = match self.0.lock() {
            Ok(memos) => memos.values().cloned().collect(),
            Err(_) => return 0,
        };
        let mut seen: HashSet<usize> = HashSet::new();
        let mut held = 0;
        for memo in memos.iter().filter_map(|memo| memo.try_lock().ok()) {
            for node in &memo.nodes {
                if seen.insert(Arc::as_ptr(&node.place.root) as usize) {
                    held += super::values_in(&node.place.root);
                }
                for Evaluated { codes, .. } in node.codes.values() {
                    if seen.insert(Arc::as_ptr(codes) as usize) {
                        held += codes.len();
                    }
                }
            }
        }
        held
    }

    pub(super) fn of(&self, scope: Scope) -> Arc<tokio::sync::Mutex<Memo>> {
        match self.0.lock() {
            Ok(mut memos) => Arc::clone(memos.entry(scope).or_default()),
            Err(_) => Arc::default(),
        }
    }
}

// ── Evaluation ──────────────────────────────────────────────────────────────

/// How one compose clause is answered.
enum Part {
    /// By the codes selected in the request.
    Memory(Vec<Code>),
    /// By the stored backend.
    Stored,
}

/// The clauses of a value set, evaluated as far as the request can.
#[derive(Default)]
struct Parts {
    /// The codes selected here before the first stored clause, and after it,
    /// each listed once and without what the excludes leave out.
    before: Vec<Code>,
    after: Vec<Code>,
    /// What the store has to add, as a value set of its own.
    stored: Option<Value>,
    warnings: Vec<String>,
    height: usize,
}

/// One evaluation for a request that supplies code systems. Runs on a
/// request thread ([`Overlay::on_request_thread`]).
pub(super) struct Evaluation<'a, B> {
    overlay: &'a Overlay<B>,
    ctx: &'a TenantContext,
    req: &'a ExpandRequest,
    tx: TxValueSets<'a>,
    /// What a request to the store has in common with `req`.
    base: ExpandRequest,
    scope: Scope,
    pub(super) memo: &'a mut Memo,
    /// The supplements asked for where the evaluation is; see [`Self::enter`].
    asked: Asked,
}

impl<'a, B: TerminologyBackend> Evaluation<'a, B> {
    pub(super) fn new(
        overlay: &'a Overlay<B>,
        ctx: &'a TenantContext,
        req: &'a ExpandRequest,
        scope: Scope,
        memo: &'a mut Memo,
    ) -> Self {
        Self {
            overlay,
            ctx,
            req,
            tx: TxValueSets::new(&req.tx_resources),
            base: ExpandRequest {
                url: None,
                value_set_version: None,
                selected_value_set_id: None,
                value_set: None,
                filter: None,
                count: None,
                offset: None,
                active_only: false,
                exclude_not_for_ui: false,
                max_expansion_size: None,
                persisted_expansion_limit: req.persisted_expansion_limit.or(req.max_expansion_size),
                hierarchical: None,
                hierarchical_explicit: false,
                tx_resources: Vec::new(),
                ..req.clone()
            },
            scope,
            memo,
            asked: Asked::default(),
        }
    }

    /// Counts `codes` that the memo keeps.
    fn keep(&mut self, codes: usize) -> Result<(), HtsError> {
        self.overlay.supplied.budget.keep(codes)?;
        self.memo.kept += codes;
        Ok(())
    }

    /// Those of the supplements `urls` that declare properties.
    async fn with_properties(&self, urls: &[String]) -> Result<Vec<String>, HtsError> {
        if urls.is_empty() {
            return Ok(Vec::new());
        }
        self.charge(REFERENCE_WORK + urls.len())?;
        let stored = &self.overlay.stored;
        stored.supplements_with_properties(self.ctx, urls).await
    }

    /// Goes from where the evaluation is into the value set `node`: what is
    /// asked for around it, and by the request, applies there too, with what
    /// it asks for itself. Gives back what was asked for before, to be put
    /// back afterwards.
    async fn enter(&mut self, node: usize) -> Result<Asked, HtsError> {
        let around = Arc::clone(&self.asked);
        if !self.memo.nodes[node].reads_supplements {
            // Whatever is asked for, it holds the same.
            self.asked = Asked::default();
            return Ok(around);
        }
        let own = match &self.memo.nodes[node].asks {
            Some(own) => Arc::clone(own),
            None => {
                let place = self.memo.place(node);
                let urls = supplement_filters::asked_for(place.value_set());
                let own: Asked = Arc::new(self.with_properties(&urls).await?.into_iter().collect());
                self.memo.nodes[node].asks = Some(Arc::clone(&own));
                own
            }
        };
        if !own.is_subset(&around) {
            self.charge(own.len() + around.len())?;
            self.asked = Arc::new(own.union(&around).cloned().collect());
        }
        Ok(around)
    }

    /// Starts with what the request asks for.
    pub(super) async fn begin(&mut self) -> Result<(), HtsError> {
        if self.memo.asked.is_none() {
            let asked = self.with_properties(&self.req.use_supplements).await?;
            self.memo.asked = Some(Arc::new(asked.into_iter().collect()));
        }
        self.asked = self.memo.asked.clone().unwrap_or_default();
        Ok(())
    }

    fn charge(&self, visits: usize) -> Result<(), HtsError> {
        self.overlay.supplied.budget.charge(visits)
    }

    /// The supplied code system the clause is on, if it is on one.
    async fn clause_system(
        &self,
        clause: &Value,
        system_versions: &HashMap<String, String>,
    ) -> Result<ClauseSystem, HtsError> {
        let Some(system) = text(clause, "system") else {
            return Ok(ClauseSystem::NotSupplied { unknown: false });
        };
        if !self.overlay.supplied.names(system) {
            return Ok(ClauseSystem::NotSupplied { unknown: false });
        }
        // As the stored backend reads it: `force-system-version` over the
        // version of the clause over `system-version`.
        let version: Option<&str> = self
            .req
            .force_system_versions
            .get(system)
            .map(String::as_str)
            .or_else(|| clause["version"].as_str())
            .or_else(|| {
                self.req
                    .system_version_defaults
                    .get(system)
                    .map(String::as_str)
            })
            .or_else(|| system_versions.get(system).map(String::as_str));
        if let Some(code_system) = self
            .overlay
            .memory_for_clause(self.ctx, system, version)
            .await?
        {
            return Ok(ClauseSystem::Supplied(code_system));
        }
        // Supplied, but not in this version, and nothing stored to fall back
        // to: the version is what is unknown, not the code system.
        if let (Some(version), Some(state)) = (version, self.overlay.supplied.state(system))
            && !state.stored
            && !state.memory.is_empty()
        {
            let mut versions: Vec<&str> = state
                .memory
                .iter()
                .filter_map(|cs| cs.version.as_deref())
                .collect();
            versions.sort_unstable();
            return Ok(ClauseSystem::UnknownVersion {
                pin: format!("{system}|{version}"),
                message: format!(
                    "{UNKNOWN_VERSION}A definition for CodeSystem '{system}' version \
                     '{version}' could not be found, so the value set cannot be expanded. \
                     Valid versions: {}",
                    versions.join(", ")
                ),
            });
        }
        // In a version neither has, the store is asked and says so. An answer
        // about a code names the versions there are, the supplied ones too.
        let unknown = match (version, self.overlay.supplied.state(system)) {
            (Some(version), Some(state)) if !state.memory.is_empty() => self
                .overlay
                .version_the_store_reads(self.ctx, system, Some(version))
                .await?
                .is_none(),
            _ => false,
        };
        Ok(ClauseSystem::NotSupplied { unknown })
    }

    /// The value set `reference` names for a clause of `holder`.
    async fn referenced(
        &mut self,
        holder: usize,
        reference: &str,
    ) -> Result<Option<usize>, HtsError> {
        if let Some(id) = reference.strip_prefix('#') {
            return Ok(self.memo.contained(holder, id));
        }
        if let Some(&known) = self.memo.canonical.get(reference) {
            return Ok(known);
        }
        let (url, version) = match reference.split_once('|') {
            Some((url, version)) if !version.is_empty() => (url, Some(version)),
            Some((url, _)) => (url, None),
            None => (reference, None),
        };
        let version = version.or_else(|| {
            self.req
                .default_value_set_versions
                .get(url)
                .map(String::as_str)
        });
        let found = match self.tx.get(url, version) {
            Some(value_set) => {
                let (it, size) = self.overlay.supplied.definition_and_size(value_set)?;
                self.memo.kept += size;
                Some(it)
            }
            None => {
                self.overlay
                    .stored_value_set(self.ctx, url, version)
                    .await?
            }
        };
        let node = found.map(|value_set| {
            self.memo
                .add(value_set, Vec::new(), None, reference.to_string())
        });
        self.memo.canonical.insert(reference.to_string(), node);
        Ok(node)
    }

    /// Walks from `start` along the imports and notes for every value set
    /// whether it uses a supplied code system. Each is looked at once.
    pub(super) async fn explore(&mut self, start: usize) -> Result<(), HtsError> {
        if self.memo.nodes[start].explored {
            return Ok(());
        }
        self.memo.nodes[start].explored = true;
        let mut visited: Vec<usize> = vec![start];
        let outcome = self.walk(&mut visited).await;
        if outcome.is_err() {
            // What was not finished is looked at again when it is met again.
            for &node in &visited {
                self.memo.nodes[node].explored = false;
                self.memo.nodes[node].importers.clear();
            }
        }
        outcome
    }

    async fn walk(&mut self, visited: &mut Vec<usize>) -> Result<(), HtsError> {
        // Those known to use one, from which it spreads to what imports them.
        let mut using: Vec<usize> = Vec::new();
        // The same for those whose filters can read supplements.
        let mut reading: Vec<usize> = Vec::new();
        // The same for those with codes of a stored version of a supplied
        // code system.
        let mut beside: Vec<usize> = Vec::new();
        let mut next = 0;
        while let Some(&node) = visited.get(next) {
            next += 1;
            let place = self.memo.place(node);
            let system_versions = Arc::clone(&self.memo.nodes[node].system_versions);
            for name in ["include", "exclude"] {
                for clause in place.clauses(name) {
                    self.charge(1)?;
                    if supplement_filters::can_read_supplements(clause) {
                        reading.push(node);
                    }
                    match self.clause_system(clause, &system_versions).await? {
                        ClauseSystem::NotSupplied { unknown } => {
                            if unknown && self.scope.validating {
                                using.push(node);
                            }
                            if text(clause, "system")
                                .is_some_and(|system| self.overlay.supplied.names(system))
                            {
                                beside.push(node);
                            }
                        }
                        ClauseSystem::Supplied(_) => using.push(node),
                        ClauseSystem::UnknownVersion { .. } if self.scope.validating => {
                            using.push(node);
                        }
                        ClauseSystem::UnknownVersion { message, .. } => {
                            return Err(HtsError::NotFound(message));
                        }
                    }
                    for reference in references(clause) {
                        self.charge(REFERENCE_WORK)?;
                        let Some(imported) = self.referenced(node, reference).await? else {
                            beside.push(node);
                            continue;
                        };
                        if self.memo.nodes[imported].explored && self.memo.nodes[imported].touches {
                            using.push(node);
                        }
                        if self.memo.nodes[imported].beside_supplied {
                            beside.push(node);
                        }
                        if self.memo.nodes[imported].reads_supplements {
                            reading.push(node);
                        }
                        self.memo.nodes[imported].importers.push(node);
                        if !self.memo.nodes[imported].explored {
                            self.memo.nodes[imported].explored = true;
                            visited.push(imported);
                        }
                    }
                }
            }
        }
        while let Some(node) = using.pop() {
            if !std::mem::replace(&mut self.memo.nodes[node].touches, true) {
                using.extend_from_slice(&self.memo.nodes[node].importers);
            }
        }
        while let Some(node) = reading.pop() {
            if !std::mem::replace(&mut self.memo.nodes[node].reads_supplements, true) {
                reading.extend_from_slice(&self.memo.nodes[node].importers);
            }
        }
        while let Some(node) = beside.pop() {
            if !std::mem::replace(&mut self.memo.nodes[node].beside_supplied, true) {
                beside.extend_from_slice(&self.memo.nodes[node].importers);
            }
        }
        Ok(())
    }

    /// The codes of `imported` for a clause of a value set `depth` imports
    /// below the one the request names.
    async fn imported(
        &mut self,
        imported: usize,
        depth: usize,
    ) -> Result<(Arc<Vec<Code>>, usize), HtsError> {
        let touches = self.memo.touches(imported);
        let (codes, height) = self.codes(imported, depth + 1).await?;
        let height = if touches { height + 1 } else { 0 };
        if depth + height > MAX_IMPORT_DEPTH {
            return Err(too_deep());
        }
        Ok((codes, height))
    }

    /// All the codes of a value set, each once, and how far below it the
    /// supplied code systems are ([`Evaluated::Done`]).
    pub(super) fn codes(
        &mut self,
        node: usize,
        depth: usize,
    ) -> Boxed<'_, (Arc<Vec<Code>>, usize)> {
        Box::pin(async move {
            if self.memo.nodes[node].evaluating {
                let chain: Vec<&str> = self
                    .memo
                    .nodes
                    .iter()
                    .filter(|n| n.evaluating)
                    .map(|n| n.name.as_str())
                    .collect();
                return Err(HtsError::circular_reference(&chain));
            }
            let asked_around = self.enter(node).await?;
            if let Some(known) = self.memo.nodes[node].codes.get(&self.asked) {
                let answer = (Arc::clone(&known.codes), known.height);
                self.asked = asked_around;
                let pins = self.memo.nodes[node].unknown_pins.clone();
                self.charge(1 + pins.len())?;
                self.memo.unknown_pins.extend(pins);
                return Ok(answer);
            }
            if !self.memo.nodes[node].codes.is_empty() {
                // Looking at its references was paid for once.
                self.charge(REFERENCE_WORK)?;
            }
            let repeating = !self.memo.nodes[node].codes.is_empty();
            let repeating_around = std::mem::replace(&mut self.memo.part.repeating, repeating);
            self.memo.nodes[node].evaluating = true;
            let around = std::mem::take(&mut self.memo.unknown_pins);
            let outcome = self.evaluate(node, depth).await;
            self.memo.nodes[node].evaluating = false;
            self.memo.part.repeating = repeating_around;
            let asked = std::mem::replace(&mut self.asked, asked_around);
            let pins = std::mem::replace(&mut self.memo.unknown_pins, around);
            self.memo.unknown_pins.extend(pins.iter().cloned());
            self.memo.nodes[node].unknown_pins = pins;
            if let Ok((codes, height)) = &outcome {
                let evaluated = Evaluated {
                    codes: Arc::clone(codes),
                    height: *height,
                };
                self.memo.nodes[node].codes.insert(asked, evaluated);
            }
            outcome
        })
    }

    async fn evaluate(
        &mut self,
        node: usize,
        depth: usize,
    ) -> Result<(Arc<Vec<Code>>, usize), HtsError> {
        if !self.memo.touches(node) {
            let place = self.memo.place(node);
            let owned = |name| place.clauses(name).into_iter().cloned().collect();
            let whole =
                self.for_store(node, place.value_set(), owned("include"), owned("exclude"))?;
            let codes = self.stored_codes(whole).await?;
            self.keep(codes.len())?;
            return Ok((Arc::new(codes), 0));
        }
        let parts = self.parts(node, depth).await?;
        let mut codes = parts.before;
        if let Some(value_set) = parts.stored {
            codes.extend(self.stored_codes(value_set).await?);
        }
        codes.extend(parts.after);
        self.keep(codes.len())?;
        codes.shrink_to_fit();
        Ok((Arc::new(codes), parts.height))
    }

    /// A request to the store for all the codes of `value_set`, flat and
    /// unrestricted. The rows it may read are bounded by the store, for the
    /// request as a whole.
    fn store_request(&self, value_set: Value) -> ExpandRequest {
        let supplied_value_sets = if ["include", "exclude"]
            .iter()
            .any(|name| clauses(&value_set, name).iter().any(has_references))
        {
            self.req
                .tx_resources
                .iter()
                .filter(|r| r["resourceType"].as_str() == Some("ValueSet"))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        ExpandRequest {
            value_set: Some(value_set),
            tx_resources: supplied_value_sets,
            use_supplements: self.asked.iter().cloned().collect(),
            ..self.base.clone()
        }
    }

    async fn ask_store(&self, value_set: Value) -> Result<Vec<Code>, HtsError> {
        self.overlay.supplied.budget.charge_store_read()?;
        let versions = StoredVersions::of(self.req, &value_set, |_| true);
        let request = self.store_request(value_set);
        let answer = self.overlay.ask_stored(self.ctx, request, &versions);
        let answer = request_rows::as_part(self.memo.part.clone(), answer);
        let entries = match request_rows::without_persisting(answer).await {
            Ok(response) => response.contains,
            // It is a part of what is evaluated, and that part is empty.
            Err(e) if found_nothing(&e) => Vec::new(),
            Err(e) => return Err(e),
        };
        self.charge(entries.len())?;
        Ok(stored_codes(entries))
    }

    /// All the codes of `value_set`, which needs nothing supplied.
    async fn stored_codes(&mut self, value_set: Value) -> Result<Vec<Code>, HtsError> {
        let includes = clauses(&value_set, "include").to_vec();
        if includes.is_empty() {
            return Ok(Vec::new());
        }
        if !self.scope.validating {
            return self.ask_store(value_set).await;
        }
        // To validate a code, a clause on a version of a stored code system
        // that nobody has selects nothing and is noted. The store refuses
        // the whole value set then, so the clauses are asked one by one.
        let refused = match self.ask_store(value_set.clone()).await {
            Err(e) if is_unknown_version(&e) => e,
            outcome => return outcome,
        };
        let mut readable: Vec<Value> = Vec::new();
        for clause in &includes {
            let mut alone = value_set.clone();
            alone["compose"]["include"] = json!([clause]);
            if let Some(compose) = alone["compose"].as_object_mut() {
                compose.remove("exclude");
            }
            match self.ask_store(alone).await {
                Ok(_) => readable.push(clause.clone()),
                Err(e) if is_unknown_version(&e) => {
                    if let (Some(system), Some(version)) =
                        (text(clause, "system"), text(clause, "version"))
                    {
                        self.memo.unknown_pins.insert(format!("{system}|{version}"));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        if readable.is_empty() {
            return Ok(Vec::new());
        }
        if readable.len() == includes.len() {
            // It is an exclude that cannot be read.
            return Err(refused);
        }
        let mut rest = value_set;
        rest["compose"]["include"] = Value::Array(readable);
        self.ask_store(rest).await
    }

    /// `value_set` (of `node`) with only what an expansion of other clauses
    /// needs: the compose with `include` and `exclude` replaced, and the
    /// contained value sets when the clauses refer to them.
    fn for_store(
        &mut self,
        node: usize,
        value_set: &Value,
        include: Vec<Value>,
        exclude: Vec<Value>,
    ) -> Result<Value, HtsError> {
        self.charge(include.len() + exclude.len())?;
        let refers_inside = include
            .iter()
            .chain(&exclude)
            .flat_map(references)
            .any(|reference| reference.starts_with('#'));
        let mut compose = serde_json::Map::new();
        for (key, value) in value_set["compose"].as_object().into_iter().flatten() {
            if key != "include" && key != "exclude" {
                compose.insert(key.clone(), value.clone());
            }
        }
        compose.insert("include".into(), Value::Array(include));
        if !exclude.is_empty() {
            compose.insert("exclude".into(), Value::Array(exclude));
        }
        let mut out = json!({"resourceType": "ValueSet", "compose": compose});
        for kept in ["extension", "status"] {
            if let Some(value) = value_set.get(kept) {
                out[kept] = value.clone();
            }
        }
        if refers_inside {
            // The nearest first: the store takes the first with an id.
            let mut contained: Vec<Value> = Vec::new();
            let mut at = Some(self.memo.whole(node));
            while let Some(holder) = at {
                contained.extend(
                    self.memo.place(holder).value_set()["contained"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .cloned(),
                );
                at = self.memo.nodes[holder].container;
            }
            self.charge(contained.len())?;
            out["contained"] = Value::Array(contained);
        }
        Ok(out)
    }

    /// For the filters of `clause` on the supplied `code_system`, by their
    /// positions: the codes for which a stored supplement in use has a value
    /// that passes. Those are read as they are for a stored code system.
    async fn filtered_by_supplements(
        &self,
        code_system: &MemoryCodeSystem,
        clause: &Value,
    ) -> Result<HashMap<usize, Vec<String>>, HtsError> {
        let mut out = HashMap::new();
        if !supplement_filters::can_read_supplements(clause) {
            return Ok(out);
        }
        let asked: Vec<String> = self.asked.iter().cloned().collect();
        let filters = clause["filter"].as_array().into_iter().flatten();
        for (at, filter) in filters.enumerate() {
            self.charge(REFERENCE_WORK)?;
            let codes = self
                .overlay
                .stored
                .codes_filtered_by_supplements(
                    self.ctx,
                    &code_system.url,
                    code_system.version.as_deref(),
                    filter,
                    &asked,
                )
                .await?;
            if let Some(codes) = codes {
                self.overlay.supplied.budget.charge_store_read()?;
                self.charge(codes.len())?;
                out.insert(at, codes);
            }
        }
        Ok(out)
    }

    /// How `clause` of `holder` is answered, and by which codes when that is
    /// in the request.
    async fn part(
        &mut self,
        holder: usize,
        value_set: &Value,
        clause: &Value,
        depth: usize,
        height: &mut usize,
    ) -> Result<Part, HtsError> {
        self.charge(1)?;
        let system_versions = Arc::clone(&self.memo.nodes[holder].system_versions);
        let own = match self.clause_system(clause, &system_versions).await? {
            ClauseSystem::Supplied(code_system) => Some(code_system),
            ClauseSystem::NotSupplied { .. } => None,
            ClauseSystem::UnknownVersion { pin, .. } if self.scope.validating => {
                self.memo.unknown_pins.insert(pin);
                return Ok(Part::Memory(Vec::new()));
            }
            ClauseSystem::UnknownVersion { message, .. } => {
                return Err(HtsError::NotFound(message));
            }
        };
        let mut imports: Vec<(&str, Option<usize>)> = Vec::new();
        for reference in references(clause) {
            imports.push((reference, self.referenced(holder, reference).await?));
        }
        let uses_supplied = own.is_some()
            || imports
                .iter()
                .any(|(_, node)| node.is_some_and(|node| self.memo.touches(node)));
        if !uses_supplied {
            return Ok(Part::Stored);
        }
        let budget = &self.overlay.supplied.budget;
        let by_supplements = match &own {
            Some(code_system) => self.filtered_by_supplements(code_system, clause).await?,
            None => HashMap::new(),
        };
        let select = |code_system: Arc<MemoryCodeSystem>| -> Result<Vec<Code>, HtsError> {
            Ok(code_system
                .select(clause, &by_supplements, budget)?
                .into_iter()
                .map(|index| Code::Supplied(Arc::clone(&code_system), index))
                .collect())
        };
        if imports.is_empty() {
            return Ok(match own {
                Some(code_system) => Part::Memory(select(code_system)?),
                None => Part::Stored,
            });
        }
        if depth >= MAX_IMPORT_DEPTH {
            return Err(too_deep());
        }
        // The codes that are in every value set the clause names, and, when
        // it names a code system too, that its own selection has.
        let mut codes: Option<Vec<Code>> = None;
        let keep_common = |codes: &mut Option<Vec<Code>>, list: &[Code]| {
            *codes = Some(match codes.take() {
                None => list.to_vec(),
                Some(mut kept) => {
                    let also: HashSet<(&str, &str)> = list.iter().map(Code::key).collect();
                    kept.retain(|code| also.contains(&code.key()));
                    kept
                }
            });
        };
        for (reference, node) in imports {
            let node = node.ok_or_else(|| {
                HtsError::NotFound(format!(
                    "A definition for the value Set '{reference}' could not be found"
                ))
            })?;
            let (list, below) = self.imported(node, depth).await?;
            *height = (*height).max(below);
            self.charge(1 + list.len() + codes.as_ref().map_or(0, Vec::len))?;
            keep_common(&mut codes, &list);
        }
        if text(clause, "system").is_some() {
            let selection = match own {
                Some(code_system) => select(code_system)?,
                None => {
                    let mut local = clause.clone();
                    if let Some(object) = local.as_object_mut() {
                        object.remove("valueSet");
                    }
                    let only = self.for_store(holder, value_set, vec![local], Vec::new())?;
                    self.stored_codes(only).await?
                }
            };
            self.charge(selection.len() + codes.as_ref().map_or(0, Vec::len))?;
            keep_common(&mut codes, &selection);
        }
        Ok(Part::Memory(codes.unwrap_or_default()))
    }

    /// Evaluates the clauses of `node`, which uses a supplied code system, as
    /// far as that needs one, and puts what is left into one value set for
    /// the store.
    async fn parts(&mut self, node: usize, depth: usize) -> Result<Parts, HtsError> {
        let place = self.memo.place(node);
        let value_set = place.value_set();
        let mut parts = Parts::default();
        let mut stored_includes: Vec<Value> = Vec::new();
        let mut listed = Distinct::default();
        for clause in place.clauses("include") {
            match self
                .part(node, value_set, clause, depth, &mut parts.height)
                .await?
            {
                Part::Memory(codes) => {
                    self.charge(codes.len())?;
                    let into = if stored_includes.is_empty() {
                        &mut parts.before
                    } else {
                        &mut parts.after
                    };
                    into.extend(codes.into_iter().filter(|code| listed.first(code)));
                }
                Part::Stored => stored_includes.push(clause.clone()),
            }
        }
        drop(listed);

        let mut denied = Denied::default();
        let mut stored_excludes: Vec<Value> = Vec::new();
        let versions_match = compose_parameters::versions_match(&value_set["compose"]);
        for clause in place.clauses("exclude") {
            // Listed codes are taken as they are written, whoever has the
            // code system.
            if !has_references(clause) && filled(clause, "concept") {
                let system = clause["system"].as_str().unwrap_or("");
                let version = text(clause, "version").filter(|_| versions_match != Some(true));
                let codes = clause["concept"].as_array().into_iter().flatten();
                self.charge(clause["concept"].as_array().map_or(0, Vec::len))?;
                for code in codes.filter_map(|c| c["code"].as_str()) {
                    denied.add(system, version, code);
                }
            }
            match self
                .part(node, value_set, clause, depth, &mut parts.height)
                .await?
            {
                Part::Stored => stored_excludes.push(clause.clone()),
                Part::Memory(codes) => {
                    self.charge(codes.len())?;
                    let of_version = by_version(clause, versions_match);
                    for code in &codes {
                        denied.add(
                            code.system(),
                            code.version().filter(|_| of_version),
                            code.code(),
                        );
                    }
                }
            }
        }
        self.deny_what_the_store_excludes(
            node,
            value_set,
            &stored_excludes,
            versions_match,
            [&parts.before, &parts.after],
            &mut denied,
        )
        .await?;
        self.charge(parts.before.len() + parts.after.len())?;
        parts.before.retain(|code| !denied.denies(code));
        parts.after.retain(|code| !denied.denies(code));

        // The stored part: the clauses that need nothing supplied, as one
        // value set. A stored code system this server does not have is left
        // out with a warning, as the stored backend does when it has some of
        // the code systems of a value set.
        let mut usable: Vec<Value> = Vec::new();
        for clause in stored_includes {
            match text(&clause, "system") {
                Some(system) if !has_references(&clause) && !self.store_has(system).await? => {
                    parts.warnings.push(format!(
                        "CodeSystem {system} was not found and has been excluded from the \
                         expansion"
                    ));
                }
                _ => usable.push(clause),
            }
        }
        if usable.is_empty() {
            return Ok(parts);
        }
        // What the request leaves out, or has already, of the stored code
        // systems is not to come back from the store.
        let supplied_only = |system: &str| {
            self.overlay
                .supplied
                .state(system)
                .is_some_and(|state| !state.stored)
        };
        self.charge(denied.len() + parts.before.len() + parts.after.len())?;
        let mut held = Denied::default();
        for code in parts.before.iter().chain(&parts.after) {
            if !supplied_only(code.system()) {
                held.add(code.system(), code.version(), code.code());
            }
        }
        let mut stored = self.for_store(node, value_set, usable, stored_excludes)?;
        without_versions_match(&mut stored["compose"]);
        let mut listings = denied.clauses(|system| !supplied_only(system));
        listings.extend(held.clauses(|_| true));
        if !listings.is_empty() {
            match stored["compose"]["exclude"].as_array_mut() {
                Some(excludes) => excludes.extend(listings),
                None => stored["compose"]["exclude"] = Value::Array(listings),
            }
        }
        parts.stored = Some(stored);
        Ok(parts)
    }

    /// Adds to `denied` those of `codes`, selected in the request, that the
    /// `excludes` the store evaluates leave out: an exclude applies to the
    /// value set as a whole, not to what the store adds to it.
    ///
    /// The codes a clause lists are in `denied` already.
    async fn deny_what_the_store_excludes(
        &mut self,
        node: usize,
        value_set: &Value,
        excludes: &[Value],
        versions_match: Option<bool>,
        codes: [&Vec<Code>; 2],
        denied: &mut Denied,
    ) -> Result<(), HtsError> {
        if excludes.is_empty() {
            return Ok(());
        }
        // The codes the store may know, by system. A code system only the
        // request has is in none of its value sets.
        let mut known: HashMap<&str, Vec<&str>> = HashMap::new();
        self.charge(codes[0].len() + codes[1].len())?;
        for code in codes[0].iter().chain(codes[1]) {
            let may_be_stored = match code {
                Code::Stored(_) => true,
                Code::Supplied(code_system, _) => self
                    .overlay
                    .supplied
                    .state(&code_system.url)
                    .is_some_and(|state| state.stored),
            };
            if may_be_stored {
                known.entry(code.system()).or_default().push(code.code());
            }
        }
        if known.is_empty() {
            return Ok(());
        }
        // Clauses with the same effect on the versions are asked together.
        let mut together: [Vec<Value>; 2] = [Vec::new(), Vec::new()];
        for clause in excludes {
            let of_version = by_version(clause, versions_match);
            if has_references(clause) {
                together[0].push(clause.clone());
                continue;
            }
            if filled(clause, "concept") {
                continue;
            }
            let Some(system) = text(clause, "system") else {
                continue;
            };
            let Some(asked) = known.get(system) else {
                continue;
            };
            if filled(clause, "filter") {
                together[usize::from(of_version)].push(clause.clone());
                continue;
            }
            // A whole code system: which of the codes it has, not all its
            // codes.
            let asked: Vec<String> = asked.iter().map(|code| code.to_string()).collect();
            let version = self
                .req
                .force_system_versions
                .get(system)
                .map(String::as_str)
                .or_else(|| text(clause, "version"))
                .or_else(|| {
                    self.req
                        .system_version_defaults
                        .get(system)
                        .map(String::as_str)
                });
            let system_versions = Arc::clone(&self.memo.nodes[node].system_versions);
            let version = version.or_else(|| system_versions.get(system).map(String::as_str));
            self.overlay.supplied.budget.charge_store_read()?;
            self.charge(asked.len())?;
            let present = self
                .overlay
                .stored
                .concept_codes_present(self.ctx, system, version, &asked)
                .await?;
            for code in &present.present {
                denied.add(system, version.filter(|_| of_version), code);
            }
        }
        for (of_version, clauses) in [(false, 0), (true, 1)] {
            let clauses = std::mem::take(&mut together[clauses]);
            if clauses.is_empty() {
                continue;
            }
            let excluded = self.for_store(node, value_set, clauses, Vec::new())?;
            for code in self.stored_codes(excluded).await? {
                if known.contains_key(code.system()) {
                    denied.add(
                        code.system(),
                        code.version().filter(|_| of_version),
                        code.code(),
                    );
                }
            }
        }
        Ok(())
    }

    /// Whether the store has the code system `system`. Asked once.
    async fn store_has(&mut self, system: &str) -> Result<bool, HtsError> {
        if let Some(&known) = self.memo.stored_systems.get(system) {
            return Ok(known);
        }
        self.charge(REFERENCE_WORK)?;
        let known = self
            .overlay
            .stored
            .code_system_exists(self.ctx, system)
            .await?;
        self.memo.stored_systems.insert(system.to_string(), known);
        Ok(known)
    }

    /// Leaves out of `codes` what the request's restrictions leave out.
    async fn restrict(
        &self,
        codes: &mut Vec<Code>,
        restriction: ExpansionRestriction,
    ) -> Result<(), HtsError> {
        if !restriction.any() || codes.is_empty() {
            return Ok(());
        }
        self.charge(codes.len())?;
        let mut by_system: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for code in codes.iter() {
            match by_system.get_mut(code.system()) {
                Some(list) => list.push(code.code().to_string()),
                None => {
                    by_system.insert(code.system().to_string(), vec![code.code().to_string()]);
                }
            }
        }
        let mut dropped = Denied::default();
        for (system, list) in by_system {
            if !self.overlay.supplied_with_request(&system) {
                self.overlay.supplied.budget.charge_store_read()?;
            }
            let flags = self
                .overlay
                .concept_expansion_flags(self.ctx, &system, &list)
                .await?;
            for (code, flags) in flags {
                if restriction.drops(flags) {
                    dropped.add(&system, None, &code);
                }
            }
        }
        codes.retain(|code| !dropped.denies(code));
        Ok(())
    }

    /// The expansion the request asks for, of `node`, which uses a supplied
    /// code system.
    async fn expansion(&mut self, node: usize) -> Result<ExpandResponse, HtsError> {
        let req = self.req;
        let Parts {
            mut before,
            mut after,
            stored,
            mut warnings,
            ..
        } = {
            self.enter(node).await?;
            self.parts(node, 0).await?
        };
        if let Some(needle) = req.filter.as_deref().filter(|f| !f.is_empty()) {
            self.charge(before.len() + after.len())?;
            let needle = needle.to_lowercase();
            let matches = |code: &Code| {
                code.code().to_lowercase().contains(&needle)
                    || code
                        .display()
                        .is_some_and(|d| d.to_lowercase().contains(&needle))
            };
            before.retain(matches);
            after.retain(matches);
        }
        let restriction = ExpansionRestriction::of(req);
        self.restrict(&mut before, restriction).await?;
        self.restrict(&mut after, restriction).await?;

        let place = self.memo.place(node);
        let includes = place.clauses("include");
        let enumerated = !includes.is_empty()
            && includes.iter().all(|clause| {
                filled(clause, "concept")
                    && !filled(clause, "filter")
                    && !filled(clause, "valueSet")
            });
        let want_tree = req.hierarchical == Some(true) && !enumerated;
        let paged = !want_tree && req.count.is_some();
        let memory_total = before.len() + after.len();
        let offset = req.offset.unwrap_or(0) as usize;

        let mut stored_total = 0usize;
        let mut from_store: Vec<ExpansionContains> = Vec::new();
        if let Some(value_set) = stored {
            let supplied = |system: &str| self.overlay.supplied.names(system);
            let versions = StoredVersions::of(req, &value_set, supplied);
            let left = clauses(&value_set, "include");
            let asks_for_all = left.len() == includes.len();
            let unresolved: Vec<String> = left
                .iter()
                .flat_map(references)
                .map(|url| format!("Referenced ValueSet {url} not found; excluded from expansion"))
                .collect();
            let mut request = ExpandRequest {
                filter: req.filter.clone(),
                count: req.count,
                active_only: req.active_only,
                exclude_not_for_ui: req.exclude_not_for_ui,
                max_expansion_size: req.max_expansion_size,
                persisted_expansion_limit: req.persisted_expansion_limit,
                hierarchical: req.hierarchical,
                hierarchical_explicit: req.hierarchical_explicit,
                ..self.store_request(value_set)
            };
            if paged {
                let count = req.count.unwrap_or(0) as usize;
                let from_before = count.min(before.len().saturating_sub(offset));
                request.offset = Some(offset.saturating_sub(before.len()) as u32);
                request.count = Some((count - from_before) as u32);
            }
            self.overlay.supplied.budget.charge_store_read()?;
            let answer = self.overlay.ask_stored(self.ctx, request, &versions);
            let answer = request_rows::as_part(self.memo.part.clone(), answer);
            let response = match request_rows::without_persisting(answer).await {
                // The clauses left to the store refer to value sets nobody
                // has. The others were answered here, so it is no error, as
                // it is none for the store that has all of them.
                Err(e) if found_nothing(&e) && !asks_for_all => ExpandResponse {
                    total: Some(0),
                    offset: None,
                    contains: Vec::new(),
                    warnings: unresolved,
                },
                outcome => outcome?,
            };
            stored_total = response
                .total
                .map_or(response.contains.len(), |total| total as usize);
            from_store = response.contains;
            warnings.extend(response.warnings);
        }

        let total = memory_total + stored_total;
        if !paged
            && let Some(limit) = req.max_expansion_size
            && total > limit as usize
        {
            return Err(HtsError::expansion_too_costly(
                "ValueSet expansion",
                total,
                limit,
            ));
        }
        let total = Some(u32::try_from(total).unwrap_or(u32::MAX));

        if want_tree {
            before.extend(after);
            let mut edges: HashMap<ConceptKey, Vec<ConceptKey>> = HashMap::new();
            let mut groups: HashMap<
                *const MemoryCodeSystem,
                (Arc<MemoryCodeSystem>, HashSet<&str>),
            > = HashMap::new();
            for code in &before {
                if let Code::Supplied(code_system, _) = code {
                    groups
                        .entry(Arc::as_ptr(code_system))
                        .or_insert_with(|| (Arc::clone(code_system), HashSet::new()))
                        .1
                        .insert(code.code());
                }
            }
            for (code_system, codes) in groups.values() {
                code_system.edges_among(codes, &self.overlay.supplied.budget, &mut edges)?;
            }
            let flat: Vec<ExpansionContains> = before.iter().map(Code::entry).collect();
            let mut contains = nest_expansion(flat, &edges, req.max_expansion_size)?;
            contains.extend(from_store);
            return Ok(ExpandResponse {
                total,
                offset: None,
                contains,
                warnings,
            });
        }

        let contains = if paged {
            let count = req.count.unwrap_or(0) as usize;
            let mut page: Vec<ExpansionContains> = before
                .iter()
                .skip(offset)
                .take(count)
                .map(Code::entry)
                .collect();
            page.extend(from_store);
            let room = count.saturating_sub(page.len());
            let skip = offset.saturating_sub(before.len() + stored_total);
            page.extend(after.iter().skip(skip).take(room).map(Code::entry));
            page
        } else {
            before
                .iter()
                .map(Code::entry)
                .chain(from_store)
                .chain(after.iter().map(Code::entry))
                .skip(offset)
                .collect()
        };
        Ok(ExpandResponse {
            total,
            offset: req.offset,
            contains,
            warnings,
        })
    }
}

/// The code system a clause is on.
enum ClauseSystem {
    /// None, or one the store answers for. `unknown` when the request supplies
    /// the code system too, and neither has the version.
    NotSupplied { unknown: bool },
    /// One the request supplies.
    Supplied(Arc<MemoryCodeSystem>),
    /// One only the request supplies, in a version it does not.
    UnknownVersion { pin: String, message: String },
}

/// Code systems whose versions are looked up to complete an answer of the
/// store. Beyond them the store is asked to state the versions.
const MAX_VERSIONS_COMPLETED: usize = 8;

/// How the version of its code system is known for a code the store answers
/// with. The store does not always say it: SQLite keeps the expansions of
/// inline value sets without the versions.
struct StoredVersions {
    /// What the clauses name for each code system; see [`clause_versions`].
    asked: HashMap<String, Option<Option<String>>>,
    /// That is not enough: two versions of a code system may be there, or a
    /// value set is imported. The store has to read the codes anew.
    unclear: bool,
}

impl StoredVersions {
    /// For the codes of `value_set` that are of a code system `needed`.
    fn of(req: &ExpandRequest, value_set: &Value, needed: impl Fn(&str) -> bool) -> Self {
        let mut asked = clause_versions(req, value_set);
        asked.retain(|system, _| needed(system));
        Self {
            unclear: clauses(value_set, "include").iter().any(has_references)
                || asked.len() > MAX_VERSIONS_COMPLETED
                || asked.values().any(Option::is_none),
            asked,
        }
    }
}

/// How [`Overlay::expand_in`] leaves an expansion.
enum Expanded {
    Here(ExpandResponse),
    /// It needs nothing supplied, so it is the store's. With the versions its
    /// codes are from when the request supplies others of their code systems.
    ByStore(Option<StoredVersions>),
}

/// The version the include clauses of `value_set` name for each code system:
/// `Some(None)` when they name none, and `None` when they differ, or when the
/// codes may come from an imported value set.
fn clause_versions(
    req: &ExpandRequest,
    value_set: &Value,
) -> HashMap<String, Option<Option<String>>> {
    let includes = clauses(value_set, "include");
    let mut versions: HashMap<String, Option<Option<String>>> = HashMap::new();
    if includes.iter().any(has_references) {
        return versions;
    }
    let defaults: HashMap<String, String> =
        compose_parameters::system_version_defaults(&value_set["compose"])
            .into_iter()
            .collect();
    for clause in includes {
        let Some(system) = text(clause, "system") else {
            continue;
        };
        let version = req
            .force_system_versions
            .get(system)
            .map(String::as_str)
            .or_else(|| text(clause, "version"))
            .or_else(|| req.system_version_defaults.get(system).map(String::as_str))
            .or_else(|| defaults.get(system).map(String::as_str))
            .map(str::to_string);
        match versions.get_mut(system) {
            Some(known) => {
                if known.as_ref() != Some(&version) {
                    *known = None;
                }
            }
            None => {
                versions.insert(system.to_string(), Some(version));
            }
        }
    }
    versions
}

/// Whether an exclude clause takes out its codes in the version they are
/// selected from only; see [`Denied`].
fn by_version(clause: &Value, versions_match: Option<bool>) -> bool {
    !has_references(clause)
        && text(clause, "version").is_some()
        && match versions_match {
            Some(matching) => !matching,
            None => filled(clause, "concept"),
        }
}

/// The store's answer when nothing a value set refers to is known to it.
fn found_nothing(error: &HtsError) -> bool {
    matches!(error, HtsError::NotFound(message) if message == NOTHING_RESOLVED)
}

fn is_unknown_version(error: &HtsError) -> bool {
    matches!(error, HtsError::NotFound(message) if message.starts_with(UNKNOWN_VERSION))
}

fn too_deep() -> HtsError {
    HtsError::TooCostly(format!(
        "The value set imports value sets more than {MAX_IMPORT_DEPTH} levels deep on the way \
         to a code system supplied with the request"
    ))
}

impl<B: TerminologyBackend> Overlay<B> {
    /// The stored value set a reference to `url` (and `version`) means.
    pub(super) async fn stored_value_set(
        &self,
        ctx: &TenantContext,
        url: &str,
        version: Option<&str>,
    ) -> Result<Option<Arc<Value>>, HtsError> {
        let asked = DefinitionKey::Url(url.to_string(), version.map(str::to_string));
        if let Some(known) = self.supplied.known_definition(&asked) {
            return Ok(known);
        }
        let version = match version {
            Some(version) => Some(version.to_string()),
            None => self.stored.value_set_version_for_url(ctx, url).await?,
        };
        let meant = DefinitionKey::Url(url.to_string(), version.clone());
        let found = match self.supplied.known_definition(&meant) {
            Some(known) => known,
            None => {
                let mut hits = self
                    .stored_resources(ctx, true, url, version.as_deref(), 1)
                    .await?;
                let found = match hits.pop() {
                    Some(value_set) => Some(self.supplied.definition(&value_set)?),
                    None => None,
                };
                self.supplied.remember_definition(meant, found.clone());
                found
            }
        };
        self.supplied.remember_definition(asked, found.clone());
        Ok(found)
    }

    /// The stored value set with the resource id `id`.
    pub(super) fn stored_value_set_by_id(&self, id: &str) -> Result<Option<Arc<Value>>, HtsError> {
        let key = DefinitionKey::Id(id.to_string());
        if let Some(known) = self.supplied.known_definition(&key) {
            return Ok(known);
        }
        self.supplied.budget.charge_store_read()?;
        let found = match self.stored.resource_by_id("ValueSet", id)? {
            Some(value_set) => Some(self.supplied.definition(&value_set)?),
            None => None,
        };
        self.supplied.remember_definition(key, found.clone());
        Ok(found)
    }

    /// The implicit value set `url` (`<code system>?fhir_vs…`) of a supplied
    /// code system: all its codes, or those below one of them.
    pub(super) async fn implicit_value_set(
        &self,
        ctx: &TenantContext,
        url: &str,
    ) -> Result<Option<Arc<Value>>, HtsError> {
        let Some((system, query)) = url.split_once("?fhir_vs") else {
            return Ok(None);
        };
        let key = DefinitionKey::Url(url.to_string(), None);
        if let Some(known) = self.supplied.known_definition(&key) {
            return Ok(known);
        }
        if self.memory(ctx, system, None).await?.is_none() {
            return Ok(None);
        }
        let clause = match query.strip_prefix("=isa/") {
            Some(code) => json!({"system": system, "filter": [
                {"property": "concept", "op": "is-a", "value": code}]}),
            None if query.is_empty() => json!({"system": system}),
            None => return Ok(None),
        };
        let found =
            Some(self.supplied.definition(
                &json!({"resourceType": "ValueSet", "compose": {"include": [clause]}}),
            )?);
        self.supplied.remember_definition(key, found.clone());
        Ok(found)
    }

    /// The value set the request expands, when it can be read here: the
    /// inline one, the `tx-resource` one, or the stored one. `memo`, which
    /// is to hold it, is told its size.
    async fn requested_value_set(
        &self,
        ctx: &TenantContext,
        req: &ExpandRequest,
        memo: &mut Memo,
    ) -> Result<Option<Arc<Value>>, HtsError> {
        let mut copied = |value_set: &Value| {
            let (it, size) = self.supplied.definition_and_size(value_set)?;
            memo.kept += size;
            Ok(Some(it))
        };
        if let Some(value_set) = &req.value_set {
            return copied(value_set);
        }
        if let Some(id) = req.selected_value_set_id.as_deref() {
            return self.stored_value_set_by_id(id);
        }
        let Some(url) = req.url.as_deref() else {
            return Ok(None);
        };
        if url.contains("?fhir_vs") {
            return self.implicit_value_set(ctx, url).await;
        }
        let (url, version) = match url.split_once('|') {
            Some((url, version)) if !version.is_empty() => (url, Some(version.to_string())),
            Some((url, _)) => (url, None),
            None => (url, None),
        };
        let version = req
            .value_set_version
            .clone()
            .or(version)
            .or_else(|| req.default_value_set_versions.get(url).cloned());
        if let Some(value_set) = TxValueSets::new(&req.tx_resources).get(url, version.as_deref()) {
            return copied(value_set);
        }
        let found = self.stored_value_set(ctx, url, version.as_deref()).await?;
        Ok(found.filter(|value_set| in_force(value_set, req.date.as_deref())))
    }

    /// The version of the stored code system `system` a clause that names
    /// `asked` reads.
    async fn version_the_store_reads(
        &self,
        ctx: &TenantContext,
        system: &str,
        asked: Option<&str>,
    ) -> Result<Option<String>, HtsError> {
        let versions = self.stored_versions(ctx, system).await?;
        let Some(asked) = asked.filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("current"))
        else {
            return Ok(versions.first().cloned().flatten());
        };
        if versions.iter().any(|v| v.as_deref() == Some(asked)) {
            return Ok(Some(asked.to_string()));
        }
        let rows: Vec<(String, Option<String>)> = versions
            .iter()
            .map(|version| (String::new(), version.clone()))
            .collect();
        Ok(resolve_ver_against_candidates(&rows, asked))
    }

    /// What the store answers to `req`, the codes with the version they are
    /// from.
    async fn ask_stored(
        &self,
        ctx: &TenantContext,
        req: ExpandRequest,
        versions: &StoredVersions,
    ) -> Result<ExpandResponse, HtsError> {
        let answer = self.stored.expand(ctx, req);
        let mut answer = if versions.unclear {
            request_rows::stating_versions(answer).await?
        } else {
            answer.await?
        };
        let mut found: HashMap<String, Option<String>> = HashMap::new();
        let mut pending: Vec<&mut ExpansionContains> = answer.contains.iter_mut().collect();
        while let Some(entry) = pending.pop() {
            if entry.version.is_none()
                && let Some(Some(asked)) = versions.asked.get(&entry.system)
            {
                if !found.contains_key(&entry.system) {
                    let version = self
                        .version_the_store_reads(ctx, &entry.system, asked.as_deref())
                        .await?;
                    found.insert(entry.system.clone(), version);
                }
                entry.version = found.get(&entry.system).cloned().flatten();
            }
            pending.extend(entry.contains.iter_mut());
        }
        Ok(answer)
    }

    /// The expansion `req` asks for, unless it needs nothing supplied.
    async fn expand_in(
        &self,
        ctx: &TenantContext,
        req: &ExpandRequest,
        memo: &mut Memo,
    ) -> Result<Expanded, HtsError> {
        let Some(value_set) = self.requested_value_set(ctx, req, memo).await? else {
            return Ok(Expanded::ByStore(None));
        };
        let mut evaluation = Evaluation::new(self, ctx, req, Scope::of(req, false), memo);
        evaluation.begin().await?;
        let node = evaluation.memo.root(Arc::clone(&value_set));
        evaluation.explore(node).await?;
        if evaluation.memo.touches(node) {
            return evaluation.expansion(node).await.map(Expanded::Here);
        }
        let supplied = |system: &str| self.supplied.names(system);
        Ok(Expanded::ByStore(
            memo.nodes[node]
                .beside_supplied
                .then(|| StoredVersions::of(req, &value_set, supplied)),
        ))
    }

    /// `ValueSetOperations::expand` of the overlay.
    pub(super) async fn expand_with_supplied(
        &self,
        ctx: &TenantContext,
        req: ExpandRequest,
    ) -> Result<ExpandResponse, HtsError> {
        if !self.supplied.has_code_systems() {
            return self.stored.expand(ctx, req).await;
        }
        let work = {
            let overlay = self.clone();
            let ctx = ctx.clone();
            let req = req.clone();
            move || async move {
                let supplied = &overlay.supplied;
                // With the fields that are not serialized.
                let asked = serde_json::to_value((
                    &req,
                    &req.selected_value_set_id,
                    req.max_expansion_size,
                    req.persisted_expansion_limit,
                ))
                .map_err(|e| HtsError::Internal(e.to_string()))?
                .to_string();
                supplied.budget.charge(1 + asked.len() / BYTES_PER_VISIT)?;
                let digest = sha256_hex(asked.as_bytes());
                drop(asked);
                if let Some(known) = supplied.known_expansion(&digest) {
                    supplied.budget.charge(known.contains.len())?;
                    return Ok((digest, Expanded::Here(ExpandResponse::clone(&known))));
                }
                let mut memo = Memo::default();
                let outcome = overlay.expand_in(&ctx, &req, &mut memo).await;
                supplied.budget.release(memo.kept);
                drop(memo);
                if let Ok(Expanded::Here(expansion)) = &outcome {
                    supplied.remember_expansion(digest.clone(), expansion);
                }
                outcome.map(|expanded| (digest, expanded))
            }
        };
        let (digest, expanded) = self.on_request_thread(work).await?;
        let versions = match expanded {
            Expanded::Here(response) => return Ok(response),
            Expanded::ByStore(None) => return self.stored.expand(ctx, req).await,
            Expanded::ByStore(Some(versions)) => versions,
        };
        let response = self.ask_stored(ctx, req, &versions).await?;
        if versions.unclear {
            // The store does not keep it.
            self.supplied.remember_expansion(digest, &response);
        }
        Ok(response)
    }
}

/// Whether a stored value set is one the stored backends use at `date`: they
/// read the resources whose own date is not later.
pub(super) fn in_force(value_set: &Value, date: Option<&str>) -> bool {
    date.is_none_or(|date| {
        value_set["date"]
            .as_str()
            .is_some_and(|stated| stated <= date)
    })
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use crate::backends::SqliteTerminologyBackend;
    use crate::backends::supplied::{MAX_SUPPLIED_WORK, Supplied};
    use crate::traits::ValueSetOperations;

    const SYSTEM: &str = "http://cs";

    fn overlay(concepts: Value) -> Overlay<SqliteTerminologyBackend> {
        let code_system = json!({"resourceType": "CodeSystem", "url": SYSTEM, "version": "1",
                                 "content": "complete", "concept": concepts});
        let supplied =
            Supplied::from_params(&[json!({"name": "tx-resource", "resource": code_system})])
                .unwrap()
                .unwrap();
        let store = SqliteTerminologyBackend::in_memory().unwrap();
        Overlay::new(Arc::new(store), supplied)
    }

    fn value_set(url: &str, include: Value) -> Value {
        json!({"resourceType": "ValueSet", "url": url, "compose": {"include": include}})
    }

    fn codes(response: &ExpandResponse) -> Vec<&str> {
        response.contains.iter().map(|c| c.code.as_str()).collect()
    }

    /// `width` clauses that import the next level, `depth` levels down to the
    /// supplied code system.
    fn levels(width: usize, depth: usize) -> Vec<Value> {
        (0..=depth)
            .map(|at| {
                let clause = if at == depth {
                    json!({"system": SYSTEM})
                } else {
                    json!({"valueSet": [format!("http://vs/{}", at + 1)]})
                };
                value_set(
                    &format!("http://vs/{at}"),
                    Value::Array(vec![clause; width]),
                )
            })
            .collect()
    }

    /// The cost of a value set is what it says, not the number of ways
    /// through it: each level is evaluated once.
    #[tokio::test]
    async fn the_work_grows_with_the_references_not_with_the_paths() {
        let ctx = TenantContext::system();
        let mut spent = Vec::new();
        let (width, depths) = (6, [2, 4, 8]);
        for depth in depths {
            let overlay = overlay(json!([{"code": "a"}, {"code": "b"}]));
            let mut value_sets = levels(width, depth);
            let request = ExpandRequest {
                value_set: Some(value_sets.remove(0)),
                tx_resources: value_sets,
                ..Default::default()
            };
            let response = overlay.expand(&ctx, request).await.unwrap();
            assert_eq!(codes(&response), ["a", "b"]);
            spent.push(overlay.supplied.budget.spent());
        }
        for (spent, depth) in spent.iter().zip(depths) {
            let references = width * depth;
            assert!(*spent >= references * REFERENCE_WORK, "{spent}");
            assert!(*spent < 2 * references * REFERENCE_WORK, "{spent}");
        }
    }

    /// The store keeps expansions by what it is asked for.
    #[test]
    fn excluded_codes_are_listed_in_order() {
        let mut denied = Denied::default();
        for at in (0..200).rev() {
            let version = (at % 2 == 0).then_some("1");
            denied.add(
                &format!("http://cs/{}", at % 3),
                version,
                &format!("{at:03}"),
            );
        }
        let clauses = denied.clauses(|_| true);
        let listed: Vec<String> = clauses
            .iter()
            .flat_map(|clause| {
                let codes = clause["concept"].as_array().unwrap();
                codes.iter().map(move |code| {
                    let version = clause.get("version").is_some();
                    format!("{version} {} {}", clause["system"], code["code"])
                })
            })
            .collect();
        assert_eq!(listed.len(), 200);
        assert!(listed.is_sorted());
    }

    /// Deeper than the limit is refused whatever was evaluated before.
    #[tokio::test]
    async fn a_chain_of_imports_has_a_limit() {
        let ctx = TenantContext::system();
        for (depth, allowed) in [(MAX_IMPORT_DEPTH, true), (MAX_IMPORT_DEPTH + 1, false)] {
            // The second clause starts one level down: what is below it is
            // evaluated already when the first one gets there, or not.
            for order in [[1, 2], [2, 1]] {
                let overlay = overlay(json!([{"code": "a"}]));
                let mut value_sets = levels(1, depth);
                value_sets[0]["compose"]["include"] = order
                    .iter()
                    .map(|at| json!({"valueSet": [format!("http://vs/{at}")]}))
                    .collect();
                let request = ExpandRequest {
                    value_set: Some(value_sets.remove(0)),
                    tx_resources: value_sets,
                    ..Default::default()
                };
                match overlay.expand(&ctx, request).await {
                    Ok(response) => assert!(allowed && codes(&response) == ["a"], "{depth}"),
                    Err(e) => assert!(!allowed && matches!(e, HtsError::TooCostly(_)), "{e}"),
                }
            }
        }
    }

    /// A `#id` names what the value set itself contains before what the
    /// resource around it contains, and one id in two places is two value
    /// sets.
    #[tokio::test]
    async fn a_contained_reference_is_resolved_where_it_stands() {
        let ctx = TenantContext::system();
        let overlay = overlay(json!([{"code": "a"}, {"code": "b"}, {"code": "c"}]));
        let contained = |id: &str, include: Value, inner: Value| {
            json!({"resourceType": "ValueSet", "id": id, "contained": inner,
                   "compose": {"include": include}})
        };
        let one = |code: &str| json!([{"system": SYSTEM, "concept": [{"code": code}]}]);
        let mut top = value_set(
            "http://vs",
            json!([{"valueSet": ["#x"]}, {"valueSet": ["#inner"]}, {"valueSet": ["#sibling"]}]),
        );
        top["contained"] = json!([
            contained("x", one("a"), json!([])),
            contained(
                "inner",
                json!([{"valueSet": ["#x"]}]),
                json!([contained("x", one("b"), json!([]))])
            ),
            contained("sibling", json!([{"valueSet": ["#y"]}]), json!([])),
            contained("y", one("c"), json!([])),
        ]);
        let request = ExpandRequest {
            value_set: Some(top),
            ..Default::default()
        };
        let response = overlay.expand(&ctx, request).await.unwrap();
        assert_eq!(codes(&response), ["a", "b", "c"]);
    }

    /// The evaluation does not run on the thread that polls the request, and
    /// ends when the request is dropped.
    #[tokio::test]
    async fn a_dropped_request_is_not_evaluated_to_its_end() {
        let ctx = TenantContext::system();
        let concepts: Value = (0..2_000)
            .map(|i| json!({"code": format!("c{i}")}))
            .collect();
        let filter = json!({"property": "concept", "op": "regex", "value": "c[0-9]+"});
        let clause = json!({"system": SYSTEM, "filter": [filter]});
        let request = ExpandRequest {
            value_set: Some(value_set("http://vs", Value::Array(vec![clause; 900]))),
            ..Default::default()
        };
        // Over the limit: a request that is not dropped spends all of it.
        let whole = overlay(concepts.clone());
        assert!(matches!(
            whole.expand(&ctx, request.clone()).await,
            Err(HtsError::TooCostly(_))
        ));
        assert!(whole.supplied.budget.spent() > MAX_SUPPLIED_WORK);

        let overlay = overlay(concepts);
        let supplied = Arc::clone(&overlay.supplied);
        let mut pending = Box::pin(overlay.expand(&ctx, request));
        // 900 clauses are explored first; dropped once codes are selected.
        while supplied.budget.spent() < 1_000 {
            tokio::select! {
                biased;
                _ = &mut pending => panic!("answered on the thread that polls"),
                () = tokio::task::yield_now() => {}
            }
        }
        drop(pending);
        drop(overlay);
        // The work holds what is supplied until it ends.
        while Arc::strong_count(&supplied) > 1 {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert!(supplied.budget.spent() < MAX_SUPPLIED_WORK);
    }
}
