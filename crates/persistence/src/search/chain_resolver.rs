//! Backend-agnostic resolution of chained and reverse-chained search.
//!
//! FHIR chained search (`Observation?subject.name=Smith`) and reverse chaining
//! (`Patient?_has:Observation:subject:code=1234-5`) require joins that the
//! most providers' `SearchProvider::search` does not perform. Eligible plain
//! reverse chains remain intact for providers that honor them natively. This
//! module resolves other chains by issuing iterative *plain* searches against any `SearchProvider` —
//! application-side joins — and rewrites the query into an `_id` filter that any
//! backend can execute. The cost is proportional to the chain depth, not the
//! intermediate fan-out (each hop is one search whose multi-value `OR` is
//! applied natively by the backend).

use std::collections::HashSet;

use helios_fhir::FhirVersion;

use crate::core::SearchProvider;
use crate::error::{SearchError, StorageError, StorageResult};
use crate::tenant::TenantContext;
use crate::types::{
    ChainedParameter, ReverseChainedParameter, SearchModifier, SearchParamType, SearchParameter,
    SearchPrefix, SearchQuery, SearchValue,
};

use super::{
    IndexValue, SearchParameterExtractor, SearchParameterRegistry, narrow_implied_code_systems,
    param_requires_terminology, parse_typed_values, resolve_param_type, split_unescaped_commas,
    validate_modifier,
};

/// What a [`TerminologyExpander`] made of a terminal parameter's value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminologyExpansion {
    /// The modifier was resolved into a plain token search: the raw value to
    /// search for instead — a comma-separated OR list of `system|code` tokens,
    /// as a client would write it — with the modifier removed.
    Tokens(String),
    /// Nothing to expand (a hierarchy modifier whose value is not a
    /// `system|code`): the terminal search runs with the value and the
    /// modifier as written.
    Unchanged,
    /// The expansion failed and the caller's policy is to go on without the
    /// filter: the whole chained / `_has` parameter is dropped from the search.
    Dropped,
    /// The expansion failed and the caller's policy is to refuse the search
    /// rather than run it without the filter (`Prefer: handling=strict`,
    /// #3466): the resolver fails with a search error naming the parameter,
    /// and this message — why the expansion failed — is part of it.
    Failed(String),
}

/// Expands a terminology-backed modifier (`:in`, token `:above` / `:below`) on
/// the terminal parameter of a chained / `_has` search.
///
/// The resolver is the only place the terminal parameter's type is known, so
/// it is the only place that can tell `subject.gender:in` (valid, to expand)
/// from `subject.name:in` (invalid, a `400`) — a caller rewriting the key
/// before the resolver runs cannot (#1365). It therefore asks the caller, who
/// owns the terminology client, to expand the value once the modifier has been
/// validated against the terminal's type.
#[async_trait::async_trait]
pub trait TerminologyExpander: Send + Sync {
    /// Expands `value` — the parameter's raw value as the client wrote it,
    /// commas included — for `modifier`, which is `:in`, `:above` or `:below`.
    ///
    /// `param` names the parameter as the client wrote it, less the modifier:
    /// the whole chain (`subject.gender`, `subject:Patient.gender`) or `_has`
    /// key (`_has:Observation:subject:code`, every level of a nested one), for
    /// the caller's errors, logs and outcome entries.
    ///
    /// A failed expansion is [`TerminologyExpansion::Dropped`] when the
    /// caller goes on without the filter, or [`TerminologyExpansion::Failed`]
    /// when it wants the search refused.
    async fn expand(
        &self,
        param: &str,
        modifier: &SearchModifier,
        value: &str,
    ) -> TerminologyExpansion;
}

/// Judges each search a chained or `_has` search runs on a resource type
/// other than its base, as a direct search on that type would be judged
/// (#2501).
///
/// The base query of a search is authorized and confined by the caller before
/// the resolver runs. Every hop, though, is a search the resolver builds from
/// scratch: without a guard it runs over the whole tenant, so a chain could
/// select the caller's resources by data the caller may not read, one value
/// per request. The REST layer's guard checks the hop's type against the
/// token's scopes and confines it to the launch patient's compartment under a
/// `patient/` scope.
pub trait ChainHopGuard: Send + Sync {
    /// Called with every hop query before it runs; `query.resource_type` is
    /// the hop's type. Narrow `query` to what the caller may see (a
    /// compartment filter, an `_id` pin), or refuse it with
    /// [`SearchError::ChainHopRefused`].
    ///
    /// Where an untyped, polymorphic hop has several candidate types
    /// (`Observation?subject.name=…` reaches Patient, Group, Device and
    /// Location), a refused type contributes nothing and the search is refused
    /// only when every candidate is; a typed hop has one candidate.
    fn confine_hop(&self, query: &mut SearchQuery) -> StorageResult<()>;
}

/// What the caller can do for the resolver.
#[derive(Clone, Copy, Default)]
pub struct ChainResolveOptions<'a> {
    /// The caller's terminology server, if it has one — the REST search
    /// handler's, when `HFS_TERMINOLOGY_SERVER` is set. A terminology-backed
    /// modifier (`:in`, token `:above` / `:below`) on a chain's terminal
    /// parameter is expanded through it, after the modifier has been checked
    /// against the terminal's type.
    ///
    /// When `None` — the default — such a modifier is rejected with
    /// [`SearchError::TerminologyRequired`], as it is on a direct parameter:
    /// no backend can answer it, and the terminal search would otherwise match
    /// literally or not at all (#1317).
    pub terminology: Option<&'a dyn TerminologyExpander>,

    /// The caller's judge of every hop query ([`ChainHopGuard`]). `None` — the
    /// default — runs every hop over the whole tenant, which is right only for
    /// a caller with access to all of it.
    pub hop_guard: Option<&'a dyn ChainHopGuard>,
}

impl std::fmt::Debug for ChainResolveOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChainResolveOptions")
            .field("terminology", &self.terminology.is_some())
            .field("hop_guard", &self.hop_guard.is_some())
            .finish()
    }
}

impl ChainResolveOptions<'_> {
    /// Runs the guard, if any, on one hop query.
    fn confine_hop(&self, query: &mut SearchQuery) -> StorageResult<()> {
        match self.hop_guard {
            Some(guard) => guard.confine_hop(query),
            None => Ok(()),
        }
    }

    /// Runs the guard on one query per candidate type of a hop, keeping the
    /// admitted ones. A refused candidate contributes nothing; when every
    /// candidate is refused, so is the search, with the first refusal.
    fn confine_candidates(
        &self,
        queries: Vec<(String, SearchQuery)>,
    ) -> StorageResult<Vec<(String, SearchQuery)>> {
        if self.hop_guard.is_none() || queries.is_empty() {
            return Ok(queries);
        }
        let mut admitted = Vec::with_capacity(queries.len());
        let mut first_refusal = None;
        for (resource_type, mut query) in queries {
            match self.confine_hop(&mut query) {
                Ok(()) => admitted.push((resource_type, query)),
                Err(e) => {
                    first_refusal.get_or_insert(e);
                }
            }
        }
        match (admitted.is_empty(), first_refusal) {
            (true, Some(e)) => Err(e),
            _ => Ok(admitted),
        }
    }

    /// Whether the guard leaves a search on `resource_type` as it is, so a
    /// provider's native reverse-chain path (which runs the hop itself) may
    /// stand in for the iterative resolver. Refused types are an error.
    fn leaves_unchanged(&self, resource_type: &str) -> StorageResult<bool> {
        if self.hop_guard.is_none() {
            return Ok(true);
        }
        let mut probe = SearchQuery::new(resource_type);
        self.confine_hop(&mut probe)?;
        Ok(probe.parameters.is_empty() && probe.compartment.is_none())
    }
}

/// Returns true if the query contains any chained or reverse-chained parameter.
pub fn query_has_chains(query: &SearchQuery) -> bool {
    !query.reverse_chains.is_empty() || query.parameters.iter().any(|p| !p.chain.is_empty())
}

/// The resource types a query's chained and `_has` parameters search besides
/// selecting on the query's own type, read from the query and the search
/// parameter registry alone: no search runs, so the answer is the same
/// whatever the tenant holds.
///
/// These are the types [`resolve_chains_with`] hands its
/// [`ChainHopGuard`] when every hop finds matches:
///
/// - for a forward chain, the query's type (the walk back out searches it by
///   reference), each hop's candidate target types, and the last hop's
///   candidates that define the terminal parameter (all of them when none
///   does);
/// - for a chain that ends in `_has`, the last hop's candidates and the source
///   type of every level of the `_has`;
/// - for a `_has`, the source type of every level.
///
/// An untyped hop over a polymorphic reference lists every target type the
/// registry declares. Each type appears once, outermost hop first.
pub fn chain_hop_types<S>(storage: &S, tenant: &TenantContext, query: &SearchQuery) -> Vec<String>
where
    S: SearchProvider + ?Sized,
{
    let reg = storage.search_param_registry(tenant);
    let registry = reg.read();
    let mut types: Vec<String> = Vec::new();

    for param in &query.parameters {
        let hops = &param.chain;
        let Some(last) = hops.last() else {
            continue;
        };
        let (parents, terminal_types) = hop_target_types(&registry, &query.resource_type, hops);
        for parent in parents.iter().flatten() {
            push_hop_type(&mut types, parent);
        }
        match last.has.as_deref() {
            Some(has) => {
                for terminal in &terminal_types {
                    push_hop_type(&mut types, terminal);
                }
                push_reverse_hop_types(&mut types, has);
            }
            None => {
                let defined: Vec<&String> = terminal_types
                    .iter()
                    .filter(|t| registry.get_param(t, &last.target_param).is_some())
                    .collect();
                if defined.is_empty() {
                    for terminal in &terminal_types {
                        push_hop_type(&mut types, terminal);
                    }
                } else {
                    for terminal in defined {
                        push_hop_type(&mut types, terminal);
                    }
                }
            }
        }
    }
    for reverse_chain in &query.reverse_chains {
        push_reverse_hop_types(&mut types, reverse_chain);
    }
    types
}

/// Appends `resource_type` to `types` unless it is already there.
fn push_hop_type(types: &mut Vec<String>, resource_type: &str) {
    if !types.iter().any(|seen| seen == resource_type) {
        types.push(resource_type.to_string());
    }
}

/// Appends the source type of every level of a `_has`, outermost first.
fn push_reverse_hop_types(types: &mut Vec<String>, reverse_chain: &ReverseChainedParameter) {
    let mut level = Some(reverse_chain);
    while let Some(current) = level {
        push_hop_type(types, &current.source_type);
        level = current.nested.as_deref();
    }
}

/// Resolves a query's chained and reverse-chained parameters into an `_id`
/// filter, or retains a plain reverse chain that the provider evaluates
/// natively in both `search()` and `search_count()`.
///
/// Multiple chains are intersected (`AND`). If any chain resolves to no
/// resources the rewritten query is forced to match nothing. Queries without
/// chains are returned unchanged.
///
/// Uses the default [`ChainResolveOptions`]; see [`resolve_chains_with`].
pub async fn resolve_chains<S>(
    storage: &S,
    tenant: &TenantContext,
    query: &SearchQuery,
) -> StorageResult<SearchQuery>
where
    S: SearchProvider + ?Sized,
{
    resolve_chains_with(storage, tenant, query, ChainResolveOptions::default()).await
}

/// [`resolve_chains`], told what the caller can do for it.
pub async fn resolve_chains_with<S>(
    storage: &S,
    tenant: &TenantContext,
    query: &SearchQuery,
    options: ChainResolveOptions<'_>,
) -> StorageResult<SearchQuery>
where
    S: SearchProvider + ?Sized,
{
    if !query_has_chains(query) {
        return Ok(query.clone());
    }

    if query.reverse_chains.len() == 1
        && query.reverse_chains[0].nested.is_none()
        && query.parameters.iter().all(|param| param.chain.is_empty())
        && options.leaves_unchanged(&query.reverse_chains[0].source_type)?
        && storage.supports_native_reverse_chains(tenant, query)
    {
        // Only a plain terminal may bypass iterative resolution. Reuse its
        // parsing and validation; terminology expansion stays in the resolver.
        crate::search::validate_value_presence(query)?;
        let reverse = &query.reverse_chains[0];
        let level = format!("_has:{}:{}:", reverse.source_type, reverse.reference_param);
        let (mut terminal, expand) =
            prepare_reverse_terminal(storage, tenant, reverse, options, &level)?;
        // A value the implied-system check rewrites (#1395) is searched as
        // rewritten, which only the iterative path does.
        if terminal.modifier.is_none()
            && expand.is_none()
            && !narrow_terminal(
                storage,
                tenant,
                &reverse.source_type,
                &reverse.search_param,
                &mut terminal,
            )
        {
            return Ok(query.clone());
        }
    }

    let base_type = query.resource_type.clone();
    let mut id_sets: Vec<HashSet<String>> = Vec::new();

    let max_forward_depth = crate::types::ChainConfig::default().max_forward_depth;
    for param in &query.parameters {
        if param.chain.is_empty() {
            continue;
        }
        // Forward-chain depth = number of reference hops. Cap it (mirroring the
        // reverse `_has` cap) so a pathological chain can't fan out unboundedly.
        let depth = param.chain.len();
        if depth > max_forward_depth {
            return Err(crate::error::StorageError::Search(
                crate::error::SearchError::QueryParseError {
                    message: format!(
                        "forward chain depth {} exceeds the maximum of {}",
                        depth, max_forward_depth
                    ),
                },
            ));
        }
        // A chain that ends in `_has` is capped on both sides.
        let max_reverse_depth = crate::types::ChainConfig::default().max_reverse_depth;
        if let Some(has) = param.chain.last().and_then(|hop| hop.has.as_deref())
            && has.depth() > max_reverse_depth
        {
            return Err(crate::error::StorageError::Search(
                crate::error::SearchError::QueryParseError {
                    message: format!(
                        "_has nesting depth {} exceeds the maximum of {}",
                        has.depth(),
                        max_reverse_depth
                    ),
                },
            ));
        }
        // `None`: the terminal's terminology expansion failed open, and the
        // chain no longer constrains the search.
        if let Some(ids) =
            resolve_forward_chain(storage, tenant, &base_type, param, options).await?
        {
            id_sets.push(ids.into_iter().collect());
        }
    }

    let max_reverse_depth = crate::types::ChainConfig::default().max_reverse_depth;
    for reverse_chain in &query.reverse_chains {
        if reverse_chain.depth() > max_reverse_depth {
            return Err(crate::error::StorageError::Search(
                crate::error::SearchError::QueryParseError {
                    message: format!(
                        "_has nesting depth {} exceeds the maximum of {}",
                        reverse_chain.depth(),
                        max_reverse_depth
                    ),
                },
            ));
        }
        if let Some(ids) =
            resolve_reverse_chain_level(storage, tenant, &base_type, reverse_chain, options, "")
                .await?
        {
            id_sets.push(ids.into_iter().collect());
        }
    }

    // Rewrite: keep non-chained params, drop chained params + reverse chains,
    // and add an `_id` filter for the resolved base-resource ids.
    let mut rewritten = query.clone();
    rewritten.parameters.retain(|p| p.chain.is_empty());
    rewritten.reverse_chains.clear();

    // Every chain was dropped (see above): nothing left to filter on.
    if id_sets.is_empty() {
        return Ok(rewritten);
    }
    let matched_ids = intersect(id_sets);

    let id_values: Vec<SearchValue> = if matched_ids.is_empty() {
        // Sentinel that cannot match a real id, forcing an empty result.
        vec![SearchValue::eq("__chained_search_no_match__")]
    } else {
        matched_ids.iter().map(SearchValue::eq).collect()
    };
    rewritten.parameters.push(SearchParameter {
        name: "_id".to_string(),
        param_type: SearchParamType::Token,
        modifier: None,
        values: id_values,
        chain: vec![],
        components: vec![],
    });

    Ok(rewritten)
}

/// Intersects a list of id sets (`AND` across chains). An empty input means no
/// chains contributed, which should not happen here, but yields an empty set.
fn intersect(mut sets: Vec<HashSet<String>>) -> HashSet<String> {
    let mut iter = sets.drain(..);
    let mut acc = match iter.next() {
        Some(s) => s,
        None => return HashSet::new(),
    };
    for s in iter {
        acc.retain(|id| s.contains(id));
    }
    acc
}

/// The resolver's internal page size. A balance between round trips and
/// per-page memory; correctness never depends on it — [`HopPages`] and
/// [`search_all_ids`] drain every page.
const RESOLVER_PAGE: u32 = 1000;

/// Most ids one hop may collect ([`search_all_ids`]). Every hop is drained
/// whole into memory and then turned into an `_id` filter, so without a
/// ceiling one chained search, `Patient?_has:Observation:subject:status=final`
/// on a large tenant, holds every match of every hop at once. The same
/// ceiling MongoDB puts on its result id sets.
const MAX_HOP_IDS: usize = 300_000;

#[cfg(test)]
tokio::task_local! {
    static HOP_CAP_OVERRIDE: usize;
}

/// `cap`, or a lower ceiling a test installed for the duration of one future.
fn hop_cap(cap: usize) -> usize {
    #[cfg(test)]
    if let Ok(lowered) = HOP_CAP_OVERRIDE.try_with(|c| *c) {
        return lowered;
    }
    cap
}

/// The error for a hop whose matches pass its ceiling: the search is refused
/// (`422`) rather than answered from a truncated hop.
pub(crate) fn hop_too_large(count: usize, max: usize) -> StorageError {
    StorageError::Search(SearchError::TooManyResults { count, max })
}

/// The id ceiling of one hop, for a provider's
/// [`SearchProvider::search_reference_values`]: that read answers a `_has`
/// hop in one pass, without [`search_all_ids`] or [`HopPages`], so it
/// holds the ceiling itself. Read it on the calling task, before any
/// `spawn_blocking`: a test lowers it with a task-local.
pub(crate) fn max_hop_ids() -> usize {
    hop_cap(MAX_HOP_IDS)
}

/// Refuses a hop that has collected `count` ids or references, more than
/// [`max_hop_ids`]. [`search_all_ids`] bounds one search; a hop is the union
/// of several (one per chunk of the previous hop, per candidate type), and
/// this bounds the union.
fn check_hop_ids(count: usize) -> StorageResult<()> {
    let max = max_hop_ids();
    if count > max {
        return Err(hop_too_large(count, max));
    }
    Ok(())
}

/// Maximum number of reference values passed to a single intermediate hop
/// search. A backend expands a multi-value reference param into an OR of one
/// condition per value; the SQLite builder folds them with a helper that
/// parenthesizes both operands (`(X) OR (Y)`), and SQLite counts each
/// parenthesized expression as its own tree node, so every term adds ~2 to the
/// parse-tree depth — a chain wide enough to reach depth 1000 fails to prepare
/// ("Expression tree is too large", #943). 250 keeps a hop's tree near ~500
/// deep with comfortable margin, no matter how wide the intermediate set is;
/// correctness never depends on the size — the chunks' matches are unioned.
const CHAIN_VALUE_CHUNK: usize = 250;

