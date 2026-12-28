//! `$expand` of a value set that includes a supplied code system.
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

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use helios_persistence::tenant::TenantContext;
use serde_json::{Value, json};

use super::model::MemoryCodeSystem;
use super::overlay::Overlay;
use crate::backends::compose_parameters;
use crate::backends::expansion_restriction::{ExpansionRestriction, dedupe_expansion};
use crate::backends::hierarchy::{ConceptKey, nest_expansion};
use crate::error::HtsError;
use crate::traits::{CodeSystemOperations, TerminologyBackend};
use crate::tx_resources::TxValueSets;
use crate::types::{ExpandRequest, ExpandResponse, ExpansionContains};

/// Deepest chain of value set imports followed for a supplied code system.
/// The stored backend has its own bound for the imports it follows.
const MAX_IMPORT_DEPTH: usize = 8;

type Boxed<'a, T> = Pin<Box<dyn Future<Output = Result<T, HtsError>> + Send + 'a>>;

/// What one request has found out about the value sets it met.
#[derive(Default)]
struct Memo {
    /// Value sets by the reference that names them.
    refs: HashMap<String, Option<Arc<Value>>>,
    /// Whether the value set a reference names uses a supplied code system.
    touches: HashMap<String, bool>,
}

/// How one compose clause is answered.
enum Part {
    /// By the codes selected in the request.
    Memory(Vec<ExpansionContains>),
    /// By the stored backend.
    Stored,
}

