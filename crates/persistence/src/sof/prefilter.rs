//! Selective `search_index` token prefiltering for SQL-on-FHIR scans.
//!
//! When a full-mode ViewDefinition or native SQL query filters on an equality
//! over a high-cardinality clinical concept code (`code` or `vaccineCode`),
//! probing `search_index` with a tight candidate cap lets PostgreSQL and SQLite
//! narrow a million-row scan to the exact matching resource IDs via the token
//! index while keeping the full FHIRPath predicate as an exact recheck.
//!
//! ## Soundness contract
//!
//! Every prefilter is strictly a **superset** candidate narrowing:
//! - The original FHIRPath `WHERE` predicate always remains in the compiled SQL
//!   so exact FHIRPath semantics (including `first()`, multi-coding rules, and
//!   primitive types) are enforced on every returned row.
//! - Only selective clinical concept code fields (`code`, `vaccineCode`)
//!   compared with one non-empty string literal, or with a short list of them
//!   (`IN (...)` in a query's SQL, an `or` of equalities in a view's `where`),
//!   are eligible; low-cardinality token fields (`status`, `category`,
//!   `class`, `gender`, …) are excluded so unselective filters never pay
//!   index-probe overhead.
//! - Before probing, the runner verifies inside the same read-only snapshot as
//!   the query itself that:
//!   1. Search indexing is local (`!search_offloaded`).
//!   2. The backend's base `SearchParameterRegistry` and the tenant's active
//!      registry both expose an active `Token` parameter covering
//!      `<ResourceType>.<field>` (ruling out unindexed post-load custom
//!      parameters and tenant overrides/retirements).
//!   3. No `$bulk-submit` manifest for the tenant is currently ingesting
//!      (`status IN ('pending', 'processing')`) or awaiting deferred indexing
//!      (`index_pending`) for the resource type.
//!   4. No bulk index rebuild is active or incomplete
//!      (`search_index_deferred_indexes` on PostgreSQL; missing
//!      `idx_search_token` on SQLite).
//!   5. `search_index_dirty` holds no row for the tenant that covers the
//!      resource type. Writers add a row whenever they leave the index
//!      incomplete, and only a clean `$reindex` covering it removes the row.
//!      The table says nothing about what happened before it existed, so
//!      creating it on a database that already holds resources adds a
//!      tenant-wide row for every existing tenant
//!      (`ensure_search_index_dirty_table`).
//!   6. The bounded `search_index` probe (`LIMIT PREFILTER_MAX_IDS + 1`)
//!      returns at most [`PREFILTER_MAX_IDS`] rows; larger candidate sets fall
//!      back to the full scan so common codes keep full parallel scan speed.
//!
//! Every eligible view records which path executed (`search_index_prefilter` or
//! `full_scan_fallback` with an explicit `reason`) in structured logs.

use std::sync::Arc;

#[cfg(any(feature = "postgres", feature = "sqlite"))]
use parking_lot::RwLock;

use helios_fhir::FhirVersion;
use helios_fhir::search::types::SearchParamType;

#[cfg(any(feature = "postgres", feature = "sqlite"))]
use crate::search::{
    SearchParameterDefinition, SearchParameterLoader, SearchParameterSource, SearchParameterStatus,
};
use crate::search::{SearchParameterRegistry, TenantSearchRegistries};

use super::ir::{BinOp, LitValue, PathStep, PlanNode, SqlExpr};

/// Default maximum number of `search_index` rows a prefilter probe may collect
/// before falling back to a full table scan (when `HFS_SOF_MULTITABLE_PREFILTER`
/// is unset / `false`). Keeping this tight ensures common codes never trade a
/// parallel sequential scan for tens of thousands of random primary-key probes.
pub(super) const PREFILTER_MAX_IDS: usize = 2_000;

/// Extended candidate cap used only when `HFS_SOF_MULTITABLE_PREFILTER=true`.
/// Calibrated on a store of millions of resources: there, reading up to ~20k
/// rows by `id = ANY(...)` beats the scan, and the random-I/O crossover lies at
/// ~40k–100k rows. The cap is a count, not a share of the table: on a small
/// store a filter that matches close to 20k rows covers a large part of the
/// table, and the scan can be the faster of the two.
pub(super) const PREFILTER_MAX_IDS_OPTIN: usize = 20_000;

/// Maximum number of deduplicated token codes accepted in a single prefilter
/// candidate (`IN (...)` / `or` disjunction).
const PREFILTER_MAX_CODES: usize = 32;

/// A selective clinical token/code equality (or bounded `IN` / `or` list)
/// extracted from a ViewDefinition's top-level `where` predicates, or from the
/// SQL of a query that reads the view ([`extract_sql_code_prefilter`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TokenPrefilterCandidate {
    pub resource_type: String,
    /// Root FHIR field name on the resource (e.g. `"code"` or `"vaccineCode"`).
    pub field_name: &'static str,
    /// Standard FHIR SearchParameter code (e.g. `"code"` or `"vaccine-code"`).
    pub param_name: &'static str,
    /// Non-empty, deduplicated token code values to match against
    /// `search_index.value_token_code`.
    pub codes: Vec<String>,
    /// Optional non-empty token system value proven to come from the same
    /// `Coding` element as `codes` (only populated for single-code `where()`).
    pub system: Option<String>,
}

/// Outcome of attempting to resolve a [`TokenPrefilterCandidate`] against
/// `search_index`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PrefilterOutcome {
    /// Index verified complete and candidate count is within
    /// [`PREFILTER_MAX_IDS`]. `ids` is deduplicated and sorted (may be empty,
    /// meaning zero resources can match).
    Applied { ids: Vec<String> },
    /// Fell back to a full scan over `resources` for the recorded reason.
    Fallback { reason: &'static str },
}

/// Runner-side metadata needed to verify whether `search_index` is complete and
/// authoritative for a tenant's resource type.
#[derive(Clone)]
pub(crate) struct PrefilterContext {
    pub(crate) runner_fhir_version: FhirVersion,
    pub(crate) search_offloaded: bool,
    pub(crate) export_mode: bool,
    pub(crate) registries: Option<Arc<TenantSearchRegistries>>,
    /// Opt-in flag (`HFS_SOF_MULTITABLE_PREFILTER`, default `false`). When
    /// `false`, only the base single-table / view-`where` equality prefilter
    /// path runs with [`PREFILTER_MAX_IDS`] (`2,000`).
    pub(crate) multitable_prefilter: bool,
}

impl PrefilterContext {
    #[allow(dead_code)] // used in unit tests and non-registry harnesses
    pub(crate) fn disabled(runner_fhir_version: FhirVersion) -> Self {
        Self {
            runner_fhir_version,
            search_offloaded: false,
            export_mode: false,
            registries: None,
            multitable_prefilter: false,
        }
    }

    #[cfg(any(feature = "postgres", feature = "sqlite"))]
    pub(super) fn max_ids(&self) -> usize {
        if self.multitable_prefilter {
            PREFILTER_MAX_IDS_OPTIN
        } else {
            PREFILTER_MAX_IDS
        }
    }
}