/// Most chunk searches the reference hops of one chained parameter may issue,
/// over all of its hops and their candidate parent types. A hop is searched
/// [`CHAIN_VALUE_CHUNK`] references at a time, once per candidate parent
/// type, so [`MAX_HOP_IDS`] alone lets every hop run 1,200 of them per type.
/// This is what one hop at that ceiling takes through one parent type: such
/// a hop is bounded by its ids as before, and the budget refuses the walks
/// that several hops or several candidate types would multiply past it.
const MAX_CHAIN_FAN_OUT: usize = MAX_HOP_IDS.div_ceil(CHAIN_VALUE_CHUNK);

#[cfg(test)]
tokio::task_local! {
    static FAN_OUT_OVERRIDE: usize;
}

/// [`MAX_CHAIN_FAN_OUT`], or a lower ceiling a test installed for the
/// duration of one future.
fn max_chain_fan_out() -> usize {
    #[cfg(test)]
    if let Ok(lowered) = FAN_OUT_OVERRIDE.try_with(|c| *c) {
        return lowered;
    }
    MAX_CHAIN_FAN_OUT
}

/// The searches the reference hops of one chained parameter may still issue.
struct FanOut {
    left: usize,
}

impl FanOut {
    /// The whole budget of one chained parameter ([`MAX_CHAIN_FAN_OUT`]).
    fn new() -> Self {
        Self {
            left: max_chain_fan_out(),
        }
    }

    /// Takes the searches a hop of `values` references or ids needs across
    /// `types` candidate types, one per chunk and type. A hop that needs more
    /// than are left is refused (`422`) before any of its searches runs; the
    /// error carries the hop's width and the widest hop the budget still
    /// allowed.
    fn spend(&mut self, values: usize, types: usize) -> StorageResult<()> {
        let searches = values.div_ceil(CHAIN_VALUE_CHUNK).saturating_mul(types);
        if searches > self.left {
            let max = (self.left / types.max(1)).saturating_mul(CHAIN_VALUE_CHUNK);
            return Err(hop_too_large(values, max));
        }
        self.left -= searches;
        Ok(())
    }
}

/// Every match of one internal search, a page at a time: the caller reads
/// what it needs from a page and drops it before asking for the next, so the
/// search holds one page of resource bodies however many resources match.
///
/// The resolver's intermediate searches feed id rewrites, so letting a backend
/// apply its default page size silently truncated every hop of every chain at
/// 100 matches — both `patient.gender=female` and `=male` answered total=100
/// on a 21k-row Synthea set (#645).
struct HopPages {
    query: SearchQuery,
    offset: u32,
    seen_cursors: HashSet<String>,
    done: bool,
}

impl HopPages {
    fn new(mut query: SearchQuery) -> Self {
        // These are fresh internal queries. Leave their default sort in place
        // so each backend's cursor encodes the same order it used for the
        // first page.
        query.offset = None;
        query.cursor = None;
        Self {
            query,
            offset: 0,
            seen_cursors: HashSet::new(),
            done: false,
        }
    }

    /// The next page of matches, or `None` after the last one.
    async fn next_page<S>(
        &mut self,
        storage: &S,
        tenant: &TenantContext,
    ) -> StorageResult<Option<Vec<crate::types::StoredResource>>>
    where
        S: SearchProvider + ?Sized,
    {
        if self.done {
            return Ok(None);
        }
        let mut page = self.query.clone().with_count(RESOLVER_PAGE);
        // Cursor pages never carry an offset. The offset below is used only if
        // a provider reports more rows without supplying a cursor.
        if page.cursor.is_none() && self.offset > 0 {
            page.offset = Some(self.offset);
        }
        let result = storage.search(tenant, &page).await?;
        let got = result.resources.items.len();
        let has_next = result.has_next();
        let next_cursor = result.next_cursor().cloned();
        let items = result.resources.items;
        if !has_next {
            self.done = true;
            return Ok(Some(items));
        }
        if got == 0 {
            return Err(StorageError::Backend(
                crate::error::BackendError::Internal {
                    backend_name: "chain_resolver".to_string(),
                    message: "chain search provider returned an empty page with more results"
                        .to_string(),
                    source: None,
                },
            ));
        }
        self.offset = self.offset.checked_add(got as u32).ok_or_else(|| {
            StorageError::Backend(crate::error::BackendError::Internal {
                backend_name: "chain_resolver".to_string(),
                message: "chain search result offset overflowed".to_string(),
                source: None,
            })
        })?;
        if let Some(cursor) = next_cursor {
            if !self.seen_cursors.insert(cursor.clone()) {
                return Err(StorageError::Backend(
                    crate::error::BackendError::Internal {
                        backend_name: "chain_resolver".to_string(),
                        message: "chain search provider repeated a page cursor".to_string(),
                        source: None,
                    },
                ));
            }
            self.query.cursor = Some(cursor);
            self.query.offset = None;
        } else {
            self.query.cursor = None;
        }
        Ok(Some(items))
    }
}

/// Drains a forward hop without materializing resource bodies when the search
/// provider has an id-only path. Every id belongs to `query.resource_type`.
pub(crate) async fn search_all_ids<S>(
    storage: &S,
    tenant: &TenantContext,
    mut query: SearchQuery,
) -> StorageResult<Vec<String>>
where
    S: SearchProvider + ?Sized,
{
    let mut ids = Vec::new();
    let mut offset: u32 = 0;
    let mut seen_cursors = HashSet::new();
    query.offset = None;
    query.cursor = None;
    loop {
        let mut page = query.clone().with_count(RESOLVER_PAGE);
        if page.cursor.is_none() && offset > 0 {
            page.offset = Some(offset);
        }
        let result = storage.search_ids(tenant, &page).await?;
        let got = result.items.len();
        let has_next = result.page_info.has_next;
        let next_cursor = result.page_info.next_cursor.clone();
        ids.extend(result.items);
        let max = hop_cap(MAX_HOP_IDS);
        if ids.len() > max {
            return Err(hop_too_large(ids.len(), max));
        }
        if !has_next {
            return Ok(ids);
        }
        if got == 0 {
            return Err(StorageError::Backend(
                crate::error::BackendError::Internal {
                    backend_name: "chain_resolver".to_string(),
                    message: "chain search provider returned an empty id page with more results"
                        .to_string(),
                    source: None,
                },
            ));
        }
        offset = offset.checked_add(got as u32).ok_or_else(|| {
            StorageError::Backend(crate::error::BackendError::Internal {
                backend_name: "chain_resolver".to_string(),
                message: "chain search id offset overflowed".to_string(),
                source: None,
            })
        })?;
        if let Some(cursor) = next_cursor {
            if !seen_cursors.insert(cursor.clone()) {
                return Err(StorageError::Backend(
                    crate::error::BackendError::Internal {
                        backend_name: "chain_resolver".to_string(),
                        message: "chain search provider repeated an id page cursor".to_string(),
                        source: None,
                    },
                ));
            }
            query.cursor = Some(cursor);
            query.offset = None;
        } else {
            query.cursor = None;
        }
    }
}