fn clauses<'v>(value_set: &'v Value, name: &str) -> &'v [Value] {
    value_set["compose"][name]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn references(clause: &Value) -> Vec<&str> {
    clause["valueSet"]
        .as_array()
        .map(|refs| refs.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default()
}

fn key(entry: &ExpansionContains) -> (String, String) {
    (entry.system.clone(), entry.code.clone())
}

/// A request for all the codes of a value set, flat and unrestricted.
fn all_codes_request(req: &ExpandRequest, value_set: Value) -> ExpandRequest {
    ExpandRequest {
        url: None,
        value_set_version: None,
        selected_value_set_id: None,
        value_set: Some(value_set),
        filter: None,
        count: None,
        offset: None,
        active_only: false,
        exclude_not_for_ui: false,
        hierarchical: None,
        hierarchical_explicit: false,
        ..req.clone()
    }
}

/// `value_set` with only what an expansion of other clauses needs: the
/// compose with `include` and `exclude` replaced, and what the clauses may
/// refer to.
fn with_clauses(value_set: &Value, include: Vec<Value>, exclude: Vec<Value>) -> Value {
    let mut compose = value_set["compose"].clone();
    if !compose.is_object() {
        compose = json!({});
    }
    compose["include"] = Value::Array(include);
    if exclude.is_empty() {
        if let Some(object) = compose.as_object_mut() {
            object.remove("exclude");
        }
    } else {
        compose["exclude"] = Value::Array(exclude);
    }
    let mut out = json!({"resourceType": "ValueSet", "compose": compose});
    for kept in ["contained", "extension", "status"] {
        if let Some(value) = value_set.get(kept) {
            out[kept] = value.clone();
        }
    }
    out
}

/// Exclude clauses that list `codes`, one per code system.
fn listing(codes: impl IntoIterator<Item = (String, String)>) -> Vec<Value> {
    let mut by_system: Vec<(String, Vec<Value>)> = Vec::new();
    for (system, code) in codes {
        let concept = json!({"code": code});
        match by_system.iter_mut().find(|(s, _)| *s == system) {
            Some((_, concepts)) => concepts.push(concept),
            None => by_system.push((system, vec![concept])),
        }
    }
    by_system
        .into_iter()
        .map(|(system, concept)| json!({"system": system, "concept": concept}))
        .collect()
}

/// A code system url and the version of it an expansion entry is from.
type SystemVersion<'a> = (&'a str, Option<&'a str>);

impl<B: TerminologyBackend> Overlay<B> {
    /// True when the request uses `system` from memory.
    fn in_memory(&self, system: &str) -> bool {
        self.supplied_with_request(system)
    }

    /// The supplied code system the clause is on, if it is on one.
    async fn clause_memory(
        &self,
        ctx: &TenantContext,
        clause: &Value,
        compose: &Value,
        req: &ExpandRequest,
    ) -> Result<Option<Arc<MemoryCodeSystem>>, HtsError> {
        let Some(system) = clause["system"].as_str().filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        if !self.supplied.names(system) {
            return Ok(None);
        }
        // As the stored backend reads it: `force-system-version` over the
        // version of the clause over `system-version`.
        let compose_default = || {
            compose_parameters::system_version_defaults(compose)
                .into_iter()
                .find(|(url, _)| url == system)
                .map(|(_, version)| version)
        };
        let version: Option<String> = req
            .force_system_versions
            .get(system)
            .cloned()
            .or_else(|| clause["version"].as_str().map(str::to_string))
            .or_else(|| req.system_version_defaults.get(system).cloned())
            .or_else(compose_default);
        if let Some(code_system) = self.memory(ctx, system, version.as_deref()).await? {
            return Ok(Some(code_system));
        }
        // Supplied, but not in this version, and nothing stored to fall back
        // to: the version is what is unknown, not the code system.
        if let (Some(version), Some(state)) = (version, self.supplied.state(system))
            && !state.stored
            && !state.memory.is_empty()
        {
            let mut versions: Vec<&str> = state
                .memory
                .iter()
                .filter_map(|cs| cs.version.as_deref())
                .collect();
            versions.sort_unstable();
            return Err(HtsError::NotFound(format!(
                "__UNKNOWN_CS_VERSION_EXP__:A definition for CodeSystem '{system}' version \
                 '{version}' could not be found, so the value set cannot be expanded. Valid \
                 versions: {}",
                versions.join(", ")
            )));
        }
        Ok(None)
    }

    /// The value set `reference` names for a clause of `holder`.
    async fn referenced(
        &self,
        ctx: &TenantContext,
        reference: &str,
        holder: &Value,
        req: &ExpandRequest,
        memo: &mut Memo,
    ) -> Result<Option<Arc<Value>>, HtsError> {
        if let Some(id) = reference.strip_prefix('#') {
            let contained = holder["contained"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default();
            return Ok(
                crate::backends::expansion_budget::contained_value_sets(contained)
                    .find(|(contained_id, _)| *contained_id == id)
                    .map(|(_, value_set)| Arc::new(value_set.clone())),
            );
        }
        if let Some(known) = memo.refs.get(reference) {
            return Ok(known.clone());
        }
        let (url, version) = match reference.split_once('|') {
            Some((url, version)) if !version.is_empty() => (url, Some(version.to_string())),
            Some((url, _)) => (url, None),
            None => (reference, None),
        };
        let version = version.or_else(|| req.default_value_set_versions.get(url).cloned());
        let found = match TxValueSets::new(&req.tx_resources).get(url, version.as_deref()) {
            Some(value_set) => Some(Arc::new(value_set.clone())),
            None => self
                .stored_value_set(ctx, url, version.as_deref())
                .await?
                .map(Arc::new),
        };
        memo.refs.insert(reference.to_string(), found.clone());
        Ok(found)
    }

    /// The stored value set a reference to `url` (and `version`) means.
    async fn stored_value_set(
        &self,
        ctx: &TenantContext,
        url: &str,
        version: Option<&str>,
    ) -> Result<Option<Value>, HtsError> {
        let version = match version {
            Some(version) => Some(version.to_string()),
            None => self.stored.value_set_version_for_url(ctx, url).await?,
        };
        let mut hits = self
            .stored_resources(ctx, true, url, version.as_deref(), 1)
            .await?;
        Ok(hits.pop())
    }

    /// Whether `value_set` uses a supplied code system from memory, itself
    /// or through what it imports.
    fn touches<'a>(
        &'a self,
        ctx: &'a TenantContext,
        value_set: &'a Value,
        req: &'a ExpandRequest,
        memo: &'a mut Memo,
        depth: usize,
    ) -> Boxed<'a, bool> {
        Box::pin(async move {
            let compose = &value_set["compose"];
            for name in ["include", "exclude"] {
                for clause in clauses(value_set, name) {
                    if self
                        .clause_memory(ctx, clause, compose, req)
                        .await?
                        .is_some()
                    {
                        return Ok(true);
                    }
                    for reference in references(clause) {
                        if self
                            .reference_touches(ctx, reference, value_set, req, memo, depth)
                            .await?
                        {
                            return Ok(true);
                        }
                    }
                }
            }
            Ok(false)
        })
    }

    async fn reference_touches(
        &self,
        ctx: &TenantContext,
        reference: &str,
        holder: &Value,
        req: &ExpandRequest,
        memo: &mut Memo,
        depth: usize,
    ) -> Result<bool, HtsError> {
        if let Some(&known) = memo.touches.get(reference) {
            return Ok(known);
        }
        // Past the depth followed here, and on a cycle, the stored backend
        // decides what the reference is worth.
        if depth >= MAX_IMPORT_DEPTH {
            return Ok(false);
        }
        let Some(imported) = self.referenced(ctx, reference, holder, req, memo).await? else {
            return Ok(false);
        };
        let contained = reference.starts_with('#');
        if !contained {
            // A reference that leads back to itself does not touch by that.
            memo.touches.insert(reference.to_string(), false);
        }
        let touches = self.touches(ctx, &imported, req, memo, depth + 1).await?;
        if !contained {
            memo.touches.insert(reference.to_string(), touches);
        }
        Ok(touches)
    }

    /// All the codes of `value_set`, flat: from the stored backend when it
    /// uses nothing supplied, else put together here.
    fn all_codes<'a>(
        &'a self,
        ctx: &'a TenantContext,
        value_set: &'a Value,
        req: &'a ExpandRequest,
        memo: &'a mut Memo,
        depth: usize,
    ) -> Boxed<'a, Vec<ExpansionContains>> {
        Box::pin(async move {
            let request = all_codes_request(req, value_set.clone());
            if self.touches(ctx, value_set, req, memo, depth).await? {
                return Ok(self
                    .evaluate(ctx, value_set, &request, memo, depth)
                    .await?
                    .contains);
            }
            self.supplied.budget.charge_store_read()?;
            Ok(self.stored.expand(ctx, request).await?.contains)
        })
    }

    /// How `clause` of `holder` is answered, and by which codes when that is
    /// in the request.
    async fn part(
        &self,
        ctx: &TenantContext,
        clause: &Value,
        holder: &Value,
        req: &ExpandRequest,
        memo: &mut Memo,
        depth: usize,
    ) -> Result<Part, HtsError> {
        let budget = &self.supplied.budget;
        let own = self
            .clause_memory(ctx, clause, &holder["compose"], req)
            .await?;
        let refs = references(clause);
        if refs.is_empty() {
            return Ok(match own {
                Some(code_system) => Part::Memory(code_system.select(clause, budget)?),
                None => Part::Stored,
            });
        }
        let mut touching = own.is_some();
        for reference in &refs {
            if touching {
                break;
            }
            touching = self
                .reference_touches(ctx, reference, holder, req, memo, depth)
                .await?;
        }
        if !touching {
            return Ok(Part::Stored);
        }
        if depth >= MAX_IMPORT_DEPTH {
            return Err(HtsError::TooCostly(format!(
                "The value set imports value sets more than {MAX_IMPORT_DEPTH} levels deep \
                 on the way to a code system supplied with the request"
            )));
        }
        // The codes that are in every value set the clause names, and, when
        // it names a code system too, that its own selection has.
        let mut codes: Option<Vec<ExpansionContains>> = None;
        for reference in &refs {
            let imported = self
                .referenced(ctx, reference, holder, req, memo)
                .await?
                .ok_or_else(|| {
                    HtsError::NotFound(format!(
                        "A definition for the value Set '{reference}' could not be found"
                    ))
                })?;
            let list = self.all_codes(ctx, &imported, req, memo, depth + 1).await?;
            budget.charge(list.len())?;
            codes = Some(match codes {
                None => list,
                Some(mut kept) => {
                    let also: HashSet<(String, String)> = list.iter().map(key).collect();
                    kept.retain(|entry| also.contains(&key(entry)));
                    kept
                }
            });
        }
        let mut codes = codes.unwrap_or_default();
        if clause["system"].as_str().is_some_and(|s| !s.is_empty()) {
            let mut local = clause.clone();
            if let Some(object) = local.as_object_mut() {
                object.remove("valueSet");
            }
            let selection = match own {
                Some(code_system) => code_system.select(&local, budget)?,
                None => {
                    let only = with_clauses(holder, vec![local], Vec::new());
                    budget.charge_store_read()?;
                    self.stored
                        .expand(ctx, all_codes_request(req, only))
                        .await?
                        .contains
                }
            };
            budget.charge(selection.len())?;
            let also: HashSet<(String, String)> = selection.iter().map(key).collect();
            codes.retain(|entry| also.contains(&key(entry)));
        }
        Ok(Part::Memory(codes))
    }

    /// Leaves out of `codes` what the request's restrictions leave out.
    async fn restrict(
        &self,
        ctx: &TenantContext,
        codes: &mut Vec<ExpansionContains>,
        restriction: ExpansionRestriction,
    ) -> Result<(), HtsError> {
        if !restriction.any() || codes.is_empty() {
            return Ok(());
        }
        let mut by_system: Vec<(&str, Vec<String>)> = Vec::new();
        for entry in codes.iter() {
            match by_system.iter_mut().find(|(s, _)| *s == entry.system) {
                Some((_, list)) => list.push(entry.code.clone()),
                None => by_system.push((&entry.system, vec![entry.code.clone()])),
            }
        }
        let mut dropped: HashSet<(String, String)> = HashSet::new();
        for (system, list) in by_system {
            if !self.in_memory(system) {
                self.supplied.budget.charge_store_read()?;
            }
            let flags = self.concept_expansion_flags(ctx, system, &list).await?;
            dropped.extend(
                flags
                    .into_iter()
                    .filter(|(_, flags)| restriction.drops(*flags))
                    .map(|(code, _)| (system.to_string(), code)),
            );
        }
        codes.retain(|entry| !dropped.contains(&key(entry)));
        Ok(())
    }

    /// The expansion of `value_set`, which uses a supplied code system.
    fn evaluate<'a>(
        &'a self,
        ctx: &'a TenantContext,
        value_set: &'a Value,
        req: &'a ExpandRequest,
        memo: &'a mut Memo,
        depth: usize,
    ) -> Boxed<'a, ExpandResponse> {
        Box::pin(async move {
            let budget = &self.supplied.budget;
            let compose = &value_set["compose"];
            let includes = clauses(value_set, "include");
            let mut before: Vec<ExpansionContains> = Vec::new();
            let mut after: Vec<ExpansionContains> = Vec::new();
            let mut stored_includes: Vec<Value> = Vec::new();
            for clause in includes {
                match self.part(ctx, clause, value_set, req, memo, depth).await? {
                    Part::Memory(codes) if stored_includes.is_empty() => before.extend(codes),
                    Part::Memory(codes) => after.extend(codes),
                    Part::Stored => stored_includes.push(clause.clone()),
                }
            }

            // Excludes. As in the stored backend, a clause removes its codes
            // whatever their version, unless it lists codes of one version.
            let versions_match = compose_parameters::versions_match(compose);
            let mut denied: HashSet<(String, String)> = HashSet::new();
            let mut denied_versioned: HashSet<(String, String, String)> = HashSet::new();
            let mut stored_excludes: Vec<Value> = Vec::new();
            for clause in clauses(value_set, "exclude") {
                match self.part(ctx, clause, value_set, req, memo, depth).await? {
                    Part::Stored => stored_excludes.push(clause.clone()),
                    Part::Memory(codes) => {
                        let listed_version =
                            clause["concept"].as_array().is_some_and(|c| !c.is_empty())
                                && clause["version"].is_string()
                                && versions_match != Some(true);
                        for entry in codes {
                            match (listed_version, entry.version.clone()) {
                                (true, Some(version)) => {
                                    denied_versioned.insert((entry.system, version, entry.code));
                                }
                                _ => {
                                    denied.insert((entry.system, entry.code));
                                }
                            }
                        }
                    }
                }
            }
            let keep = |entry: &ExpansionContains| {
                !denied.contains(&key(entry))
                    && !entry.version.as_ref().is_some_and(|version| {
                        denied_versioned.contains(&(
                            entry.system.clone(),
                            version.clone(),
                            entry.code.clone(),
                        ))
                    })
            };
            before.retain(keep);
            after.retain(keep);
            dedupe_expansion(&mut before);
            dedupe_expansion(&mut after);
            if !before.is_empty() && !after.is_empty() {
                let first: HashSet<(String, String, Option<String>)> = before
                    .iter()
                    .map(|e| (e.system.clone(), e.code.clone(), e.version.clone()))
                    .collect();
                after.retain(|e| {
                    !first.contains(&(e.system.clone(), e.code.clone(), e.version.clone()))
                });
            }

            if let Some(text) = req.filter.as_deref().filter(|f| !f.is_empty()) {
                let needle = text.to_lowercase();
                let matches = |entry: &ExpansionContains| {
                    entry.code.to_lowercase().contains(&needle)
                        || entry
                            .display
                            .as_deref()
                            .is_some_and(|d| d.to_lowercase().contains(&needle))
                };
                before.retain(matches);
                after.retain(matches);
            }
            let restriction = ExpansionRestriction::of(req);
            self.restrict(ctx, &mut before, restriction).await?;
            self.restrict(ctx, &mut after, restriction).await?;

            let enumerated = !includes.is_empty()
                && includes.iter().all(|clause| {
                    let filled =
                        |name: &str| clause[name].as_array().is_some_and(|a| !a.is_empty());
                    filled("concept") && !filled("filter") && !filled("valueSet")
                });
            let want_tree = req.hierarchical == Some(true) && !enumerated;
            let paged = !want_tree && req.count.is_some();
            let memory_total = before.len() + after.len();
            let offset = req.offset.unwrap_or(0) as usize;

            // The stored part: the clauses that need nothing supplied, as one
            // value set. A stored code system this server does not have is
            // left out with a warning, as the stored backend does when it
            // has some of the code systems of a value set.
            let mut warnings: Vec<String> = Vec::new();
            let mut usable: Vec<Value> = Vec::new();
            for clause in stored_includes {
                let system = clause["system"].as_str().filter(|s| !s.is_empty());
                match system {
                    Some(system)
                        if references(&clause).is_empty()
                            && !self.stored.code_system_exists(ctx, system).await? =>
                    {
                        warnings.push(format!(
                            "CodeSystem {system} was not found and has been excluded from the \
                             expansion"
                        ));
                    }
                    _ => usable.push(clause),
                }
            }
            let mut stored_total = 0usize;
            let mut stored_codes: Vec<ExpansionContains> = Vec::new();
            if !usable.is_empty() {
                // What the request already has, or leaves out, of the stored
                // code systems is not to come back from the store.
                let listed = before
                    .iter()
                    .chain(&after)
                    .map(key)
                    .chain(denied.iter().cloned())
                    .filter(|(system, _)| !self.in_memory(system));
                stored_excludes.extend(listing(listed));
                let mut request = ExpandRequest {
                    url: None,
                    value_set_version: None,
                    selected_value_set_id: None,
                    value_set: Some(with_clauses(value_set, usable, stored_excludes)),
                    ..req.clone()
                };
                request.offset = None;
                if paged {
                    let count = req.count.unwrap_or(0) as usize;
                    let from_before = count.min(before.len().saturating_sub(offset));
                    request.offset = Some(offset.saturating_sub(before.len()) as u32);
                    request.count = Some((count - from_before) as u32);
                }
                budget.charge_store_read()?;
                let response = self.stored.expand(ctx, request).await?;
                stored_total = response
                    .total
                    .map_or(response.contains.len(), |total| total as usize);
                stored_codes = response.contains;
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
                let mut groups: Vec<(SystemVersion<'_>, HashSet<&str>)> = Vec::new();
                for entry in &before {
                    let group = (entry.system.as_str(), entry.version.as_deref());
                    match groups.iter_mut().find(|(g, _)| *g == group) {
                        Some((_, codes)) => {
                            codes.insert(&entry.code);
                        }
                        None => groups.push((group, HashSet::from([entry.code.as_str()]))),
                    }
                }
                for ((system, version), codes) in &groups {
                    if let Some(code_system) = self
                        .supplied
                        .state(system)
                        .and_then(|state| state.pick(*version).cloned())
                        .filter(|cs| cs.version.as_deref() == *version)
                    {
                        budget.charge(code_system.len())?;
                        code_system.edges_among(codes, &mut edges);
                    }
                }
                let mut contains = nest_expansion(before, &edges, req.max_expansion_size)?;
                contains.extend(stored_codes);
                return Ok(ExpandResponse {
                    total,
                    offset: None,
                    contains,
                    warnings,
                });
            }

            let contains = if paged {
                let count = req.count.unwrap_or(0) as usize;
                let mut page: Vec<ExpansionContains> =
                    before.into_iter().skip(offset).take(count).collect();
                page.extend(stored_codes);
                let room = count.saturating_sub(page.len());
                let skip = offset.saturating_sub(memory_total - after.len() + stored_total);
                page.extend(after.into_iter().skip(skip).take(room));
                page
            } else {
                before.extend(stored_codes);
                before.extend(after);
                before.into_iter().skip(offset).collect()
            };
            Ok(ExpandResponse {
                total,
                offset: req.offset,
                contains,
                warnings,
            })
        })
    }

    /// The value set the request expands, when it can be read here: the
    /// inline one, the `tx-resource` one, or the stored one.
    async fn requested_value_set(
        &self,
        ctx: &TenantContext,
        req: &ExpandRequest,
    ) -> Result<Option<Value>, HtsError> {
        if let Some(value_set) = &req.value_set {
            return Ok(Some(value_set.clone()));
        }
        if let Some(id) = req.selected_value_set_id.as_deref() {
            self.supplied.budget.charge_store_read()?;
            return self.stored.resource_by_id("ValueSet", id);
        }
        let Some(url) = req.url.as_deref() else {
            return Ok(None);
        };
        // The implicit value set of a supplied code system: all its codes,
        // or those below one of them.
        if let Some((system, query)) = url.split_once("?fhir_vs") {
            if self.memory(ctx, system, None).await?.is_none() {
                return Ok(None);
            }
            let clause = match query.strip_prefix("=isa/") {
                Some(code) => json!({"system": system, "filter": [
                    {"property": "concept", "op": "is-a", "value": code}]}),
                None if query.is_empty() => json!({"system": system}),
                None => return Ok(None),
            };
            return Ok(Some(
                json!({"resourceType": "ValueSet", "compose": {"include": [clause]}}),
            ));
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
            return Ok(Some(value_set.clone()));
        }
        self.stored_value_set(ctx, url, version.as_deref()).await
    }

    /// `ValueSetOperations::expand` of the overlay.
    pub(super) async fn expand_with_supplied(
        &self,
        ctx: &TenantContext,
        req: ExpandRequest,
    ) -> Result<ExpandResponse, HtsError> {
        if self.supplied.has_code_systems()
            && let Some(value_set) = self.requested_value_set(ctx, &req).await?
        {
            let mut memo = Memo::default();
            if self.touches(ctx, &value_set, &req, &mut memo, 0).await? {
                return self.evaluate(ctx, &value_set, &req, &mut memo, 0).await;
            }
        }
        self.stored.expand(ctx, req).await
    }

    /// `ValueSetOperations::value_set_answered_in_request` of the overlay:
    /// the stored value set `url`, when a code of one of `systems` can only
    /// be validated against it with a supplied code system.
    pub(super) async fn stored_value_set_using_supplied(
        &self,
        ctx: &TenantContext,
        url: &str,
        version: Option<&str>,
        systems: &[String],
    ) -> Result<Option<Value>, HtsError> {
        if !self.supplied.has_code_systems() || url.contains("?fhir_vs") {
            return Ok(None);
        }
        let Some(mut value_set) = self.stored_value_set(ctx, url, version).await? else {
            return Ok(None);
        };
        let req = ExpandRequest::default();
        let mut memo = Memo::default();
        if !self.touches(ctx, &value_set, &req, &mut memo, 0).await? {
            return Ok(None);
        }
        if systems.is_empty() {
            return Ok(Some(value_set));
        }
        // A code of a stored code system is validated by the stored backend
        // as before: what is supplied cannot change whether it is in the
        // value set.
        let mut supplied = false;
        for system in systems {
            supplied |= self.url_state(ctx, system).await?.is_some() && self.in_memory(system);
        }
        if !supplied {
            return Ok(None);
        }
        // Only the clauses that can hold a code of these systems are
        // expanded: a large stored code system beside them is not.
        if let Some(includes) = value_set["compose"]["include"].as_array_mut() {
            includes.retain(|clause| {
                !references(clause).is_empty()
                    || clause["system"]
                        .as_str()
                        .is_none_or(|system| systems.iter().any(|s| s == system))
            });
        }
        Ok(Some(value_set))
    }
}