/// Emits the structured diagnostic log stating whether the prefilter or the
/// full-scan fallback ran.
pub(super) fn log_prefilter_outcome(
    backend: &'static str,
    tenant_id: &str,
    candidate: &TokenPrefilterCandidate,
    outcome: &PrefilterOutcome,
) {
    match outcome {
        PrefilterOutcome::Applied { ids } => {
            tracing::debug!(
                target: "helios_persistence::sof::prefilter",
                backend,
                tenant = tenant_id,
                resource_type = %candidate.resource_type,
                param_name = candidate.param_name,
                sof_prefilter_path = "search_index_prefilter",
                candidate_ids = ids.len(),
                "SOF selective search_index prefilter applied"
            );
        }
        PrefilterOutcome::Fallback { reason } => {
            if matches!(
                *reason,
                "index_incomplete" | "index_pending" | "reindex_active" | "search_offloaded"
            ) {
                tracing::info!(
                    target: "helios_persistence::sof::prefilter",
                    backend,
                    tenant = tenant_id,
                    resource_type = %candidate.resource_type,
                    param_name = candidate.param_name,
                    sof_prefilter_path = "full_scan_fallback",
                    reason = *reason,
                    "SOF search_index prefilter fell back to full scan"
                );
            } else {
                tracing::debug!(
                    target: "helios_persistence::sof::prefilter",
                    backend,
                    tenant = tenant_id,
                    resource_type = %candidate.resource_type,
                    param_name = candidate.param_name,
                    sof_prefilter_path = "full_scan_fallback",
                    reason = *reason,
                    "SOF search_index prefilter fell back to full scan"
                );
            }
        }
    }
}

/// Maps a root FHIR element name to its selective clinical token SearchParameter
/// name. Deliberately restricted to high-cardinality clinical concept codes.
fn selective_code_param(field_name: &str) -> Option<(&'static str, &'static str)> {
    match field_name {
        "code" => Some(("code", "code")),
        "vaccineCode" => Some(("vaccineCode", "vaccine-code")),
        _ => None,
    }
}

/// Extracts a selective clinical token prefilter candidate from a native SQL
/// query's `WHERE` / `INNER JOIN ON` clause for a single-reference dependency
/// ViewDefinition `view` bound under `label`, without mutating `view.where`.
///
/// When `search_index` prefiltering falls back (`exceeded_cap`, `index_pending`,
/// etc.), the dependency plan stays untouched and compiles to the exact
/// unprefiltered SQL while the outer SQL enforces the original `WHERE`.
pub(super) fn extract_sql_code_prefilter(
    view: &serde_json::Value,
    sql: &str,
    label: &str,
    dialect: helios_sof::sqlquery::NativeDialect,
) -> Option<TokenPrefilterCandidate> {
    let resource_type = view.get("resource")?.as_str()?.to_string();
    let (field_name, param_name, codes) =
        helios_sof::sqlquery::selective_code_filter_from_sql(view, sql, label, dialect)?;
    if codes.is_empty() || codes.len() > PREFILTER_MAX_CODES {
        return None;
    }
    Some(TokenPrefilterCandidate {
        resource_type,
        field_name,
        param_name,
        codes,
        system: None,
    })
}

/// Extracts a selective clinical token prefilter candidate from a single-table
/// SQL `WHERE` clause over `view`, parsed strictly in the running backend's
/// `dialect`, without mutating `view`.
pub(super) fn extract_single_table_sql_code_prefilter(
    view: &serde_json::Value,
    sql: &str,
    table: &str,
    dialect: helios_sof::sqlquery::NativeDialect,
) -> Option<TokenPrefilterCandidate> {
    let resource_type = view.get("resource").and_then(serde_json::Value::as_str)?;
    let (field_name, param_name, code) =
        helios_sof::sqlquery::single_table_selective_code_filter(view, sql, table, dialect)?;
    Some(TokenPrefilterCandidate {
        resource_type: resource_type.to_string(),
        field_name,
        param_name,
        codes: vec![code],
        system: None,
    })
}

/// Extracts a selective clinical token prefilter candidate from a compiled
/// ViewDefinition plan, if one exists in its top-level `where` filters.
///
/// Multi-code `or` disjunctions in `ViewDefinition.where` (Form 3) are only
/// extracted when `allow_or_disjunction` (`HFS_SOF_MULTITABLE_PREFILTER`) is
/// enabled; when `false`, only the base single-code Form 1 and Form 2 shapes
/// are extracted.
pub(super) fn extract_token_prefilter(
    plan: &PlanNode,
    resource_type: &str,
    constants: &[LitValue],
    allow_or_disjunction: bool,
) -> Option<TokenPrefilterCandidate> {
    match plan {
        PlanNode::Union(branches) => {
            let first = branches.first().and_then(|b| {
                extract_from_branch(b, resource_type, constants, allow_or_disjunction)
            })?;
            if branches[1..].iter().all(|b| {
                extract_from_branch(b, resource_type, constants, allow_or_disjunction).as_ref()
                    == Some(&first)
            }) {
                Some(first)
            } else {
                None
            }
        }
        other => extract_from_branch(other, resource_type, constants, allow_or_disjunction),
    }
}

fn extract_from_branch(
    node: &PlanNode,
    resource_type: &str,
    constants: &[LitValue],
    allow_or_disjunction: bool,
) -> Option<TokenPrefilterCandidate> {
    // Walk down to the chain of `Filter` nodes sitting directly on top of
    // `PlanNode::Scan` (where `compile_view` attaches `ViewDefinition.where[]`).
    let mut cur = node;
    let mut root_filters = Vec::new();
    loop {
        match cur {
            PlanNode::Scan { .. } => break,
            PlanNode::Filter { parent, predicate } => {
                // Only filters directly wrapping Scan/Filter chains (before any
                // LateralUnnest/Recurse) are root-level resource filters.
                if is_scan_filter_chain(parent) {
                    root_filters.push(predicate);
                }
                cur = parent;
            }
            PlanNode::Project { parent, .. }
            | PlanNode::LateralUnnest { parent, .. }
            | PlanNode::Recurse { parent, .. } => {
                cur = parent;
            }
            PlanNode::Union(_) => return None,
        }
    }

    let mut best: Option<TokenPrefilterCandidate> = None;
    for predicate in root_filters {
        let mut conjuncts = Vec::new();
        collect_and_conjuncts(predicate, &mut conjuncts);
        for conj in conjuncts {
            if let Some(cand) = match_conjunct(conj, resource_type, constants, allow_or_disjunction)
            {
                // Prefer a candidate that carries both system and code.
                if cand.system.is_some() {
                    return Some(cand);
                }
                if best.is_none() {
                    best = Some(cand);
                }
            }
        }
    }
    best
}

fn is_scan_filter_chain(mut node: &PlanNode) -> bool {
    loop {
        match node {
            PlanNode::Scan { .. } => return true,
            PlanNode::Filter { parent, .. } => node = parent,
            _ => return false,
        }
    }
}

fn collect_and_conjuncts<'a>(expr: &'a SqlExpr, out: &mut Vec<&'a SqlExpr>) {
    match expr {
        SqlExpr::BinOp {
            op: BinOp::And,
            lhs,
            rhs,
        } => {
            collect_and_conjuncts(lhs, out);
            collect_and_conjuncts(rhs, out);
        }
        other => out.push(other),
    }
}

fn resolve_non_empty_string<'a>(expr: &'a SqlExpr, constants: &'a [LitValue]) -> Option<&'a str> {
    match expr {
        SqlExpr::Lit(LitValue::Str(s)) if !s.is_empty() => Some(s.as_str()),
        SqlExpr::Param(slot) if *slot >= 3 => match constants.get(*slot - 3) {
            Some(LitValue::Str(s)) if !s.is_empty() => Some(s.as_str()),
            _ => None,
        },
        _ => None,
    }
}

