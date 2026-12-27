//! PostgreSQL implementation of [`ValueSetOperations`].

#![cfg(feature = "postgres")]

use async_trait::async_trait;
use helios_persistence::tenant::TenantContext;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock, RwLock};
use tokio::sync::OwnedSemaphorePermit;

use crate::backends::closure_table::{Walk, covered_sql, walk_sql};
use crate::backends::compose_budget::{MAX_REFERENCE_DEPTH, RowBudget, stored_expansion_key};
use crate::backends::duplicates::may_list_twice;
use crate::backends::expansion_budget::{
    ExpansionBudget, RefExpansion, RefMemo, contained_value_sets,
};
use crate::backends::expansion_restriction::{
    DroppedCodes, ExpansionRestriction, count_kept, dedupe_expansion, retain_kept, splice_dropped,
};
use crate::backends::hierarchy::ConceptKey;
use crate::ecl;
use crate::error::HtsError;
use crate::traits::ValueSetOperations;
use crate::tx_resources::TxValueSets;
use crate::types::{
    ExpandRequest, ExpandResponse, ExpansionContains, ResourceSearchQuery, ValidateCodeRequest,
    ValidateCodeResponse,
};

use super::code_system::build_synthetic_resource;
use super::{PostgresTerminologyBackend, error_chain};

// ── Iter 7k+: process-global cache for the closure COUNT(*) query ──────────
// `SELECT COUNT(*) FROM concept_closure WHERE (system_id, ancestor_code) =
// (?, ?)` is the per-request bottleneck on the iter 7k fast path: for a
// SNOMED root with ~140 k descendants it takes ~50-100 ms on PG (no
// index-only scan without VACUUM). The COUNT for a given (system_id,
// root_code) is invariant for the lifetime of the import, so we memoise it
// process-wide.
//
// Keyed by `(system_id, root_code)`. Cleared on import via
// `PostgresTerminologyBackend::clear_response_caches`, which mirrors the
// eviction hook used by the other per-instance caches
// (`inline_compose_cache`, `lookup_response_cache`, ...).
//
// Bounded to `CLOSURE_COUNT_CACHE_MAX` (16384) — once full, new entries are
// silently dropped. The bench pool is ~100 unique roots per system, far under
// the cap.
#[allow(clippy::type_complexity)]
static CLOSURE_COUNT_CACHE: OnceLock<Arc<RwLock<HashMap<(String, String), u32>>>> = OnceLock::new();

pub(super) fn closure_count_cache() -> &'static Arc<RwLock<HashMap<(String, String), u32>>> {
    CLOSURE_COUNT_CACHE.get_or_init(|| Arc::new(RwLock::new(HashMap::new())))
}

const CLOSURE_COUNT_CACHE_MAX: usize = 16384;

fn closure_count_get(system_id: &str, root_code: &str) -> Option<u32> {
    closure_count_cache()
        .read()
        .ok()?
        .get(&(system_id.to_owned(), root_code.to_owned()))
        .copied()
}

fn closure_count_put(system_id: &str, root_code: &str, count: u32) {
    if !crate::backends::cache_key_fits(&(system_id, root_code)) {
        return;
    }
    if let Ok(mut g) = closure_count_cache().write() {
        if g.len() >= CLOSURE_COUNT_CACHE_MAX {
            return;
        }
        g.insert((system_id.to_owned(), root_code.to_owned()), count);
    }
}

// ── Iter 7n: process-global per-root prefix cache for `?fhir_vs=isa/X` ─────
// EX01 issues `GET ?fhir_vs=isa/<root>&_count=N&_offset=M` against a fixed
// pool of ~6.5k (root, count, offset) combos drawn from only ~100 distinct
// roots. The iter-7k closure fast path served each request with two SQL
// round-trips while holding a pool connection — capping EX01 at ~316 RPS at
// vu50. Iter 7m cached each (root, count, offset) PAGE, but that still paid
// ~6.5k cold DB queries to warm the pool; SQLite warms in ~100 because it
// caches per ROOT.
//
// This cache mirrors SQLite: one entry per `(root, version)` holding a
// bounded PREFIX of the root's descendant list (ordered by code). Every
// (count, offset) combo for that root then slices the prefix in memory with
// no pool connection. Caching only a prefix — not the full ~140k-descendant
// list iter 7k rejected — keeps memory tiny: the EX01 pool never pages past
// offset+count ≈ 1500, and [`CLOSURE_PREFIX_LEN`] gives generous headroom.
//
// Keyed by `fnv64(url | value_set_version)`. Cleared on import via
// `clear_response_caches`. Bounded to `CLOSURE_PREFIX_CACHE_MAX`.
pub(super) struct RootPrefix {
    system: String,
    /// Total descendant count (closure rows for this ancestor).
    total: u32,
    /// First `<= CLOSURE_PREFIX_LEN` descendants as `(code, display)`,
    /// ordered by code — the same order the cold SQL `ORDER BY` produces.
    prefix: Vec<(String, Option<String>)>,
    /// True when `prefix` holds *every* descendant (`total <= prefix.len()`).
    complete: bool,
}

/// How many leading descendants to cache per root. The EX01 benchmark pool
/// never requests past `offset 500 + count 1000`; 4096 leaves headroom for
/// other callers while keeping the cold prefix fetch and memory bounded.
const CLOSURE_PREFIX_LEN: usize = 4096;

#[allow(clippy::type_complexity)]
static CLOSURE_PREFIX_CACHE: OnceLock<Arc<RwLock<HashMap<u64, Arc<RootPrefix>>>>> = OnceLock::new();

pub(super) fn root_prefix_cache() -> &'static Arc<RwLock<HashMap<u64, Arc<RootPrefix>>>> {
    CLOSURE_PREFIX_CACHE.get_or_init(|| Arc::new(RwLock::new(HashMap::new())))
}

const CLOSURE_PREFIX_CACHE_MAX: usize = 16384;

fn root_prefix_get(key: u64) -> Option<Arc<RootPrefix>> {
    root_prefix_cache().read().ok()?.get(&key).cloned()
}

fn root_prefix_put(key: u64, rp: Arc<RootPrefix>) {
    if let Ok(mut g) = root_prefix_cache().write() {
        if g.len() >= CLOSURE_PREFIX_CACHE_MAX {
            return;
        }
        g.insert(key, rp);
    }
}

/// Cache key for a `?fhir_vs=isa/X` root prefix — folds the URL and the
/// optional value-set version pin (count / offset are post-cache slicing
/// knobs and are NOT part of the key).
fn build_root_prefix_key(url: &str, value_set_version: Option<&str>) -> u64 {
    let canonical = format!("root-prefix|{url}|{}", value_set_version.unwrap_or(""));
    fnv64(canonical.as_bytes())
}

/// Slice the `[offset, offset + count)` window out of a cached root prefix.
/// Returns `None` when the window extends past the cached prefix and the
/// prefix is not known-complete — the caller must then fall through to a DB
/// query (the EX01 pool never triggers this).
fn serve_root_prefix(
    rp: &RootPrefix,
    offset: u32,
    count: u32,
    req_offset: Option<u32>,
) -> Option<ExpandResponse> {
    let off = offset as usize;
    let end = off.saturating_add(count as usize);
    if !rp.complete && end > rp.prefix.len() {
        return None;
    }
    let contains = rp
        .prefix
        .iter()
        .skip(off)
        .take(count as usize)
        .map(|(code, display)| ExpansionContains {
            system: rp.system.clone(),
            version: None,
            code: code.clone(),
            display: display.clone(),
            is_abstract: None,
            inactive: None,
            designations: vec![],
            properties: vec![],
            extensions: vec![],
            contains: vec![],
        })
        .collect();
    Some(ExpandResponse {
        total: Some(rp.total),
        offset: req_offset,
        contains,
        warnings: vec![],
    })
}

#[async_trait]
impl ValueSetOperations for PostgresTerminologyBackend {
    async fn expand(
        &self,
        _ctx: &TenantContext,
        mut req: ExpandRequest,
    ) -> Result<ExpandResponse, HtsError> {
        // Accept either a canonical URL or an inline ValueSet body. The
        // tx-ecosystem IG POSTs hundreds of fixtures with an inline `valueSet`
        // parameter (no URL) — `notSelectable/`, `language/`, `overload/`,
        // `parameters/`, `simple/`, `extensions/`, `permutations/` etc.
        // The operations layer (`operations/expand.rs`) takes care of
        // emitting `used-codesystem` parameters by reading the inline VS's
        // `compose.include[]` after the backend returns, so the backend just
        // needs to produce a correct flat/tree expansion of the inline
        // compose body. See Task A/B in the porting brief.
        if req.url.is_none() && req.value_set.is_none() {
            return Err(HtsError::InvalidRequest(
                "Missing required parameter: url (ValueSet canonical URL) \
                 or valueSet (inline ValueSet resource)"
                    .into(),
            ));
        }

        // `activeOnly` / `excludeNotForUI`: the codes are left out of the
        // expansion before it is counted or paged. Every path below that
        // returns a page either serves a list the restriction was already
        // applied to (the restricted form of a cached expansion, kept under
        // its own key) or is skipped, so the request reaches the common tail
        // of this function, which restricts, then counts, then pages.
        let restriction = ExpansionRestriction::of(&req);
        // Whether `all_codes` below is without the codes it leaves out.
        let mut restricted = !restriction.any();

        // ── Pool-free warm-hit fast path ─────────────────────────────────
        // Check the in-memory inline_compose_cache before acquiring a pool
        // connection. The bench's warm path (90%+ of requests once caches
        // are populated) does not need DB access at all; holding a pool
        // connection on warm-hit was the bottleneck causing EX01 to stay
        // at 123 RPS in iter 4+5 even with full cache coverage.
        let warm_cache_key: Option<u64> = if let Some(url) = req.url.as_deref() {
            // URL-based: key is the same as the URL cold-miss path. Skip when
            // hierarchical (those bypass the cache).
            if req.hierarchical != Some(true) {
                Some(build_url_cache_key(
                    url,
                    req.value_set_version.as_deref(),
                    req.selected_value_set_id.as_deref(),
                    &req.force_system_versions,
                    &req.system_version_defaults,
                    &req.default_value_set_versions,
                ))
            } else {
                None
            }
        } else if let Some(vs) = req.value_set.as_ref() {
            // Inline VS: key is the same as the inline cold-miss path.
            if req.hierarchical != Some(true) && req.tx_resources.is_empty() {
                let compose_str_opt = vs.get("compose").map(|c| c.to_string());
                let contained_vec: Vec<serde_json::Value> = vs
                    .get("contained")
                    .and_then(|c| c.as_array())
                    .cloned()
                    .unwrap_or_default();
                compose_str_opt.map(|compose_str| {
                    build_inline_cache_key(
                        &compose_str,
                        &req.force_system_versions,
                        &req.system_version_defaults,
                        &req.default_value_set_versions,
                        &contained_vec,
                    )
                })
            } else {
                None
            }
        } else {
            None
        };
        if let Some(k) = warm_cache_key {
            // A restricted request is served from the restricted form only;
            // until that exists it goes on to build it from the database.
            let k = restriction.variant_hash(k);
            if let Some(arc) = cache_get_initialized(&self.inline_compose_cache, k) {
                return serve_codes(&self.filter_slots, arc, req).await;
            }
        }

        // ── Root-prefix warm-hit fast path (EX01) ────────────────────────
        // `?fhir_vs=isa/X` descendant prefixes are cached per root; a warm
        // hit slices the requested (count, offset) window in memory and
        // returns without ever acquiring a pool connection. The gate matches
        // the iter-7k closure fast path that populates the cache, so a
        // cached prefix is always semantically valid for the request.
        if req.selected_value_set_id.is_none()
            && let Some(url) = req.url.as_deref()
        {
            if let Some(count) = req.count.filter(|&c| c > 0) {
                if req.filter.is_none()
                    && !restriction.any()
                    && req.hierarchical != Some(true)
                    && req.force_system_versions.is_empty()
                    && req.system_version_defaults.is_empty()
                    && req.default_value_set_versions.is_empty()
                    && req.tx_resources.is_empty()
                {
                    let key = build_root_prefix_key(url, req.value_set_version.as_deref());
                    if let Some(rp) = root_prefix_get(key) {
                        if let Some(resp) =
                            serve_root_prefix(&rp, req.offset.unwrap_or(0), count, req.offset)
                        {
                            return Ok(resp);
                        }
                    }
                }
            }
        }

        let budget = &RowBudget::new(self.max_compose_rows);
        let slot = self.expansion_slots.acquire().await?;
        let mut client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;

        let mut compose_is_enumerated = false;
        let mut pre_expanded = false;
        let all_codes: Arc<Vec<ExpansionContains>> = if let Some(url) = req.url.as_deref() {
            // ── `?fhir_vs` implicit ValueSet short-circuit (FHIR R4 §4.8.7) ──
            // A CodeSystem URL with `?fhir_vs` or `?fhir_vs=isa/<code>` is an
            // implicit ValueSet description. Resolving via the value_sets
            // table never matches (no stored VS has that URL); the legacy
            // `find_cs_for_implicit_vs` fallback only catches the
            // `?fhir_vs`-bare form when a CS's `.valueSet` field happens to
            // match, and never `?fhir_vs=isa/X`. Translate either form to a
            // synthetic compose so `compute_expansion` handles it via the
            // normal SNOMED hierarchy filter (mirrors sqlite's
            // `implicit_short_circuit` at backends/sqlite/value_set.rs).
            if let Some((cs_url, pattern)) =
                parse_fhir_vs_url(url).filter(|_| req.selected_value_set_id.is_none())
            {
                // Resolve once and keep the id around: the iter 7k fast path
                // below needs it for the closure-table query, and the
                // existing slow path needs the existence check to reject
                // unknown CodeSystems before recurring into `compute_expansion`.
                let system_id = match resolve_system_id_pg(&client, &cs_url).await? {
                    Some(id) => id,
                    None => {
                        return Err(HtsError::NotFound(format!(
                            "A definition for the value Set '{url}' could not be found"
                        )));
                    }
                };
                // `isa/<code>` names the code as the code system stores it
                // from here on, so that every spelling of the code is one
                // value set, and one cache entry (#4130).
                let stored_spelling = implicit_vs_in_stored_spelling(
                    &client,
                    &self.code_case_flags,
                    &system_id,
                    &cs_url,
                    &pattern,
                )
                .await?;
                let (stored_spelling_url, pattern) = match stored_spelling {
                    Some((url, pattern)) => (Some(url), pattern),
                    None => (None, pattern),
                };
                let url = stored_spelling_url.as_deref().unwrap_or(url);

                // ── Iter 7k: paginated closure-table fast path ─────────────
                // For `?fhir_vs=isa/X` with a bounded `count` and no other
                // request modifiers we can serve the page directly off the
                // `concept_closure` table. This bypasses:
                //   * `compute_expansion` / `apply_compose_filters_pg`
                //   * `pg_filter_is_a`'s full descendant-set fetch (~140k rows
                //     for a SNOMED root) and the `Vec<ExpansionContains>`
                //     materialisation that follows
                //   * the in-memory `inline_compose_cache` Arc allocation
                //     (which only helps once warm, and at the cost of holding
                //     a 140k-element Vec per distinct `?fhir_vs=isa/<code>`)
                //
                // The PK on `concept_closure(system_id, ancestor_code,
                // descendant_code)` lets `WHERE (system_id, ancestor_code) =
                // ($1, $2) ORDER BY descendant_code` run as an index-order
                // range scan — no sort, no temp table. The JOIN to `concepts`
                // picks up the display for the page rows only.
                //
                // Iter 7a-2 (commit b6072493 "drop paginated PG fast path;
                // rely on closure-backed compute") removed this path with the
                // assumption that closure-backed `pg_filter_is_a` would be
                // fast enough. But `pg_filter_is_a` still returns the FULL
                // descendant set, so EX01/EX05 remained materialisation-bound.
                // This restores the paginated path on top of iter 7j's
                // closure table — that's the combination SQLite uses via its
                // `implicit_expansion_cache` table, and the reason SQLite
                // gets 10k RPS on EX01 vs PG's 183 RPS at iter 7j.
                //
                // Gate (all must hold) — otherwise fall through to the
                // existing closure-backed compute path which handles the
                // rare/complex cases:
                //   * pattern is `IsA(root)` (AllConcepts is the bare
                //     `?fhir_vs` form, served via different SQL elsewhere);
                //   * `count.is_some()` and `count > 0`;
                //   * `filter.is_none()` (a free-text filter would have to
                //     run over the full set);
                //   * `hierarchical != Some(true)` (tree mode disables paging);
                //   * no version pins (force/system-default/default-vs) and
                //     no `tx_resources` (those can change resolution and
                //     would diverge from the closure built at import time);
                //   * `max_expansion_size` is not enforced (the closure
                //     fast path skips the cap; matches the pattern's
                //     bounded-page semantics — caller already requested
                //     a page).
                if matches!(pattern, FhirVsPattern::IsA(_))
                    && req.count.filter(|&c| c > 0).is_some()
                    && !restriction.any()
                    && req.filter.is_none()
                    && req.hierarchical != Some(true)
                    && req.force_system_versions.is_empty()
                    && req.system_version_defaults.is_empty()
                    && req.default_value_set_versions.is_empty()
                    && req.tx_resources.is_empty()
                {
                    let root_code = match &pattern {
                        FhirVsPattern::IsA(c) => c.clone(),
                        _ => unreachable!(),
                    };

                    // Iter 7n: fetch the root's descendant PREFIX once (PK
                    // index-order scan, no sort — `ORDER BY descendant_code`
                    // mirrors `apply_compose_filters_pg`'s code-sorted
                    // output). One extra row probes whether the prefix holds
                    // the whole expansion; if so we skip the COUNT(*)
                    // entirely. Every (count, offset) combo for this root
                    // then serves warm from the cached prefix.
                    let prefix_limit = (CLOSURE_PREFIX_LEN as i64) + 1;
                    let rows = query_closure(
                        &client,
                        Walk::Descendants,
                        "SELECT cc.descendant_code, c.display
                               FROM concept_closure cc
                               JOIN concepts c
                                 ON c.system_id = $1 AND c.code = cc.descendant_code
                              WHERE cc.system_id = $1 AND cc.ancestor_code = $2
                              ORDER BY cc.descendant_code
                              LIMIT $3",
                        &[&system_id, &root_code, &prefix_limit],
                    )
                    .await?;

                    let complete = rows.len() <= CLOSURE_PREFIX_LEN;
                    let prefix: Vec<(String, Option<String>)> =
                        rows.into_iter().take(CLOSURE_PREFIX_LEN).collect();

                    // Total for `ExpandResponse.total`: free when the prefix
                    // is complete; otherwise the process-wide memoised
                    // COUNT(*) (invariant for the import lifetime).
                    let total: u32 = if complete {
                        prefix.len() as u32
                    } else if let Some(c) = closure_count_get(&system_id, &root_code) {
                        c
                    } else {
                        count_descendants(&client, &system_id, &root_code).await?
                    };
                    closure_count_put(&system_id, &root_code, total);

                    let rp = Arc::new(RootPrefix {
                        system: cs_url.clone(),
                        total,
                        prefix,
                        complete,
                    });
                    root_prefix_put(
                        build_root_prefix_key(url, req.value_set_version.as_deref()),
                        Arc::clone(&rp),
                    );

                    if let Some(resp) = serve_root_prefix(
                        &rp,
                        req.offset.unwrap_or(0),
                        req.count.unwrap(),
                        req.offset,
                    ) {
                        return Ok(resp);
                    }
                    // Requested window lies past the cached prefix — fall
                    // through to the compute path below (EX01 never does).
                }

                // Single-flight cache check — keyed by URL + version pins. EX01
                // hits the same `?fhir_vs=isa/<code>` per pool entry hundreds
                // of times during a 30s vu=50 run; cold-miss is a recursive
                // CTE on SNOMED. The OnceCell collapses simultaneous misses
                // onto one compute.
                let cache_key = build_url_cache_key(
                    url,
                    req.value_set_version.as_deref(),
                    req.selected_value_set_id.as_deref(),
                    &req.force_system_versions,
                    &req.system_version_defaults,
                    &req.default_value_set_versions,
                );
                let cache_eligible = req.hierarchical != Some(true);
                let cell = if cache_eligible {
                    cache_cell(&self.inline_compose_cache, cache_key, None)
                } else {
                    None
                };
                if let Some(cell) = cell.as_ref() {
                    let force_sv = &req.force_system_versions;
                    let sysv = &req.system_version_defaults;
                    let defvs = &req.default_value_set_versions;
                    let client_ref = &client;
                    let cs_url_ref = &cs_url;
                    let pattern_ref = &pattern;
                    let arc = cell
                        .get_or_try_init(|| async move {
                            let compose_val = build_implicit_compose_value(cs_url_ref, pattern_ref);
                            let compose_str = compose_val.to_string();
                            let codes = compute_expansion(
                                client_ref,
                                Some(&compose_str),
                                force_sv,
                                sysv,
                                defvs,
                                budget,
                            )
                            .await?;
                            Ok::<_, HtsError>(std::sync::Arc::new(codes))
                        })
                        .await?;
                    restricted = true;
                    self.restricted_form(&client, cache_key, arc, restriction, None)
                        .await?
                } else {
                    // Cache at capacity OR cache_eligible=false (hierarchical):
                    // unprotected compute, no caching.
                    let compose_val = build_implicit_compose_value(&cs_url, &pattern);
                    let compose_str = compose_val.to_string();
                    Arc::new(
                        compute_expansion(
                            &client,
                            Some(&compose_str),
                            &req.force_system_versions,
                            &req.system_version_defaults,
                            &req.default_value_set_versions,
                            budget,
                        )
                        .await?,
                    )
                }
            } else {
                // ── URL-based path (unchanged) ───────────────────────────────────
                match resolve_selected_value_set(
                    &client,
                    url,
                    req.value_set_version.as_deref(),
                    req.selected_value_set_id.as_deref(),
                    req.date.as_deref(),
                )
                .await
                {
                    Ok((vs_id, compose_json)) => {
                        compose_is_enumerated = compose_is_enumerated_json(compose_json.as_deref());

                        // ── Iter 7c: pure-extensional fast path ────────────────────
                        // For VSAC ValueSets (compose.include[].concept[] lists with
                        // embedded display, no filter[], no valueSet[] refs), the
                        // expansion is in the JSON. Skip compute_expansion's full
                        // materialisation and the populate_cache UNNEST transaction
                        // — slice the requested page in memory. Mirrors SQLite's
                        // `compose_page_fast` (backends/sqlite/value_set.rs:5285).
                        //
                        // Only fires when the caller bounded the request via count,
                        // matches SQLite's call site, and skips when version pins
                        // would change the result (those fall through to the
                        // existing OnceCell + compute_expansion path below).
                        if let Some(count) = req.count.filter(|&c| c > 0 && !restriction.any()) {
                            if req.force_system_versions.is_empty()
                                && req.system_version_defaults.is_empty()
                                && req.default_value_set_versions.is_empty()
                            {
                                let page_offset = req.offset.unwrap_or(0) as usize;
                                if let Some((page, total)) = compose_page_fast_pg(
                                    &client,
                                    &self.code_case_flags,
                                    compose_json.as_deref(),
                                    page_offset,
                                    count as usize,
                                    req.filter.as_deref(),
                                )
                                .await?
                                {
                                    return Ok(ExpandResponse {
                                        total: Some(total),
                                        offset: req.offset,
                                        contains: page,
                                        warnings: vec![],
                                    });
                                }
                            }
                        }

                        // Bypass the value_set_expansions cache when the compose
                        // describes a multi-version overload — its PRIMARY KEY
                        // (vs_id, system_url, code) silently dedupes the second
                        // version's row, dropping half the expansion. Recomputing
                        // is cheap for these small overload ValueSets.
                        let multi_version = compose_has_multi_version_pins(compose_json.as_deref());
                        // The persistent cache is keyed only by stored ValueSet
                        // ID. Request version overrides must neither read its
                        // unpinned result nor replace it with a pinned result.
                        let has_vs_pin = !req.default_value_set_versions.is_empty();
                        let bypass_persistent_cache = multi_version
                            || has_vs_pin
                            || !req.force_system_versions.is_empty()
                            || !req.system_version_defaults.is_empty();

                        // Single-flight in-memory cache (EX04 hot path — VSAC
                        // URLs hit hundreds of times per 30s run). The OnceCell
                        // collapses simultaneous misses onto one compute +
                        // populate_cache, then warm-hit slices the cached Vec.
                        let cache_key = build_url_cache_key(
                            url,
                            req.value_set_version.as_deref(),
                            req.selected_value_set_id.as_deref(),
                            &req.force_system_versions,
                            &req.system_version_defaults,
                            &req.default_value_set_versions,
                        );
                        let cache_eligible =
                            req.hierarchical != Some(true) && !multi_version && !has_vs_pin;
                        let cell = if cache_eligible {
                            cache_cell(&self.inline_compose_cache, cache_key, None)
                        } else {
                            None
                        };
                        if let Some(cell) = cell.as_ref() {
                            // Pre-borrow request fields into locals so the
                            // `async move` closure captures the borrows (not the
                            // owned `req`). `req` stays usable below.
                            let force_sv = &req.force_system_versions;
                            let sysv = &req.system_version_defaults;
                            let defvs = &req.default_value_set_versions;
                            let client_ref = &mut client;
                            let vs_id_ref = vs_id.as_str();
                            let compose_json_ref = compose_json.as_deref();
                            let arc = cell
                                .get_or_try_init(|| async move {
                                    let cached_rows = if bypass_persistent_cache {
                                        Vec::new()
                                    } else {
                                        fetch_cache(&*client_ref, vs_id_ref).await?
                                    };
                                    let codes = if cached_rows.is_empty() {
                                        let computed = compute_expansion(
                                            &*client_ref,
                                            compose_json_ref,
                                            force_sv,
                                            sysv,
                                            defvs,
                                            budget,
                                        )
                                        .await?;
                                        if !bypass_persistent_cache {
                                            populate_cache(client_ref, vs_id_ref, &computed)
                                                .await?;
                                        }
                                        computed
                                    } else {
                                        cached_rows
                                    };
                                    Ok::<_, HtsError>(std::sync::Arc::new(codes))
                                })
                                .await?;
                            restricted = true;
                            self.restricted_form(&client, cache_key, arc, restriction, None)
                                .await?
                        } else {
                            // Non-cacheable branch (multi_version / has_vs_pin /
                            // hierarchical) OR cache at capacity: unprotected compute.
                            let cached = if bypass_persistent_cache {
                                Vec::new()
                            } else {
                                fetch_cache(&client, &vs_id).await?
                            };
                            if cached.is_empty() {
                                let codes = compute_expansion(
                                    &client,
                                    compose_json.as_deref(),
                                    &req.force_system_versions,
                                    &req.system_version_defaults,
                                    &req.default_value_set_versions,
                                    budget,
                                )
                                .await?;
                                if !bypass_persistent_cache {
                                    populate_cache(&mut client, &vs_id, &codes).await?;
                                }
                                Arc::new(codes)
                            } else {
                                Arc::new(cached)
                            }
                        }
                    }
                    Err(HtsError::NotFound(_)) if req.selected_value_set_id.is_none() => {
                        let cs_url =
                            find_cs_for_implicit_vs(&client, url, req.date.as_deref()).await?;
                        let compose = serde_json::json!({
                            "include": [{ "system": cs_url }]
                        })
                        .to_string();
                        Arc::new(
                            compute_expansion(
                                &client,
                                Some(&compose),
                                &req.force_system_versions,
                                &req.system_version_defaults,
                                &req.default_value_set_versions,
                                budget,
                            )
                            .await?,
                        )
                    }
                    Err(e) => return Err(e),
                }
            }
        } else {
            // ── Inline-ValueSet path ─────────────────────────────────────────
            // The caller passed a full ValueSet resource in the `valueSet`
            // Parameters entry; treat its `.compose` as authoritative.
            // Mirrors `sqlite::value_set::expand`'s `if let Some(vs_resource)
            // = req.value_set` branch. We deliberately skip the
            // `value_set_expansions` cache: that table is keyed by stored VS
            // id, and an inline body has no id we can safely key on.
            //
            // TODO: parity — SQLite caches inline composes in the
            // `implicit_expansion_cache` table under an `inline-compose:<hash>`
            // key, plus an in-memory `inline_compose_index`. Porting both is
            // performance-only; correctness here matches SQLite without them.
            // TODO: parity — SQLite emits an empty-compose NotFound
            // ("None of the systems in the inline ValueSet compose could be
            // resolved") when every include misses. PG silently returns an
            // empty expansion here; the IG fixtures we care about all have
            // resolvable systems so this hasn't bitten yet.
            let vs = req.value_set.as_ref().expect("inline VS branch");
            let compose = vs.get("compose");
            // Pull the inline VS's `contained[]` so `compose.include[].
            // valueSet[]: ["#fragment"]` references can resolve to inline
            // contained ValueSets — drives the IG `simple/simple-expand-
            // contained` and `validation/validate-contained-good` fixtures.
            let contained_vec: Vec<serde_json::Value> = vs
                .get("contained")
                .and_then(|c| c.as_array())
                .cloned()
                .unwrap_or_default();

            if let Some(compose_val) = compose {
                compose_is_enumerated = compose_is_enumerated_value(compose_val);
                let compose_str = compose_val.to_string();

                // ── Iter 7c: pure-extensional fast path (inline VS) ────────
                // Same shape as the URL-resolved branch: bypass
                // compute_expansion's full materialisation when the inline
                // compose body is purely extensional and the caller is
                // paginating. Skipped when tx_resources are present (those
                // can reference resources that change the semantics).
                if let Some(count) = req.count.filter(|&c| c > 0 && !restriction.any()) {
                    if req.force_system_versions.is_empty()
                        && req.system_version_defaults.is_empty()
                        && req.default_value_set_versions.is_empty()
                        && req.tx_resources.is_empty()
                        && contained_vec.is_empty()
                    {
                        let page_offset = req.offset.unwrap_or(0) as usize;
                        if let Some((page, total)) = compose_page_fast_pg(
                            &client,
                            &self.code_case_flags,
                            Some(&compose_str),
                            page_offset,
                            count as usize,
                            req.filter.as_deref(),
                        )
                        .await?
                        {
                            return Ok(ExpandResponse {
                                total: Some(total),
                                offset: req.offset,
                                contains: page,
                                warnings: vec![],
                            });
                        }
                    }
                }

                // ── Iter 7k: paginated closure-table fast path (inline VS) ─
                // Mirrors the URL `?fhir_vs=isa/X` fast path above for the
                // narrow inline-VS shape that EX05 emits with a single is-a
                // filter (and EX02 with a single descendent-of filter) and
                // no other constraints. The intersected multi-filter case
                // (e.g. is-a AND property=) is harder to serve from the
                // closure alone and falls through to the existing path; the
                // conservative-scope conditions below capture only the
                // single-filter pool entries.
                //
                // Conditions (all must hold; otherwise fall through):
                //   * `compose.include` has exactly one entry with a `system`;
                //   * that entry has exactly one `filter[]`: op=is-a or
                //     op=descendent-of on property=concept with a non-empty
                //     `value` (`descendent-of` excludes the root itself);
                //   * no `concept[]`, no nested `valueSet[]` refs;
                //   * no top-level `exclude[]`;
                //   * no version pins (force/system-default/default-vs),
                //     no `tx_resources`, no contained VS refs;
                //   * `count.is_some()` and `count > 0`, `filter.is_none()`,
                //     `hierarchical != Some(true)`;
                //   * the include's `system` resolves to a known CodeSystem.
                if req.count.filter(|&c| c > 0).is_some()
                    && !restriction.any()
                    && req.filter.is_none()
                    && req.hierarchical != Some(true)
                    && req.force_system_versions.is_empty()
                    && req.system_version_defaults.is_empty()
                    && req.default_value_set_versions.is_empty()
                    && req.tx_resources.is_empty()
                    && contained_vec.is_empty()
                {
                    if let Some((cs_url_isa, root_code_isa, exclude_self)) =
                        extract_single_hierarchy_include(compose_val)
                    {
                        if let Some(system_id_isa) =
                            resolve_system_id_pg(&client, &cs_url_isa).await?
                        {
                            let limit = i64::from(req.count.unwrap());
                            let offset = i64::from(req.offset.unwrap_or(0));

                            // Iter 7k+: process-global COUNT memo (see the
                            // URL fast path above for rationale). The memo
                            // stores the raw is-a count (closure rows for
                            // ancestor=root, self-link included); for
                            // `descendent-of` the strict-subtree total drops
                            // the root's own self-link.
                            let raw_total: u32 = if let Some(c) =
                                closure_count_get(&system_id_isa, &root_code_isa)
                            {
                                c
                            } else {
                                let c = count_descendants(&client, &system_id_isa, &root_code_isa)
                                    .await?;
                                closure_count_put(&system_id_isa, &root_code_isa, c);
                                c
                            };
                            let total: u32 = if exclude_self {
                                raw_total.saturating_sub(1)
                            } else {
                                raw_total
                            };

                            // `descendent-of` excludes the root's self-link
                            // `(root, root)` from the closure scan.
                            let page_sql = if exclude_self {
                                "SELECT cc.descendant_code, c.display
                                       FROM concept_closure cc
                                       JOIN concepts c
                                         ON c.system_id = $1
                                        AND c.code = cc.descendant_code
                                      WHERE cc.system_id = $1
                                        AND cc.ancestor_code = $2
                                        AND cc.descendant_code <> cc.ancestor_code
                                      ORDER BY cc.descendant_code
                                      LIMIT $3 OFFSET $4"
                            } else {
                                "SELECT cc.descendant_code, c.display
                                       FROM concept_closure cc
                                       JOIN concepts c
                                         ON c.system_id = $1
                                        AND c.code = cc.descendant_code
                                      WHERE cc.system_id = $1
                                        AND cc.ancestor_code = $2
                                      ORDER BY cc.descendant_code
                                      LIMIT $3 OFFSET $4"
                            };
                            let rows = query_closure(
                                &client,
                                Walk::Descendants,
                                page_sql,
                                &[&system_id_isa, &root_code_isa, &limit, &offset],
                            )
                            .await?;

                            let contains: Vec<ExpansionContains> = rows
                                .into_iter()
                                .map(|(code, display)| ExpansionContains {
                                    system: cs_url_isa.clone(),
                                    version: None,
                                    code,
                                    display,
                                    is_abstract: None,
                                    inactive: None,
                                    designations: vec![],
                                    properties: vec![],
                                    extensions: vec![],
                                    contains: vec![],
                                })
                                .collect();

                            return Ok(ExpandResponse {
                                total: Some(total),
                                offset: req.offset,
                                contains,
                                warnings: vec![],
                            });
                        }
                    }
                }

                // Single-flight inline-compose cache — EX02/05/06/07/08 POST
                // identical inline composes per pool entry. The OnceCell
                // collapses simultaneous misses onto one compute; warm-hit
                // skips the recursive-CTE / pg_filter_is_a expansion entirely.
                let cache_key = build_inline_cache_key(
                    &compose_str,
                    &req.force_system_versions,
                    &req.system_version_defaults,
                    &req.default_value_set_versions,
                    &contained_vec,
                );
                let cache_eligible = req.hierarchical != Some(true) && req.tx_resources.is_empty();
                let cell = if cache_eligible {
                    cache_cell(
                        &self.inline_compose_cache,
                        cache_key,
                        Some(super::PG_COMPOSE_CACHE_MAX_INLINE_ROWS),
                    )
                } else {
                    None
                };
                if let Some(cell) = cell.as_ref() {
                    let force_sv = &req.force_system_versions;
                    let sysv = &req.system_version_defaults;
                    let defvs = &req.default_value_set_versions;
                    let client_ref = &client;
                    let compose_str_ref = compose_str.as_str();
                    let contained_ref = contained_vec.as_slice();
                    let arc = cell
                        .get_or_try_init(|| async move {
                            let codes = compute_expansion_with_contained(
                                client_ref,
                                Some(compose_str_ref),
                                force_sv,
                                sysv,
                                defvs,
                                contained_ref,
                                &[],
                                budget,
                            )
                            .await?;
                            Ok::<_, HtsError>(std::sync::Arc::new(codes))
                        })
                        .await?;
                    restricted = true;
                    self.restricted_form(
                        &client,
                        cache_key,
                        arc,
                        restriction,
                        Some(super::PG_COMPOSE_CACHE_MAX_INLINE_ROWS),
                    )
                    .await?
                } else {
                    // Non-cacheable branch (hierarchical / tx_resources) or
                    // cache at capacity: unprotected compute, no caching.
                    Arc::new(
                        compute_expansion_with_contained(
                            &client,
                            Some(&compose_str),
                            &req.force_system_versions,
                            &req.system_version_defaults,
                            &req.default_value_set_versions,
                            &contained_vec,
                            &req.tx_resources,
                            budget,
                        )
                        .await?,
                    )
                }
            } else if let Some(pre) = vs.get("expansion").and_then(|e| e.get("contains")) {
                // Inline VS carries only a pre-expanded `expansion.contains[]`
                // — adopt it directly. Surfaces in `expansion-by-fragment`-style
                // IG fixtures where the caller hand-builds the contains list.
                // TODO: parity — SQLite does NOT special-case this branch
                // (returns empty for missing compose). Keep an eye on whether
                // this causes a divergence; if so, revert.
                pre_expanded = true;
                let arr = pre.as_array().cloned().unwrap_or_default();
                let codes = arr
                    .into_iter()
                    .filter_map(|item| {
                        let system = item.get("system").and_then(|v| v.as_str())?.to_owned();
                        let code = item.get("code").and_then(|v| v.as_str())?.to_owned();
                        let display = item
                            .get("display")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned);
                        let version = item
                            .get("version")
                            .and_then(|v| v.as_str())
                            .map(str::to_owned);
                        Some(ExpansionContains {
                            system,
                            version,
                            code,
                            display,
                            is_abstract: None,
                            inactive: None,
                            designations: vec![],
                            properties: vec![],
                            extensions: vec![],
                            contains: vec![],
                        })
                    })
                    .collect();
                Arc::new(codes)
            } else {
                Arc::default()
            }
        };

