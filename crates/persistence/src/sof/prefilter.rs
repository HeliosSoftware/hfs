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
//! - Only selective clinical concept code fields (`code`, `vaccineCode`) with
//!   non-empty string equality literals are eligible; low-cardinality token
//!   fields (`status`, `category`, `class`, `gender`, …) are excluded so
//!   unselective filters never pay index-probe overhead.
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
//!   5. The bounded `search_index` probe (`LIMIT PREFILTER_MAX_IDS + 1`)
//!      returns at most [`PREFILTER_MAX_IDS`] rows; larger candidate sets fall
//!      back to the full scan so common codes keep full parallel scan speed.
//!
//! Every eligible view records which path executed (`search_index_prefilter` or
//! `full_scan_fallback` with an explicit `reason`) in structured logs.

use std::sync::Arc;

use helios_fhir::FhirVersion;
use helios_fhir::search::types::SearchParamType;

use crate::search::{SearchParameterRegistry, TenantSearchRegistries};

use super::ir::{BinOp, LitValue, PathStep, PlanNode, SqlExpr};

/// Maximum number of `search_index` rows a prefilter probe may collect before
/// falling back to a full table scan. Keeping this tight ensures common codes
/// (e.g. 10% of Observations) never trade a parallel sequential scan for tens
/// of thousands of random primary-key probes.
pub(super) const PREFILTER_MAX_IDS: usize = 2_000;

/// A selective clinical token/code equality extracted from a ViewDefinition's
/// top-level `where` predicates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TokenPrefilterCandidate {
    pub resource_type: String,
    /// Root FHIR field name on the resource (e.g. `"code"` or `"vaccineCode"`).
    pub field_name: &'static str,
    /// Standard FHIR SearchParameter code (e.g. `"code"` or `"vaccine-code"`).
    pub param_name: &'static str,
    /// Non-empty token code value to match against `search_index.value_token_code`.
    pub code: String,
    /// Optional non-empty token system value proven to come from the same
    /// `Coding` element as `code`.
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
    pub(crate) registries: Option<Arc<TenantSearchRegistries>>,
}

impl PrefilterContext {
    #[allow(dead_code)] // used in unit tests and non-registry harnesses
    pub(crate) fn disabled(runner_fhir_version: FhirVersion) -> Self {
        Self {
            runner_fhir_version,
            search_offloaded: false,
            registries: None,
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
                "index_pending" | "reindex_active" | "search_offloaded"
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

/// Extracts a selective clinical token prefilter candidate from a compiled
/// ViewDefinition plan, if one exists in its top-level `where` filters.
pub(super) fn extract_token_prefilter(
    plan: &PlanNode,
    resource_type: &str,
    constants: &[LitValue],
) -> Option<TokenPrefilterCandidate> {
    match plan {
        PlanNode::Union(branches) => {
            let first = branches
                .first()
                .and_then(|b| extract_from_branch(b, resource_type, constants))?;
            if branches[1..]
                .iter()
                .all(|b| extract_from_branch(b, resource_type, constants).as_ref() == Some(&first))
            {
                Some(first)
            } else {
                None
            }
        }
        other => extract_from_branch(other, resource_type, constants),
    }
}

fn extract_from_branch(
    node: &PlanNode,
    resource_type: &str,
    constants: &[LitValue],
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
            if let Some(cand) = match_conjunct(conj, resource_type, constants) {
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
                code,
                system,
            })
        }

        // Form 2: `(code.coding.first().code) = 'X'`, `code.coding.code = 'X'`,
        // or `code.code = 'X'` (including predicates pushed down from SQL WHERE).
        SqlExpr::BinOp {
            op: BinOp::Eq,
            lhs,
            rhs,
        } => {
            let (path_expr, val) = match (
                resolve_non_empty_string(rhs, constants),
                resolve_non_empty_string(lhs, constants),
            ) {
                (Some(val), _) => (lhs.as_ref(), val),
                (_, Some(val)) => (rhs.as_ref(), val),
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
                    PathStep::Field(leaf),
                ] if c == "coding" && leaf == "code" => selective_code_param(f)?,
                [
                    PathStep::Field(f),
                    PathStep::Field(c),
                    PathStep::Index(_),
                    PathStep::Field(leaf),
                ] if c == "coding" && leaf == "code" => selective_code_param(f)?,
                [PathStep::Field(f), PathStep::Field(leaf)] if leaf == "code" => {
                    selective_code_param(f)?
                }
                _ => return None,
            };
            Some(TokenPrefilterCandidate {
                resource_type: resource_type.to_string(),
                field_name,
                param_name,
                code: val.to_string(),
                system: None,
            })
        }