fn match_conjunct(
    expr: &SqlExpr,
    resource_type: &str,
    constants: &[LitValue],
    allow_or_disjunction: bool,
) -> Option<TokenPrefilterCandidate> {
    match expr {
        // Form 1: `code.coding.where(code = 'X' [and system = 'S']).exists()`
        SqlExpr::WhereExists {
            focus,
            iter_alias,
            predicate,
            negate: false,
            ..
        } => {
            let SqlExpr::JsonPath { root, path, .. } = focus.as_ref() else {
                return None;
            };
            if root != "r.data" {
                return None;
            }
            let (field_name, param_name) = match path.0.as_slice() {
                [PathStep::Field(f), PathStep::Field(c)] if c == "coding" => {
                    selective_code_param(f)?
                }
                _ => return None,
            };
            let iter_root = format!("{iter_alias}.value");
            let mut sub_conjuncts = Vec::new();
            collect_and_conjuncts(predicate, &mut sub_conjuncts);
            let mut code: Option<String> = None;
            let mut system: Option<String> = None;
            for sub in sub_conjuncts {
                let SqlExpr::BinOp {
                    op: BinOp::Eq,
                    lhs,
                    rhs,
                } = sub
                else {
                    continue;
                };
                if let Some((field, val)) = match_iter_field_eq(lhs, rhs, &iter_root, constants) {
                    if field == "code" {
                        if let Some(prev) = &code {
                            if prev != val {
                                return None;
                            }
                        } else {
                            code = Some(val.to_string());
                        }
                    } else if field == "system" {
                        if let Some(prev) = &system {
                            if prev != val {
                                return None;
                            }
                        } else {
                            system = Some(val.to_string());
                        }
                    }
                }
            }
            let code = code?;
            Some(TokenPrefilterCandidate {
                resource_type: resource_type.to_string(),
                field_name,
                param_name,
                codes: vec![code],
                system,
            })
        }

        // Form 2: `(code.coding.first().code) = 'X'` or `code.code = 'X'`
        // (including predicates pushed down from SQL WHERE). Multi-valued
        // `code.coding.code = 'X'` is intentionally excluded because scalar
        // SQL equality does not match FHIRPath collection equality when
        // `coding` has multiple elements.
        SqlExpr::BinOp {
            op: BinOp::Eq,
            lhs,
            rhs,
        } => {
            let (field_name, param_name, val) = match_scalar_code_eq(lhs, rhs, constants)?;
            Some(TokenPrefilterCandidate {
                resource_type: resource_type.to_string(),
                field_name,
                param_name,
                codes: vec![val.to_string()],
                system: None,
            })
        }

        // Form 3: `((code.coding.first().code) = 'A' or (code.coding.first().code) = 'B' ...)`
        // written in the view's own `where`. Every leaf of the `OR` tree must
        // be a Form 2 equality on the exact same selective clinical field
        // (`code` or `vaccineCode`). An `IN (...)` list of a query's SQL does
        // not come through here: `extract_sql_code_prefilter` reads it from
        // the SQL and leaves the view's `where` alone.
        SqlExpr::BinOp { op: BinOp::Or, .. } if allow_or_disjunction => {
            let mut leaves = Vec::new();
            collect_or_disjuncts(expr, &mut leaves);
            let mut field_param: Option<(&'static str, &'static str)> = None;
            let mut codes: Vec<String> = Vec::with_capacity(leaves.len());
            for leaf in leaves {
                let SqlExpr::BinOp {
                    op: BinOp::Eq,
                    lhs,
                    rhs,
                } = leaf
                else {
                    return None;
                };
                let (field_name, param_name, val) = match_scalar_code_eq(lhs, rhs, constants)?;
                match field_param {
                    None => field_param = Some((field_name, param_name)),
                    Some(prev) if prev != (field_name, param_name) => return None,
                    Some(_) => {}
                }
                if !codes.iter().any(|c| c == val) {
                    codes.push(val.to_string());
                    if codes.len() > PREFILTER_MAX_CODES {
                        return None;
                    }
                }
            }
            let (field_name, param_name) = field_param?;
            if codes.is_empty() {
                return None;
            }
            Some(TokenPrefilterCandidate {
                resource_type: resource_type.to_string(),
                field_name,
                param_name,
                codes,
                system: None,
            })
        }

        _ => None,
    }
}

fn collect_or_disjuncts<'a>(expr: &'a SqlExpr, out: &mut Vec<&'a SqlExpr>) {
    match expr {
        SqlExpr::BinOp {
            op: BinOp::Or,
            lhs,
            rhs,
        } => {
            collect_or_disjuncts(lhs, out);
            collect_or_disjuncts(rhs, out);
        }
        other => out.push(other),
    }
}

fn match_scalar_code_eq<'a>(
    lhs: &'a SqlExpr,
    rhs: &'a SqlExpr,
    constants: &'a [LitValue],
) -> Option<(&'static str, &'static str, &'a str)> {
    let (path_expr, val) = match (
        resolve_non_empty_string(rhs, constants),
        resolve_non_empty_string(lhs, constants),
    ) {
        (Some(val), _) => (lhs, val),
        (_, Some(val)) => (rhs, val),
        _ => return None,
    };
    let SqlExpr::JsonPath { root, path, .. } = path_expr else {
        return None;
    };
    if root != "r.data" {
        return None;
    }
    let (field_name, param_name) = match path.0.as_slice() {
        [
            PathStep::Field(f),
            PathStep::Field(c),
            PathStep::Index(_),
            PathStep::Field(leaf),
        ] if c == "coding" && leaf == "code" => selective_code_param(f)?,
        [PathStep::Field(f), PathStep::Field(leaf)] if leaf == "code" => selective_code_param(f)?,
        _ => return None,
    };
    Some((field_name, param_name, val))
}

fn match_iter_field_eq<'a>(
    lhs: &'a SqlExpr,
    rhs: &'a SqlExpr,
    iter_root: &str,
    constants: &'a [LitValue],
) -> Option<(&'a str, &'a str)> {
    let extract = |path_expr: &'a SqlExpr, val_expr: &'a SqlExpr| -> Option<(&'a str, &'a str)> {
        let val = resolve_non_empty_string(val_expr, constants)?;
        let SqlExpr::JsonPath { root, path, .. } = path_expr else {
            return None;
        };
        if root != iter_root {
            return None;
        }
        let [PathStep::Field(field)] = path.0.as_slice() else {
            return None;
        };
        Some((field.as_str(), val))
    };
    extract(lhs, rhs).or_else(|| extract(rhs, lhs))
}

/// Checks whether a single `SearchParameterRegistry` exposes an active `Token`
/// parameter `(resource_type, param_name)` whose expression directly covers
/// `<resource_type>.<field_name>` as a top-level union branch.
fn single_registry_covers(
    registry: &SearchParameterRegistry,
    resource_type: &str,
    param_name: &str,
    field_name: &str,
) -> bool {
    let Some(def) = registry.get_param(resource_type, param_name) else {
        return false;
    };
    if !def.status.is_usable() || def.param_type != SearchParamType::Token {
        return false;
    }
    expression_covers_field(&def.expression, resource_type, field_name)
}