        // Suppress tree-building when the compose is fully enumerated — a
        // hand-curated explicit `concept[]` list shouldn't have its CS
        // hierarchy re-imposed even when hierarchical/excludeNested=false
        // requested it. The IG `parameters/parameters-expand-enum-*`
        // fixtures rely on this. Mirrors sqlite/value_set.rs:1144.
        //
        // The restriction is applied to the whole list, before the total is
        // taken and the page is cut: `total` is the size of the expansion the
        // caller asked for, and `offset` / `count` walk it. A tree is built
        // from every code and spliced afterwards, so that the children of a
        // removed node move up instead of vanishing with it; its total is the
        // number of codes that stay.
        if req.hierarchical == Some(true) && !compose_is_enumerated {
            // Building the tree reads the database, so the slot and the
            // connection are kept: the filter runs in that slot, and waits for
            // no other one while it holds them.
            let all_codes = Arc::unwrap_or_clone(all_codes);
            let (_slot, filtered) = match req.filter.as_deref() {
                Some(filter) => filter_in_slot(slot, all_codes, filter).await?,
                None => (slot, all_codes),
            };
            // A tree ignores count and offset and returns every code.
            req.check_expansion_size(filtered.len(), true)?;
            let dropped = if restriction.any() {
                dropped_codes(&client, &filtered, restriction).await?
            } else {
                DroppedCodes::new()
            };
            let total = count_kept(&filtered, &dropped);
            let tree =
                build_hierarchical_expansion(&client, filtered, req.max_expansion_size).await?;
            let tree = splice_dropped(tree, &dropped);
            return Ok(ExpandResponse {
                total: Some(total),
                offset: None,
                contains: tree,
                warnings: vec![],
            });
        }

        // The cached branches above took the restricted form already.
        let all_codes = if restricted {
            all_codes
        } else {
            Arc::new(restricted_expansion(&client, all_codes, restriction).await?)
        };

        // The rest reads no database: let another expansion start, above all
        // before this one waits for a filter slot.
        drop(client);
        drop(slot);
        if pre_expanded {
            // The caller sent the codes themselves: nothing was expanded.
            req.max_expansion_size = None;
        }
        serve_codes(&self.filter_slots, all_codes, req).await
    }

    async fn value_set_version_for_url(
        &self,
        _ctx: &TenantContext,
        url: &str,
    ) -> Result<Option<String>, HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        Ok(lookup_value_set_version(&client, url).await)
    }

    async fn validate_code(
        &self,
        _ctx: &TenantContext,
        req: ValidateCodeRequest,
    ) -> Result<ValidateCodeResponse, HtsError> {
        let url = req.url.clone().ok_or_else(|| {
            HtsError::InvalidRequest(
                "Missing required parameter: url (ValueSet canonical URL)".into(),
            )
        })?;
        // Taken before the store is read.
        let generation = self
            .store_generation
            .load(std::sync::atomic::Ordering::SeqCst);

        // TODO: cache — port the per-instance response cache from SQLite
        // (validate_code_response_cache). The SQLite cache key folds in
        //   url, value_set_version, system, code, version, display,
        //   include_abstract, date, input_form, lenient_display_validation
        // and skips entirely when `default_value_set_versions` is non-empty.

        let mut client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;

        let selected_vs_version = if let Some(id) = req.selected_value_set_id.as_deref() {
            let row = client
                .query_opt(
                    "SELECT version FROM value_sets WHERE COALESCE(resource_json->>'id', id) = $1",
                    &[&id],
                )
                .await
                .map_err(|error| HtsError::StorageError(error_chain(&error)))?;
            row.ok_or_else(|| HtsError::NotFound(format!("ValueSet/{id}")))?
                .get::<_, Option<String>>(0)
        } else {
            lookup_value_set_version(&client, &url).await
        };

        // ?fhir_vs URLs: a persisted stub VS with one of those canonical URLs
        // would expand to zero codes and force result=false for every input —
        // short-circuit straight to the implicit-VS validator.
        let implicit_short_circuit =
            req.selected_value_set_id.is_none() && parse_fhir_vs_url(&url).is_some();

        let resolution = if implicit_short_circuit {
            Err(HtsError::NotFound("__fhir_vs_short_circuit__".into()))
        } else {
            resolve_selected_value_set(
                &client,
                &url,
                req.value_set_version.as_deref(),
                req.selected_value_set_id.as_deref(),
                req.date.as_deref(),
            )
            .await
        };

        // `system|version` of the clauses that pin a code system version
        // nobody has loaded.
        let mut unknown_cs_versions: Vec<String> = Vec::new();
        let (all_codes, compose_json_for_version): (Arc<Vec<ExpansionContains>>, Option<String>) =
            match resolution {
                Ok((vs_id, compose_json)) => {
                    if let Some(response) = crate::bcp13::validate_stored_mimetypes_code(
                        &url,
                        compose_json.as_deref(),
                        &req,
                    ) {
                        let bcp13_loaded: bool = client
                            .query_one(
                                "SELECT EXISTS(SELECT 1 FROM code_systems WHERE url = $1)",
                                &[&crate::bcp13::BCP13_SYSTEM],
                            )
                            .await
                            .map_err(|error| HtsError::StorageError(error_chain(&error)))?
                            .get(0);
                        if !bcp13_loaded {
                            return Ok(response);
                        }
                    }
                    let saved = compose_json.clone();
                    let budget = &RowBudget::new(self.max_compose_rows);
                    let stored_key =
                        stored_expansion_key(generation, &vs_id, &req.default_value_set_versions);
                    let codes = if let Some(codes) = budget.stored(&stored_key) {
                        codes
                    } else {
                        budget.ensure_request_rows_left()?;
                        // Bypass the value_set_expansions cache when the compose
                        // describes a multi-version overload (see expand path for
                        // the same rationale).
                        let multi_version = compose_has_multi_version_pins(compose_json.as_deref());
                        // Also bypass when a default-valueset-version pin is in
                        // effect — the cached expansion reflects the unpinned
                        // resolution of any nested `compose.include[].valueSet[]`
                        // refs (latest version), which would diverge from the
                        // pinned version's content. Mirrors sqlite/value_set.rs:1318-1324.
                        let has_vs_pin = !req.default_value_set_versions.is_empty();
                        let cached = if multi_version || has_vs_pin {
                            Vec::new()
                        } else {
                            fetch_cache(&client, &vs_id).await?
                        };
                        let codes = if cached.is_empty() {
                            // ValidateCodeRequest doesn't carry the
                            // force-system-version / system-version pins
                            // (those are $expand-only request params), so
                            // pass empty maps for those. The IG-level
                            // interaction between validate-code and
                            // force-system-version is handled separately via
                            // the version-mismatch detector below.
                            //
                            // It DOES carry default_value_set_versions, which
                            // controls how `compose.include[].valueSet[]` refs
                            // are version-pinned during indirect resolution
                            // (Cluster C). Without threading this, the
                            // `valueset-version/coding-indirect-zero-pinned`
                            // fixture regressed when indirect refs started
                            // resolving — they'd always pick the latest VS
                            // instead of honouring the request-side pin.
                            // validate-code is allowed to expand against a VS
                            // whose compose.include pins a CS-version that
                            // doesn't resolve — the validate-code response path
                            // emits its own UNKNOWN_CODESYSTEM_VERSION (no `_EXP`
                            // suffix) issue. Convert the
                            // `__UNKNOWN_CS_VERSION_EXP__` sentinel raised by
                            // compute_expansion into an empty include contribution
                            // here so the sentinel only escapes through the
                            // `$expand` handler (which renders the 4xx
                            // OperationOutcome with UNKNOWN_CODESYSTEM_VERSION_EXP
                            // the IG version/vs-expand-v-wb fixtures expect).
                            // Mirrors sqlite/value_set.rs:1318-1357.
                            let _slot = match self.expansion_slots.try_acquire() {
                                Some(slot) => slot,
                                None => {
                                    drop(client);
                                    let slot = self.expansion_slots.acquire().await?;
                                    client = self.pool.get().await.map_err(|e| {
                                        HtsError::StorageError(format!(
                                            "Pool error: {}",
                                            error_chain(&e)
                                        ))
                                    })?;
                                    slot
                                }
                            };
                            let (codes, unknown) = match compute_expansion_for_validation(
                                &client,
                                compose_json.as_deref(),
                                &req.default_value_set_versions,
                                budget,
                            )
                            .await
                            {
                                Ok(found) => found,
                                Err(HtsError::NotFound(msg))
                                    if msg.starts_with("__UNKNOWN_CS_VERSION_EXP__:") =>
                                {
                                    (Vec::new(), Vec::new())
                                }
                                Err(e) => return Err(e),
                            };
                            // A set with a clause that could not be read is
                            // not the whole set: it is not kept.
                            if !multi_version && !has_vs_pin && unknown.is_empty() {
                                populate_cache(&mut client, &vs_id, &codes).await?;
                            }
                            unknown_cs_versions = unknown;
                            codes
                        } else {
                            budget.charge_request(cached.len())?;
                            cached
                        };
                        let codes = Arc::new(codes);
                        // Nor for the other items of the request: each of them has
                        // to report the versions that are missing.
                        if unknown_cs_versions.is_empty() {
                            budget.keep_stored(stored_key, &codes);
                        }
                        codes
                    };
                    (codes, saved)
                }
                Err(error @ HtsError::NotFound(_)) if req.selected_value_set_id.is_none() => {
                    // A version or date miss must not bypass a stored definition.
                    if let Some(response) = crate::bcp13::validate_mimetypes_code(&url, &req) {
                        let has_stored_definition: bool = client
                            .query_one(
                                "SELECT EXISTS(SELECT 1 FROM value_sets WHERE url = $1)",
                                &[&url],
                            )
                            .await
                            .map_err(|error| HtsError::StorageError(error_chain(&error)))?
                            .get(0);
                        if has_stored_definition {
                            return Err(error);
                        }
                        return Ok(response);
                    }
                    // ?fhir_vs implicit ValueSet: targeted O(1)/O(depth) lookup.
                    if let Some((cs_url, pattern)) = parse_fhir_vs_url(&url) {
                        let found = validate_fhir_vs(
                            &client,
                            &self.code_case_flags,
                            &cs_url,
                            &pattern,
                            &req.code,
                            req.system.as_deref(),
                        )
                        .await?;
                        let abstract_for_msg = req.include_abstract == Some(false)
                            && match found.as_ref() {
                                Some(c) => is_concept_abstract(&client, &c.system, &c.code).await,
                                None => false,
                            };
                        let inactive_for_msg = match found.as_ref() {
                            Some(c) => is_concept_inactive(&client, &c.system, &c.code).await,
                            None => false,
                        };
                        let inactive_in_cs = if found.is_none() {
                            match req.system.as_deref() {
                                Some(s) => {
                                    is_concept_inactive_any_case(&client, s, &req.code).await
                                }
                                None => false,
                            }
                        } else {
                            false
                        };
                        let code_unknown_in_cs = if found.is_none() {
                            match req.system.as_deref() {
                                Some(s) => !is_code_in_cs(&client, s, &req.code).await,
                                None => false,
                            }
                        } else {
                            false
                        };
                        let cs_version = match req.system.as_deref() {
                            Some(s) => cs_version_for_msg(&client, s).await,
                            None => None,
                        };
                        let cs_is_fragment = match req.system.as_deref() {
                            Some(s) => {
                                cs_content_for_url(&client, s).await.as_deref() == Some("fragment")
                            }
                            None => false,
                        };
                        let vs_version_owned = selected_vs_version.clone();
                        return finish_validate_code_response(
                            found,
                            &req.code,
                            &url,
                            req.display.as_deref(),
                            req.system.as_deref(),
                            abstract_for_msg,
                            inactive_for_msg,
                            vs_version_owned.as_deref(),
                            inactive_in_cs,
                            code_unknown_in_cs,
                            false,
                            cs_version.as_deref(),
                            req.version.as_deref(),
                            req.lenient_display_validation.unwrap_or(false),
                            cs_is_fragment,
                            None,
                            None,
                        );
                    }

                    // CodeSystem.valueSet link: find the backing CS and
                    // treat it as an AllConcepts implicit ValueSet.
                    // TODO: parity — port the SQLite `implicit_expansion_cache`
                    // table for repeated lookups instead of recomputing.
                    match find_cs_for_implicit_vs(&client, &url, req.date.as_deref()).await {
                        Ok(cs_url) => {
                            let pattern = FhirVsPattern::AllConcepts;
                            let found = validate_fhir_vs(
                                &client,
                                &self.code_case_flags,
                                &cs_url,
                                &pattern,
                                &req.code,
                                req.system.as_deref(),
                            )
                            .await?;
                            let abstract_for_msg = req.include_abstract == Some(false)
                                && match found.as_ref() {
                                    Some(c) => {
                                        is_concept_abstract(&client, &c.system, &c.code).await
                                    }
                                    None => false,
                                };
                            let inactive_for_msg = match found.as_ref() {
                                Some(c) => is_concept_inactive(&client, &c.system, &c.code).await,
                                None => false,
                            };
                            let inactive_in_cs = if found.is_none() {
                                match req.system.as_deref() {
                                    Some(s) => {
                                        is_concept_inactive_any_case(&client, s, &req.code).await
                                    }
                                    None => false,
                                }
                            } else {
                                false
                            };
                            let code_unknown_in_cs = if found.is_none() {
                                match req.system.as_deref() {
                                    Some(s) => !is_code_in_cs(&client, s, &req.code).await,
                                    None => false,
                                }
                            } else {
                                false
                            };
                            let cs_version = match req.system.as_deref() {
                                Some(s) => cs_version_for_msg(&client, s).await,
                                None => None,
                            };
                            let cs_is_fragment = match req.system.as_deref() {
                                Some(s) => {
                                    cs_content_for_url(&client, s).await.as_deref()
                                        == Some("fragment")
                                }
                                None => false,
                            };
                            let vs_version_owned = selected_vs_version.clone();
                            return finish_validate_code_response(
                                found,
                                &req.code,
                                &url,
                                req.display.as_deref(),
                                req.system.as_deref(),
                                abstract_for_msg,
                                inactive_for_msg,
                                vs_version_owned.as_deref(),
                                inactive_in_cs,
                                code_unknown_in_cs,
                                false,
                                cs_version.as_deref(),
                                req.version.as_deref(),
                                req.lenient_display_validation.unwrap_or(false),
                                cs_is_fragment,
                                None,
                                None,
                            );
                        }
                        Err(_) => {
                            // No explicit VS, no `?fhir_vs` implicit form, no
                            // CodeSystem.valueSet link — the canonical is truly
                            // unresolvable. Bubble as `HtsError::NotFound` so
                            // the handler emits a top-level OperationOutcome
                            // (4xx) per the IG `version/*-vsbb-*` fixtures, not
                            // a `Parameters { result: false }` wrapper.
                            return Err(HtsError::NotFound(format!(
                                "A definition for the value Set '{url}' could not be found"
                            )));
                        }
                    }
                }
                Err(e) => return Err(e),
            };

        // Search the expansion for the requested code.
        // TODO: parity — overload pattern (same (system, code) at multiple
        // pinned versions), version-pin candidate selection, inferSystem
        // ambiguity branch, compose.inactive=false filter all still skipped.
        let req_ver_exact: Option<&str> = req
            .version
            .as_deref()
            .filter(|v| !v.contains(".x") && *v != "x");

        let mut candidates: Vec<&ExpansionContains> = if let Some(system) = req.system.as_deref() {
            all_codes
                .iter()
                .filter(|c| c.system == system && c.code == req.code)
                .collect()
        } else {
            all_codes.iter().filter(|c| c.code == req.code).collect()
        };

        // Case-insensitive fallback for systems with caseSensitive: false.
        let mut normalized_code: Option<String> = None;
        if candidates.is_empty() {
            let ci_candidates: Vec<&ExpansionContains> = if let Some(system) = req.system.as_deref()
            {
                all_codes
                    .iter()
                    .filter(|c| c.system == system && c.code.eq_ignore_ascii_case(&req.code))
                    .collect()
            } else {
                all_codes
                    .iter()
                    .filter(|c| c.code.eq_ignore_ascii_case(&req.code))
                    .collect()
            };
            let mut ci_filtered: Vec<&ExpansionContains> = Vec::new();
            // An entry counts only when it is the concept the request means:
            // its code is how the code system stores the code sent. A code
            // system that has the code as sent as a concept of its own (`M`
            // next to `m`), or several other spellings of it, gives no such
            // entry, and the code is not in the value set (#4130).
            for c in ci_candidates {
                if cs_is_case_insensitive(&client, &c.system).await
                    && super::code_case::stored_spelling_in_url(&client, &c.system, &req.code)
                        .await
                        .as_deref()
                        == Some(c.code.as_str())
                {
                    ci_filtered.push(c);
                }
            }
            if !ci_filtered.is_empty() {
                if let Some(c) = ci_filtered.first() {
                    if c.code != req.code {
                        normalized_code = Some(c.code.clone());
                    }
                }
                candidates = ci_filtered;
            }
        }

        // inferSystem ambiguity: when the caller did not supply a system
        // and the bare code matches in two or more distinct CodeSystems
        // within the VS expansion, the system URI cannot be inferred. The
        // IG `errors/errors-combination-bad` fixture expects two issues:
        // not-in-vs + cannot-infer ("multiple matches"). Mirrors
        // sqlite/value_set.rs:1569-1644.
        if req.system.is_none() && !candidates.is_empty() {
            let distinct_systems: std::collections::BTreeSet<String> =
                candidates.iter().map(|c| c.system.clone()).collect();
            if distinct_systems.len() >= 2 {
                let systems_list: Vec<String> = distinct_systems.into_iter().collect();
                let vs_v = selected_vs_version.clone();
                let vs_canonical = match vs_v.as_deref() {
                    Some(v) if !v.is_empty() => format!("{url}|{v}"),
                    _ => url.clone(),
                };
                let cannot_infer_text = format!(
                    "The System URI could not be determined for the code '{}' in the ValueSet '{}': value set expansion has multiple matches: [{}]",
                    req.code,
                    vs_canonical,
                    systems_list.join(", ")
                );
                let not_in_vs_text = format!(
                    "The provided code '#{}' was not found in the value set '{}'",
                    req.code, vs_canonical
                );
                let issues = vec![
                    crate::types::ValidationIssue {
                        severity: "error".into(),
                        fhir_code: "code-invalid".into(),
                        tx_code: "not-in-vs".into(),
                        text: not_in_vs_text.clone(),
                        expression: Some("code".into()),
                        location: Some("code".into()),
                        message_id: Some(
                            "None_of_the_provided_codes_are_in_the_value_set_one".into(),
                        ),
                    },
                    crate::types::ValidationIssue {
                        severity: "error".into(),
                        fhir_code: "not-found".into(),
                        tx_code: "cannot-infer".into(),
                        text: cannot_infer_text.clone(),
                        expression: Some("code".into()),
                        location: Some("code".into()),
                        message_id: Some(
                            "Unable_to_resolve_system__value_set_has_multiple_matches".into(),
                        ),
                    },
                ];
                let mut texts: Vec<&str> = issues.iter().map(|i| i.text.as_str()).collect();
                texts.sort_unstable();
                let message = texts.join("; ");
                return Ok(crate::types::ValidateCodeResponse {
                    result: false,
                    message: Some(message),
                    display: None,
                    system: None,
                    cs_version: None,
                    inactive: None,
                    issues,
                    caused_by_unknown_system: None,
                    concept_status: None,
                    normalized_code: None,
                });
            }
        }

        let found: Option<ExpansionContains> = if candidates.is_empty() {
            None
        } else if let Some(req_v) = req_ver_exact {
            // (1) Explicit version pin. When a candidate exists at the
            // requested version use it directly.
            //
            // When no candidate matches the requested version we have to
            // discriminate between two scenarios:
            //   (a) Overload pattern (multiple candidates from different
            //       versions, the requested version simply lacks the code):
            //       returning None lets the not-in-VS + Unknown_Code_in_Version
            //       diagnostics fire — what `validate-bad-v1code4` /
            //       `validate-bad-v2code3` expect.
            //   (b) Single-include / single-candidate case where the
            //       requested version genuinely doesn't exist as a stored
            //       CS row (the failure is UNKNOWN_CODESYSTEM_VERSION, not
            //       Unknown_Code_in_Version): the IG `code-vbb-vs10`,
            //       `simple-code-bad-version1`, etc. expect to still echo
            //       the lone candidate's display so the consumer can see
            //       which code's metadata is being shown — fall back.
            //
            // Mirrors `sqlite/value_set.rs:1644-1702`.
            let exact_clone = candidates
                .iter()
                .find(|c| c.version.as_deref() == Some(req_v))
                .map(|c| (*c).clone());
            if let Some(c) = exact_clone {
                Some(c)
            } else if candidates.len() == 1
                && include_pins_version(
                    compose_json_for_version.as_deref(),
                    &candidates[0].system,
                    req_v,
                )
            {
                // The value set includes this very version and does not have
                // the code in it (an exclude that names the version took it
                // out): the same code in another version is another member.
                None
            } else if candidates.len() == 1 {
                let single = candidates.into_iter().next().cloned();
                let code_at_req = if let Some(c) = single.as_ref() {
                    is_code_in_cs_at_version(&client, &c.system, req_v, &c.code).await
                } else {
                    false
                };
                let req_version_exists = if let Some(c) = single.as_ref() {
                    cs_version_exists(&client, &c.system, req_v).await
                } else {
                    false
                };
                if code_at_req || !req_version_exists {
                    single
                } else {
                    None
                }
            } else {
                None
            }
        } else if candidates.len() == 1 {
            candidates.into_iter().next().cloned()
        } else {
            // No version pin and multiple candidates: prefer display match,
            // else the highest-version candidate.
            let display_match: Option<&ExpansionContains> = req.display.as_deref().and_then(|d| {
                candidates
                    .iter()
                    .find(|c| {
                        c.display
                            .as_deref()
                            .map(|cd| cd.eq_ignore_ascii_case(d))
                            .unwrap_or(false)
                    })
                    .copied()
            });
            if let Some(c) = display_match {
                Some(c.clone())
            } else {
                let mut sorted = candidates.clone();
                sorted.sort_by(|a, b| {
                    b.version
                        .as_deref()
                        .unwrap_or("")
                        .cmp(a.version.as_deref().unwrap_or(""))
                });
                sorted.into_iter().next().cloned()
            }
        };

        // Version mismatch detection: verify the caller's version (when
        // supplied) against stored CS versions and the VS include pin. Also
        // fires when the caller supplies no version but the VS pins a version
        // that doesn't exist in the DB. Skipped on the `?fhir_vs` short-circuit
        // paths above (those already `return`ed).
        //
        // Location strings depend on which FHIR input form was used (mirrors
        // `sqlite/value_set.rs:1747-1754`). Tx-ecosystem fixtures pin the
        // location/expression to "system" / "version" for bare `code` input,
        // "CodeableConcept.coding[0].*" for CodeableConcept, and "Coding.*"
        // otherwise.
        let (version_loc, system_loc) = match req.input_form.as_deref() {
            Some("code") => ("version", "system"),
            Some("codeableConcept") => (
                "CodeableConcept.coding[0].version",
                "CodeableConcept.coding[0].system",
            ),
            _ => ("Coding.version", "Coding.system"),
        };
        let vs_version_for_mismatch = selected_vs_version.clone();
        let mismatch = if let Some(system) = req.system.as_deref() {
            // Short-circuit when the system itself isn't loaded — caller-facing
            // unknown-system messaging is handled elsewhere.
            if !code_system_exists_inline(&client, system).await {
                None
            } else if let Some(req_ver) = req
                .version
                .as_deref()
                .filter(|v| !v.is_empty() && !v.contains(".x") && *v != "x")
            {
                detect_cs_version_mismatch(
                    &client,
                    system,
                    req_ver,
                    compose_json_for_version.as_deref(),
                    vs_version_for_mismatch.as_deref(),
                    version_loc,
                    system_loc,
                )
                .await
            } else if req.version.is_none() {
                // Caller supplied no version → check whether the VS include
                // pins a version that doesn't exist in the DB.
                detect_vs_pin_unknown(
                    &client,
                    system,
                    &req.code,
                    compose_json_for_version.as_deref(),
                    &unknown_cs_versions,
                    found.is_some(),
                    system_loc,
                )
                .await
            } else {
                None
            }
        } else {
            None
        };

        if let Some((issues, caused_by, echo_version)) = mismatch {
            let mut texts: Vec<&str> = issues
                .iter()
                .filter(|i| i.severity == "error")
                .map(|i| i.text.as_str())
                .collect();
            texts.sort_unstable();
            let message = texts.join("; ");
            // Echo the code's display from the underlying CS even when the
            // requested version is wrong — tx-ecosystem fixtures expect the
            // `display` parameter on mismatch responses (the concept itself
            // is still discoverable, only the version is unknown).
            let system_unwrapped = req.system.clone().unwrap();
            let sql = format!(
                "SELECT c.display FROM concepts c \
                 JOIN code_systems s ON s.id = c.system_id \
                 WHERE s.url = $1 AND c.code = $2 \
                 ORDER BY {} LIMIT 1",
                crate::backends::cs_precedence_order_by("s")
            );
            // The display of the code as the value set has it comes first:
            // it is the one of the version the value set uses.
            // Then the one of the version the caller names, then the one of
            // the default version. A caller that names no version gets here
            // only when the value set pins a version nobody has loaded: no
            // version was used, so there is no display to show.
            let display = match (
                found.as_ref().and_then(|c| c.display.clone()),
                req_ver_exact,
            ) {
                (Some(display), _) => Some(display),
                (None, _) if req.version.is_none() => None,
                (None, exact) => {
                    let at_version = match exact {
                        Some(version) => {
                            pg_lookup_cs_display(
                                &client,
                                &system_unwrapped,
                                Some(version),
                                &req.code,
                            )
                            .await
                        }
                        None => None,
                    };
                    match at_version {
                        Some(display) => Some(display),
                        None => client
                            .query_opt(&sql, &[&system_unwrapped, &req.code])
                            .await
                            .ok()
                            .flatten()
                            .and_then(|r| r.get::<_, Option<String>>(0)),
                    }
                }
            };
            return Ok(ValidateCodeResponse {
                result: false,
                message: Some(message),
                display,
                system: Some(system_unwrapped),
                cs_version: echo_version,
                inactive: None,
                issues,
                caused_by_unknown_system: caused_by,
                concept_status: None,
                normalized_code: None,
            });
        }

        // When compose.inactive=false the VS excludes inactive concepts.
        // The expansion may have been computed without applying this filter
        // (the cache path doesn't honour it), so apply it here: when the
        // matched concept is inactive in the underlying CS, treat it as
        // not-found. The IG `inactive/validate-inactive-2a` fixture relies
        // on this — code is in CS but inactive, VS pins inactive=false, so
        // validate-code returns result=false plus the STATUS_CODE_WARNING_CODE
        // issue. Mirrors sqlite/value_set.rs:1808-1822.
        let compose_inactive_false = compose_json_for_version
            .as_deref()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .and_then(|v| v.get("inactive").and_then(|b| b.as_bool()))
            == Some(false);
        let in_value_set_definition = found.is_some();
        let found = if compose_inactive_false {
            match found {
                Some(c) => {
                    if is_concept_inactive(&client, &c.system, &c.code).await {
                        None
                    } else {
                        Some(c)
                    }
                }
                None => None,
            }
        } else {
            found
        };
        // The value set selects the code and leaves it out only because it
        // is inactive.
        let left_out_as_inactive = in_value_set_definition && found.is_none();

        // When the caller names an exact version, the display is the one of
        // that version of the code system: the expansion may have been made
        // from another one (a wildcard include resolved to the latest).
        // Mirrors the SQLite backend.
        let found = match (found, req_ver_exact) {
            (Some(mut concept), Some(ver)) => {
                let system = req.system.as_deref().unwrap_or(concept.system.as_str());
                if let Some(display) =
                    pg_lookup_cs_display(&client, system, Some(ver), &req.code).await
                {
                    concept.display = Some(display);
                }
                Some(concept)
            }
            (found, _) => found,
        };

        let system_for_msg: Option<String> = req
            .system
            .clone()
            .or_else(|| found.as_ref().map(|c| c.system.clone()));
        let abstract_for_msg = req.include_abstract == Some(false)
            && match found.as_ref() {
                Some(c) => is_concept_abstract(&client, &c.system, &c.code).await,
                None => false,
            };
        let inactive_for_msg = match found.as_ref() {
            Some(c) => is_concept_inactive(&client, &c.system, &c.code).await,
            None => false,
        };
        let inactive_in_cs = if found.is_none() {
            match req.system.as_deref() {
                Some(s) => is_concept_inactive_any_case(&client, s, &req.code).await,
                None => false,
            }
        } else {
            false
        };
        let code_unknown_in_cs_anywhere = if found.is_none() {
            match req.system.as_deref() {
                Some(s) => !is_code_in_cs(&client, s, &req.code).await,
                None => false,
            }
        } else {
            false
        };
        // A caller that names no version is asked about the version the
        // value set takes its codes of that system from, when that is one
        // version (a value set that only imports one pinned to it, say).
        let implied_version: Option<String> = match (req.system.as_deref(), &req.version) {
            (Some(s), None) if found.is_none() => {
                crate::backends::single_version_in_value_set(&all_codes, s)
            }
            _ => None,
        };
        let code_unknown_in_cs_at_version = if found.is_none() {
            match (req.system.as_deref(), req.version.as_deref()) {
                (Some(s), Some(v)) if !v.contains(".x") && v != "x" => {
                    !is_code_in_cs_at_version(&client, s, v, &req.code).await
                }
                (Some(s), None) => match implied_version.as_deref() {
                    Some(v) => !is_code_in_cs_at_version(&client, s, v, &req.code).await,
                    None => false,
                },
                _ => false,
            }
        } else {
            false
        };
        let code_unknown_at_version_only =
            !code_unknown_in_cs_anywhere && code_unknown_in_cs_at_version;
        let code_unknown_in_cs = code_unknown_in_cs_anywhere || code_unknown_in_cs_at_version;

        // cs_version priority: caller's exact request version > matched
        // concept's version > latest stored CS version.
        // TODO: parity — VS compose include pin (rule 3 in SQLite) skipped.
        //
        // EXCEPTION: when the code is unknown in the CS at any version
        // (code_unknown_in_cs_anywhere=true), the caller's version pin
        // is meaningless — the IG `overload/validate-bad-unknown`
        // fixture expects the response to echo the LATEST stored CS
        // version rather than the (irrelevant) requested one. Override
        // by going straight to cs_version_for_msg in that case.
        let cs_version: Option<String> = match system_for_msg.as_deref() {
            Some(s) => {
                if code_unknown_in_cs_anywhere {
                    cs_version_for_msg(&client, s).await
                } else {
                    let from_req = req
                        .version
                        .as_deref()
                        .filter(|v| !v.contains(".x") && *v != "x")
                        .map(str::to_string);
                    let from_found = found.as_ref().and_then(|c| c.version.clone());
                    match from_req.or(from_found).or_else(|| implied_version.clone()) {
                        Some(v) => Some(v),
                        None => cs_version_for_msg(&client, s).await,
                    }
                }
            }
            None => None,
        };
        let vs_version_owned = selected_vs_version.clone();
        let cs_is_fragment = match system_for_msg.as_deref() {
            Some(s) => cs_content_for_url(&client, s).await.as_deref() == Some("fragment"),
            None => false,
        };
        // Echo display lookup: when the caller didn't provide a display but
        // the code lives in the underlying CS, look it up from `concepts` so
        // finish_validate_code_response can emit the `display` Parameters
        // entry. Drives IG `regex-bad/validate-regex-bad-2` (code in CS but
        // not in VS, expected response echoes the CS display).
        let cs_display_lookup: Option<String> = if !code_unknown_in_cs {
            match system_for_msg.as_deref() {
                Some(s) => pg_lookup_cs_display(&client, s, cs_version.as_deref(), &req.code).await,
                None => None,
            }
        } else {
            None
        };

        let mut response = finish_validate_code_response(
            found,
            &req.code,
            &url,
            req.display.as_deref(),
            system_for_msg.as_deref(),
            abstract_for_msg,
            inactive_for_msg,
            vs_version_owned.as_deref(),
            inactive_in_cs,
            code_unknown_in_cs,
            code_unknown_at_version_only,
            cs_version.as_deref(),
            req.version.as_deref(),
            req.lenient_display_validation.unwrap_or(false),
            cs_is_fragment,
            cs_display_lookup.as_deref(),
            normalized_code.as_deref(),
        )?;
        if inactive_in_cs && !left_out_as_inactive {
            crate::backends::forget_not_active_rule(&mut response);
        }
        Ok(response)
    }

    async fn count(
        &self,
        _ctx: &TenantContext,
        query: ResourceSearchQuery,
    ) -> Result<u64, HtsError> {
        self.count_search_matches("value_sets", query).await
    }

    /// Search ValueSet resources by query parameters.
    ///
    /// `url`, `version`, and `status` use exact matching. `name` and `title`
    /// use normalized FHIR prefix matching by default and support `:contains`
    /// and `:exact`. Multiple populated fields are ANDed.
    async fn search(
        &self,
        _ctx: &TenantContext,
        mut query: ResourceSearchQuery,
    ) -> Result<Vec<serde_json::Value>, HtsError> {
        let string_search = crate::string_search::ResourceStringSearch::new(&query);
        if string_search.is_empty() {
            query.name = None;
            query.title = None;
        }
        let mut client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;

        if !string_search.is_empty() {
            return super::search_resources(
                &mut client,
                "value_sets",
                "ValueSet",
                query,
                string_search,
            )
            .await;
        }

        let limit = i64::from(query.count.unwrap_or(20));
        let offset = i64::from(query.offset.unwrap_or(0));

        let rows = client
            .query(
                "SELECT COALESCE(resource_json->>'id', id), url, version, name, title, status, \
                 resource_json
                 FROM value_sets
                 WHERE ($1::text IS NULL OR url = $1)
                   AND ($2::text IS NULL OR version = $2)
                   AND ($3::text IS NULL OR name = $3)
                   AND ($4::text IS NULL OR title = $4)
                   AND ($5::text IS NULL OR status = $5)
                 ORDER BY created_at
                 LIMIT $6 OFFSET $7",
                &[
                    &query.url,
                    &query.version,
                    &query.name,
                    &query.title,
                    &query.status,
                    &limit,
                    &offset,
                ],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

        let mut results = Vec::new();
        for row in rows {
            let id: String = row.get(0);
            let url: String = row.get(1);
            let version: Option<String> = row.get(2);
            let name: Option<String> = row.get(3);
            let title: Option<String> = row.get(4);
            let status: String = row.get(5);
            let resource_json: Option<serde_json::Value> = row.get(6);

            let mut resource = resource_json.unwrap_or_else(|| {
                build_synthetic_resource(
                    "ValueSet",
                    &id,
                    &url,
                    version.as_deref(),
                    name.as_deref(),
                    title.as_deref(),
                    &status,
                )
            });
            // The public identity is independent of the normalized storage key.
            if let Some(obj) = resource.as_object_mut() {
                obj.insert("id".to_string(), serde_json::Value::String(id));
            }
            results.push(resource);
        }
        Ok(results)
    }
}