/// Resolves a forward chain (e.g. `subject.organization.name=Hospital`) to a
/// set of `base_type` resource ids, walking from the deepest target back out.
///
/// Target types per hop come from an explicit `:Type` qualifier when the
/// request carried one, else from the registry's declared targets — all of
/// them: FHIR's untyped chain searches every target type, so a multi-target
/// reference like `Patient.general-practitioner` fans out to Practitioner,
/// Organization, and PractitionerRole rather than guessing one. The name
/// heuristic remains only for parameters the registry does not know.
///
/// `None` when the terminal parameter was dropped by the terminology expander
/// ([`TerminologyExpansion::Dropped`]): the chain then no longer constrains the
/// search. An error when the expander answered
/// [`TerminologyExpansion::Failed`].
async fn resolve_forward_chain<S>(
    storage: &S,
    tenant: &TenantContext,
    base_type: &str,
    param: &SearchParameter,
    options: ChainResolveOptions<'_>,
) -> StorageResult<Option<Vec<String>>>
where
    S: SearchProvider + ?Sized,
{
    let hops = &param.chain;
    if hops.is_empty() {
        return Ok(Some(Vec::new()));
    }
    if let Some(has) = hops.last().and_then(|hop| hop.has.as_deref()) {
        return resolve_forward_chain_to_has(storage, tenant, base_type, param, has, options).await;
    }
    let terminal_param = &hops[hops.len() - 1].target_param;

    // Candidate parent/target types per hop, and the terminal param's type
    // and parsed values.
    let (parent_types_per_hop, terminal_types, mut terminal, expand) = {
        let reg = storage.search_param_registry(tenant);
        let registry = reg.read();

        let (parents, current) = hop_target_types(&registry, base_type, hops);

        // Only search terminal types that define the terminal param — the
        // others cannot match. Keep the unfiltered set if that empties the
        // list (an unregistered custom param still gets a permissive try).
        let defined: Vec<String> = current
            .iter()
            .filter(|t| registry.get_param(t, terminal_param).is_some())
            .cloned()
            .collect();
        let mut terminal_types = if defined.is_empty() { current } else { defined };
        // An untyped hop over a polymorphic reference can reach target types
        // that type the terminal param differently (`Provenance?target.context`
        // is a token on Questionnaire, a reference on ChargeItem). A modifier is
        // accepted if it is valid on at least one of them, and the terminal
        // search then only covers the types that type the param that way: the
        // others contribute nothing, like the types that do not define the
        // param at all. Invalid everywhere, it is the first type's error — a
        // "needs terminology" (`501`) before an "invalid" (`400`), which is
        // what the client would get by naming the type it is valid on.
        if let Some(m) = param.modifier.as_ref() {
            let type_of = |t: &String| {
                parse_terminal_values(&registry, t, terminal_param, &param.values, Some(m), false).0
            };
            let check = |t: &String| {
                check_terminal_modifier(
                    &registry,
                    t,
                    terminal_param,
                    type_of(t),
                    Some(m),
                    || forward_chain_display(param),
                    options,
                )
            };
            if let Some(accepted) = terminal_types.iter().find(|t| check(t).is_ok()) {
                let accepted_type = type_of(accepted);
                terminal_types.retain(|t| type_of(t) == accepted_type && check(t).is_ok());
            } else if let Some(needs_terminology) = terminal_types.iter().find(|t| {
                matches!(
                    check(t),
                    Err(StorageError::Search(
                        SearchError::TerminologyRequired { .. }
                    ))
                )
            }) {
                terminal_types = vec![needs_terminology.clone()];
            }
        }
        // The chained parameter arrives typed as its *reference* hop, so its
        // values are still raw (already comma-split into the OR list). Only
        // here is the terminal param's type known, so this is where they are
        // parsed — all of them, not just the first (#1292).
        let (terminal_type, terminal_values) = parse_terminal_values(
            &registry,
            &terminal_types[0],
            terminal_param,
            &param.values,
            param.modifier.as_ref(),
            false,
        );
        // Likewise the modifier: a chained parameter's modifier belongs to the
        // terminal param, and only now can it be checked against that type.
        let expand = check_terminal_modifier(
            &registry,
            &terminal_types[0],
            terminal_param,
            terminal_type,
            param.modifier.as_ref(),
            || forward_chain_display(param),
            options,
        )?;
        let terminal = TerminalSearch {
            param_type: terminal_type,
            modifier: param.modifier.clone(),
            values: terminal_values,
        };
        (parents, terminal_types, terminal, expand)
    };
    if let Some(expander) = expand {
        // The values were split into their OR alternatives by the query
        // builder; the expander takes the value as the client wrote it.
        let raw = param
            .values
            .iter()
            .map(|v| v.value.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let expanded = expand_terminal(
            storage,
            tenant,
            expander,
            &terminal_types[0],
            terminal_param,
            &forward_chain_display(param),
            &raw,
            &mut terminal,
        )
        .await?;
        if !expanded {
            return Ok(None);
        }
    }

    // Deepest hop: search each candidate terminal type, union the refs.
    let mut terminal_queries = Vec::with_capacity(terminal_types.len());
    for terminal_target in &terminal_types {
        // The implied system of a `code` element is the terminal type's (#1395).
        let mut terminal = terminal.clone();
        narrow_terminal(
            storage,
            tenant,
            terminal_target,
            terminal_param,
            &mut terminal,
        );
        let terminal_query = SearchQuery::new(terminal_target).with_parameter(SearchParameter {
            name: terminal_param.clone(),
            param_type: terminal.param_type,
            // Set on the terminal search itself, so every check a backend runs
            // on a direct `name:exact` / `birthdate:missing` sees this one too.
            modifier: terminal.modifier,
            values: terminal.values,
            chain: vec![],
            components: vec![],
        });
        terminal_queries.push((terminal_target.clone(), terminal_query));
    }
    let mut current_refs: Vec<String> = Vec::new();
    for (terminal_target, terminal_query) in options.confine_candidates(terminal_queries)? {
        let ids = search_all_ids(storage, tenant, terminal_query).await?;
        current_refs.extend(ids.into_iter().map(|id| format!("{terminal_target}/{id}")));
        check_hop_ids(current_refs.len())?;
    }
    if current_refs.is_empty() {
        return Ok(Some(Vec::new()));
    }

    walk_back_out(
        storage,
        tenant,
        hops,
        &parent_types_per_hop,
        current_refs,
        options,
        FanOut::new(),
    )
    .await
    .map(Some)
}

/// Resolves a forward chain that ends in `_has` (`patient._has:Group:member:_id`,
/// R5): the `_has` selects the resources of each candidate target type of the
/// last hop, as a top-level `_has` on that type would, and the chain is then
/// walked back out from them as from a terminal search's matches.
///
/// `None` when the `_has` terminal was dropped by the terminology expander.
async fn resolve_forward_chain_to_has<S>(
    storage: &S,
    tenant: &TenantContext,
    base_type: &str,
    param: &SearchParameter,
    has: &ReverseChainedParameter,
    options: ChainResolveOptions<'_>,
) -> StorageResult<Option<Vec<String>>>
where
    S: SearchProvider + ?Sized,
{
    let hops = &param.chain;
    let (parent_types_per_hop, terminal_types) = {
        let reg = storage.search_param_registry(tenant);
        let registry = reg.read();
        hop_target_types(&registry, base_type, hops)
    };
    // The chain as written before its `_has`, so an error on the `_has`
    // terminal names the whole key: `patient._has:Group:member:_id`.
    let mut outer = String::new();
    for hop in hops {
        outer.push_str(&hop.reference_param);
        if let Some(t) = &hop.target_type {
            outer.push(':');
            outer.push_str(t);
        }
        outer.push('.');
    }

    // One `_has` search for every candidate target type: an untyped,
    // polymorphic last hop (`Observation?subject._has:…`) would otherwise run
    // it, and any terminology expansion of its terminal, once per type.
    let targets: Vec<&str> = terminal_types.iter().map(String::as_str).collect();
    let Some(referenced) =
        resolve_reverse_chain_references(storage, tenant, &targets, has, options, &outer).await?
    else {
        return Ok(None);
    };
    // The last hop's candidate types are searched (by id) too, so they are
    // judged like any other hop.
    let admitted = options.confine_candidates(
        terminal_types
            .iter()
            .map(|t| (t.clone(), SearchQuery::new(t)))
            .collect(),
    )?;
    let mut current_refs: Vec<String> = Vec::new();
    let mut fan_out = FanOut::new();
    for (target, ids) in terminal_types.iter().zip(referenced) {
        let Some((_, scope)) = admitted.iter().find(|(t, _)| t == target) else {
            continue;
        };
        // The `_has` yields the ids its sources *refer to*. Only those of
        // resources that exist are reached by the chain, as a terminal
        // search's matches are and a top-level `_has`'s final search is.
        let live = existing_ids(storage, tenant, scope, ids, &mut fan_out).await?;
        current_refs.extend(live.into_iter().map(|id| format!("{target}/{id}")));
    }
    if current_refs.is_empty() {
        return Ok(Some(Vec::new()));
    }

    walk_back_out(
        storage,
        tenant,
        hops,
        &parent_types_per_hop,
        current_refs,
        options,
        fan_out,
    )
    .await
    .map(Some)
}

/// The distinct ids among `ids` of resources that exist in the tenant and
/// match `scope` (a query on their type that the hop guard may have narrowed),
/// read without resource bodies, `CHAIN_VALUE_CHUNK` ids per search. The
/// searches are taken from `fan_out`.
async fn existing_ids<S>(
    storage: &S,
    tenant: &TenantContext,
    scope: &SearchQuery,
    ids: Vec<String>,
    fan_out: &mut FanOut,
) -> StorageResult<Vec<String>>
where
    S: SearchProvider + ?Sized,
{
    let mut seen: HashSet<String> = HashSet::new();
    let ids: Vec<String> = ids
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect();
    fan_out.spend(ids.len(), 1)?;
    let mut live = Vec::new();
    for chunk in ids.chunks(CHAIN_VALUE_CHUNK) {
        let query = scope.clone().with_parameter(SearchParameter {
            name: "_id".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: chunk.iter().map(SearchValue::eq).collect(),
            chain: vec![],
            components: vec![],
        });
        live.extend(search_all_ids(storage, tenant, query).await?);
    }
    Ok(live)
}

/// The candidate types each hop of a forward chain starts from, and the
/// candidate types its last hop reaches.
///
/// A hop starts only from the types that define its reference parameter: the
/// others cannot refer to anything through it, and behind an untyped hop over
/// an any-type reference (`Provenance?target.patient.…`) they are nearly
/// every resource type, each of which would be searched once per chunk
/// (#3554). When none defines it the unfiltered set is kept, so an
/// unregistered custom parameter still gets a permissive try, as the terminal
/// parameter does.
fn hop_target_types(
    registry: &SearchParameterRegistry,
    base_type: &str,
    hops: &[ChainedParameter],
) -> (Vec<Vec<String>>, Vec<String>) {
    let mut parents: Vec<Vec<String>> = Vec::with_capacity(hops.len());
    let mut current: Vec<String> = vec![base_type.to_string()];
    for hop in hops {
        let defined: Vec<String> = current
            .iter()
            .filter(|t| registry.get_param(t, &hop.reference_param).is_some())
            .cloned()
            .collect();
        if !defined.is_empty() {
            current = defined;
        }
        parents.push(current.clone());
        current = match &hop.target_type {
            Some(t) => vec![t.clone()],
            None => {
                let mut targets: Vec<String> = Vec::new();
                for parent in &current {
                    if let Some(def) = registry.get_param(parent, &hop.reference_param) {
                        for t in def.target.as_deref().unwrap_or_default() {
                            if !targets.contains(t) {
                                targets.push(t.clone());
                            }
                        }
                    }
                }
                if targets.is_empty() {
                    vec![infer_target_type(&hop.reference_param)]
                } else {
                    targets
                }
            }
        };
    }
    (parents, current)
}

/// Walks a forward chain back out from `current_refs`, the `Type/id`
/// references its last hop reached: for each reference hop, finds the parents
/// pointing at the refs, across every candidate parent type. Returns the ids
/// of the chain's base type.
///
/// Every hop takes its searches from `fan_out`, so the walk as a whole issues
/// no more than the chained parameter's budget and a hop too wide for what is
/// left is refused before it is searched.
async fn walk_back_out<S>(
    storage: &S,
    tenant: &TenantContext,
    hops: &[ChainedParameter],
    parent_types_per_hop: &[Vec<String>],
    mut current_refs: Vec<String>,
    options: ChainResolveOptions<'_>,
    mut fan_out: FanOut,
) -> StorageResult<Vec<String>>
where
    S: SearchProvider + ?Sized,
{
    for i in (0..hops.len()).rev() {
        let ref_param = &hops[i].reference_param;
        // Search the refs in chunks. A backend renders a multi-value reference
        // param as an OR of one condition per value, which nests one level per
        // term; past ~1000 terms SQLite refuses to prepare the statement
        // ("Expression tree is too large", #943). Chunking bounds the per-query
        // term count regardless of how wide the intermediate set is; the union
        // of the chunks is the same parent set. Dedup between chunks so a parent
        // referencing refs in two chunks does not inflate the next hop.
        let mut seen: HashSet<String> = HashSet::new();
        let mut next_refs: Vec<String> = Vec::new();
        // Each candidate parent type is judged once, as an empty query on it,
        // and that (possibly narrowed) query is the base of every chunk.
        let parents = options.confine_candidates(
            parent_types_per_hop[i]
                .iter()
                .map(|t| (t.clone(), SearchQuery::new(t)))
                .collect(),
        )?;
        fan_out.spend(current_refs.len(), parents.len())?;
        for (parent_type, scope) in &parents {
            for chunk in current_refs.chunks(CHAIN_VALUE_CHUNK) {
                let values: Vec<SearchValue> = chunk.iter().map(SearchValue::eq).collect();
                let query = scope.clone().with_parameter(SearchParameter {
                    name: ref_param.clone(),
                    param_type: SearchParamType::Reference,
                    modifier: None,
                    values,
                    chain: vec![],
                    components: vec![],
                });
                let ids = search_all_ids(storage, tenant, query).await?;
                for id in ids {
                    let r = if i == 0 {
                        id
                    } else {
                        format!("{parent_type}/{id}")
                    };
                    if seen.insert(r.clone()) {
                        next_refs.push(r);
                    }
                }
                check_hop_ids(next_refs.len())?;
            }
        }
        current_refs = next_refs;
        if current_refs.is_empty() {
            return Ok(Vec::new());
        }
    }

    Ok(current_refs)
}

/// Resolves a reverse chain (`_has:Source:refParam:searchParam=value`) to a set
/// of `base_type` ids by finding matching source resources and collecting the
/// references they make to `base_type`.
///
/// Nested `_has` (`_has:Source:refParam:_has:...`) is resolved recursively: the
/// inner chain selects the qualifying `Source` resources by id, then this level
/// collects the references those resources make to `base_type`.
///
/// This is one level of that recursion. `outer` is the part of the key written
/// before this level — `_has:Encounter:subject:` for the inner level of
/// `_has:Encounter:subject:_has:Observation:encounter:code` — so an error on
/// the terminal parameter can name the whole key, not just its last level.
///
/// `None` when the terminal parameter was dropped by the terminology expander
/// ([`TerminologyExpansion::Dropped`]), at this level or a nested one: the
/// whole `_has` then no longer constrains the search. An error when the
/// expander answered [`TerminologyExpansion::Failed`] at any level.
async fn resolve_reverse_chain_level<S>(
    storage: &S,
    tenant: &TenantContext,
    base_type: &str,
    reverse_chain: &ReverseChainedParameter,
    options: ChainResolveOptions<'_>,
    outer: &str,
) -> StorageResult<Option<Vec<String>>>
where
    S: SearchProvider + ?Sized,
{
    Ok(resolve_reverse_chain_references(
        storage,
        tenant,
        &[base_type],
        reverse_chain,
        options,
        outer,
    )
    .await?
    .map(|mut ids| ids.pop().unwrap_or_default()))
}

/// [`resolve_reverse_chain_level`] for several base types at once, from one
/// search of the source resources: the ids each of `base_types` is referred
/// to by, in the order of `base_types`.
async fn resolve_reverse_chain_references<S>(
    storage: &S,
    tenant: &TenantContext,
    base_types: &[&str],
    reverse_chain: &ReverseChainedParameter,
    options: ChainResolveOptions<'_>,
    outer: &str,
) -> StorageResult<Option<Vec<Vec<String>>>>
where
    S: SearchProvider + ?Sized,
{
    // This level as written, less what follows the reference parameter.
    let level = format!(
        "{outer}_has:{}:{}:",
        reverse_chain.source_type, reverse_chain.reference_param
    );
    // Build a query selecting the matching `source_type` resources.
    let source_query = if let Some(inner) = &reverse_chain.nested {
        // Nested: the inner chain decides which source resources qualify. Its
        // base type is *this* level's source type.
        let Some(inner_ids) = Box::pin(resolve_reverse_chain_level(
            storage,
            tenant,
            &reverse_chain.source_type,
            inner,
            options,
            &level,
        ))
        .await?
        else {
            return Ok(None);
        };
        if inner_ids.is_empty() {
            return Ok(Some(vec![Vec::new(); base_types.len()]));
        }
        SearchQuery::new(&reverse_chain.source_type).with_parameter(SearchParameter {
            name: "_id".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: inner_ids.iter().map(SearchValue::eq).collect(),
            chain: vec![],
            components: vec![],
        })
    } else {
        // Terminal: match source resources by `search_param=value`. A `_has`
        // carries its value as one raw string, so the OR list is split here
        // too, then parsed for the terminal param's type (#1292).
        //
        // A modifier on the terminal (`code:not`) applies to the terminal
        // search as it would to a direct one (#1302).
        let search_param = reverse_chain.search_param.as_str();
        let (mut terminal, expand) =
            prepare_reverse_terminal(storage, tenant, reverse_chain, options, &level)?;
        if let Some(expander) = expand {
            let raw_value = reverse_chain
                .value
                .as_ref()
                .map_or("", |v| v.value.as_str());
            let expanded = expand_terminal(
                storage,
                tenant,
                expander,
                &reverse_chain.source_type,
                search_param,
                &format!("{level}{search_param}"),
                raw_value,
                &mut terminal,
            )
            .await?;
            if !expanded {
                return Ok(None);
            }
        }
        narrow_terminal(
            storage,
            tenant,
            &reverse_chain.source_type,
            search_param,
            &mut terminal,
        );
        SearchQuery::new(&reverse_chain.source_type).with_parameter(SearchParameter {
            name: search_param.to_string(),
            param_type: terminal.param_type,
            modifier: terminal.modifier,
            values: terminal.values,
            chain: vec![],
            components: vec![],
        })
    };

    // The source resources are a hop of their own: judged, and narrowed to
    // what the caller may see, before they decide anything.
    let mut source_query = source_query;
    options.confine_hop(&mut source_query)?;

    let mut ids: Vec<Vec<String>> = vec![Vec::new(); base_types.len()];
    let mut keep = |reference: &str| {
        if let Some((ref_type, ref_id)) = reference.split_once('/') {
            if let Some(i) = base_types.iter().position(|t| *t == ref_type) {
                ids[i].push(ref_id.to_string());
            }
        }
    };

    // One pass over the search index when the provider has it (#1930):
    // draining a wide source hop page by page re-evaluates its whole filter
    // for every page.
    if let Some(references) = storage
        .search_reference_values(tenant, &source_query, &reverse_chain.reference_param)
        .await?
    {
        // The provider holds the ceiling as it reads; this is for one that
        // does not.
        check_hop_ids(references.len())?;
        references.iter().for_each(|reference| keep(reference));
        return Ok(Some(ids));
    }

    // `_has` extracts `Reference` values only, which do not depend on the
    // FHIR version; the version decides only which dates are `instant`s.
    let extractor = SearchParameterExtractor::new(
        storage.search_param_registry(tenant),
        FhirVersion::default_enabled(),
    );
    // The hop keeps the distinct references of its sources, as the index read
    // above does, and each page of sources only while it is read: the ceiling
    // is on those references, however many resources carry them.
    let mut seen: HashSet<String> = HashSet::new();
    let mut pages = HopPages::new(source_query);
    while let Some(page) = pages.next_page(storage, tenant).await? {
        for resource in &page {
            let refs = extract_references(
                &extractor,
                storage,
                tenant,
                resource,
                &reverse_chain.reference_param,
            );
            for reference in refs {
                if seen.contains(&reference) {
                    continue;
                }
                keep(&reference);
                seen.insert(reference);
                check_hop_ids(seen.len())?;
            }
        }
    }
    Ok(Some(ids))
}

/// Prepares one terminal without searching, shared by the iterative resolver
/// and the optional native path. Parsing and modifier errors remain identical.
fn prepare_reverse_terminal<'a, S>(
    storage: &S,
    tenant: &TenantContext,
    reverse_chain: &ReverseChainedParameter,
    options: ChainResolveOptions<'a>,
    level: &str,
) -> StorageResult<(TerminalSearch, Option<&'a dyn TerminologyExpander>)>
where
    S: SearchProvider + ?Sized,
{
    let raw: Vec<SearchValue> = reverse_chain.value.iter().cloned().collect();
    let search_param = reverse_chain.search_param.as_str();
    // The modifier has a field of its own; one left in the name would make the
    // terminal an unknown parameter, searched by the shape of its value.
    if search_param.contains(':') {
        return Err(query_error(format!(
            "_has parameter '{level}{search_param}' carries its modifier in the parameter \
             name; set ReverseChainedParameter::modifier instead"
        )));
    }
    let modifier = reverse_chain.modifier.clone();
    let (terminal, expand) = {
        let reg = storage.search_param_registry(tenant);
        let registry = reg.read();
        let (search_param_type, values) = parse_terminal_values(
            &registry,
            &reverse_chain.source_type,
            search_param,
            &raw,
            modifier.as_ref(),
            true,
        );
        let expand = check_terminal_modifier(
            &registry,
            &reverse_chain.source_type,
            search_param,
            search_param_type,
            modifier.as_ref(),
            || format!("{level}{search_param}"),
            options,
        )?;
        let terminal = TerminalSearch {
            param_type: search_param_type,
            modifier,
            values,
        };
        (terminal, expand)
    };
    Ok((terminal, expand))
}

/// Parses the values of a chain's terminal parameter exactly as a direct search
/// on that parameter would, via [`parse_typed_values`]: a comparator prefix is
/// split off for date/number/quantity terminals only, so `birthdate=ge1980` is a
/// comparison while `family=Lee` stays the literal "Lee".
///
/// `values` are raw — the query builder cannot type them, since it only knows
/// the reference hop. Forward-chain values arrive already split into their OR
/// alternatives (and unescaped), so `split_commas` is false for them; a `_has`
/// value arrives as a single unsplit string, so it is split here.
///
/// A value that already carries a non-`eq` prefix was parsed by the caller
/// (programmatic queries, or an unregistered reference hop whose date-shaped
/// value the type heuristic claimed) and is passed through untouched.
///
/// With the `:missing` modifier the value is the boolean `true` / `false`
/// whatever the parameter's type, so it is neither prefix-parsed nor split.
fn parse_terminal_values(
    registry: &SearchParameterRegistry,
    resource_type: &str,
    param_name: &str,
    values: &[SearchValue],
    modifier: Option<&SearchModifier>,
    split_commas: bool,
) -> (SearchParamType, Vec<SearchValue>) {
    if matches!(modifier, Some(SearchModifier::Missing))
        || values.iter().any(|v| v.prefix != SearchPrefix::Eq)
    {
        let param_type = resolve_param_type(registry, resource_type, param_name, values);
        return (param_type, values.to_vec());
    }
    let raw_values: Vec<String> = values
        .iter()
        .flat_map(|v| {
            if split_commas {
                split_unescaped_commas(&v.value)
            } else {
                vec![v.value.clone()]
            }
        })
        .collect();
    parse_typed_values(registry, resource_type, param_name, &raw_values)
}

/// Rejects a modifier the terminal parameter cannot take, with the same checks
/// — in the same order, and with the same wording — a direct search on it gets:
///
/// * one the parameter's type does not define ([`validate_modifier`]), which
///   the REST layer maps to a `400`. Checked first, as the REST handler does
///   for a direct parameter: `name:in` is a client error whether or not there
///   is a terminology server to ask (#1339);
/// * one that is valid but needs a terminology server the caller does not have
///   ([`param_requires_terminology`]), which the REST layer maps to a `501`.
///   `:not-in` is always that: negated value-set membership cannot be turned
///   into a token list, so a terminology server does not help.
///
/// Returns the caller's terminology expander when the modifier is valid, needs
/// one and there is one: the terminal's value is then to be expanded with
/// [`expand_terminal`] — once the registry guard this runs under is released.
///
/// `display` names the parameter as the client wrote it, less the modifier —
/// the whole chain or `_has` key, every level of a nested one. Both errors
/// carry it: the terminal parameter's own name alone does not tell the client
/// which part of the request was wrong.
fn check_terminal_modifier<'a>(
    registry: &SearchParameterRegistry,
    resource_type: &str,
    param_name: &str,
    param_type: SearchParamType,
    modifier: Option<&SearchModifier>,
    display: impl Fn() -> String,
    options: ChainResolveOptions<'a>,
) -> StorageResult<Option<&'a dyn TerminologyExpander>> {
    let Some(m) = modifier else {
        return Ok(None);
    };
    validate_modifier(registry, resource_type, param_name, param_type, m)
        .map_err(|message| query_error(format!("{message} (in '{}:{m}')", display())))?;
    if !param_requires_terminology(registry, resource_type, param_name, m) {
        return Ok(None);
    }
    match options.terminology {
        Some(expander) if *m != SearchModifier::NotIn => Ok(Some(expander)),
        _ => Err(StorageError::Search(SearchError::TerminologyRequired {
            modifier: m.to_string(),
            param: display(),
        })),
    }
}

/// Rewrites the terminal's `system|code` values that name another system than
/// the one implied for a `code` element on `resource_type` into values that
/// match nothing, as a direct search does (#1395). Call it after terminology
/// expansion. Returns whether any value was rewritten.
fn narrow_terminal<S>(
    storage: &S,
    tenant: &TenantContext,
    resource_type: &str,
    param_name: &str,
    terminal: &mut TerminalSearch,
) -> bool
where
    S: SearchProvider + ?Sized,
{
    let reg = storage.search_param_registry(tenant);
    let registry = reg.read();
    narrow_implied_code_systems(
        &registry,
        resource_type,
        param_name,
        terminal.param_type,
        terminal.modifier.as_ref(),
        &mut terminal.values,
    )
}

/// The terminal search of a chain: what is searched for on the terminal
/// parameter.
#[derive(Clone)]
struct TerminalSearch {
    param_type: SearchParamType,
    modifier: Option<SearchModifier>,
    values: Vec<SearchValue>,
}

/// Expands the terminology-backed modifier of `terminal` through `expander`,
/// turning it into the plain token search a direct `code:in` becomes: the
/// expansion is parsed like any terminal value. `raw` is the value as the
/// client wrote it; `display` the parameter as the client wrote it, less the
/// modifier — the whole chain or `_has` key — which the expander is given and
/// the error names. Returns false when the expander dropped the parameter,
/// and an error naming the parameter when the expansion failed and the caller
/// wants the search refused ([`TerminologyExpansion::Failed`]).
#[allow(clippy::too_many_arguments)]
async fn expand_terminal<S>(
    storage: &S,
    tenant: &TenantContext,
    expander: &dyn TerminologyExpander,
    resource_type: &str,
    param_name: &str,
    display: &str,
    raw: &str,
    terminal: &mut TerminalSearch,
) -> StorageResult<bool>
where
    S: SearchProvider + ?Sized,
{
    let Some(modifier) = terminal.modifier.clone() else {
        return Ok(true);
    };
    match expander.expand(display, &modifier, raw).await {
        TerminologyExpansion::Tokens(tokens) => {
            let reg = storage.search_param_registry(tenant);
            let registry = reg.read();
            let (param_type, values) = parse_terminal_values(
                &registry,
                resource_type,
                param_name,
                &[SearchValue::eq(tokens)],
                None,
                true,
            );
            *terminal = TerminalSearch {
                param_type,
                modifier: None,
                values,
            };
            Ok(true)
        }
        TerminologyExpansion::Unchanged => Ok(true),
        TerminologyExpansion::Dropped => Ok(false),
        TerminologyExpansion::Failed(reason) => Err(query_error(format!(
            "terminology expansion failed for '{display}:{modifier}={raw}': {reason}"
        ))),
    }
}

/// A forward chain as the client wrote it, less the terminal modifier:
/// `subject:Patient.general-practitioner.name`.
fn forward_chain_display(param: &SearchParameter) -> String {
    let mut path = String::new();
    for hop in &param.chain {
        path.push_str(&hop.reference_param);
        if let Some(t) = &hop.target_type {
            path.push(':');
            path.push_str(t);
        }
        path.push('.');
    }
    if let Some(last) = param.chain.last() {
        path.push_str(&last.target_param);
    }
    path
}

fn query_error(message: String) -> StorageError {
    StorageError::Search(SearchError::QueryParseError { message })
}