/// Returns true when `expression` contains `<resource_type>.<field_name>` as a
/// top-level `|`-separated FHIRPath union branch (with optional surrounding
/// whitespace), ignoring parentheses and `|` inside single-quoted string
/// literals.
pub(super) fn expression_covers_field(
    expression: &str,
    resource_type: &str,
    field_name: &str,
) -> bool {
    let target = format!("{resource_type}.{field_name}");
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut start = 0usize;
    for (idx, ch) in expression.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '\'' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '\'' => in_string = true,
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            '|' if depth == 0 => {
                if expression[start..idx].trim() == target {
                    return true;
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    !in_string && depth == 0 && expression[start..].trim() == target
}

/// Verifies pre-DB static gates (`export_mode`, `search_offloaded`, FHIR
/// version match, and base `SearchParameterRegistry` coverage).
///
/// Per-tenant stored `SearchParameter` overlays are deliberately verified
/// **inside** the backend's active read snapshot (`verify_pg_tenant_overlay` /
/// `verify_sqlite_tenant_overlay`), never via `TenantSearchRegistries::for_tenant`
/// here, so SQLite never checks out a second pooled connection while already
/// holding one and PostgreSQL always inspects the exact `REPEATABLE READ`
/// snapshot rather than a process-local cache.
pub(super) fn check_static_gates(
    ctx: &PrefilterContext,
    requested_fhir_version: Option<FhirVersion>,
    candidate: &TokenPrefilterCandidate,
) -> Result<(), &'static str> {
    if ctx.export_mode {
        return Err("export_mode");
    }
    if ctx.search_offloaded {
        return Err("search_offloaded");
    }
    if requested_fhir_version.is_some_and(|v| v != ctx.runner_fhir_version) {
        return Err("version_mismatch");
    }
    let Some(registries) = ctx.registries.as_ref() else {
        return Err("registry_unavailable");
    };
    let base_ok = {
        let base = registries.base().read();
        single_registry_covers(
            &base,
            &candidate.resource_type,
            candidate.param_name,
            candidate.field_name,
        )
    };
    if !base_ok {
        return Err("param_not_indexed");
    }
    Ok(())
}

#[cfg(any(feature = "postgres", feature = "sqlite"))]
fn overlay_registry_from_defs(
    registries: &TenantSearchRegistries,
    defs: &[SearchParameterDefinition],
) -> Arc<RwLock<SearchParameterRegistry>> {
    let base = registries.base();
    if defs.is_empty() {
        return Arc::clone(base);
    }
    let mut reg = base.read().clone();
    for def in defs {
        // Match TenantSearchRegistries::build_and_cache: a stored duplicate
        // canonical URL cannot override the base entry.
        let _ = reg.register(def.clone());
    }
    Arc::new(RwLock::new(reg))
}

#[cfg(feature = "postgres")]
fn is_pg_canceled(err: &tokio_postgres::Error) -> bool {
    err.code() == Some(&tokio_postgres::error::SqlState::QUERY_CANCELED)
}

#[cfg(feature = "postgres")]
const PG_STORED_SP_FINGERPRINT_SQL: &str = "\
    SELECT count(*)::bigint, \
           md5(string_agg(id || '@' || version_id || '@' \
                          || extract(epoch FROM last_updated)::text, \
                          ',' ORDER BY id)) \
    FROM resources \
    WHERE tenant_id = $1 AND resource_type = 'SearchParameter' AND is_deleted = FALSE";

#[cfg(feature = "postgres")]
async fn verify_pg_tenant_overlay(
    tx: &tokio_postgres::Transaction<'_>,
    ctx: &PrefilterContext,
    tenant_id: &str,
    candidate: &TokenPrefilterCandidate,
) -> Result<Result<bool, &'static str>, tokio_postgres::Error> {
    let Some(registries) = ctx.registries.as_ref() else {
        return Ok(Err("registry_unavailable"));
    };
    let fp_row = match tx
        .query_one(PG_STORED_SP_FINGERPRINT_SQL, &[&tenant_id])
        .await
    {
        Ok(row) => row,
        Err(e) if is_pg_canceled(&e) => return Err(e),
        Err(_) => return Ok(Err("overlay_check_failed")),
    };
    let count: i64 = fp_row.get(0);
    if count == 0 {
        // No stored SearchParameters in this snapshot; base registry was
        // already verified in `check_static_gates`.
        return Ok(Ok(true));
    }
    let digest: Option<String> = fp_row.get(1);
    let fingerprint = format!("{count}:{}", digest.unwrap_or_default());
    let registry = if let Some(cached) = registries.authoritative_cached(tenant_id, &fingerprint) {
        cached
    } else {
        let rows = match tx
            .query(
                "SELECT data FROM resources \
                 WHERE tenant_id = $1 AND resource_type = 'SearchParameter' \
                   AND is_deleted = FALSE \
                 ORDER BY id",
                &[&tenant_id],
            )
            .await
        {
            Ok(rows) => rows,
            Err(e) if is_pg_canceled(&e) => return Err(e),
            Err(_) => return Ok(Err("overlay_check_failed")),
        };
        let overlays: Vec<serde_json::Value> = {
            let base = registries.base().read();
            rows.into_iter()
                .filter_map(|row| {
                    let data: serde_json::Value = row.get(0);
                    let duplicate = data
                        .get("url")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|url| base.get_by_url(url).is_some());
                    (!duplicate).then_some(data)
                })
                .collect()
        };
        let loader = SearchParameterLoader::new(ctx.runner_fhir_version);
        let defs: Vec<SearchParameterDefinition> = overlays
            .iter()
            .filter_map(|data| loader.parse_resource(data).ok())
            .filter(|def| def.status == SearchParameterStatus::Active)
            .map(|mut def| {
                def.source = SearchParameterSource::Stored;
                def
            })
            .collect();
        let built = overlay_registry_from_defs(registries, &defs);
        registries.cache_authoritative(tenant_id, fingerprint, Arc::clone(&built));
        built
    };
    let guard = registry.read();
    Ok(Ok(single_registry_covers(
        &guard,
        &candidate.resource_type,
        candidate.param_name,
        candidate.field_name,
    )))
}

/// Resolves `candidate` on PostgreSQL inside an already-open read-only
/// `REPEATABLE READ` transaction so the completeness check, tenant overlay
/// check, bounded `search_index` probe, and subsequent resource query share
/// one MVCC snapshot.
///
/// Propagates `Err(e)` on statement cancellation (`QUERY_CANCELED`) or
/// savepoint lifecycle failure so the caller cancels/aborts the transaction
/// instead of multiplying statement budgets or running on an aborted tx.
#[cfg(feature = "postgres")]
pub(super) async fn resolve_pg_prefilter(
    tx: &tokio_postgres::Transaction<'_>,
    ctx: &PrefilterContext,
    tenant_id: &str,
    requested_fhir_version: Option<FhirVersion>,
    candidate: &TokenPrefilterCandidate,
) -> Result<PrefilterOutcome, tokio_postgres::Error> {
    let outcome =
        resolve_pg_prefilter_inner(tx, ctx, tenant_id, requested_fhir_version, candidate).await?;
    log_prefilter_outcome("postgres", tenant_id, candidate, &outcome);
    Ok(outcome)
}