// ── Private helpers ────────────────────────────────────────────────────────────

/// Select an instance by its public ID; canonical requests retain version
/// precedence and the existing implicit-ValueSet fallback.
async fn resolve_selected_value_set(
    client: &tokio_postgres::Client,
    url: &str,
    version: Option<&str>,
    selected_id: Option<&str>,
    date: Option<&str>,
) -> Result<(String, Option<String>), HtsError> {
    let Some(id) = selected_id else {
        return resolve_value_set_versioned(client, url, version, date).await;
    };
    let row = client
        .query_opt(
            "SELECT id, compose_json FROM value_sets
         WHERE COALESCE(resource_json->>'id', id) = $1
           AND ($2::text IS NULL OR resource_json->>'date' <= $2)",
            &[&id, &date],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    row.map(|row| (row.get(0), row.get(1)))
        .ok_or_else(|| HtsError::NotFound(format!("ValueSet/{id}")))
}

/// Look up a ValueSet by canonical URL with an optional version pin.
///
/// Mirrors `sqlite::value_set::resolve_value_set_versioned`: when `version`
/// is `Some`, only the matching `(url, version)` row is returned (or
/// NotFound). When `version` is `None`, the highest-versioned row sharing
/// the URL wins.
async fn resolve_value_set_versioned(
    client: &tokio_postgres::Client,
    url: &str,
    version: Option<&str>,
    date: Option<&str>,
) -> Result<(String, Option<String>), HtsError> {
    let sql = format!(
        "SELECT id, compose_json, version FROM value_sets \
         WHERE url = $1 \
           AND ($2::text IS NULL OR (resource_json->>'date') <= $2) \
         ORDER BY {}",
        crate::backends::vs_precedence_order_by("value_sets")
    );
    let rows = client
        .query(&sql, &[&url, &date])
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    if rows.is_empty() {
        let qualified = match version {
            Some(v) => format!("{url}|{v}"),
            None => url.to_string(),
        };
        return Err(HtsError::NotFound(format!(
            "A definition for the value Set \'{qualified}\' could not be found"
        )));
    }

    let row = match version {
        Some(v) => rows
            .into_iter()
            .find(|r| r.get::<_, Option<String>>(2).as_deref() == Some(v))
            .ok_or_else(|| {
                HtsError::NotFound(format!(
                    "A definition for the value Set \'{url}|{v}\' could not be found"
                ))
            })?,
        None => rows.into_iter().next().expect("non-empty"),
    };

    Ok((row.get(0), row.get(1)))
}

/// Fetch all cached expansion entries for `vs_id`.
async fn fetch_cache(
    client: &tokio_postgres::Client,
    vs_id: &str,
) -> Result<Vec<ExpansionContains>, HtsError> {
    let rows = client
        .query(
            "SELECT system_url, code, display, version
             FROM value_set_expansions
             WHERE value_set_id = $1
             ORDER BY system_url, code",
            &[&vs_id],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    Ok(rows
        .into_iter()
        .map(|row| ExpansionContains {
            system: row.get(0),
            version: row.get(3),
            code: row.get(1),
            display: row.get(2),
            is_abstract: None,

            inactive: None,

            designations: vec![],

            properties: vec![],
            extensions: vec![],
            contains: vec![],
        })
        .collect())
}

/// Returns true when every `compose.include[]` is a curated explicit
/// `concept[]` enumeration (no `filter[]`, no `valueSet[]` ref). The IG
/// `parameters/parameters-expand-enum-*` fixtures expect this shape to
/// stay flat in the response even when `excludeNested=false` (or
/// `hierarchical=true`) is requested — re-imposing the underlying CS
/// hierarchy on a hand-curated list contradicts the curator's intent.
///
/// Mirrors the detection at sqlite/value_set.rs:520-539.
fn compose_is_enumerated_value(compose: &serde_json::Value) -> bool {
    match compose.get("include").and_then(|v| v.as_array()) {
        Some(includes) if !includes.is_empty() => includes.iter().all(|inc| {
            let has_concept = inc
                .get("concept")
                .and_then(|c| c.as_array())
                .is_some_and(|a| !a.is_empty());
            let no_filter = inc
                .get("filter")
                .and_then(|f| f.as_array())
                .map(|a| a.is_empty())
                .unwrap_or(true);
            let no_vs_ref = inc
                .get("valueSet")
                .and_then(|v| v.as_array())
                .map(|a| a.is_empty())
                .unwrap_or(true);
            has_concept && no_filter && no_vs_ref
        }),
        _ => false,
    }
}

/// Same as [`compose_is_enumerated_value`] but accepts the compose as a
/// serialised JSON string (the URL-path branch carries it in that form).
fn compose_is_enumerated_json(compose_json: Option<&str>) -> bool {
    let Some(s) = compose_json else { return false };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(s) else {
        return false;
    };
    compose_is_enumerated_value(&v)
}

/// Returns true when `compose_json` describes the "overload" pattern: at
/// least one `system` URL appearing in `include[]` (or `exclude[]`) at
/// multiple distinct `version` values. Used to bypass the
/// `value_set_expansions` cache for those ValueSets — its PRIMARY KEY does
/// not include `version`, so caching would silently dedupe `(system, code)`
/// pairs that legitimately differ across versions.
///
/// Mirrors `sqlite/value_set.rs:compose_has_multi_version_pins`.
fn compose_has_multi_version_pins(compose_json: Option<&str>) -> bool {
    let cj = match compose_json {
        Some(s) => s,
        None => return false,
    };
    let compose: serde_json::Value = match serde_json::from_str(cj) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let mut by_system: HashMap<String, std::collections::HashSet<String>> = HashMap::new();
    for key in ["include", "exclude"] {
        if let Some(arr) = compose.get(key).and_then(|v| v.as_array()) {
            for inc in arr {
                let sys = match inc.get("system").and_then(|v| v.as_str()) {
                    Some(s) => s.to_string(),
                    None => continue,
                };
                let ver = inc
                    .get("version")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_default();
                by_system.entry(sys).or_default().insert(ver);
            }
        }
    }
    by_system.values().any(|s| s.len() > 1)
}

/// Compute an expansion from the raw `compose_json`. Entry point used by
/// `expand` and `validate_code` callers — sets up the recursion context
/// (depth 0, empty `visited` set).
async fn compute_expansion(
    client: &tokio_postgres::Client,
    compose_json: Option<&str>,
    force_system_versions: &HashMap<String, String>,
    system_version_defaults: &HashMap<String, String>,
    default_value_set_versions: &HashMap<String, String>,
    budget: &RowBudget,
) -> Result<Vec<ExpansionContains>, HtsError> {
    compute_expansion_with_contained(
        client,
        compose_json,
        force_system_versions,
        system_version_defaults,
        default_value_set_versions,
        &[],
        &[],
        budget,
    )
    .await
}

/// Like [`compute_expansion`] but also accepts the inline VS body's
/// `contained[]` array so `compose.include[].valueSet[]: ["#fragment"]`
/// references resolve to inline contained ValueSets. Used by callers that
/// have the full inline VS body in hand (the `expand` inline-VS branch and
/// the `validate_code` inline-VS branch when forwarding to the inline
/// validator). Mirrors the SQLite `InlineResolutionContext` / Cluster 5c.
#[allow(clippy::too_many_arguments)]
async fn compute_expansion_with_contained(
    client: &tokio_postgres::Client,
    compose_json: Option<&str>,
    force_system_versions: &HashMap<String, String>,
    system_version_defaults: &HashMap<String, String>,
    default_value_set_versions: &HashMap<String, String>,
    contained: &[serde_json::Value],
    tx_resources: &[serde_json::Value],
    budget: &RowBudget,
) -> Result<Vec<ExpansionContains>, HtsError> {
    budget.ensure_request_rows_left()?;
    // Index the ValueSets that have a compose; the first of an id wins.
    let mut contained_by_id = HashMap::new();
    for (id, value_set) in contained_value_sets(contained) {
        if value_set.get("compose").is_some() {
            contained_by_id.entry(id).or_insert(value_set);
        }
    }
    // The `tx-resource` ValueSets go into the same index under their
    // canonical: `url|version`, and `url` for the highest version (as
    // `TxValueSets` picks it). An id is never a canonical, so the two do not
    // collide. A reference is looked up here before the store, as on SQLite.
    let tx_value_sets = TxValueSets::new(tx_resources);
    let versioned: Vec<(String, &serde_json::Value)> = tx_resources
        .iter()
        .filter(|r| r["resourceType"].as_str() == Some("ValueSet"))
        .filter_map(|r| {
            let (url, version) = (r["url"].as_str()?, r["version"].as_str()?);
            let value_set = tx_value_sets.get(url, Some(version))?;
            Some((format!("{url}|{version}"), value_set))
        })
        .collect();
    for (canonical, value_set) in &versioned {
        contained_by_id
            .entry(canonical.as_str())
            .or_insert(*value_set);
    }
    for r in tx_resources {
        if let Some(url) = r["url"].as_str() {
            if let Some(value_set) = tx_value_sets.get(url, None) {
                contained_by_id.entry(url).or_insert(value_set);
            }
        }
    }
    compute_expansion_inner(
        client,
        compose_json,
        force_system_versions,
        system_version_defaults,
        default_value_set_versions,
        &contained_by_id,
        0,
        &mut ExpansionWalk::default(),
        budget,
    )
    .await
}

/// The codes a stored compose selects, for validating a code against it, and
/// the `system|version` of every clause whose pinned code system version
/// nobody has loaded. Such a clause selects nothing here; see
/// [`ExpansionWalk::unknown_cs_versions`].
async fn compute_expansion_for_validation(
    client: &tokio_postgres::Client,
    compose_json: Option<&str>,
    default_value_set_versions: &HashMap<String, String>,
    budget: &RowBudget,
) -> Result<(Vec<ExpansionContains>, Vec<String>), HtsError> {
    budget.ensure_request_rows_left()?;
    let none: HashMap<String, String> = HashMap::new();
    let mut walk = ExpansionWalk {
        unknown_cs_versions: Some(Vec::new()),
        ..Default::default()
    };
    let codes = compute_expansion_inner(
        client,
        compose_json,
        &none,
        &none,
        default_value_set_versions,
        &HashMap::new(),
        0,
        &mut walk,
        budget,
    )
    .await?;
    Ok((codes, walk.unknown_cs_versions.unwrap_or_default()))
}

/// State of one walk down the `valueSet[]` references of a compose.
#[derive(Default)]
struct ExpansionWalk {
    /// References being expanded, for cycle detection.
    visited: HashSet<String>,
    /// Codes gathered so far, reused ones included. The rows read are counted
    /// apart, by the [`RowBudget`] of the evaluation.
    work: ExpansionBudget,
    /// `Some` while a code is being validated: a clause that pins a code
    /// system version nobody has loaded then contributes no codes and adds
    /// its `system|version` here, instead of failing the whole walk as it
    /// does for `$expand`. The clauses of a compose are a union, so the
    /// other clauses can still answer.
    unknown_cs_versions: Option<Vec<String>>,
}

/// Recursive worker for `compute_expansion`. `depth` and `walk` thread
/// through `compose.include[].valueSet[]` references (Cluster C), and `budget`
/// counts the rows read for the whole evaluation. The
/// reference handling intersects every referenced VS expansion (mirroring
/// FHIR R5 §4.9.5) with any local system/concept/filter base set on the
/// same include. Cycle detection raises `HtsError::VsInvalid`; depth >= 4
/// emits a warning and skips the nested ref. Mirrors
/// `sqlite/value_set.rs:expand_includes_per_clause` (3220-3354) +
/// `resolve_vs_reference` (2944-3058).
#[allow(clippy::too_many_arguments)]
fn compute_expansion_inner<'a>(
    client: &'a tokio_postgres::Client,
    compose_json: Option<&'a str>,
    force_system_versions: &'a HashMap<String, String>,
    system_version_defaults: &'a HashMap<String, String>,
    default_value_set_versions: &'a HashMap<String, String>,
    contained: &'a HashMap<&'a str, &'a serde_json::Value>,
    depth: u8,
    walk: &'a mut ExpansionWalk,
    budget: &'a RowBudget,
) -> futures::future::BoxFuture<'a, Result<Vec<ExpansionContains>, HtsError>> {
    Box::pin(compute_expansion_inner_body(
        client,
        compose_json,
        force_system_versions,
        system_version_defaults,
        default_value_set_versions,
        contained,
        depth,
        walk,
        budget,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn compute_expansion_inner_body(
    client: &tokio_postgres::Client,
    compose_json: Option<&str>,
    force_system_versions: &HashMap<String, String>,
    system_version_defaults: &HashMap<String, String>,
    default_value_set_versions: &HashMap<String, String>,
    contained: &HashMap<&str, &serde_json::Value>,
    depth: u8,
    walk: &mut ExpansionWalk,
    budget: &RowBudget,
) -> Result<Vec<ExpansionContains>, HtsError> {
    let Some(raw) = compose_json else {
        return Ok(vec![]);
    };

    walk.work.charge_bytes(raw.len())?;
    let compose: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| HtsError::Internal(format!("Failed to parse compose_json: {e}")))?;
    ecl::check_compose_focus_budget(&compose)?;

    let empty_arr = vec![];
    let includes = compose["include"].as_array().unwrap_or(&empty_arr);
    let mut included: Vec<ExpansionContains> = Vec::new();
    let mut memo = RefMemo::new(includes);

    for inc in includes {
        let vs_refs_present = inc["valueSet"].as_array().is_some_and(|a| !a.is_empty());
        let has_local_system = inc["system"].as_str().is_some_and(|s| !s.is_empty());

        // ── compose.include[].valueSet[] handling (FHIR R5 §4.9.5) ─────────
        // Each entry is an additional condition on the include: a concept
        // matches only if it appears in EVERY referenced ValueSet. When the
        // include also has system / concept / filter, those local conditions
        // are intersected with the ref expansions. When the include has only
        // valueSet[] entries, the result is the intersection of the refs.
        if vs_refs_present {
            budget.note_reference_depth(depth);
            if depth >= MAX_REFERENCE_DEPTH {
                tracing::warn!(
                    "Max ValueSet include depth (4) reached; skipping nested valueSet references"
                );
                budget.charge(0)?;
                continue;
            }

            let vs_refs = inc["valueSet"].as_array().unwrap();
            // Preserve the FIRST referenced VS's emission order (mirrors
            // sqlite/value_set.rs:3252-3262 — pagination determinism for
            // exclude/exclude-gender2 etc.).
            let mut ref_sets: Vec<HashSet<(String, String)>> = Vec::new();
            let mut display_index: HashMap<(String, String), Option<String>> = HashMap::new();
            let mut version_index: HashMap<(String, String), Option<String>> = HashMap::new();
            let mut first_ref_order: Vec<(String, String)> = Vec::new();
            let mut first_ref_seen: HashSet<(String, String)> = HashSet::new();

            let expansions = pg_expand_clause_refs(
                client,
                inc,
                depth,
                walk,
                force_system_versions,
                system_version_defaults,
                default_value_set_versions,
                contained,
                budget,
                &mut memo,
            )
            .await?;
            for (idx, expansion) in expansions.iter().enumerate() {
                let mut set: HashSet<(String, String)> = HashSet::new();
                for c in expansion.codes.iter() {
                    let key = (c.system.clone(), c.code.clone());
                    display_index
                        .entry(key.clone())
                        .or_insert_with(|| c.display.clone());
                    version_index
                        .entry(key.clone())
                        .or_insert_with(|| c.version.clone());
                    if idx == 0 && vs_refs[0].is_string() && first_ref_seen.insert(key.clone()) {
                        first_ref_order.push(key.clone());
                    }
                    set.insert(key);
                }
                ref_sets.push(set);
            }

            let mut intersected: HashSet<(String, String)> = match ref_sets.first() {
                Some(first) => first.clone(),
                None => HashSet::new(),
            };
            for set in ref_sets.iter().skip(1) {
                intersected.retain(|k| set.contains(k));
            }

            // Build the local "base set" (system + concept + filter) and
            // intersect with the ref intersection. When the include has no
            // local system the result is just the ref intersection.
            let final_set: HashSet<(String, String)> = if has_local_system {
                let mut single_inc = inc.clone();
                if let Some(obj) = single_inc.as_object_mut() {
                    obj.remove("valueSet");
                }
                let single_compose = serde_json::json!({ "include": [single_inc] });
                let base_codes = compute_expansion_inner(
                    client,
                    Some(&single_compose.to_string()),
                    force_system_versions,
                    system_version_defaults,
                    default_value_set_versions,
                    contained,
                    depth + 1,
                    walk,
                    budget,
                )
                .await?;
                let mut bs: HashSet<(String, String)> = HashSet::new();
                for c in &base_codes {
                    let key = (c.system.clone(), c.code.clone());
                    bs.insert(key.clone());
                    display_index
                        .entry(key.clone())
                        .or_insert_with(|| c.display.clone());
                    version_index
                        .entry(key.clone())
                        .or_insert_with(|| c.version.clone());
                }
                intersected.intersection(&bs).cloned().collect()
            } else {
                intersected
            };

            // Emit in the first ref's order; survivors not in first_ref_order
            // (shouldn't happen — they must have been in ref_sets[0]) are
            // skipped silently.
            for key in &first_ref_order {
                if !final_set.contains(key) {
                    continue;
                }
                let (system, code) = key.clone();
                let display = display_index.get(key).cloned().unwrap_or(None);
                let version = version_index.get(key).cloned().unwrap_or(None);
                included.push(ExpansionContains {
                    system,
                    version,
                    code,
                    display,
                    is_abstract: None,
                    inactive: None,
                    designations: vec![],
                    properties: vec![],
                    extensions: vec![],
                    contains: vec![],
                });
            }

            continue;
        }

        let system_url = match inc["system"].as_str() {
            Some(s) if !s.is_empty() => s,
            _ => {
                budget.charge(0)?;
                continue;
            }
        };
        // Override order (mirrors `operations/expand.rs` + SQLite):
        //   force_system_versions[url] > include.version > system_version_defaults[url]
        // `force-system-version` overrides even an explicit include pin;
        // `system-version` only applies when the include omits version.
        let forced = force_system_versions.get(system_url).map(String::as_str);
        let raw_inc_version = inc["version"].as_str();
        let defaulted = system_version_defaults.get(system_url).map(String::as_str);
        let inc_version = forced.or(raw_inc_version).or(defaulted);

        let system_id = match resolve_compose_system_id(client, system_url, inc_version).await? {
            Some(id) => id,
            None => {
                // Distinguish two flavours of "not resolved":
                //   (a) the system URL itself isn't present in any
                //       CodeSystem row → silent warning + empty contribution
                //       (preserves the IG `*-not-found` fixtures).
                //   (b) the system exists, but the include's pinned version
                //       didn't match any stored CS version → bubble up as
                //       UNKNOWN_CODESYSTEM_VERSION_EXP per IG
                //       `version/vs-expand-v-wb` family. The operations
                //       layer (operations/expand.rs:UNKNOWN_CS_VERSION_EXP_PREFIX)
                //       recognises this sentinel and renders the proper 4xx
                //       OperationOutcome.
                //
                // Mirrors sqlite/value_set.rs:3392-3429.
                if let Some(inc_ver) = inc_version {
                    let any_row: bool = client
                        .query_one(
                            "SELECT EXISTS(SELECT 1 FROM code_systems WHERE url = $1)",
                            &[&system_url],
                        )
                        .await
                        .map(|r| r.get::<_, bool>(0))
                        .unwrap_or(false);
                    if any_row {
                        if let Some(unknown) = walk.unknown_cs_versions.as_mut() {
                            let canonical = format!("{system_url}|{inc_ver}");
                            if !unknown.contains(&canonical) {
                                unknown.push(canonical);
                            }
                            budget.charge(0)?;
                            continue;
                        }
                        let all_versions = cs_all_stored_versions(client, system_url).await;
                        let valid_str = format_valid_versions_msg(&all_versions);
                        let text = format!(
                            "A definition for CodeSystem '{system_url}' version '{inc_ver}' \
                             could not be found, so the value set cannot be expanded. \
                             Valid versions: {valid_str}"
                        );
                        return Err(HtsError::NotFound(format!(
                            "__UNKNOWN_CS_VERSION_EXP__:{text}"
                        )));
                    }
                }
                tracing::warn!(
                    system_url,
                    inc_version,
                    "Skipping unknown code system in ValueSet compose"
                );
                budget.charge(0)?;
                continue;
            }
        };

        // Look up the resolved CS row's actual version, so each
        // ExpansionContains can carry it. The compose-pin (`inc_version`)
        // may be a wildcard pattern like "1.x" that resolved to the
        // concrete `1.0.0` — we want the concrete value to land on items
        // and feed `used-codesystem` deduplication in `operations/expand.rs`.
        // Mirrors the SQLite `cs_version.clone()` writes in
        // `sqlite/value_set.rs:compute_expansion_with_versions`.
        // The same statement reads what the code system says about case,
        // for the codes of this clause (below).
        let cs_row = client
            .query_opt(
                "SELECT version, content, resource_json->>'caseSensitive' \
                 FROM code_systems WHERE id = $1",
                &[&system_id],
            )
            .await
            .ok()
            .flatten();
        let cs_version: Option<String> =
            cs_row.as_ref().and_then(|r| r.get::<_, Option<String>>(0));

        // Codes this clause writes in another case than a code system that
        // is not case sensitive stores them are read as the stored codes
        // from here on: enumerated concepts and filter values alike (#4130).
        // A supplement has the case rule of its code system, which is read
        // separately.
        let case_sensitive = cs_row
            .as_ref()
            .filter(|r| r.get::<_, Option<String>>(1).as_deref() != Some("supplement"))
            .map(|r| {
                crate::backends::code_case::stated_or_known(
                    system_url,
                    super::code_case::stated(r.get::<_, Option<String>>(2)),
                )
            });
        let respelled_inc =
            super::code_case::respelled_clause(client, &system_id, inc, case_sensitive).await?;
        let inc = respelled_inc.as_ref().unwrap_or(inc);

        // ── Filter-only include fast path ───────────────────────────────
        // When the include carries `filter[]` but no explicit `concept[]`,
        // the filter evaluation IS the candidate set. The Phase A branch
        // below would otherwise `SELECT code, display FROM concepts WHERE
        // system_id = $1` — for SNOMED that materialises ~350k
        // `ExpansionContains` structs only for Phase B to discard almost
        // all of them. That full enumeration was the dominant cost of cold
        // EX02/EX05 expansions. Mirrors sqlite/value_set.rs:3433, which
        // evaluates `apply_compose_filters` before falling back to a
        // whole-system scan.
        if inc["concept"].as_array().is_none()
            && inc["filter"].as_array().is_some_and(|a| !a.is_empty())
        {
            if let Some(mut filtered) =
                apply_compose_filters_pg(client, system_url, &system_id, inc, budget).await?
            {
                walk.work.charge_codes(filtered.len())?;
                for item in &mut filtered {
                    item.version = cs_version.clone();
                }
                included.extend(filtered);
            }
            continue;
        }

        // Phase A: collect the candidate concepts dictated by `concept[]` or
        // by enumerating the whole CodeSystem.
        let mut candidates: Vec<ExpansionContains> =
            if let Some(explicit_codes) = inc["concept"].as_array() {
                let mut out = Vec::with_capacity(explicit_codes.len());
                for entry in explicit_codes {
                    let code = match entry["code"].as_str() {
                        Some(c) => c.to_owned(),
                        None => continue,
                    };

                    // Drop codes that don't actually exist in the CS — the
                    // IG `simple-expand-enum-bad` fixture asserts that an
                    // unknown code in compose.include[].concept[] is
                    // silently filtered out of the expansion rather than
                    // surfacing as a phantom entry. Mirrors the SQLite
                    // INNER JOIN at sqlite/value_set.rs:3441-3470.
                    let row = match client
                        .query_opt(
                            "SELECT display FROM concepts WHERE system_id = $1 AND code = $2",
                            &[&system_id, &code],
                        )
                        .await
                        .map_err(|e| HtsError::StorageError(error_chain(&e)))?
                    {
                        Some(r) => r,
                        None => continue,
                    };
                    let display: Option<String> = row.get(0);

                    out.push(ExpansionContains {
                        system: system_url.to_owned(),
                        version: cs_version.clone(),
                        code,
                        display,
                        is_abstract: None,
                        inactive: None,
                        designations: vec![],
                        properties: vec![],
                        extensions: vec![],
                        contains: vec![],
                    });
                }
                // The expansion of an enumerated include is the listed
                // codes that exist, nothing more: an abstract code does not
                // bring its children with it (they are in the value set only
                // if they are listed too).
                out
            } else {
                // ORDER BY id preserves CodeSystem-defined insertion order
                // (concepts.id is BIGSERIAL → monotonic), which is what FHIR
                // expansion semantics require and what the IG
                // `exclude/exclude-gender2` fixture pins (`male` first, not
                // `female`). Concepts are inserted in the order they appear
                // in the source CodeSystem.concept[] array, so the
                // autoincrement column doubles as a stable definition-order
                // column. Mirrors sqlite/value_set.rs:3547-3556.
                let code_rows = client
                    .query(
                        "SELECT code, display FROM concepts WHERE system_id = $1 ORDER BY id",
                        &[&system_id],
                    )
                    .await
                    .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
                code_rows
                    .into_iter()
                    .map(|row| ExpansionContains {
                        system: system_url.to_owned(),
                        version: cs_version.clone(),
                        code: row.get(0),
                        display: row.get(1),
                        is_abstract: None,
                        inactive: None,
                        designations: vec![],
                        properties: vec![],
                        extensions: vec![],
                        contains: vec![],
                    })
                    .collect()
            };

        walk.work.charge_codes(candidates.len())?;

        // Phase B: narrow by `compose.include[].filter[]` (ANDed). Filters
        // operate on the underlying CodeSystem; we intersect each filter's
        // matching code set against `candidates`. The clause is charged once:
        // for its filters when it has any, else for its candidates.
        match apply_compose_filters_pg(client, system_url, &system_id, inc, budget).await? {
            None => budget.charge(candidates.len())?,
            Some(filtered) => {
                let keep: HashSet<String> = filtered.into_iter().map(|c| c.code).collect();
                candidates.retain(|c| keep.contains(&c.code));
            }
        }

        included.extend(candidates);
    }

    // Apply excludes — both explicit `concept[]` entries AND `filter[]`
    // entries (filters appear on exclude blocks too; same semantics).
    //
    // Version-aware exclude: per the IG `overload-expand-exclude*` fixtures,
    // an `exclude.concept[]` listing with a `version` pin removes only the
    // pinned version's copies of that code (mirrors sqlite/value_set.rs:3712-3735).
    // The version-blind `denied` covers exc.concept[] without a pin and
    // exc.filter[] without versionsMatch=false. The
    // `denied_whole_system_versioned` set holds filter-based excludes with
    // version pins; their effect is whole-system version-aware ONLY when
    // the VS sets `versionsMatch=false` (otherwise collapsed into `denied`).
    //
    // versionsMatch=false detection mirrors sqlite/value_set.rs:3140-3169 —
    // looks for a `valueset-expansion-parameter` extension on `compose` whose
    // inner `name=versionsMatch, value=false`.
    let versions_match_false = compose
        .get("extension")
        .and_then(|e| e.as_array())
        .map(|exts| {
            exts.iter().any(|ext| {
                let url_match = ext.get("url").and_then(|u| u.as_str())
                    == Some("http://hl7.org/fhir/StructureDefinition/valueset-expansion-parameter");
                if !url_match {
                    return false;
                }
                let inner = ext.get("extension").and_then(|e| e.as_array());
                let mut name: Option<&str> = None;
                let mut value: Option<&str> = None;
                if let Some(arr) = inner {
                    for sub in arr {
                        match sub.get("url").and_then(|u| u.as_str()) {
                            Some("name") => {
                                name = sub.get("valueCode").and_then(|v| v.as_str());
                            }
                            Some("value") => {
                                value = sub.get("valueString").and_then(|v| v.as_str());
                            }
                            _ => {}
                        }
                    }
                }
                name == Some("versionsMatch") && value == Some("false")
            })
        })
        .unwrap_or(false);

    let excludes = compose["exclude"].as_array().unwrap_or(&empty_arr);
    let mut denied: HashSet<(String, String)> = HashSet::new();
    let mut denied_versioned: HashSet<(String, String, String)> = HashSet::new();
    let mut denied_whole_system_versioned: HashSet<(String, String, String)> = HashSet::new();
    let mut memo = RefMemo::new(excludes);

    for exc in excludes {
        let exc_vs_refs_present = exc["valueSet"].as_array().is_some_and(|a| !a.is_empty());

        // exclude.valueSet[] handling — mirror sqlite/value_set.rs:3631-3697.
        // Each ref's expansion contributes (system, code) pairs to the denied
        // set. Multiple refs are intersected. When the exclude also has a
        // local system condition, the ref intersection is further narrowed
        // by the local set.
        if exc_vs_refs_present {
            budget.note_reference_depth(depth);
            if depth >= MAX_REFERENCE_DEPTH {
                tracing::warn!(
                    "Max ValueSet exclude depth (4) reached; skipping nested valueSet references"
                );
                budget.charge(0)?;
                continue;
            }
            let mut ref_sets: Vec<HashSet<(String, String)>> = Vec::new();
            let expansions = pg_expand_clause_refs(
                client,
                exc,
                depth,
                walk,
                force_system_versions,
                system_version_defaults,
                default_value_set_versions,
                contained,
                budget,
                &mut memo,
            )
            .await?;
            for resolved in &expansions {
                let set = resolved
                    .codes
                    .iter()
                    .map(|c| (c.system.clone(), c.code.clone()))
                    .collect();
                ref_sets.push(set);
            }
            let mut intersected: HashSet<(String, String)> = match ref_sets.first() {
                Some(first) => first.clone(),
                None => HashSet::new(),
            };
            for set in ref_sets.iter().skip(1) {
                intersected.retain(|k| set.contains(k));
            }

            let has_exc_local_system = exc["system"].as_str().is_some_and(|s| !s.is_empty());
            if has_exc_local_system {
                let mut single_exc = exc.clone();
                if let Some(obj) = single_exc.as_object_mut() {
                    obj.remove("valueSet");
                }
                // Reuse the include path with a synthesized single-include
                // compose to materialise the local exclude condition's
                // codes — same shape as the SQLite expand_single_include_local
                // helper.
                let single_compose = serde_json::json!({ "include": [single_exc] });
                let local = compute_expansion_inner(
                    client,
                    Some(&single_compose.to_string()),
                    force_system_versions,
                    system_version_defaults,
                    default_value_set_versions,
                    contained,
                    depth + 1,
                    walk,
                    budget,
                )
                .await?;
                let local_set: HashSet<(String, String)> =
                    local.into_iter().map(|c| (c.system, c.code)).collect();
                intersected.retain(|k| local_set.contains(k));
            }

            for k in intersected {
                denied.insert(k);
            }
            continue;
        }

        let exc_system = exc["system"].as_str().unwrap_or("").to_owned();
        let exc_version_pin: Option<String> = exc["version"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        // As for an include: the codes this clause writes are read in the
        // spelling of its code system (#4130). Only a clause that writes a
        // code with a letter in it reads anything for this.
        let respelled_exc = if exc_system.is_empty()
            || crate::backends::code_case::clause_codes_once(exc).is_empty()
        {
            None
        } else {
            let exc_forced = force_system_versions.get(&exc_system).map(String::as_str);
            let exc_def = system_version_defaults.get(&exc_system).map(String::as_str);
            let exc_version = exc_forced.or(exc["version"].as_str()).or(exc_def);
            match resolve_compose_system_id(client, &exc_system, exc_version).await? {
                Some(id) => super::code_case::respelled_clause(client, &id, exc, None).await?,
                None => None,
            }
        };
        let exc = respelled_exc.as_ref().unwrap_or(exc);
        if let Some(codes) = exc["concept"].as_array() {
            budget.charge(codes.len())?;
            for entry in codes {
                if let Some(code) = entry["code"].as_str() {
                    match &exc_version_pin {
                        Some(v) => {
                            denied_versioned.insert((
                                exc_system.clone(),
                                v.clone(),
                                code.to_owned(),
                            ));
                        }
                        None => {
                            denied.insert((exc_system.clone(), code.to_owned()));
                        }
                    }
                }
            }
        }

        // Filter-based excludes: resolve system_id and apply the same filter
        // helper, then add the resulting codes to the appropriate denied
        // set. Whole-system version-aware exclude only fires when the VS has
        // `versionsMatch=false`; otherwise the version pin is collapsed to
        // version-blind. Mirrors sqlite/value_set.rs:3744-3755.
        let has_exc_filter = exc["filter"].as_array().is_some_and(|a| !a.is_empty());
        let has_exc_concept = exc["concept"].as_array().is_some_and(|a| !a.is_empty());
        // exclude { system: X } with no concept[], no filter[], no valueSet[]
        // means "remove every code from X". Mirrors sqlite/value_set.rs:3738-3754
        // (whole-system exclude branch). Without this PG silently dropped the
        // exclude, leaving total != 0 for the IG `exclude/exclude-all` fixture.
        if (has_exc_filter || (!has_exc_concept && !exc_system.is_empty()))
            && !exc_system.is_empty()
        {
            // Same override order as the include loop above.
            let exc_forced = force_system_versions.get(&exc_system).map(String::as_str);
            let exc_raw = exc["version"].as_str();
            let exc_def = system_version_defaults.get(&exc_system).map(String::as_str);
            let exc_version = exc_forced.or(exc_raw).or(exc_def);
            if let Some(exc_system_id) =
                resolve_compose_system_id(client, &exc_system, exc_version).await?
            {
                // Either apply the explicit filters or, when there are
                // none, expand the entire CodeSystem (whole-system exclude).
                let codes_to_deny: Vec<String> = if has_exc_filter {
                    let filtered =
                        apply_compose_filters_pg(client, &exc_system, &exc_system_id, exc, budget)
                            .await?;
                    filtered
                        .unwrap_or_default()
                        .into_iter()
                        .map(|c| c.code)
                        .collect()
                } else {
                    let rows = client
                        .query(
                            "SELECT code FROM concepts WHERE system_id = $1",
                            &[&exc_system_id],
                        )
                        .await
                        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
                    budget.charge(rows.len())?;
                    rows.into_iter().map(|r| r.get::<_, String>(0)).collect()
                };
                walk.work.charge_codes(codes_to_deny.len())?;
                for code in codes_to_deny {
                    match (&exc_version_pin, versions_match_false) {
                        (Some(v), true) => {
                            denied_whole_system_versioned.insert((
                                exc_system.clone(),
                                v.clone(),
                                code,
                            ));
                        }
                        _ => {
                            denied.insert((exc_system.clone(), code));
                        }
                    }
                }
            } else {
                budget.charge(0)?;
            }
        }
    }

    if !denied.is_empty()
        || !denied_versioned.is_empty()
        || (versions_match_false && !denied_whole_system_versioned.is_empty())
    {
        included.retain(|c| {
            if denied.contains(&(c.system.clone(), c.code.clone())) {
                return false;
            }
            if let Some(ver) = c.version.as_deref() {
                if denied_versioned.contains(&(c.system.clone(), ver.to_owned(), c.code.clone())) {
                    return false;
                }
                if versions_match_false
                    && denied_whole_system_versioned.contains(&(
                        c.system.clone(),
                        ver.to_owned(),
                        c.code.clone(),
                    ))
                {
                    return false;
                }
            }
            true
        });
    }

    // An expansion is a set: a code that two includes both bring in is in it
    // once. Done here, where every include has been expanded, so each caller
    // (and each cache filled from the result) counts and pages the same list.
    if may_list_twice(includes) {
        dedupe_expansion(&mut included);
    }

    Ok(included)
}

/// Expand the `valueSet[]` references of one include or exclude clause, reusing
/// what `memo` holds. Each different reference gives one expansion, in order.
#[allow(clippy::too_many_arguments)]
async fn pg_expand_clause_refs<'r>(
    client: &tokio_postgres::Client,
    clause: &'r serde_json::Value,
    depth: u8,
    walk: &mut ExpansionWalk,
    force_system_versions: &HashMap<String, String>,
    system_version_defaults: &HashMap<String, String>,
    default_value_set_versions: &HashMap<String, String>,
    contained: &HashMap<&str, &serde_json::Value>,
    budget: &RowBudget,
    memo: &mut RefMemo<'r>,
) -> Result<Vec<Arc<RefExpansion>>, HtsError> {
    let missing = memo.missing(clause);
    for &ref_url in &missing {
        tokio::task::yield_now().await;
        walk.work.charge_reference()?;
        let codes = pg_expand_vs_reference(
            client,
            ref_url,
            depth,
            walk,
            force_system_versions,
            system_version_defaults,
            default_value_set_versions,
            contained,
            budget,
        )
        .await?;
        // This backend only logs the warnings of an expansion.
        let warnings = Vec::new();
        memo.store(ref_url, RefExpansion { codes, warnings });
    }
    let expansions = memo.use_clause(clause, &mut walk.work, &mut Vec::new())?;
    // The different references of the clause, in the order of `expansions`.
    let mut seen = HashSet::new();
    let references = clause["valueSet"].as_array().into_iter().flatten();
    let references = references
        .filter_map(|r| r.as_str())
        .filter(|r| seen.insert(*r));
    let missing: HashSet<&str> = missing.into_iter().collect();
    for (ref_url, expansion) in references.zip(&expansions) {
        if !missing.contains(ref_url) && budget.reuse_reference(ref_url, depth)?.is_none() {
            budget.charge(expansion.codes.len())?;
        }
    }
    Ok(expansions)
}

/// Resolve a `compose.include[].valueSet[]` reference to its expansion.
///
/// - Bubbles `HtsError::VsInvalid` when the URL is already in `visited` —
///   cycles are reported as hard errors so the operations layer can render
///   the FHIR-spec OperationOutcome (4xx). Mirrors sqlite/value_set.rs:2952-2980.
/// - Honours an explicit `|version` suffix on the ref, falling back to a
///   `default-valueset-version` request-level pin when the ref is bare
///   (mirrors sqlite/value_set.rs:3016-3026).
/// - Recurses via `compute_expansion_inner` at depth+1 so further nested
///   `valueSet[]` refs participate in cycle detection and depth limits.
/// - `#fragment` (contained-VS) refs are resolved against the supplied
///   `contained[]` array. The matched contained VS's compose is then
///   expanded recursively — same code path as a stored VS reference but
///   without a DB lookup.
/// - A reference resolved before in the same evaluation is answered from
///   `budget`, without reading its rows again.
#[allow(clippy::too_many_arguments)]
async fn pg_expand_vs_reference(
    client: &tokio_postgres::Client,
    ref_url: &str,
    depth: u8,
    walk: &mut ExpansionWalk,
    force_system_versions: &HashMap<String, String>,
    system_version_defaults: &HashMap<String, String>,
    default_value_set_versions: &HashMap<String, String>,
    contained: &HashMap<&str, &serde_json::Value>,
    budget: &RowBudget,
) -> Result<Arc<Vec<ExpansionContains>>, HtsError> {
    if walk.visited.contains(ref_url) {
        return Err(HtsError::VsInvalid(format!(
            "Cyclic reference detected when excluding {ref_url} via [{ref_url}]"
        )));
    }
    if let Some(known) = budget.reuse_reference(ref_url, depth)? {
        // The caller gathers its codes again, along another path.
        walk.work.charge_codes(known.len())?;
        return Ok(known);
    }
    let outer = budget.enter_reference(depth);
    walk.visited.insert(ref_url.to_owned());
    let codes = pg_resolve_vs_reference(
        client,
        ref_url,
        depth,
        walk,
        force_system_versions,
        system_version_defaults,
        default_value_set_versions,
        contained,
        budget,
    )
    .await;
    walk.visited.remove(ref_url);
    let codes = Arc::new(codes?);
    if codes.is_empty() {
        budget.charge(0)?;
    }
    budget.keep_reference(ref_url, depth, outer, &codes, true);
    Ok(codes)
}

/// Resolves a reference for [`pg_expand_vs_reference`], which has checked
/// that `ref_url` is not being resolved already.
#[allow(clippy::too_many_arguments)]
async fn pg_resolve_vs_reference(
    client: &tokio_postgres::Client,
    ref_url: &str,
    depth: u8,
    walk: &mut ExpansionWalk,
    force_system_versions: &HashMap<String, String>,
    system_version_defaults: &HashMap<String, String>,
    default_value_set_versions: &HashMap<String, String>,
    contained: &HashMap<&str, &serde_json::Value>,
    budget: &RowBudget,
) -> Result<Vec<ExpansionContains>, HtsError> {
    if let Some(id) = ref_url.strip_prefix('#') {
        // Look up the matching contained ValueSet and recurse into its
        // compose. Mirrors sqlite/value_set.rs:lookup_compose +
        // resolve_vs_reference.
        let compose_str = contained
            .get(id)
            .and_then(|r| r.get("compose"))
            .map(|c| c.to_string());
        return if let Some(compose) = compose_str {
            compute_expansion_inner(
                client,
                Some(&compose),
                force_system_versions,
                system_version_defaults,
                default_value_set_versions,
                contained,
                depth + 1,
                walk,
                budget,
            )
            .await
        } else {
            tracing::warn!(
                ref_url,
                "Contained ValueSet reference not found in inline contained[] array; treating as empty"
            );
            Ok(vec![])
        };
    }

    let (bare_url, ref_version) = match ref_url.split_once('|') {
        Some((u, v)) => (u, Some(v.to_string())),
        None => (ref_url, None),
    };
    let effective_version: Option<String> = ref_version
        .clone()
        .or_else(|| default_value_set_versions.get(bare_url).cloned());
    let pin_was_explicit = ref_version.is_some() || effective_version.is_some();

    // A ValueSet the request supplies as a `tx-resource` comes before the
    // store. A version must match exactly.
    let tx_key = match effective_version.as_deref() {
        Some(version) => format!("{bare_url}|{version}"),
        None => bare_url.to_owned(),
    };
    let tx_compose = contained
        .get(tx_key.as_str())
        .and_then(|r| r.get("compose"))
        .map(|c| c.to_string());
    if let Some(compose) = tx_compose {
        return compute_expansion_inner(
            client,
            Some(&compose),
            force_system_versions,
            system_version_defaults,
            default_value_set_versions,
            contained,
            depth + 1,
            walk,
            budget,
        )
        .await;
    }

    match resolve_value_set_versioned(client, bare_url, effective_version.as_deref(), None).await {
        Ok((_ref_vs_id, ref_compose)) => {
            // Recurse — the bypass for the cache mirrors compute_expansion's
            // own multi-version handling implicitly; for ref expansion the
            // cache is fine but we pay re-compute cost here for simplicity.
            compute_expansion_inner(
                client,
                ref_compose.as_deref(),
                force_system_versions,
                system_version_defaults,
                default_value_set_versions,
                contained,
                depth + 1,
                walk,
                budget,
            )
            .await
        }
        Err(e) => {
            // Explicit version pin that doesn't resolve must surface as a
            // hard NotFound (mirrors SQLite valueset-version/expand-indirect-
            // expand-zero-pinned-wrong fixture). Otherwise, warn and
            // contribute an empty set so a missing optional ref doesn't
            // collapse the whole expansion.
            if pin_was_explicit && matches!(e, HtsError::NotFound(_)) {
                Err(e)
            } else {
                tracing::warn!(
                    ref_url,
                    "Referenced ValueSet not found; excluded from expansion"
                );
                Ok(vec![])
            }
        }
    }
}

/// Apply `compose.include[].filter[]` (or `compose.exclude[].filter[]`) to
/// produce the set of concepts the filter chain matches in the underlying
/// CodeSystem identified by (`system_url`, `system_id`).
///
/// Returns:
/// - `Ok(None)` when the block carries no filters.
/// - `Ok(Some(vec))` with the AND-intersection of every filter's match set.
///
/// Supported ops:
/// - `=` (and single-value `in`): property-equality on `concept_properties`,
///   with boolean-style "absence means false" for the `= false` case.
/// - `is-a`: a recursive CTE walking `concept_hierarchy` downward from the
///   root (including the root itself).
/// - `regex`: whole-value match against `code`, `display` or a named property,
///   evaluated in Rust with the `regex` crate.
///
/// Also supported: `descendent-of`, `child-of`, `!=`, `is-not-a`,
/// `generalizes`, and comma-separated `in` / `not-in`. Unknown ops (e.g.
/// `exists`) emit a `tracing::warn!` and contribute an empty set to the AND,
/// which collapses the include.
///
/// Every set read for a filter is charged to `budget`. Once the intersection
/// is empty the remaining filters read nothing; an invalid one is still
/// reported, and each distinct `regex` pattern is compiled only once for that.
async fn apply_compose_filters_pg(
    client: &tokio_postgres::Client,
    system_url: &str,
    system_id: &str,
    inc: &serde_json::Value,
    budget: &RowBudget,
) -> Result<Option<Vec<ExpansionContains>>, HtsError> {
    let filters_raw = match inc["filter"].as_array() {
        Some(f) if !f.is_empty() => f,
        _ => return Ok(None),
    };

    // Normalise R4-encoded filter ops. The R5→R4 ValueSet converter clears
    // `op` when the operator has no R4 enum value (CHILDOF, DESCENDENTLEAF)
    // and stashes the original code in a cross-version extension. Restore
    // the op from `_op.extension[]` (HAPI converter canonical placement) or
    // `filter.extension[]` (legacy clients) before dispatch — drives the IG
    // `simple-expand-child-of` "R5/R4 transformation" test that arrives with
    // `op=null` when the server reports fhirVersion=4.x.
    //
    // Mirrors sqlite/value_set.rs:3812-3871.
    const EXT_FILTER_OP_URL: &str =
        "http://hl7.org/fhir/5.0/StructureDefinition/extension-ValueSet.compose.include.filter.op";
    fn find_filter_op_extension(exts: &serde_json::Value) -> Option<&str> {
        exts.as_array()?.iter().find_map(|ext| {
            let url = ext.get("url").and_then(|v| v.as_str())?;
            if url == EXT_FILTER_OP_URL {
                ext.get("valueCode").and_then(|v| v.as_str())
            } else {
                None
            }
        })
    }
    let filters_owned: Vec<serde_json::Value> = filters_raw
        .iter()
        .map(|f| {
            let mut f = f.clone();
            let needs_recovery = f
                .get("op")
                .and_then(|v| v.as_str())
                .map(str::is_empty)
                .unwrap_or(true);
            if needs_recovery {
                let recovered = f
                    .get("_op")
                    .and_then(|primitive| primitive.get("extension"))
                    .and_then(find_filter_op_extension)
                    .map(str::to_owned)
                    .or_else(|| {
                        f.get("extension")
                            .and_then(find_filter_op_extension)
                            .map(str::to_owned)
                    });
                if let Some(code) = recovered {
                    f["op"] = serde_json::Value::String(code);
                }
            }
            f
        })
        .collect();
    let filters: &[serde_json::Value] = &filters_owned;

    let mut result: Option<HashSet<String>> = None;
    let mut display_map: HashMap<String, Option<String>> = HashMap::new();
    // `regex` patterns already found valid while the result was empty.
    let mut checked_patterns: HashSet<&str> = HashSet::new();

    for f in filters {
        let property = f["property"].as_str().unwrap_or("");
        let op = f["op"].as_str().unwrap_or("");
        let value = f["value"].as_str().unwrap_or("");

        // `in` / `not-in` on the concept identifier (`concept` / `code`) list
        // codes, not values of a property named `concept` — the property
        // lookup below would match nothing. Mirrors SQLite's
        // `query_property_in` / `is_concept_prop`.
        let is_concept_prop = property == "concept" || property == "code";

        // Filters on a property with a built-in meaning, and `exists`
        // filters: one statement each (see `backends::known_properties`).
        let known = known_filter_predicate_pg(client, system_id, property, op, value).await?;

        if result.as_ref().is_some_and(HashSet::is_empty) {
            // Nothing else awaits here and the caller sets the number of
            // filters: yield so the request timeout can drop this future.
            tokio::task::yield_now().await;
            if known.is_none() && !(op == "regex" && checked_patterns.contains(value)) {
                check_pg_filter(system_url, op, value)?;
                if op == "regex" {
                    checked_patterns.insert(value);
                }
            }
            continue;
        }

        // The values of an `in` / `not-in` list; a single value otherwise.
        let values: Vec<&str> = if value.contains(',') && matches!(op, "in" | "not-in") {
            value
                .split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .collect()
        } else {
            vec![value]
        };

        // `!=` / `not-in` on a set that is already narrowed: take away what
        // matches instead of reading the rest of the code system.
        if let Some(prev) = result.as_mut()
            && known.is_none()
            && (op == "!=" || (op == "not-in" && !is_concept_prop))
            && !values.is_empty()
        {
            let excluded =
                pg_filter_property_eq(client, system_url, system_id, property, &values).await?;
            budget.charge(excluded.len())?;
            for (code, _) in &excluded {
                prev.remove(code);
            }
            continue;
        }

        let known_matches = match known {
            Some(predicate) => Some(pg_filter_known_property(client, system_id, &predicate).await?),
            None => None,
        };
        let matches: Vec<(String, Option<String>)> = match op {
            _ if known_matches.is_some() => known_matches.unwrap_or_default(),
            "in" if is_concept_prop => pg_filter_code_in(client, system_id, value, true).await?,
            "not-in" if is_concept_prop => {
                pg_filter_code_in(client, system_id, value, false).await?
            }
            // Multi-value `in`: any of the values.
            "=" | "in" => {
                pg_filter_property_eq(client, system_url, system_id, property, &values).await?
            }
            "is-a" => pg_filter_is_a(client, system_url, system_id, value).await?,
            // `descendent-of` is `is-a` minus the root itself — strict subtree.
            // The IG `other/dual-filter` fixture uses
            // `op=descendent-of, value=AA` AND-intersected with property=A; PG
            // previously fell through to the "unsupported, treat as empty" branch
            // and the include collapsed.
            "descendent-of" => {
                let mut v = pg_filter_is_a(client, system_url, system_id, value).await?;
                v.retain(|(c, _)| c != value);
                v
            }
            "child-of" => pg_filter_child_of(client, system_url, system_id, value).await?,
            "regex" => pg_filter_regex(client, system_id, property, value, budget).await?,
            // A `not-in` list without a value selects nothing.
            "not-in" if values.is_empty() => Vec::new(),
            // Concepts whose property is none of the listed values (concepts
            // without the property pass). Drives notSelectable-prop-out* IG
            // fixtures.
            "!=" | "not-in" => {
                pg_filter_property_ne(client, system_url, system_id, property, &values).await?
            }
            // `is-not-a`: every concept of the system minus the closure of the
            // root (root included).
            "is-not-a" => pg_filter_is_not_a(client, system_url, system_id, value).await?,
            // `generalizes`: the concept itself plus all of its ancestors.
            "generalizes" => pg_filter_generalizes(client, system_url, system_id, value).await?,
            other => {
                // Treat unknown ops as the empty set so the
                // include collapses (rather than panicking or accidentally
                // returning every concept).
                tracing::warn!(
                    system_url,
                    property,
                    op = other,
                    value,
                    "PG compose filter op not yet supported — treating as empty set"
                );
                Vec::new()
            }
        };

        // `regex` charges the rows it matches against, not only its matches.
        if op != "regex" {
            budget.charge(matches.len())?;
        }

        let code_set: HashSet<String> = matches
            .iter()
            .map(|(code, display)| {
                // First-seen display wins; tolerates duplicates from the
                // intersection of property and hierarchy filters.
                display_map
                    .entry(code.clone())
                    .or_insert_with(|| display.clone());
                code.clone()
            })
            .collect();

        match result.as_mut() {
            Some(prev) => prev.retain(|c| code_set.contains(c)),
            None => result = Some(code_set),
        }
    }

    let codes = result.unwrap_or_default();
    let mut out: Vec<ExpansionContains> = codes
        .into_iter()
        .map(|code| {
            let display = display_map.get(&code).cloned().unwrap_or(None);
            ExpansionContains {
                system: system_url.to_owned(),
                version: None,
                code,
                display,
                is_abstract: None,
                inactive: None,
                designations: vec![],
                properties: vec![],
                extensions: vec![],
                contains: vec![],
            }
        })
        .collect();
    out.sort_by(|a, b| a.code.cmp(&b.code));
    Ok(Some(out))
}

/// Reports what is wrong with a filter that will not be evaluated, as its
/// evaluation would.
fn check_pg_filter(system_url: &str, op: &str, value: &str) -> Result<(), HtsError> {
    match op {
        "is-a" | "descendent-of" => require_filter_value(system_url, "is-a", value),
        "child-of" | "is-not-a" | "generalizes" => require_filter_value(system_url, op, value),
        "regex" => compile_regex_filter(value).map(drop),
        _ => Ok(()),
    }
}

/// Refuses a hierarchy filter that names no concept.
fn require_filter_value(system_url: &str, op: &str, value: &str) -> Result<(), HtsError> {
    if value.is_empty() {
        return Err(HtsError::VsInvalid(format!(
            "The system {system_url} filter with property = concept, op = {op} has no value"
        )));
    }
    Ok(())
}

use crate::backends::known_properties::{self, KnownPropertyCodes, Probe, PropertyPredicate};

/// The property codes a filter that compares stored values reads: the code
/// the filter names, and the local codes declared with a uri ending in
/// `#<property>`. The named code is always one of them - a code system that
/// declares `notSelectable` with a uri of its own still filters on it.
async fn literal_property_codes(
    client: &tokio_postgres::Client,
    system_url: &str,
    property: &str,
) -> Vec<String> {
    let mut codes = cs_property_local_codes(client, system_url, property).await;
    if !codes.iter().any(|c| c == property) {
        codes.insert(0, property.to_string());
    }
    codes
}

/// The predicate for a filter that `backends::known_properties` answers, or
/// `None` for every other filter. Mirrors SQLite's `known_filter_predicate`:
/// the property declarations are read only for a filter that names one of the
/// built-in properties.
async fn known_filter_predicate_pg(
    client: &tokio_postgres::Client,
    system_id: &str,
    property: &str,
    op: &str,
    value: &str,
) -> Result<Option<PropertyPredicate>, HtsError> {
    if !known_properties::filter_may_apply(property, op) {
        return Ok(None);
    }
    let codes = if known_properties::filter_needs_declarations(property) {
        let declared: Option<serde_json::Value> = client
            .query_opt(
                "SELECT resource_json -> 'property' FROM code_systems WHERE id = $1",
                &[&system_id],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?
            .and_then(|row| row.get::<_, Option<serde_json::Value>>(0));
        KnownPropertyCodes::from_declarations(declared.as_ref())
    } else {
        KnownPropertyCodes::default()
    };
    PropertyPredicate::new(&codes, property, op, value)
}

/// The concepts of `system_id` that `predicate` selects, in one statement.
/// In a large system it reads the concepts that have a property from
/// `idx_props_property_value`, like [`pg_filter_property_eq`], instead of
/// probing every concept of the system; a small system is filtered concept
/// by concept, so that it does not read the property rows of every other
/// code system.
async fn pg_filter_known_property(
    client: &tokio_postgres::Client,
    system_id: &str,
    predicate: &PropertyPredicate,
) -> Result<Vec<(String, Option<String>)>, HtsError> {
    // Asked up front (at most `SMALL_SYSTEM_CONCEPTS` index entries) only
    // when the answer changes the statement.
    let probe = if predicate.whole_system_probe(|| true) == Probe::PerConcept {
        let larger = client
            .query_opt(
                "SELECT 1 FROM concepts WHERE system_id = $1 OFFSET $2 LIMIT 1",
                &[
                    &system_id,
                    &(known_properties::SMALL_SYSTEM_CONCEPTS as i64),
                ],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?
            .is_some();
        predicate.whole_system_probe(|| !larger)
    } else {
        Probe::Sets
    };
    let mut texts: Vec<String> = vec![system_id.to_string()];
    let condition = predicate.sql("c.id", probe, &mut |value| {
        texts.push(value.to_string());
        format!("${}", texts.len())
    });
    let sql =
        format!("SELECT c.code, c.display FROM concepts c WHERE c.system_id = $1 AND {condition}");
    let params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = texts
        .iter()
        .map(|t| t as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    let rows = client
        .query(&sql, params.as_slice())
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    Ok(rows
        .into_iter()
        .map(|r| (r.get::<_, String>(0), r.get::<_, Option<String>>(1)))
        .collect())
}

/// Resolve every concept in `system_id` carrying one of `values` for the FHIR
/// property (strict). Honours locally-renamed property aliases. Returns the
/// concepts that have an EXPLICIT row in `concept_properties` matching
/// the (property-alias, value) pair — concepts that omit the property
/// entirely do not match (mirrors SQLite's `query_property_eq`). The IG
/// `notSelectable/notSelectable-{prop,noprop,reprop,unprop}-false`
/// fixtures depend on strict equality for the `=false` case (a previous
/// "absence means false" hack returned every code without an explicit
/// =true marker, which silently included unannotated codes the IG
/// expects filtered out).
async fn pg_filter_property_eq(
    client: &tokio_postgres::Client,
    system_url: &str,
    system_id: &str,
    property: &str,
    values: &[&str],
) -> Result<Vec<(String, Option<String>)>, HtsError> {
    let property_aliases = literal_property_codes(client, system_url, property).await;

    // Drive the query from `idx_props_property_value` (property, value,
    // concept_id): the inner scan returns the (small) set of concept ids
    // carrying the pair, then a primary-key semi-join fetches their
    // code/display. The previous `EXISTS`-correlated form let the planner
    // scan every concept in the system and probe per row — ~350k probes for
    // SNOMED, the dominant cost of cold EX05 property-filter expansions.
    let rows = client
        .query(
            "SELECT c.code, c.display
               FROM concepts c
              WHERE c.system_id = $1
                AND c.id IN (
                    SELECT cp.concept_id
                      FROM concept_properties cp
                     WHERE cp.property = ANY($2::text[])
                       AND cp.value = ANY($3::text[])
                )",
            &[&system_id, &property_aliases, &values],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    Ok(rows
        .into_iter()
        .map(|r| (r.get::<_, String>(0), r.get::<_, Option<String>>(1)))
        .collect())
}

/// `in` (`include = true`) / `not-in` (`include = false`) on the concept
/// identifier: the concepts of `system_id` whose code is (or is not) one of
/// the comma-separated `values`.
async fn pg_filter_code_in(
    client: &tokio_postgres::Client,
    system_id: &str,
    values: &str,
    include: bool,
) -> Result<Vec<(String, Option<String>)>, HtsError> {
    let codes: Vec<&str> = values
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .collect();
    let sql = if include {
        "SELECT code, display FROM concepts WHERE system_id = $1 AND code = ANY($2::text[])"
    } else {
        "SELECT code, display FROM concepts WHERE system_id = $1 AND NOT (code = ANY($2::text[]))"
    };
    let rows = client
        .query(sql, &[&system_id, &codes])
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    Ok(rows
        .into_iter()
        .map(|r| (r.get::<_, String>(0), r.get::<_, Option<String>>(1)))
        .collect())
}

/// Inverse of [`pg_filter_property_eq`]: returns every concept in
/// `system_id` MINUS those carrying one of `values` for the property.
/// Drives FHIR `op=!=` and `op=not-in`. Concepts without the
/// property at all PASS — the IG `notSelectable-prop-out*` fixtures rely on
/// "select every concept whose `notSelectable` is NOT `true` (or absent)".
/// Mirrors sqlite/value_set.rs:3998-4021.
async fn pg_filter_property_ne(
    client: &tokio_postgres::Client,
    system_url: &str,
    system_id: &str,
    property: &str,
    values: &[&str],
) -> Result<Vec<(String, Option<String>)>, HtsError> {
    let property_aliases = literal_property_codes(client, system_url, property).await;

    let rows = client
        .query(
            "SELECT c.code, c.display
               FROM concepts c
              WHERE c.system_id = $1
                AND NOT EXISTS (
                    SELECT 1 FROM concept_properties cp
                     WHERE cp.concept_id = c.id
                       AND cp.property = ANY($2::text[])
                       AND cp.value = ANY($3::text[])
                )",
            &[&system_id, &property_aliases, &values],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    Ok(rows
        .into_iter()
        .map(|r| (r.get::<_, String>(0), r.get::<_, Option<String>>(1)))
        .collect())
}

/// The codes and displays that `sql` selects from the rows of `concept_closure`
/// for one code. If the table does not cover that code, `sql` runs again on the
/// hierarchy instead.
///
/// In `sql`, `$1` is the system and `$2` the code.
async fn query_closure(
    client: &tokio_postgres::Client,
    walk: Walk,
    sql: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
) -> Result<Vec<(String, Option<String>)>, HtsError> {
    let error = |e: tokio_postgres::Error| HtsError::StorageError(error_chain(&e));
    // The check is part of the query, so that both see the same snapshot and a
    // covered code costs no other round trip. It adds a row without a code.
    let covered = covered_sql("$1", "$2");
    let checked = format!("SELECT NULL::text, NULL::text WHERE NOT {covered} UNION ALL ({sql})");
    let rows = client.query(&checked, params).await.map_err(error)?;
    let concepts: Option<Vec<_>> = rows
        .iter()
        .map(|row| Some((row.get::<_, Option<String>>(0)?, row.get(1))))
        .collect();
    if let Some(concepts) = concepts {
        return Ok(concepts);
    }
    let walked = walk_sql(walk, "$1", "$2") + sql;
    let rows = client.query(&walked, params).await.map_err(error)?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

/// How many concepts are below `root_code`, itself included.
async fn count_descendants(
    client: &tokio_postgres::Client,
    system_id: &str,
    root_code: &str,
) -> Result<u32, HtsError> {
    let count = query_closure(
        client,
        Walk::Descendants,
        "SELECT COUNT(*)::text, NULL::text FROM concept_closure
          WHERE system_id = $1 AND ancestor_code = $2",
        &[&system_id, &root_code],
    )
    .await?;
    let count = count.first().and_then(|(count, _)| count.parse().ok());
    Ok(count.unwrap_or(0))
}

/// Resolve `is-a` filter: the root code itself plus every descendant.
///
/// Queries the precomputed `concept_closure` table (PK
/// `(system_id, ancestor_code, descendant_code)`) for an indexed range scan
/// instead of a per-request recursive CTE on `concept_hierarchy`. Mirrors the
/// SQLite is-a path.
///
/// While an import has yet to build the closure, see [`query_closure`]. An
/// unknown root code gives an empty result.
async fn pg_filter_is_a(
    client: &tokio_postgres::Client,
    system_url: &str,
    system_id: &str,
    root_code: &str,
) -> Result<Vec<(String, Option<String>)>, HtsError> {
    require_filter_value(system_url, "is-a", root_code)?;

    query_closure(
        client,
        Walk::Descendants,
        "SELECT c.code, c.display
               FROM concept_closure cc
               JOIN concepts c ON c.system_id = $1 AND c.code = cc.descendant_code
              WHERE cc.system_id = $1 AND cc.ancestor_code = $2",
        &[&system_id, &root_code],
    )
    .await
}

/// `is-not-a`: every concept in `system_id` except `root_code` and its
/// descendants.
async fn pg_filter_is_not_a(
    client: &tokio_postgres::Client,
    system_url: &str,
    system_id: &str,
    root_code: &str,
) -> Result<Vec<(String, Option<String>)>, HtsError> {
    require_filter_value(system_url, "is-not-a", root_code)?;

    query_closure(
        client,
        Walk::Descendants,
        "SELECT c.code, c.display
               FROM concepts c
              WHERE c.system_id = $1
                AND NOT EXISTS (
                    SELECT 1 FROM concept_closure cc
                     WHERE cc.system_id = $1
                       AND cc.ancestor_code = $2
                       AND cc.descendant_code = c.code
                )",
        &[&system_id, &root_code],
    )
    .await
}

/// `generalizes`: `code` itself plus every ancestor (closure rows where
/// `code` is the descendant).
async fn pg_filter_generalizes(
    client: &tokio_postgres::Client,
    system_url: &str,
    system_id: &str,
    code: &str,
) -> Result<Vec<(String, Option<String>)>, HtsError> {
    require_filter_value(system_url, "generalizes", code)?;

    query_closure(
        client,
        Walk::Ancestors,
        "SELECT c.code, c.display
               FROM concept_closure cc
               JOIN concepts c ON c.system_id = $1 AND c.code = cc.ancestor_code
              WHERE cc.system_id = $1 AND cc.descendant_code = $2",
        &[&system_id, &code],
    )
    .await
}

/// Direct children of `parent_code` (one level only, parent NOT included).
/// Mirrors the SQLite `child-of` filter semantics: returns the codes whose
/// `concept_hierarchy.parent_code` literally equals the supplied code.
async fn pg_filter_child_of(
    client: &tokio_postgres::Client,
    system_url: &str,
    system_id: &str,
    parent_code: &str,
) -> Result<Vec<(String, Option<String>)>, HtsError> {
    require_filter_value(system_url, "child-of", parent_code)?;

    let rows = client
        .query(
            "SELECT c.code, c.display
               FROM concept_hierarchy h
               JOIN concepts c
                 ON c.system_id = h.system_id AND c.code = h.child_code
              WHERE h.system_id = $1 AND h.parent_code = $2",
            &[&system_id, &parent_code],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    Ok(rows
        .into_iter()
        .map(|r| (r.get::<_, String>(0), r.get::<_, Option<String>>(1)))
        .collect())
}

/// Longest `regex` filter value accepted. The pattern is compiled by the
/// `regex` crate, whose matching time is linear in the pattern and the
/// input; this bounds the pattern.
pub(crate) const MAX_REGEX_FILTER_LEN: usize = 1024;

/// Refuses a `regex` filter value longer than [`MAX_REGEX_FILTER_LEN`].
fn check_regex_filter_len(value: &str) -> Result<(), HtsError> {
    if value.len() > MAX_REGEX_FILTER_LEN {
        return Err(HtsError::InvalidRequest(format!(
            "regex filter value exceeds the maximum length of {MAX_REGEX_FILTER_LEN} bytes"
        )));
    }
    Ok(())
}

/// Compiles a `regex` compose filter value into a matcher that must match
/// the whole candidate string.
///
/// The value is compiled by the `regex` crate, as the SQLite backend does:
/// it has no backreferences or lookaround and matches in time linear in the
/// input. A value that is too long is refused with
/// [`HtsError::InvalidRequest`]; an empty value, one the `regex` crate does
/// not accept, or one whose compiled program is over
/// [`REGEX_SIZE_LIMIT`](crate::backends::regex_filter::REGEX_SIZE_LIMIT) is
/// refused with [`HtsError::VsInvalid`].
fn compile_regex_filter(value: &str) -> Result<regex::Regex, HtsError> {
    check_regex_filter_len(value)?;
    crate::backends::regex_filter::compile(value)
}

/// What a `regex` compose filter is matched against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegexFilterTarget {
    /// The concept code (`code`, `concept`, or no property).
    Code,
    /// The concept display. A concept without a display never matches.
    Display,
    /// The values of a named concept property.
    Property,
}

impl RegexFilterTarget {
    fn for_property(property: &str) -> Self {
        match property {
            "code" | "concept" | "" => Self::Code,
            "display" => Self::Display,
            _ => Self::Property,
        }
    }

    /// Whether a concept row passes the filter. `property_value` is the
    /// value of the named property and is only read for
    /// [`RegexFilterTarget::Property`].
    ///
    /// Fails for a value longer than
    /// [`MAX_REGEX_MATCH_LEN`](crate::backends::regex_filter::MAX_REGEX_MATCH_LEN).
    fn matches(
        self,
        regex: &regex::Regex,
        code: &str,
        display: Option<&str>,
        property_value: Option<&str>,
    ) -> Result<bool, HtsError> {
        let candidate = match self {
            Self::Code => Some(code),
            Self::Display => display,
            Self::Property => property_value,
        };
        match candidate {
            Some(value) => crate::backends::regex_filter::is_match(regex, value),
            None => Ok(false),
        }
    }
}

/// Rows of a `regex` filter handed to a blocking thread at a time.
const REGEX_ROW_BATCH: usize = 4096;

/// The `(code, display)` of the `(code, display, property value)` rows that
/// pass a `regex` filter, in row order.
///
/// Runs on a blocking thread and fails once the request that thread is
/// working for has been dropped: the flag is read before every row. Fails
/// for a value over the length limit, as [`RegexFilterTarget::matches`] does.
fn match_regex_rows<'a>(
    rows: impl Iterator<Item = (&'a str, Option<&'a str>, Option<&'a str>)>,
    regex: &regex::Regex,
    target: RegexFilterTarget,
) -> Result<Vec<(String, Option<String>)>, HtsError> {
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    for (code, display, property_value) in rows {
        crate::backends::request_scope::check()?;
        if target.matches(regex, code, display, property_value)? {
            out.push((code.to_string(), display.map(str::to_string)));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod regex_filter_tests {
    use super::*;

    #[test]
    fn a_regex_filter_longer_than_the_maximum_is_refused() {
        assert!(check_regex_filter_len(&"a".repeat(MAX_REGEX_FILTER_LEN)).is_ok());
        assert!(matches!(
            check_regex_filter_len(&"a".repeat(MAX_REGEX_FILTER_LEN + 1)),
            Err(HtsError::InvalidRequest(_))
        ));
        assert!(compile_regex_filter(&"a".repeat(MAX_REGEX_FILTER_LEN)).is_ok());
        assert!(matches!(
            compile_regex_filter(&"a".repeat(MAX_REGEX_FILTER_LEN + 1)),
            Err(HtsError::InvalidRequest(_))
        ));
    }

    #[test]
    fn a_backreference_pattern_is_refused_as_vs_invalid() {
        assert!(matches!(
            compile_regex_filter(r"a(a*)(a*)(a*)(a*)(a*)\1\2\3\4\5x[0-9]+"),
            Err(HtsError::VsInvalid(_))
        ));
        assert!(matches!(
            compile_regex_filter(r"(a)\1"),
            Err(HtsError::VsInvalid(_))
        ));
    }

    #[test]
    fn lookaround_and_malformed_patterns_are_refused_as_vs_invalid() {
        for pattern in ["a(?=b)", "a(?!b)", "(?<=a)b", "(unclosed", "[a-", ""] {
            assert!(
                matches!(compile_regex_filter(pattern), Err(HtsError::VsInvalid(_))),
                "pattern {pattern:?} must be refused"
            );
        }
    }

    #[test]
    fn a_pattern_must_match_the_whole_value() {
        let regex = compile_regex_filter("ab+").unwrap();
        assert!(regex.is_match("abbb"));
        assert!(!regex.is_match("xabbb"));
        assert!(!regex.is_match("abbbx"));
        assert!(!regex.is_match("abbb\n"));

        let alternation = compile_regex_filter("a|bc").unwrap();
        assert!(alternation.is_match("a"));
        assert!(alternation.is_match("bc"));
        assert!(!alternation.is_match("ac"));
        assert!(!alternation.is_match("abc"));
    }

    #[test]
    fn nested_quantifiers_match_in_linear_time() {
        let regex = compile_regex_filter("(a+)+(a*)*(a|aa)+x[0-9]+").unwrap();
        let value = format!("{}y1", "a".repeat(20_000));
        let started = std::time::Instant::now();
        assert!(!regex.is_match(&value));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn the_property_name_selects_what_is_matched() {
        assert_eq!(
            RegexFilterTarget::for_property("code"),
            RegexFilterTarget::Code
        );
        assert_eq!(
            RegexFilterTarget::for_property("concept"),
            RegexFilterTarget::Code
        );
        assert_eq!(RegexFilterTarget::for_property(""), RegexFilterTarget::Code);
        assert_eq!(
            RegexFilterTarget::for_property("display"),
            RegexFilterTarget::Display
        );
        assert_eq!(
            RegexFilterTarget::for_property("status"),
            RegexFilterTarget::Property
        );
    }

    #[test]
    fn each_target_matches_its_own_column() {
        let regex = compile_regex_filter("A[0-9]+").unwrap();

        let matches =
            |target: RegexFilterTarget, code: &str, display: Option<&str>, value: Option<&str>| {
                target.matches(&regex, code, display, value).unwrap()
            };

        let code = RegexFilterTarget::Code;
        assert!(matches(code, "A12", Some("other"), None));
        assert!(!matches(code, "B12", Some("A12"), Some("A12")));

        let display = RegexFilterTarget::Display;
        assert!(matches(display, "B12", Some("A12"), None));
        assert!(!matches(display, "A12", Some("other"), Some("A12")));
        assert!(!matches(display, "A12", None, Some("A12")));

        let property = RegexFilterTarget::Property;
        assert!(matches(property, "B12", None, Some("A12")));
        assert!(!matches(property, "A12", Some("A12"), Some("other")));
        assert!(!matches(property, "A12", Some("A12"), None));
    }

    /// A pattern whose compiled program is over the size limit is refused
    /// before any row is read (#3779).
    #[test]
    fn a_pattern_over_the_compiled_size_limit_is_refused_as_vs_invalid() {
        match compile_regex_filter(r"(?:\w{1,10}){1,10}") {
            Err(HtsError::VsInvalid(message)) => {
                assert!(message.contains("compiles to more than"), "{message}");
            }
            other => panic!("{other:?}"),
        }
    }

    /// Only the value the filter is matched against is held to the length
    /// limit, and a longer one fails the request (#3779).
    #[test]
    fn a_value_over_the_length_limit_is_refused_for_its_own_target_only() {
        let regex = compile_regex_filter("a+").unwrap();
        let long = "a".repeat(crate::backends::regex_filter::MAX_REGEX_MATCH_LEN + 1);
        let long = long.as_str();

        let code = RegexFilterTarget::Code;
        assert!(code.matches(&regex, "aa", Some(long), Some(long)).unwrap());
        assert!(matches!(
            code.matches(&regex, long, None, None),
            Err(HtsError::TooCostly(_))
        ));
        assert!(matches!(
            RegexFilterTarget::Display.matches(&regex, "aa", Some(long), None),
            Err(HtsError::TooCostly(_))
        ));
        assert!(matches!(
            RegexFilterTarget::Property.matches(&regex, "aa", None, Some(long)),
            Err(HtsError::TooCostly(_))
        ));

        let rows: Vec<(String, Option<String>, Option<String>)> = vec![
            ("aa".to_string(), None, None),
            (long.to_string(), None, None),
        ];
        assert!(matches!(
            matched(&rows, &regex, code),
            Err(HtsError::TooCostly(_))
        ));
    }

    /// One row per index: every third code matches `A[0-9]+`, and so does the
    /// display or the property value of some of the others.
    fn rows(count: usize) -> Vec<(String, Option<String>, Option<String>)> {
        (0..count)
            .map(|i| {
                let code = if i % 3 == 0 {
                    format!("A{i}")
                } else {
                    format!("B{i}")
                };
                let display = (i % 2 == 0).then(|| format!("A{i}"));
                let property_value = (i % 5 == 0).then(|| format!("A{i}"));
                (code, display, property_value)
            })
            .collect()
    }

    fn matched(
        rows: &[(String, Option<String>, Option<String>)],
        regex: &regex::Regex,
        target: RegexFilterTarget,
    ) -> Result<Vec<(String, Option<String>)>, HtsError> {
        match_regex_rows(
            rows.iter().map(|(code, display, value)| {
                (code.as_str(), display.as_deref(), value.as_deref())
            }),
            regex,
            target,
        )
    }

    #[test]
    fn matching_rows_in_batches_keeps_the_rows_a_single_pass_keeps() {
        let regex = compile_regex_filter("A[0-9]+").unwrap();
        let rows = rows(775);

        for target in [
            RegexFilterTarget::Code,
            RegexFilterTarget::Display,
            RegexFilterTarget::Property,
        ] {
            let expected: Vec<(String, Option<String>)> = rows
                .iter()
                .filter(|(code, display, value)| {
                    target
                        .matches(&regex, code, display.as_deref(), value.as_deref())
                        .unwrap()
                })
                .map(|(code, display, _)| (code.clone(), display.clone()))
                .collect();
            assert!(!expected.is_empty(), "{target:?}");
            assert!(expected.len() < rows.len(), "{target:?}");

            assert_eq!(matched(&rows, &regex, target).unwrap(), expected);

            let in_batches: Vec<(String, Option<String>)> = rows
                .chunks(100)
                .flat_map(|chunk| matched(chunk, &regex, target).unwrap())
                .collect();
            assert_eq!(in_batches, expected, "{target:?}");
        }
    }

    /// Once its request is dropped, the matching ends with an error instead
    /// of going through the remaining rows (#3545).
    #[test]
    fn matching_stops_for_an_abandoned_request() {
        let regex = compile_regex_filter("A[0-9]+").unwrap();
        let rows = rows(10);
        assert!(matched(&rows, &regex, RegexFilterTarget::Code).is_ok());

        let _abandoned = crate::backends::request_scope::abandoned_for_test();
        assert!(matches!(
            matched(&rows, &regex, RegexFilterTarget::Code),
            Err(HtsError::TooCostly(_))
        ));
    }

    /// A request dropped while its rows are being matched ends the loop at
    /// the next row, not at a later interval (#3779).
    #[test]
    fn matching_stops_at_the_first_row_after_the_request_is_dropped() {
        use std::sync::atomic::Ordering;

        let regex = compile_regex_filter("A[0-9]+").unwrap();
        let rows = rows(10);
        let (_scope, flag) = crate::backends::request_scope::awaited_for_test();

        let mut read = 0usize;
        let outcome = match_regex_rows(
            rows.iter().enumerate().map(|(i, (code, display, value))| {
                read += 1;
                if i == 3 {
                    flag.store(true, Ordering::Relaxed);
                }
                (code.as_str(), display.as_deref(), value.as_deref())
            }),
            &regex,
            RegexFilterTarget::Code,
        );
        assert!(matches!(outcome, Err(HtsError::TooCostly(_))));
        assert_eq!(read, 4);
    }

    /// A request dropped while a batch is being matched ends the matching on
    /// its blocking thread (#3545).
    #[tokio::test]
    async fn dropping_the_request_stops_the_batch_it_was_matching() {
        use crate::backends::request_scope::request_blocking;
        use std::time::Duration;

        let regex = compile_regex_filter("A[0-9]+").unwrap();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel();

        let mut request = Box::pin(request_blocking(move || {
            let _ = started_tx.send(());
            let started = std::time::Instant::now();
            let endless =
                std::iter::repeat::<(&str, Option<&str>, Option<&str>)>(("B1", None, None))
                    .take_while(|_| started.elapsed() < Duration::from_secs(30));
            let outcome = match_regex_rows(endless, &regex, RegexFilterTarget::Code);
            let _ = done_tx.send(outcome.map(|kept| kept.len()));
        }));

        tokio::select! {
            _ = &mut request => panic!("the batch should still be matching"),
            started = started_rx => started.expect("the work should have started"),
        }
        drop(request);

        let outcome =
            tokio::task::spawn_blocking(move || done_rx.recv_timeout(Duration::from_secs(60)))
                .await
                .expect("join")
                .expect("the abandoned work should report back");
        assert!(matches!(outcome, Err(HtsError::TooCostly(_))));
    }
}

/// Evaluates a `regex` compose filter over the concepts of `system_id`.
///
/// `property` may be `code` / `concept` (the concept code), `display`, or
/// any concept property name. The rows are streamed from PostgreSQL and
/// matched in Rust with the `regex` crate, so the cost is linear in the
/// pattern and the data and both backends accept the same syntax. For a
/// named property the query is narrowed to the `concept_properties` rows
/// of that property; a concept is kept when any of its values matches.
///
/// The rows are matched on a blocking thread, [`REGEX_ROW_BATCH`] at a
/// time, and the matching ends when this future is dropped.
async fn pg_filter_regex(
    client: &tokio_postgres::Client,
    system_id: &str,
    property: &str,
    value: &str,
    budget: &RowBudget,
) -> Result<Vec<(String, Option<String>)>, HtsError> {
    use futures::TryStreamExt;

    let regex = compile_regex_filter(value)?;
    let target = RegexFilterTarget::for_property(property);

    let rows = match target {
        RegexFilterTarget::Code => {
            client
                .query_raw(
                    "SELECT c.code, c.display, NULL::text FROM concepts c
                      WHERE c.system_id = $1",
                    [system_id],
                )
                .await
        }
        RegexFilterTarget::Display => {
            client
                .query_raw(
                    "SELECT c.code, c.display, NULL::text FROM concepts c
                      WHERE c.system_id = $1 AND c.display IS NOT NULL",
                    [system_id],
                )
                .await
        }
        RegexFilterTarget::Property => {
            client
                .query_raw(
                    "SELECT c.code, c.display, cp.value
                       FROM concept_properties cp
                       JOIN concepts c ON c.id = cp.concept_id AND c.system_id = $1
                      WHERE cp.property = $2",
                    [system_id, property],
                )
                .await
        }
    }
    .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    let mut rows = std::pin::pin!(rows);

    let dedupe = target == RegexFilterTarget::Property;
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    let mut batch: Vec<tokio_postgres::Row> = Vec::new();
    loop {
        let row = rows
            .try_next()
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        let exhausted = row.is_none();
        batch.extend(row);
        if batch.len() >= REGEX_ROW_BATCH || (exhausted && !batch.is_empty()) {
            budget.charge(batch.len())?;
            let batch_rows = std::mem::take(&mut batch);
            let batch_regex = regex.clone();
            let matched = crate::backends::request_scope::request_blocking(move || {
                match_regex_rows(
                    batch_rows.iter().map(|row| {
                        (
                            row.get::<_, &str>(0),
                            row.get::<_, Option<&str>>(1),
                            row.get::<_, Option<&str>>(2),
                        )
                    }),
                    &batch_regex,
                    target,
                )
            })
            .await
            .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))??;
            for (code, display) in matched {
                if !dedupe || seen.insert(code.clone()) {
                    out.push((code, display));
                }
            }
        }
        if exhausted {
            break;
        }
    }
    if out.is_empty() {
        budget.charge(0)?;
    }
    Ok(out)
}

/// Resolve the storage id of the `code_systems` row matching the (url,
/// optional version) pair declared on a `compose.include[]` entry.
///
/// Mirrors the SQLite helper: `1.x.x`-style patterns match the highest
/// version sharing the literal segments, an exact version requires a literal
/// match, and `None` falls back to the latest revision.
async fn resolve_compose_system_id(
    client: &tokio_postgres::Client,
    url: &str,
    version: Option<&str>,
) -> Result<Option<String>, HtsError> {
    // Candidates come back best-first under the shared precedence rule, so the
    // unpinned branch below can simply take the head. Previously ordered by
    // `COALESCE(version,'') DESC` alone, which ignored the content/has-concepts
    // tiers and the original-vs-copy tier.
    let sql = format!(
        "SELECT id, version FROM code_systems WHERE url = $1 ORDER BY {}",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    let rows = client
        .query(&sql, &[&url])
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    let candidates: Vec<(String, Option<String>)> = rows
        .into_iter()
        .map(|r| (r.get::<_, String>(0), r.get::<_, Option<String>>(1)))
        .collect();
    if candidates.is_empty() {
        return Ok(None);
    }

    // SNOMED CT edition URIs, edition-only URIs and bare release dates.
    if let Some(v) = version
        && let Some(chosen) =
            crate::snomed_edition::select(&candidates, |(_, ver)| ver.as_deref(), v)
    {
        return Ok(chosen.map(|(id, _)| id.clone()));
    }

    let chosen = match version {
        // Pattern matching ONLY for `.x` wildcards / bare "x" / dot-containing
        // versions ("1.0" → highest "1.0.x"). Single-integer versions ("1",
        // "2") with no dot must EXACT-match — IG fixtures (vs-expand-v-wb)
        // treat bare "1" as a distinct unrecognised version that must
        // surface UNKNOWN_CODESYSTEM_VERSION rather than alias to "1.x.x".
        // Mirrors sqlite/value_set.rs:resolve_ver_against_candidates rules.
        Some(v) if v.contains(".x") || v == "x" || v.contains('.') => {
            compose_select_version(&candidates, v)
        }
        Some(v) => candidates
            .into_iter()
            .find(|(_, ver)| ver.as_deref() == Some(v)),
        None => candidates.into_iter().next(),
    };
    Ok(chosen.map(|(id, _)| id))
}

fn compose_select_version(
    candidates: &[(String, Option<String>)],
    pattern: &str,
) -> Option<(String, Option<String>)> {
    let segments: Vec<&str> = pattern.split('.').collect();
    candidates
        .iter()
        .filter(|(_, v)| match v {
            Some(actual) => compose_version_matches(actual, &segments),
            None => false,
        })
        .max_by(|a, b| a.1.cmp(&b.1))
        .cloned()
}

fn compose_version_matches(actual: &str, pattern_segments: &[&str]) -> bool {
    let actual_segments: Vec<&str> = actual.split('.').collect();
    if pattern_segments.len() > actual_segments.len() {
        return false;
    }
    pattern_segments
        .iter()
        .zip(actual_segments.iter())
        .all(|(p, a)| *p == "x" || *p == *a)
}

/// Find the canonical URL of a CodeSystem whose `valueSet` property equals `vs_url`.
async fn find_cs_for_implicit_vs(
    client: &tokio_postgres::Client,
    vs_url: &str,
    date: Option<&str>,
) -> Result<String, HtsError> {
    let rows = client
        .query(
            "SELECT url FROM code_systems
             WHERE (resource_json->>'valueSet') = $1
               AND ($2::text IS NULL OR (resource_json->>'date') <= $2)",
            &[&vs_url, &date],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    rows.into_iter()
        .next()
        .map(|r| r.get::<_, String>(0))
        .ok_or_else(|| {
            HtsError::NotFound(format!(
                "A definition for the value Set \'{vs_url}\' could not be found"
            ))
        })
}

/// Build a tree-structured expansion from a flat list of concepts.
async fn build_hierarchical_expansion(
    client: &tokio_postgres::Client,
    flat: Vec<ExpansionContains>,
    max_nodes: Option<u32>,
) -> Result<Vec<ExpansionContains>, HtsError> {
    if flat.is_empty() {
        return Ok(flat);
    }

    let expansion_set: HashSet<ConceptKey> = flat
        .iter()
        .map(|c| (c.system.clone(), c.code.clone(), c.version.clone()))
        .collect();

    // Use the version already resolved for each concept, including compose
    // pins and request overrides. Only concepts with no version metadata keep
    // the existing precedence fallback.
    let systems: HashSet<(String, Option<String>)> = flat
        .iter()
        .map(|c| (c.system.clone(), c.version.clone()))
        .collect();
    let mut system_id_map: HashMap<(String, Option<String>), String> = HashMap::new();
    for (sys_url, version) in &systems {
        let sql = format!(
            "SELECT id FROM code_systems WHERE url = $1 AND ($2::text IS NULL OR version = $2) \
             ORDER BY {} LIMIT 1",
            crate::backends::cs_precedence_order_by("code_systems")
        );
        let rows = client
            .query(&sql, &[sys_url, version])
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        if let Some(row) = rows.into_iter().next() {
            system_id_map.insert((sys_url.clone(), version.clone()), row.get(0));
        }
    }

    let mut parent_to_children: HashMap<ConceptKey, Vec<ConceptKey>> = HashMap::new();

    for ((sys_url, version), sys_id) in &system_id_map {
        let edge_rows = client
            .query(
                "SELECT parent_code, child_code FROM concept_hierarchy WHERE system_id = $1",
                &[sys_id],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

        for row in edge_rows {
            let parent_code: String = row.get(0);
            let child_code: String = row.get(1);
            let parent_key = (sys_url.clone(), parent_code, version.clone());
            let child_key = (sys_url.clone(), child_code, version.clone());
            if expansion_set.contains(&parent_key) && expansion_set.contains(&child_key) {
                parent_to_children
                    .entry(parent_key)
                    .or_default()
                    .push(child_key);
            }
        }
    }

    crate::backends::hierarchy::nest_expansion(flat, &parent_to_children, max_nodes)
}

/// Write computed expansion entries into the `value_set_expansions` cache.
///
/// Uses a transaction so the DELETE+INSERTs are atomic: without it, another
/// connection running `write_value_set` (which also DELETEs expansion rows
/// for the same `value_set_id` inside its own import transaction) can
/// interleave its buffered DELETE with our per-statement autocommits and
/// leave the cache with only the entries we inserted *after* that DELETE.
/// The symptom is a validate-code call reading a partially populated cache
/// (e.g. only the last-inserted code survives).
async fn populate_cache(
    client: &mut tokio_postgres::Client,
    vs_id: &str,
    codes: &[ExpansionContains],
) -> Result<(), HtsError> {
    let tx = client
        .transaction()
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    tx.execute(
        "DELETE FROM value_set_expansions WHERE value_set_id = $1",
        &[&vs_id],
    )
    .await
    .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    // Bulk-insert via UNNEST over four parallel arrays. Replaces 5,975
    // per-row roundtrips with one query for a typical VSAC VS — measurable
    // on the EX04 cold-miss path. `ON CONFLICT DO NOTHING` is evaluated
    // per row, preserving the prior dedupe semantics.
    if !codes.is_empty() {
        let n = codes.len();
        let mut systems: Vec<&str> = Vec::with_capacity(n);
        let mut codes_arr: Vec<&str> = Vec::with_capacity(n);
        let mut displays: Vec<Option<&str>> = Vec::with_capacity(n);
        let mut versions: Vec<Option<&str>> = Vec::with_capacity(n);
        for item in codes {
            systems.push(item.system.as_str());
            codes_arr.push(item.code.as_str());
            displays.push(item.display.as_deref());
            versions.push(item.version.as_deref());
        }

        tx.execute(
            "INSERT INTO value_set_expansions (value_set_id, system_url, code, display, version)
             SELECT $1, sys, code, display, version
             FROM UNNEST($2::text[], $3::text[], $4::text[], $5::text[])
                  AS t(sys, code, display, version)
             ON CONFLICT DO NOTHING",
            &[&vs_id, &systems, &codes_arr, &displays, &versions],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    }

    tx.commit()
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    Ok(())
}

// ── Implicit-ValueSet (?fhir_vs) helpers ──────────────────────────────────────

/// FHIR defines query-parameter patterns on a CodeSystem URL that implicitly
/// describe a ValueSet (FHIR R4 §4.8.7):
///
/// | URL form | Pattern | Meaning |
/// |---|---|---|
/// | `<cs>?fhir_vs` | `AllConcepts` | Every code in the CodeSystem |
/// | `<cs>?fhir_vs=isa/<code>` | `IsA(code)` | Descendants (subsumees) of `code` |
#[derive(Debug)]
enum FhirVsPattern {
    AllConcepts,
    IsA(String),
}

/// Parse a `?fhir_vs` implicit ValueSet URL.
///
/// Returns `Some((cs_url, pattern))` on a recognised pattern, `None` otherwise.
fn parse_fhir_vs_url(url: &str) -> Option<(String, FhirVsPattern)> {
    let (base, query) = url.split_once('?')?;
    if !query.starts_with("fhir_vs") {
        return None;
    }
    let rest = &query["fhir_vs".len()..];
    if rest.is_empty() {
        return Some((base.to_owned(), FhirVsPattern::AllConcepts));
    }
    let value = rest.strip_prefix('=')?;
    if let Some(code) = value.strip_prefix("isa/") {
        return Some((base.to_owned(), FhirVsPattern::IsA(code.to_owned())));
    }
    None
}

/// Recognise the narrow inline-compose shape that iter 7k's paginated
/// closure-table fast path can serve directly: a single `include` with a
/// single hierarchy filter on `property=concept` and nothing else.
///
/// Returns `Some((system_url, root_code, exclude_self))` only when the compose
/// body matches EXACTLY:
/// ```text
/// {
///   "include": [{
///     "system": "<url>",
///     "filter": [{
///       "property": "concept",
///       "op":       "is-a" | "descendent-of",
///       "value":    "<root>",
///     }],
///   }],
///   // no "exclude", no "concept", no nested "valueSet" refs
/// }
/// ```
/// `exclude_self` is `true` for `descendent-of` (strict subtree, root
/// excluded) and `false` for `is-a` (subtree including the root).
///
/// Anything else (multiple includes, multiple filters, AND-intersected
/// property filters, concept lists, valueSet refs, an `exclude[]`) returns
/// `None` so the caller falls through to the existing compute path.
fn extract_single_hierarchy_include(compose: &serde_json::Value) -> Option<(String, String, bool)> {
    // Reject any top-level `exclude` (even an empty one is fine, but a
    // non-empty one would change the result).
    if let Some(excl) = compose.get("exclude").and_then(|v| v.as_array()) {
        if !excl.is_empty() {
            return None;
        }
    }
    let include = compose.get("include")?.as_array()?;
    if include.len() != 1 {
        return None;
    }
    let inc = &include[0];

    // Bail on any nested valueSet refs or concept enumerations.
    if let Some(vs_refs) = inc.get("valueSet").and_then(|v| v.as_array()) {
        if !vs_refs.is_empty() {
            return None;
        }
    }
    if let Some(concepts) = inc.get("concept").and_then(|v| v.as_array()) {
        if !concepts.is_empty() {
            return None;
        }
    }

    let system = inc.get("system")?.as_str()?;
    if system.is_empty() {
        return None;
    }
    let filters = inc.get("filter")?.as_array()?;
    if filters.len() != 1 {
        return None;
    }
    let f = &filters[0];
    let prop = f.get("property")?.as_str()?;
    let op = f.get("op")?.as_str()?;
    let val = f.get("value")?.as_str()?;
    if prop != "concept" || val.is_empty() {
        return None;
    }
    let exclude_self = match op {
        "is-a" => false,
        "descendent-of" => true,
        _ => return None,
    };
    Some((system.to_owned(), val.to_owned(), exclude_self))
}

/// Resolve the winning `code_systems.id` for a given canonical URL.
///
/// Multiple rows can share a URL (empty stub + real import, or an original and a
/// re-published copy). Ordering comes from [`crate::backends::cs_precedence_order_by`],
/// the same text SQLite uses.
///
/// This previously ordered by `COALESCE(version,'') DESC` alone while claiming in
/// its doc comment to match SQLite — it did not. It lacked the content and
/// has-concepts tiers, so on Postgres an empty `content=not-present` stub whose
/// version string merely sorted higher (e.g. SNOMED's `"current"` stub, since
/// `'c' > '2'`) would beat a fully imported edition and `$expand` would return
/// nothing. That was a Postgres-only defect independent of the copy-vs-original
/// bug this ordering also fixes.
async fn resolve_system_id_pg(
    client: &tokio_postgres::Client,
    cs_url: &str,
) -> Result<Option<String>, HtsError> {
    let sql = format!(
        "SELECT id FROM code_systems WHERE url = $1 ORDER BY {} LIMIT 1",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    let row = client
        .query_opt(&sql, &[&cs_url])
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    Ok(row.map(|r| r.get::<_, String>(0)))
}

/// Validate a code against a `?fhir_vs` implicit ValueSet pattern directly,
/// without materializing the full expansion.
///
/// - `AllConcepts` — O(1) point lookup in the `concepts` table.
/// - `IsA(root)` — recursive CTE walking `concept_hierarchy` downward from
///   `root` to check whether `code` is a descendant-or-self.
async fn validate_fhir_vs(
    client: &tokio_postgres::Client,
    case_flags: &super::code_case::CaseFlags,
    cs_url: &str,
    pattern: &FhirVsPattern,
    code: &str,
    system: Option<&str>,
) -> Result<Option<ExpansionContains>, HtsError> {
    let found = validate_fhir_vs_as_written(client, cs_url, pattern, code, system).await?;
    if found.is_some() || system.is_some_and(|sys| sys != cs_url) {
        return Ok(found);
    }
    // Not a member as written. In a code system that is not case sensitive
    // the code, and the root of `isa/<root>`, may be stored in another case
    // (#4130).
    let Some(system_id) = resolve_system_id_pg(client, cs_url).await? else {
        return Ok(None);
    };
    let any_case =
        super::code_case::is_case_insensitive(client, Some(case_flags), &system_id).await;
    let stored_code = super::code_case::spelling_of(client, &system_id, code, any_case)
        .await?
        .filter(|stored| stored != code);
    let stored_pattern =
        implicit_vs_in_stored_spelling(client, case_flags, &system_id, cs_url, pattern)
            .await?
            .map(|(_, pattern)| pattern);
    if stored_code.is_none() && stored_pattern.is_none() {
        return Ok(None);
    }
    validate_fhir_vs_as_written(
        client,
        cs_url,
        stored_pattern.as_ref().unwrap_or(pattern),
        stored_code.as_deref().unwrap_or(code),
        system,
    )
    .await
}

/// `<cs>?fhir_vs=isa/<code>` with the code as the code system stores it,
/// when that is another spelling than the pattern's: the URL and the
/// pattern. `None` for every other pattern, and without a statement for a
/// code system known to be case sensitive.
async fn implicit_vs_in_stored_spelling(
    client: &tokio_postgres::Client,
    case_flags: &super::code_case::CaseFlags,
    system_id: &str,
    cs_url: &str,
    pattern: &FhirVsPattern,
) -> Result<Option<(String, FhirVsPattern)>, HtsError> {
    let FhirVsPattern::IsA(root) = pattern else {
        return Ok(None);
    };
    if !crate::backends::code_case::can_differ_by_case(root) {
        return Ok(None);
    }
    let any_case = super::code_case::is_case_insensitive(client, Some(case_flags), system_id).await;
    Ok(
        super::code_case::spelling_of(client, system_id, root, any_case)
            .await?
            .filter(|stored| stored != root)
            .map(|stored| {
                (
                    format!("{cs_url}?fhir_vs=isa/{stored}"),
                    FhirVsPattern::IsA(stored),
                )
            }),
    )
}

/// [`validate_fhir_vs`] for the code and the pattern as written.
async fn validate_fhir_vs_as_written(
    client: &tokio_postgres::Client,
    cs_url: &str,
    pattern: &FhirVsPattern,
    code: &str,
    system: Option<&str>,
) -> Result<Option<ExpansionContains>, HtsError> {
    if let Some(sys) = system {
        if sys != cs_url {
            return Ok(None);
        }
    }

    let system_id = match resolve_system_id_pg(client, cs_url).await? {
        Some(id) => id,
        None => {
            return Err(HtsError::NotFound(format!(
                "CodeSystem not found: {cs_url}"
            )));
        }
    };

    match pattern {
        FhirVsPattern::AllConcepts => {
            let row = client
                .query_opt(
                    "SELECT code, display FROM concepts \
                     WHERE system_id = $1 AND code = $2",
                    &[&system_id, &code],
                )
                .await
                .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

            Ok(row.map(|r| ExpansionContains {
                system: cs_url.to_owned(),
                version: None,
                code: r.get::<_, String>(0),
                display: r.get::<_, Option<String>>(1),
                is_abstract: None,
                inactive: None,
                designations: vec![],
                properties: vec![],
                extensions: vec![],
                contains: vec![],
            }))
        }
        FhirVsPattern::IsA(root_code) => {
            // A single primary key lookup decides membership.
            let member = query_closure(
                client,
                Walk::Descendants,
                "SELECT c.code, c.display
                   FROM concept_closure cc
                   JOIN concepts c ON c.system_id = $1 AND c.code = cc.descendant_code
                  WHERE cc.system_id = $1 AND cc.ancestor_code = $2
                    AND cc.descendant_code = $3",
                &[&system_id, root_code, &code],
            )
            .await?;
            let Some((code, display)) = member.into_iter().next() else {
                return Ok(None);
            };

            Ok(Some(ExpansionContains {
                system: cs_url.to_owned(),
                version: None,
                code,
                display,
                is_abstract: None,
                inactive: None,
                designations: vec![],
                properties: vec![],
                extensions: vec![],
                contains: vec![],
            }))
        }
    }
}

// ── CodeSystem / ValueSet metadata helpers ─────────────────────────────────────

/// Highest stored ValueSet version for a URL, used to format `url|version`
/// in IG-spec not-found messages.
async fn lookup_value_set_version(client: &tokio_postgres::Client, url: &str) -> Option<String> {
    let sql = format!(
        "SELECT version FROM value_sets WHERE url = $1 ORDER BY {} LIMIT 1",
        crate::backends::vs_precedence_order_by("value_sets")
    );
    client
        .query_opt(&sql, &[&url])
        .await
        .ok()
        .flatten()
        .and_then(|r| r.get::<_, Option<String>>(0))
}

/// Highest stored CodeSystem version for a URL.
/// Look up the display for a code in a CodeSystem, optionally pinned to a
/// specific version. When `version` is None, falls back to the highest
/// stored version. Returns None when the code isn't present in any version
/// of the system.
async fn pg_lookup_cs_display(
    client: &tokio_postgres::Client,
    system_url: &str,
    version: Option<&str>,
    code: &str,
) -> Option<String> {
    if let Some(found) = pg_lookup_cs_display_as_written(client, system_url, version, code).await {
        return found;
    }
    // Not there as written: under its stored spelling, when the code system
    // is not case sensitive.
    let stored = match version {
        Some(v) => super::code_case::stored_spelling_at_version(client, system_url, v, code).await,
        None => super::code_case::stored_spelling_in_url(client, system_url, code).await,
    }?;
    pg_lookup_cs_display_as_written(client, system_url, version, &stored)
        .await
        .flatten()
}

/// The display of `code` as written: `None` when the code is not there,
/// `Some(None)` when it is and has no display.
async fn pg_lookup_cs_display_as_written(
    client: &tokio_postgres::Client,
    system_url: &str,
    version: Option<&str>,
    code: &str,
) -> Option<Option<String>> {
    let row = match version {
        Some(v) => client
            .query_opt(
                "SELECT c.display FROM concepts c
                   JOIN code_systems s ON s.id = c.system_id
                  WHERE s.url = $1 AND s.version = $2 AND c.code = $3",
                &[&system_url, &v, &code],
            )
            .await
            .ok()
            .flatten(),
        None => client
            .query_opt(
                &format!(
                    "SELECT c.display FROM concepts c \
                     JOIN code_systems s ON s.id = c.system_id \
                     WHERE s.url = $1 AND c.code = $2 \
                     ORDER BY {} LIMIT 1",
                    crate::backends::cs_precedence_order_by("s")
                ),
                &[&system_url, &code],
            )
            .await
            .ok()
            .flatten(),
    }?;
    Some(row.get::<_, Option<String>>(0))
}

pub(super) async fn cs_version_for_msg(
    client: &tokio_postgres::Client,
    system_url: &str,
) -> Option<String> {
    let sql = format!(
        "SELECT version FROM code_systems WHERE url = $1 ORDER BY {} LIMIT 1",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    client
        .query_opt(&sql, &[&system_url])
        .await
        .ok()
        .flatten()
        .and_then(|r| r.get::<_, Option<String>>(0))
}

/// Look up the `content` column for a stored CodeSystem URL. `Some("fragment")`
/// drives the `UNKNOWN_CODE_IN_FRAGMENT` warning shape in
/// `finish_validate_code_response`.
pub(super) async fn cs_content_for_url(
    client: &tokio_postgres::Client,
    system_url: &str,
) -> Option<String> {
    let sql = format!(
        "SELECT content FROM code_systems WHERE url = $1 ORDER BY {} LIMIT 1",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    client
        .query_opt(&sql, &[&system_url])
        .await
        .ok()
        .flatten()
        .and_then(|r| r.get::<_, Option<String>>(0))
}

/// Whether codes that differ only by case are one code in the code system
/// `system_url`, as the server resolves that URL: its `caseSensitive` is
/// `false` or absent (see [`crate::backends::code_case`]). `false` for a URL
/// that is not stored.
pub(super) async fn cs_is_case_insensitive(
    client: &tokio_postgres::Client,
    system_url: &str,
) -> bool {
    let sql = format!(
        "SELECT id FROM code_systems WHERE url = $1 ORDER BY {} LIMIT 1",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    match client.query_opt(&sql, &[&system_url]).await {
        Ok(Some(row)) => {
            let id: String = row.get(0);
            super::code_case::is_case_insensitive(client, None, &id).await
        }
        _ => false,
    }
}

/// `true` when the code exists in the named CodeSystem (any version).
///
/// A code system that is not case sensitive has the code in whatever case it
/// is written; that is only looked at when the code is not there as written.
async fn is_code_in_cs(client: &tokio_postgres::Client, system_url: &str, code: &str) -> bool {
    client
        .query_one(
            "SELECT EXISTS(
                 SELECT 1 FROM concepts c
                 JOIN code_systems s ON s.id = c.system_id
                 WHERE s.url = $1 AND c.code = $2
             )",
            &[&system_url, &code],
        )
        .await
        .map(|r| r.get::<_, bool>(0))
        .unwrap_or(false)
        || super::code_case::stored_spelling_in_url(client, system_url, code)
            .await
            .is_some()
}

/// [`is_concept_inactive`] for a code as a request writes it: in a code
/// system that is not case sensitive, the concept is looked for under its
/// stored spelling when it is not there as written.
async fn is_concept_inactive_any_case(
    client: &tokio_postgres::Client,
    system_url: &str,
    code: &str,
) -> bool {
    if is_concept_inactive(client, system_url, code).await {
        return true;
    }
    match super::code_case::stored_spelling_in_url(client, system_url, code).await {
        Some(stored) if stored != code => is_concept_inactive(client, system_url, &stored).await,
        _ => false,
    }
}

/// Like [`is_code_in_cs`] but scoped to a specific stored CS version.
async fn is_code_in_cs_at_version(
    client: &tokio_postgres::Client,
    system_url: &str,
    version: &str,
    code: &str,
) -> bool {
    client
        .query_one(
            "SELECT EXISTS(
                 SELECT 1 FROM concepts c
                 JOIN code_systems s ON s.id = c.system_id
                 WHERE s.url = $1 AND s.version = $2 AND c.code = $3
             )",
            &[&system_url, &version, &code],
        )
        .await
        .map(|r| r.get::<_, bool>(0))
        .unwrap_or(false)
        || super::code_case::stored_spelling_at_version(client, system_url, version, code)
            .await
            .is_some()
}

/// Returns true when the (system_url, version) pair is stored as a CS row.
async fn cs_version_exists(
    client: &tokio_postgres::Client,
    system_url: &str,
    version: &str,
) -> bool {
    client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM code_systems WHERE url = $1 AND version = $2)",
            &[&system_url, &version],
        )
        .await
        .map(|r| r.get::<_, bool>(0))
        .unwrap_or(false)
}

/// Returns the local property codes that map to the FHIR-canonical
/// `<canonical>` URI for the given CodeSystem URL: any locally-renamed aliases
/// declared on the CodeSystem `property[]` array (e.g. `not-selectable` aliased
/// to `notSelectable` via `uri: http://hl7.org/fhir/concept-properties#notSelectable`),
/// and `<canonical>` itself unless the CodeSystem declares that code with the
/// uri of another property (the rule is
/// [`crate::backends::known_properties::local_property_codes`], shared with
/// SQLite).
pub(super) async fn cs_property_local_codes(
    client: &tokio_postgres::Client,
    system_url: &str,
    canonical: &str,
) -> Vec<String> {
    let sql = format!(
        "SELECT resource_json -> 'property' FROM code_systems WHERE url = $1 ORDER BY {} LIMIT 1",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    let declared: Option<serde_json::Value> = match client.query_opt(&sql, &[&system_url]).await {
        Ok(Some(row)) => row.get::<_, Option<serde_json::Value>>(0),
        _ => None,
    };
    crate::backends::known_properties::local_property_codes(declared.as_ref(), canonical)
}

/// `true` when the concept is flagged inactive in the underlying CodeSystem.
///
/// Honours both the canonical `status` property (value in {retired, inactive})
/// AND the FHIR `inactive` boolean property, including locally-renamed
/// aliases resolved via [`cs_property_local_codes`]. `deprecated` codes are
/// intentionally excluded: per the FHIR concept-properties IG, deprecated
/// codes are discouraged but still active (the `deprecated/` test group
/// relies on this — deprecated codes survive `activeOnly=true` filtering).
pub(super) async fn is_concept_inactive(
    client: &tokio_postgres::Client,
    system_url: &str,
    code: &str,
) -> bool {
    let inactive_codes = cs_property_local_codes(client, system_url, "inactive").await;
    client
        .query_one(
            "SELECT EXISTS(
                 SELECT 1 FROM concept_properties cp
                 JOIN concepts c ON c.id = cp.concept_id
                 JOIN code_systems s ON s.id = c.system_id
                 WHERE s.url = $1 AND c.code = $2
                   AND (
                       (cp.property = 'status' AND cp.value IN ('retired', 'inactive'))
                    OR (cp.property = ANY($3::text[]) AND cp.value = 'true')
                   )
             )",
            &[&system_url, &code, &inactive_codes],
        )
        .await
        .map(|r| r.get::<_, bool>(0))
        .unwrap_or(false)
}

/// `true` when the concept is flagged abstract (`notSelectable`) in the
/// underlying CodeSystem. Resolves locally-renamed aliases via
/// [`cs_property_local_codes`] (e.g. `not-selectable` with a hyphen, as
/// several tx-ecosystem fixtures use).
pub(super) async fn is_concept_abstract(
    client: &tokio_postgres::Client,
    system_url: &str,
    code: &str,
) -> bool {
    let abstract_codes = cs_property_local_codes(client, system_url, "notSelectable").await;
    client
        .query_one(
            "SELECT EXISTS(
                 SELECT 1 FROM concept_properties cp
                 JOIN concepts c ON c.id = cp.concept_id
                 JOIN code_systems s ON s.id = c.system_id
                 WHERE s.url = $1 AND c.code = $2
                   AND cp.property = ANY($3::text[])
                   AND cp.value = 'true'
             )",
            &[&system_url, &code, &abstract_codes],
        )
        .await
        .map(|r| r.get::<_, bool>(0))
        .unwrap_or(false)
}

// ── Version-mismatch detection ────────────────────────────────────────────────
//
// Ported from `crates/hts/src/backends/sqlite/value_set.rs` lines 6362–6896.
// The two entry points are [`detect_cs_version_mismatch`] (caller pinned a
// version) and [`detect_vs_pin_unknown`] (caller did not pin a version but the
// VS compose did). IG fixtures match the message text byte-for-byte, so the
// strings and message_ids here must stay aligned with the SQLite source.

/// Inline `code_systems` existence check. The trait method
/// `code_system_exists` takes `&self` and a `TenantContext`, which we don't
/// have at the helper boundary — this just runs the same EXISTS query.
async fn code_system_exists_inline(client: &tokio_postgres::Client, url: &str) -> bool {
    client
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM code_systems WHERE url = $1)",
            &[&url],
        )
        .await
        .map(|r| r.get::<_, bool>(0))
        .unwrap_or(false)
}

/// Returns all non-null stored versions for a CS URL, sorted ascending for
/// display in "Valid versions: X or Y" messages.
async fn cs_all_stored_versions(client: &tokio_postgres::Client, system_url: &str) -> Vec<String> {
    let rows = match client
        .query(
            "SELECT version FROM code_systems \
             WHERE url = $1 AND version IS NOT NULL \
             ORDER BY COALESCE(version, '') ASC",
            &[&system_url],
        )
        .await
    {
        Ok(r) => r,
        Err(_) => return vec![],
    };
    rows.into_iter()
        .filter_map(|r| r.get::<_, Option<String>>(0))
        .collect()
}

/// Format a list of versions as "X", "X or Y", or "X, Y or Z".
fn format_valid_versions_msg(versions: &[String]) -> String {
    match versions {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} or {second}"),
        _ => {
            let (last, rest) = versions.split_last().unwrap();
            format!("{} or {}", rest.join(", "), last)
        }
    }
}

/// Return `Some(pin)` where `pin` is the version string (or `None` for a
/// versionless include) when `system_url` appears in `compose.include[]`.
/// Returns `None` when the system is not found in any include.
fn vs_pinned_include_version(compose_json: &str, system_url: &str) -> Option<Option<String>> {
    let compose: serde_json::Value = serde_json::from_str(compose_json).ok()?;
    let includes = compose.get("include")?.as_array()?;
    for inc in includes {
        if inc.get("system").and_then(|v| v.as_str()) == Some(system_url) {
            let ver = inc
                .get("version")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            return Some(ver);
        }
    }
    None
}

/// `true` when a `compose.include[]` of `system_url` pins exactly `version`.
fn include_pins_version(compose_json: Option<&str>, system_url: &str, version: &str) -> bool {
    compose_json
        .and_then(|compose| vs_all_pinned_include_versions(compose, system_url))
        .is_some_and(|pins| pins.iter().any(|pin| pin.as_deref() == Some(version)))
}

/// Returns *all* `compose.include[].version` entries that target `system_url`.
/// Used to detect the "overload" pattern where one VS includes multiple
/// versions of the same CodeSystem — in that case a request whose version
/// matches *any* included pin is acceptable, not just the first one.
///
/// Returns `Some(vec)` with one entry per matching include (`Some(version)` for
/// pinned includes, `None` for versionless includes). Returns `None` when no
/// include targets the given system at all.
fn vs_all_pinned_include_versions(
    compose_json: &str,
    system_url: &str,
) -> Option<Vec<Option<String>>> {
    let compose: serde_json::Value = serde_json::from_str(compose_json).ok()?;
    let includes = compose.get("include")?.as_array()?;
    let mut hits: Vec<Option<String>> = Vec::new();
    for inc in includes {
        if inc.get("system").and_then(|v| v.as_str()) == Some(system_url) {
            let ver = inc
                .get("version")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            hits.push(ver);
        }
    }
    if hits.is_empty() { None } else { Some(hits) }
}

/// Resolve a version string against a set of `(id, version)` candidate pairs.
/// Returns the matched full version string, or `None` when no candidate matches.
///
/// Rules:
/// - Explicit `.x` wildcards or bare "x" → pattern matching.
/// - Dot-containing versions ("1.0", "1.0.0") → prefix/pattern matching so
///   "1.0" resolves to the best "1.0.x" stored version.
/// - Single-integer versions ("1", "2") with no dot → EXACT match only.
///   These are not resolved via prefix expansion because the IG test fixtures
///   treat bare "1" as a distinct unrecognised version (producing
///   UNKNOWN_CODESYSTEM_VERSION), not as an alias for "1.x.x".
fn resolve_ver_against_candidates(
    candidates: &[(String, Option<String>)],
    ver: &str,
) -> Option<String> {
    // SNOMED CT edition URIs, edition-only URIs and bare release dates.
    if let Some(chosen) = crate::snomed_edition::select(candidates, |(_, v)| v.as_deref(), ver) {
        return chosen.and_then(|(_, v)| v.clone());
    }
    if ver.contains(".x") || ver == "x" || ver.contains('.') {
        // Pattern/prefix matching: "1.0" → highest "1.0.x", "1.x" → highest "1.y.z".
        // Reuses the same matcher the compose-resolution helper above uses.
        compose_select_version(candidates, ver).and_then(|(_, v)| v)
    } else {
        // Single-segment or non-semver: EXACT match only
        candidates
            .iter()
            .find(|(_, v)| v.as_deref() == Some(ver))
            .and_then(|(_, v)| v.clone())
    }
}

/// Returns true if `version` satisfies the wildcard `pattern`.
/// "1.x" matches "1.0.0", "1.2.0", etc. "1.0.x" matches "1.0.0", "1.0.1".
/// "1.x.x" matches "1.0.0", "1.2.3", etc. (segment-wise: each "x" is any segment).
fn version_satisfies_wildcard(version: &str, pattern: &str) -> bool {
    if pattern == "x" {
        return true;
    }
    // Segment-wise comparison: each pattern segment of "x" matches any version segment.
    // A trailing "x" segment also matches "any number of remaining segments" (greedy).
    let pat_segs: Vec<&str> = pattern.split('.').collect();
    let ver_segs: Vec<&str> = version.split('.').collect();

    // If the pattern ends in "x", it can absorb extra version segments.
    // Otherwise segment counts must match exactly.
    let ends_with_x = pat_segs.last().is_some_and(|s| *s == "x");
    if !ends_with_x && pat_segs.len() != ver_segs.len() {
        return false;
    }
    if ends_with_x && ver_segs.len() < pat_segs.len() - 1 {
        return false;
    }

    for (i, ps) in pat_segs.iter().enumerate() {
        if *ps == "x" {
            // matches any version segment (or "absorbs" trailing if last)
            continue;
        }
        match ver_segs.get(i) {
            Some(vs) if vs == ps => {}
            _ => return false,
        }
    }
    true
}

/// Check whether `req_ver` (caller-supplied CS version) conflicts with what is
/// stored in the DB or pinned in the VS compose.
///
/// Returns `Some((issues, caused_by, echo_version))` when a mismatch is detected:
/// - issues: validation issues to report
/// - caused_by: `Some(url|ver)` canonical for the `x-caused-by-unknown-system`
///   parameter (only when the requested version is missing from the DB).
/// - echo_version: the CS version to echo in the response `version` parameter.
///
/// Returns `None` when there is no mismatch (caller should proceed normally).
pub(super) async fn detect_cs_version_mismatch(
    client: &tokio_postgres::Client,
    system_url: &str,
    req_ver: &str,
    compose_json: Option<&str>,
    vs_version: Option<&str>,
    version_loc: &str,
    system_loc: &str,
) -> Option<(
    Vec<crate::types::ValidationIssue>,
    Option<String>,
    Option<String>,
)> {
    // Candidate (id, version) list in precedence order, so the first entry is the
    // row the server would RESOLVE — not merely the highest version string. The
    // reported version must name the row validation actually ran against.
    let sql = format!(
        "SELECT id, version FROM code_systems WHERE url = $1 ORDER BY {}",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    let rows = client.query(&sql, &[&system_url]).await.ok()?;
    let candidates: Vec<(String, Option<String>)> = rows
        .into_iter()
        .map(|r| (r.get::<_, String>(0), r.get::<_, Option<String>>(1)))
        .collect();

    if candidates.is_empty() {
        return None; // CS not in DB — handled by the not-found path elsewhere
    }

    // Resolve req_ver (handles short-forms like "1.0" → "1.0.0")
    let resolved_req = resolve_ver_against_candidates(&candidates, req_ver);

    // Parse compose to find include pin for this system. A VS may pin the
    // same system to multiple versions (the "overload" pattern). When the
    // requested version matches *any* of those pins, there is no mismatch.
    let all_include_pins: Option<Vec<Option<String>>> =
        compose_json.and_then(|cj| vs_all_pinned_include_versions(cj, system_url));
    let include_pin: Option<Option<String>> =
        compose_json.and_then(|cj| vs_pinned_include_version(cj, system_url));

    // Highest stored version (for use in warning text when req_ver is missing)
    let actual_ver: Option<String> = candidates.iter().find_map(|(_, v)| v.clone());

    if resolved_req.is_none() {
        // req_ver does not match any stored CS version → UNKNOWN_CODESYSTEM_VERSION
        let all_versions = cs_all_stored_versions(client, system_url).await;
        let valid_str = format_valid_versions_msg(&all_versions);
        let error_text = format!(
            "A definition for CodeSystem '{system_url}' version '{req_ver}' could not be found, \
             so the code cannot be validated. Valid versions: {valid_str}"
        );

        // Optionally supplement with a VALUESET_VALUE_MISMATCH when a VS include
        // provides context about which version was expected.
        // - VS pins a specific (known) version that differs → VALUESET_VALUE_MISMATCH (error)
        // - VS is versionless (effective = latest) and latest differs → VALUESET_VALUE_MISMATCH_DEFAULT (warning)
        // - No VS context → no supplement
        let extra: Option<(String, &str, &str)> = match include_pin.as_ref() {
            Some(Some(inc_ver)) => Some((
                format!(
                    "The code system '{system_url}' version '{inc_ver}' in the ValueSet include \
                     is different to the one in the value ('{req_ver}')"
                ),
                "VALUESET_VALUE_MISMATCH",
                "error",
            )),
            Some(None) => {
                let latest = actual_ver.as_deref().unwrap_or(req_ver);
                Some((
                    format!(
                        "The code system '{system_url}' version '{latest}' for the versionless \
                         include in the ValueSet include is different to the one in the value ('{req_ver}')"
                    ),
                    "VALUESET_VALUE_MISMATCH_DEFAULT",
                    "warning",
                ))
            }
            // No VS context — just UNKNOWN_CODESYSTEM_VERSION, no mismatch supplement.
            None => None,
        };

        // Echo version: use the VS-pinned resolved version when available,
        // otherwise use the highest stored version.
        let echo_version: Option<String> = match include_pin.as_ref() {
            Some(Some(inc_ver)) => {
                resolve_ver_against_candidates(&candidates, inc_ver).or_else(|| actual_ver.clone())
            }
            _ => actual_ver.clone(),
        };

        let unknown_issue = crate::types::ValidationIssue {
            severity: "error".into(),
            fhir_code: "not-found".into(),
            tx_code: "not-found".into(),
            text: error_text,
            expression: Some(system_loc.into()),
            location: Some(system_loc.into()),
            message_id: Some("UNKNOWN_CODESYSTEM_VERSION".into()),
        };
        // Order: VALUESET_VALUE_MISMATCH (error) before UNKNOWN when present as error;
        //        UNKNOWN before VALUESET_VALUE_MISMATCH_DEFAULT (warning).
        let issues = match extra {
            Some((mismatch_text, mismatch_id, "error")) => {
                vec![
                    crate::types::ValidationIssue {
                        severity: "error".into(),
                        fhir_code: "invalid".into(),
                        tx_code: "vs-invalid".into(),
                        text: mismatch_text,
                        expression: Some(version_loc.into()),
                        location: Some(version_loc.into()),
                        message_id: Some(mismatch_id.into()),
                    },
                    unknown_issue,
                ]
            }
            Some((warn_text, warn_id, warn_sev)) => {
                vec![
                    unknown_issue,
                    crate::types::ValidationIssue {
                        severity: warn_sev.into(),
                        fhir_code: "invalid".into(),
                        tx_code: "vs-invalid".into(),
                        text: warn_text,
                        expression: Some(version_loc.into()),
                        location: Some(version_loc.into()),
                        message_id: Some(warn_id.into()),
                    },
                ]
            }
            None => vec![unknown_issue],
        };
        let caused_by = Some(format!("{system_url}|{req_ver}"));
        return Some((issues, caused_by, echo_version));
    }

    let req_full = resolved_req.as_deref().unwrap_or(req_ver);

    // "Overload" pattern: when the VS pins the same system to multiple
    // versions, accept the request if it matches *any* of those pins. Without
    // this short-circuit, the legacy single-pin code below picks the first
    // include and emits a spurious VALUESET_VALUE_MISMATCH for callers whose
    // version matches a later include.
    if let Some(pins) = all_include_pins.as_ref() {
        if pins.len() > 1 {
            let any_match = pins.iter().any(|p| match p {
                Some(v) if v.contains(".x") || v == "x" => version_satisfies_wildcard(req_full, v),
                Some(v) => resolve_ver_against_candidates(&candidates, v)
                    .map(|rv| rv == req_full)
                    .unwrap_or_else(|| v == req_full),
                // Versionless include: the effective version is the latest
                // stored, which we'll have already accepted as `req_full`
                // when it matches; otherwise flag below.
                None => actual_ver.as_deref() == Some(req_full),
            });
            if any_match {
                return None;
            }
        }
    }

    // req_ver exists in the CS. Check if the VS include pins a conflicting version.
    match include_pin {
        Some(Some(ref inc_ver)) => {
            // When inc_ver is a wildcard pattern (e.g. "1.x"), check whether
            // req_full satisfies it. If so, no mismatch — "1.0.0" matches "1.x".
            if inc_ver.contains(".x") || inc_ver.as_str() == "x" {
                if version_satisfies_wildcard(req_full, inc_ver.as_str()) {
                    return None;
                }
            }

            let resolved_inc = resolve_ver_against_candidates(&candidates, inc_ver);
            let inc_full = resolved_inc.as_deref().unwrap_or(inc_ver.as_str());
            if inc_full != req_full {
                let mismatch_text = format!(
                    "The code system '{system_url}' version '{inc_full}' in the ValueSet include \
                     is different to the one in the value ('{req_full}')"
                );
                // When the VS pin itself doesn't exist in the DB, add UNKNOWN for
                // the pin version (e.g. VS include has version "1" but only "1.0.0"
                // and "1.2.0" are stored).
                if resolved_inc.is_none() {
                    let all_versions = cs_all_stored_versions(client, system_url).await;
                    let valid_str = format_valid_versions_msg(&all_versions);
                    let unknown_text = format!(
                        "A definition for CodeSystem '{system_url}' version '{inc_ver}' could not \
                         be found, so the code cannot be validated. Valid versions: {valid_str}"
                    );
                    let issues = vec![
                        crate::types::ValidationIssue {
                            severity: "error".into(),
                            fhir_code: "invalid".into(),
                            tx_code: "vs-invalid".into(),
                            text: mismatch_text,
                            expression: Some(version_loc.into()),
                            location: Some(version_loc.into()),
                            message_id: Some("VALUESET_VALUE_MISMATCH".into()),
                        },
                        crate::types::ValidationIssue {
                            severity: "error".into(),
                            fhir_code: "not-found".into(),
                            tx_code: "not-found".into(),
                            text: unknown_text,
                            expression: Some(system_loc.into()),
                            location: Some(system_loc.into()),
                            message_id: Some("UNKNOWN_CODESYSTEM_VERSION".into()),
                        },
                    ];
                    let caused_by = Some(format!("{system_url}|{inc_ver}"));
                    // Echo req_full (the code's existing version) when pin doesn't exist.
                    return Some((issues, caused_by, Some(req_full.to_string())));
                }
                // Both versions exist but differ → VALUESET_VALUE_MISMATCH only.
                let issues = vec![crate::types::ValidationIssue {
                    severity: "error".into(),
                    fhir_code: "invalid".into(),
                    tx_code: "vs-invalid".into(),
                    text: mismatch_text,
                    expression: Some(version_loc.into()),
                    location: Some(version_loc.into()),
                    message_id: Some("VALUESET_VALUE_MISMATCH".into()),
                }];
                // Echo inc_full (the VS-pinned version), not the requested version.
                return Some((issues, None, Some(inc_full.to_string())));
            }
        }
        Some(None) => {
            // Versionless VS include: the effective CS version is the latest stored.
            // When the caller requested a different (but existing) version, emit
            // VALUESET_VALUE_MISMATCH (error) — same form as a pinned-version conflict.
            //
            // Exception: when the VS itself carries a wildcard version (e.g. "1.x")
            // and req_full satisfies it (e.g. "1.0.0" satisfies "1.x"), no mismatch.
            if let Some(vs_ver) = vs_version {
                if (vs_ver.contains(".x") || vs_ver == "x")
                    && version_satisfies_wildcard(req_full, vs_ver)
                {
                    return None;
                }
            }
            let latest = actual_ver.as_deref().unwrap_or(req_ver);
            if latest != req_full {
                let mismatch_text = format!(
                    "The code system '{system_url}' version '{latest}' in the ValueSet include \
                     is different to the one in the value ('{req_full}')"
                );
                let issues = vec![crate::types::ValidationIssue {
                    severity: "error".into(),
                    fhir_code: "invalid".into(),
                    tx_code: "vs-invalid".into(),
                    text: mismatch_text,
                    expression: Some(version_loc.into()),
                    location: Some(version_loc.into()),
                    message_id: Some("VALUESET_VALUE_MISMATCH".into()),
                }];
                // Echo the stored version (latest), not the requested version.
                return Some((issues, None, actual_ver.clone()));
            }
        }
        None => {} // No VS context — req_ver was found, no mismatch to report.
    }

    None // No mismatch detected
}

/// When the caller provides **no** version, check whether the value set
/// pins a version of `system_url` that nobody has loaded.
///
/// The clauses of a compose are a union, so a code another clause selects
/// (`found`) is in the value set whatever the unreadable clause would have
/// said, and there is nothing to report. Otherwise whether the code is in the
/// value set cannot be said: `UNKNOWN_CODESYSTEM_VERSION`, once for each
/// version and not once for each clause, with the first as
/// `x-caused-by-unknown-system`. A code the code system does not have at all
/// is reported too (`Unknown_Code_in_Version`).
///
/// `unknown_pins` are the `system|version` pairs the walk over the compose
/// met, imports included. When the walk did not run, the first clause of the
/// compose that names the system is checked instead.
///
/// Returns `None` when there is no issue. Mirrors the SQLite function of the
/// same name.
async fn detect_vs_pin_unknown(
    client: &tokio_postgres::Client,
    system_url: &str,
    code: &str,
    compose_json: Option<&str>,
    unknown_pins: &[String],
    found: bool,
    system_loc: &str,
) -> Option<(
    Vec<crate::types::ValidationIssue>,
    Option<String>,
    Option<String>,
)> {
    let mut versions: Vec<String> = unknown_pins
        .iter()
        .filter_map(|canonical| canonical.rsplit_once('|'))
        .filter(|(system, _)| *system == system_url)
        .map(|(_, version)| version.to_string())
        .collect();
    if versions.is_empty() {
        let inc_ver = compose_json
            .and_then(|cj| vs_pinned_include_version(cj, system_url))
            .and_then(|pin| pin)?; // only when the include has an explicit version
        versions.push(inc_ver);
    } else if found {
        return None;
    }

    // Build candidates for resolution
    let sql = format!(
        "SELECT id, version FROM code_systems WHERE url = $1 ORDER BY {}",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    let rows = client.query(&sql, &[&system_url]).await.ok()?;
    let candidates: Vec<(String, Option<String>)> = rows
        .into_iter()
        .map(|r| (r.get::<_, String>(0), r.get::<_, Option<String>>(1)))
        .collect();

    if candidates.is_empty() {
        return None;
    }

    // A pin that resolves to a stored version is no issue.
    versions.retain(|version| resolve_ver_against_candidates(&candidates, version).is_none());
    let first = versions.first()?.clone();

    let all_versions = cs_all_stored_versions(client, system_url).await;
    let valid_str = format_valid_versions_msg(&all_versions);
    let mut issues: Vec<crate::types::ValidationIssue> = versions
        .iter()
        .map(|version| crate::types::ValidationIssue {
            severity: "error".into(),
            fhir_code: "not-found".into(),
            tx_code: "not-found".into(),
            text: format!(
                "A definition for CodeSystem '{system_url}' version '{version}' could not be \
                 found, so the code cannot be validated. Valid versions: {valid_str}"
            ),
            expression: Some(system_loc.into()),
            location: Some(system_loc.into()),
            message_id: Some("UNKNOWN_CODESYSTEM_VERSION".into()),
        })
        .collect();
    // The version shown when the pin doesn't exist: the default one.
    let echo_version = candidates.iter().find_map(|(_, v)| v.clone());
    if !found && !is_code_in_cs(client, system_url, code).await {
        issues.insert(
            0,
            crate::backends::unknown_code_issue(
                system_url,
                code,
                echo_version.as_deref(),
                system_loc,
            ),
        );
    }
    let caused_by = Some(format!("{system_url}|{first}"));
    Some((issues, caused_by, echo_version))
}

// ── Response builder ──────────────────────────────────────────────────────────

// Keep all message-format inputs explicit so the IG-fixture text strings are
// composed in one place — mirrors the SQLite helper at
// `sqlite/value_set.rs:6977`. Pure function, no I/O.
//
// `is_inactive_in_underlying_cs` is set when the code is NOT in the expansion
// (`found.is_none()`) but IS present in the underlying CodeSystem with an
// inactive status. The IG fixtures (e.g. `inactive/validate-inactive-2a`)
// expect three additional issues in that case: a business-rule "...is valid
// but is not active" error, the not-in-vs error, and a code-comment "...has a
// status of inactive..." warning.
//
// `code_unknown_in_cs` is the union signal: true when the code is unknown
// either anywhere in the underlying CS or only at the requested version.
// `code_unknown_at_version_only` is true when the code DOES exist in the CS
// (just not at the caller's pinned version) — in that case the IG fixtures
// still echo `system` and `version` (without `display`).
#[allow(clippy::too_many_arguments)]
fn finish_validate_code_response(
    found: Option<ExpansionContains>,
    code: &str,
    url: &str,
    expected_display: Option<&str>,
    system_for_msg: Option<&str>,
    is_abstract: bool,
    is_inactive: bool,
    vs_version: Option<&str>,
    is_inactive_in_underlying_cs: bool,
    code_unknown_in_cs: bool,
    code_unknown_at_version_only: bool,
    cs_version_for_msg: Option<&str>,
    req_version_hint: Option<&str>,
    lenient_display: bool,
    cs_is_fragment: bool,
    cs_display_lookup: Option<&str>,
    normalized_code: Option<&str>,
) -> Result<ValidateCodeResponse, HtsError> {
    let qualifier_version: Option<&str> = if found.is_none() {
        req_version_hint.filter(|v| !v.is_empty() && !v.contains(".x") && *v != "x")
    } else {
        None
    };
    let qualified = match (system_for_msg, qualifier_version) {
        (Some(s), Some(v)) => format!("{s}|{v}#{code}"),
        (Some(s), None) => format!("{s}#{code}"),
        (None, _) => code.to_string(),
    };
    let qualified_with_display = match (system_for_msg, expected_display, qualifier_version) {
        (Some(s), Some(d), Some(v)) => format!("{s}|{v}#{code} ('{d}')"),
        (Some(s), Some(d), None) => format!("{s}#{code} ('{d}')"),
        _ => qualified.clone(),
    };
    let url_with_version = match vs_version {
        Some(v) => format!("{url}|{v}"),
        None => url.to_string(),
    };
    let mut issues: Vec<crate::types::ValidationIssue> = Vec::new();
    match found {
        None => {
            // Fragment short-circuit: unknown code in a fragment CS becomes a
            // single warning (result=true) per IG `fragment/validation-*-bad-code`.
            if cs_is_fragment && code_unknown_in_cs {
                if let Some(sys) = system_for_msg {
                    let cs_text = match cs_version_for_msg {
                        Some(v) => format!(
                            "Unknown Code '{code}' in the CodeSystem '{sys}' version '{v}' - note that the code system is labeled as a fragment, so the code may be valid in some other fragment"
                        ),
                        None => format!(
                            "Unknown Code '{code}' in the CodeSystem '{sys}' - note that the code system is labeled as a fragment, so the code may be valid in some other fragment"
                        ),
                    };
                    return Ok(ValidateCodeResponse {
                        result: true,
                        message: None,
                        display: None,
                        system: Some(sys.to_string()),
                        cs_version: cs_version_for_msg.map(|s| s.to_string()),
                        inactive: None,
                        issues: vec![crate::types::ValidationIssue {
                            severity: "warning".into(),
                            fhir_code: "code-invalid".into(),
                            tx_code: "invalid-code".into(),
                            text: cs_text,
                            expression: Some("Coding.code".into()),
                            location: Some("Coding.code".into()),
                            message_id: Some("UNKNOWN_CODE_IN_FRAGMENT".into()),
                        }],
                        caused_by_unknown_system: None,
                        concept_status: None,
                        normalized_code: None,
                    });
                }
            }
            let not_in_vs_text = format!(
                "The provided code '{qualified_with_display}' was not found in the value set '{url_with_version}'"
            );
            // Code is valid in underlying CS but inactive, and the VS filtered
            // it out — emit the business-rule "valid but not active" error.
            if is_inactive_in_underlying_cs {
                issues.push(crate::types::ValidationIssue {
                    severity: "error".into(),
                    fhir_code: "business-rule".into(),
                    tx_code: "code-rule".into(),
                    text: format!("The concept '{code}' is valid but is not active"),
                    expression: Some("Coding.code".into()),
                    location: None,
                    message_id: Some("STATUS_CODE_WARNING_CODE".into()),
                });
            }
            issues.push(crate::types::ValidationIssue {
                severity: "error".into(),
                fhir_code: "code-invalid".into(),
                tx_code: "not-in-vs".into(),
                text: not_in_vs_text.clone(),
                expression: Some("Coding.code".into()),
                location: None,
                message_id: Some("None_of_the_provided_codes_are_in_the_value_set_one".into()),
            });
            // Companion issue when the code is not in the underlying CS at all
            // but the CS itself is loaded.
            if code_unknown_in_cs && cs_version_for_msg.is_some() {
                if let Some(sys) = system_for_msg {
                    let cs_text = match cs_version_for_msg {
                        Some(v) => {
                            format!("Unknown code '{code}' in the CodeSystem '{sys}' version '{v}'")
                        }
                        None => format!("Unknown code '{code}' in the CodeSystem '{sys}'"),
                    };
                    issues.push(crate::types::ValidationIssue {
                        severity: "error".into(),
                        fhir_code: "code-invalid".into(),
                        tx_code: "invalid-code".into(),
                        text: cs_text,
                        expression: Some("Coding.code".into()),
                        location: None,
                        message_id: Some("Unknown_Code_in_Version".into()),
                    });
                }
            }
            if is_inactive_in_underlying_cs {
                issues.push(crate::types::ValidationIssue {
                    severity: "warning".into(),
                    fhir_code: "business-rule".into(),
                    tx_code: "code-comment".into(),
                    text: format!(
                        "The concept '{code}' has a status of inactive and its use should be reviewed"
                    ),
                    expression: Some("Coding".into()),
                    location: Some("Coding".into()),
                    message_id: Some("INACTIVE_CONCEPT_FOUND".into()),
                });
            }
            let mut texts: Vec<&str> = issues.iter().map(|i| i.text.as_str()).collect();
            texts.sort();
            let message = texts.join("; ");
            let (echo_display, echo_system) = if !code_unknown_in_cs {
                let disp = expected_display
                    .map(str::to_string)
                    .or_else(|| cs_display_lookup.map(str::to_string));
                (disp, system_for_msg.map(str::to_string))
            } else if code_unknown_at_version_only {
                (None, system_for_msg.map(str::to_string))
            } else {
                (None, None)
            };
            Ok(ValidateCodeResponse {
                result: false,
                message: Some(message),
                display: echo_display,
                system: echo_system,
                cs_version: if !code_unknown_in_cs || code_unknown_at_version_only {
                    cs_version_for_msg.map(|s| s.to_string())
                } else {
                    None
                },
                inactive: if is_inactive_in_underlying_cs {
                    Some(true)
                } else {
                    None
                },
                issues,
                caused_by_unknown_system: None,
                concept_status: None,
                normalized_code: None,
            })
        }
        Some(concept) => {
            // Abstract / notSelectable concepts: reject with the IG wording.
            if is_abstract {
                let abstract_text =
                    format!("Code '{qualified}' is abstract, and not allowed in this context");
                let not_in_vs_text = format!(
                    "The provided code '{qualified}' was not found in the value set '{url_with_version}'"
                );
                issues.push(crate::types::ValidationIssue {
                    severity: "error".into(),
                    fhir_code: "business-rule".into(),
                    tx_code: "code-rule".into(),
                    text: abstract_text.clone(),
                    expression: Some("Coding.code".into()),
                    location: None,
                    message_id: Some("ABSTRACT_CODE_NOT_ALLOWED".into()),
                });
                issues.push(crate::types::ValidationIssue {
                    severity: "error".into(),
                    fhir_code: "code-invalid".into(),
                    tx_code: "not-in-vs".into(),
                    text: not_in_vs_text,
                    expression: Some("Coding.code".into()),
                    location: None,
                    message_id: Some("None_of_the_provided_codes_are_in_the_value_set_one".into()),
                });
                return Ok(ValidateCodeResponse {
                    result: false,
                    message: Some(abstract_text),
                    display: concept.display,
                    system: None,
                    cs_version: concept
                        .version
                        .or_else(|| cs_version_for_msg.map(|s| s.to_string())),
                    inactive: None,
                    issues,
                    caused_by_unknown_system: None,
                    concept_status: None,
                    normalized_code: None,
                });
            }
            if is_inactive {
                issues.push(crate::types::ValidationIssue {
                    severity: "warning".into(),
                    fhir_code: "business-rule".into(),
                    tx_code: "code-comment".into(),
                    text: format!(
                        "The concept '{code}' has a status of inactive and its use should be reviewed"
                    ),
                    expression: Some("Coding".into()),
                    location: Some("Coding".into()),
                    message_id: Some("INACTIVE_CONCEPT_FOUND".into()),
                });
            }
            // Case-insensitive normalisation note (IG `case/case-coding-insensitive-*`).
            if let Some(canonical) = normalized_code {
                // The version the answer names for the code system: the one
                // asked for, else the one the concept was found in.
                let version_validated = req_version_hint
                    .filter(|v| !v.is_empty() && !v.contains(".x") && *v != "x")
                    .or(concept.version.as_deref())
                    .or(cs_version_for_msg);
                let cs_qualifier: String = match (system_for_msg, version_validated) {
                    (Some(s), Some(v)) => format!("{s}|{v}"),
                    (Some(s), None) => s.to_string(),
                    _ => String::new(),
                };
                let text = format!(
                    "The code '{code}' differs from the correct code '{canonical}' by case. Although the code system '{cs_qualifier}' is case insensitive, implementers are strongly encouraged to use the correct case anyway"
                );
                issues.push(crate::types::ValidationIssue {
                    severity: "information".into(),
                    fhir_code: "business-rule".into(),
                    tx_code: "code-rule".into(),
                    text,
                    expression: Some("Coding.code".into()),
                    location: Some("Coding.code".into()),
                    message_id: Some("CODE_CASE_DIFFERENCE".into()),
                });
            }
            let mut display_message: Option<String> = None;
            if let Some(expected) = expected_display {
                if let Some(actual) = concept.display.as_deref() {
                    if !actual.eq_ignore_ascii_case(expected) {
                        let qualified = match system_for_msg {
                            Some(s) => format!("{s}#{code}"),
                            None => code.to_string(),
                        };
                        let text = format!(
                            "Wrong Display Name '{expected}' for {qualified}. Valid display is '{actual}' (en) (for the language(s) '--')"
                        );
                        display_message = Some(text.clone());
                        issues.push(crate::types::ValidationIssue {
                            severity: if lenient_display { "warning" } else { "error" }.into(),
                            fhir_code: "invalid".into(),
                            tx_code: "invalid-display".into(),
                            text,
                            expression: Some("Coding.display".into()),
                            location: None,
                            message_id: Some(
                                "Display_Name_for__should_be_one_of__instead_of".into(),
                            ),
                        });
                    }
                }
            }
            let has_error = issues.iter().any(|i| i.severity == "error");
            let message = if !issues.is_empty() {
                let mut sorted: Vec<&str> = issues.iter().map(|i| i.text.as_str()).collect();
                sorted.sort();
                Some(sorted.join("; "))
            } else {
                display_message
            };
            let req_version_owned = req_version_hint
                .filter(|v| !v.is_empty() && !v.contains(".x") && *v != "x")
                .map(|s| s.to_string());
            let cs_version = req_version_owned
                .or_else(|| concept.version.clone())
                .or_else(|| cs_version_for_msg.map(|s| s.to_string()));
            Ok(ValidateCodeResponse {
                result: !has_error,
                message,
                display: concept.display,
                system: Some(concept.system),
                cs_version,
                inactive: if is_inactive { Some(true) } else { None },
                issues,
                caused_by_unknown_system: None,
                concept_status: None,
                normalized_code: normalized_code.map(|s| s.to_string()),
            })
        }
    }
}

// ── Inline-compose expansion cache helpers ───────────────────────────────────
//
// Mirrors backends/sqlite/value_set.rs:296+ (inline_compose_index). The cache
// stores the FULL unfiltered, unpaged code list for a canonicalised compose +
// version-pin set. Filter/count/offset are applied to the cached vec in Rust
// on each request, so repeated EX02/04/05/06/07/08 pool entries (which differ
// only in count/filter) reuse a single cold-miss expansion.

/// FNV-1a 64-bit hash. Matches `backends/sqlite/value_set.rs:fnv64`.
fn fnv64(data: &[u8]) -> u64 {
    const PRIME: u64 = 0x00000100000001B3;
    const OFFSET: u64 = 0xcbf29ce484222325;
    let mut h = OFFSET;
    for &b in data {
        h ^= b as u64;
        h = h.wrapping_mul(PRIME);
    }
    h
}

/// Canonicalise a `HashMap<String, String>` to a stable key suffix.
fn canon_map(m: &std::collections::HashMap<String, String>) -> String {
    if m.is_empty() {
        return String::new();
    }
    let mut entries: Vec<(&String, &String)> = m.iter().collect();
    entries.sort();
    entries
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Build a cache key for an inline-compose expansion. Folds the compose body
/// and every request input that changes which codes are emitted (version
/// pins, contained VSes). Filter, count, offset, hierarchical are NOT folded
/// in — they are post-cache slicing knobs.
fn build_inline_cache_key(
    compose_str: &str,
    force_system_versions: &std::collections::HashMap<String, String>,
    system_version_defaults: &std::collections::HashMap<String, String>,
    default_value_set_versions: &std::collections::HashMap<String, String>,
    contained: &[serde_json::Value],
) -> u64 {
    let contained_str = if contained.is_empty() {
        String::new()
    } else {
        serde_json::to_string(contained).unwrap_or_default()
    };
    let canonical = format!(
        "inline|{compose_str}|{}|{}|{}|{contained_str}",
        canon_map(force_system_versions),
        canon_map(system_version_defaults),
        canon_map(default_value_set_versions),
    );
    fnv64(canonical.as_bytes())
}

/// Build a cache key for a stored / `?fhir_vs` ValueSet expansion. Same idea
/// as [`build_inline_cache_key`] but keyed by canonical URL (+ optional
/// version pin) instead of an inline compose body.
fn build_url_cache_key(
    url: &str,
    value_set_version: Option<&str>,
    selected_value_set_id: Option<&str>,
    force_system_versions: &std::collections::HashMap<String, String>,
    system_version_defaults: &std::collections::HashMap<String, String>,
    default_value_set_versions: &std::collections::HashMap<String, String>,
) -> u64 {
    let canonical = format!(
        "url|{url}|{}|{}|{}|{}",
        value_set_version.unwrap_or(""),
        canon_map(force_system_versions),
        canon_map(system_version_defaults),
        canon_map(default_value_set_versions),
    );
    // Instance keys occupy a separate namespace from latest-version URL keys.
    let canonical = match selected_value_set_id {
        Some(id) => format!("instance:{id}:{canonical}"),
        None => canonical,
    };
    fnv64(canonical.as_bytes())
}

/// Build the synthetic compose value for a `?fhir_vs` implicit ValueSet
/// pattern. Factored out so the `OnceCell` cold-miss closure can build it
/// lazily (only the winning VU does the work).
fn build_implicit_compose_value(cs_url: &str, pattern: &FhirVsPattern) -> serde_json::Value {
    match pattern {
        FhirVsPattern::AllConcepts => serde_json::json!({
            "include": [{ "system": cs_url }]
        }),
        FhirVsPattern::IsA(code) => serde_json::json!({
            "include": [{
                "system": cs_url,
                "filter": [{
                    "property": "concept",
                    "op": "is-a",
                    "value": code,
                }],
            }]
        }),
    }
}

/// Cold-page fast path for purely extensional ValueSets.
///
/// When a `compose` only carries `include[].concept[]` lists (no `filter[]`,
/// no nested `valueSet[]` refs), the expansion is just a flat list of
/// (system, code, display) triples already present in the JSON. We parse the
/// compose body, apply optional `exclude[]` and the request `filter`, then
/// slice the requested page — all in memory, no DB I/O.
///
/// This is the EX04 hot path. VSAC ValueSets are extensional with ~5 000
/// codes plus embedded `display` per concept, and PG's `compute_expansion`
/// previously took 10-30 s to materialise the full list and a `populate_cache`
/// transaction on every cold-miss. The fast path is ~1 ms.
///
/// Mirrors `backends/sqlite/value_set.rs:compose_page_fast`. Returns `None`
/// (caller falls through to `compute_expansion`) when:
/// * any include has a non-empty `filter[]` (intensional — needs SQL filter),
/// * any include has a non-empty `valueSet[]` ref (needs recursive expand),
/// * any include has no `concept[]` (also intensional — implicit "all codes"),
/// * the compose JSON fails to parse.
///
/// `client` is used for the rare display fallback: when an extensional
/// `include[].concept` entry has no embedded `display` but the (system, code)
/// row exists in the local `concepts` table. VSAC URLs always embed display,
/// so the typical fast path makes zero DB calls.
async fn compose_page_fast_pg(
    client: &tokio_postgres::Client,
    case_flags: &super::code_case::CaseFlags,
    compose_json: Option<&str>,
    offset: usize,
    limit: usize,
    filter: Option<&str>,
) -> Result<Option<(Vec<ExpansionContains>, u32)>, HtsError> {
    let compose: serde_json::Value = match compose_json {
        Some(s) => match serde_json::from_str(s) {
            Ok(v) => v,
            Err(_) => return Ok(None),
        },
        None => return Ok(None),
    };

    // The page built here carries no code system version, so it cannot tell
    // two versions of one code apart. A compose that names more than one
    // version of a code system takes the general path, which keeps a code of
    // each version, so that a paged request lists what an unpaged one does.
    if compose_has_multi_version_pins(compose_json) {
        return Ok(None);
    }

    let includes = match compose["include"].as_array() {
        Some(a) if !a.is_empty() => a,
        _ => return Ok(None),
    };

    // Excludes are applied purely by (system, code) below, so anything that
    // is not an enumerated `concept[]` list (filter, valueSet, whole system)
    // needs the real expansion engine.
    if let Some(excl) = compose["exclude"].as_array() {
        for exc in excl {
            let has_concepts = exc["concept"].as_array().is_some_and(|c| !c.is_empty());
            let has_filter = exc["filter"].as_array().is_some_and(|f| !f.is_empty());
            let has_vs = exc["valueSet"].as_array().is_some_and(|v| !v.is_empty());
            if !has_concepts || has_filter || has_vs {
                return Ok(None);
            }
        }
    }

    // Bail on anything that needs a real expansion engine.
    for inc in includes {
        if inc["concept"].as_array().is_none() {
            return Ok(None);
        }
        if inc["filter"].as_array().is_some_and(|f| !f.is_empty()) {
            return Ok(None);
        }
        if inc["valueSet"].as_array().is_some_and(|v| !v.is_empty()) {
            return Ok(None);
        }
    }

    // The page is built from the codes as the compose writes them. For a
    // code system that is not case sensitive they may be written in another
    // case than it stores them: those are put in the stored spelling first
    // (#4130), with one statement for all the codes of a code system. What is
    // known about a code system is remembered, so that this costs a case
    // sensitive one nothing after the first request, and a compose whose
    // codes have no letters nothing at all.
    let mut spellings = crate::backends::code_case::ComposeSpellings::new();
    for system in crate::backends::code_case::compose_systems_with_codes(&compose) {
        if !super::code_case::url_is_case_insensitive(client, case_flags, &system.0).await {
            continue;
        }
        let Some(system_id) =
            resolve_compose_system_id(client, &system.0, system.1.as_deref()).await?
        else {
            continue;
        };
        let codes = crate::backends::code_case::compose_codes(&compose, &system);
        let map =
            super::code_case::system_spellings(client, case_flags, &system_id, &codes).await?;
        if !map.is_empty() {
            spellings.insert(system, map);
        }
    }
    let compose = if spellings.is_empty() {
        compose
    } else {
        let mut respelled = compose.clone();
        crate::backends::code_case::respell_compose(&mut respelled, &spellings);
        respelled
    };
    let includes = match compose["include"].as_array() {
        Some(a) => a,
        None => return Ok(None),
    };

    // Collect (system_url, code, embedded_display) triples in compose order.
    let mut all_triples: Vec<(String, String, Option<String>)> = Vec::new();
    let mut listed = HashSet::new();
    for inc in includes {
        let system_url = match inc["system"].as_str() {
            Some(s) if !s.is_empty() => s.to_owned(),
            _ => continue,
        };
        if let Some(concepts) = inc["concept"].as_array() {
            for c in concepts {
                if let Some(code) = c["code"].as_str() {
                    let version = inc["version"].as_str();
                    if !listed.insert((inc["system"].as_str(), version, code)) {
                        continue;
                    }
                    let display = c["display"].as_str().map(|s| s.to_owned());
                    all_triples.push((system_url.clone(), code.to_owned(), display));
                }
            }
        }
    }

    // A code listed by two includes is in the expansion once. (One version
    // per code system here: see the check above.)
    {
        let mut seen: HashSet<(String, String)> = HashSet::with_capacity(all_triples.len());
        all_triples.retain(|(sys, code, _)| seen.insert((sys.clone(), code.clone())));
    }

    // Apply exclusions (pure code-based, no DB).
    if let Some(excl) = compose["exclude"].as_array() {
        if !excl.is_empty() {
            let mut exclude_set: HashSet<(String, String)> = HashSet::new();
            for exc in excl {
                let sys = exc["system"].as_str().unwrap_or("").to_owned();
                if let Some(concepts) = exc["concept"].as_array() {
                    for c in concepts {
                        if let Some(code) = c["code"].as_str() {
                            exclude_set.insert((sys.clone(), code.to_owned()));
                        }
                    }
                }
            }
            all_triples
                .retain(|(sys, code, _)| !exclude_set.contains(&(sys.clone(), code.clone())));
        }
    }

    // Apply text filter against compose-embedded code and display — pure
    // in-memory, no DB required. Mirrors the SQLite path's behaviour for
    // VSAC ValueSets that the local DB doesn't carry every code for.
    if let Some(f) = filter {
        let lower = f.to_lowercase();
        all_triples.retain(|(_, code, display)| matches_text(code, display.as_deref(), &lower));
    }

    let total = all_triples.len() as u32;

    // Paginate.
    let page_triples: Vec<(String, String, Option<String>)> =
        all_triples.into_iter().skip(offset).take(limit).collect();

    if page_triples.is_empty() {
        return Ok(Some((vec![], total)));
    }

    // Build result. Use the compose-embedded display when present; only fall
    // back to a DB lookup when the compose entry omitted it (rare for VSAC).
    let mut result = Vec::with_capacity(page_triples.len());
    let mut system_id_cache: HashMap<String, Option<String>> = HashMap::new();

    for (system_url, code, embedded_display) in &page_triples {
        let display = if embedded_display.is_some() {
            embedded_display.clone()
        } else {
            let system_id = if let Some(sid) = system_id_cache.get(system_url) {
                sid.clone()
            } else {
                let sid = resolve_system_id_pg(client, system_url).await?;
                system_id_cache.insert(system_url.clone(), sid.clone());
                sid
            };
            if let Some(sid) = system_id {
                client
                    .query_opt(
                        "SELECT display FROM concepts WHERE system_id = $1 AND code = $2",
                        &[&sid, &code],
                    )
                    .await
                    .map_err(|e| HtsError::StorageError(error_chain(&e)))?
                    .and_then(|r| r.get::<_, Option<String>>(0))
            } else {
                None
            }
        };

        result.push(ExpansionContains {
            system: system_url.clone(),
            version: None,
            code: code.clone(),
            display,
            is_abstract: None,
            inactive: None,
            designations: vec![],
            properties: vec![],
            extensions: vec![],
            contains: vec![],
        });
    }

    Ok(Some((result, total)))
}

/// Fast-path cache read — looks up `key` under the HashMap's read lock and
/// returns the cached `Arc<Vec<…>>` only when the cell exists AND has been
/// fully initialized. Never creates a new cell. Used to skip pool
/// acquisition on warm hits.
///
/// **Why this matters:** the bench dispatches 50 VUs at vu=50 against a
/// 16-connection deadpool. Without this helper, `expand()` acquired a pool
/// connection at the top of the function regardless of whether the cache
/// would hit; 50 VUs would compete for 16 slots even when every request
/// was a sub-millisecond warm hit. The iter-4+5 PG log shows EX01 was at
/// 123 RPS even though the cache was fully populated — the bottleneck was
/// pool contention on warm-hit, not compute.
fn cache_get_initialized(
    cache: &super::ComposeExpansionCache,
    key: u64,
) -> Option<std::sync::Arc<Vec<ExpansionContains>>> {
    let g = cache.read().ok()?;
    g.touch(key)?.cell.get().cloned()
}

/// Fetch (or create) the `OnceCell` for `key`. At
/// [`super::PG_COMPOSE_CACHE_MAX`] entries a new one takes the place of the
/// entry used longest ago; returns `None` when every entry is still being
/// computed — callers fall back to an unprotected compute in that branch.
///
/// Single-flight pattern: the cell is the shared rendezvous point. The first
/// caller to invoke `get_or_try_init` runs the compute closure; subsequent
/// callers race onto the same cell and `await` its result, then clone the
/// inner `Arc` in O(1).
///
/// A result of more than `max_rows` codes (`None`: of the cache's whole row
/// total) leaves the cache with the returned guard; see [`CachedCell`].
fn cache_cell(
    cache: &super::ComposeExpansionCache,
    key: u64,
    max_rows: Option<usize>,
) -> Option<CachedCell<'_>> {
    let guard = |cell| CachedCell {
        cache,
        key,
        max_rows,
        cell: Some(cell),
    };
    // Fast path: read lock, look up; clone Arc on hit.
    if let Ok(g) = cache.read() {
        if let Some(entry) = g.touch(key) {
            return Some(guard(Arc::clone(&entry.cell)));
        }
    }
    // Slow path: write lock, re-check then insert empty cell.
    let mut g = cache.write().ok()?;
    if let Some(entry) = g.touch(key) {
        return Some(guard(Arc::clone(&entry.cell)));
    }
    let evicted = g.make_room(1, 0);
    if g.entries.len() >= g.max_entries {
        return None;
    }
    let cell = std::sync::Arc::new(tokio::sync::OnceCell::new());
    g.entries.insert(
        key,
        super::ComposeExpansion {
            cell: Arc::clone(&cell),
            rows: None,
            last_used: 0.into(),
        },
    );
    g.touch(key);
    drop(g);
    drop(evicted);
    Some(guard(cell))
}

/// The value of one [`super::ComposeExpansionCache`] entry.
type ExpansionCell = tokio::sync::OnceCell<Arc<Vec<ExpansionContains>>>;

/// A request's hold on a cache entry, dereferencing to its cell.
///
/// Dropping it counts the rows of a new result, and evicts the entries used
/// longest ago when they do not fit. The entry is removed instead when the
/// result is over `max_rows` or over the row total of the whole cache, or when
/// no result was stored (the computation failed, or its request was dropped)
/// and no other request holds the cell. Requests already waiting on a removed
/// cell still share its result.
struct CachedCell<'a> {
    cache: &'a super::ComposeExpansionCache,
    key: u64,
    max_rows: Option<usize>,
    /// `Some` until dropped.
    cell: Option<Arc<ExpansionCell>>,
}

impl std::ops::Deref for CachedCell<'_> {
    type Target = ExpansionCell;

    fn deref(&self) -> &ExpansionCell {
        self.cell.as_deref().expect("the cell is held until drop")
    }
}

impl Drop for CachedCell<'_> {
    fn drop(&mut self) {
        let Some(cell) = self.cell.take() else {
            return;
        };
        let Ok(mut cache) = self.cache.write() else {
            return;
        };
        let Some(entry) = cache
            .entries
            .get(&self.key)
            .filter(|entry| Arc::ptr_eq(&entry.cell, &cell))
        else {
            // Removed by another request or by an invalidation.
            return;
        };
        let counted = entry.rows.is_some();
        let removed = match cell.get() {
            Some(_) if counted => Vec::new(),
            Some(codes)
                if codes.len() <= self.max_rows.unwrap_or(usize::MAX).min(cache.max_rows) =>
            {
                let rows = codes.len();
                let evicted = cache.make_room(0, rows);
                cache.rows += rows;
                // Used now, however long ago the computation began.
                cache.touch(self.key);
                if let Some(entry) = cache.entries.get_mut(&self.key) {
                    entry.rows = Some(rows);
                }
                evicted
            }
            // Cells are cloned out of the map and released here under its
            // lock, so a count of two is the map's reference and this one.
            // Any more, and another request may be filling the cell.
            None if Arc::strong_count(&cell) > 2 => Vec::new(),
            _ => cache.remove(self.key).into_iter().collect(),
        };
        // Before the lock is released, for the count above.
        drop(cell);
        // The results may be large: free them after the lock is released.
        drop(cache);
        drop(removed);
    }
}

/// Most codes that a text filter reads on the thread of the request; that
/// takes about a millisecond.
const INLINE_FILTER_ROWS: usize = 10_000;

/// Whether a code or its display contains `lower`, which is in lower case.
fn matches_text(code: &str, display: Option<&str>, lower: &str) -> bool {
    code.to_lowercase().contains(lower) || display.is_some_and(|d| d.to_lowercase().contains(lower))
}

/// Runs a text filter over a large expansion on a blocking thread, so that it
/// does not hold up other requests.
async fn filter_off_thread<T: Send + 'static>(
    filter: impl FnOnce() -> T + Send + 'static,
) -> Result<T, HtsError> {
    tokio::task::spawn_blocking(filter)
        .await
        .map_err(|e| HtsError::Internal(format!("filtering an expansion failed: {e}")))
}

/// Answers `req` from the unfiltered expansion `codes`; see
/// [`page_of_codes`].
///
/// A text filter reads the whole set, up to millions of codes. Over
/// [`INLINE_FILTER_ROWS`] that runs in one of `slots`, so there are only so many
/// at once. Call this with no expansion slot and no connection in hand; see
/// [`super::FILTER_SLOTS`].
async fn serve_codes(
    slots: &super::ExpansionSlots,
    codes: Arc<Vec<ExpansionContains>>,
    req: ExpandRequest,
) -> Result<ExpandResponse, HtsError> {
    if req.filter.is_none() || codes.len() <= INLINE_FILTER_ROWS {
        return page_of_codes(&codes, &req);
    }
    let slot = slots.acquire().await?;
    filter_off_thread(move || {
        // Held until the work ends, also when the request is gone by then.
        let _slot = slot;
        page_of_codes(&codes, &req)
    })
    .await?
}

/// The `codes` that the text `filter` leaves. The work runs in `slot`, which the
/// caller has and gets back.
async fn filter_in_slot(
    slot: OwnedSemaphorePermit,
    mut codes: Vec<ExpansionContains>,
    filter: &str,
) -> Result<(OwnedSemaphorePermit, Vec<ExpansionContains>), HtsError> {
    let lower = filter.to_lowercase();
    let large = codes.len() > INLINE_FILTER_ROWS;
    let filter = move || {
        codes.retain(|c| matches_text(&c.code, c.display.as_deref(), &lower));
        (slot, codes)
    };
    if large {
        filter_off_thread(filter).await
    } else {
        Ok(filter())
    }
}

/// `(system, code)` of the codes of a flat list that `restriction` leaves out:
/// one flags statement per code system, whatever the number of codes.
async fn dropped_codes(
    client: &tokio_postgres::Client,
    codes: &[ExpansionContains],
    restriction: ExpansionRestriction,
) -> Result<DroppedCodes, HtsError> {
    let mut by_system: HashMap<&str, Vec<String>> = HashMap::new();
    for c in codes {
        by_system
            .entry(c.system.as_str())
            .or_default()
            .push(c.code.clone());
    }
    let mut dropped = DroppedCodes::new();
    for (system, system_codes) in by_system {
        crate::backends::request_scope::check()?;
        let flags =
            super::code_system::expansion_flags_for_codes(client, system, &system_codes).await?;
        for (code, f) in flags {
            if restriction.drops(f) {
                dropped.insert((system.to_owned(), code));
            }
        }
    }
    Ok(dropped)
}

/// The expansion `codes` without what `restriction` leaves out.
async fn restricted_expansion(
    client: &tokio_postgres::Client,
    codes: Arc<Vec<ExpansionContains>>,
    restriction: ExpansionRestriction,
) -> Result<Vec<ExpansionContains>, HtsError> {
    let dropped = dropped_codes(client, &codes, restriction).await?;
    let mut kept = Arc::unwrap_or_clone(codes);
    retain_kept(&mut kept, &dropped);
    Ok(kept)
}

impl PostgresTerminologyBackend {
    /// What `restriction` leaves of the cached expansion `codes`, kept under
    /// `key`: `codes` itself when it restricts nothing.
    ///
    /// The restricted form (`activeOnly`, `excludeNotForUI`) is built once from
    /// `codes` and kept under its own key, so that its total and every page of
    /// it come from one list and later requests need no database round trip.
    /// `max_rows` is as in [`cache_cell`].
    async fn restricted_form(
        &self,
        client: &tokio_postgres::Client,
        key: u64,
        codes: &Arc<Vec<ExpansionContains>>,
        restriction: ExpansionRestriction,
        max_rows: Option<usize>,
    ) -> Result<Arc<Vec<ExpansionContains>>, HtsError> {
        if !restriction.any() {
            return Ok(Arc::clone(codes));
        }
        let restrict = || async {
            restricted_expansion(client, Arc::clone(codes), restriction)
                .await
                .map(Arc::new)
        };
        let key = restriction.variant_hash(key);
        match cache_cell(&self.inline_compose_cache, key, max_rows) {
            Some(cell) => cell.get_or_try_init(restrict).await.cloned(),
            // The cache is full: restrict for this request alone.
            None => restrict().await,
        }
    }
}

/// Apply request-level filter (substring on code|display) + offset + count to
/// an unfiltered code list. Returns a fresh `ExpandResponse` whose
/// `contains` holds at most `count` entries, or refuses a request whose answer
/// is over the expansion limit: the list may have been cached for a page.
fn page_of_codes(
    codes: &[ExpansionContains],
    req: &ExpandRequest,
) -> Result<ExpandResponse, HtsError> {
    let offset = req.offset.unwrap_or(0) as usize;
    let count = req.count.map(|c| c as usize).unwrap_or(usize::MAX);

    let (total, page) = if let Some(filter) = req.filter.as_deref() {
        let lower = filter.to_lowercase();
        // Without a count, a page over the limit is refused below: do not copy
        // more of it than that.
        let keep = match (req.count, req.max_expansion_size) {
            (None, Some(limit)) => limit as usize,
            _ => count,
        };
        let mut total: usize = 0;
        let mut page: Vec<ExpansionContains> = Vec::new();
        for c in codes {
            if matches_text(&c.code, c.display.as_deref(), &lower) {
                if total >= offset && page.len() < keep {
                    page.push(c.clone());
                }
                total += 1;
            }
        }
        req.check_expansion_size(total, false)?;
        (total, page)
    } else {
        req.check_expansion_size(codes.len(), false)?;
        let page = codes.iter().skip(offset).take(count).cloned().collect();
        (codes.len(), page)
    };
    Ok(ExpandResponse {
        total: Some(total as u32),
        offset: req.offset,
        contains: page,
        warnings: vec![],
    })
}

#[cfg(test)]
mod compose_cache_tests {
    use super::*;

    fn cache() -> super::super::ComposeExpansionCache {
        cache_of(super::super::PG_COMPOSE_CACHE_MAX_ROWS)
    }

    /// A cache that holds at most `max_rows` rows in total.
    fn cache_of(max_rows: usize) -> super::super::ComposeExpansionCache {
        cache_with(super::super::PG_COMPOSE_CACHE_MAX, max_rows)
    }

    fn cache_with(max_entries: usize, max_rows: usize) -> super::super::ComposeExpansionCache {
        Arc::new(RwLock::new(super::super::ComposeExpansions::new(
            max_entries,
            max_rows,
        )))
    }

    /// Runs one request for `key` whose result has `rows` rows.
    async fn request(cache: &super::super::ComposeExpansionCache, key: u64, rows: usize) {
        let cell = cache_cell(cache, key, None).unwrap();
        let result = cell
            .get_or_try_init(|| async { Ok::<_, HtsError>(codes(rows)) })
            .await
            .unwrap();
        assert_eq!(result.len(), rows, "the request itself is served");
    }

    /// The cached keys, and the row total after checking it against them.
    fn contents(cache: &super::super::ComposeExpansionCache) -> (Vec<u64>, usize) {
        let g = cache.read().unwrap();
        let held: usize = g
            .entries
            .values()
            .map(|e| e.cell.get().map_or(0, |codes| codes.len()))
            .sum();
        assert_eq!(g.rows, held);
        let mut keys: Vec<u64> = g.entries.keys().copied().collect();
        keys.sort_unstable();
        (keys, g.rows)
    }

    fn codes(n: usize) -> Arc<Vec<ExpansionContains>> {
        Arc::new(
            (0..n)
                .map(|i| ExpansionContains {
                    system: "http://example.org/cs".to_owned(),
                    version: None,
                    code: i.to_string(),
                    display: None,
                    is_abstract: None,
                    inactive: None,
                    designations: vec![],
                    properties: vec![],
                    extensions: vec![],
                    contains: vec![],
                })
                .collect(),
        )
    }

    fn cached_len(cache: &super::super::ComposeExpansionCache) -> Option<usize> {
        cache_get_initialized(cache, 1).map(|codes| codes.len())
    }

    #[tokio::test]
    async fn only_a_result_within_the_limit_stays_cached() {
        for (rows, max_rows, kept) in [(3, Some(3), true), (4, Some(3), false), (4, None, true)] {
            let cache = cache();
            let cell = cache_cell(&cache, 1, max_rows).unwrap();
            let result = cell
                .get_or_try_init(|| async { Ok::<_, HtsError>(codes(rows)) })
                .await
                .unwrap();
            assert_eq!(result.len(), rows, "the request itself is served");
            drop(cell);
            assert_eq!(cached_len(&cache), kept.then_some(rows));
            assert_eq!(cache.read().unwrap().entries.len(), usize::from(kept));
        }
    }

    #[tokio::test]
    async fn a_failed_computation_leaves_no_entry() {
        let cache = cache();
        let cell = cache_cell(&cache, 1, None).unwrap();
        assert!(
            cell.get_or_try_init(|| async { Err(HtsError::TooCostly("too many".into())) })
                .await
                .is_err()
        );
        drop(cell);
        assert!(cache.read().unwrap().entries.is_empty());
    }

    #[tokio::test]
    async fn an_empty_cell_stays_while_another_request_holds_it() {
        let cache = cache();
        let first = cache_cell(&cache, 1, None).unwrap();
        let second = cache_cell(&cache, 1, None).unwrap();
        drop(first);
        assert_eq!(cache.read().unwrap().entries.len(), 1);
        second
            .get_or_try_init(|| async { Ok::<_, HtsError>(codes(2)) })
            .await
            .unwrap();
        drop(second);
        assert_eq!(cached_len(&cache), Some(2));

        let cache = self::cache();
        let first = cache_cell(&cache, 1, None).unwrap();
        let second = cache_cell(&cache, 1, None).unwrap();
        drop(first);
        drop(second);
        assert!(cache.read().unwrap().entries.is_empty());
    }

    /// A result that does not fit takes the place of the entries used longest
    /// ago, so what callers put in the cache cannot keep later results out.
    #[tokio::test]
    async fn a_result_evicts_the_entries_used_longest_ago() {
        let cache = cache_of(10);
        request(&cache, 1, 4).await;
        request(&cache, 2, 3).await;
        request(&cache, 3, 3).await;
        assert_eq!(contents(&cache), (vec![1, 2, 3], 10));
        // A hit counts as a use, and an entry's rows are counted once.
        assert_eq!(cached_len(&cache), Some(4));
        request(&cache, 1, 4).await;
        assert_eq!(contents(&cache), (vec![1, 2, 3], 10));

        request(&cache, 4, 2).await;
        assert_eq!(contents(&cache), (vec![1, 3, 4], 9));
        // As many as it takes.
        request(&cache, 5, 8).await;
        assert_eq!(contents(&cache), (vec![4, 5], 10));

        // One that no eviction makes room for displaces nothing.
        request(&cache, 6, 11).await;
        assert_eq!(contents(&cache), (vec![4, 5], 10));

        cache.write().unwrap().clear();
        assert_eq!(contents(&cache), (vec![], 0));
    }

    /// Finding what to evict reads every entry, so a full cache frees room for
    /// several results at once, but never more than 1/64 of what it may hold.
    #[tokio::test]
    async fn a_full_cache_evicts_a_batch() {
        // Full by entries, then by rows.
        for (max_entries, max_rows) in [(640, 10_000), (10_000, 640)] {
            let cache = cache_with(max_entries, max_rows);
            for key in 0..640 {
                request(&cache, key, 1).await;
            }
            assert_eq!(contents(&cache).1, 640);
            // The one it needs and 10 more, those used longest ago.
            request(&cache, 640, 1).await;
            assert_eq!(contents(&cache), ((11..=640).collect(), 630));
            // The next ones fit without another search.
            for key in 641..651 {
                request(&cache, key, 1).await;
            }
            assert_eq!(contents(&cache), ((11..=650).collect(), 640));
        }

        // Nor are entries evicted for a limit that is not reached, and a large
        // one is passed over: here for rows, and then for entries.
        let cache = cache_with(10_000, 640);
        for (key, rows) in [(1, 5), (2, 600), (3, 5), (4, 5), (5, 25), (6, 5)] {
            request(&cache, key, rows).await;
        }
        assert_eq!(contents(&cache), (vec![2, 5, 6], 630));
        let cache = cache_with(128, 1_000);
        for key in 0..=128 {
            request(&cache, key, if key == 1 { 800 } else { 1 }).await;
        }
        let kept = [1].into_iter().chain(4..=128).collect();
        assert_eq!(contents(&cache), (kept, 925));

        // A large result is not evicted to free more than is needed.
        let cache = cache_with(10_000, 640);
        request(&cache, 1, 5).await;
        request(&cache, 2, 600).await;
        request(&cache, 3, 35).await;
        request(&cache, 4, 5).await;
        assert_eq!(contents(&cache), (vec![2, 3, 4], 640));
    }

    #[tokio::test]
    async fn a_filter_over_a_large_cached_set_takes_a_slot_and_a_blocking_thread() {
        let slots = super::super::ExpansionSlots::new(
            1,
            std::time::Duration::from_millis(20),
            super::super::FILTERS_BUSY,
        );
        let request = |filter: Option<&str>| ExpandRequest {
            filter: filter.map(str::to_owned),
            count: Some(3),
            offset: Some(1),
            ..Default::default()
        };
        let small = codes(INLINE_FILTER_ROWS);
        let large = codes(INLINE_FILTER_ROWS + 1);

        let held = slots.acquire().await.unwrap();
        for (set, filter) in [(&small, Some("1")), (&large, None)] {
            let answer = serve_codes(&slots, Arc::clone(set), request(filter))
                .await
                .unwrap();
            assert_eq!(answer.contains.len(), 3);
        }
        let refused = serve_codes(&slots, Arc::clone(&large), request(Some("1"))).await;
        assert!(matches!(refused, Err(HtsError::Busy(_))), "{refused:?}");
        drop(held);

        // This runtime has one thread, which serves others in the meantime.
        let filtering = std::cell::Cell::new(true);
        let filter = request(Some("1"));
        let (answer, ()) = tokio::join!(
            biased;
            async {
                let answer = serve_codes(&slots, Arc::clone(&large), filter.clone()).await;
                filtering.set(false);
                answer
            },
            async { assert!(filtering.get(), "filtered on the runtime thread") }
        );
        assert_eq!(answer.unwrap(), page_of_codes(&large, &filter).unwrap());
        assert!(slots.try_acquire().is_some());

        // The expansion limit applies there too.
        let unpaged = ExpandRequest {
            count: None,
            max_expansion_size: Some(3),
            ..filter
        };
        let refused = serve_codes(&slots, large, unpaged).await;
        assert!(
            matches!(refused, Err(HtsError::TooCostly(_))),
            "{refused:?}"
        );
    }

    /// The filter of a tree, which has its slot already.
    #[tokio::test]
    async fn a_filter_in_a_held_slot_runs_on_a_blocking_thread() {
        let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
        for (rows, off_thread) in [(INLINE_FILTER_ROWS, false), (INLINE_FILTER_ROWS + 1, true)] {
            let all = codes(rows);
            let left = all.iter().filter(|c| c.code.contains('7')).count();
            let slot = Arc::clone(&semaphore).try_acquire_owned().unwrap();
            let filtering = std::cell::Cell::new(true);
            let ((slot, filtered), ()) = tokio::join!(
                biased;
                async {
                    let result = filter_in_slot(slot, all.to_vec(), "7").await.unwrap();
                    filtering.set(false);
                    result
                },
                async { assert_eq!(filtering.get(), off_thread) }
            );
            assert_eq!(filtered.len(), left);
            assert_eq!(semaphore.available_permits(), 0);
            drop(slot);
        }
    }

    #[tokio::test]
    async fn the_entry_limit_evicts_but_never_an_entry_being_computed() {
        let cache = cache_with(2, 10);
        request(&cache, 1, 1).await;
        request(&cache, 2, 1).await;
        request(&cache, 3, 1).await;
        assert_eq!(contents(&cache), (vec![2, 3], 2));

        let fourth = cache_cell(&cache, 4, None).unwrap();
        let fifth = cache_cell(&cache, 5, None).unwrap();
        assert_eq!(contents(&cache), (vec![4, 5], 0));
        assert!(cache_cell(&cache, 6, None).is_none());
        drop(fourth);
        drop(fifth);
        request(&cache, 6, 1).await;
        assert_eq!(contents(&cache), (vec![6], 1));
    }

    #[tokio::test]
    async fn a_result_over_the_row_total_is_shared_with_waiting_requests() {
        let cache = cache_of(3);
        let first = cache_cell(&cache, 1, None).unwrap();
        let second = cache_cell(&cache, 1, None).unwrap();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let compute = async {
            let result = first
                .get_or_try_init(|| async {
                    released.await.unwrap();
                    Ok::<_, HtsError>(codes(4))
                })
                .await
                .unwrap()
                .clone();
            drop(first);
            assert_eq!(contents(&cache), (vec![], 0));
            result
        };
        let wait = async {
            // Polled after `compute`, so this waits for its result.
            release.send(()).unwrap();
            let result = second
                .get_or_try_init(|| async { panic!("computed twice") })
                .await;
            let result: Result<_, HtsError> = result;
            result.unwrap().clone()
        };
        let (computed, shared) = tokio::join!(biased; compute, wait);
        assert!(Arc::ptr_eq(&computed, &shared));

        // The removed cell does not disturb a newer entry for the same key.
        request(&cache, 1, 2).await;
        drop(second);
        assert_eq!(contents(&cache), (vec![1], 2));
    }
}