        _ => None,
    }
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
/// whitespace).
pub(super) fn expression_covers_field(
    expression: &str,
    resource_type: &str,
    field_name: &str,
) -> bool {
    let target = format!("{resource_type}.{field_name}");
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in expression.char_indices() {
        match ch {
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
    expression[start..].trim() == target
}

/// Verifies pre-DB static gates (`search_offloaded`, FHIR version match, and
/// both base + tenant `SearchParameterRegistry` coverage). Returns `Ok(())` if
/// the DB-level completeness check and bounded probe may run, or `Err(reason)`
/// for immediate full-scan fallback.
pub(super) fn check_static_gates(
    ctx: &PrefilterContext,
    tenant_id: &str,
    requested_fhir_version: Option<FhirVersion>,
    candidate: &TokenPrefilterCandidate,
) -> Result<(), &'static str> {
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
    let tenant_reg = registries.for_tenant(tenant_id);
    let tenant_ok = {
        let guard = tenant_reg.read();
        single_registry_covers(
            &guard,
            &candidate.resource_type,
            candidate.param_name,
            candidate.field_name,
        )
    };
    if !tenant_ok {
        return Err("param_not_indexed");
    }
    Ok(())
}

/// Resolves `candidate` on PostgreSQL inside an already-open read-only
/// `REPEATABLE READ` transaction so the completeness check, bounded
/// `search_index` probe, and subsequent resource query share one MVCC snapshot.
#[cfg(feature = "postgres")]
pub(super) async fn resolve_pg_prefilter(
    tx: &tokio_postgres::Transaction<'_>,
    ctx: &PrefilterContext,
    tenant_id: &str,
    requested_fhir_version: Option<FhirVersion>,
    candidate: &TokenPrefilterCandidate,
) -> PrefilterOutcome {
    let outcome =
        resolve_pg_prefilter_inner(tx, ctx, tenant_id, requested_fhir_version, candidate).await;
    log_prefilter_outcome("postgres", tenant_id, candidate, &outcome);
    outcome
}

#[cfg(feature = "postgres")]
async fn resolve_pg_prefilter_inner(
    tx: &tokio_postgres::Transaction<'_>,
    ctx: &PrefilterContext,
    tenant_id: &str,
    requested_fhir_version: Option<FhirVersion>,
    candidate: &TokenPrefilterCandidate,
) -> PrefilterOutcome {
    if let Err(reason) = check_static_gates(ctx, tenant_id, requested_fhir_version, candidate) {
        return PrefilterOutcome::Fallback { reason };
    }

    // Wrap the catalog/index checks in a savepoint so an unexpected schema or
    // query error can never leave the outer READ ONLY transaction in an
    // aborted state. Uses raw SAVEPOINT SQL so callers can pass `&Transaction`
    // alongside other read-only helpers in the same snapshot.
    if tx.batch_execute("SAVEPOINT __sof_prefilter").await.is_err() {
        return PrefilterOutcome::Fallback {
            reason: "savepoint_failed",
        };
    }

    let outcome = resolve_pg_prefilter_in_savepoint(tx, tenant_id, candidate).await;
    if matches!(outcome, PrefilterOutcome::Applied { .. }) {
        if tx
            .batch_execute("RELEASE SAVEPOINT __sof_prefilter")
            .await
            .is_err()
        {
            let _ = tx
                .batch_execute(
                    "ROLLBACK TO SAVEPOINT __sof_prefilter; RELEASE SAVEPOINT __sof_prefilter",
                )
                .await;
            return PrefilterOutcome::Fallback {
                reason: "savepoint_commit_failed",
            };
        }
    } else {
        let _ = tx
            .batch_execute(
                "ROLLBACK TO SAVEPOINT __sof_prefilter; RELEASE SAVEPOINT __sof_prefilter",
            )
            .await;
    }
    outcome
}

#[cfg(feature = "postgres")]
async fn resolve_pg_prefilter_in_savepoint(
    tx: &tokio_postgres::Transaction<'_>,
    tenant_id: &str,
    candidate: &TokenPrefilterCandidate,
) -> PrefilterOutcome {
    // 1. Check for any in-flight bulk ingestion or pending deferred index
    //    rebuild covering this tenant and resource type.
    let has_tables = match tx
        .query_one(
            "SELECT to_regclass('bulk_manifests') IS NOT NULL \
                AND to_regclass('search_index') IS NOT NULL",
            &[],
        )
        .await
    {
        Ok(row) => row.get::<_, bool>(0),
        Err(_) => {
            return PrefilterOutcome::Fallback {
                reason: "bulk_manifests_check_failed",
            };
        }
    };
    if !has_tables {
        return PrefilterOutcome::Fallback {
            reason: "bulk_manifests_unavailable",
        };
    }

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
        Err(_) => {
            return PrefilterOutcome::Fallback {
                reason: "bulk_manifests_check_failed",
            };
        }
    };
    if pending {
        return PrefilterOutcome::Fallback {
            reason: "index_pending",
        };
    }

    // 2. Check for an active or incomplete PostgreSQL bulk index rebuild.
    let has_deferred_table = match tx
        .query_one(
            "SELECT to_regclass('search_index_deferred_indexes') IS NOT NULL",
            &[],
        )
        .await
    {
        Ok(row) => row.get::<_, bool>(0),
        Err(_) => {
            return PrefilterOutcome::Fallback {
                reason: "reindex_check_failed",
            };
        }
    };
    if has_deferred_table {
        let reindexing: bool = match tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM search_index_deferred_indexes)",
                &[],
            )
            .await
        {
            Ok(row) => row.get(0),
            Err(_) => {
                return PrefilterOutcome::Fallback {
                    reason: "reindex_check_failed",
                };
            }
        };
        if reindexing {
            return PrefilterOutcome::Fallback {
                reason: "reindex_active",
            };
        }
    }

    // 3. Bounded Index-Only probe on `idx_search_token_code`.
    let limit = (PREFILTER_MAX_IDS + 1) as i64;
    let rows = match candidate.system.as_deref() {
        Some(system) => {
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
                    &candidate.code,
                    &system,
                    &limit,
                ],
            )
            .await
        }
        None => {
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
                    &candidate.code,
                    &limit,
                ],
            )
            .await
        }
    };

    let rows = match rows {
        Ok(rows) => rows,
        Err(_) => {
            return PrefilterOutcome::Fallback {
                reason: "probe_failed",
            };
        }
    };
    if rows.len() > PREFILTER_MAX_IDS {
        return PrefilterOutcome::Fallback {
            reason: "exceeded_cap",
        };
    }
    let mut ids: Vec<String> = rows.into_iter().map(|r| r.get::<_, String>(0)).collect();
    ids.sort();
    ids.dedup();
    PrefilterOutcome::Applied { ids }
}