#[cfg(feature = "postgres")]
async fn resolve_pg_prefilter_inner(
    tx: &tokio_postgres::Transaction<'_>,
    ctx: &PrefilterContext,
    tenant_id: &str,
    requested_fhir_version: Option<FhirVersion>,
    candidate: &TokenPrefilterCandidate,
) -> Result<PrefilterOutcome, tokio_postgres::Error> {
    if let Err(reason) = check_static_gates(ctx, requested_fhir_version, candidate) {
        return Ok(PrefilterOutcome::Fallback { reason });
    }

    // Wrap the catalog/index checks in a savepoint so an unexpected schema or
    // query error can never leave the outer READ ONLY transaction in an
    // aborted state. Uses raw SAVEPOINT SQL so callers can pass `&Transaction`
    // alongside other read-only helpers in the same snapshot.
    tx.batch_execute("SAVEPOINT __sof_prefilter").await?;

    let outcome = match resolve_pg_prefilter_in_savepoint(tx, ctx, tenant_id, candidate).await {
        Ok(outcome) => outcome,
        Err(err) => {
            let _ = tx
                .batch_execute(
                    "ROLLBACK TO SAVEPOINT __sof_prefilter; RELEASE SAVEPOINT __sof_prefilter",
                )
                .await;
            return Err(err);
        }
    };
    if matches!(outcome, PrefilterOutcome::Applied { .. }) {
        tx.batch_execute("RELEASE SAVEPOINT __sof_prefilter")
            .await?;
    } else {
        tx.batch_execute(
            "ROLLBACK TO SAVEPOINT __sof_prefilter; RELEASE SAVEPOINT __sof_prefilter",
        )
        .await?;
    }
    Ok(outcome)
}

#[cfg(feature = "postgres")]
async fn resolve_pg_prefilter_in_savepoint(
    tx: &tokio_postgres::Transaction<'_>,
    ctx: &PrefilterContext,
    tenant_id: &str,
    candidate: &TokenPrefilterCandidate,
) -> Result<PrefilterOutcome, tokio_postgres::Error> {
    // 1. Verify required tables exist (including the atomic `search_index_dirty`
    //    completeness ledger — fail closed if absent on an un-upgraded DB).
    let has_tables = match tx
        .query_one(
            "SELECT to_regclass('bulk_manifests') IS NOT NULL \
                AND to_regclass('search_index') IS NOT NULL \
                AND to_regclass('search_index_dirty') IS NOT NULL",
            &[],
        )
        .await
    {
        Ok(row) => row.get::<_, bool>(0),
        Err(e) if is_pg_canceled(&e) => return Err(e),
        Err(_) => {
            return Ok(PrefilterOutcome::Fallback {
                reason: "index_ledger_check_failed",
            });
        }
    };
    if !has_tables {
        return Ok(PrefilterOutcome::Fallback {
            reason: "index_ledger_unavailable",
        });
    }

    // 2. Check the atomic `search_index_dirty` ledger for any unindexed write,
    //    `clearOnly` wipe, offloaded write, historical `SearchParameter` churn,
    //    or incomplete extraction covering this tenant and resource type.
    let dirty: bool = match tx
        .query_one(
            "SELECT EXISTS ( \
               SELECT 1 FROM search_index_dirty \
               WHERE tenant_id = $1 AND resource_type IN ($2, '*') \
             )",
            &[&tenant_id, &candidate.resource_type],
        )
        .await
    {
        Ok(row) => row.get(0),
        Err(e) if is_pg_canceled(&e) => return Err(e),
        Err(_) => {
            return Ok(PrefilterOutcome::Fallback {
                reason: "index_ledger_check_failed",
            });
        }
    };
    if dirty {
        return Ok(PrefilterOutcome::Fallback {
            reason: "index_incomplete",
        });
    }

    // 3. Check for any in-flight bulk ingestion or pending deferred index
    //    rebuild covering this tenant and resource type.
    let pending: bool = match tx
        .query_one(
            "SELECT EXISTS ( \
               SELECT 1 FROM bulk_manifests \
               WHERE tenant_id = $1 \
                 AND ( \
                   status IN ('pending', 'processing') \
                   OR (index_pending AND (cardinality(index_pending_types) = 0 OR $2 = ANY(index_pending_types))) \
                 ) \
             )",
            &[&tenant_id, &candidate.resource_type],
        )
        .await
    {
        Ok(row) => row.get(0),
        Err(e) if is_pg_canceled(&e) => return Err(e),
        Err(_) => {
            return Ok(PrefilterOutcome::Fallback {
                reason: "bulk_manifests_check_failed",
            });
        }
    };
    if pending {
        return Ok(PrefilterOutcome::Fallback {
            reason: "index_pending",
        });
    }

    // 4. Check for an active or incomplete PostgreSQL `search_index` bulk
    //    index rebuild. Only `scope = 'search_index'` rows drop `search_index`
    //    value indexes; a deferred `patient_export_index` row only affects the
    //    patient-reference GIN index on `resources` and leaves `search_index`
    //    intact. Bookkeeping tables created by older binaries lack `scope`,
    //    and every row there belongs to `search_index`.
    //
    //    Check table existence first with a plain `to_regclass` probe so
    //    default deployments (where the table is lazily absent) never reference
    //    or lock `pg_attribute`.
    let has_deferred_table =
        match crate::backends::postgres::bulk_index_rebuild::deferred_indexes_table_exists(tx).await
        {
            Ok(exists) => exists,
            Err(e) if is_pg_canceled(&e) => return Err(e),
            Err(_) => {
                return Ok(PrefilterOutcome::Fallback {
                    reason: "reindex_check_failed",
                });
            }
        };
    if has_deferred_table {
        let has_scope_column =
            match crate::backends::postgres::bulk_index_rebuild::deferred_indexes_has_scope_column(
                tx,
            )
            .await
            {
                Ok(has_scope) => has_scope,
                Err(e) if is_pg_canceled(&e) => return Err(e),
                Err(_) => {
                    return Ok(PrefilterOutcome::Fallback {
                        reason: "reindex_check_failed",
                    });
                }
            };
        let reindex_check = if has_scope_column {
            tx.query_one(
                "SELECT EXISTS (
                     SELECT 1 FROM search_index_deferred_indexes
                     WHERE scope = $1
                 )",
                &[&crate::backends::postgres::bulk_index_rebuild::SCOPE_SEARCH_INDEX],
            )
            .await
        } else {
            tx.query_one(
                "SELECT EXISTS (SELECT 1 FROM search_index_deferred_indexes)",
                &[],
            )
            .await
        };
        let reindexing: bool = match reindex_check {
            Ok(row) => row.get(0),
            Err(e) if is_pg_canceled(&e) => return Err(e),
            Err(_) => {
                return Ok(PrefilterOutcome::Fallback {
                    reason: "reindex_check_failed",
                });
            }
        };
        if reindexing {
            return Ok(PrefilterOutcome::Fallback {
                reason: "reindex_active",
            });
        }
    }

    // 5. Verify tenant stored `SearchParameter` overlay directly inside this
    //    REPEATABLE READ snapshot (safe across multi-node deployments).
    match verify_pg_tenant_overlay(tx, ctx, tenant_id, candidate).await? {
        Ok(true) => {}
        Ok(false) => {
            return Ok(PrefilterOutcome::Fallback {
                reason: "param_not_indexed",
            });
        }
        Err(reason) => {
            return Ok(PrefilterOutcome::Fallback { reason });
        }
    }

    // 6. Bounded Index-Only probe on `idx_search_token_code`.
    let max_ids = ctx.max_ids();
    let limit = (max_ids + 1) as i64;
    let rows = match (candidate.codes.as_slice(), candidate.system.as_deref()) {
        ([single], Some(system)) => {
            tx.query(
                "SELECT resource_id FROM search_index \
                 WHERE tenant_id = $1 \
                   AND resource_type = $2 \
                   AND param_name = $3 \
                   AND value_token_code = $4 \
                   AND value_token_code IS NOT NULL \
                   AND value_token_system = $5 \
                 LIMIT $6",
                &[
                    &tenant_id,
                    &candidate.resource_type,
                    &candidate.param_name,
                    single,
                    &system,
                    &limit,
                ],
            )
            .await
        }
        ([single], None) => {
            tx.query(
                "SELECT resource_id FROM search_index \
                 WHERE tenant_id = $1 \
                   AND resource_type = $2 \
                   AND param_name = $3 \
                   AND value_token_code = $4 \
                   AND value_token_code IS NOT NULL \
                 LIMIT $5",
                &[
                    &tenant_id,
                    &candidate.resource_type,
                    &candidate.param_name,
                    single,
                    &limit,
                ],
            )
            .await
        }
        // A system is only ever extracted together with one code (form 1), so
        // a list never carries one.
        (codes, None) if !codes.is_empty() => {
            tx.query(
                "SELECT resource_id FROM search_index \
                 WHERE tenant_id = $1 \
                   AND resource_type = $2 \
                   AND param_name = $3 \
                   AND value_token_code = ANY($4::text[]) \
                   AND value_token_code IS NOT NULL \
                 LIMIT $5",
                &[
                    &tenant_id,
                    &candidate.resource_type,
                    &candidate.param_name,
                    &candidate.codes,
                    &limit,
                ],
            )
            .await
        }
        _ => {
            return Ok(PrefilterOutcome::Fallback {
                reason: "unsupported_candidate",
            });
        }
    };

    let rows = match rows {
        Ok(rows) => rows,
        Err(e) if is_pg_canceled(&e) => return Err(e),
        Err(_) => {
            return Ok(PrefilterOutcome::Fallback {
                reason: "probe_failed",
            });
        }
    };
    if rows.len() > max_ids {
        return Ok(PrefilterOutcome::Fallback {
            reason: "exceeded_cap",
        });
    }
    let mut ids: Vec<String> = rows.into_iter().map(|r| r.get::<_, String>(0)).collect();
    ids.sort();
    ids.dedup();
    Ok(PrefilterOutcome::Applied { ids })
}