/// Extracts reference values for `search_param` from a resource, using the
/// registry's FHIRPath expression when the parameter is registered.
fn extract_references<S>(
    extractor: &SearchParameterExtractor,
    storage: &S,
    tenant: &TenantContext,
    resource: &crate::types::StoredResource,
    search_param: &str,
) -> Vec<String>
where
    S: SearchProvider + ?Sized,
{
    let content = resource.content();
    let resource_type = resource.resource_type();

    let registered = {
        let reg = storage.search_param_registry(tenant);
        let registry = reg.read();
        registry
            .get_param(resource_type, search_param)
            .or_else(|| registry.get_param("Resource", search_param))
    };

    if let Some(param_def) = registered {
        if let Ok(values) = extractor.extract_for_param(content, &param_def) {
            return values
                .into_iter()
                .filter_map(|v| match v.value {
                    IndexValue::Reference { reference, .. } => Some(reference),
                    _ => None,
                })
                .collect();
        }
    }
    Vec::new()
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use crate::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
    use crate::core::{ResourceStorage, SearchResult};
    use crate::tenant::{TenantId, TenantPermissions};
    use crate::types::{ChainedParameter, Page, PageInfo, StoredResource};
    use helios_fhir::FhirVersion;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::Mutex;

    struct ScriptedPages {
        pages: Mutex<VecDeque<Page<String>>>,
        calls: Mutex<Vec<(Option<String>, Option<u32>)>>,
    }

    impl ScriptedPages {
        fn new(pages: Vec<Page<String>>) -> Self {
            Self {
                pages: Mutex::new(pages.into()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn next_page(&self, query: &SearchQuery) -> Page<String> {
            self.calls
                .lock()
                .unwrap()
                .push((query.cursor.clone(), query.offset));
            self.pages
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected page")
        }
    }

    #[async_trait::async_trait]
    impl ResourceStorage for ScriptedPages {
        fn backend_name(&self) -> &'static str {
            "scripted"
        }

        async fn create(
            &self,
            _: &TenantContext,
            _: &str,
            _: serde_json::Value,
            _: FhirVersion,
        ) -> StorageResult<StoredResource> {
            unreachable!()
        }

        async fn create_or_update(
            &self,
            _: &TenantContext,
            _: &str,
            _: &str,
            _: serde_json::Value,
            _: FhirVersion,
        ) -> StorageResult<(StoredResource, bool)> {
            unreachable!()
        }

        async fn read(
            &self,
            _: &TenantContext,
            _: &str,
            _: &str,
        ) -> StorageResult<Option<StoredResource>> {
            unreachable!()
        }

        async fn update(
            &self,
            _: &TenantContext,
            _: &StoredResource,
            _: serde_json::Value,
        ) -> StorageResult<StoredResource> {
            unreachable!()
        }

        async fn delete(&self, _: &TenantContext, _: &str, _: &str) -> StorageResult<()> {
            unreachable!()
        }

        async fn count(&self, _: &TenantContext, _: Option<&str>) -> StorageResult<u64> {
            unreachable!()
        }
    }

    #[async_trait::async_trait]
    impl SearchProvider for ScriptedPages {
        async fn search(
            &self,
            tenant: &TenantContext,
            query: &SearchQuery,
        ) -> StorageResult<SearchResult> {
            let resources = self.next_page(query).map(|id| {
                StoredResource::new(
                    query.resource_type.clone(),
                    id.clone(),
                    tenant.tenant_id().clone(),
                    json!({ "resourceType": query.resource_type, "id": id }),
                    FhirVersion::default(),
                )
            });
            Ok(SearchResult::new(resources))
        }

        async fn search_ids(
            &self,
            _: &TenantContext,
            query: &SearchQuery,
        ) -> StorageResult<Page<String>> {
            Ok(self.next_page(query))
        }

        async fn search_count(&self, _: &TenantContext, _: &SearchQuery) -> StorageResult<u64> {
            unreachable!()
        }

        fn search_param_registry(
            &self,
            _: &TenantContext,
        ) -> std::sync::Arc<parking_lot::RwLock<SearchParameterRegistry>> {
            unreachable!()
        }
    }

    fn scripted_page(ids: &[&str], next_cursor: Option<&str>, has_next: bool) -> Page<String> {
        Page::new(
            ids.iter().map(|id| (*id).to_string()).collect(),
            PageInfo {
                next_cursor: next_cursor.map(str::to_string),
                previous_cursor: None,
                total: None,
                has_next,
                has_previous: false,
            },
        )
    }

    /// Every match of `query`, across every page, bodies and all.
    async fn search_all_pages<S>(
        storage: &S,
        tenant: &TenantContext,
        query: SearchQuery,
    ) -> StorageResult<Vec<StoredResource>>
    where
        S: SearchProvider + ?Sized,
    {
        let mut pages = HopPages::new(query);
        let mut items = Vec::new();
        while let Some(page) = pages.next_page(storage, tenant).await? {
            items.extend(page);
        }
        Ok(items)
    }

    async fn drain_scripted(storage: &ScriptedPages, ids_only: bool) -> StorageResult<Vec<String>> {
        let mut query = SearchQuery::new("Patient");
        query.cursor = Some("external".to_string());
        query.offset = Some(99);
        if ids_only {
            search_all_ids(storage, &tenant(), query).await
        } else {
            search_all_pages(storage, &tenant(), query)
                .await
                .map(|resources| {
                    resources
                        .into_iter()
                        .map(|resource| resource.id().to_string())
                        .collect()
                })
        }
    }

    #[tokio::test]
    async fn internal_pages_use_offset_only_when_provider_has_no_cursor() {
        for ids_only in [false, true] {
            let storage = ScriptedPages::new(vec![
                scripted_page(&["a"], None, true),
                scripted_page(&["b"], None, false),
            ]);
            assert_eq!(
                drain_scripted(&storage, ids_only).await.unwrap(),
                ["a", "b"]
            );
            assert_eq!(
                *storage.calls.lock().unwrap(),
                [(None, None), (None, Some(1))]
            );
        }
    }

    #[tokio::test]
    async fn internal_pages_reject_empty_continuations() {
        for ids_only in [false, true] {
            let storage = ScriptedPages::new(vec![scripted_page(&[], None, true)]);
            let error = drain_scripted(&storage, ids_only).await.unwrap_err();
            assert!(error.to_string().contains("empty"), "{error}");
            assert_eq!(*storage.calls.lock().unwrap(), [(None, None)]);
        }
    }

    #[tokio::test]
    async fn internal_pages_reject_repeated_cursors() {
        for ids_only in [false, true] {
            let storage = ScriptedPages::new(vec![
                scripted_page(&["a"], Some("same"), true),
                scripted_page(&["b"], Some("same"), true),
            ]);
            let error = drain_scripted(&storage, ids_only).await.unwrap_err();
            assert!(error.to_string().contains("repeated"), "{error}");
            assert_eq!(
                *storage.calls.lock().unwrap(),
                [(None, None), (Some("same".to_string()), None)]
            );
        }
    }

    fn backend() -> SqliteBackend {
        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("data"))
            .unwrap();
        let config = SqliteBackendConfig {
            data_dir: Some(data_dir),
            ..Default::default()
        };
        let b = SqliteBackend::with_config(":memory:", config).unwrap();
        b.init_schema().unwrap();
        b
    }

    async fn seed(b: &SqliteBackend, tenant: &TenantContext) {
        for (id, family) in [("smith", "Smith"), ("jones", "Jones")] {
            b.create(
                tenant,
                "Patient",
                json!({ "resourceType": "Patient", "id": id, "name": [{ "family": family }] }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        }
        b.create(
            tenant,
            "Observation",
            json!({ "resourceType": "Observation", "id": "o1", "status": "final",
                    "subject": { "reference": "Patient/smith" },
                    "code": { "coding": [{ "system": "http://loinc.org", "code": "8867-4" }] } }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
        b.create(
            tenant,
            "Observation",
            json!({ "resourceType": "Observation", "id": "o2", "status": "final",
                    "subject": { "reference": "Patient/jones" } }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    }

    fn tenant() -> TenantContext {
        TenantContext::new(TenantId::new("t"), TenantPermissions::full_access())
    }

    fn assert_positive_id_rewrite(query: &SearchQuery, expected_ids: &[&str]) {
        let id_params: Vec<&SearchParameter> = query
            .parameters
            .iter()
            .filter(|parameter| parameter.name == "_id")
            .collect();
        assert_eq!(id_params.len(), 1, "the chain rewrite adds one _id filter");

        let id_param = id_params[0];
        assert_eq!(id_param.modifier, None, "the _id rewrite is positive");
        assert!(id_param.chain.is_empty());
        assert!(
            id_param
                .values
                .iter()
                .all(|value| value.prefix == SearchPrefix::Eq),
            "every rewritten _id value is an equality"
        );

        let mut actual: Vec<&str> = id_param
            .values
            .iter()
            .map(|value| value.value.as_str())
            .collect();
        actual.sort_unstable();
        let mut expected = expected_ids.to_vec();
        expected.sort_unstable();
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn forward_chain_subject_name() {
        let b = backend();
        let t = tenant();
        seed(&b, &t).await;

        // Observation?subject.name=Smith
        let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "subject".to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![SearchValue::eq("Smith")],
            chain: vec![ChainedParameter {
                reference_param: "subject".to_string(),
                target_type: Some("Patient".to_string()),
                target_param: "name".to_string(),
                has: None,
            }],
            components: vec![],
        });

        let rewritten = resolve_chains(&b, &t, &query).await.unwrap();
        assert_positive_id_rewrite(&rewritten, &["o1"]);
        let result = b.search(&t, &rewritten).await.unwrap();
        let ids: Vec<String> = result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect();
        assert_eq!(ids, vec!["o1"], "only Smith's observation matches");
    }

    /// #2501: the hop guard sees every hop the resolver runs and decides it.
    /// A guard that narrows a hop (here, to one patient's Observations) changes
    /// what a `_has` finds; one that refuses a hop's only type refuses the
    /// search; one that refuses some candidates of a polymorphic hop leaves the
    /// others to answer.
    #[tokio::test]
    async fn the_hop_guard_judges_every_hop() {
        struct Guard;
        impl ChainHopGuard for Guard {
            fn confine_hop(&self, query: &mut SearchQuery) -> StorageResult<()> {
                match query.resource_type.as_str() {
                    // Only p1's own Observations.
                    "Observation" => {
                        query.compartment = Some(crate::types::CompartmentMembership {
                            params: vec!["subject".into()],
                            reference: "Patient/p1".into(),
                        });
                        Ok(())
                    }
                    "Practitioner" | "Location" => {
                        Err(StorageError::Search(SearchError::ChainHopRefused {
                            message: format!("no {}", query.resource_type),
                        }))
                    }
                    _ => Ok(()),
                }
            }
        }
        let b = backend();
        let t = tenant();
        for (resource_type, body) in [
            (
                "Patient",
                json!({"resourceType": "Patient", "id": "p1", "name": [{"family": "One"}]}),
            ),
            ("Patient", json!({"resourceType": "Patient", "id": "p2"})),
            (
                "Location",
                json!({"resourceType": "Location", "id": "l1", "name": "One"}),
            ),
            (
                "Practitioner",
                json!({"resourceType": "Practitioner", "id": "pr1"}),
            ),
            (
                "Observation",
                json!({"resourceType": "Observation", "id": "o-leak",
                "status": "final", "code": {"coding": [{"code": "LEAK-1"}]},
                "subject": {"reference": "Patient/p2"},
                "focus": [{"reference": "Patient/p1"}]}),
            ),
            (
                "Observation",
                json!({"resourceType": "Observation", "id": "o1",
                "status": "final", "code": {"coding": [{"code": "X"}]},
                "subject": {"reference": "Patient/p1"},
                "performer": [{"reference": "Practitioner/pr1"}]}),
            ),
            (
                "Observation",
                json!({"resourceType": "Observation", "id": "o-location",
                "status": "final", "code": {"coding": [{"code": "X"}]},
                "subject": {"reference": "Location/l1"}}),
            ),
        ] {
            b.create(&t, resource_type, body, FhirVersion::default())
                .await
                .unwrap();
        }
        let guarded = ChainResolveOptions {
            hop_guard: Some(&Guard),
            ..Default::default()
        };
        let ids_of = |query: SearchQuery, options: ChainResolveOptions<'static>| {
            let (b, t) = (&b, &t);
            async move {
                let rewritten = resolve_chains_with(b, t, &query, options).await?;
                let mut ids: Vec<String> = b
                    .search(t, &rewritten)
                    .await?
                    .resources
                    .items
                    .iter()
                    .map(|r| r.id().to_string())
                    .collect();
                ids.sort();
                StorageResult::Ok(ids)
            }
        };

        // Patient?_has:Observation:focus:code=LEAK-1
        let mut has = SearchQuery::new("Patient");
        has.reverse_chains.push(ReverseChainedParameter {
            source_type: "Observation".to_string(),
            reference_param: "focus".to_string(),
            search_param: "code".to_string(),
            modifier: None,
            value: Some(SearchValue::eq("LEAK-1")),
            nested: None,
        });
        assert_eq!(
            ids_of(has.clone(), ChainResolveOptions::default())
                .await
                .unwrap(),
            ["p1"]
        );
        assert!(ids_of(has, guarded).await.unwrap().is_empty());

        // Observation?performer:Practitioner._id=pr1: the only hop is refused.
        let mut performer = SearchQuery::new("Observation");
        performer.parameters.push(SearchParameter {
            name: "performer".to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![SearchValue::eq("pr1")],
            chain: vec![ChainedParameter {
                reference_param: "performer".to_string(),
                target_type: Some("Practitioner".to_string()),
                target_param: "_id".to_string(),
                has: None,
            }],
            components: vec![],
        });
        assert_eq!(
            ids_of(performer.clone(), ChainResolveOptions::default())
                .await
                .unwrap(),
            ["o1"]
        );
        assert!(matches!(
            ids_of(performer, guarded).await,
            Err(StorageError::Search(SearchError::ChainHopRefused { .. }))
        ));

        // Observation?subject.name=One: Patient answers, the refused Location
        // candidate contributes nothing.
        let mut subject_name = SearchQuery::new("Observation");
        subject_name.parameters.push(SearchParameter {
            name: "subject".to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![SearchValue::eq("One")],
            chain: vec![ChainedParameter {
                reference_param: "subject".to_string(),
                target_type: None,
                target_param: "name".to_string(),
                has: None,
            }],
            components: vec![],
        });
        assert_eq!(
            ids_of(subject_name.clone(), ChainResolveOptions::default())
                .await
                .unwrap(),
            ["o-location", "o1"]
        );
        assert_eq!(ids_of(subject_name, guarded).await.unwrap(), ["o1"]);
    }

    #[tokio::test]
    async fn reverse_chain_has() {
        let b = backend();
        let t = tenant();
        seed(&b, &t).await;

        // Patient?_has:Observation:subject:code=8867-4
        let mut query = SearchQuery::new("Patient");
        query.reverse_chains.push(ReverseChainedParameter {
            source_type: "Observation".to_string(),
            reference_param: "subject".to_string(),
            search_param: "code".to_string(),
            modifier: None,
            value: Some(SearchValue::eq("8867-4")),
            nested: None,
        });

        let rewritten = resolve_chains(&b, &t, &query).await.unwrap();
        assert_positive_id_rewrite(&rewritten, &["smith"]);
        let result = b.search(&t, &rewritten).await.unwrap();
        let ids: Vec<String> = result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect();
        assert_eq!(
            ids,
            vec!["smith"],
            "only Smith is referenced by a matching obs"
        );
    }

    /// #1930: the one-pass read of the reference index returns exactly the
    /// references the paged path extracts from the resources themselves —
    /// across an update that moves a reference, a delete, a reference to
    /// another type and resources the filter does not match.
    #[tokio::test]
    async fn indexed_reference_values_match_extraction_from_the_resources() {
        let b = backend();
        let t = tenant();
        for id in ["a", "b", "c", "d"] {
            b.create(
                &t,
                "Patient",
                json!({ "resourceType": "Patient", "id": id }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        }
        let observation = |id: &str, code: &str, subject: &str| {
            json!({ "resourceType": "Observation", "id": id, "status": "final",
                    "code": { "coding": [{ "system": "http://loinc.org", "code": code }] },
                    "subject": { "reference": subject } })
        };
        for (id, code, subject) in [
            ("o1", "8302-2", "Patient/a"),
            ("o2", "8302-2", "Patient/b"),
            ("o3", "8302-2", "Group/g1"),
            ("o4", "8302-2", "Patient/d"),
            ("o5", "29463-7", "Patient/a"),
        ] {
            b.create(
                &t,
                "Observation",
                observation(id, code, subject),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        }
        b.create_or_update(
            &t,
            "Observation",
            "o2",
            observation("o2", "8302-2", "Patient/c"),
            FhirVersion::default(),
        )
        .await
        .unwrap();
        b.delete(&t, "Observation", "o4").await.unwrap();

        let source = SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "code".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("8302-2")],
            chain: vec![],
            components: vec![],
        });
        let extractor =
            SearchParameterExtractor::new(b.search_param_registry(&t), FhirVersion::default());
        for param in ["subject", "patient"] {
            let indexed: std::collections::BTreeSet<String> = b
                .search_reference_values(&t, &source, param)
                .await
                .unwrap()
                .expect("SQLite reads the reference index")
                .into_iter()
                .collect();
            let extracted: std::collections::BTreeSet<String> =
                search_all_pages(&b, &t, source.clone())
                    .await
                    .unwrap()
                    .iter()
                    .flat_map(|resource| extract_references(&extractor, &b, &t, resource, param))
                    .collect();
            assert_eq!(indexed, extracted, "{param}");
            assert!(indexed.contains("Patient/a") && indexed.contains("Patient/c"));
            assert!(
                !indexed.contains("Patient/b"),
                "{param}: the updated reference"
            );
            assert!(
                !indexed.contains("Patient/d"),
                "{param}: the deleted resource"
            );
        }

        // Patient?_has:Observation:patient:code=8302-2
        let mut query = SearchQuery::new("Patient");
        query.reverse_chains.push(ReverseChainedParameter {
            source_type: "Observation".to_string(),
            reference_param: "patient".to_string(),
            search_param: "code".to_string(),
            modifier: None,
            value: Some(SearchValue::eq("8302-2")),
            nested: None,
        });
        let rewritten = resolve_chains(&b, &t, &query).await.unwrap();
        assert_positive_id_rewrite(&rewritten, &["a", "c"]);
    }

    #[tokio::test]
    async fn nested_reverse_chain_has() {
        let b = backend();
        let t = tenant();
        seed(&b, &t).await;

        // A Provenance targets Smith's observation (o1) with a known agent.
        b.create(
            &t,
            "Provenance",
            json!({ "resourceType": "Provenance", "id": "prov1",
                    "target": [{ "reference": "Observation/o1" }],
                    "recorded": "2020-01-01T00:00:00Z",
                    "agent": [{ "who": { "reference": "Practitioner/prac-1" } }] }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

        // Patient?_has:Observation:subject:_has:Provenance:target:agent=Practitioner/prac-1
        // -> patients whose observation is the target of a provenance with that agent.
        let inner = ReverseChainedParameter::terminal(
            "Provenance",
            "target",
            "agent",
            SearchValue::eq("Practitioner/prac-1"),
        );
        let mut query = SearchQuery::new("Patient");
        query.reverse_chains.push(ReverseChainedParameter::nested(
            "Observation",
            "subject",
            inner,
        ));

        let rewritten = resolve_chains(&b, &t, &query).await.unwrap();
        let result = b.search(&t, &rewritten).await.unwrap();
        let ids: Vec<String> = result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect();
        assert_eq!(
            ids,
            vec!["smith"],
            "only Smith's observation is targeted by the matching provenance"
        );
    }

    /// #2556: the data a chain that ends in `_has` is resolved over. `smith`
    /// is a member of Group `g102` and the subject of CareTeam `ct1`, whose
    /// participant is Practitioner `p123`; `jones` is the subject of CareTeam
    /// `ct2`, with no participant. Encounters `e-smith` / `e-jones` and Tasks
    /// `t-smith` / `t-jones` are theirs; Observation `o-e` has encounter
    /// `e-smith`, and Provenance `prov1` targets Observation `o1` (Smith's).
    async fn seed_chain_to_has(b: &SqliteBackend, t: &TenantContext) {
        seed(b, t).await;
        for resource in [
            json!({"resourceType": "Practitioner", "id": "p123"}),
            json!({"resourceType": "Group", "id": "g102", "type": "person", "actual": true,
                   "member": [{"entity": {"reference": "Patient/smith"}}]}),
            json!({"resourceType": "CareTeam", "id": "ct1",
                   "subject": {"reference": "Patient/smith"},
                   "participant": [{"member": {"reference": "Practitioner/p123"}}]}),
            json!({"resourceType": "CareTeam", "id": "ct2",
                   "subject": {"reference": "Patient/jones"}}),
            json!({"resourceType": "Encounter", "id": "e-smith", "status": "finished",
                   "class": {"code": "AMB"}, "subject": {"reference": "Patient/smith"}}),
            json!({"resourceType": "Encounter", "id": "e-jones", "status": "finished",
                   "class": {"code": "AMB"}, "subject": {"reference": "Patient/jones"}}),
            json!({"resourceType": "Task", "id": "t-smith", "status": "requested",
                   "intent": "order", "for": {"reference": "Patient/smith"}}),
            json!({"resourceType": "Task", "id": "t-jones", "status": "requested",
                   "intent": "order", "for": {"reference": "Patient/jones"}}),
            json!({"resourceType": "Observation", "id": "o-e", "status": "final",
                   "subject": {"reference": "Patient/jones"},
                   "encounter": {"reference": "Encounter/e-smith"}}),
            json!({"resourceType": "Provenance", "id": "prov1",
                   "recorded": "2024-01-01T00:00:00Z",
                   "target": [{"reference": "Observation/o1"}],
                   "agent": [{"who": {"reference": "Practitioner/p123"}}]}),
        ] {
            let resource_type = resource["resourceType"].as_str().unwrap().to_string();
            b.create(t, &resource_type, resource, FhirVersion::default())
                .await
                .unwrap();
        }
    }

    /// `base?hop.hop._has…`: one hop per `(reference_param, target_type)`,
    /// the last carrying `has`.
    fn chain_to_has(
        base: &str,
        hops: &[(&str, Option<&str>)],
        has: ReverseChainedParameter,
    ) -> SearchQuery {
        let mut chain: Vec<ChainedParameter> = hops
            .windows(2)
            .map(|pair| ChainedParameter {
                reference_param: pair[0].0.to_string(),
                target_type: pair[0].1.map(str::to_string),
                target_param: pair[1].0.to_string(),
                has: None,
            })
            .collect();
        let (last, last_type) = hops[hops.len() - 1];
        chain.push(ChainedParameter {
            reference_param: last.to_string(),
            target_type: last_type.map(str::to_string),
            target_param: "_has".to_string(),
            has: Some(Box::new(has)),
        });
        SearchQuery::new(base).with_parameter(SearchParameter {
            name: hops[0].0.to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![],
            chain,
            components: vec![],
        })
    }

    /// #2556: a chain whose last step is `_has` selects the resources whose
    /// chain leads to a resource the `_has` selects.
    #[tokio::test]
    async fn forward_chain_ending_in_has() {
        let b = backend();
        let t = tenant();
        seed_chain_to_has(&b, &t).await;
        let in_g102 =
            || ReverseChainedParameter::terminal("Group", "member", "_id", SearchValue::eq("g102"));

        // R5's example: Encounter?patient._has:Group:member:_id=g102.
        let query = chain_to_has("Encounter", &[("patient", None)], in_g102());
        assert_eq!(run(&b, &t, &query).await, ["e-smith"]);
        let rewritten = resolve_chains(&b, &t, &query).await.unwrap();
        assert_positive_id_rewrite(&rewritten, &["e-smith"]);

        // Task?patient._has:CareTeam:patient:participant=Practitioner/p123.
        let query = chain_to_has(
            "Task",
            &[("patient", None)],
            ReverseChainedParameter::terminal(
                "CareTeam",
                "patient",
                "participant",
                SearchValue::eq("Practitioner/p123"),
            ),
        );
        assert_eq!(run(&b, &t, &query).await, ["t-smith"]);

        // Two hops: Observation?encounter.patient._has:Group:member:_id=g102.
        let query = chain_to_has(
            "Observation",
            &[("encounter", None), ("patient", None)],
            in_g102(),
        );
        assert_eq!(run(&b, &t, &query).await, ["o-e"]);

        // A polymorphic, untyped last hop (Observation.subject targets many
        // types) and a typed one agree.
        let untyped = chain_to_has("Observation", &[("subject", None)], in_g102());
        let typed = chain_to_has("Observation", &[("subject", Some("Patient"))], in_g102());
        assert_eq!(run(&b, &t, &untyped).await, ["o1"]);
        assert_eq!(run(&b, &t, &typed).await, ["o1"]);

        // Nested: Encounter?patient._has:Observation:subject:_has:Provenance:
        // target:agent=Practitioner/p123.
        let query = chain_to_has(
            "Encounter",
            &[("patient", None)],
            ReverseChainedParameter::nested(
                "Observation",
                "subject",
                ReverseChainedParameter::terminal(
                    "Provenance",
                    "target",
                    "agent",
                    SearchValue::eq("Practitioner/p123"),
                ),
            ),
        );
        assert_eq!(run(&b, &t, &query).await, ["e-smith"]);

        // A terminal modifier applies to the `_has` terminal.
        let missing = |value: &str| {
            chain_to_has(
                "Task",
                &[("patient", None)],
                ReverseChainedParameter::terminal(
                    "CareTeam",
                    "patient",
                    "participant",
                    SearchValue::eq(value),
                )
                .with_modifier(SearchModifier::Missing),
            )
        };
        assert_eq!(run(&b, &t, &missing("true")).await, ["t-jones"]);
        assert_eq!(run(&b, &t, &missing("false")).await, ["t-smith"]);

        // Nothing selected: the no-match sentinel, not every Encounter.
        let query = chain_to_has(
            "Encounter",
            &[("patient", None)],
            ReverseChainedParameter::terminal("Group", "member", "_id", SearchValue::eq("nope")),
        );
        assert!(run(&b, &t, &query).await.is_empty());
    }

    /// The SQLite backend with its `search_reference_values` hidden, so the
    /// resolver takes its fallback: drain the `_has` sources and extract. It
    /// records the resource type of every search it is asked for.
    struct NoReferenceHook<'a>(&'a SqliteBackend, Mutex<Vec<String>>);

    impl<'a> NoReferenceHook<'a> {
        fn new(backend: &'a SqliteBackend) -> Self {
            Self(backend, Mutex::new(Vec::new()))
        }

        /// How many searches of `resource_type` it was asked for.
        fn searches_of(&self, resource_type: &str) -> usize {
            let searched = self.1.lock().unwrap();
            searched.iter().filter(|t| *t == resource_type).count()
        }
    }

    #[async_trait::async_trait]
    impl ResourceStorage for NoReferenceHook<'_> {
        fn backend_name(&self) -> &'static str {
            "sqlite-without-reference-hook"
        }
        async fn create(
            &self,
            t: &TenantContext,
            r: &str,
            v: serde_json::Value,
            f: FhirVersion,
        ) -> StorageResult<StoredResource> {
            self.0.create(t, r, v, f).await
        }
        async fn create_or_update(
            &self,
            t: &TenantContext,
            r: &str,
            id: &str,
            v: serde_json::Value,
            f: FhirVersion,
        ) -> StorageResult<(StoredResource, bool)> {
            self.0.create_or_update(t, r, id, v, f).await
        }
        async fn read(
            &self,
            t: &TenantContext,
            r: &str,
            id: &str,
        ) -> StorageResult<Option<StoredResource>> {
            self.0.read(t, r, id).await
        }
        async fn update(
            &self,
            t: &TenantContext,
            c: &StoredResource,
            v: serde_json::Value,
        ) -> StorageResult<StoredResource> {
            self.0.update(t, c, v).await
        }
        async fn delete(&self, t: &TenantContext, r: &str, id: &str) -> StorageResult<()> {
            self.0.delete(t, r, id).await
        }
        async fn count(&self, t: &TenantContext, r: Option<&str>) -> StorageResult<u64> {
            self.0.count(t, r).await
        }
    }

    #[async_trait::async_trait]
    impl SearchProvider for NoReferenceHook<'_> {
        async fn search(
            &self,
            t: &TenantContext,
            query: &SearchQuery,
        ) -> StorageResult<SearchResult> {
            self.1.lock().unwrap().push(query.resource_type.clone());
            self.0.search(t, query).await
        }
        async fn search_ids(
            &self,
            t: &TenantContext,
            query: &SearchQuery,
        ) -> StorageResult<Page<String>> {
            self.0.search_ids(t, query).await
        }
        async fn search_count(&self, t: &TenantContext, query: &SearchQuery) -> StorageResult<u64> {
            self.0.search_count(t, query).await
        }
        fn search_param_registry(
            &self,
            t: &TenantContext,
        ) -> std::sync::Arc<parking_lot::RwLock<SearchParameterRegistry>> {
            self.0.search_param_registry(t)
        }
    }

    /// #2556: the chain reaches only a target that exists. A Group can list a
    /// Patient that was never created or has been deleted, and an Encounter
    /// can still refer to it; such an Encounter does not match, through the
    /// reference index and through the fallback alike.
    #[tokio::test]
    async fn forward_chain_ending_in_has_needs_a_live_target() {
        let b = backend();
        let t = tenant();
        for id in ["live", "deleted"] {
            b.create(
                &t,
                "Patient",
                json!({"resourceType": "Patient", "id": id}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        }
        let group = |id: &str, members: &[&str]| {
            json!({"resourceType": "Group", "id": id, "type": "person", "actual": true,
                   "member": members.iter()
                       .map(|m| json!({"entity": {"reference": format!("Patient/{m}")}}))
                       .collect::<Vec<_>>()})
        };
        for resource in [
            group("g-live", &["live"]),
            group("g-ghost", &["ghost"]),
            group("g-deleted", &["deleted"]),
            group("g-mixed", &["live", "ghost", "deleted"]),
        ] {
            b.create(&t, "Group", resource, FhirVersion::default())
                .await
                .unwrap();
        }
        for (id, patient) in [
            ("e-live", "live"),
            ("e-ghost", "ghost"),
            ("e-deleted", "deleted"),
        ] {
            b.create(
                &t,
                "Encounter",
                json!({"resourceType": "Encounter", "id": id, "status": "finished",
                       "class": {"code": "AMB"},
                       "subject": {"reference": format!("Patient/{patient}")}}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        }
        b.delete(&t, "Patient", "deleted").await.unwrap();
        // The dangling references are indexed: only the target check can drop
        // them.
        for (patient, encounter) in [("ghost", "e-ghost"), ("deleted", "e-deleted")] {
            let direct = SearchQuery::new("Encounter").with_parameter(SearchParameter {
                name: "patient".to_string(),
                param_type: SearchParamType::Reference,
                values: vec![SearchValue::eq(format!("Patient/{patient}"))],
                ..Default::default()
            });
            assert_eq!(run(&b, &t, &direct).await, [encounter]);
        }

        let in_group = |group: &str| {
            chain_to_has(
                "Encounter",
                &[("patient", None)],
                ReverseChainedParameter::terminal("Group", "member", "_id", SearchValue::eq(group)),
            )
        };
        let without_hook = NoReferenceHook::new(&b);
        for (group, expected) in [
            ("g-live", &["e-live"][..]),
            ("g-ghost", &[][..]),
            ("g-deleted", &[][..]),
            ("g-mixed", &["e-live"][..]),
        ] {
            let query = in_group(group);
            // The reference index (SQLite's `search_reference_values`).
            assert_eq!(run(&b, &t, &query).await, expected, "{group}");
            // The fallback: the Groups drained and their references extracted.
            let rewritten = resolve_chains(&without_hook, &t, &query).await.unwrap();
            let mut ids: Vec<String> = b
                .search(&t, &rewritten)
                .await
                .unwrap()
                .resources
                .items
                .iter()
                .map(|r| r.id().to_string())
                .collect();
            ids.sort();
            assert_eq!(ids, expected, "{group} without the hook");
        }
        assert!(
            without_hook
                .search_reference_values(&t, &SearchQuery::new("Group"), "member")
                .await
                .unwrap()
                .is_none(),
            "the wrapper hides the hook"
        );
        assert!(
            b.search_reference_values(&t, &SearchQuery::new("Group"), "member")
                .await
                .unwrap()
                .is_some(),
            "SQLite answers the hook"
        );
    }

    /// #2556: an untyped last hop that can reach several types
    /// (`Observation.subject`) searches the `_has` sources once, not once per
    /// type it can reach.
    #[tokio::test]
    async fn forward_chain_ending_in_has_searches_sources_once() {
        let b = backend();
        let t = tenant();
        seed_chain_to_has(&b, &t).await;
        let reached = {
            let reg = b.search_param_registry(&t);
            let registry = reg.read();
            registry
                .get_param("Observation", "subject")
                .and_then(|def| def.target.clone())
                .unwrap_or_default()
        };
        assert!(reached.len() > 1, "Observation.subject reaches {reached:?}");

        let query = chain_to_has(
            "Observation",
            &[("subject", None)],
            ReverseChainedParameter::terminal("Group", "member", "_id", SearchValue::eq("g102")),
        );
        let without_hook = NoReferenceHook::new(&b);
        let rewritten = resolve_chains(&without_hook, &t, &query).await.unwrap();
        assert_positive_id_rewrite(&rewritten, &["o1"]);
        assert_eq!(without_hook.searches_of("Group"), 1);
    }

    /// #2556: the `_has` a chain ends in is capped like a top-level one, and
    /// its terminal errors name the whole key.
    #[tokio::test]
    async fn forward_chain_ending_in_has_errors() {
        let b = backend();
        let t = tenant();
        seed_chain_to_has(&b, &t).await;

        let mut deep = ReverseChainedParameter::terminal(
            "Observation",
            "subject",
            "code",
            SearchValue::eq("x"),
        );
        for _ in 0..crate::types::ChainConfig::default().max_reverse_depth {
            deep = ReverseChainedParameter::nested("Observation", "subject", deep);
        }
        let query = chain_to_has("Encounter", &[("patient", None)], deep);
        let err = resolve_chains(&b, &t, &query)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("_has nesting depth"), "{err}");

        // `:exact` is not defined for a reference parameter.
        let query = chain_to_has(
            "Task",
            &[("patient", None)],
            ReverseChainedParameter::terminal(
                "CareTeam",
                "patient",
                "participant",
                SearchValue::eq("x"),
            )
            .with_modifier(SearchModifier::Exact),
        );
        let err = resolve_chains(&b, &t, &query)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("patient._has:CareTeam:patient:participant:exact"),
            "{err}"
        );

        // A terminology-backed modifier without a terminology server.
        let query = chain_to_has(
            "Encounter",
            &[("subject", Some("Patient"))],
            ReverseChainedParameter::terminal(
                "Observation",
                "subject",
                "code",
                SearchValue::eq("http://example.org/vs"),
            )
            .with_modifier(SearchModifier::In),
        );
        let err = resolve_chains(&b, &t, &query).await.unwrap_err();
        assert!(
            matches!(
                &err,
                StorageError::Search(SearchError::TerminologyRequired { param, .. })
                    if param == "subject:Patient._has:Observation:subject:code"
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn no_match_chain_yields_empty() {
        let b = backend();
        let t = tenant();
        seed(&b, &t).await;

        let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "subject".to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![SearchValue::eq("Nobody")],
            chain: vec![ChainedParameter {
                reference_param: "subject".to_string(),
                target_type: Some("Patient".to_string()),
                target_param: "name".to_string(),
                has: None,
            }],
            components: vec![],
        });
        let rewritten = resolve_chains(&b, &t, &query).await.unwrap();
        let result = b.search(&t, &rewritten).await.unwrap();
        assert!(result.resources.items.is_empty(), "no patient named Nobody");
    }

    // ---- #1292: the terminal parameter is parsed like a direct parameter ----

    /// Two patients (born 1980-05-06 "Lee" and 1990-01-01 "Gert"), two
    /// Procedures each, plus an Encounter/Observation/DiagnosticReport/
    /// RiskAssessment per patient for the multi-hop, quantity and number cases.
    async fn seed_dated(b: &SqliteBackend, t: &TenantContext) {
        let resources = [
            json!({ "resourceType": "Patient", "id": "p80", "birthDate": "1980-05-06",
                    "name": [{ "family": "Lee" }] }),
            json!({ "resourceType": "Patient", "id": "p90", "birthDate": "1990-01-01",
                    "name": [{ "family": "Gert" }] }),
            json!({ "resourceType": "Procedure", "id": "pr1", "status": "completed",
                    "subject": { "reference": "Patient/p80" },
                    "performedDateTime": "2013-04-05T09:20:00-04:00" }),
            json!({ "resourceType": "Procedure", "id": "pr2", "status": "completed",
                    "subject": { "reference": "Patient/p80" },
                    "performedDateTime": "2013-04-05" }),
            json!({ "resourceType": "Procedure", "id": "pr3", "status": "completed",
                    "subject": { "reference": "Patient/p90" },
                    "performedDateTime": "2020-06-01T10:00:00+05:30" }),
            json!({ "resourceType": "Procedure", "id": "pr4", "status": "completed",
                    "subject": { "reference": "Patient/p90" },
                    "performedDateTime": "2021-02-03" }),
            json!({ "resourceType": "Encounter", "id": "e80", "status": "finished",
                    "class": { "code": "AMB" },
                    "subject": { "reference": "Patient/p80" } }),
            json!({ "resourceType": "Encounter", "id": "e90", "status": "finished",
                    "class": { "code": "AMB" },
                    "subject": { "reference": "Patient/p90" } }),
            json!({ "resourceType": "Observation", "id": "ob80", "status": "final",
                    "code": { "text": "hr" },
                    "subject": { "reference": "Patient/p80" },
                    "encounter": { "reference": "Encounter/e80" },
                    "valueQuantity": { "value": 60, "unit": "bpm" } }),
            json!({ "resourceType": "Observation", "id": "ob90", "status": "final",
                    "code": { "text": "hr" },
                    "subject": { "reference": "Patient/p90" },
                    "encounter": { "reference": "Encounter/e90" },
                    "valueQuantity": { "value": 90, "unit": "bpm" } }),
            json!({ "resourceType": "DiagnosticReport", "id": "dr80", "status": "final",
                    "code": { "text": "panel" },
                    "result": [{ "reference": "Observation/ob80" }] }),
            json!({ "resourceType": "DiagnosticReport", "id": "dr90", "status": "final",
                    "code": { "text": "panel" },
                    "result": [{ "reference": "Observation/ob90" }] }),
            json!({ "resourceType": "RiskAssessment", "id": "ra80", "status": "final",
                    "subject": { "reference": "Patient/p80" },
                    "prediction": [{ "probabilityDecimal": 0.2 }] }),
            json!({ "resourceType": "RiskAssessment", "id": "ra90", "status": "final",
                    "subject": { "reference": "Patient/p90" },
                    "prediction": [{ "probabilityDecimal": 0.8 }] }),
        ];
        for resource in resources {
            let resource_type = resource["resourceType"].as_str().unwrap().to_string();
            b.create(t, &resource_type, resource, FhirVersion::default())
                .await
                .unwrap();
        }
    }

    /// A forward-chained parameter exactly as the REST query builder emits it:
    /// typed as the reference hop, values raw and already comma-split.
    fn forward(base: &str, hops: &[(&str, &str, &str)], raw_values: &[&str]) -> SearchQuery {
        SearchQuery::new(base).with_parameter(SearchParameter {
            name: hops[0].0.to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: raw_values.iter().map(|v| SearchValue::eq(*v)).collect(),
            chain: hops
                .iter()
                .map(|(reference, target_type, target_param)| ChainedParameter {
                    reference_param: reference.to_string(),
                    target_type: Some(target_type.to_string()),
                    target_param: target_param.to_string(),
                    has: None,
                })
                .collect(),
            components: vec![],
        })
    }

    /// A `_has` terminal exactly as the REST query builder emits it: one raw
    /// value, and `param:modifier` split into the parameter and its typed
    /// modifier.
    fn has_terminal(
        source: &str,
        reference: &str,
        param: &str,
        raw: &str,
    ) -> ReverseChainedParameter {
        let (param, modifier) = match param.split_once(':') {
            Some((name, m)) => (
                name,
                Some(SearchModifier::parse(m).expect("a search modifier")),
            ),
            None => (param, None),
        };
        let mut chain =
            ReverseChainedParameter::terminal(source, reference, param, SearchValue::eq(raw));
        chain.modifier = modifier;
        chain
    }

    /// `base?_has:source:reference:param=raw`, see [`has_terminal`].
    fn has(base: &str, source: &str, reference: &str, param: &str, raw: &str) -> SearchQuery {
        let mut query = SearchQuery::new(base);
        query
            .reverse_chains
            .push(has_terminal(source, reference, param, raw));
        query
    }

    async fn run(b: &SqliteBackend, t: &TenantContext, query: &SearchQuery) -> Vec<String> {
        let rewritten = resolve_chains(b, t, query).await.unwrap();
        let result = b.search(t, &rewritten).await.unwrap();
        let mut ids: Vec<String> = result
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect();
        ids.sort();
        ids
    }

    fn pairs(values: &[SearchValue]) -> Vec<(SearchPrefix, &str)> {
        values
            .iter()
            .map(|v| (v.prefix, v.value.as_str()))
            .collect()
    }

    const SUBJECT_BIRTHDATE: &[(&str, &str, &str)] = &[("subject", "Patient", "birthdate")];

    #[tokio::test]
    async fn forward_chain_date_prefixes() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;

        // Procedure?subject:Patient.birthdate=ge1980-01-01
        let q = forward("Procedure", SUBJECT_BIRTHDATE, &["ge1980-01-01"]);
        assert_eq!(run(&b, &t, &q).await, ["pr1", "pr2", "pr3", "pr4"]);

        let q = forward("Procedure", SUBJECT_BIRTHDATE, &["ge1985-01-01"]);
        assert_eq!(run(&b, &t, &q).await, ["pr3", "pr4"]);

        let q = forward("Procedure", SUBJECT_BIRTHDATE, &["lt1985-01-01"]);
        assert_eq!(run(&b, &t, &q).await, ["pr1", "pr2"]);

        // An explicit `eq` is a prefix too, not part of the date.
        let q = forward("Procedure", SUBJECT_BIRTHDATE, &["eq1980-05-06"]);
        assert_eq!(run(&b, &t, &q).await, ["pr1", "pr2"]);

        // Unprefixed values keep working.
        let q = forward("Procedure", SUBJECT_BIRTHDATE, &["1980-05-06"]);
        assert_eq!(run(&b, &t, &q).await, ["pr1", "pr2"]);

        // A prefixed value nobody satisfies still yields the empty result.
        let q = forward("Procedure", SUBJECT_BIRTHDATE, &["gt2000-01-01"]);
        assert!(run(&b, &t, &q).await.is_empty());
    }

    #[tokio::test]
    async fn forward_chain_or_list_returns_the_union() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;

        // Procedure?subject:Patient.birthdate=1980-05-06,1990-01-01
        let q = forward(
            "Procedure",
            SUBJECT_BIRTHDATE,
            &["1980-05-06", "1990-01-01"],
        );
        assert_eq!(run(&b, &t, &q).await, ["pr1", "pr2", "pr3", "pr4"]);

        // Prefixes apply per alternative.
        let q = forward("Procedure", SUBJECT_BIRTHDATE, &["lt1970", "ge1990"]);
        assert_eq!(run(&b, &t, &q).await, ["pr3", "pr4"]);
    }

    #[tokio::test]
    async fn forward_chain_quantity_prefix() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;

        // DiagnosticReport?result.value-quantity=gt70
        let hops = &[("result", "Observation", "value-quantity")];
        let q = forward("DiagnosticReport", hops, &["gt70"]);
        assert_eq!(run(&b, &t, &q).await, ["dr90"]);

        let q = forward("DiagnosticReport", hops, &["le60"]);
        assert_eq!(run(&b, &t, &q).await, ["dr80"]);
    }

    #[tokio::test]
    async fn forward_multi_hop_chain_with_prefix() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;

        // Observation?encounter.subject.birthdate=ge1985-01-01
        let hops = &[
            ("encounter", "Encounter", "subject"),
            ("subject", "Patient", "birthdate"),
        ];
        let q = forward("Observation", hops, &["ge1985-01-01"]);
        assert_eq!(run(&b, &t, &q).await, ["ob90"]);

        let q = forward("Observation", hops, &["lt1985-01-01", "ge1990-01-01"]);
        assert_eq!(run(&b, &t, &q).await, ["ob80", "ob90"]);
    }

    #[tokio::test]
    async fn forward_chain_last_updated_prefix() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;

        // Procedure?subject:Patient._lastUpdated=ge2000-01-01
        let hops = &[("subject", "Patient", "_lastUpdated")];
        let q = forward("Procedure", hops, &["ge2000-01-01"]);
        assert_eq!(run(&b, &t, &q).await, ["pr1", "pr2", "pr3", "pr4"]);

        let q = forward("Procedure", hops, &["lt2000-01-01"]);
        assert!(run(&b, &t, &q).await.is_empty());
    }

    /// Prefix parsing is type-aware: a string or token terminal that merely
    /// starts with the letters of a comparator keeps them.
    #[tokio::test]
    async fn string_terminal_starting_with_prefix_letters_is_untouched() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;

        let hops = &[("subject", "Patient", "family")];
        let q = forward("Procedure", hops, &["Lee"]);
        assert_eq!(run(&b, &t, &q).await, ["pr1", "pr2"]);

        let q = forward("Procedure", hops, &["gert"]);
        assert_eq!(run(&b, &t, &q).await, ["pr3", "pr4"]);

        // Same for a `_has` token terminal: not `ne` + "cessary".
        let (ty, values) = {
            let reg = b.search_param_registry(&t);
            let registry = reg.read();
            parse_terminal_values(
                &registry,
                "Procedure",
                "status",
                &[SearchValue::eq("necessary")],
                None,
                true,
            )
        };
        assert_eq!(ty, SearchParamType::Token);
        assert_eq!(pairs(&values), [(SearchPrefix::Eq, "necessary")]);
    }

    #[tokio::test]
    async fn has_date_prefix() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;

        // Patient?_has:Procedure:subject:date=ge2013-01-01
        let q = has("Patient", "Procedure", "subject", "date", "ge2013-01-01");
        assert_eq!(run(&b, &t, &q).await, ["p80", "p90"]);

        let q = has("Patient", "Procedure", "subject", "date", "ge2020-01-01");
        assert_eq!(run(&b, &t, &q).await, ["p90"]);

        let q = has("Patient", "Procedure", "subject", "date", "lt2014");
        assert_eq!(run(&b, &t, &q).await, ["p80"]);

        let q = has("Patient", "Procedure", "subject", "date", "eq2013-04-05");
        assert_eq!(run(&b, &t, &q).await, ["p80"]);
    }

    #[tokio::test]
    async fn has_or_list() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;

        // Patient?_has:Procedure:subject:date=2013-04-05T09:20:00-04:00,2020
        let q = has(
            "Patient",
            "Procedure",
            "subject",
            "date",
            "2013-04-05T09:20:00-04:00,2020",
        );
        assert_eq!(run(&b, &t, &q).await, ["p80", "p90"]);

        // Prefixes apply per alternative.
        let q = has("Patient", "Procedure", "subject", "date", "lt2000,ge2021");
        assert_eq!(run(&b, &t, &q).await, ["p90"]);

        // An escaped comma is part of the value, not an OR separator.
        let (_, values) = {
            let reg = b.search_param_registry(&t);
            let registry = reg.read();
            parse_terminal_values(
                &registry,
                "Patient",
                "family",
                &[SearchValue::eq("Lee\\, Jr,Gert")],
                None,
                true,
            )
        };
        assert_eq!(
            pairs(&values),
            [(SearchPrefix::Eq, "Lee, Jr"), (SearchPrefix::Eq, "Gert")]
        );
    }

    #[tokio::test]
    async fn has_number_and_quantity_prefixes() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;

        // Patient?_has:RiskAssessment:subject:probability=gt0.5
        let q = has(
            "Patient",
            "RiskAssessment",
            "subject",
            "probability",
            "gt0.5",
        );
        assert_eq!(run(&b, &t, &q).await, ["p90"]);
        let q = has(
            "Patient",
            "RiskAssessment",
            "subject",
            "probability",
            "le0.5",
        );
        assert_eq!(run(&b, &t, &q).await, ["p80"]);

        // Patient?_has:Observation:subject:value-quantity=gt70
        let q = has(
            "Patient",
            "Observation",
            "subject",
            "value-quantity",
            "gt70",
        );
        assert_eq!(run(&b, &t, &q).await, ["p90"]);
    }

    /// `forward`, with the modifier the REST query builder takes from the
    /// chain's terminal parameter (`subject:Patient.family:exact`).
    fn forward_modified(
        base: &str,
        hops: &[(&str, &str, &str)],
        modifier: SearchModifier,
        raw_values: &[&str],
    ) -> SearchQuery {
        let mut query = forward(base, hops, raw_values);
        query.parameters[0].modifier = Some(modifier);
        query
    }

    /// #1302: a chained parameter's modifier applies to the terminal search.
    #[tokio::test]
    async fn forward_chain_terminal_modifier() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;
        let family = &[("subject", "Patient", "family")];
        let all = ["pr1", "pr2", "pr3", "pr4"];

        // Default string matching is a prefix match; :exact is not.
        let q = forward("Procedure", family, &["Le"]);
        assert_eq!(run(&b, &t, &q).await, ["pr1", "pr2"]);
        let q = forward_modified("Procedure", family, SearchModifier::Exact, &["Le"]);
        assert!(run(&b, &t, &q).await.is_empty());
        let q = forward_modified("Procedure", family, SearchModifier::Exact, &["Lee"]);
        assert_eq!(run(&b, &t, &q).await, ["pr1", "pr2"]);

        // "er" is a prefix of neither name.
        let q = forward("Procedure", family, &["er"]);
        assert!(run(&b, &t, &q).await.is_empty());
        let q = forward_modified("Procedure", family, SearchModifier::Contains, &["er"]);
        assert_eq!(run(&b, &t, &q).await, ["pr3", "pr4"]);

        // :missing on a date terminal: the value is a boolean, not a date.
        let birthdate = &[("subject", "Patient", "birthdate")];
        let q = forward_modified("Procedure", birthdate, SearchModifier::Missing, &["false"]);
        assert_eq!(run(&b, &t, &q).await, all);
        let q = forward_modified("Procedure", birthdate, SearchModifier::Missing, &["true"]);
        assert!(run(&b, &t, &q).await.is_empty());

        // Multi-hop.
        let hops = &[
            ("encounter", "Encounter", "subject"),
            ("subject", "Patient", "family"),
        ];
        let q = forward_modified("Observation", hops, SearchModifier::Exact, &["Gert"]);
        assert_eq!(run(&b, &t, &q).await, ["ob90"]);
        let q = forward_modified("Observation", hops, SearchModifier::Exact, &["Ger"]);
        assert!(run(&b, &t, &q).await.is_empty());
    }

    /// #1302: `_has:…:param:modifier`, carried in `modifier`.
    #[tokio::test]
    async fn has_terminal_modifier() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;

        // Patient?_has:Procedure:subject:status:not=completed
        let q = has("Patient", "Procedure", "subject", "status", "completed");
        assert_eq!(run(&b, &t, &q).await, ["p80", "p90"]);
        let q = has("Patient", "Procedure", "subject", "status:not", "completed");
        assert!(run(&b, &t, &q).await.is_empty());
        let q = has("Patient", "Procedure", "subject", "status:not", "stopped");
        assert_eq!(run(&b, &t, &q).await, ["p80", "p90"]);

        // Patient?_has:Observation:subject:encounter:missing=true
        let q = has(
            "Patient",
            "Observation",
            "subject",
            "encounter:missing",
            "false",
        );
        assert_eq!(run(&b, &t, &q).await, ["p80", "p90"]);
        let q = has(
            "Patient",
            "Observation",
            "subject",
            "encounter:missing",
            "true",
        );
        assert!(run(&b, &t, &q).await.is_empty());
    }

    /// #1302: with `:missing` the value is `true`/`false`, whatever the
    /// terminal's type — it is never prefix-parsed.
    #[tokio::test]
    async fn missing_terminal_value_is_not_prefix_parsed() {
        let b = backend();
        let t = tenant();
        let reg = b.search_param_registry(&t);
        let registry = reg.read();
        for split_commas in [false, true] {
            let (ty, values) = parse_terminal_values(
                &registry,
                "Patient",
                "birthdate",
                &[SearchValue::eq("true")],
                Some(&SearchModifier::Missing),
                split_commas,
            );
            assert_eq!(ty, SearchParamType::Date);
            assert_eq!(pairs(&values), [(SearchPrefix::Eq, "true")]);
        }
    }

    /// #1302: a modifier the terminal's type does not define is the same
    /// error a direct search gets, not a silently unmodified search.
    #[tokio::test]
    async fn terminal_modifier_invalid_for_type_is_rejected() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;

        let message = |q: SearchQuery| {
            let (b, t) = (&b, &t);
            async move {
                match resolve_chains(b, t, &q).await {
                    Err(StorageError::Search(SearchError::QueryParseError { message })) => message,
                    other => panic!("expected a query parse error, got {other:?}"),
                }
            }
        };

        // Procedure?subject:Patient.birthdate:exact=1980-05-06
        let q = forward_modified(
            "Procedure",
            &[("subject", "Patient", "birthdate")],
            SearchModifier::Exact,
            &["1980-05-06"],
        );
        assert_eq!(
            message(q).await,
            "search modifier ':exact' is not supported for date parameter 'birthdate' \
             (in 'subject:Patient.birthdate:exact')"
        );

        // Patient?_has:Procedure:subject:status:exact=completed
        let q = has(
            "Patient",
            "Procedure",
            "subject",
            "status:exact",
            "completed",
        );
        assert_eq!(
            message(q).await,
            "search modifier ':exact' is not supported for token parameter 'status' \
             (in '_has:Procedure:subject:status:exact')"
        );

        // A modifier left in the parameter name is refused, not searched as
        // an unknown parameter. (REST rejects one that is not a modifier at
        // all before a query is built.)
        let mut q = SearchQuery::new("Patient");
        q.reverse_chains.push(ReverseChainedParameter::terminal(
            "Procedure",
            "subject",
            "status:not",
            SearchValue::eq("completed"),
        ));
        assert!(
            message(q)
                .await
                .contains("carries its modifier in the parameter name")
        );
    }

    /// #1317: a terminology-backed modifier on the terminal parameter is
    /// rejected unless the caller has a terminology server — the terminal
    /// search would otherwise run it literally. `:above` / `:below` count only
    /// on a token terminal.
    #[tokio::test]
    async fn terminal_modifier_needing_terminology_is_rejected() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;

        let required = |q: SearchQuery| {
            let (b, t) = (&b, &t);
            async move {
                match resolve_chains(b, t, &q).await {
                    Err(StorageError::Search(SearchError::TerminologyRequired {
                        modifier,
                        param,
                    })) => (modifier, param),
                    other => panic!("expected a terminology-required error, got {other:?}"),
                }
            }
        };
        let of = |m: &str, p: &str| (m.to_string(), p.to_string());

        // Procedure?subject:Patient.gender:in=… / :below=…
        let q = forward_modified(
            "Procedure",
            &[("subject", "Patient", "gender")],
            SearchModifier::In,
            &["http://example.org/vs"],
        );
        assert_eq!(required(q).await, of("in", "subject:Patient.gender"));
        let q = forward_modified(
            "Procedure",
            &[("subject", "Patient", "gender")],
            SearchModifier::Below,
            &["http://hl7.org/fhir/administrative-gender|male"],
        );
        assert_eq!(required(q).await, of("below", "subject:Patient.gender"));

        // Patient?_has:Procedure:subject:status:in=… / :above=…
        let q = has("Patient", "Procedure", "subject", "status:in", "http://vs");
        assert_eq!(required(q).await, of("in", "_has:Procedure:subject:status"));
        let q = has("Patient", "Procedure", "subject", "status:above", "s|c");
        assert_eq!(
            required(q).await,
            of("above", "_has:Procedure:subject:status")
        );

        // Structural on a reference terminal: never needs terminology.
        // Procedure?subject:Patient.general-practitioner:below=Practitioner/x
        let q = forward_modified(
            "Procedure",
            &[("subject", "Patient", "general-practitioner")],
            SearchModifier::Below,
            &["Practitioner/x"],
        );
        assert!(resolve_chains(&b, &t, &q).await.is_ok());

        // #1339: a terminology modifier the terminal's type does not define is
        // a parse error (`400`), not a missing terminology server (`501`) —
        // with or without one.
        let expander = FakeExpander::new(TerminologyExpansion::Tokens("completed".into()));
        for options in [
            ChainResolveOptions::default(),
            ChainResolveOptions {
                terminology: Some(&expander),
                ..Default::default()
            },
        ] {
            for q in [
                // Procedure?subject:Patient.birthdate:in=… / .family:below=…
                forward_modified(
                    "Procedure",
                    &[("subject", "Patient", "birthdate")],
                    SearchModifier::In,
                    &["http://example.org/vs"],
                ),
                forward_modified(
                    "Procedure",
                    &[("subject", "Patient", "family")],
                    SearchModifier::Below,
                    &["Smith"],
                ),
                has("Patient", "Procedure", "subject", "date:in", "http://vs"),
                has("Patient", "Procedure", "subject", "date:above", "2020"),
            ] {
                match resolve_chains_with(&b, &t, &q, options).await {
                    Err(StorageError::Search(SearchError::QueryParseError { message })) => {
                        assert!(message.contains("is not supported for"), "{message}")
                    }
                    other => panic!("expected a query parse error, got {other:?}"),
                }
            }
        }
        // … and the terminology server is never asked about it (#1365).
        assert_eq!(expander.calls(), vec![]);
    }

    /// #1365: over an untyped polymorphic hop the terminal param can be typed
    /// differently per target type. A modifier valid on at least one of them is
    /// accepted, and only those types are searched.
    #[tokio::test]
    async fn terminal_modifier_valid_on_one_polymorphic_target_is_accepted() {
        let b = backend();
        let t = tenant();
        for resource in [
            json!({ "resourceType": "Questionnaire", "id": "q1", "status": "active",
                    "useContext": [{ "code": { "code": "focus" },
                                     "valueCodeableConcept": { "coding": [
                                         { "system": "http://cs", "code": "focus" }] } }] }),
            json!({ "resourceType": "Provenance", "id": "prov1", "recorded": "2020-01-01T00:00:00Z",
                    "target": [{ "reference": "Questionnaire/q1" }],
                    "agent": [{ "who": { "display": "x" } }] }),
        ] {
            let resource_type = resource["resourceType"].as_str().unwrap().to_string();
            b.create(&t, &resource_type, resource, FhirVersion::default())
                .await
                .unwrap();
        }
        let untyped = |modifier: Option<SearchModifier>, raw: &str| {
            SearchQuery::new("Provenance").with_parameter(SearchParameter {
                name: "target".to_string(),
                param_type: SearchParamType::Reference,
                modifier,
                values: vec![SearchValue::eq(raw)],
                chain: vec![crate::types::ChainedParameter {
                    reference_param: "target".to_string(),
                    target_type: None,
                    target_param: "context".to_string(),
                    has: None,
                }],
                components: vec![],
            })
        };

        // Positive control: `context` is a token on Questionnaire …
        assert_eq!(run(&b, &t, &untyped(None, "focus")).await, ["prov1"]);

        // … and a reference on ChargeItem / MedicationStatement, where alone
        // `:identifier` is valid. The first target type defining `context`
        // (ActivityDefinition, a token) used to decide for all of them.
        let q = untyped(Some(SearchModifier::Identifier), "http://ids|e1");
        assert!(run(&b, &t, &q).await.is_empty());

        // `:in` is valid on the token targets: a `501` without terminology,
        // expanded with it.
        let q = untyped(Some(SearchModifier::In), "http://vs");
        assert!(matches!(
            resolve_chains(&b, &t, &q).await,
            Err(StorageError::Search(
                SearchError::TerminologyRequired { .. }
            ))
        ));
        let expander = FakeExpander::new(TerminologyExpansion::Tokens("http://cs|focus".into()));
        assert_eq!(run_with(&b, &t, &q, &expander).await.unwrap(), ["prov1"]);
        assert_eq!(expander.calls().len(), 1);

        // Valid nowhere (`:exact` is a string modifier): still a parse error.
        let q = untyped(Some(SearchModifier::Exact), "focus");
        assert!(matches!(
            resolve_chains(&b, &t, &q).await,
            Err(StorageError::Search(SearchError::QueryParseError { .. }))
        ));
    }

    /// A terminology expander answering every call the same way, and recording
    /// what it was asked.
    struct FakeExpander {
        answer: TerminologyExpansion,
        calls: std::sync::Mutex<Vec<(String, String)>>,
        params: std::sync::Mutex<Vec<String>>,
    }

    impl FakeExpander {
        fn new(answer: TerminologyExpansion) -> Self {
            Self {
                answer,
                calls: std::sync::Mutex::new(Vec::new()),
                params: std::sync::Mutex::new(Vec::new()),
            }
        }

        /// `(modifier, value)` of every call.
        fn calls(&self) -> Vec<(String, String)> {
            self.calls.lock().unwrap().clone()
        }

        /// The parameter name every call was given, as the client wrote it.
        fn params(&self) -> Vec<String> {
            self.params.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl TerminologyExpander for FakeExpander {
        async fn expand(
            &self,
            param: &str,
            modifier: &SearchModifier,
            value: &str,
        ) -> TerminologyExpansion {
            self.calls
                .lock()
                .unwrap()
                .push((modifier.to_string(), value.to_string()));
            self.params.lock().unwrap().push(param.to_string());
            self.answer.clone()
        }
    }

    async fn run_with(
        b: &SqliteBackend,
        t: &TenantContext,
        query: &SearchQuery,
        expander: &FakeExpander,
    ) -> StorageResult<Vec<String>> {
        let options = ChainResolveOptions {
            terminology: Some(expander),
            ..Default::default()
        };
        let rewritten = resolve_chains_with(b, t, query, options).await?;
        let mut ids: Vec<String> = b
            .search(t, &rewritten)
            .await?
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect();
        ids.sort();
        Ok(ids)
    }

    /// #1365: a valid terminology modifier on a terminal parameter is expanded
    /// through the caller's expander — once, after the terminal has been typed
    /// — and the terminal search runs on the expansion.
    #[tokio::test]
    async fn terminal_terminology_modifier_is_expanded_by_the_caller() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;
        b.create(
            &t,
            "Patient",
            json!({ "resourceType": "Patient", "id": "pf", "gender": "female" }),
            FhirVersion::default(),
        )
        .await
        .unwrap();
        b.create(
            &t,
            "Procedure",
            json!({ "resourceType": "Procedure", "id": "prf", "status": "completed",
                    "subject": { "reference": "Patient/pf" } }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

        // Procedure?subject:Patient.gender:in=http://vs → gender=female,other
        let tokens = TerminologyExpansion::Tokens("female,other".into());
        let expander = FakeExpander::new(tokens.clone());
        let q = forward_modified(
            "Procedure",
            &[("subject", "Patient", "gender")],
            SearchModifier::In,
            &["http://vs"],
        );
        assert_eq!(run_with(&b, &t, &q, &expander).await.unwrap(), ["prf"]);
        assert_eq!(
            expander.calls(),
            [("in".to_string(), "http://vs".to_string())]
        );

        // Patient?_has:Procedure:subject:status:below=s|c — nobody has that status.
        let expander = FakeExpander::new(tokens);
        let q = has("Patient", "Procedure", "subject", "status:below", "s|c");
        assert!(run_with(&b, &t, &q, &expander).await.unwrap().is_empty());
        assert_eq!(expander.calls(), [("below".to_string(), "s|c".to_string())]);
        let expander = FakeExpander::new(TerminologyExpansion::Tokens("completed".into()));
        assert_eq!(
            run_with(&b, &t, &q, &expander).await.unwrap(),
            ["p80", "p90", "pf"]
        );

        // Dropped (lenient handling): the chain no longer constrains.
        let expander = FakeExpander::new(TerminologyExpansion::Dropped);
        let q = forward_modified(
            "Procedure",
            &[("subject", "Patient", "gender")],
            SearchModifier::In,
            &["http://vs"],
        );
        assert_eq!(
            run_with(&b, &t, &q, &expander).await.unwrap(),
            ["pr1", "pr2", "pr3", "pr4", "prf"]
        );

        // A structural `:below` (reference terminal) is not the expander's.
        let expander = FakeExpander::new(TerminologyExpansion::Dropped);
        let q = forward_modified(
            "Procedure",
            &[("subject", "Patient", "general-practitioner")],
            SearchModifier::Below,
            &["Practitioner/x"],
        );
        assert!(run_with(&b, &t, &q, &expander).await.unwrap().is_empty());
        assert_eq!(expander.calls(), vec![]);

        // #3466: Dropped on a `_has` terminal: the `_has` no longer constrains.
        let expander = FakeExpander::new(TerminologyExpansion::Dropped);
        let q = has("Patient", "Procedure", "subject", "status:below", "s|c");
        let all_patients = run_with(&b, &t, &q, &expander).await.unwrap();
        let unfiltered = run_with(&b, &t, &SearchQuery::new("Patient"), &expander)
            .await
            .unwrap();
        assert_eq!(all_patients, unfiltered);
        assert!(all_patients.contains(&"pf".to_string()));

        // #3466: Failed (the caller refuses the search) is an error naming the
        // parameter and the reason, on a forward chain …
        let expander = FakeExpander::new(TerminologyExpansion::Failed("too-costly".into()));
        let q = forward_modified(
            "Procedure",
            &[("subject", "Patient", "gender")],
            SearchModifier::In,
            &["http://vs"],
        );
        match run_with(&b, &t, &q, &expander).await {
            Err(StorageError::Search(SearchError::QueryParseError { message })) => {
                assert!(
                    message.contains("'subject:Patient.gender:in=http://vs'"),
                    "{message}"
                );
                assert!(message.contains("too-costly"), "{message}");
            }
            other => panic!("expected a QueryParseError, got {other:?}"),
        }

        // … on a `_has` terminal …
        let q = has("Patient", "Procedure", "subject", "status:below", "s|c");
        match run_with(&b, &t, &q, &expander).await {
            Err(StorageError::Search(SearchError::QueryParseError { message })) => {
                assert!(
                    message.contains("'_has:Procedure:subject:status:below=s|c'"),
                    "{message}"
                );
                assert!(message.contains("too-costly"), "{message}");
            }
            other => panic!("expected a QueryParseError, got {other:?}"),
        }

        // … and not at all when the terminal needs no expansion.
        let q = forward_modified(
            "Procedure",
            &[("subject", "Patient", "general-practitioner")],
            SearchModifier::Below,
            &["Practitioner/x"],
        );
        assert!(run_with(&b, &t, &q, &expander).await.unwrap().is_empty());
        assert_eq!(
            expander.calls(),
            [
                ("in".to_string(), "http://vs".to_string()),
                ("below".to_string(), "s|c".to_string())
            ]
        );
        assert_eq!(
            expander.params(),
            ["subject:Patient.gender", "_has:Procedure:subject:status"]
        );

        // `:not-in` cannot be expanded: unanswerable with a server too, but
        // only once it is known to be valid for the terminal's type.
        let expander = FakeExpander::new(TerminologyExpansion::Dropped);
        for (q, valid) in [
            (
                has(
                    "Patient",
                    "Procedure",
                    "subject",
                    "status:not-in",
                    "http://vs",
                ),
                true,
            ),
            (
                has(
                    "Patient",
                    "Procedure",
                    "subject",
                    "date:not-in",
                    "http://vs",
                ),
                false,
            ),
        ] {
            match (run_with(&b, &t, &q, &expander).await, valid) {
                (
                    Err(StorageError::Search(SearchError::TerminologyRequired {
                        modifier, ..
                    })),
                    true,
                ) => {
                    assert_eq!(modifier, "not-in")
                }
                (Err(StorageError::Search(SearchError::QueryParseError { .. })), false) => {}
                (other, _) => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(expander.calls(), vec![]);
    }

    /// #3466: a failed expansion on the terminal of a nested `_has`, or of a
    /// chain ending in `_has`, refuses the search naming the whole key when
    /// the caller wants it refused, and lifts the whole parameter when it goes
    /// on without the filter.
    #[tokio::test]
    async fn failed_and_dropped_expansion_on_nested_and_chain_to_has() {
        let b = backend();
        let t = tenant();
        seed_chain_to_has(&b, &t).await;

        // Patient?_has:Encounter:subject:_has:Observation:encounter:code:in=http://vs
        let mut nested = SearchQuery::new("Patient");
        nested.reverse_chains.push(ReverseChainedParameter::nested(
            "Encounter",
            "subject",
            has_terminal("Observation", "encounter", "code:in", "http://vs"),
        ));
        // Encounter?patient._has:Observation:subject:code:in=http://vs
        let chained = chain_to_has(
            "Encounter",
            &[("patient", None)],
            has_terminal("Observation", "subject", "code:in", "http://vs"),
        );
        let cases = [
            (
                &nested,
                "_has:Encounter:subject:_has:Observation:encounter:code",
                SearchQuery::new("Patient"),
            ),
            (
                &chained,
                "patient._has:Observation:subject:code",
                SearchQuery::new("Encounter"),
            ),
        ];
        for (query, key, unconstrained) in cases {
            // Failed: an error naming the whole key and the reason.
            let expander = FakeExpander::new(TerminologyExpansion::Failed("HTTP 404".into()));
            match run_with(&b, &t, query, &expander).await {
                Err(StorageError::Search(SearchError::QueryParseError { message })) => {
                    assert!(
                        message.contains(&format!("'{key}:in=http://vs'")),
                        "{message}"
                    );
                    assert!(message.contains("HTTP 404"), "{message}");
                }
                other => panic!("expected a QueryParseError for {key}, got {other:?}"),
            }
            assert_eq!(expander.params(), [key]);

            // Dropped: the parameter no longer constrains the search.
            let expander = FakeExpander::new(TerminologyExpansion::Dropped);
            let ids = run_with(&b, &t, query, &expander).await.unwrap();
            let all = run_with(&b, &t, &unconstrained, &expander).await.unwrap();
            assert!(!all.is_empty());
            assert_eq!(ids, all, "{key}");
            assert_eq!(expander.params(), [key]);
        }
    }

    /// #1339: an error on the terminal parameter of a nested `_has` names the
    /// whole key, not just its innermost level.
    #[tokio::test]
    async fn nested_has_terminal_errors_name_the_full_key() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;

        // Patient?_has:Encounter:subject:_has:Procedure:encounter:<param>=…
        let nested = |param: &str| {
            let mut query = SearchQuery::new("Patient");
            query.reverse_chains.push(ReverseChainedParameter::nested(
                "Encounter",
                "subject",
                has_terminal("Procedure", "encounter", param, "http://example.org/vs"),
            ));
            query
        };

        match resolve_chains(&b, &t, &nested("status:in")).await {
            Err(StorageError::Search(SearchError::TerminologyRequired { modifier, param })) => {
                assert_eq!(modifier, "in");
                assert_eq!(
                    param,
                    "_has:Encounter:subject:_has:Procedure:encounter:status"
                );
            }
            other => panic!("expected a terminology-required error, got {other:?}"),
        }
        for param in ["status:exact", "date:in"] {
            match resolve_chains(&b, &t, &nested(param)).await {
                Err(StorageError::Search(SearchError::QueryParseError { message })) => {
                    assert!(
                        message.contains(&format!(
                            "'_has:Encounter:subject:_has:Procedure:encounter:{param}'"
                        )),
                        "{message}"
                    );
                }
                other => panic!("expected a query parse error, got {other:?}"),
            }
        }
    }

    /// Values a caller already parsed (non-`eq` prefix) pass through as given.
    #[tokio::test]
    async fn pre_parsed_values_pass_through() {
        let b = backend();
        let t = tenant();
        seed_dated(&b, &t).await;

        let mut q = forward("Procedure", SUBJECT_BIRTHDATE, &[]);
        q.parameters[0].values = vec![SearchValue::new(SearchPrefix::Ge, "1985-01-01")];
        assert_eq!(run(&b, &t, &q).await, ["pr3", "pr4"]);
    }

    /// A two-level chain over a wide intermediate set used to 500 with
    /// "Expression tree is too large (maximum depth 1000)" (#943): each hop
    /// searched one query carrying every intermediate reference as an OR of
    /// equals, and the final rewrite injected every matched id as an `_id` OR,
    /// both of which nest one level per value and trip SQLite's parse-depth
    /// limit past ~1000 terms. The resolver now chunks the reference hops and
    /// the `_id` filter is a flat `IN (...)`, so a wide chain resolves.
    #[tokio::test]
    async fn two_level_chain_over_wide_intermediate_set() {
        let b = backend();
        let t = tenant();

        // Comfortably past the depth-1000 limit so the un-chunked path fails.
        const N: usize = 1200;
        for i in 0..N {
            let pid = format!("p{i}");
            let eid = format!("e{i}");
            let oid = format!("o{i}");
            b.create(
                &t,
                "Patient",
                json!({ "resourceType": "Patient", "id": pid, "gender": "female" }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
            b.create(
                &t,
                "Encounter",
                json!({ "resourceType": "Encounter", "id": eid, "status": "finished",
                        "subject": { "reference": format!("Patient/{pid}") } }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
            b.create(
                &t,
                "Observation",
                json!({ "resourceType": "Observation", "id": oid, "status": "final",
                        "encounter": { "reference": format!("Encounter/{eid}") } }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        }

        // Observation?encounter.subject.gender=female (a two-hop forward chain;
        // `subject` is the reference param the sibling tests exercise).
        let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "encounter".to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![SearchValue::eq("female")],
            chain: vec![
                ChainedParameter {
                    reference_param: "encounter".to_string(),
                    target_type: Some("Encounter".to_string()),
                    target_param: "subject".to_string(),
                    has: None,
                },
                ChainedParameter {
                    reference_param: "subject".to_string(),
                    target_type: Some("Patient".to_string()),
                    target_param: "gender".to_string(),
                    has: None,
                },
            ],
            components: vec![],
        });

        let mut rewritten = resolve_chains(&b, &t, &query)
            .await
            .expect("wide chain resolves without a depth-1000 failure");
        // One page big enough to hold every match, so the assertion sees the
        // full result rather than a default-capped page.
        rewritten.count = Some((N + 10) as u32);
        let result = b
            .search(&t, &rewritten)
            .await
            .expect("the rewritten _id filter prepares as a flat IN list");
        assert_eq!(
            result.resources.items.len(),
            N,
            "every observation whose encounter's patient is female matches"
        );
    }

    #[test]
    fn fan_out_budget_counts_one_search_per_chunk_and_type() {
        let mut fan_out = FanOut { left: 10 };
        fan_out.spend(0, 3).unwrap();
        assert_eq!(fan_out.left, 10);
        fan_out.spend(1, 1).unwrap();
        assert_eq!(fan_out.left, 9);
        fan_out.spend(CHAIN_VALUE_CHUNK, 2).unwrap();
        assert_eq!(fan_out.left, 7);
        fan_out.spend(CHAIN_VALUE_CHUNK + 1, 3).unwrap();
        assert_eq!(fan_out.left, 1);

        let refused = fan_out.spend(CHAIN_VALUE_CHUNK + 1, 1);
        assert!(
            matches!(
                refused,
                Err(StorageError::Search(SearchError::TooManyResults { count, max }))
                    if count == CHAIN_VALUE_CHUNK + 1 && max == CHAIN_VALUE_CHUNK
            ),
            "{refused:?}"
        );
        assert_eq!(fan_out.left, 1, "a refused hop takes nothing");
        let refused = fan_out.spend(1, 2);
        assert!(
            matches!(
                refused,
                Err(StorageError::Search(SearchError::TooManyResults {
                    count: 1,
                    max: 0
                }))
            ),
            "{refused:?}"
        );
        fan_out.spend(CHAIN_VALUE_CHUNK, 1).unwrap();
        assert_eq!(fan_out.left, 0);
    }

    #[test]
    fn fan_out_default_budget_is_one_hop_at_the_id_ceiling_through_one_type() {
        let mut fan_out = FanOut::new();
        assert_eq!(fan_out.left, MAX_CHAIN_FAN_OUT);
        fan_out.spend(MAX_HOP_IDS, 1).unwrap();
        assert_eq!(fan_out.left, 0);
        // A second hop, or a second candidate type, of that width does not fit.
        assert!(fan_out.spend(1, 1).is_err());
        assert!(FanOut::new().spend(MAX_HOP_IDS, 2).is_err());
        assert!(FanOut::new().spend(MAX_HOP_IDS / 2, 2).is_ok());
    }

    /// #3554: an untyped hop over an any-type reference starts the next hop
    /// only from the types that define its reference parameter, so the chain
    /// costs one search per chunk of each of those, not of every resource
    /// type, and fits a budget that all of them together would not.
    #[tokio::test]
    async fn a_hop_is_searched_only_on_types_that_define_its_reference() {
        let b = backend();
        let t = tenant();
        let (parents, _) = {
            let reg = b.search_param_registry(&t);
            let registry = reg.read();
            let hops = [
                ChainedParameter {
                    reference_param: "target".to_string(),
                    target_type: None,
                    target_param: String::new(),
                    has: None,
                },
                ChainedParameter {
                    reference_param: "patient".to_string(),
                    target_type: None,
                    target_param: "gender".to_string(),
                    has: None,
                },
            ];
            let types = hop_target_types(&registry, "Provenance", &hops);
            for parent in &types.0[1] {
                assert!(registry.get_param(parent, "patient").is_some(), "{parent}");
            }
            // A parameter no candidate defines keeps every candidate.
            let unknown = [ChainedParameter {
                reference_param: "no-such-param".to_string(),
                target_type: None,
                target_param: "gender".to_string(),
                has: None,
            }];
            assert_eq!(
                hop_target_types(&registry, "Provenance", &unknown).0,
                [["Provenance".to_string()]]
            );
            types
        };
        assert_eq!(parents[0], ["Provenance"]);
        let with_patient = parents[1].len();
        assert!(parents[1].iter().any(|p| p == "Observation"));
        assert!(!parents[1].iter().any(|p| p == "Patient" || p == "Binary"));

        // 600 references (three chunks) behind the any-type hop.
        const PATIENTS: usize = 600;
        for i in 0..PATIENTS {
            b.create(
                &t,
                "Patient",
                json!({ "resourceType": "Patient", "id": format!("p{i}"), "gender": "female" }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        }
        for (resource_type, body) in [
            (
                "Observation",
                json!({ "resourceType": "Observation", "id": "o1", "status": "final",
                        "subject": { "reference": "Patient/p599" } }),
            ),
            (
                "Provenance",
                json!({ "resourceType": "Provenance", "id": "v1",
                        "target": [{ "reference": "Observation/o1" }] }),
            ),
            (
                "Provenance",
                json!({ "resourceType": "Provenance", "id": "v2",
                        "target": [{ "reference": "Patient/p0" }] }),
            ),
        ] {
            b.create(&t, resource_type, body, FhirVersion::default())
                .await
                .unwrap();
        }
        let query = SearchQuery::new("Provenance").with_parameter(SearchParameter {
            name: "target".to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![SearchValue::eq("female")],
            chain: vec![
                ChainedParameter {
                    reference_param: "target".to_string(),
                    target_type: None,
                    target_param: "patient".to_string(),
                    has: None,
                },
                ChainedParameter {
                    reference_param: "patient".to_string(),
                    target_type: None,
                    target_param: "gender".to_string(),
                    has: None,
                },
            ],
            components: vec![],
        });

        // Resolves under the default budget.
        let resolved = resolve_chains(&b, &t, &query).await.unwrap();
        assert_positive_id_rewrite(&resolved, &["v1"]);

        // Exactly one search per chunk and defining type, plus the one of
        // the hop back to Provenance.
        let needed = 3 * with_patient + 1;
        let refused = FAN_OUT_OVERRIDE
            .scope(needed - 1, resolve_chains(&b, &t, &query))
            .await;
        assert!(too_many(&refused).is_some(), "{refused:?}");
        let resolved = FAN_OUT_OVERRIDE
            .scope(needed, resolve_chains(&b, &t, &query))
            .await
            .unwrap();
        assert_positive_id_rewrite(&resolved, &["v1"]);
    }

    /// A hop wider than the searches left is refused, with the hop's width and
    /// the widest hop that would have fitted, and resolves once it fits.
    #[tokio::test]
    async fn a_hop_needing_more_searches_than_the_fan_out_ceiling_is_refused() {
        let b = backend();
        let t = tenant();
        // 600 references: three chunks of 250.
        const PATIENTS: usize = 600;
        for i in 0..PATIENTS {
            b.create(
                &t,
                "Patient",
                json!({ "resourceType": "Patient", "id": format!("p{i}"), "gender": "female" }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
            b.create(
                &t,
                "Observation",
                json!({ "resourceType": "Observation", "id": format!("o{i}"), "status": "final",
                        "subject": { "reference": format!("Patient/p{i}") } }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        }
        let query = forward(
            "Observation",
            &[("subject", "Patient", "gender")],
            &["female"],
        );

        let refused = FAN_OUT_OVERRIDE
            .scope(2, resolve_chains(&b, &t, &query))
            .await;
        assert_eq!(
            too_many(&refused),
            Some((PATIENTS, 2 * CHAIN_VALUE_CHUNK)),
            "{refused:?}"
        );

        let resolved = FAN_OUT_OVERRIDE
            .scope(3, resolve_chains(&b, &t, &query))
            .await
            .unwrap();
        let ids: usize = resolved
            .parameters
            .iter()
            .filter(|p| p.name == "_id")
            .map(|p| p.values.len())
            .sum();
        assert_eq!(ids, PATIENTS);
    }

    /// The ceiling is the chained parameter's, not one hop's: each hop of this
    /// two-hop chain needs two searches, and three do not cover both.
    #[tokio::test]
    async fn the_fan_out_ceiling_is_shared_by_the_hops_of_a_chain() {
        let b = backend();
        let t = tenant();
        const N: usize = 300;
        for i in 0..N {
            b.create(
                &t,
                "Patient",
                json!({ "resourceType": "Patient", "id": format!("p{i}"), "gender": "female" }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
            b.create(
                &t,
                "Encounter",
                json!({ "resourceType": "Encounter", "id": format!("e{i}"), "status": "finished",
                        "subject": { "reference": format!("Patient/p{i}") } }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
            b.create(
                &t,
                "Observation",
                json!({ "resourceType": "Observation", "id": format!("o{i}"), "status": "final",
                        "encounter": { "reference": format!("Encounter/e{i}") } }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        }
        let query = forward(
            "Observation",
            &[
                ("encounter", "Encounter", "subject"),
                ("subject", "Patient", "gender"),
            ],
            &["female"],
        );

        let refused = FAN_OUT_OVERRIDE
            .scope(3, resolve_chains(&b, &t, &query))
            .await;
        assert_eq!(
            too_many(&refused),
            Some((N, CHAIN_VALUE_CHUNK)),
            "{refused:?}"
        );

        let resolved = FAN_OUT_OVERRIDE
            .scope(4, resolve_chains(&b, &t, &query))
            .await
            .unwrap();
        let ids: usize = resolved
            .parameters
            .iter()
            .filter(|p| p.name == "_id")
            .map(|p| p.values.len())
            .sum();
        assert_eq!(ids, N);
    }

    #[tokio::test]
    async fn a_hop_past_its_ceiling_is_refused_not_truncated() {
        let storage = ScriptedPages::new(vec![
            scripted_page(&["a", "b"], Some("c1"), true),
            scripted_page(&["c", "d"], None, false),
        ]);
        let result = HOP_CAP_OVERRIDE
            .scope(3, drain_scripted(&storage, true))
            .await;
        assert!(
            matches!(
                result,
                Err(StorageError::Search(SearchError::TooManyResults {
                    count: 4,
                    max: 3
                }))
            ),
            "{result:?}"
        );

        let storage = ScriptedPages::new(vec![
            scripted_page(&["a", "b"], Some("c1"), true),
            scripted_page(&["c"], None, false),
        ]);
        let drained = HOP_CAP_OVERRIDE
            .scope(3, drain_scripted(&storage, true))
            .await
            .unwrap();
        assert_eq!(drained, ["a", "b", "c"]);
    }

    /// The pages of an internal search are handed over one at a time, and the
    /// search ends with the page that reports no successor.
    #[tokio::test]
    async fn hop_pages_are_handed_over_one_at_a_time() {
        let storage = ScriptedPages::new(vec![
            scripted_page(&["a", "b"], Some("c1"), true),
            scripted_page(&["c"], None, false),
        ]);
        let t = tenant();
        let mut pages = HopPages::new(SearchQuery::new("Patient"));
        let ids = |page: Option<Vec<StoredResource>>| -> Option<Vec<String>> {
            page.map(|items| items.iter().map(|r| r.id().to_string()).collect())
        };

        let first = pages.next_page(&storage, &t).await.unwrap();
        assert_eq!(ids(first), Some(vec!["a".to_string(), "b".to_string()]));
        assert_eq!(storage.calls.lock().unwrap().len(), 1);

        let second = pages.next_page(&storage, &t).await.unwrap();
        assert_eq!(ids(second), Some(vec!["c".to_string()]));
        assert_eq!(
            *storage.calls.lock().unwrap(),
            [(None, None), (Some("c1".to_string()), None)]
        );

        assert!(pages.next_page(&storage, &t).await.unwrap().is_none());
        assert_eq!(storage.calls.lock().unwrap().len(), 2);
    }

    async fn seed_observations_of(
        b: &SqliteBackend,
        t: &TenantContext,
        observations: usize,
        patients: usize,
    ) {
        for i in 0..observations {
            b.create(
                t,
                "Observation",
                json!({ "resourceType": "Observation", "id": format!("o{i}"), "status": "final",
                        "subject": { "reference": format!("Patient/p{}", i % patients) } }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        }
    }

    /// A `_has` hop drained page by page is bounded by the distinct
    /// references its sources yield, not by how many sources match: far more
    /// sources than the ceiling, spread over several internal pages, resolve
    /// when they refer to no more resources than the ceiling allows.
    #[tokio::test]
    async fn a_paged_has_hop_is_bounded_by_its_references_not_its_sources() {
        let b = backend();
        let t = tenant();
        const OBSERVATIONS: usize = 2 * RESOLVER_PAGE as usize + 50;
        seed_observations_of(&b, &t, OBSERVATIONS, 3).await;
        let query = has("Patient", "Observation", "subject", "status", "final");

        let paged = NoReferenceHook::new(&b);
        let resolved = HOP_CAP_OVERRIDE
            .scope(3, resolve_chains(&paged, &t, &query))
            .await
            .unwrap();
        assert_positive_id_rewrite(&resolved, &["p0", "p1", "p2"]);
        assert_eq!(
            paged.searches_of("Observation"),
            3,
            "the sources are read in pages of {RESOLVER_PAGE}"
        );

        let refused = HOP_CAP_OVERRIDE
            .scope(2, resolve_chains(&NoReferenceHook::new(&b), &t, &query))
            .await;
        assert_eq!(too_many(&refused), Some((3, 2)), "{refused:?}");
    }

    /// The paged `_has` hop is refused at the same point, with the same
    /// count, as the one read from the reference index.
    #[tokio::test]
    async fn a_paged_has_hop_is_refused_where_the_indexed_one_is() {
        let b = backend();
        let t = tenant();
        seed_observations_of(&b, &t, 10, 5).await;
        let query = has("Patient", "Observation", "subject", "status", "final");

        for cap in [4, 5] {
            let indexed = HOP_CAP_OVERRIDE
                .scope(cap, resolve_chains(&b, &t, &query))
                .await;
            let paged = HOP_CAP_OVERRIDE
                .scope(cap, resolve_chains(&NoReferenceHook::new(&b), &t, &query))
                .await;
            if cap == 4 {
                assert_eq!(too_many(&indexed), Some((5, 4)), "{indexed:?}");
                assert_eq!(too_many(&paged), Some((5, 4)), "{paged:?}");
            } else {
                let expected = ["p0", "p1", "p2", "p3", "p4"];
                assert_positive_id_rewrite(&indexed.unwrap(), &expected);
                assert_positive_id_rewrite(&paged.unwrap(), &expected);
            }
        }
    }

    /// A reference several sources share is yielded once.
    #[tokio::test]
    async fn a_paged_has_hop_yields_each_reference_once() {
        let b = backend();
        let t = tenant();
        seed_observations_of(&b, &t, 6, 2).await;
        let query = has("Patient", "Observation", "subject", "status", "final");

        let resolved = resolve_chains(&NoReferenceHook::new(&b), &t, &query)
            .await
            .unwrap();
        let mut ids: Vec<&str> = resolved
            .parameters
            .iter()
            .filter(|p| p.name == "_id")
            .flat_map(|p| p.values.iter().map(|v| v.value.as_str()))
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, ["p0", "p1"]);
    }

    fn too_many(result: &StorageResult<SearchQuery>) -> Option<(usize, usize)> {
        match result {
            Err(StorageError::Search(SearchError::TooManyResults { count, max })) => {
                Some((*count, *max))
            }
            _ => None,
        }
    }

    /// A `_has` hop the provider answers from its reference index
    /// (`search_reference_values`) never pages through the source resources,
    /// and has the hop's ceiling all the same.
    #[tokio::test]
    async fn a_has_hop_read_from_the_reference_index_has_the_ceiling() {
        let b = backend();
        let t = tenant();
        for i in 0..5 {
            b.create(
                &t,
                "Observation",
                json!({ "resourceType": "Observation", "id": format!("o{i}"), "status": "final",
                        "subject": { "reference": format!("Patient/p{i}") } }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        }
        let query = has("Patient", "Observation", "subject", "status", "final");

        let refused = HOP_CAP_OVERRIDE
            .scope(4, resolve_chains(&b, &t, &query))
            .await;
        assert_eq!(too_many(&refused), Some((5, 4)), "{refused:?}");

        let resolved = HOP_CAP_OVERRIDE
            .scope(5, resolve_chains(&b, &t, &query))
            .await
            .unwrap();
        assert_positive_id_rewrite(&resolved, &["p0", "p1", "p2", "p3", "p4"]);
    }

    /// The ceiling is the hop's, not one search's: a hop is searched in
    /// chunks of the previous hop's references, and every chunk here stays
    /// under the ceiling while their union passes it.
    #[tokio::test]
    async fn a_hop_whose_chunks_together_pass_the_ceiling_is_refused() {
        let b = backend();
        let t = tenant();
        const PATIENTS: usize = 300;
        // 350 Observations: one per patient, and a second for 50 of them. No
        // chunk of 250 patients has more than 300.
        for i in 0..PATIENTS {
            b.create(
                &t,
                "Patient",
                json!({ "resourceType": "Patient", "id": format!("p{i}"), "gender": "female" }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
            for j in 0..(if i < 50 { 2 } else { 1 }) {
                b.create(
                    &t,
                    "Observation",
                    json!({ "resourceType": "Observation", "id": format!("o{i}-{j}"),
                            "status": "final",
                            "subject": { "reference": format!("Patient/p{i}") } }),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
            }
        }
        let query = forward(
            "Observation",
            &[("subject", "Patient", "gender")],
            &["female"],
        );

        let refused = HOP_CAP_OVERRIDE
            .scope(PATIENTS, resolve_chains(&b, &t, &query))
            .await;
        let (count, max) = too_many(&refused).unwrap_or_else(|| panic!("{refused:?}"));
        assert_eq!(max, PATIENTS);
        assert!(count > PATIENTS && count <= 350, "{count}");

        let resolved = HOP_CAP_OVERRIDE
            .scope(350, resolve_chains(&b, &t, &query))
            .await
            .unwrap();
        let ids: usize = resolved
            .parameters
            .iter()
            .filter(|p| p.name == "_id")
            .map(|p| p.values.len())
            .sum();
        assert_eq!(ids, 350);
    }

    #[tokio::test]
    async fn drains_more_than_two_internal_pages_without_skipping_ids() {
        let b = backend();
        let t = tenant();
        const N: usize = 2101;
        for i in 0..N {
            let id = format!("paged-{i:04}");
            b.create(
                &t,
                "Patient",
                json!({ "resourceType": "Patient", "id": id }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        }

        let items = search_all_pages(&b, &t, SearchQuery::new("Patient"))
            .await
            .unwrap();
        assert_eq!(items.len(), N);
        let ids: HashSet<_> = items.iter().map(|r| r.id()).collect();
        assert_eq!(ids.len(), N, "a cursor boundary must not repeat a row");
        assert!(ids.contains("paged-0000"));
        assert!(ids.contains("paged-2100"));

        let id_pages = search_all_ids(&b, &t, SearchQuery::new("Patient"))
            .await
            .unwrap();
        let id_page_set: HashSet<_> = id_pages.iter().map(String::as_str).collect();
        assert_eq!(id_pages.len(), N);
        assert_eq!(id_page_set, ids, "id-only pages must match full pages");
    }

    /// #3154: the hop types of a multi-hop chain or `_has` are read from the
    /// query, so they are the same in a tenant that holds no matching data.
    #[tokio::test]
    async fn hop_types_are_listed_without_any_data() {
        let b = backend();
        let t = tenant();

        // Patient?_has:Encounter:subject:_has:Observation:encounter:code=MATCH
        let mut nested = SearchQuery::new("Patient");
        nested.reverse_chains.push(ReverseChainedParameter::nested(
            "Encounter",
            "subject",
            ReverseChainedParameter::terminal(
                "Observation",
                "encounter",
                "code",
                SearchValue::eq("MATCH"),
            ),
        ));
        assert_eq!(
            chain_hop_types(&b, &t, &nested),
            vec!["Encounter".to_string(), "Observation".to_string()]
        );

        // Observation?subject:Patient.organization:Organization.name=Acme
        let forward = SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "subject".to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![SearchValue::eq("Acme")],
            chain: vec![
                ChainedParameter {
                    reference_param: "subject".to_string(),
                    target_type: Some("Patient".to_string()),
                    target_param: "organization".to_string(),
                    has: None,
                },
                ChainedParameter {
                    reference_param: "organization".to_string(),
                    target_type: Some("Organization".to_string()),
                    target_param: "name".to_string(),
                    has: None,
                },
            ],
            components: vec![],
        });
        assert_eq!(
            chain_hop_types(&b, &t, &forward),
            vec![
                "Observation".to_string(),
                "Patient".to_string(),
                "Organization".to_string()
            ]
        );

        // Encounter?subject:Patient._has:Group:member:_id=g1
        let to_has = SearchQuery::new("Encounter").with_parameter(SearchParameter {
            name: "subject".to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![],
            chain: vec![ChainedParameter {
                reference_param: "subject".to_string(),
                target_type: Some("Patient".to_string()),
                target_param: "_has".to_string(),
                has: Some(Box::new(ReverseChainedParameter::terminal(
                    "Group",
                    "member",
                    "_id",
                    SearchValue::eq("g1"),
                ))),
            }],
            components: vec![],
        });
        assert_eq!(
            chain_hop_types(&b, &t, &to_has),
            vec![
                "Encounter".to_string(),
                "Patient".to_string(),
                "Group".to_string()
            ]
        );

        assert!(chain_hop_types(&b, &t, &SearchQuery::new("Patient")).is_empty());
    }

    /// An untyped hop over a polymorphic reference lists the declared targets
    /// that define the terminal parameter.
    #[tokio::test]
    async fn an_untyped_hop_lists_every_target_defining_the_terminal() {
        let b = backend();
        let t = tenant();

        // Observation?subject.name=x
        let query = SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "subject".to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![SearchValue::eq("x")],
            chain: vec![ChainedParameter {
                reference_param: "subject".to_string(),
                target_type: None,
                target_param: "name".to_string(),
                has: None,
            }],
            components: vec![],
        });
        let types = chain_hop_types(&b, &t, &query);
        assert_eq!(types[0], "Observation");
        assert!(types.contains(&"Patient".to_string()), "{types:?}");
        assert!(types.contains(&"Location".to_string()), "{types:?}");
    }
}

/// Heuristic fallback for inferring the target resource type of a reference
/// search parameter when the registry has no (or an ambiguous) target list.
///
/// This is the single source of truth shared by every backend's chain builder
/// (SQLite, PostgreSQL) and the composite storage layer, so all of them agree on
/// which type an untyped chain link resolves to. Callers reach it via
/// `crate::search::chain_resolver::infer_target_type`.
///
/// Note: this remains a hand-maintained heuristic rather than spec-derived data;
/// the longer-term fix is to pick the first declared target from the
/// SearchParameter registry. Keeping it in one place is the prerequisite for that
/// migration.
pub(crate) fn infer_target_type(ref_param: &str) -> String {
    match ref_param {
        "patient" | "subject" => "Patient".to_string(),
        "practitioner" | "performer" | "requester" | "author" => "Practitioner".to_string(),
        "organization" | "managingOrganization" | "custodian" => "Organization".to_string(),
        "encounter" | "context" => "Encounter".to_string(),
        "location" => "Location".to_string(),
        "device" => "Device".to_string(),
        "specimen" => "Specimen".to_string(),
        "medication" => "Medication".to_string(),
        "condition" => "Condition".to_string(),
        _ => {
            let mut chars = ref_param.chars();
            match chars.next() {
                Some(c) => c.to_uppercase().chain(chars).collect(),
                None => ref_param.to_string(),
            }
        }
    }
}