/// Resolves `candidate` on SQLite inside an already-open read transaction
/// (`BEGIN DEFERRED`) so the completeness check, bounded `search_index` probe,
/// and subsequent resource query share one snapshot.
#[cfg(feature = "sqlite")]
pub(super) fn resolve_sqlite_prefilter(
    conn: &rusqlite::Connection,
    ctx: &PrefilterContext,
    tenant_id: &str,
    requested_fhir_version: Option<FhirVersion>,
    candidate: &TokenPrefilterCandidate,
) -> PrefilterOutcome {
    let outcome =
        resolve_sqlite_prefilter_inner(conn, ctx, tenant_id, requested_fhir_version, candidate);
    log_prefilter_outcome("sqlite", tenant_id, candidate, &outcome);
    outcome
}

#[cfg(feature = "sqlite")]
fn resolve_sqlite_prefilter_inner(
    conn: &rusqlite::Connection,
    ctx: &PrefilterContext,
    tenant_id: &str,
    requested_fhir_version: Option<FhirVersion>,
    candidate: &TokenPrefilterCandidate,
) -> PrefilterOutcome {
    if let Err(reason) = check_static_gates(ctx, tenant_id, requested_fhir_version, candidate) {
        return PrefilterOutcome::Fallback { reason };
    }

    // 1. Verify `bulk_manifests` exists and has no pending/in-flight manifest.
    let has_bulk_manifests: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'bulk_manifests')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_bulk_manifests {
        return PrefilterOutcome::Fallback {
            reason: "bulk_manifests_unavailable",
        };
    }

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
        Err(_) => {
            return PrefilterOutcome::Fallback {
                reason: "bulk_manifests_check_failed",
            };
        }
    };
    if pending {
        return PrefilterOutcome::Fallback {
            reason: "index_pending",
        };
    }

    // 2. Verify `idx_search_token` is present (dropped during SQLite bulk
    //    index rebuild windows).
    let has_token_index: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_search_token')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_token_index {
        return PrefilterOutcome::Fallback {
            reason: "reindex_active",
        };
    }

    // 3. Bounded probe on `idx_search_token`.
    let limit = (PREFILTER_MAX_IDS + 1) as i64;
    let probe_result: rusqlite::Result<Vec<String>> = match candidate.system.as_deref() {
        Some(system) => conn
            .prepare(
                "SELECT resource_id FROM search_index \
                 WHERE tenant_id = ?1 \
                   AND resource_type = ?2 \
                   AND param_name = ?3 \
                   AND value_token_code = ?4 \
                   AND value_token_system = ?5 \
                   AND (value_token_system IS NOT NULL OR value_token_code IS NOT NULL) \
                 LIMIT ?6",
            )
            .and_then(|mut stmt| {
                stmt.query_map(
                    rusqlite::params![
                        tenant_id,
                        candidate.resource_type,
                        candidate.param_name,
                        candidate.code,
                        system,
                        limit,
                    ],
                    |r| r.get::<_, String>(0),
                )?
                .collect()
            }),
        None => conn
            .prepare(
                "SELECT resource_id FROM search_index \
                 WHERE tenant_id = ?1 \
                   AND resource_type = ?2 \
                   AND param_name = ?3 \
                   AND value_token_code = ?4 \
                   AND (value_token_system IS NOT NULL OR value_token_code IS NOT NULL) \
                 LIMIT ?5",
            )
            .and_then(|mut stmt| {
                stmt.query_map(
                    rusqlite::params![
                        tenant_id,
                        candidate.resource_type,
                        candidate.param_name,
                        candidate.code,
                        limit,
                    ],
                    |r| r.get::<_, String>(0),
                )?
                .collect()
            }),
    };

    let mut ids = match probe_result {
        Ok(ids) => ids,
        Err(_) => {
            return PrefilterOutcome::Fallback {
                reason: "probe_failed",
            };
        }
    };
    if ids.len() > PREFILTER_MAX_IDS {
        return PrefilterOutcome::Fallback {
            reason: "exceeded_cap",
        };
    }
    ids.sort();
    ids.dedup();
    PrefilterOutcome::Applied { ids }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sof::compile_view::build_plan;
    use crate::sof::compiler::CompileTarget;
    use crate::sof::dialect::PgDialect;
    use serde_json::json;

    fn extract(view: serde_json::Value) -> Option<TokenPrefilterCandidate> {
        let rt = view["resource"].as_str().unwrap().to_string();
        let (plan, constants) = build_plan(
            &view,
            &PgDialect,
            CompileTarget::Postgres,
            FhirVersion::default_enabled(),
        )
        .unwrap();
        extract_token_prefilter(&plan, &rt, &constants)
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
        assert_eq!(cand.code, "5905-5");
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
        assert_eq!(cand.code, "5905-5");
        assert_eq!(cand.system, None);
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
        assert_eq!(cand.code, "140");
        assert_eq!(cand.system, None);
    }

    #[test]
    fn static_gates_enforce_offload_version_and_base_plus_tenant_registry() {
        use crate::search::{
            SearchParameterDefinition, SearchParameterSource, SearchParameterStatus,
        };

        let cand = TokenPrefilterCandidate {
            resource_type: "Observation".to_string(),
            field_name: "code",
            param_name: "code",
            code: "5905-5".to_string(),
            system: None,
        };

        // 1. search_offloaded -> fallback
        let offloaded = PrefilterContext {
            runner_fhir_version: FhirVersion::default_enabled(),
            search_offloaded: true,
            registries: None,
        };
        assert_eq!(
            check_static_gates(&offloaded, "t1", None, &cand),
            Err("search_offloaded")
        );

        // 2. missing registry -> fallback
        let no_reg = PrefilterContext::disabled(FhirVersion::default_enabled());
        assert_eq!(
            check_static_gates(&no_reg, "t1", None, &cand),
            Err("registry_unavailable")
        );

        // 3. Base covers Observation.code, tenant does not shadow -> Ok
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
            registries: Some(Arc::clone(&registries)),
        };
        assert_eq!(check_static_gates(&ok_ctx, "t1", None, &cand), Ok(()));

        // 4. Tenant shadows Observation.code with a narrower expression -> fallback
        let shadowed = Arc::new(TenantSearchRegistries::new(Arc::new(|tenant| {
            if tenant == "t-shadow" {
                let mut def = SearchParameterDefinition::new(
                    "http://example.org/SearchParameter/custom-obs-code",
                    "code",
                    SearchParamType::Token,
                    "Observation.code.coding.where(system='http://custom')",
                );
                def.base = vec!["Observation".to_string()];
                def.status = SearchParameterStatus::Active;
                def.source = SearchParameterSource::Stored;
                Some(vec![def])
            } else {
                Some(Vec::new())
            }
        })));
        {
            let mut base = shadowed.base().write();
            let mut def = SearchParameterDefinition::new(
                "http://hl7.org/fhir/SearchParameter/clinical-code",
                "code",
                SearchParamType::Token,
                "Observation.code",
            );
            def.base = vec!["Observation".to_string()];
            def.status = SearchParameterStatus::Active;
            def.source = SearchParameterSource::Embedded;
            base.register(def).unwrap();
        }
        let shadow_ctx = PrefilterContext {
            runner_fhir_version: FhirVersion::default_enabled(),
            search_offloaded: false,
            registries: Some(shadowed),
        };
        assert_eq!(
            check_static_gates(&shadow_ctx, "t-shadow", None, &cand),
            Err("param_not_indexed")
        );
        assert_eq!(
            check_static_gates(&shadow_ctx, "t-normal", None, &cand),
            Ok(())
        );
    }
}