#[cfg(feature = "sqlite")]
fn is_sqlite_interrupted(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(f, _) if f.code == rusqlite::ErrorCode::OperationInterrupted
    )
}

#[cfg(feature = "sqlite")]
fn verify_sqlite_tenant_overlay(
    conn: &rusqlite::Connection,
    ctx: &PrefilterContext,
    tenant_id: &str,
    candidate: &TokenPrefilterCandidate,
) -> Result<Result<bool, &'static str>, rusqlite::Error> {
    use sha2::{Digest, Sha256};

    let Some(registries) = ctx.registries.as_ref() else {
        return Ok(Err("registry_unavailable"));
    };
    let fp_res: rusqlite::Result<(i64, Option<String>)> = conn.query_row(
        "SELECT count(*), \
                group_concat(id || '@' || version_id || '@' || last_updated, ',') \
         FROM ( \
             SELECT id, version_id, last_updated \
             FROM resources \
             WHERE tenant_id = ?1 AND resource_type = 'SearchParameter' AND is_deleted = 0 \
             ORDER BY id \
         )",
        rusqlite::params![tenant_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    );
    let (count, concat) = match fp_res {
        Ok(pair) => pair,
        Err(e) if is_sqlite_interrupted(&e) => return Err(e),
        Err(_) => return Ok(Err("overlay_check_failed")),
    };
    if count == 0 {
        return Ok(Ok(true));
    }
    let mut hasher = Sha256::new();
    hasher.update(count.to_le_bytes());
    if let Some(s) = &concat {
        hasher.update(s.as_bytes());
    }
    let digest = format!("sqlite:{count}:{:x}", hasher.finalize());
    let registry = if let Some(cached) = registries.authoritative_cached(tenant_id, &digest) {
        cached
    } else {
        // Read directly on the already-held read-transaction connection so we
        // never check out a second pooled connection (avoiding self-deadlock on
        // `max_connections = 1`) and propagate interruption/read errors instead
        // of silently failing open to `base`.
        let raw_rows: rusqlite::Result<Vec<Vec<u8>>> = conn
            .prepare(
                "SELECT data FROM resources \
                 WHERE tenant_id = ?1 AND resource_type = 'SearchParameter' \
                   AND is_deleted = 0 \
                 ORDER BY id",
            )
            .and_then(|mut stmt| {
                stmt.query_map(rusqlite::params![tenant_id], |row| row.get::<_, Vec<u8>>(0))?
                    .collect()
            });
        let raw_rows = match raw_rows {
            Ok(rows) => rows,
            Err(e) if is_sqlite_interrupted(&e) => return Err(e),
            Err(_) => return Ok(Err("overlay_check_failed")),
        };
        let overlays: Vec<serde_json::Value> = {
            let base = registries.base().read();
            let mut out = Vec::new();
            for bytes in raw_rows {
                let Ok(data) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                    // Fail closed if a stored SearchParameter cannot be decoded.
                    return Ok(Err("overlay_check_failed"));
                };
                let duplicate = data
                    .get("url")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|url| base.get_by_url(url).is_some());
                if !duplicate {
                    out.push(data);
                }
            }
            out
        };
        let loader = SearchParameterLoader::new(ctx.runner_fhir_version);
        let defs: Vec<SearchParameterDefinition> = overlays
            .iter()
            .filter_map(|data| loader.parse_resource(data).ok())
            .filter(|def| def.status == SearchParameterStatus::Active)
            .map(|mut def| {
                def.source = SearchParameterSource::Stored;
                def
            })
            .collect();
        let built = overlay_registry_from_defs(registries, &defs);
        registries.cache_authoritative(tenant_id, digest, Arc::clone(&built));
        built
    };
    let guard = registry.read();
    Ok(Ok(single_registry_covers(
        &guard,
        &candidate.resource_type,
        candidate.param_name,
        candidate.field_name,
    )))
}

/// Resolves `candidate` on SQLite inside an already-open read transaction
/// (`BEGIN DEFERRED`) so the completeness check, tenant overlay check, bounded
/// `search_index` probe, and subsequent resource query share one snapshot.
///
/// Propagates `Err(e)` on `OperationInterrupted` so caller deadline/cancel
/// handling reports a timeout or abandonment immediately.
#[cfg(feature = "sqlite")]
pub(super) fn resolve_sqlite_prefilter(
    conn: &rusqlite::Connection,
    ctx: &PrefilterContext,
    tenant_id: &str,
    requested_fhir_version: Option<FhirVersion>,
    candidate: &TokenPrefilterCandidate,
) -> Result<PrefilterOutcome, rusqlite::Error> {
    let outcome =
        resolve_sqlite_prefilter_inner(conn, ctx, tenant_id, requested_fhir_version, candidate)?;
    log_prefilter_outcome("sqlite", tenant_id, candidate, &outcome);
    Ok(outcome)
}

#[cfg(feature = "sqlite")]
fn resolve_sqlite_prefilter_inner(
    conn: &rusqlite::Connection,
    ctx: &PrefilterContext,
    tenant_id: &str,
    requested_fhir_version: Option<FhirVersion>,
    candidate: &TokenPrefilterCandidate,
) -> Result<PrefilterOutcome, rusqlite::Error> {
    if let Err(reason) = check_static_gates(ctx, requested_fhir_version, candidate) {
        return Ok(PrefilterOutcome::Fallback { reason });
    }

    // 1. Verify required tables exist (`bulk_manifests`, `search_index`, and
    //    the atomic `search_index_dirty` ledger — fail closed if absent).
    let table_count: i64 = match conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master \
         WHERE type = 'table' AND name IN ('bulk_manifests', 'search_index', 'search_index_dirty')",
        [],
        |r| r.get(0),
    ) {
        Ok(v) => v,
        Err(e) if is_sqlite_interrupted(&e) => return Err(e),
        Err(_) => {
            return Ok(PrefilterOutcome::Fallback {
                reason: "index_ledger_check_failed",
            });
        }
    };
    if table_count < 3 {
        return Ok(PrefilterOutcome::Fallback {
            reason: "index_ledger_unavailable",
        });
    }

    // 2. Check the atomic `search_index_dirty` ledger.
    let dirty: bool = match conn.query_row(
        "SELECT EXISTS ( \
           SELECT 1 FROM search_index_dirty \
           WHERE tenant_id = ?1 AND resource_type IN (?2, '*') \
         )",
        rusqlite::params![tenant_id, candidate.resource_type],
        |r| r.get(0),
    ) {
        Ok(v) => v,
        Err(e) if is_sqlite_interrupted(&e) => return Err(e),
        Err(_) => {
            return Ok(PrefilterOutcome::Fallback {
                reason: "index_ledger_check_failed",
            });
        }
    };
    if dirty {
        return Ok(PrefilterOutcome::Fallback {
            reason: "index_incomplete",
        });
    }

    // 3. Check `bulk_manifests` for any in-flight or pending manifest.
    let pending: bool = match conn.query_row(
        "SELECT EXISTS ( \
           SELECT 1 FROM bulk_manifests \
           WHERE tenant_id = ?1 \
             AND (status IN ('pending', 'processing') OR index_pending = 1) \
         )",
        rusqlite::params![tenant_id],
        |r| r.get(0),
    ) {
        Ok(v) => v,
        Err(e) if is_sqlite_interrupted(&e) => return Err(e),
        Err(_) => {
            return Ok(PrefilterOutcome::Fallback {
                reason: "bulk_manifests_check_failed",
            });
        }
    };
    if pending {
        return Ok(PrefilterOutcome::Fallback {
            reason: "index_pending",
        });
    }

    // 4. Verify `idx_search_token` is present (dropped during SQLite bulk
    //    index rebuild windows).
    let has_token_index: bool = match conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_search_token')",
        [],
        |r| r.get(0),
    ) {
        Ok(v) => v,
        Err(e) if is_sqlite_interrupted(&e) => return Err(e),
        Err(_) => {
            return Ok(PrefilterOutcome::Fallback {
                reason: "reindex_check_failed",
            });
        }
    };
    if !has_token_index {
        return Ok(PrefilterOutcome::Fallback {
            reason: "reindex_active",
        });
    }

    // 5. Verify tenant stored `SearchParameter` overlay directly on this
    //    connection (never checking out a second connection from the pool).
    match verify_sqlite_tenant_overlay(conn, ctx, tenant_id, candidate)? {
        Ok(true) => {}
        Ok(false) => {
            return Ok(PrefilterOutcome::Fallback {
                reason: "param_not_indexed",
            });
        }
        Err(reason) => {
            return Ok(PrefilterOutcome::Fallback { reason });
        }
    }

    // 6. Bounded probe on `idx_search_token`.
    if candidate.codes.is_empty() {
        return Ok(PrefilterOutcome::Fallback {
            reason: "empty_codes",
        });
    }
    let max_ids = ctx.max_ids();
    let limit = (max_ids + 1) as i64;
    let code_placeholders: String = (0..candidate.codes.len())
        .map(|i| format!("?{}", 4 + i))
        .collect::<Vec<_>>()
        .join(", ");
    let code_pred = if candidate.codes.len() == 1 {
        "value_token_code = ?4".to_string()
    } else {
        format!("value_token_code IN ({code_placeholders})")
    };
    let next_slot = 4 + candidate.codes.len();
    let (sql, params_vec): (String, Vec<rusqlite::types::Value>) = match candidate.system.as_deref()
    {
        Some(system) => {
            let sql = format!(
                "SELECT resource_id FROM search_index \
                 WHERE tenant_id = ?1 \
                   AND resource_type = ?2 \
                   AND param_name = ?3 \
                   AND {code_pred} \
                   AND value_token_system = ?{next_slot} \
                   AND (value_token_system IS NOT NULL OR value_token_code IS NOT NULL) \
                 LIMIT ?{}",
                next_slot + 1
            );
            let mut p: Vec<rusqlite::types::Value> = vec![
                rusqlite::types::Value::Text(tenant_id.to_string()),
                rusqlite::types::Value::Text(candidate.resource_type.clone()),
                rusqlite::types::Value::Text(candidate.param_name.to_string()),
            ];
            for code in &candidate.codes {
                p.push(rusqlite::types::Value::Text(code.clone()));
            }
            p.push(rusqlite::types::Value::Text(system.to_string()));
            p.push(rusqlite::types::Value::Integer(limit));
            (sql, p)
        }
        None => {
            let sql = format!(
                "SELECT resource_id FROM search_index \
                 WHERE tenant_id = ?1 \
                   AND resource_type = ?2 \
                   AND param_name = ?3 \
                   AND {code_pred} \
                   AND (value_token_system IS NOT NULL OR value_token_code IS NOT NULL) \
                 LIMIT ?{next_slot}"
            );
            let mut p: Vec<rusqlite::types::Value> = vec![
                rusqlite::types::Value::Text(tenant_id.to_string()),
                rusqlite::types::Value::Text(candidate.resource_type.clone()),
                rusqlite::types::Value::Text(candidate.param_name.to_string()),
            ];
            for code in &candidate.codes {
                p.push(rusqlite::types::Value::Text(code.clone()));
            }
            p.push(rusqlite::types::Value::Integer(limit));
            (sql, p)
        }
    };
    let probe_result: rusqlite::Result<Vec<String>> = conn.prepare(&sql).and_then(|mut stmt| {
        stmt.query_map(rusqlite::params_from_iter(params_vec.iter()), |r| {
            r.get::<_, String>(0)
        })?
        .collect()
    });

    let mut ids = match probe_result {
        Ok(ids) => ids,
        Err(e) if is_sqlite_interrupted(&e) => return Err(e),
        Err(_) => {
            return Ok(PrefilterOutcome::Fallback {
                reason: "probe_failed",
            });
        }
    };
    if ids.len() > max_ids {
        return Ok(PrefilterOutcome::Fallback {
            reason: "exceeded_cap",
        });
    }
    ids.sort();
    ids.dedup();
    Ok(PrefilterOutcome::Applied { ids })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sof::compile_view::build_plan;
    use crate::sof::compiler::CompileTarget;
    use crate::sof::dialect::PgDialect;
    use serde_json::json;

    fn extract(view: serde_json::Value) -> Option<TokenPrefilterCandidate> {
        extract_with_or(view, false)
    }

    fn extract_with_or(
        view: serde_json::Value,
        allow_or_disjunction: bool,
    ) -> Option<TokenPrefilterCandidate> {
        let rt = view["resource"].as_str().unwrap().to_string();
        let (plan, constants) = build_plan(
            &view,
            &PgDialect,
            CompileTarget::Postgres,
            FhirVersion::default_enabled(),
        )
        .unwrap();
        extract_token_prefilter(&plan, &rt, &constants, allow_or_disjunction)
    }

    #[test]
    fn extracts_where_exists_code_and_optional_system() {
        let cand = extract(json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "where": [{"path": "code.coding.where(system = 'http://loinc.org' and code = '5905-5').exists()"}],
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        }))
        .expect("should extract");
        assert_eq!(cand.resource_type, "Observation");
        assert_eq!(cand.field_name, "code");
        assert_eq!(cand.param_name, "code");
        assert_eq!(cand.codes, vec!["5905-5".to_string()]);
        assert_eq!(cand.system.as_deref(), Some("http://loinc.org"));
    }

    #[test]
    fn extracts_pushed_down_first_coding_code_equality() {
        let cand = extract(json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "where": [{"path": "(code.coding.first().code) = '5905-5'"}],
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        }))
        .expect("should extract");
        assert_eq!(cand.param_name, "code");
        assert_eq!(cand.codes, vec!["5905-5".to_string()]);
        assert_eq!(cand.system, None);
    }

    #[test]
    fn extracts_pushed_down_in_list_or_disjunction() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "DiagnosticReport",
            "status": "active",
            "where": [{"path": "((code.coding.first().code) = '600-7' or (code.coding.first().code) = '580-1')"}],
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        });
        // Default-off path keeps base behaviour and does not extract OR disjunctions.
        assert!(
            extract_with_or(view.clone(), false).is_none(),
            "OR disjunction must stay off by default"
        );
        let cand = extract_with_or(view, true).expect("should extract multi-code OR disjunction");
        assert_eq!(cand.resource_type, "DiagnosticReport");
        assert_eq!(cand.field_name, "code");
        assert_eq!(cand.param_name, "code");
        assert_eq!(cand.codes, vec!["600-7".to_string(), "580-1".to_string()]);
        assert_eq!(cand.system, None);

        // Mixed field in OR must NOT extract even when opted in.
        let mixed = extract_with_or(
            json!({
                "resourceType": "Observation",
                "resource": "Observation",
                "status": "active",
                "where": [{"path": "((code.coding.first().code) = '600-7' or status = 'final')"}],
                "select": [{"column": [{"name": "id", "path": "id"}]}]
            }),
            true,
        );
        assert!(mixed.is_none(), "mixed OR must not extract: {mixed:?}");
    }

    #[test]
    fn skips_low_cardinality_negated_or_empty_predicates() {
        // Low-cardinality status / category / class are never prefiltered.
        for expr in [
            "status = 'final'",
            "category.coding.where(code = 'laboratory').exists()",
            "class.code = 'IMP'",
            "code.coding.where(code = '5905-5').empty()",
            "code.coding.where(code = '').exists()",
            "code.coding.where(code = 'a' or code = 'b').exists()",
            "(code.coding.first().code) != '5905-5'",
            "code.coding.code = '5905-5'",
        ] {
            let cand = extract(json!({
                "resourceType": "ViewDefinition",
                "resource": "Observation",
                "status": "active",
                "where": [{"path": expr}],
                "select": [{"column": [{"name": "id", "path": "id"}]}]
            }));
            assert!(cand.is_none(), "expected None for {expr}, got {cand:?}");
        }
    }

    #[test]
    fn expression_covers_field_handles_unions_and_substrings() {
        let clinical =
            "AllergyIntolerance.code | Condition.code | Observation.code | ServiceRequest.code";
        assert!(expression_covers_field(clinical, "Observation", "code"));
        assert!(expression_covers_field(clinical, "ServiceRequest", "code"));
        assert!(!expression_covers_field(clinical, "Encounter", "code"));
        // Must not match a deeper child expression as if it indexed the whole field.
        assert!(!expression_covers_field(
            "Observation.code.coding.where(system='http://local')",
            "Observation",
            "code"
        ));
        // Pipe / parens inside single-quoted string literals must be ignored.
        assert!(!expression_covers_field(
            "Observation.code.where(text = 'a | Observation.code')",
            "Observation",
            "code"
        ));
        assert!(expression_covers_field(
            "Condition.code.where(text = 'x\\'|()') | Observation.code",
            "Observation",
            "code"
        ));
    }

    #[test]
    fn extracts_vaccine_code_and_view_constants() {
        let cand = extract(json!({
            "resourceType": "ViewDefinition",
            "resource": "Immunization",
            "status": "active",
            "constant": [{"name": "cvx", "valueCode": "140"}],
            "where": [{"path": "vaccineCode.coding.where(code = %cvx).exists()"}],
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        }))
        .expect("should extract vaccineCode with constant");
        assert_eq!(cand.resource_type, "Immunization");
        assert_eq!(cand.field_name, "vaccineCode");
        assert_eq!(cand.param_name, "vaccine-code");
        assert_eq!(cand.codes, vec!["140".to_string()]);
        assert_eq!(cand.system, None);
    }

    #[test]
    fn static_gates_enforce_export_offload_version_and_base_registry() {
        use crate::search::{
            SearchParameterDefinition, SearchParameterSource, SearchParameterStatus,
        };

        let cand = TokenPrefilterCandidate {
            resource_type: "Observation".to_string(),
            field_name: "code",
            param_name: "code",
            codes: vec!["5905-5".to_string()],
            system: None,
        };

        // 1. export_mode -> fallback
        let exporting = PrefilterContext {
            runner_fhir_version: FhirVersion::default_enabled(),
            search_offloaded: false,
            export_mode: true,
            registries: None,
            multitable_prefilter: false,
        };
        assert_eq!(
            check_static_gates(&exporting, None, &cand),
            Err("export_mode")
        );

        // 2. search_offloaded -> fallback
        let offloaded = PrefilterContext {
            runner_fhir_version: FhirVersion::default_enabled(),
            search_offloaded: true,
            export_mode: false,
            registries: None,
            multitable_prefilter: false,
        };
        assert_eq!(
            check_static_gates(&offloaded, None, &cand),
            Err("search_offloaded")
        );

        // 3. missing registry -> fallback
        let no_reg = PrefilterContext::disabled(FhirVersion::default_enabled());
        assert_eq!(
            check_static_gates(&no_reg, None, &cand),
            Err("registry_unavailable")
        );

        // 4. Base covers Observation.code -> static gates pass (tenant overlay
        //    is checked in-snapshot by the backend resolver, never via pool).
        let registries = Arc::new(TenantSearchRegistries::new(Arc::new(|_| Some(Vec::new()))));
        {
            let mut base = registries.base().write();
            let mut def = SearchParameterDefinition::new(
                "http://hl7.org/fhir/SearchParameter/clinical-code",
                "code",
                SearchParamType::Token,
                "Condition.code | Observation.code",
            );
            def.base = vec!["Condition".to_string(), "Observation".to_string()];
            def.status = SearchParameterStatus::Active;
            def.source = SearchParameterSource::Embedded;
            base.register(def).unwrap();
        }
        let ok_ctx = PrefilterContext {
            runner_fhir_version: FhirVersion::default_enabled(),
            search_offloaded: false,
            export_mode: false,
            registries: Some(Arc::clone(&registries)),
            multitable_prefilter: false,
        };
        assert_eq!(check_static_gates(&ok_ctx, None, &cand), Ok(()));
        #[cfg(any(feature = "postgres", feature = "sqlite"))]
        {
            assert_eq!(ok_ctx.max_ids(), PREFILTER_MAX_IDS);
            let mut optin_ctx = ok_ctx.clone();
            optin_ctx.multitable_prefilter = true;
            assert_eq!(optin_ctx.max_ids(), PREFILTER_MAX_IDS_OPTIN);
        }
    }
}
