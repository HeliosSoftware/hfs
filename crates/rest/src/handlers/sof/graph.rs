//! Two-phase dependency-graph resolver and executor, shared by `$sql-run`
//! ([`super::sqlquery`]) and `$sql-export`
//! ([`super::export`] / [`crate::export::in_memory`]).
//!
//! A SQLQuery or SQLView Library names its table sources through
//! `relatedArtifact[type=depends-on]` entries. Before this module existed,
//! only the subject's *direct* dependencies were resolved, and every one had
//! to be a leaf ViewDefinition. A SQLView Library's own SQL result can now
//! serve as a table source for whoever depends on it, so the dependency
//! graph can be several levels deep (`SQLQuery -> SQLView -> SQLView ->
//! ViewDefinition`, etc.) — see design #567.
//!
//! Resolution happens in two phases:
//!
//! - **Phase 1 — plan** ([`build_plan`]): walk the graph iteratively (no
//!   recursion in the Rust call stack), fetching every artifact but running
//!   no SQL. Nodes are deduped by canonical URL, so a dependency shared by
//!   two branches (a diamond) is only visited once. Detects cycles, depth
//!   overflow (fixed at [`MAX_GRAPH_DEPTH`]), unresolvable URLs, artifacts of
//!   the wrong type, SQLView artifacts that violate the profile's
//!   `parameter 0..0` constraint, and label collisions. Every structural
//!   error found is collected — nothing is executed until the whole graph
//!   has been checked — and returned together. The node limit
//!   (`sof_sqlquery_max_vds`, [`SubjectNode::max_nodes`]) is the exception:
//!   the walk stops at the first node past it, before fetching anything
//!   further, returning the errors found so far plus [`check_max_nodes`]'s
//!   error. On success, produces a
//!   [`GraphPlan`] whose nodes are topologically ordered (leaves first).
//! - **Phase 2 — execution** ([`execute_plan`]): runs the plan and the
//!   subject's own SQL. On a backend that speaks SQL (SQLite, PostgreSQL) the
//!   whole plan is handed to the runner, which runs it as one read-only
//!   statement inside the primary database: each leaf ViewDefinition and
//!   SQLView is a common table expression, and nothing is materialized
//!   (#2902). On a backend with no SQL engine (MongoDB, S3) the plan's nodes
//!   are materialized in order into an embedded per-request SQLite — leaf
//!   ViewDefinitions via the wired `SofRunner`, interior SQLView nodes by
//!   running their own (already-validated) SQL against the tables
//!   materialized so far — and the subject's SQL runs there. Either way a
//!   node shared by multiple edges exists once, and each edge's
//!   `relatedArtifact.label` is a name for it in whichever SQL references it.
//!
//! [`build_plan`] takes its artifact source through the [`ArtifactFetcher`]
//! trait, so it is fully testable without HTTP or a real storage backend —
//! see the `#[cfg(test)]` module below.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::{Stream, StreamExt as _};
use helios_auth::Principal;
use helios_persistence::core::search::SearchProvider;
use helios_persistence::core::sof_runner::{
    NativeRelation, NativeRelationSource, NativeSqlQuery, PeekOrder, RowStream, SofError,
    SofRunner, ViewFilters, ViewSlice,
};
use helios_persistence::tenant::TenantContext;
use helios_sof::sqlquery::engine::ColumnSchema;
use helios_sof::sqlquery::{
    BoundParam, DependencyKind, DependsOnView, InMemorySqlEngine, NativeDialect, QueryResult,
    SqlQueryError, TableSchema, TerminologyKind, TerminologyRelation, duplicate_label_message,
    project_view_definition, push_down_view_definition, pushable_predicates_for_dialect,
    referenced_columns_by_table, unreadable_label_refusal,
};
use serde_json::{Value, json};
use tracing::{debug, warn};

use super::references::{StoredArtifact, canonical_matches, resolve_stored_artifact};
use super::sqlquery::{sqlquery_err_to_rest, validate_select_only};
use super::subject::{SubjectKind, classify_subject};
use crate::error::RestError;
use crate::state::AppState;

/// Maximum depth of the dependency graph, the subject's own direct
/// dependencies counting as depth 1. Fixed per design #567 — not
/// configurable; raising it, if ever needed, is a one-line change here.
pub(crate) const MAX_GRAPH_DEPTH: usize = 16;

/// Resource kinds this resolver accepts as a dependency
/// (`relatedArtifact.resource`), from either storage or the inline `context`
/// list — the check applies identically after the fetch, regardless of
/// origin (design #568). A SQLQuery Library may only be an operation
/// *subject*, never a dependency of something else, so it is deliberately
/// absent here. Extend this list — not the `match` in [`build_plan`] — when
/// the spec adds further artifact kinds (e.g. terminology) as legal
/// dependencies.
const ACCEPTED_DEPENDENCY_KINDS: [SubjectKind; 2] =
    [SubjectKind::ViewDefinition, SubjectKind::SqlView];

// ============================================================================
// Plan types
// ============================================================================

/// One dependency edge: the label a consumer's SQL selects from, and the
/// internal table name of the node it resolves to.
///
/// The label is per-edge (the same node may be referenced under different
/// labels by different consumers, or the same label by several), while the
/// internal name identifies the node itself. See the module docs.
#[derive(Debug, Clone)]
pub(crate) struct Edge {
    /// The SQL identifier this edge's consumer selects from
    /// (`relatedArtifact.label`).
    pub label: String,
    /// The canonical internal table name the referenced node was
    /// materialized under.
    pub target_internal_name: String,
}

/// One node in the resolved, topologically-ordered plan (leaves first). Does
/// not include the subject itself — the subject's own SQL and dependency
/// edges are carried separately (see [`GraphPlan::subject_edges`]) since the
/// subject is never itself a dependency of anything.
#[derive(Debug, Clone)]
pub(crate) enum PlanNode {
    /// A leaf ViewDefinition, materialized via the wired `SofRunner`.
    Leaf {
        /// Canonical internal table name this node's rows are stored under.
        internal_name: String,
        /// The resolved ViewDefinition JSON.
        view: Value,
    },
    /// An interior SQLView Library: a query whose result becomes a table for
    /// whichever node(s) reference it.
    SqlView {
        /// Canonical internal table name this node's result is stored under.
        internal_name: String,
        /// The validated (SELECT-only) SQL text.
        sql: String,
        /// This node's own `depends-on` edges, resolved.
        edges: Vec<Edge>,
        /// The Library's `name`, or its canonical URL when it has none —
        /// how an error (see [`SqlQueryError::DependencyRowCapExceeded`])
        /// names this node. Not used for resolution.
        name: String,
    },
    /// A `ValueSet` or `ConceptMap` dependency (#1824): a leaf whose rows were
    /// read in Phase 1 (from the persisted table, or from the terminology
    /// server), so Phase 2 — including the `$sql-export` worker, which has no
    /// storage access — only copies them into the engine.
    Terminology {
        /// Canonical internal table name this node's rows are stored under.
        internal_name: String,
        /// The flattened relation.
        relation: TerminologyRelation,
        /// The dependency's canonical URL, for error messages.
        name: String,
    },
}

/// Where the definition of a ViewDefinition or Library dependency came from.
/// An audit event records it (see [`super::authz::authorize_reads`]), so a
/// reader can tell a run whose definitions were all stored from one the
/// request partly supplied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DependencyOrigin {
    /// Read from storage.
    Stored {
        /// The version read, as `{type}/{id}/_history/{versionId}`; `None`
        /// when the backend reported no version.
        version: Option<String>,
    },
    /// Taken from the request's inline `context`, which storage had nothing
    /// for.
    Context {
        /// `sha256:` and the hex SHA-256 of the entry as compact JSON.
        digest: String,
    },
}

/// The output of Phase 1: a topologically-ordered (leaves first) dependency
/// graph, ready for Phase 2 execution.
#[derive(Debug, Clone)]
pub(crate) struct GraphPlan {
    /// Every dependency node, in materialization order.
    pub nodes: Vec<PlanNode>,
    /// The origin of each ViewDefinition and Library the walk fetched, in
    /// fetch order. A terminology dependency has none.
    pub dependencies: Vec<DependencyOrigin>,
    /// The subject's own `depends-on` edges, resolved the same way as any
    /// interior node's.
    pub subject_edges: Vec<Edge>,
}

impl GraphPlan {
    /// Total number of dependency nodes in the plan — what
    /// `sof_sqlquery_max_vds` bounds (the whole graph, not just the
    /// subject's direct dependencies).
    pub(crate) fn node_count(&self) -> usize {
        self.nodes.len()
    }
}

/// Describes the operation's subject for [`build_plan`]. A ViewDefinition
/// subject never reaches the resolver — it has no dependency graph to walk.
pub(crate) struct SubjectNode<'a> {
    /// Canonical identity used to detect a dependency cycling back to the
    /// subject itself. `None` when the subject was supplied inline
    /// (`subjectResource`) and carries no `url`; such a subject can still
    /// appear in a cycle among its *descendants*, just not one that closes
    /// back on the subject by name.
    pub identity: Option<&'a str>,
    /// Whether the subject is a SQLView Library. SQLView profiles Library
    /// with `parameter 0..0`; a SQLView subject that itself declares
    /// parameters is a Phase 1 structural error, exactly like an interior
    /// SQLView node that does.
    pub is_sql_view: bool,
    /// Whether `Library.parameter` is empty on the subject. Only consulted
    /// when `is_sql_view` is `true`.
    pub parameters_empty: bool,
    /// The SQL database the storage backend runs Library SQL in, when it
    /// has one: it decides which `content` attachment of each SQL View is
    /// read and the dialect its SQL is parsed in.
    pub native_sql: Option<NativeDialect>,
    /// The subject's own `depends-on` edges.
    pub depends_on: &'a [DependsOnView],
    /// The most `relatedArtifact` depends-on entries any one Library in the
    /// walk may declare (the subject's and each SQLView's), checked before
    /// that Library's dependencies are fetched. Callers pass
    /// `input_limits::max_depends_on(sof_sqlquery_max_vds)`.
    pub max_depends_on: usize,
    /// The most dependency nodes (`sof_sqlquery_max_vds`) the walk may
    /// resolve. The walk stops at the first node past it, before fetching
    /// anything further, with [`check_max_nodes`]'s error. Callers pass
    /// `sof_sqlquery_max_vds`.
    pub max_nodes: usize,
}

// ============================================================================
// Artifact fetching
// ============================================================================

/// Fetches a dependency artifact by canonical URL. Implemented against
/// storage for real requests ([`StorageArtifactFetcher`]) and against a fixed
/// in-memory map for this module's own dry unit tests.
#[async_trait]
pub(crate) trait ArtifactFetcher: Send + Sync {
    /// Resolves `url` to the stored artifact and the version read.
    /// `Err(RestError::NotFound { .. })` means nothing at that URL matches;
    /// any other `Err` is an infrastructure fault that aborts resolution
    /// immediately rather than being aggregated with structural errors.
    async fn fetch(&self, url: &str) -> Result<StoredArtifact, RestError>;

    /// Resolves `url` as a terminology dependency (a `ValueSet` or
    /// `ConceptMap`, #1824) once [`Self::fetch`] and the inline `context`
    /// found no ViewDefinition or Library there. `Ok(None)` means it is not
    /// terminology either.
    async fn fetch_terminology(
        &self,
        _url: &str,
    ) -> Result<Option<TerminologyRelation>, RestError> {
        Ok(None)
    }
}

/// Storage-backed [`ArtifactFetcher`] used by the real HTTP handlers.
///
/// A dependency URL may name either a leaf ViewDefinition or an interior
/// SQLView Library, and neither URL form says which, so both resource types
/// are tried — ViewDefinition first, since it is the more common dependency
/// (mirrors [`super::subject::resolve_subject`]'s own dual-type lookup for
/// the subject itself).
pub(crate) struct StorageArtifactFetcher<'a, S> {
    state: &'a AppState<S>,
    tenant: &'a TenantContext,
    /// The token a terminology dependency is resolved for, and the operation
    /// it is resolved by (see [`Self::reading_as`]).
    reader: Option<(&'a Principal, &'static str)>,
}

impl<'a, S> StorageArtifactFetcher<'a, S> {
    /// Builds a fetcher scoped to one request's state and tenant.
    pub(crate) fn new(state: &'a AppState<S>, tenant: &'a TenantContext) -> Self {
        Self {
            state,
            tenant,
            reader: None,
        }
    }

    /// Resolves terminology dependencies for `principal` only when it may
    /// read one ([`super::authz::check_terminology_reachable`]): otherwise
    /// `operation` is refused before the persisted table or the terminology
    /// server is consulted.
    pub(crate) fn reading_as(
        mut self,
        principal: Option<&'a Principal>,
        operation: &'static str,
    ) -> Self {
        self.reader = principal.map(|principal| (principal, operation));
        self
    }
}

#[async_trait]
impl<S> ArtifactFetcher for StorageArtifactFetcher<'_, S>
where
    S: SearchProvider + Send + Sync + 'static,
{
    async fn fetch(&self, url: &str) -> Result<StoredArtifact, RestError> {
        match resolve_stored_artifact(self.state, self.tenant, "ViewDefinition", url).await {
            Ok(v) => Ok(v),
            Err(RestError::NotFound { .. }) => {
                resolve_stored_artifact(self.state, self.tenant, "Library", url).await
            }
            Err(other) => Err(other),
        }
    }

    async fn fetch_terminology(&self, url: &str) -> Result<Option<TerminologyRelation>, RestError> {
        if let Some((principal, operation)) = self.reader {
            super::authz::check_terminology_reachable(Some(principal), operation, url)?;
        }
        super::terminology::resolve_relation(self.state, self.tenant, url).await
    }
}

/// Resolves one dependency's artifact: the server's own storage is checked
/// first via `fetcher`; only when storage has nothing at `url` is the inline
/// `context` list consulted, matched with the same [`canonical_matches`] rule
/// `resolve_by_canonical_url` uses for storage (including `url|version`
/// treatment). This order is deliberate (design #568): `context` exists to
/// fill gaps the server cannot resolve, not to override what it already has,
/// so a `context` entry whose URL the server also resolves is silently
/// ignored — there is nowhere to surface a warning in a streamed response.
/// Returns `Err(RestError::NotFound)` when neither source has a match, and
/// otherwise the artifact with which of the two it came from.
async fn fetch_dependency(
    fetcher: &dyn ArtifactFetcher,
    inline: &[Value],
    url: &str,
) -> Result<(Value, DependencyOrigin), RestError> {
    match fetcher.fetch(url).await {
        Ok(stored) => {
            let version =
                super::authz::stored_version(&stored.content, stored.version_id.as_deref());
            Ok((stored.content, DependencyOrigin::Stored { version }))
        }
        Err(RestError::NotFound { .. }) => inline
            .iter()
            .find(|artifact| canonical_matches(artifact, url))
            .map(|artifact| {
                let digest = super::authz::definition_digest(artifact);
                (artifact.clone(), DependencyOrigin::Context { digest })
            })
            .ok_or_else(|| RestError::NotFound {
                resource_type: "ViewDefinition or Library".to_string(),
                id: url.to_string(),
            }),
        Err(other) => Err(other),
    }
}

// ============================================================================
// Phase 1 — plan
// ============================================================================

/// One frame of the explicit (non-recursive) DFS stack: a node currently
/// being expanded, awaiting its own `depends_on` children before it can be
/// finalized into the plan.
struct Frame {
    /// Canonical identity of this node (its own `depends_on` URL, or the
    /// subject's identity for the root frame).
    identity: String,
    depends_on: Vec<DependsOnView>,
    next_idx: usize,
    /// This node's SQL. Unused for the root frame (the subject's SQL is
    /// executed by the caller, not by [`execute_plan`]).
    sql: String,
    resolved_edges: Vec<Edge>,
    /// The label the parent used to reference this node. `None` for the
    /// root frame, which has no parent.
    label_for_parent: Option<String>,
    /// Display name of this node (see [`PlanNode::SqlView::name`]). Unused
    /// for the root frame.
    name: String,
}

fn next_internal_name(counter: &mut usize) -> String {
    let name = format!("__sof_node_{counter}");
    *counter += 1;
    name
}

fn sqlview_parameter_error(identity: &str) -> RestError {
    RestError::BadRequest {
        message: format!(
            "'{identity}' is a SQLView Library; the SQLView profile constrains \
             Library.parameter to 0..0, but this Library declares one or more parameters"
        ),
    }
}

/// The table name a label occupies in the flat namespace of the SQL engines:
/// SQLite compares table names without case (of ASCII letters only), and the
/// PostgreSQL composer also defines each label in lower case, so `Enc` and
/// `enc` are one table.
fn label_table_key(label: &str) -> String {
    label.to_ascii_lowercase()
}

/// Registers `label` as resolving to `internal_name`. Returns `Some(error)`
/// if its table name ([`label_table_key`]) was already registered against a
/// *different* target — the same label used for two different dependencies
/// anywhere in the request, which the flat, single-namespace SQL engine cannot
/// represent. `registry` maps the table name to the label that first used it
/// and its target.
fn register_label(
    registry: &mut HashMap<String, (String, String)>,
    label: &str,
    internal_name: &str,
) -> Option<RestError> {
    let (first, target) = registry
        .entry(label_table_key(label))
        .or_insert_with(|| (label.to_string(), internal_name.to_string()));
    if target == internal_name {
        return None;
    }
    Some(RestError::BadRequest {
        message: duplicate_label_message(first, label),
    })
}

/// Counts one more resolved dependency node; `Some` once the count passes
/// `max_nodes`.
fn count_node(resolved: &mut usize, max_nodes: usize) -> Option<RestError> {
    *resolved += 1;
    (*resolved > max_nodes).then(|| max_nodes_error(*resolved, max_nodes))
}

/// Dependency origins and resource types already resolved and verified by
/// [`build_plan_with_progress`] before an outer timeout cancelled the walk (C6).
#[derive(Debug, Default)]
pub(crate) struct PartialPlanProgress {
    pub dependencies: Vec<DependencyOrigin>,
    pub resource_types: Vec<String>,
}

/// Phase 1: walks the dependency graph rooted at `subject`, producing a
/// topologically-ordered [`GraphPlan`] or the aggregated list of every
/// structural problem found. Runs no SQL and touches the in-memory engine
/// not at all — only `fetcher` (and `inline`) perform I/O.
///
/// The walk stops at the first node past [`SubjectNode::max_nodes`], before
/// fetching anything further, and returns the errors found so far plus
/// [`check_max_nodes`]'s error.
///
/// Iterative: the traversal is an explicit stack of [`Frame`]s, not Rust call
/// recursion, so the graph's depth is bounded only by [`MAX_GRAPH_DEPTH`] and
/// not by the Rust call stack.
pub(crate) async fn build_plan(
    fetcher: &dyn ArtifactFetcher,
    inline: &[Value],
    subject: SubjectNode<'_>,
) -> Result<GraphPlan, Vec<RestError>> {
    build_plan_with_progress(fetcher, inline, subject, None).await
}

/// Same as [`build_plan`], optionally recording each dependency origin and
/// verified resource type into `progress` as soon as it is resolved so a
/// timeout caller authorizes and audits only verified dependencies (C6).
pub(crate) async fn build_plan_with_progress(
    fetcher: &dyn ArtifactFetcher,
    inline: &[Value],
    subject: SubjectNode<'_>,
    mut progress: Option<&mut PartialPlanProgress>,
) -> Result<GraphPlan, Vec<RestError>> {
    let mut errors: Vec<RestError> = Vec::new();

    if subject.is_sql_view && !subject.parameters_empty {
        errors.push(sqlview_parameter_error(
            subject.identity.unwrap_or("<subject>"),
        ));
    }

    if subject.depends_on.len() > subject.max_depends_on {
        errors.push(super::input_limits::depends_on_limit_error(
            subject.identity.unwrap_or("<subject>"),
            subject.depends_on.len(),
            subject.max_depends_on,
        ));
        return Err(errors);
    }
    let max_depends_on = subject.max_depends_on;
    let max_nodes = subject.max_nodes;
    let native_sql = subject.native_sql;

    let root_identity = subject.identity.unwrap_or("<subject>").to_string();
    let mut on_stack: HashSet<String> = HashSet::new();
    on_stack.insert(root_identity.clone());
    let mut path: Vec<String> = vec![root_identity.clone()];

    let mut stack: Vec<Frame> = vec![Frame {
        identity: root_identity,
        depends_on: subject.depends_on.to_vec(),
        next_idx: 0,
        sql: String::new(),
        resolved_edges: Vec::new(),
        label_for_parent: None,
        name: String::new(),
    }];

    let mut nodes: Vec<PlanNode> = Vec::new();
    let mut dependencies: Vec<DependencyOrigin> = Vec::new();
    let mut finished: HashMap<String, String> = HashMap::new();
    let mut failed: HashSet<String> = HashSet::new();
    let mut label_registry: HashMap<String, (String, String)> = HashMap::new();
    let mut next_internal_id: usize = 0;
    // A leaf counts once fetched, a SQLView once its frame is pushed (before
    // its children are fetched); equals `nodes.len()` when the walk ends.
    let mut resolved_nodes: usize = 0;
    let mut subject_edges: Vec<Edge> = Vec::new();

    loop {
        let is_finished_child = {
            let Some(top) = stack.last() else { break };
            top.next_idx >= top.depends_on.len()
        };

        if is_finished_child {
            let frame = stack.pop().expect("checked above");
            on_stack.remove(&frame.identity);
            path.pop();

            if stack.is_empty() {
                subject_edges = frame.resolved_edges;
                break;
            }

            let internal_name = next_internal_name(&mut next_internal_id);
            finished.insert(frame.identity.clone(), internal_name.clone());
            let label = frame
                .label_for_parent
                .clone()
                .expect("non-root frame always has a parent label");
            nodes.push(PlanNode::SqlView {
                internal_name: internal_name.clone(),
                sql: frame.sql,
                edges: frame.resolved_edges,
                name: frame.name,
            });

            if let Some(err) = register_label(&mut label_registry, &label, &internal_name) {
                errors.push(err);
            } else {
                let parent = stack.last_mut().expect("checked above");
                parent.resolved_edges.push(Edge {
                    label,
                    target_internal_name: internal_name,
                });
            }
            continue;
        }

        let dep = {
            let top = stack.last_mut().expect("checked above");
            let dep = top.depends_on[top.next_idx].clone();
            top.next_idx += 1;
            dep
        };

        if failed.contains(&dep.url) {
            continue;
        }

        if let Some(internal_name) = finished.get(&dep.url).cloned() {
            if let Some(err) = register_label(&mut label_registry, &dep.label, &internal_name) {
                errors.push(err);
            } else {
                let top = stack.last_mut().expect("checked above");
                top.resolved_edges.push(Edge {
                    label: dep.label.clone(),
                    target_internal_name: internal_name,
                });
            }
            continue;
        }

        if on_stack.contains(&dep.url) {
            let mut cycle_path = path.clone();
            cycle_path.push(dep.url.clone());
            errors.push(RestError::BadRequest {
                message: format!(
                    "dependency cycle detected: {}",
                    cycle_path.join(" \u{2192} ")
                ),
            });
            failed.insert(dep.url.clone());
            continue;
        }

        let depth = stack.len();
        if depth > MAX_GRAPH_DEPTH {
            errors.push(RestError::BadRequest {
                message: format!(
                    "dependency graph exceeds the maximum depth of {MAX_GRAPH_DEPTH} levels \
                     at '{}'",
                    dep.url
                ),
            });
            failed.insert(dep.url.clone());
            continue;
        }

        let artifact = match fetch_dependency(fetcher, inline, &dep.url).await {
            Ok((artifact, origin)) => {
                if let Some(p) = progress.as_deref_mut() {
                    p.dependencies.push(origin.clone());
                }
                dependencies.push(origin);
                artifact
            }
            Err(RestError::NotFound { .. }) => {
                // Not a ViewDefinition or Library: a ValueSet or ConceptMap
                // is a terminology leaf (#1824).
                match fetcher.fetch_terminology(&dep.url).await {
                    Ok(Some(relation)) => {
                        if let Some(err) = count_node(&mut resolved_nodes, max_nodes) {
                            errors.push(err);
                            return Err(errors);
                        }
                        if let Some(p) = progress.as_deref_mut() {
                            p.resource_types.push(relation.kind.as_str().to_string());
                        }
                        let internal_name = next_internal_name(&mut next_internal_id);
                        finished.insert(dep.url.clone(), internal_name.clone());
                        nodes.push(PlanNode::Terminology {
                            internal_name: internal_name.clone(),
                            relation,
                            name: dep.url.clone(),
                        });
                        if let Some(err) =
                            register_label(&mut label_registry, &dep.label, &internal_name)
                        {
                            errors.push(err);
                        } else {
                            let top = stack.last_mut().expect("checked above");
                            top.resolved_edges.push(Edge {
                                label: dep.label.clone(),
                                target_internal_name: internal_name,
                            });
                        }
                    }
                    Ok(None) => {
                        errors.push(RestError::NotFound {
                            resource_type: "ViewDefinition or Library".to_string(),
                            id: dep.url.clone(),
                        });
                        failed.insert(dep.url.clone());
                    }
                    // A refused grant answers 403 on its own, not as one
                    // issue among the graph's structural ones.
                    Err(e @ RestError::Forbidden { .. }) => return Err(vec![e]),
                    Err(e) => {
                        errors.push(e);
                        failed.insert(dep.url.clone());
                    }
                }
                continue;
            }
            Err(other) => return Err(vec![other]),
        };

        let kind = match classify_subject(&artifact) {
            Ok(k) => k,
            Err(_) => {
                let rt = artifact
                    .get("resourceType")
                    .and_then(|v| v.as_str())
                    .unwrap_or("<absent>");
                errors.push(RestError::BadRequest {
                    message: format!(
                        "dependency '{}' must be a ViewDefinition or a SQLView Library, got \
                         resourceType='{rt}'",
                        dep.url
                    ),
                });
                failed.insert(dep.url.clone());
                continue;
            }
        };

        if !ACCEPTED_DEPENDENCY_KINDS.contains(&kind) {
            errors.push(RestError::BadRequest {
                message: format!(
                    "dependency '{}' is a SQLQuery Library; only a ViewDefinition or a \
                     SQLView Library may appear as a dependency",
                    dep.url
                ),
            });
            failed.insert(dep.url.clone());
            continue;
        }

        match kind {
            SubjectKind::ViewDefinition => {
                if let Some(err) = count_node(&mut resolved_nodes, max_nodes) {
                    errors.push(err);
                    return Err(errors);
                }
                if let Some(p) = progress.as_deref_mut()
                    && let Some(rt) = super::authz::view_resource_type(&artifact)
                {
                    p.resource_types.push(rt.to_string());
                }
                let internal_name = next_internal_name(&mut next_internal_id);
                finished.insert(dep.url.clone(), internal_name.clone());
                nodes.push(PlanNode::Leaf {
                    internal_name: internal_name.clone(),
                    view: artifact,
                });
                if let Some(err) = register_label(&mut label_registry, &dep.label, &internal_name) {
                    errors.push(err);
                } else {
                    let top = stack.last_mut().expect("checked above");
                    top.resolved_edges.push(Edge {
                        label: dep.label.clone(),
                        target_internal_name: internal_name,
                    });
                }
            }
            SubjectKind::SqlView => {
                let library =
                    match helios_sof::sqlquery::parse_sqlquery_library_for(&artifact, native_sql) {
                        Ok(l) => l,
                        Err(e) => {
                            errors.push(sqlquery_err_to_rest(e));
                            failed.insert(dep.url.clone());
                            continue;
                        }
                    };
                if !library.parameters.is_empty() {
                    errors.push(sqlview_parameter_error(&dep.url));
                    failed.insert(dep.url.clone());
                    continue;
                }
                // Uniform validation regardless of origin (storage or
                // `context`): the same `sql-must-be-sql-expressions`
                // SELECT-only check the subject's own SQL passes before
                // `build_plan` is called applies here too, since this SQL
                // will run exactly the same way in Phase 2.
                if let Err(e) = validate_select_only(&library.sql, native_sql) {
                    errors.push(e);
                    failed.insert(dep.url.clone());
                    continue;
                }
                if library.depends_on.len() > max_depends_on {
                    errors.push(super::input_limits::depends_on_limit_error(
                        &dep.url,
                        library.depends_on.len(),
                        max_depends_on,
                    ));
                    failed.insert(dep.url.clone());
                    continue;
                }
                if let Some(err) = count_node(&mut resolved_nodes, max_nodes) {
                    errors.push(err);
                    return Err(errors);
                }
                on_stack.insert(dep.url.clone());
                path.push(dep.url.clone());
                let name = artifact_display_name(&artifact, &dep.url).to_string();
                stack.push(Frame {
                    identity: dep.url.clone(),
                    depends_on: library.depends_on,
                    next_idx: 0,
                    sql: library.sql,
                    resolved_edges: Vec::new(),
                    label_for_parent: Some(dep.label.clone()),
                    name,
                });
            }
            SubjectKind::SqlQuery => {
                unreachable!("rejected above by ACCEPTED_DEPENDENCY_KINDS")
            }
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(GraphPlan {
        nodes,
        dependencies,
        subject_edges,
    })
}

/// The error for a dependency graph of `count` nodes where at most `max_vds`
/// (`sof_sqlquery_max_vds`) are allowed. Shared by [`build_plan`], which stops
/// at the first node past the limit, and [`check_max_nodes`].
fn max_nodes_error(count: usize, max_vds: usize) -> RestError {
    RestError::UnprocessableEntity {
        message: format!("dependency graph has {count} nodes; max allowed is {max_vds}"),
    }
}

/// Enforces `sof_sqlquery_max_vds` against the whole resolved plan (every
/// node the graph reached, not just the subject's direct dependencies).
///
/// The final assertion on a finished plan: [`build_plan`] already stops at the
/// first node past [`SubjectNode::max_nodes`], and this stays so that any plan
/// is checked however it was built.
/// Checks `depends_on` count and distinct direct target count against
/// `max_vds` before `build_plan` starts fetching external dependencies (S7).
pub(crate) fn check_direct_depends_on_limits(
    subject_identity: Option<&str>,
    depends_on: &[DependsOnView],
    max_vds: usize,
) -> Result<(), RestError> {
    let max_depends_on = super::input_limits::max_depends_on(max_vds);
    if depends_on.len() > max_depends_on {
        return Err(super::input_limits::depends_on_limit_error(
            subject_identity.unwrap_or("<subject>"),
            depends_on.len(),
            max_depends_on,
        ));
    }
    let mut unique: HashSet<&str> = HashSet::with_capacity(depends_on.len());
    for dep in depends_on {
        // Leave self-cycles for `build_plan`'s cycle diagnostic.
        if subject_identity.is_some_and(|id| id == dep.url) {
            return Ok(());
        }
        unique.insert(dep.url.as_str());
    }
    if unique.len() > max_vds {
        // Report the node the walk would stop at, the first one past the
        // limit, as `build_plan` does, so the message does not depend on
        // whether this pre-check or the walk caught the excess (#1804).
        return Err(max_nodes_error(max_vds.saturating_add(1), max_vds));
    }
    Ok(())
}

pub(crate) fn check_max_nodes(plan: &GraphPlan, max_vds: usize) -> Result<(), RestError> {
    let count = plan.node_count();
    if count > max_vds {
        return Err(max_nodes_error(count, max_vds));
    }
    Ok(())
}

/// Collapses one or more Phase 1 structural errors into a single
/// [`RestError`]. A single error keeps its own precise status code
/// unchanged; multiple simultaneous errors — e.g. an unresolved dependency
/// alongside a cycle — are combined into one [`RestError::MultiIssue`]
/// carrying one OperationOutcome `issue` per problem, since the request as a
/// whole cannot proceed until every one of them is fixed.
pub(crate) fn errors_to_rest_error(mut errors: Vec<RestError>) -> RestError {
    if errors.len() == 1 {
        return errors.pop().expect("len checked above");
    }
    let issues: Vec<Value> = errors
        .iter()
        .map(|e| {
            let (_, code, message) = e.client_response();
            json!({"severity": "error", "code": code, "diagnostics": message})
        })
        .collect();
    RestError::MultiIssue {
        outcome: json!({"resourceType": "OperationOutcome", "issue": issues}),
    }
}

// ============================================================================
// Phase 2 — execution
// ============================================================================

/// Row-cap and timeout budget for Phase 2 execution, shared by `$sql-run`
/// and `$sql-export`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExecLimits {
    /// Maximum rows materialized per dependency node (leaf ViewDefinition or
    /// interior SQLView result) — a hard error when exceeded, since silently
    /// truncating a table other SQL joins/aggregates over would silently
    /// change query semantics.
    pub max_source_rows_per_vd: usize,
    /// Maximum rows returned by the subject's own SQL — a silent cap per SoF
    /// v2 PR #353.
    pub max_rows: usize,
    /// SQL execution timeout in seconds, applied per statement (each
    /// interior SQLView's own SQL, and the subject's), and the budget the
    /// runner is asked to bound each of a dependency's statements with
    /// ([`SofRunner::with_statement_timeout`]).
    pub timeout_secs: u64,
    /// Whether materializing a leaf dependency is also bounded as a whole by
    /// `timeout_secs`. `$sql-run` answers one request and sets it, so a
    /// dependency ends at the budget whatever the runner. A `$sql-export` job
    /// does not: it runs in the background and reads a dependency in pages,
    /// each its own bounded statement, so a dependency that takes longer in
    /// total than one statement may is exactly what the job is for (#2577).
    pub bound_materialization: bool,
    /// Optional shared wall-clock deadline (set by `$sql-run` peek). When
    /// `Some`, every leaf run, SQL View, terminology insert, label
    /// materialization, and subject statement receives the remaining `Duration`
    /// until `deadline` with sub-second precision and no per-operation reset.
    /// When `None`, non-peek execution keeps per-operation `timeout_secs`.
    pub deadline: Option<Instant>,
    /// True when executing as part of a `$sql-run` peek.
    pub peek: bool,
    /// Canonical outer ordering wrapper for peek runs without a top-level
    /// `ORDER BY`.
    pub peek_order: PeekOrder,
}

/// Per-leaf slice configuration for [`execute_plan_counting`].
#[derive(Debug, Clone, Copy)]
pub(crate) enum LeafSlices<'a> {
    /// Non-peek execution (and `$sql-export`): every leaf runs unsliced.
    Unbounded,
    /// Peek execution: every `PlanNode::Leaf` must have an entry keyed by its
    /// `internal_name`. A missing entry fails closed with
    /// [`SqlQueryError::Internal`] rather than running an unsliced full read.
    Bounded(&'a HashMap<String, ViewSlice>),
}

impl LeafSlices<'_> {
    fn slice_for(&self, internal_name: &str) -> Result<Option<ViewSlice>, SqlQueryError> {
        match self {
            LeafSlices::Unbounded => Ok(None),
            LeafSlices::Bounded(map) => {
                map.get(internal_name).cloned().map(Some).ok_or_else(|| {
                    SqlQueryError::Internal(format!(
                        "missing peek slice for leaf dependency '{internal_name}'"
                    ))
                })
            }
        }
    }
}

fn step_budget(limits: &ExecLimits) -> Result<Duration, SqlQueryError> {
    match limits.deadline {
        Some(deadline) => deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or(SqlQueryError::Timeout {
                secs: limits.timeout_secs,
            }),
        None => Ok(Duration::from_secs(limits.timeout_secs)),
    }
}

/// Materializes every node in `plan`, then executes `subject_sql` against
/// the resulting tables, and returns the result plus the schema of every
/// leaf ViewDefinition materialized (in plan order) — callers use the latter
/// to refine output column types against VD-declared FHIR types
/// (`$sql-run`'s `_format=fhir`).
///
/// A runner with a SQL database of its own
/// ([`SofRunner::native_sql_dialect`]) runs the whole plan itself, in one
/// statement, and what follows does not apply: see `execute_plan_native`.
///
/// Otherwise leaves are materialized via `runner.run_view` (async I/O against
/// storage). Interior SQLView nodes and the subject's own SQL run on a
/// blocking thread under the same watchdog-timeout/interrupt mechanism, one
/// statement at a time — `limits.timeout_secs` bounds each of them
/// individually, not the whole call.
///
/// A node referenced by more than one label (a diamond, or simply two
/// consumers using different names for the same dependency) is computed
/// once; each label is a physical copy of that one result, so it is
/// addressable at every point where a consumer's SQL selects from it. Phase
/// 1 guarantees every label maps to exactly one node.
///
/// Returns a typed [`SqlQueryError`]. In particular, a
/// [`SqlQueryError::SourceStream`] means the *source* failed — a storage
/// error, a backend statement timeout, or a lost connection while streaming
/// a leaf ViewDefinition's rows — never that the Library or its
/// ViewDefinitions were malformed; callers must not treat it as a client
/// error. When the store reports itself unavailable ([`SofError::Unavailable`],
/// from `run_view` or from a row), the error is instead
/// [`SqlQueryError::SourceUnavailable`], which the REST layer answers with
/// `503` (#2048).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_plan(
    runner: &Arc<dyn SofRunner>,
    tenant: &TenantContext,
    filters: &ViewFilters,
    plan: &GraphPlan,
    subject_sql: &str,
    subject_bindings: &[BoundParam],
    limits: ExecLimits,
) -> Result<(QueryResult, Vec<TableSchema>), SqlQueryError> {
    let materialized = AtomicUsize::new(0);
    execute_plan_counting(
        runner,
        tenant,
        filters,
        plan,
        subject_sql,
        subject_bindings,
        limits,
        LeafSlices::Unbounded,
        &materialized,
    )
    .await
}

/// [`execute_plan`], additionally adding to `materialized` the rows of every
/// dependency node as it is loaded, so a caller can tell afterwards (also
/// when the run fails) how much memory the engine held.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_plan_counting(
    runner: &Arc<dyn SofRunner>,
    tenant: &TenantContext,
    filters: &ViewFilters,
    plan: &GraphPlan,
    subject_sql: &str,
    subject_bindings: &[BoundParam],
    limits: ExecLimits,
    slices: LeafSlices<'_>,
    materialized: &AtomicUsize,
) -> Result<(QueryResult, Vec<TableSchema>), SqlQueryError> {
    // A backend that speaks SQL runs the whole query itself, as one statement
    // over the compiled views: nothing is copied out of it first (#2902).
    if runner.native_sql_dialect().is_some() {
        return execute_plan_native(
            runner,
            tenant,
            filters,
            plan,
            subject_sql,
            subject_bindings,
            limits,
            slices,
        )
        .await;
    }
    // MongoDB and S3 have no SQL engine: their views are read out and joined
    // in an embedded database that lives for this call.
    let mut engine = InMemorySqlEngine::open()?;
    let labels_by_target = labels_by_target(plan);
    let mut leaf_schemas: Vec<TableSchema> = Vec::new();
    let referenced = referenced_columns(plan, subject_sql);
    // A filter of the subject's SQL can be pushed into a dependency only when
    // the subject is the sole reader of it (#2574): an interior SQL View
    // reads its dependencies in full.
    let subject_only = !plan
        .nodes
        .iter()
        .any(|node| matches!(node, PlanNode::SqlView { .. }));

    for (index, node) in plan.nodes.iter().enumerate() {
        match node {
            PlanNode::Leaf {
                internal_name,
                view,
            } => {
                let leaf_slice = slices.slice_for(internal_name)?;
                let budget = step_budget(&limits)?;
                // An export job (`bound_materialization == false` and no shared
                // deadline) reads each dependency whole without a deadline: on
                // MongoDB and S3 a runner budget bounds the read of a
                // dependency as a whole (`maxTimeMS`, the in-process run
                // deadline), which would cut a large export short.
                let leaf_runner: Arc<dyn SofRunner> =
                    if limits.bound_materialization || limits.deadline.is_some() {
                        runner
                            .with_statement_timeout(budget)
                            .unwrap_or_else(|| Arc::clone(runner))
                    } else {
                        Arc::clone(runner)
                    };
                let leaf_filters = ViewFilters {
                    slice: leaf_slice,
                    ..filters.clone()
                };
                // An invalid `ansi/type` tag is a client error: name the view
                // and column instead of silently dropping the tag. Checked on
                // the view as declared, so a column the SQL never reads is
                // still validated.
                let declared = TableSchema::try_from_view_definition(view).map_err(|e| {
                    SqlQueryError::MalformedLibrary(format!(
                        "dependency view '{}': {e}",
                        artifact_display_name(view, internal_name)
                    ))
                })?;
                // #2574: read only the columns some SQL in the plan can name
                // on this dependency.
                let projected = referenced
                    .as_ref()
                    .and_then(|by_node| by_node.get(internal_name))
                    .and_then(|cols| project_view_definition(view, cols));
                let (view, exec_schema, reported_schema) = match &projected {
                    Some(projected) => match TableSchema::try_from_view_definition(projected) {
                        Ok(schema) => {
                            let reported = reported_leaf_schema(declared, &schema);
                            (projected, schema, reported)
                        }
                        Err(_) => (view, declared.clone(), declared),
                    },
                    None => (view, declared.clone(), declared),
                };
                // #2574: yield only the rows the subject's WHERE can keep, when
                // the subject is one plain SELECT over this one dependency and
                // reads it under one label; the SQL still runs its whole WHERE.
                // Spellings that differ only in case are one label.
                let pushed = subject_only
                    .then(|| labels_by_target.get(internal_name))
                    .flatten()
                    .filter(|labels| {
                        labels
                            .windows(2)
                            .all(|pair| label_table_key(&pair[0]) == label_table_key(&pair[1]))
                    })
                    .and_then(|labels| {
                        labels.iter().find_map(|label| {
                            pushable_predicates_for_dialect(
                                subject_sql,
                                label,
                                NativeDialect::Sqlite,
                            )
                        })
                    })
                    .and_then(|predicates| push_down_view_definition(view, &predicates));
                let view = pushed.as_ref().unwrap_or(view);
                engine.create_table(internal_name, &exec_schema)?;
                let view_label = artifact_display_name(view, internal_name);
                let start = std::time::Instant::now();
                // The engine sees row errors as bare strings; this keeps the
                // first one the store reported as unavailable or as a cancelled
                // statement, so the engine's `SourceStream` can be turned back
                // into a 503 (#2048) or a 504 (#2577) below.
                let failure: Arc<OnceLock<SourceFailure>> = Arc::new(OnceLock::new());
                // The engine reads the rows on a blocking thread; dropping
                // `stop_tx` ends the stream there and setting the persistent
                // cancel flag + interrupt ensures a queued or idle worker
                // aborts as soon as it wakes up (R6).
                let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
                let cancel_flag = engine.cancel_flag();
                let interrupt = engine.interrupt_handle();
                let mut cancel_guard = EngineCancelGuard::new(move || {
                    drop(stop_tx);
                    cancel_flag.store(true, Ordering::Relaxed);
                    interrupt.interrupt();
                });
                let materialize = async {
                    let row_stream = leaf_runner
                        .run_view(tenant, view.clone(), leaf_filters)
                        .await
                        .map_err(MaterializeFailure::Start)?;
                    let row_stream =
                        adapt_row_stream(row_stream, Arc::clone(&failure)).take_until(stop_rx);
                    engine
                        .insert_rows(
                            internal_name,
                            &exec_schema,
                            Box::pin(row_stream),
                            limits.max_source_rows_per_vd,
                        )
                        .await
                        .map_err(MaterializeFailure::Rows)
                };
                // For `$sql-run`, materializing a dependency runs under the
                // same budget as each SQL statement of the query, whatever the
                // runner: a runner that executes statements also has the store
                // stop them at this budget (`with_statement_timeout`), so the
                // statement ends on the server too, not only here (#2577). An
                // export job leaves the whole unbounded and relies on the
                // runner's per-statement budget (`bound_materialization`).
                let outcome = if limits.bound_materialization || limits.deadline.is_some() {
                    tokio::time::timeout(budget, materialize).await
                } else {
                    Ok(materialize.await)
                };
                let (returned_engine, inserted) = match outcome {
                    Ok(Ok(v)) => {
                        cancel_guard.disarm();
                        v
                    }
                    Ok(Err(MaterializeFailure::Start(SofError::Unavailable(message)))) => {
                        warn!(
                            table = %internal_name,
                            view = %view_label,
                            error = %message,
                            "SQL query dependency unavailable"
                        );
                        return Err(SqlQueryError::SourceUnavailable(message));
                    }
                    Ok(Err(MaterializeFailure::Start(SofError::Timeout(message)))) => {
                        warn!(
                            table = %internal_name,
                            view = %view_label,
                            error = %message,
                            secs = limits.timeout_secs,
                            "SQL query dependency statement stopped at its time limit"
                        );
                        return Err(SqlQueryError::Timeout {
                            secs: limits.timeout_secs,
                        });
                    }
                    Ok(Err(MaterializeFailure::Start(e))) => {
                        warn!(
                            table = %internal_name,
                            view = %view_label,
                            error = %e,
                            "SQL query dependency failed to materialize"
                        );
                        return Err(SqlQueryError::SourceStream(format!(
                            "dependency failed to materialize: {e}"
                        )));
                    }
                    Ok(Err(MaterializeFailure::Rows(e))) => {
                        // The engine's bare row-cap error names neither the
                        // dependency nor the setting; name both (#1473).
                        let e = match e {
                            SqlQueryError::RowCapExceeded { max } => {
                                // The engine held `max` rows when it gave up;
                                // count them, so a failed run is trimmed too.
                                materialized.fetch_add(max, Ordering::Relaxed);
                                SqlQueryError::DependencyRowCapExceeded {
                                    label: dependency_label(
                                        &labels_by_target,
                                        internal_name,
                                        view_label,
                                    )
                                    .to_string(),
                                    kind: DependencyKind::ViewDefinition,
                                    view: view_label.to_string(),
                                    max,
                                }
                            }
                            // The row stream stopped on a store that reported
                            // itself unavailable (transient, not a server bug)
                            // or that cancelled the statement at its budget.
                            SqlQueryError::SourceStream(text) => match failure.get() {
                                Some(SourceFailure::Unavailable(message)) => {
                                    SqlQueryError::SourceUnavailable(message.clone())
                                }
                                Some(SourceFailure::Timeout(message)) => {
                                    warn!(
                                        table = %internal_name,
                                        view = %view_label,
                                        error = %message,
                                        secs = limits.timeout_secs,
                                        "SQL query dependency statement stopped at its time limit"
                                    );
                                    SqlQueryError::Timeout {
                                        secs: limits.timeout_secs,
                                    }
                                }
                                Some(SourceFailure::InvalidView(message)) => {
                                    SqlQueryError::MalformedLibrary(format!(
                                        "dependency view '{view_label}': {message}"
                                    ))
                                }
                                None => SqlQueryError::SourceStream(text),
                            },
                            other => other,
                        };
                        warn!(
                            table = %internal_name,
                            view = %view_label,
                            error = %e,
                            "SQL query dependency failed to materialize"
                        );
                        return Err(e);
                    }
                    Err(_elapsed) => {
                        drop(cancel_guard);
                        warn!(
                            table = %internal_name,
                            view = %view_label,
                            secs = limits.timeout_secs,
                            elapsed_ms = start.elapsed().as_millis(),
                            "SQL query dependency outlived the statement budget"
                        );
                        return Err(SqlQueryError::Timeout {
                            secs: limits.timeout_secs,
                        });
                    }
                };
                engine = returned_engine;
                materialized.fetch_add(inserted, Ordering::Relaxed);
                let elapsed_ms = start.elapsed().as_millis();
                debug!(
                    table = %internal_name,
                    view = %view_label,
                    rows = inserted,
                    columns = exec_schema.columns.len(),
                    projected = projected.is_some(),
                    pushed = pushed.is_some(),
                    elapsed_ms,
                    "materialized SQL query dependency"
                );
                leaf_schemas.push(reported_schema);
                engine =
                    materialize_labels(engine, internal_name, &labels_by_target, &limits).await?;
            }
            PlanNode::SqlView {
                internal_name,
                sql,
                name,
                ..
            } => {
                let start = std::time::Instant::now();
                let budget = step_budget(&limits)?;
                let (returned_engine, result) = run_select_with_timeout(
                    engine,
                    sql.clone(),
                    Vec::new(),
                    limits.max_source_rows_per_vd.saturating_add(1),
                    budget,
                    limits.timeout_secs,
                )
                .await
                .map_err(|e| {
                    unreadable_label_error(e, name, sql, &plan.nodes[..index], &labels_by_target)
                })?;
                engine = returned_engine;
                if result.rows.len() > limits.max_source_rows_per_vd {
                    materialized.fetch_add(result.rows.len(), Ordering::Relaxed);
                    return Err(SqlQueryError::DependencyRowCapExceeded {
                        label: dependency_label(&labels_by_target, internal_name, name).to_string(),
                        kind: DependencyKind::SqlView,
                        view: name.clone(),
                        max: limits.max_source_rows_per_vd,
                    });
                }
                let rows = result.rows.len();
                materialized.fetch_add(rows, Ordering::Relaxed);
                engine = materialize_query_result(engine, internal_name, result, &limits).await?;
                let elapsed_ms = start.elapsed().as_millis();
                debug!(
                    table = %internal_name,
                    rows,
                    elapsed_ms,
                    "materialized SQL view node"
                );
                engine =
                    materialize_labels(engine, internal_name, &labels_by_target, &limits).await?;
            }
            PlanNode::Terminology {
                internal_name,
                relation,
                name,
            } => {
                let schema = relation.kind.table_schema();
                engine.create_table(internal_name, &schema)?;
                let rows: Vec<Result<Value, String>> =
                    relation.rows.iter().cloned().map(Ok).collect();
                let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
                let cancel_flag = engine.cancel_flag();
                let interrupt = engine.interrupt_handle();
                let mut cancel_guard = EngineCancelGuard::new(move || {
                    drop(stop_tx);
                    cancel_flag.store(true, Ordering::Relaxed);
                    interrupt.interrupt();
                });
                let insert_fut = engine.insert_rows(
                    internal_name,
                    &schema,
                    Box::pin(futures::stream::iter(rows).take_until(stop_rx)),
                    limits.max_source_rows_per_vd,
                );
                let inserted_outcome = if limits.deadline.is_some() {
                    let budget = step_budget(&limits)?;
                    match tokio::time::timeout(budget, insert_fut).await {
                        Ok(res) => res,
                        Err(_elapsed) => {
                            drop(cancel_guard);
                            return Err(SqlQueryError::Timeout {
                                secs: limits.timeout_secs,
                            });
                        }
                    }
                } else {
                    insert_fut.await
                };
                let (returned_engine, inserted) = inserted_outcome.map_err(|e| match e {
                    SqlQueryError::RowCapExceeded { max } => {
                        materialized.fetch_add(max, Ordering::Relaxed);
                        SqlQueryError::DependencyRowCapExceeded {
                            label: dependency_label(&labels_by_target, internal_name, name)
                                .to_string(),
                            kind: match relation.kind {
                                TerminologyKind::ValueSet => DependencyKind::ValueSet,
                                TerminologyKind::ConceptMap => DependencyKind::ConceptMap,
                            },
                            view: name.clone(),
                            max,
                        }
                    }
                    other => other,
                })?;
                cancel_guard.disarm();
                engine = returned_engine;
                materialized.fetch_add(inserted, Ordering::Relaxed);
                debug!(
                    table = %internal_name,
                    dependency = %name,
                    rows = inserted,
                    "materialized SQL query terminology dependency"
                );
                leaf_schemas.push(schema);
                engine =
                    materialize_labels(engine, internal_name, &labels_by_target, &limits).await?;
            }
        }
    }

    let budget = step_budget(&limits)?;
    let final_sql = wrap_embedded_peek_order(subject_sql, limits.peek_order, limits.max_rows)?;
    let (_, result) = run_select_with_timeout(
        engine,
        final_sql,
        subject_bindings.to_vec(),
        limits.max_rows,
        budget,
        limits.timeout_secs,
    )
    .await?;

    Ok((result, leaf_schemas))
}

/// [`execute_plan`] on a backend that speaks SQL (SQLite, PostgreSQL): hands
/// the whole plan to the runner, which runs it as one read-only statement in
/// the primary database (`SofRunner::run_sql_query`).
///
/// No dependency is materialized, so `max_source_rows_per_vd` does not apply:
/// the database applies the query's filters and joins while it reads the
/// views. `max_rows` still caps the result and `timeout_secs` (or `deadline`)
/// the statement.
#[allow(clippy::too_many_arguments)]
async fn execute_plan_native(
    runner: &Arc<dyn SofRunner>,
    tenant: &TenantContext,
    filters: &ViewFilters,
    plan: &GraphPlan,
    subject_sql: &str,
    subject_bindings: &[BoundParam],
    limits: ExecLimits,
    slices: LeafSlices<'_>,
) -> Result<(QueryResult, Vec<TableSchema>), SqlQueryError> {
    let labels_by_target = labels_by_target(plan);
    let referenced = referenced_columns(plan, subject_sql);
    let labels_of = |internal_name: &str| -> Vec<String> {
        let mut labels = labels_by_target
            .get(internal_name)
            .cloned()
            .unwrap_or_default();
        labels.sort();
        labels
    };
    let mut leaf_schemas: Vec<TableSchema> = Vec::new();
    let mut relations = Vec::with_capacity(plan.nodes.len());
    for node in &plan.nodes {
        match node {
            PlanNode::Leaf {
                internal_name,
                view,
            } => {
                let leaf_slice = slices.slice_for(internal_name)?;
                let display = artifact_display_name(view, internal_name).to_string();
                // An invalid `ansi/type` tag is a client error, checked on the
                // view as declared, so a column the SQL never reads is still
                // validated.
                let declared = TableSchema::try_from_view_definition(view).map_err(|e| {
                    SqlQueryError::MalformedLibrary(format!("dependency view '{display}': {e}"))
                })?;
                // Compile only the columns some SQL in the plan can name on
                // this dependency.
                let projected = referenced
                    .as_ref()
                    .and_then(|by_node| by_node.get(internal_name))
                    .and_then(|cols| project_view_definition(view, cols));
                let (view, reported_schema) = match projected {
                    Some(projected) => match TableSchema::try_from_view_definition(&projected) {
                        Ok(schema) => {
                            let reported = reported_leaf_schema(declared, &schema);
                            (projected, reported)
                        }
                        Err(_) => (view.clone(), declared),
                    },
                    None => (view.clone(), declared),
                };
                // Single-table selective code prefiltering is extracted directly
                // by the native runner in the backend's own SQL dialect without
                // mutating the leaf ViewDefinition's `where` array (avoiding
                // SQLite `json_extract` integer-vs-text divergence on malformed
                // non-string codes and keeping the SQL parsed in the executing
                // dialect).
                leaf_schemas.push(reported_schema);
                relations.push(NativeRelation {
                    name: internal_name.clone(),
                    display,
                    labels: labels_of(internal_name),
                    source: NativeRelationSource::View(view),
                    slice: leaf_slice,
                });
            }
            PlanNode::SqlView {
                internal_name,
                sql,
                name,
                ..
            } => relations.push(NativeRelation {
                name: internal_name.clone(),
                display: name.clone(),
                labels: labels_of(internal_name),
                source: NativeRelationSource::Sql(sql.clone()),
                slice: None,
            }),
            PlanNode::Terminology {
                internal_name,
                relation,
                name,
            } => {
                leaf_schemas.push(relation.kind.table_schema());
                relations.push(NativeRelation {
                    name: internal_name.clone(),
                    display: name.clone(),
                    labels: labels_of(internal_name),
                    source: NativeRelationSource::Rows {
                        columns: relation
                            .kind
                            .columns()
                            .iter()
                            .map(|(column, fhir_type)| {
                                ((*column).to_string(), (*fhir_type).to_string())
                            })
                            .collect(),
                        rows: relation.rows.clone(),
                    },
                    slice: None,
                });
            }
        }
    }
    let timeout = step_budget(&limits)?;
    let start = std::time::Instant::now();
    let result = runner
        .run_sql_query(
            tenant,
            NativeSqlQuery {
                relations,
                sql: subject_sql.to_string(),
                bindings: subject_bindings.to_vec(),
                filters: filters.clone(),
                max_rows: limits.max_rows,
                timeout,
                peek: limits.peek,
                peek_order: limits.peek_order,
                export: !limits.bound_materialization,
            },
        )
        .await
        .inspect_err(|e| {
            warn!(
                runner = runner.runner_name(),
                error = %e,
                elapsed_ms = start.elapsed().as_millis(),
                "SQL query failed in the storage backend"
            );
        })?;
    debug!(
        runner = runner.runner_name(),
        nodes = plan.nodes.len(),
        rows = result.rows.len(),
        elapsed_ms = start.elapsed().as_millis(),
        "ran SQL query in the storage backend"
    );
    Ok((result, leaf_schemas))
}

/// Builds the response-metadata schema for a projected leaf ViewDefinition:
/// keeps only the column names materialized in `projected`, while preserving
/// each column's original declared FHIR type and `ansi/type` tag from
/// `declared`. This ensures a zero-column constant `'1'` fallback (which
/// rewrites its execution path to a string literal) never mutates the public
/// `$sql-run` / Parquet output type of a same-named result column.
fn reported_leaf_schema(declared: TableSchema, projected: &TableSchema) -> TableSchema {
    let kept: HashSet<&str> = projected.columns.iter().map(|c| c.name.as_str()).collect();
    TableSchema {
        columns: declared
            .columns
            .into_iter()
            .filter(|c| kept.contains(c.name.as_str()))
            .collect(),
    }
}

/// For each leaf dependency node (keyed by `internal_name`), the set of
/// lower-cased column names any consumer SQL in the plan can resolve on it;
/// `None` when any SQL in the plan may read columns it does not name (see
/// [`helios_sof::sqlquery::referenced_columns_by_table`]).
///
/// Qualified references (`o.category_code`) stay scoped to the dependency
/// bound to `o`, while unqualified references and `USING` columns are
/// attributed to every in-scope dependency of that statement. Both the
/// embedded SQLite engine and the native composer expose all plan labels in a
/// flat namespace, so every SQL statement's references are credited against
/// all leaf edges in the plan (not only that node's direct `edges`).
fn referenced_columns(
    plan: &GraphPlan,
    subject_sql: &str,
) -> Option<HashMap<String, HashSet<String>>> {
    let mut by_node: HashMap<String, HashSet<String>> = HashMap::new();
    for node in &plan.nodes {
        if let PlanNode::Leaf { internal_name, .. } = node {
            by_node.entry(internal_name.clone()).or_default();
        }
    }

    let mut leaf_edges: Vec<(&str, &str)> = Vec::new();
    for edge in &plan.subject_edges {
        if by_node.contains_key(&edge.target_internal_name) {
            leaf_edges.push((&edge.label, &edge.target_internal_name));
        }
    }
    for node in &plan.nodes {
        if let PlanNode::SqlView { edges, .. } = node {
            for edge in edges {
                if by_node.contains_key(&edge.target_internal_name) {
                    leaf_edges.push((&edge.label, &edge.target_internal_name));
                }
            }
        }
    }

    let mut absorb = |sql: &str| -> Option<()> {
        let refs = referenced_columns_by_table(sql)?;
        for &(label, target) in &leaf_edges {
            by_node
                .entry(target.to_string())
                .or_default()
                .extend(refs.columns_for(label));
        }
        Some(())
    };

    absorb(subject_sql)?;
    for node in &plan.nodes {
        if let PlanNode::SqlView { sql, .. } = node {
            absorb(sql)?;
        }
    }
    Some(by_node)
}

/// Picks a human-readable name for a dependency artifact (a ViewDefinition
/// or a SQL View Library), for log lines and error messages: `artifact.name`
/// if it is a string, else `artifact.url` if it is a string, else `fallback`
/// (the plan's internal table name or the canonical URL the artifact was
/// resolved from), which is always present.
fn artifact_display_name<'a>(artifact: &'a Value, fallback: &'a str) -> &'a str {
    artifact
        .get("name")
        .and_then(|v| v.as_str())
        .or_else(|| artifact.get("url").and_then(|v| v.as_str()))
        .unwrap_or(fallback)
}

/// The label a dependency's consumer selects it by, for error messages.
/// A node aliased by several labels (a diamond, or two names for one
/// dependency) is named by the alphabetically first one so the message is
/// deterministic; `fallback` covers a node no edge points at, which a plan
/// built by [`build_plan`] never contains.
fn dependency_label<'a>(
    labels_by_target: &'a HashMap<String, Vec<String>>,
    internal_name: &str,
    fallback: &'a str,
) -> &'a str {
    labels_by_target
        .get(internal_name)
        .and_then(|labels| labels.iter().min())
        .map_or(fallback, String::as_str)
}

/// The error for SQL View `view_name` on the embedded engine when `sql` reads
/// a label it cannot: its own, or one materialized after it. It gets the
/// refusal of the native engines; any other error is returned as it is.
///
/// SQLite reports "no such table" for such a label, but also for a qualifier
/// that names nothing in the query (`SELECT enc.* FROM enc e`), so the table it
/// names must be a declared label that no node of `materialized` (the nodes
/// before this one) has, and one the SQL reads.
fn unreadable_label_error(
    error: SqlQueryError,
    view_name: &str,
    sql: &str,
    materialized: &[PlanNode],
    labels_by_target: &HashMap<String, Vec<String>>,
) -> SqlQueryError {
    let SqlQueryError::Sqlite(sqlite) = &error else {
        return error;
    };
    let text = sqlite.to_string();
    // The driver may add the SQL after the name; a label has no spaces.
    let Some(table) = text
        .strip_prefix("no such table: ")
        .and_then(|rest| rest.split_whitespace().next())
    else {
        return error;
    };
    let is_table = |labels: &Vec<String>| {
        labels
            .iter()
            .any(|label| label_table_key(label) == label_table_key(table))
    };
    let readable = materialized.iter().any(|node| match node {
        PlanNode::Leaf { internal_name, .. }
        | PlanNode::SqlView { internal_name, .. }
        | PlanNode::Terminology { internal_name, .. } => {
            labels_by_target.get(internal_name).is_some_and(is_table)
        }
    });
    if readable || !labels_by_target.values().any(is_table) {
        return error;
    }
    match unreadable_label_refusal(sql, table) {
        Some(refusal) => SqlQueryError::Unsupported(format!("SQL View '{view_name}': {refusal}")),
        None => error,
    }
}

/// Groups every distinct label used anywhere in the plan by the internal
/// table name it aliases. Phase 1's [`register_label`] guarantees a label
/// never targets two different nodes, so each label appears under exactly
/// one target — but the *same* label may legitimately be declared by more
/// than one consumer for that target (e.g. two SQLView nodes each depending
/// on a shared node under the same label name), so this dedupes per target
/// to materialize each label table once. Labels that differ only in case are
/// all kept: on PostgreSQL a quoted name is found only as it was declared. The
/// engines that compare names without case define their table once.
fn labels_by_target(plan: &GraphPlan) -> HashMap<String, Vec<String>> {
    let mut by_target: HashMap<String, HashSet<String>> = HashMap::new();
    for node in &plan.nodes {
        if let PlanNode::SqlView { edges, .. } = node {
            for e in edges {
                by_target
                    .entry(e.target_internal_name.clone())
                    .or_default()
                    .insert(e.label.clone());
            }
        }
    }
    for e in &plan.subject_edges {
        by_target
            .entry(e.target_internal_name.clone())
            .or_default()
            .insert(e.label.clone());
    }
    by_target
        .into_iter()
        .map(|(target, labels)| (target, labels.into_iter().collect()))
        .collect()
}

/// Exposes `internal_name` under every label that aliases it, so a
/// consumer's SQL — which addresses its dependencies by label, not by
/// internal name — finds it. Each label is a view over the internal table
/// (`CREATE VIEW "<label>" AS SELECT * FROM "<internal>"`): no rows are
/// copied, and the DDL runs on a blocking thread like every other SQLite
/// statement in the plan. Labels that differ only in case are one view, since
/// SQLite compares names without case. A node with no referencing label is a no-op
/// (never happens in practice: every plan node exists only because some
/// edge pointed at it).
async fn materialize_labels(
    engine: InMemorySqlEngine,
    internal_name: &str,
    labels_by_target: &HashMap<String, Vec<String>>,
    limits: &ExecLimits,
) -> Result<InMemorySqlEngine, SqlQueryError> {
    let Some(labels) = labels_by_target.get(internal_name) else {
        return Ok(engine);
    };
    let internal_name = internal_name.to_string();
    let mut labels = labels.clone();
    let mut seen = HashSet::new();
    labels.retain(|label| seen.insert(label_table_key(label)));
    let cancel_flag = engine.cancel_flag();
    let interrupt = engine.interrupt_handle();
    let mut cancel_guard = EngineCancelGuard::new(move || {
        cancel_flag.store(true, Ordering::Relaxed);
        interrupt.interrupt();
    });
    let fut = tokio::task::spawn_blocking(move || {
        for label in &labels {
            engine.create_view(label, &internal_name)?;
        }
        Ok(engine)
    });
    let result = if limits.deadline.is_some() {
        let budget = step_budget(limits)?;
        match tokio::time::timeout(budget, fut).await {
            Ok(joined) => joined
                .map_err(|e| SqlQueryError::Internal(format!("sqlquery worker panicked: {e}")))?,
            Err(_elapsed) => {
                drop(cancel_guard);
                return Err(SqlQueryError::Timeout {
                    secs: limits.timeout_secs,
                });
            }
        }
    } else {
        fut.await
            .map_err(|e| SqlQueryError::Internal(format!("sqlquery worker panicked: {e}")))?
    };
    if result.is_ok() {
        cancel_guard.disarm();
    }
    result
}

/// Builds a [`TableSchema`] from a [`QueryResult`]'s columns and inferred
/// types — used for interior SQLView nodes, which have no VD-declared column
/// types to draw on.
fn schema_from_query_result(result: &QueryResult) -> TableSchema {
    TableSchema {
        columns: result
            .columns
            .iter()
            .zip(result.column_types.iter())
            .map(|(name, ty)| ColumnSchema {
                name: name.clone(),
                fhir_type: ty.clone(),
                ansi: None,
            })
            .collect(),
    }
}

/// Materializes a [`QueryResult`] into a fresh physical table named
/// `table_name`.
///
/// Takes the result by value and feeds `insert_rows` a lazy stream that moves
/// each cell out of its row, so a second full copy of the result (one JSON
/// object per row) never exists at once: each object is built on the insert
/// thread just before its INSERT and dropped right after, and the source row
/// is freed as it is consumed.
async fn materialize_query_result(
    engine: InMemorySqlEngine,
    table_name: &str,
    result: QueryResult,
    limits: &ExecLimits,
) -> Result<InMemorySqlEngine, SqlQueryError> {
    let schema = schema_from_query_result(&result);
    engine.create_table(table_name, &schema)?;
    let cap = result.rows.len();
    let columns = result.columns;
    let rows = result.rows.into_iter().map(move |row| {
        let mut cells = row.into_iter();
        let mut obj = serde_json::Map::with_capacity(columns.len());
        for col in &columns {
            obj.insert(col.clone(), cells.next().flatten().unwrap_or(Value::Null));
        }
        Ok(Value::Object(obj))
    });
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let cancel_flag = engine.cancel_flag();
    let interrupt = engine.interrupt_handle();
    let mut cancel_guard = EngineCancelGuard::new(move || {
        drop(stop_tx);
        cancel_flag.store(true, Ordering::Relaxed);
        interrupt.interrupt();
    });
    let insert_fut = engine.insert_rows(
        table_name,
        &schema,
        Box::pin(futures::stream::iter(rows).take_until(stop_rx)),
        cap,
    );
    let (returned_engine, _inserted) = if limits.deadline.is_some() {
        let budget = step_budget(limits)?;
        match tokio::time::timeout(budget, insert_fut).await {
            Ok(res) => res?,
            Err(_elapsed) => {
                drop(cancel_guard);
                return Err(SqlQueryError::Timeout {
                    secs: limits.timeout_secs,
                });
            }
        }
    } else {
        insert_fut.await?
    };
    cancel_guard.disarm();
    Ok(returned_engine)
}

/// Cancels the embedded SQLite engine (both its persistent cancel flag and its
/// `sqlite3_interrupt` handle) if the owning future is dropped or times out
/// before completion. Disarmed on normal completion via [`Self::disarm`].
struct EngineCancelGuard<F: FnOnce()> {
    cancel: Option<F>,
}

impl<F: FnOnce()> EngineCancelGuard<F> {
    fn new(cancel: F) -> Self {
        Self {
            cancel: Some(cancel),
        }
    }

    fn disarm(&mut self) {
        self.cancel = None;
    }
}

impl<F: FnOnce()> Drop for EngineCancelGuard<F> {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel();
        }
    }
}

/// Converts a 1-based `(line, column)` `sqlparser` [`Location`] (counting
/// Unicode characters, `\n` starting a new line) into a UTF-8 byte offset in
/// `sql`.
fn location_to_byte_offset(sql: &str, loc: sqlparser::tokenizer::Location) -> Option<usize> {
    let mut cur_line = 1u64;
    let mut cur_col = 1u64;
    for (byte_idx, ch) in sql.char_indices() {
        if cur_line == loc.line && cur_col == loc.column {
            return Some(byte_idx);
        }
        if ch == '\n' {
            cur_line += 1;
            cur_col = 1;
        } else {
            cur_col += 1;
        }
    }
    if cur_line == loc.line && cur_col == loc.column {
        Some(sql.len())
    } else {
        None
    }
}

/// Wraps a validated embedded-SQLite subject query with the canonical peek row
/// order and row limit without re-serializing its AST (S5).
///
/// Tokenizes the validated SQL with `SQLiteDialect`, drops trailing
/// whitespace, comment, and semicolon tokens, and slices the original string
/// up to the end of the last kept token so SQLite-specific syntax (`0x1F`,
/// `NOTNULL`, quoted column names like `s."1+2"`) is preserved verbatim.
fn wrap_embedded_peek_order(
    subject_sql: &str,
    peek_order: PeekOrder,
    max_rows: usize,
) -> Result<String, SqlQueryError> {
    match peek_order {
        PeekOrder::Canonical { columns } if columns > 0 => {
            use sqlparser::dialect::SQLiteDialect;
            use sqlparser::tokenizer::{Token, Tokenizer};

            let tokens = Tokenizer::new(&SQLiteDialect {}, subject_sql)
                .tokenize_with_location()
                .map_err(|e| {
                    SqlQueryError::Internal(format!(
                        "failed to tokenize validated SQL for canonical peek wrapper: {e}"
                    ))
                })?;
            let last_kept = tokens.iter().rev().find(|t| {
                !matches!(
                    t.token,
                    Token::Whitespace(_) | Token::SemiColon | Token::EOF
                )
            });
            let Some(last) = last_kept else {
                return Err(SqlQueryError::Internal(
                    "expected a non-empty SELECT query for canonical peek wrapper".to_string(),
                ));
            };
            let end_byte =
                location_to_byte_offset(subject_sql, last.span.end).ok_or_else(|| {
                    SqlQueryError::Internal(
                        "failed to map token end location for canonical peek wrapper".to_string(),
                    )
                })?;
            let inner = &subject_sql[..end_byte];
            let ordinals = (1..=columns)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let limit = i64::try_from(max_rows).unwrap_or(i64::MAX);
            Ok(format!(
                "SELECT * FROM (\n{inner}\n) AS __hfs_peek_q ORDER BY {ordinals} LIMIT {limit}"
            ))
        }
        _ => Ok(subject_sql.to_string()),
    }
}

/// Aborts the timeout watchdog and interrupts the SQLite engine if the future
/// owning `run_select_with_timeout` is dropped before completion.
struct SelectWatchdogGuard<F: FnOnce()> {
    watchdog: Option<tokio::task::JoinHandle<()>>,
    on_abort: Option<F>,
}

impl<F: FnOnce()> Drop for SelectWatchdogGuard<F> {
    fn drop(&mut self) {
        if let Some(watchdog) = self.watchdog.take() {
            watchdog.abort();
        }
        if let Some(cancel) = self.on_abort.take() {
            cancel();
        }
    }
}

/// Runs one SELECT statement on a blocking thread under a watchdog timeout
/// (mirrors the exact mechanism `$sql-run` has always used for the
/// subject's own query), returning ownership of `engine` alongside the
/// result so the caller can keep using it for the next node.
///
/// S2: On success, sets the per-call `done` flag, aborts and awaits the
/// watchdog task, and clears the engine cancel flag so a timeout firing right
/// at the completion boundary can never poison subsequent SqlView
/// materialization on the same engine.
/// Test-only synchronization hook for `run_select_with_timeout_with_hook` (C9):
/// forces the watchdog to fire *after* `execute_select` returned `Ok` and
/// *before* `done` is stored, deterministically exercising the boundary path
/// where `engine.clear_cancelled()` must un-poison the engine.
#[cfg(test)]
struct WatchdogBoundarySync {
    select_done_tx: tokio::sync::oneshot::Sender<()>,
    select_done_rx: tokio::sync::oneshot::Receiver<()>,
    watchdog_fired_tx: tokio::sync::oneshot::Sender<()>,
    watchdog_fired_rx: tokio::sync::oneshot::Receiver<()>,
}

async fn run_select_with_timeout(
    engine: InMemorySqlEngine,
    sql: String,
    bindings: Vec<BoundParam>,
    max_rows: usize,
    budget: Duration,
    timeout_secs: u64,
) -> Result<(InMemorySqlEngine, QueryResult), SqlQueryError> {
    run_select_with_timeout_inner(
        engine,
        sql,
        bindings,
        max_rows,
        budget,
        timeout_secs,
        #[cfg(test)]
        None,
    )
    .await
}

async fn run_select_with_timeout_inner(
    engine: InMemorySqlEngine,
    sql: String,
    bindings: Vec<BoundParam>,
    max_rows: usize,
    budget: Duration,
    timeout_secs: u64,
    #[cfg(test)] sync: Option<WatchdogBoundarySync>,
) -> Result<(InMemorySqlEngine, QueryResult), SqlQueryError> {
    #[cfg(test)]
    let (select_done_tx, select_done_rx, watchdog_fired_tx, watchdog_fired_rx) = match sync {
        Some(s) => (
            Some(s.select_done_tx),
            Some(s.select_done_rx),
            Some(s.watchdog_fired_tx),
            Some(s.watchdog_fired_rx),
        ),
        None => (None, None, None, None),
    };
    let done = Arc::new(AtomicBool::new(false));
    let watchdog_done = Arc::clone(&done);
    let watchdog_flag = engine.cancel_flag();
    let watchdog_interrupt = engine.interrupt_handle();
    let drop_flag = engine.cancel_flag();
    let drop_interrupt = engine.interrupt_handle();
    let watchdog = tokio::spawn(async move {
        #[cfg(test)]
        if let Some(rx) = select_done_rx {
            let _ = rx.await;
        } else {
            tokio::time::sleep(budget).await;
        }
        #[cfg(not(test))]
        tokio::time::sleep(budget).await;
        if !watchdog_done.load(Ordering::Acquire) {
            watchdog_flag.store(true, Ordering::Release);
            watchdog_interrupt.interrupt();
        }
        #[cfg(test)]
        if let Some(tx) = watchdog_fired_tx {
            let _ = tx.send(());
        }
    });
    let mut guard = SelectWatchdogGuard {
        watchdog: Some(watchdog),
        on_abort: Some(move || {
            drop_flag.store(true, Ordering::Release);
            drop_interrupt.interrupt();
        }),
    };
    let (engine, exec_result) = tokio::task::spawn_blocking(move || {
        let mut engine = engine;
        let r = engine.execute_select(&sql, &bindings, max_rows);
        (engine, r)
    })
    .await
    .map_err(|e| SqlQueryError::Internal(format!("sqlquery worker panicked: {e}")))?;
    #[cfg(test)]
    if let (Some(tx), Some(rx)) = (select_done_tx, watchdog_fired_rx) {
        let _ = tx.send(());
        let _ = rx.await;
    }
    done.store(true, Ordering::Release);
    guard.on_abort = None;
    if let Some(handle) = guard.watchdog.take() {
        handle.abort();
        let _ = handle.await;
    }
    drop(guard);
    match exec_result {
        Ok(r) => {
            engine.clear_cancelled();
            Ok((engine, r))
        }
        Err(e) if e.to_string().contains("interrupted") => {
            Err(SqlQueryError::Timeout { secs: timeout_secs })
        }
        Err(e) => Err(e),
    }
}

/// How a dependency's row stream failed, when the kind matters to the answer:
/// the store was unavailable (503, #2048), it stopped the view's statement
/// at its time limit (504, #2577), or the runner refused the view while
/// evaluating it (422, #3776). Any other row error is a server fault.
#[derive(Debug, Clone)]
enum SourceFailure {
    Unavailable(String),
    Timeout(String),
    InvalidView(String),
}

/// Where materializing a leaf dependency failed: starting its view
/// (`run_view`) or loading its rows into the engine.
#[derive(Debug)]
enum MaterializeFailure {
    Start(SofError),
    Rows(SqlQueryError),
}

/// Converts a `RowStream<Result<Value, SofError>>` into a
/// `Stream<Item = Result<Value, String>>` for the engine (it doesn't know the
/// persistence crate's error type).
///
/// The conversion loses the error's kind, so the first
/// [`SofError::Unavailable`] or [`SofError::Timeout`] the stream yields is
/// also recorded in `failure`: the caller reads it after the engine fails
/// with `SourceStream`, to tell a store outage or a cancelled statement from
/// a server fault. The engine stops at the first row error, so that error is
/// the one it reports.
fn adapt_row_stream(
    stream: RowStream,
    failure: Arc<OnceLock<SourceFailure>>,
) -> impl Stream<Item = Result<Value, String>> + Send {
    use futures::StreamExt;
    stream.map(move |r| {
        r.map_err(|e| {
            // Only the first is kept: a later `set` finds the slot full.
            match &e {
                SofError::Unavailable(message) => {
                    let _ = failure.set(SourceFailure::Unavailable(message.clone()));
                }
                SofError::Timeout(message) => {
                    let _ = failure.set(SourceFailure::Timeout(message.clone()));
                }
                SofError::InvalidViewDefinition(message) => {
                    let _ = failure.set(SourceFailure::InvalidView(message.clone()));
                }
                _ => {}
            }
            e.to_string()
        })
    })
}

// ============================================================================
// Dry unit tests — Phase 1 only, no HTTP, no storage, no SQL execution.
// ============================================================================

#[cfg(test)]
mod tests {
    use helios_persistence::tenant::{TenantId, TenantPermissions};

    use super::*;

    /// A fixed in-memory [`ArtifactFetcher`] for dry Phase 1 tests.
    struct MapFetcher(HashMap<String, Value>);

    #[async_trait]
    impl ArtifactFetcher for MapFetcher {
        async fn fetch(&self, url: &str) -> Result<StoredArtifact, RestError> {
            let content = self
                .0
                .get(url)
                .cloned()
                .ok_or_else(|| RestError::NotFound {
                    resource_type: "ViewDefinition or Library".to_string(),
                    id: url.to_string(),
                })?;
            Ok(StoredArtifact {
                content,
                version_id: Some("1".to_string()),
            })
        }
    }

    /// A [`MapFetcher`] that records every URL it is asked for, in order.
    struct CountingFetcher {
        inner: MapFetcher,
        fetched: std::sync::Mutex<Vec<String>>,
    }

    impl CountingFetcher {
        fn new(entries: HashMap<String, Value>) -> Self {
            Self {
                inner: MapFetcher(entries),
                fetched: std::sync::Mutex::new(Vec::new()),
            }
        }

        /// Every URL fetched so far, in request order.
        fn fetched(&self) -> Vec<String> {
            self.fetched.lock().expect("fetch log lock").clone()
        }
    }

    #[async_trait]
    impl ArtifactFetcher for CountingFetcher {
        async fn fetch(&self, url: &str) -> Result<StoredArtifact, RestError> {
            self.fetched
                .lock()
                .expect("fetch log lock")
                .push(url.to_string());
            self.inner.fetch(url).await
        }
    }

    /// The node-cap error text [`check_max_nodes`] produces for a plan of
    /// `count` leaf nodes against `max`.
    fn check_max_nodes_message(count: usize, max: usize) -> String {
        let plan = GraphPlan {
            nodes: (0..count)
                .map(|i| PlanNode::Leaf {
                    internal_name: format!("__sof_node_{i}"),
                    view: view_definition(&format!("http://example.org/p/{i}")),
                })
                .collect(),
            dependencies: Vec::new(),
            subject_edges: Vec::new(),
        };
        match check_max_nodes(&plan, max).unwrap_err() {
            RestError::UnprocessableEntity { message } => message,
            other => panic!("expected a 422, got {other:?}"),
        }
    }

    fn view_definition(url: &str) -> Value {
        json!({
            "resourceType": "ViewDefinition",
            "url": url,
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"path": "id", "name": "id", "type": "id"}]}]
        })
    }

    fn sql_view(url: &str, sql: &str, depends_on: &[(&str, &str)]) -> Value {
        use base64::Engine as _;
        let data = base64::engine::general_purpose::STANDARD.encode(sql.as_bytes());
        json!({
            "resourceType": "Library",
            "url": url,
            "status": "active",
            "type": {"coding": [{
                "system": helios_sof::canonical::LIBRARY_TYPES_CODE_SYSTEM,
                "code": "sql-view"
            }]},
            "content": [{"contentType": "application/sql", "data": data}],
            "relatedArtifact": depends_on.iter().map(|(label, target)| json!({
                "type": "depends-on",
                "label": label,
                "resource": target
            })).collect::<Vec<_>>()
        })
    }

    fn depends_on(label: &str, url: &str) -> DependsOnView {
        DependsOnView {
            label: label.to_string(),
            url: url.to_string(),
        }
    }

    fn subject_node<'a>(depends_on: &'a [DependsOnView]) -> SubjectNode<'a> {
        SubjectNode {
            identity: Some("http://example.org/subject"),
            is_sql_view: false,
            parameters_empty: true,
            native_sql: None,
            depends_on,
            max_depends_on: usize::MAX,
            max_nodes: usize::MAX,
        }
    }

    #[tokio::test]
    async fn three_level_chain_resolves_leaves_first() {
        // SQLQuery(subject) -> SQLView(mid) -> SQLView(inner) -> ViewDefinition(leaf)
        let fetcher = MapFetcher(HashMap::from([
            (
                "http://example.org/mid".to_string(),
                sql_view(
                    "http://example.org/mid",
                    "SELECT * FROM inner_t",
                    &[("inner_t", "http://example.org/inner")],
                ),
            ),
            (
                "http://example.org/inner".to_string(),
                sql_view(
                    "http://example.org/inner",
                    "SELECT * FROM leaf_t",
                    &[("leaf_t", "http://example.org/leaf")],
                ),
            ),
            (
                "http://example.org/leaf".to_string(),
                view_definition("http://example.org/leaf"),
            ),
        ]));

        let deps = vec![depends_on("mid_t", "http://example.org/mid")];
        let plan = build_plan(&fetcher, &[], subject_node(&deps))
            .await
            .expect("plan should resolve");

        assert_eq!(plan.node_count(), 3, "leaf + 2 SQLView nodes");
        // Leaves-first: the first node must be the ViewDefinition leaf.
        assert!(matches!(plan.nodes[0], PlanNode::Leaf { .. }));
        assert!(matches!(plan.nodes[1], PlanNode::SqlView { .. }));
        assert!(matches!(plan.nodes[2], PlanNode::SqlView { .. }));
        assert_eq!(plan.subject_edges.len(), 1);
        assert_eq!(plan.subject_edges[0].label, "mid_t");
    }

    #[tokio::test]
    async fn diamond_dependency_is_materialized_once() {
        // subject -> a -> shared, subject -> b -> shared
        let fetcher = MapFetcher(HashMap::from([
            (
                "http://example.org/a".to_string(),
                sql_view(
                    "http://example.org/a",
                    "SELECT * FROM s",
                    &[("s", "http://example.org/shared")],
                ),
            ),
            (
                "http://example.org/b".to_string(),
                sql_view(
                    "http://example.org/b",
                    "SELECT * FROM s",
                    &[("s", "http://example.org/shared")],
                ),
            ),
            (
                "http://example.org/shared".to_string(),
                view_definition("http://example.org/shared"),
            ),
        ]));

        let deps = vec![
            depends_on("a_t", "http://example.org/a"),
            depends_on("b_t", "http://example.org/b"),
        ];
        let plan = build_plan(&fetcher, &[], subject_node(&deps))
            .await
            .expect("plan should resolve");

        // shared + a + b = 3 nodes, not 4: the shared leaf is materialized once.
        assert_eq!(plan.node_count(), 3);
        let leaf_count = plan
            .nodes
            .iter()
            .filter(|n| matches!(n, PlanNode::Leaf { .. }))
            .count();
        assert_eq!(leaf_count, 1, "the shared leaf must appear exactly once");
    }

    #[tokio::test]
    async fn cycle_is_reported_with_the_full_path() {
        let fetcher = MapFetcher(HashMap::from([
            (
                "http://example.org/a".to_string(),
                sql_view(
                    "http://example.org/a",
                    "SELECT * FROM b_t",
                    &[("b_t", "http://example.org/b")],
                ),
            ),
            (
                "http://example.org/b".to_string(),
                sql_view(
                    "http://example.org/b",
                    "SELECT * FROM a_t",
                    &[("a_t", "http://example.org/a")],
                ),
            ),
        ]));

        let deps = vec![depends_on("a_t", "http://example.org/a")];
        let errors = build_plan(&fetcher, &[], subject_node(&deps))
            .await
            .expect_err("a cycle must be rejected");

        assert_eq!(errors.len(), 1);
        let RestError::BadRequest { message } = &errors[0] else {
            panic!("expected a 400, got {:?}", errors[0]);
        };
        assert!(message.contains("cycle"), "{message}");
        assert!(message.contains("http://example.org/a"), "{message}");
        assert!(message.contains("http://example.org/b"), "{message}");
    }

    #[tokio::test]
    async fn depth_seventeen_is_rejected_but_sixteen_is_not() {
        // Build a chain totaling `depth` edges from the subject down to a
        // leaf ViewDefinition (`depth - 1` interior SQLView levels, then the
        // final leaf edge) — `depth` matches exactly what the resolver's own
        // depth counter measures (subject's first edge = depth 1, ...,
        // final edge into the leaf = depth `depth`). Each level uses its own
        // distinct label: every `relatedArtifact.label` in the whole request
        // is materialized as a physical table under that exact name for the
        // lifetime of the execution (see `execute_plan`'s
        // `labels_by_target`/`materialize_labels`), so labels form a single
        // flat namespace across the *entire* graph, not just within one
        // node.
        fn chain(fetcher_map: &mut HashMap<String, Value>, depth: usize) -> Vec<DependsOnView> {
            let leaf_url = "http://example.org/level-leaf".to_string();
            fetcher_map.insert(leaf_url.clone(), view_definition(&leaf_url));
            let mut next_target = leaf_url;
            for i in (1..depth).rev() {
                let url = format!("http://example.org/level-{i}");
                let label = format!("t{i}");
                fetcher_map.insert(
                    url.clone(),
                    sql_view(
                        &url,
                        &format!("SELECT * FROM {label}"),
                        &[(label.as_str(), &next_target)],
                    ),
                );
                next_target = url;
            }
            vec![DependsOnView {
                label: "t0".to_string(),
                url: next_target,
            }]
        }

        let mut map16 = HashMap::new();
        let deps16 = chain(&mut map16, 16);
        let fetcher16 = MapFetcher(map16);
        let plan16 = build_plan(&fetcher16, &[], subject_node(&deps16)).await;
        assert!(plan16.is_ok(), "16 levels must resolve: {plan16:?}");

        let mut map17 = HashMap::new();
        let deps17 = chain(&mut map17, 17);
        let fetcher17 = MapFetcher(map17);
        let errors17 = build_plan(&fetcher17, &[], subject_node(&deps17))
            .await
            .expect_err("17 levels must be rejected");
        assert_eq!(errors17.len(), 1);
        let RestError::BadRequest { message } = &errors17[0] else {
            panic!("expected a 400, got {:?}", errors17[0]);
        };
        assert!(message.contains("16"), "{message}");
    }

    #[tokio::test]
    async fn sqlview_dependency_with_parameters_is_rejected() {
        let bad = json!({
            "resourceType": "Library",
            "url": "http://example.org/bad",
            "status": "active",
            "type": {"coding": [{
                "system": helios_sof::canonical::LIBRARY_TYPES_CODE_SYSTEM,
                "code": "sql-view"
            }]},
            "content": [{"contentType": "application/sql", "data": "U0VMRUNUIDE="}],
            "parameter": [{"name": "p", "use": "in", "type": "string"}]
        });
        let fetcher = MapFetcher(HashMap::from([("http://example.org/bad".to_string(), bad)]));
        let deps = vec![depends_on("t", "http://example.org/bad")];
        let errors = build_plan(&fetcher, &[], subject_node(&deps))
            .await
            .expect_err("a parameterized SQLView must be rejected");
        assert_eq!(errors.len(), 1);
        let RestError::BadRequest { message } = &errors[0] else {
            panic!("expected a 400, got {:?}", errors[0]);
        };
        assert!(message.contains("parameter"), "{message}");
    }

    #[tokio::test]
    async fn unresolved_url_and_cycle_are_both_reported_together() {
        let fetcher = MapFetcher(HashMap::from([(
            "http://example.org/a".to_string(),
            sql_view(
                "http://example.org/a",
                "SELECT * FROM a_t",
                &[("a_t", "http://example.org/a")],
            ),
        )]));

        let deps = vec![
            depends_on("a_t", "http://example.org/a"),
            depends_on("missing_t", "http://example.org/missing"),
        ];
        let errors = build_plan(&fetcher, &[], subject_node(&deps))
            .await
            .expect_err("both problems must be reported");

        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors.iter().any(
            |e| matches!(e, RestError::NotFound { id, .. } if id == "http://example.org/missing")
        ));
        assert!(
            errors.iter().any(
                |e| matches!(e, RestError::BadRequest { message } if message.contains("cycle"))
            )
        );
    }

    #[tokio::test]
    async fn label_collision_across_different_targets_is_rejected() {
        // Two different SQLView nodes, one referenced by a label another
        // node has already bound to a *different* target.
        let fetcher = MapFetcher(HashMap::from([
            (
                "http://example.org/a".to_string(),
                view_definition("http://example.org/a"),
            ),
            (
                "http://example.org/b".to_string(),
                view_definition("http://example.org/b"),
            ),
        ]));
        let deps = vec![
            depends_on("t", "http://example.org/a"),
            depends_on("t", "http://example.org/b"),
        ];
        // `parse_sqlquery_library` would already reject a literal duplicate
        // label within one Library's own relatedArtifact list, so this
        // scenario is exercised directly against the resolver instead.
        let errors = build_plan(&fetcher, &[], subject_node(&deps))
            .await
            .expect_err("same label, different targets, must be rejected");
        assert!(
            errors.iter().any(
                |e| matches!(e, RestError::BadRequest { message } if message.contains("label"))
            )
        );
    }

    /// SQL table names are compared without case, so `Enc` and `enc` cannot
    /// name two artifacts: SQL View `b`, labelled `enc`, would read `a`.
    #[tokio::test]
    async fn labels_differing_only_in_case_cannot_name_two_artifacts() {
        let fetcher = MapFetcher(HashMap::from([
            (
                "http://example.org/a".to_string(),
                view_definition("http://example.org/a"),
            ),
            (
                "http://example.org/b".to_string(),
                sql_view("http://example.org/b", "SELECT * FROM enc", &[]),
            ),
        ]));
        let deps = [
            depends_on("Enc", "http://example.org/a"),
            depends_on("enc", "http://example.org/b"),
        ];
        let errors = build_plan(&fetcher, &[], subject_node(&deps))
            .await
            .expect_err("one table name for two artifacts must be rejected");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(
            matches!(
                &errors[0],
                RestError::BadRequest { message }
                    if message == "labels 'Enc' and 'enc' are used for two different \
                                   dependencies in this request; SQL table names are compared \
                                   without case, so each label must resolve to exactly one \
                                   artifact"
            ),
            "{errors:?}"
        );
    }

    /// The same artifact under `Enc` in one Library and `ENC` in another is
    /// one table, readable in any case, quoted or not. Every spelling reaches
    /// the runner, which on PostgreSQL finds a quoted name only as declared.
    #[tokio::test]
    async fn one_artifact_under_labels_differing_only_in_case_runs_embedded() {
        let fetcher = MapFetcher(HashMap::from([
            (
                "http://example.org/a".to_string(),
                view_definition("http://example.org/a"),
            ),
            (
                "http://example.org/b".to_string(),
                sql_view(
                    "http://example.org/b",
                    "SELECT * FROM enc",
                    &[("ENC", "http://example.org/a")],
                ),
            ),
        ]));
        let deps = [
            depends_on("Enc", "http://example.org/a"),
            depends_on("b", "http://example.org/b"),
        ];
        let plan = build_plan(&fetcher, &[], subject_node(&deps))
            .await
            .expect("one artifact, one table");
        let mut labels = labels_by_target(&plan)
            .into_values()
            .find(|labels| labels.len() > 1)
            .expect("the shared artifact keeps both labels");
        labels.sort();
        assert_eq!(labels, ["ENC", "Enc"]);
        let (result, _) = run_plan(
            3,
            limits(100, 100),
            &plan,
            "SELECT x.id FROM \"Enc\" x JOIN \"ENC\" y ON y.id = x.id JOIN b ON b.id = x.id",
        )
        .await
        .expect("the plan runs");
        assert_eq!(result.rows.len(), 3);
    }

    #[tokio::test]
    async fn inline_context_artifact_satisfies_a_dependency_the_fetcher_cannot_resolve() {
        let fetcher = MapFetcher(HashMap::new());
        let inline = vec![view_definition("http://example.org/inline-leaf")];
        let deps = vec![depends_on("t", "http://example.org/inline-leaf")];
        let plan = build_plan(&fetcher, &inline, subject_node(&deps))
            .await
            .expect("inline artifact should resolve when the fetcher has nothing at that url");
        assert_eq!(plan.node_count(), 1);
        assert_eq!(
            plan.dependencies,
            [DependencyOrigin::Context {
                digest: super::super::authz::definition_digest(&inline[0])
            }]
        );
    }

    /// The plan says where each definition came from (#3497): the version
    /// read for a stored one, a digest for one only `context` supplied, and
    /// one entry for a dependency two consumers share.
    #[tokio::test]
    async fn the_plan_records_where_each_dependency_came_from() {
        let stored_url = "http://example.org/stored-leaf";
        let context_url = "http://example.org/context-leaf";
        let mut stored = view_definition(stored_url);
        stored["id"] = json!("stored-leaf");
        let fetcher = MapFetcher(HashMap::from([(stored_url.to_string(), stored)]));
        let inline = vec![view_definition(context_url)];
        let deps = vec![
            depends_on("a", stored_url),
            depends_on("b", context_url),
            depends_on("c", stored_url),
        ];
        let plan = build_plan(&fetcher, &inline, subject_node(&deps))
            .await
            .expect("both dependencies resolve");
        assert_eq!(
            plan.dependencies,
            [
                DependencyOrigin::Stored {
                    version: Some("ViewDefinition/stored-leaf/_history/1".to_string())
                },
                DependencyOrigin::Context {
                    digest: super::super::authz::definition_digest(&inline[0])
                },
            ]
        );
    }

    /// Design #568: `context` fills gaps the server cannot resolve; it never
    /// overrides an artifact the server already has. The fetcher and the
    /// inline list carry distinguishable artifacts at the same URL — the
    /// fetcher's copy must be the one that lands in the plan.
    #[tokio::test]
    async fn server_storage_wins_over_a_context_entry_for_the_same_url() {
        let url = "http://example.org/dup";
        let mut server_vd = view_definition(url);
        server_vd["name"] = json!("from-storage");
        let mut context_vd = view_definition(url);
        context_vd["name"] = json!("from-context");

        let fetcher = MapFetcher(HashMap::from([(url.to_string(), server_vd)]));
        let inline = vec![context_vd];
        let deps = vec![depends_on("t", url)];
        let plan = build_plan(&fetcher, &inline, subject_node(&deps))
            .await
            .expect("plan should resolve");

        assert_eq!(plan.node_count(), 1);
        let PlanNode::Leaf { view, .. } = &plan.nodes[0] else {
            panic!("expected a leaf node");
        };
        assert_eq!(view["name"], json!("from-storage"));
    }

    /// A `context` entry can satisfy a dependency reached at any depth, not
    /// only the subject's direct ones: here the subject's direct dependency
    /// ("mid") comes from storage, but "mid"'s own dependency ("inner") is
    /// only available inline.
    #[tokio::test]
    async fn context_entry_satisfies_a_dependency_reached_through_an_intermediate_sqlview() {
        let fetcher = MapFetcher(HashMap::from([
            (
                "http://example.org/mid".to_string(),
                sql_view(
                    "http://example.org/mid",
                    "SELECT * FROM inner_t",
                    &[("inner_t", "http://example.org/inner")],
                ),
            ),
            (
                "http://example.org/leaf".to_string(),
                view_definition("http://example.org/leaf"),
            ),
        ]));
        let inline = vec![sql_view(
            "http://example.org/inner",
            "SELECT * FROM leaf_t",
            &[("leaf_t", "http://example.org/leaf")],
        )];

        let deps = vec![depends_on("mid_t", "http://example.org/mid")];
        let plan = build_plan(&fetcher, &inline, subject_node(&deps))
            .await
            .expect("plan should resolve via the context-supplied intermediate SQLView");

        assert_eq!(plan.node_count(), 3, "leaf + 2 SQLView nodes");
    }

    /// An interior SQLView's SQL is validated SELECT-only exactly like the
    /// subject's own SQL, regardless of whether the Library came from
    /// storage or `context` — the resolver does not branch by origin.
    #[tokio::test]
    async fn interior_sqlview_with_non_select_sql_is_rejected() {
        use base64::Engine as _;
        let data = base64::engine::general_purpose::STANDARD.encode(b"DELETE FROM t" as &[u8]);
        let bad = json!({
            "resourceType": "Library",
            "url": "http://example.org/bad-sql",
            "status": "active",
            "type": {"coding": [{
                "system": helios_sof::canonical::LIBRARY_TYPES_CODE_SYSTEM,
                "code": "sql-view"
            }]},
            "content": [{"contentType": "application/sql", "data": data}]
        });
        let fetcher = MapFetcher(HashMap::from([(
            "http://example.org/bad-sql".to_string(),
            bad,
        )]));
        let deps = vec![depends_on("t", "http://example.org/bad-sql")];
        let errors = build_plan(&fetcher, &[], subject_node(&deps))
            .await
            .expect_err("a non-SELECT interior SQLView must be rejected");
        assert_eq!(errors.len(), 1);
        let RestError::BadRequest { message } = &errors[0] else {
            panic!("expected a 400, got {:?}", errors[0]);
        };
        assert!(message.to_uppercase().contains("SELECT"), "{message}");
    }

    #[tokio::test]
    async fn max_nodes_cap_counts_the_whole_plan() {
        let fetcher = MapFetcher(HashMap::from([
            (
                "http://example.org/a".to_string(),
                view_definition("http://example.org/a"),
            ),
            (
                "http://example.org/b".to_string(),
                view_definition("http://example.org/b"),
            ),
        ]));
        let deps = vec![
            depends_on("a_t", "http://example.org/a"),
            depends_on("b_t", "http://example.org/b"),
        ];
        let plan = build_plan(&fetcher, &[], subject_node(&deps))
            .await
            .expect("plan should resolve");
        assert!(check_max_nodes(&plan, 2).is_ok());
        assert!(check_max_nodes(&plan, 1).is_err());
    }

    /// The walk stops at the first node past `max_nodes`: that node is
    /// fetched (it cannot be known to be a node before), the next is not.
    #[tokio::test]
    async fn node_limit_stops_the_walk_at_the_first_node_past_it() {
        let fetcher = CountingFetcher::new(
            (0..4)
                .map(|i| {
                    let url = format!("http://example.org/n/{i}");
                    (url.clone(), view_definition(&url))
                })
                .collect(),
        );
        let deps: Vec<DependsOnView> = (0..4)
            .map(|i| depends_on(&format!("t{i}"), &format!("http://example.org/n/{i}")))
            .collect();

        let errors = build_plan(
            &fetcher,
            &[],
            SubjectNode {
                max_nodes: 2,
                ..subject_node(&deps)
            },
        )
        .await
        .expect_err("a 4-node graph must exceed max_nodes = 2");

        assert_eq!(errors.len(), 1, "{errors:?}");
        let RestError::UnprocessableEntity { message } = &errors[0] else {
            panic!("expected a 422, got {:?}", errors[0]);
        };
        assert_eq!(message, "dependency graph has 3 nodes; max allowed is 2");
        assert_eq!(*message, check_max_nodes_message(3, 2));
        assert_eq!(
            fetcher.fetched(),
            vec![
                "http://example.org/n/0",
                "http://example.org/n/1",
                "http://example.org/n/2",
            ],
            "n/3 must never be fetched"
        );
    }

    /// A SQLView counts when it is accepted, before its children are
    /// fetched, so a deep chain is bounded rather than fetched in full.
    #[tokio::test]
    async fn node_limit_counts_a_sqlview_before_its_children_are_fetched() {
        let fetcher = CountingFetcher::new(HashMap::from([
            (
                "http://example.org/v1".to_string(),
                sql_view(
                    "http://example.org/v1",
                    "SELECT * FROM t2",
                    &[("t2", "http://example.org/v2")],
                ),
            ),
            (
                "http://example.org/v2".to_string(),
                sql_view(
                    "http://example.org/v2",
                    "SELECT * FROM t3",
                    &[("t3", "http://example.org/v3")],
                ),
            ),
            (
                "http://example.org/v3".to_string(),
                sql_view(
                    "http://example.org/v3",
                    "SELECT * FROM leaf_t",
                    &[("leaf_t", "http://example.org/leaf")],
                ),
            ),
            (
                "http://example.org/leaf".to_string(),
                view_definition("http://example.org/leaf"),
            ),
        ]));
        let deps = vec![depends_on("t1", "http://example.org/v1")];

        let errors = build_plan(
            &fetcher,
            &[],
            SubjectNode {
                max_nodes: 2,
                ..subject_node(&deps)
            },
        )
        .await
        .expect_err("a 4-node chain must exceed max_nodes = 2");

        assert_eq!(errors.len(), 1, "{errors:?}");
        let RestError::UnprocessableEntity { message } = &errors[0] else {
            panic!("expected a 422, got {:?}", errors[0]);
        };
        assert_eq!(message, "dependency graph has 3 nodes; max allowed is 2");
        assert_eq!(
            fetcher.fetched(),
            vec![
                "http://example.org/v1",
                "http://example.org/v2",
                "http://example.org/v3",
            ],
            "the leaf below the third SQLView must never be fetched"
        );
    }

    /// A graph of exactly `max_nodes` nodes is accepted, and a node shared
    /// by two consumers counts once.
    #[tokio::test]
    async fn node_limit_equal_to_the_plan_size_is_accepted_and_a_shared_node_counts_once() {
        let fetcher = MapFetcher(HashMap::from([
            (
                "http://example.org/a".to_string(),
                sql_view(
                    "http://example.org/a",
                    "SELECT * FROM s",
                    &[("s", "http://example.org/shared")],
                ),
            ),
            (
                "http://example.org/b".to_string(),
                sql_view(
                    "http://example.org/b",
                    "SELECT * FROM s",
                    &[("s", "http://example.org/shared")],
                ),
            ),
            (
                "http://example.org/shared".to_string(),
                view_definition("http://example.org/shared"),
            ),
        ]));
        let deps = vec![
            depends_on("a_t", "http://example.org/a"),
            depends_on("b_t", "http://example.org/b"),
        ];

        let plan = build_plan(
            &fetcher,
            &[],
            SubjectNode {
                max_nodes: 3,
                ..subject_node(&deps)
            },
        )
        .await
        .expect("shared + a + b = 3 nodes fits max_nodes = 3");

        assert_eq!(plan.node_count(), 3);
        assert!(check_max_nodes(&plan, 3).is_ok());
    }

    /// A SQLView dependency is named by its Library `name`, falling back to
    /// its canonical URL; the name is what a row-cap error reports (#1473).
    #[tokio::test]
    async fn sqlview_node_records_its_name_or_url() {
        let named_url = "http://example.org/named-view";
        let unnamed_url = "http://example.org/unnamed-view";
        let leaf_url = "http://example.org/leaf";
        let mut named = sql_view(named_url, "SELECT * FROM l", &[("l", leaf_url)]);
        named["name"] = json!("female_patients");
        let unnamed = sql_view(unnamed_url, "SELECT * FROM l", &[("l", leaf_url)]);
        let fetcher = MapFetcher(HashMap::from([
            (leaf_url.to_string(), view_definition(leaf_url)),
            (named_url.to_string(), named),
            (unnamed_url.to_string(), unnamed),
        ]));
        let deps = vec![
            depends_on("named_t", named_url),
            depends_on("unnamed_t", unnamed_url),
        ];
        let plan = build_plan(&fetcher, &[], subject_node(&deps))
            .await
            .expect("plan should resolve");
        let names: Vec<&str> = plan
            .nodes
            .iter()
            .filter_map(|n| match n {
                PlanNode::SqlView { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(names, vec!["female_patients", unnamed_url]);
    }

    // ------------------------------------------------------------------
    // Phase 2 — the per-dependency row cap (#1473). Runs `execute_plan`
    // against a stub `SofRunner`; no HTTP and no storage.
    // ------------------------------------------------------------------

    /// A `SofRunner` that yields `rows` rows of `{"id": "p<i>"}`, then ends.
    struct RowsRunner {
        rows: usize,
    }

    #[async_trait]
    impl SofRunner for RowsRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            let rows = (0..self.rows).map(|i| Ok(json!({"id": format!("p{i}")})));
            Ok(Box::pin(futures::stream::iter(rows)))
        }

        fn runner_name(&self) -> &'static str {
            "rows-test-runner"
        }
    }

    fn named_view_definition(name: &str) -> Value {
        let mut view = view_definition(&format!("http://example.org/{name}"));
        view["name"] = json!(name);
        view
    }

    fn edge(label: &str, target: &str) -> Edge {
        Edge {
            label: label.to_string(),
            target_internal_name: target.to_string(),
        }
    }

    async fn run_plan(
        runner_rows: usize,
        limits: ExecLimits,
        plan: &GraphPlan,
        subject_sql: &str,
    ) -> Result<(QueryResult, Vec<TableSchema>), SqlQueryError> {
        let runner: Arc<dyn SofRunner> = Arc::new(RowsRunner { rows: runner_rows });
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        execute_plan(
            &runner,
            &tenant,
            &ViewFilters::default(),
            plan,
            subject_sql,
            &[],
            limits,
        )
        .await
    }

    fn limits(max_source_rows_per_vd: usize, max_rows: usize) -> ExecLimits {
        ExecLimits {
            max_source_rows_per_vd,
            max_rows,
            timeout_secs: 5,
            bound_materialization: true,
            deadline: None,
            peek: false,
            peek_order: PeekOrder::Preserve,
        }
    }

    fn leaf_plan(label_edges: Vec<Edge>) -> GraphPlan {
        GraphPlan {
            nodes: vec![PlanNode::Leaf {
                internal_name: "__sof_node_0".to_string(),
                view: named_view_definition("observation_flat"),
            }],
            dependencies: Vec::new(),
            subject_edges: label_edges,
        }
    }

    async fn run_plan_counting(
        runner_rows: usize,
        limits: ExecLimits,
        plan: &GraphPlan,
        subject_sql: &str,
        materialized: &AtomicUsize,
    ) -> Result<(QueryResult, Vec<TableSchema>), SqlQueryError> {
        let runner: Arc<dyn SofRunner> = Arc::new(RowsRunner { rows: runner_rows });
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        execute_plan_counting(
            &runner,
            &tenant,
            &ViewFilters::default(),
            plan,
            subject_sql,
            &[],
            limits,
            LeafSlices::Unbounded,
            materialized,
        )
        .await
    }

    #[tokio::test]
    async fn a_run_that_fails_on_the_row_cap_still_counts_its_rows_for_the_trim() {
        use crate::memory_trim::{TRIM_AFTER_ROWS, should_trim_after_rows};
        // ViewDefinition dependency: the cap is hit with `cap` rows loaded.
        let cap = TRIM_AFTER_ROWS;
        let counted = AtomicUsize::new(0);
        let plan = leaf_plan(vec![edge("obs", "__sof_node_0")]);
        run_plan_counting(
            cap + 10,
            limits(cap, 1000),
            &plan,
            "SELECT * FROM obs",
            &counted,
        )
        .await
        .err()
        .expect("the dependency exceeds its cap");
        let n = counted.load(Ordering::Relaxed);
        assert_eq!(n, cap);
        assert!(should_trim_after_rows(n));

        // SQLView: the over-cap result is counted before the error returns.
        let plan = GraphPlan {
            nodes: vec![
                PlanNode::Leaf {
                    internal_name: "__sof_node_0".to_string(),
                    view: named_view_definition("patients"),
                },
                PlanNode::SqlView {
                    internal_name: "__sof_node_1".to_string(),
                    sql: "SELECT a.id FROM base a, base b".to_string(),
                    edges: vec![edge("base", "__sof_node_0")],
                    name: "pairs".to_string(),
                },
            ],
            dependencies: Vec::new(),
            subject_edges: vec![edge("pairs_t", "__sof_node_1")],
        };
        let counted = AtomicUsize::new(0);
        run_plan_counting(3, limits(5, 1000), &plan, "SELECT * FROM pairs_t", &counted)
            .await
            .err()
            .expect("the 9-row SQLView exceeds the cap");
        // 3 leaf rows, then the cap + 1 rows the SQLView query was allowed.
        assert_eq!(counted.load(Ordering::Relaxed), 3 + 6);
    }

    #[tokio::test]
    async fn leaf_dependency_over_the_cap_names_label_view_cap_and_setting() {
        let plan = leaf_plan(vec![edge("obs", "__sof_node_0")]);
        let err = run_plan(10, limits(3, 1000), &plan, "SELECT * FROM obs")
            .await
            .err()
            .expect("a 10-row dependency must exceed a cap of 3");
        let SqlQueryError::DependencyRowCapExceeded {
            label,
            kind,
            view,
            max,
        } = &err
        else {
            panic!("expected DependencyRowCapExceeded, got {err:?}");
        };
        assert_eq!(label, "obs");
        assert_eq!(*kind, DependencyKind::ViewDefinition);
        assert_eq!(view, "observation_flat");
        assert_eq!(*max, 3);

        let text = err.to_string();
        for needle in [
            "dependency 'obs'",
            "(ViewDefinition observation_flat)",
            "more than 3 rows",
            "HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in: {text}");
        }
    }

    /// The cap is inclusive: a dependency of exactly `max` rows is fine.
    #[tokio::test]
    async fn leaf_dependency_at_the_cap_still_runs() {
        let plan = leaf_plan(vec![edge("obs", "__sof_node_0")]);
        let (result, _) = run_plan(3, limits(3, 1000), &plan, "SELECT * FROM obs")
            .await
            .expect("a dependency of exactly the cap must run");
        assert_eq!(result.rows.len(), 3);
    }

    /// A [`MapFetcher`] that also answers terminology dependencies (#1824).
    struct TerminologyFetcher {
        artifacts: MapFetcher,
        terminology: HashMap<String, TerminologyRelation>,
    }

    #[async_trait]
    impl ArtifactFetcher for TerminologyFetcher {
        async fn fetch(&self, url: &str) -> Result<StoredArtifact, RestError> {
            self.artifacts.fetch(url).await
        }

        async fn fetch_terminology(
            &self,
            url: &str,
        ) -> Result<Option<TerminologyRelation>, RestError> {
            Ok(self.terminology.get(url).cloned())
        }
    }

    fn value_set_relation(codes: &[&str]) -> TerminologyRelation {
        TerminologyRelation {
            kind: TerminologyKind::ValueSet,
            rows: codes
                .iter()
                .map(|c| {
                    json!({"system": "http://s", "version": null, "code": c,
                           "display": null, "inactive": null})
                })
                .collect(),
        }
    }

    /// A ValueSet dependency is a leaf whose label joins like any table: the
    /// spec's semi-join example shape.
    #[tokio::test]
    async fn value_set_dependency_is_joinable_by_label() {
        let vd_url = "http://example.org/patients";
        let vs_url = "http://example.org/vs";
        let fetcher = TerminologyFetcher {
            artifacts: MapFetcher(HashMap::from([(
                vd_url.to_string(),
                view_definition(vd_url),
            )])),
            terminology: HashMap::from([(vs_url.to_string(), value_set_relation(&["p1", "p3"]))]),
        };
        let deps = vec![depends_on("pts", vd_url), depends_on("cardio", vs_url)];
        let plan = build_plan(&fetcher, &[], subject_node(&deps))
            .await
            .expect("plan should resolve");
        assert!(
            plan.nodes
                .iter()
                .any(|n| matches!(n, PlanNode::Terminology { name, .. } if name == vs_url))
        );

        let (result, _) = run_plan(
            5,
            limits(100, 100),
            &plan,
            "SELECT p.id FROM pts p WHERE EXISTS \
             (SELECT 1 FROM cardio c WHERE c.code = p.id) ORDER BY p.id",
        )
        .await
        .expect("query should run");
        assert_eq!(
            result.rows,
            vec![vec![Some(json!("p1"))], vec![Some(json!("p3"))]]
        );
    }

    /// A dependency that is neither a view nor terminology is still a 404.
    #[tokio::test]
    async fn unknown_dependency_is_still_not_found() {
        let fetcher = TerminologyFetcher {
            artifacts: MapFetcher(HashMap::new()),
            terminology: HashMap::new(),
        };
        let deps = vec![depends_on("x", "http://example.org/nothing")];
        let errors = build_plan(&fetcher, &[], subject_node(&deps))
            .await
            .expect_err("unresolvable");
        assert!(matches!(errors.as_slice(), [RestError::NotFound { .. }]));
    }

    #[tokio::test]
    async fn terminology_dependency_over_the_cap_names_its_kind() {
        let plan = GraphPlan {
            nodes: vec![PlanNode::Terminology {
                internal_name: "__sof_node_0".to_string(),
                relation: value_set_relation(&["a", "b", "c"]),
                name: "http://example.org/vs".to_string(),
            }],
            dependencies: Vec::new(),
            subject_edges: vec![edge("vs", "__sof_node_0")],
        };
        let err = run_plan(0, limits(2, 100), &plan, "SELECT * FROM vs")
            .await
            .err()
            .expect("3 rows exceed a cap of 2");
        assert!(matches!(
            err,
            SqlQueryError::DependencyRowCapExceeded {
                kind: DependencyKind::ValueSet,
                ..
            }
        ));
    }

    /// How a [`FailingStoreRunner`]'s store fails.
    #[derive(Clone, Copy)]
    enum StoreFailure {
        /// `run_view` itself returns `SofError::Unavailable`.
        UnavailableAtStart,
        /// One good row, then an `Unavailable` row error.
        UnavailableMidStream,
        /// One good row, then a `Storage` row error (a server fault).
        StorageMidStream,
        /// `run_view` itself returns `SofError::Backend` (a server fault).
        BackendAtStart,
        /// `run_view` itself returns `SofError::Timeout` (the store stopped
        /// the view's statement at its time limit).
        TimeoutAtStart,
        /// One good row, then a `Timeout` row error.
        TimeoutMidStream,
        /// One good row, then an `InvalidViewDefinition` row error (the
        /// in-process engine refusing the view on a resource).
        InvalidViewMidStream,
    }

    /// A `SofRunner` whose store fails the way `failure` says.
    struct FailingStoreRunner {
        failure: StoreFailure,
    }

    const UNAVAILABLE_TEXT: &str = "failed to read object body after 3 attempts: connection reset";
    const TIMEOUT_TEXT: &str =
        "row error: ERROR (SQLSTATE 57014): canceling statement due to statement timeout";
    const ROW_BUDGET_TEXT: &str = "one resource expands to more than 1000000 row combinations";

    #[async_trait]
    impl SofRunner for FailingStoreRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            let rows = match self.failure {
                StoreFailure::UnavailableAtStart => {
                    return Err(SofError::Unavailable(UNAVAILABLE_TEXT.to_string()));
                }
                StoreFailure::BackendAtStart => {
                    return Err(SofError::Backend("connection refused".to_string()));
                }
                StoreFailure::UnavailableMidStream => vec![
                    Ok(json!({"id": "p0"})),
                    Err(SofError::Unavailable(UNAVAILABLE_TEXT.to_string())),
                ],
                StoreFailure::StorageMidStream => vec![
                    Ok(json!({"id": "p0"})),
                    Err(SofError::Storage("bucket unreachable".to_string())),
                ],
                StoreFailure::TimeoutAtStart => {
                    return Err(SofError::Timeout(TIMEOUT_TEXT.to_string()));
                }
                StoreFailure::TimeoutMidStream => vec![
                    Ok(json!({"id": "p0"})),
                    Err(SofError::Timeout(TIMEOUT_TEXT.to_string())),
                ],
                StoreFailure::InvalidViewMidStream => vec![
                    Ok(json!({"id": "p0"})),
                    Err(SofError::InvalidViewDefinition(ROW_BUDGET_TEXT.to_string())),
                ],
            };
            Ok(Box::pin(futures::stream::iter(rows)))
        }

        fn runner_name(&self) -> &'static str {
            "failing-store-test-runner"
        }
    }

    async fn run_plan_over_failing_store(failure: StoreFailure) -> SqlQueryError {
        let runner: Arc<dyn SofRunner> = Arc::new(FailingStoreRunner { failure });
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let plan = leaf_plan(vec![edge("obs", "__sof_node_0")]);
        execute_plan(
            &runner,
            &tenant,
            &ViewFilters::default(),
            &plan,
            "SELECT * FROM obs",
            &[],
            limits(1000, 1000),
        )
        .await
        .err()
        .expect("a failing store must fail the plan")
    }

    /// #2048: a store that is unavailable keeps that fact through the plan, so
    /// a SQL Query run answers 503 like a ViewDefinition run, whether the store
    /// fails when the dependency starts or partway through its rows.
    #[tokio::test]
    async fn an_unavailable_store_is_a_503() {
        for failure in [
            StoreFailure::UnavailableAtStart,
            StoreFailure::UnavailableMidStream,
        ] {
            let err = run_plan_over_failing_store(failure).await;
            let SqlQueryError::SourceUnavailable(message) = &err else {
                panic!("expected SourceUnavailable, got {err:?}");
            };
            assert_eq!(message, UNAVAILABLE_TEXT);

            let rest = sqlquery_err_to_rest(err);
            assert!(
                matches!(rest, RestError::ServiceUnavailable { .. }),
                "got {rest:?}"
            );
            assert_eq!(
                rest.client_response().0,
                axum::http::StatusCode::SERVICE_UNAVAILABLE
            );
        }
    }

    /// Only an unavailable store is a 503: any other source failure is still a
    /// server fault (500), at the start of the dependency or partway through.
    #[tokio::test]
    async fn other_store_failures_stay_source_stream() {
        for failure in [StoreFailure::StorageMidStream, StoreFailure::BackendAtStart] {
            let err = run_plan_over_failing_store(failure).await;
            assert!(
                matches!(err, SqlQueryError::SourceStream(_)),
                "expected SourceStream, got {err:?}"
            );
            assert_eq!(
                sqlquery_err_to_rest(err).client_response().0,
                axum::http::StatusCode::INTERNAL_SERVER_ERROR
            );
        }
    }

    /// #2577: a store that stops the view's statement at its time limit keeps
    /// that fact through the plan, whether it fails when the dependency starts
    /// or partway through its rows: the run answers 504 with code `timeout`,
    /// not 500, and names the configured budget.
    #[tokio::test]
    async fn a_statement_the_store_cancelled_is_a_504() {
        for failure in [StoreFailure::TimeoutAtStart, StoreFailure::TimeoutMidStream] {
            let err = run_plan_over_failing_store(failure).await;
            assert!(
                matches!(err, SqlQueryError::Timeout { secs: 5 }),
                "expected Timeout at the plan's 5 s budget, got {err:?}"
            );
            let (status, code, message) = sqlquery_err_to_rest(err).client_response();
            assert_eq!(status, axum::http::StatusCode::GATEWAY_TIMEOUT);
            assert_eq!(code, "timeout");
            assert!(message.contains("5-second"), "names the budget: {message}");
        }
    }

    /// #3776: a view the runner refuses while evaluating it (a resource past
    /// its row combination budget) is the caller's to fix: the run answers
    /// 422 with the runner's message, not 500.
    #[tokio::test]
    async fn a_view_refused_while_it_is_evaluated_is_a_422() {
        let err = run_plan_over_failing_store(StoreFailure::InvalidViewMidStream).await;
        let SqlQueryError::MalformedLibrary(ref message) = err else {
            panic!("expected MalformedLibrary, got {err:?}");
        };
        assert!(message.contains(ROW_BUDGET_TEXT), "{message}");
        assert_eq!(
            sqlquery_err_to_rest(err).client_response().0,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        );
    }

    /// A `SofRunner` that records the statement budget it was given and
    /// yields one row per view.
    struct BudgetRecordingRunner {
        budget: Arc<std::sync::Mutex<Option<Duration>>>,
    }

    #[async_trait]
    impl SofRunner for BudgetRecordingRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            Ok(Box::pin(futures::stream::iter(vec![Ok(
                json!({"id": "p0"}),
            )])))
        }

        fn runner_name(&self) -> &'static str {
            "budget-recording-test-runner"
        }

        fn with_statement_timeout(&self, budget: Duration) -> Option<Arc<dyn SofRunner>> {
            *self.budget.lock().unwrap() = Some(budget);
            Some(Arc::new(BudgetRecordingRunner {
                budget: Arc::clone(&self.budget),
            }))
        }
    }

    /// #2577: the plan asks the runner for a clone bounded by the query's
    /// timeout before it materializes any dependency, so a runner that executes
    /// views as backend statements runs them under that budget.
    #[tokio::test]
    async fn dependencies_are_materialized_by_a_runner_bounded_by_the_query_timeout() {
        let budget = Arc::new(std::sync::Mutex::new(None));
        let runner: Arc<dyn SofRunner> = Arc::new(BudgetRecordingRunner {
            budget: Arc::clone(&budget),
        });
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let plan = leaf_plan(vec![edge("obs", "__sof_node_0")]);
        let (result, _) = execute_plan(
            &runner,
            &tenant,
            &ViewFilters::default(),
            &plan,
            "SELECT * FROM obs",
            &[],
            ExecLimits {
                max_source_rows_per_vd: 1000,
                max_rows: 1000,
                timeout_secs: 7,
                bound_materialization: true,
                deadline: None,
                peek: false,
                peek_order: PeekOrder::Preserve,
            },
        )
        .await
        .expect("the plan runs");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(*budget.lock().unwrap(), Some(Duration::from_secs(7)));
    }

    /// A `SofRunner` that keeps the last ViewDefinition it was asked to run
    /// and yields one row.
    struct ViewRecordingRunner {
        seen: Arc<std::sync::Mutex<Option<Value>>>,
    }

    #[async_trait]
    impl SofRunner for ViewRecordingRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            view_definition: Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            *self.seen.lock().unwrap() = Some(view_definition);
            Ok(Box::pin(futures::stream::iter(vec![Ok(
                json!({"id": "o1", "status": "final"}),
            )])))
        }

        fn runner_name(&self) -> &'static str {
            "view-recording-test-runner"
        }
    }

    fn typed_observation_view() -> Value {
        json!({
            "resourceType": "ViewDefinition", "resource": "Observation",
            "name": "obs_flat", "url": "http://example.org/obs_flat",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "status", "path": "status", "type": "code"}
            ]}]
        })
    }

    async fn view_seen_for(subject_edges: Vec<Edge>, subject_sql: &str) -> Value {
        let seen = Arc::new(std::sync::Mutex::new(None));
        let runner: Arc<dyn SofRunner> = Arc::new(ViewRecordingRunner {
            seen: Arc::clone(&seen),
        });
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let plan = GraphPlan {
            nodes: vec![PlanNode::Leaf {
                internal_name: "__sof_node_0".to_string(),
                view: typed_observation_view(),
            }],
            dependencies: Vec::new(),
            subject_edges,
        };
        execute_plan(
            &runner,
            &tenant,
            &ViewFilters::default(),
            &plan,
            subject_sql,
            &[],
            limits(1000, 1000),
        )
        .await
        .expect("the plan runs");
        let seen = seen.lock().unwrap().clone();
        seen.expect("the runner was asked for the view")
    }

    /// #2574: a plain filter of the subject's WHERE on a typed column of its
    /// one dependency reaches the runner as a `where` of the view.
    #[tokio::test]
    async fn a_plain_where_filter_is_pushed_into_the_dependency_view() {
        let seen = view_seen_for(
            vec![edge("obs", "__sof_node_0")],
            "SELECT id FROM obs o WHERE o.status = 'final' AND id IS NOT NULL",
        )
        .await;
        assert_eq!(
            seen["where"],
            json!([{"path": "(status) = 'final'"}, {"path": "(id).exists()"}])
        );
    }

    /// Labels that differ only in case are one table, so the filter is pushed
    /// whichever of the spellings the SQL uses.
    #[tokio::test]
    async fn a_filter_is_pushed_into_a_dependency_with_two_spellings_of_one_label() {
        for table in ["obs", "OBS", "\"Obs\"", "\"obs\""] {
            let seen = view_seen_for(
                vec![edge("Obs", "__sof_node_0"), edge("obs", "__sof_node_0")],
                &format!("SELECT id FROM {table} WHERE status = 'final'"),
            )
            .await;
            assert_eq!(
                seen["where"],
                json!([{"path": "(status) = 'final'"}]),
                "{table}"
            );
        }
    }

    /// A dependency read under two labels, or by a query that is not one
    /// plain SELECT over it, is run as declared: the filter stays in the SQL.
    #[tokio::test]
    async fn a_filter_is_not_pushed_when_the_dependency_has_two_labels_or_the_sql_is_not_plain() {
        let two_labels = view_seen_for(
            vec![edge("a", "__sof_node_0"), edge("b", "__sof_node_0")],
            "SELECT a.id FROM a WHERE a.status = 'final'",
        )
        .await;
        assert!(two_labels.get("where").is_none(), "{two_labels}");

        let joined = view_seen_for(
            vec![edge("obs", "__sof_node_0")],
            "SELECT x.id FROM obs x JOIN obs y ON x.id = y.id WHERE x.status = 'final'",
        )
        .await;
        assert!(joined.get("where").is_none(), "{joined}");
    }

    /// A `SofRunner` whose view never yields a row nor ends.
    struct StalledStoreRunner;

    #[async_trait]
    impl SofRunner for StalledStoreRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            Ok(Box::pin(futures::stream::pending()))
        }

        fn runner_name(&self) -> &'static str {
            "stalled-store-test-runner"
        }
    }

    /// #2577: materializing a dependency is bounded by the query's timeout
    /// whatever the runner, so a store that never answers ends the run as a
    /// timeout at the budget instead of holding the request open.
    #[tokio::test]
    async fn a_dependency_that_outlives_the_budget_is_a_timeout() {
        let runner: Arc<dyn SofRunner> = Arc::new(StalledStoreRunner);
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let plan = leaf_plan(vec![edge("obs", "__sof_node_0")]);
        let started = std::time::Instant::now();
        let err = execute_plan(
            &runner,
            &tenant,
            &ViewFilters::default(),
            &plan,
            "SELECT * FROM obs",
            &[],
            ExecLimits {
                max_source_rows_per_vd: 1000,
                max_rows: 1000,
                timeout_secs: 1,
                bound_materialization: true,
                deadline: None,
                peek: false,
                peek_order: PeekOrder::Preserve,
            },
        )
        .await
        .err()
        .expect("a stalled store must not hold the plan open");
        assert!(
            matches!(err, SqlQueryError::Timeout { secs: 1 }),
            "got {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the budget, not the test harness, ended the run"
        );
    }

    /// A `SofRunner` whose view yields its one row only after `delay`.
    struct SlowStoreRunner {
        delay: Duration,
    }

    #[async_trait]
    impl SofRunner for SlowStoreRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            let delay = self.delay;
            Ok(Box::pin(futures::stream::once(async move {
                tokio::time::sleep(delay).await;
                Ok(json!({"id": "p0"}))
            })))
        }

        fn runner_name(&self) -> &'static str {
            "slow-store-test-runner"
        }
    }

    /// #2577: an export job (`bound_materialization: false`) reads a
    /// dependency for as long as it takes; only its statements are bounded,
    /// by the runner. The same slow dependency ends a `$sql-run` at the
    /// budget.
    #[tokio::test]
    async fn an_export_dependency_may_outlive_the_statement_budget() {
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let plan = leaf_plan(vec![edge("obs", "__sof_node_0")]);
        for bound_materialization in [false, true] {
            let runner: Arc<dyn SofRunner> = Arc::new(SlowStoreRunner {
                delay: Duration::from_millis(1500),
            });
            let outcome = execute_plan(
                &runner,
                &tenant,
                &ViewFilters::default(),
                &plan,
                "SELECT * FROM obs",
                &[],
                ExecLimits {
                    max_source_rows_per_vd: 1000,
                    max_rows: 1000,
                    timeout_secs: 1,
                    bound_materialization,
                    deadline: None,
                    peek: false,
                    peek_order: PeekOrder::Preserve,
                },
            )
            .await;
            if bound_materialization {
                let err = outcome.err().expect("a $sql-run ends at the budget");
                assert!(
                    matches!(err, SqlQueryError::Timeout { secs: 1 }),
                    "got {err:?}"
                );
            } else {
                let (result, _) = outcome.expect("an export reads the dependency through");
                assert_eq!(result.rows.len(), 1);
            }
        }
    }

    /// A node reached under two labels is named by the alphabetically first,
    /// so the message does not depend on hash order.
    #[tokio::test]
    async fn dependency_with_two_labels_is_named_by_the_first_alphabetically() {
        let plan = leaf_plan(vec![
            edge("zeta", "__sof_node_0"),
            edge("alpha", "__sof_node_0"),
        ]);
        let err = run_plan(10, limits(3, 1000), &plan, "SELECT * FROM alpha")
            .await
            .err()
            .expect("must exceed the cap");
        assert!(
            matches!(&err, SqlQueryError::DependencyRowCapExceeded { label, .. } if label == "alpha"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn sqlview_dependency_over_the_cap_names_label_view_cap_and_setting() {
        // `patients` yields 3 rows (within a cap of 5); the SQLView built on
        // it cross-joins them with themselves into 9 rows (over it).
        let plan = GraphPlan {
            nodes: vec![
                PlanNode::Leaf {
                    internal_name: "__sof_node_0".to_string(),
                    view: named_view_definition("patients"),
                },
                PlanNode::SqlView {
                    internal_name: "__sof_node_1".to_string(),
                    sql: "SELECT a.id FROM base a, base b".to_string(),
                    edges: vec![edge("base", "__sof_node_0")],
                    name: "pairs".to_string(),
                },
            ],
            dependencies: Vec::new(),
            subject_edges: vec![edge("pairs_t", "__sof_node_1")],
        };
        let err = run_plan(3, limits(5, 1000), &plan, "SELECT * FROM pairs_t")
            .await
            .err()
            .expect("the 9-row SQLView must exceed a cap of 5");
        let SqlQueryError::DependencyRowCapExceeded {
            label,
            kind,
            view,
            max,
        } = &err
        else {
            panic!("expected DependencyRowCapExceeded, got {err:?}");
        };
        assert_eq!(label, "pairs_t");
        assert_eq!(*kind, DependencyKind::SqlView);
        assert_eq!(view, "pairs");
        assert_eq!(*max, 5);

        let text = err.to_string();
        for needle in [
            "dependency 'pairs_t'",
            "(SQL View pairs)",
            "more than 5 rows",
            "HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD",
        ] {
            assert!(text.contains(needle), "missing {needle:?} in: {text}");
        }
        assert!(!text.contains("(ViewDefinition pairs)"), "{text}");
    }

    /// The SQLView node table is fed by moving the result's cells, so the
    /// values and their SQLite storage classes must match the result's:
    /// a column whose first value is NULL and a column mixing integers and
    /// text keep the same `typeof()` per row, and no row is lost.
    #[tokio::test]
    async fn sqlview_node_keeps_cell_values_and_storage_classes() {
        let plan = GraphPlan {
            nodes: vec![
                PlanNode::Leaf {
                    internal_name: "__sof_node_0".to_string(),
                    view: named_view_definition("patients"),
                },
                PlanNode::SqlView {
                    internal_name: "__sof_node_1".to_string(),
                    sql: "SELECT CASE WHEN id = 'p0' THEN NULL ELSE 7 END AS n, \
                          CASE WHEN id IN ('p0', 'p1') THEN 1 ELSE 'x' END AS m, \
                          id FROM base"
                        .to_string(),
                    edges: vec![edge("base", "__sof_node_0")],
                    name: "mixed".to_string(),
                },
            ],
            dependencies: Vec::new(),
            subject_edges: vec![edge("mixed_t", "__sof_node_1")],
        };
        let (result, _) = run_plan(
            6,
            limits(100, 100),
            &plan,
            "SELECT typeof(n), typeof(m), COUNT(*) FROM mixed_t GROUP BY 1, 2 ORDER BY 1, 2",
        )
        .await
        .expect("the SQLView node must materialize");
        assert_eq!(
            result.rows,
            vec![
                vec![
                    Some(json!("integer")),
                    Some(json!("integer")),
                    Some(json!(1))
                ],
                vec![Some(json!("integer")), Some(json!("text")), Some(json!(4))],
                vec![Some(json!("null")), Some(json!("integer")), Some(json!(1))],
            ]
        );
    }

    /// The subject's own result is not a dependency: it is silently
    /// truncated at `max_rows` (SoF v2 PR #353), never an error.
    #[tokio::test]
    async fn subject_result_over_max_rows_is_truncated_not_an_error() {
        let plan = leaf_plan(vec![edge("obs", "__sof_node_0")]);
        let (result, _) = run_plan(10, limits(100, 4), &plan, "SELECT * FROM obs")
            .await
            .expect("the subject's own cap truncates");
        assert_eq!(result.rows.len(), 4);
    }

    #[tokio::test]
    async fn subject_over_the_depends_on_limit_is_one_error_before_any_fetch() {
        let fetcher = MapFetcher(HashMap::new());
        let deps: Vec<DependsOnView> = (0..5)
            .map(|i| depends_on(&format!("t{i}"), &format!("http://example.org/none/{i}")))
            .collect();
        let errors = build_plan(
            &fetcher,
            &[],
            SubjectNode {
                max_depends_on: 4,
                ..subject_node(&deps)
            },
        )
        .await
        .expect_err("5 depends-on entries must exceed a limit of 4");
        assert_eq!(errors.len(), 1, "no dependency may be fetched: {errors:?}");
        let RestError::BadRequest { message } = &errors[0] else {
            panic!("expected BadRequest, got {:?}", errors[0]);
        };
        assert!(
            message.contains("declares 5") && message.contains("at most 4"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn sqlview_over_the_depends_on_limit_is_rejected_before_its_children_are_fetched() {
        let children: Vec<(String, String)> = (0..5)
            .map(|i| (format!("c{i}"), format!("http://example.org/none/{i}")))
            .collect();
        let child_refs: Vec<(&str, &str)> = children
            .iter()
            .map(|(l, u)| (l.as_str(), u.as_str()))
            .collect();
        let fetcher = MapFetcher(HashMap::from([(
            "http://example.org/mid".to_string(),
            sql_view("http://example.org/mid", "SELECT * FROM a_t", &child_refs),
        )]));
        let deps = vec![depends_on("mid_t", "http://example.org/mid")];
        let errors = build_plan(
            &fetcher,
            &[],
            SubjectNode {
                max_depends_on: 4,
                ..subject_node(&deps)
            },
        )
        .await
        .expect_err("the SQLView declares 5 depends-on entries");
        assert_eq!(errors.len(), 1, "children must not be fetched: {errors:?}");
        let RestError::BadRequest { message } = &errors[0] else {
            panic!("expected BadRequest, got {:?}", errors[0]);
        };
        assert!(message.contains("http://example.org/mid"), "{message}");
        assert!(
            message.contains("declares 5") && message.contains("at most 4"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn exactly_the_depends_on_limit_is_accepted() {
        let fetcher = MapFetcher(
            (0..4)
                .map(|i| {
                    let url = format!("http://example.org/leaf/{i}");
                    (url.clone(), view_definition(&url))
                })
                .collect(),
        );
        let deps: Vec<DependsOnView> = (0..4)
            .map(|i| depends_on(&format!("t{i}"), &format!("http://example.org/leaf/{i}")))
            .collect();
        let plan = build_plan(
            &fetcher,
            &[],
            SubjectNode {
                max_depends_on: 4,
                ..subject_node(&deps)
            },
        )
        .await
        .expect("4 entries are within a limit of 4");
        assert_eq!(plan.node_count(), 4);
    }

    /// #1799: the engine itself refuses a write that reaches execution — here the
    /// subject SQL goes straight to `execute_plan`, past `validate_select_only` —
    /// and the refusal answers 400 like the REST SELECT-only check, never a 500.
    #[tokio::test]
    async fn subject_write_refused_by_the_engine_is_a_400_not_a_500() {
        let plan = leaf_plan(vec![edge("obs", "__sof_node_0")]);
        let err = run_plan(
            3,
            limits(100, 100),
            &plan,
            "WITH c AS (SELECT 'x' AS id) INSERT INTO obs SELECT id FROM c",
        )
        .await
        .err()
        .expect("the engine must refuse an INSERT");
        assert!(matches!(err, SqlQueryError::NotSelect(_)), "{err:?}");
        let (status, code, message) = sqlquery_err_to_rest(err).client_response();
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(code, "invalid");
        assert_eq!(
            message,
            "only SELECT queries are allowed; INSERT statements are not permitted"
        );
    }

    // ------------------------------------------------------------------
    // Phase 2 — column projection (#2574): a dependency ViewDefinition is
    // run with only the columns the plan's SQL can name.
    // ------------------------------------------------------------------

    /// Records the column names of every ViewDefinition it is asked to run,
    /// and yields two rows carrying exactly those columns.
    #[derive(Default)]
    struct RecordingRunner {
        seen: std::sync::Mutex<Vec<Vec<String>>>,
    }

    #[async_trait]
    impl SofRunner for RecordingRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            view_definition: Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            let columns: Vec<String> = view_definition["select"][0]["column"]
                .as_array()
                .expect("columns")
                .iter()
                .map(|c| c["name"].as_str().expect("name").to_string())
                .collect();
            self.seen.lock().unwrap().push(columns.clone());
            let rows = (0..2).map(move |i| {
                let row: serde_json::Map<String, Value> = columns
                    .iter()
                    .map(|name| (name.clone(), json!(format!("{name}{i}"))))
                    .collect();
                Ok(Value::Object(row))
            });
            Ok(Box::pin(futures::stream::iter(rows)))
        }

        fn runner_name(&self) -> &'static str {
            "recording-test-runner"
        }
    }

    fn wide_view(name: &str, columns: &[&str]) -> Value {
        let columns: Vec<Value> = columns
            .iter()
            .map(|c| json!({"path": c, "name": c, "type": "string"}))
            .collect();
        json!({"resourceType": "ViewDefinition", "name": name, "resource": "Patient",
            "status": "active", "select": [{"column": columns}]})
    }

    async fn run_recorded(
        plan: &GraphPlan,
        subject_sql: &str,
    ) -> (QueryResult, Vec<TableSchema>, Vec<Vec<String>>) {
        let recorder = Arc::new(RecordingRunner::default());
        let runner: Arc<dyn SofRunner> = recorder.clone();
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let (result, schemas) = execute_plan(
            &runner,
            &tenant,
            &ViewFilters::default(),
            plan,
            subject_sql,
            &[],
            limits(100, 100),
        )
        .await
        .expect("plan runs");
        let seen = recorder.seen.lock().unwrap().clone();
        (result, schemas, seen)
    }

    fn wide_leaf_plan() -> GraphPlan {
        GraphPlan {
            nodes: vec![PlanNode::Leaf {
                internal_name: "__sof_node_0".to_string(),
                view: wide_view("wide", &["id", "gender", "birth", "city"]),
            }],
            dependencies: Vec::new(),
            subject_edges: vec![edge("p", "__sof_node_0")],
        }
    }

    #[tokio::test]
    async fn a_dependency_is_run_with_only_the_columns_the_sql_names() {
        let (result, schemas, seen) = run_recorded(
            &wide_leaf_plan(),
            "SELECT p.Gender AS g FROM p WHERE city IS NOT NULL ORDER BY 1",
        )
        .await;
        assert_eq!(seen, [["gender", "city"]]);
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0][0], Some(json!("gender0")));
        // The table, and the schema reported for it, hold the same columns.
        let names: Vec<_> = schemas[0].columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["gender", "city"]);
    }

    #[tokio::test]
    async fn count_star_reads_one_column_and_counts_every_row() {
        let (result, _, seen) = run_recorded(&wide_leaf_plan(), "SELECT count(*) FROM p").await;
        assert_eq!(seen, [["id"]]);
        assert_eq!(result.rows[0][0], Some(json!(2)));
    }

    #[tokio::test]
    async fn joined_dependencies_keep_only_their_own_qualified_columns() {
        let plan = GraphPlan {
            nodes: vec![
                PlanNode::Leaf {
                    internal_name: "__sof_node_0".to_string(),
                    view: wide_view("obs", &["id", "subject_id", "category_code", "status"]),
                },
                PlanNode::Leaf {
                    internal_name: "__sof_node_1".to_string(),
                    view: wide_view("proc", &["id", "subject_id", "category_code", "status"]),
                },
            ],
            dependencies: Vec::new(),
            subject_edges: vec![edge("obs", "__sof_node_0"), edge("proc", "__sof_node_1")],
        };
        let (result, _, seen) = run_recorded(
            &plan,
            "SELECT o.category_code, COUNT(*) AS n \
             FROM obs o JOIN proc p ON p.subject_id = o.subject_id \
             GROUP BY o.category_code ORDER BY o.category_code",
        )
        .await;
        assert_eq!(
            seen,
            vec![vec!["subject_id", "category_code"], vec!["subject_id"]]
        );
        assert_eq!(result.rows.len(), 2);
    }

    #[tokio::test]
    async fn a_wildcard_keeps_every_column() {
        let (result, _, seen) = run_recorded(&wide_leaf_plan(), "SELECT * FROM p").await;
        assert_eq!(seen, [["id", "gender", "birth", "city"]]);
        assert_eq!(result.columns, ["id", "gender", "birth", "city"]);
    }

    /// A column only an interior SQL View reads must survive, and a wildcard
    /// in that SQL View keeps everything even when the subject names columns.
    #[tokio::test]
    async fn columns_read_by_an_interior_sql_view_are_kept() {
        let plan = |view_sql: &str| GraphPlan {
            nodes: vec![
                PlanNode::Leaf {
                    internal_name: "__sof_node_0".to_string(),
                    view: wide_view("wide", &["id", "gender", "birth", "city"]),
                },
                PlanNode::SqlView {
                    internal_name: "__sof_node_1".to_string(),
                    sql: view_sql.to_string(),
                    edges: vec![edge("p", "__sof_node_0")],
                    name: "mid".to_string(),
                },
            ],
            dependencies: Vec::new(),
            subject_edges: vec![edge("mid", "__sof_node_1")],
        };
        let (result, _, seen) = run_recorded(
            &plan("SELECT id, birth AS born FROM p"),
            "SELECT born FROM mid ORDER BY born",
        )
        .await;
        assert_eq!(seen, [["id", "birth"]]);
        assert_eq!(result.rows[1][0], Some(json!("birth1")));

        let (_, _, seen) = run_recorded(&plan("SELECT * FROM p"), "SELECT id FROM mid").await;
        assert_eq!(seen, [["id", "gender", "birth", "city"]]);
    }

    /// An interior SQL View can read a sibling leaf label visible in the flat
    /// plan namespace even without a direct edge; projection must still keep
    /// the columns that SQL View names on that leaf.
    #[tokio::test]
    async fn sibling_label_read_by_interior_sql_view_keeps_columns() {
        let plan = GraphPlan {
            nodes: vec![
                PlanNode::Leaf {
                    internal_name: "__sof_node_0".to_string(),
                    view: wide_view("wide", &["id", "gender", "birth", "city"]),
                },
                PlanNode::SqlView {
                    internal_name: "__sof_node_1".to_string(),
                    sql: "SELECT p.gender FROM p".to_string(),
                    edges: Vec::new(),
                    name: "mid".to_string(),
                },
            ],
            dependencies: Vec::new(),
            subject_edges: vec![edge("p", "__sof_node_0"), edge("mid", "__sof_node_1")],
        };
        let (result, _, seen) = run_recorded(&plan, "SELECT gender FROM mid ORDER BY gender").await;
        assert_eq!(seen, [["gender"]]);
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0][0], Some(json!("gender0")));
    }

    /// On the embedded engine, a SQL View that names its own label or a later
    /// artifact's is refused with the native engine's message; a table that
    /// is no label at all keeps SQLite's.
    #[tokio::test]
    async fn embedded_sql_view_naming_a_label_it_cannot_read_is_told_so() {
        let plan = |sql: &str| GraphPlan {
            nodes: vec![
                PlanNode::SqlView {
                    internal_name: "__sof_node_0".to_string(),
                    sql: sql.to_string(),
                    edges: Vec::new(),
                    name: "First View".to_string(),
                },
                PlanNode::Leaf {
                    internal_name: "__sof_node_1".to_string(),
                    view: named_view_definition("later"),
                },
            ],
            dependencies: Vec::new(),
            subject_edges: vec![edge("me", "__sof_node_0"), edge("later", "__sof_node_1")],
        };
        for (sql, table) in [
            ("SELECT * FROM me", "me"),
            ("SELECT * FROM \"Me\"", "\"Me\""),
            ("SELECT * FROM later", "later"),
            (
                "SELECT 1 AS x WHERE EXISTS (SELECT 1 FROM later l)",
                "later",
            ),
        ] {
            let error = run_plan(1, limits(100, 100), &plan(sql), "SELECT * FROM me")
                .await
                .err()
                .expect(sql);
            let start = format!("SQL View 'First View': table '{table}' is a label declared");
            assert!(
                matches!(&error, SqlQueryError::Unsupported(m)
                    if m.starts_with(&start) && m.contains("this SQL View cannot read it")),
                "{sql}: {error:?}"
            );
        }
        for sql in ["SELECT * FROM nowhere", "SELECT * FROM main.me"] {
            let error = run_plan(1, limits(100, 100), &plan(sql), "SELECT * FROM me")
                .await
                .err()
                .expect(sql);
            assert!(
                matches!(&error, SqlQueryError::Sqlite(e) if e.to_string().contains("no such table")),
                "{sql}: {error:?}"
            );
        }
        // A CTE with the label's name is the CTE.
        run_plan(
            1,
            limits(100, 100),
            &plan("WITH me AS (SELECT 1 AS id) SELECT * FROM me"),
            "SELECT * FROM me",
        )
        .await
        .expect("a CTE shadows the label");
    }

    /// SQLite also says "no such table" for a qualifier that names no table of
    /// the query. That is a mistake in the SQL, not a label out of reach.
    #[tokio::test]
    async fn embedded_sql_view_with_a_bad_qualifier_keeps_the_engines_error() {
        let plan = |sql: &str| GraphPlan {
            nodes: vec![
                PlanNode::Leaf {
                    internal_name: "__sof_node_0".to_string(),
                    view: named_view_definition("enc"),
                },
                PlanNode::SqlView {
                    internal_name: "__sof_node_1".to_string(),
                    sql: sql.to_string(),
                    edges: vec![edge("enc", "__sof_node_0")],
                    name: "First View".to_string(),
                },
                PlanNode::Leaf {
                    internal_name: "__sof_node_2".to_string(),
                    view: named_view_definition("later"),
                },
            ],
            dependencies: Vec::new(),
            subject_edges: vec![edge("me", "__sof_node_1"), edge("later", "__sof_node_2")],
        };
        for sql in [
            "SELECT enc.* FROM enc e",
            "SELECT later.* FROM enc",
            "SELECT me.* FROM enc",
        ] {
            let error = run_plan(1, limits(100, 100), &plan(sql), "SELECT * FROM me")
                .await
                .err()
                .expect(sql);
            assert!(
                matches!(&error, SqlQueryError::Sqlite(e) if e.to_string().contains("no such table")),
                "{sql}: {error:?}"
            );
        }
        // With a table it cannot read in FROM, the refusal still says so,
        // also after SQL that the native engines refuse for another reason.
        for sql in [
            "SELECT later.* FROM enc JOIN later ON later.id = enc.id",
            "SELECT e.id FROM main.enc e JOIN later ON later.id = e.id",
        ] {
            let error = run_plan(1, limits(100, 100), &plan(sql), "SELECT * FROM me")
                .await
                .err()
                .expect(sql);
            assert!(
                matches!(&error, SqlQueryError::Unsupported(m)
                    if m.contains("table 'later' is a label")),
                "{sql}: {error:?}"
            );
        }
    }

    /// SQLite folds only ASCII letters, so `Ä` and `ä` are two tables.
    #[tokio::test]
    async fn labels_are_folded_in_ascii_only_like_sqlite() {
        let mut registry = HashMap::new();
        assert!(register_label(&mut registry, "Ä", "__sof_node_0").is_none());
        assert!(register_label(&mut registry, "ä", "__sof_node_1").is_none());

        let plan = leaf_plan(vec![edge("Ä", "__sof_node_0"), edge("ä", "__sof_node_0")]);
        run_plan(
            1,
            limits(100, 100),
            &plan,
            "SELECT x.* FROM \"Ä\" x JOIN \"ä\" y ON true",
        )
        .await
        .expect("both labels are defined");
    }

    /// Zero-column constant `'1'` fallback must not overwrite the declared
    /// FHIR type of a leaf column in the reported `TableSchema` metadata.
    #[tokio::test]
    async fn zero_column_fallback_preserves_declared_type_in_reported_schema() {
        let view = json!({
            "resourceType": "ViewDefinition",
            "name": "counts",
            "resource": "Observation",
            "select": [{"column": [
                {"name": "n", "path": "valueInteger", "type": "integer64"}
            ]}]
        });
        let plan = GraphPlan {
            nodes: vec![PlanNode::Leaf {
                internal_name: "__sof_node_0".to_string(),
                view,
            }],
            dependencies: Vec::new(),
            subject_edges: vec![edge("v", "__sof_node_0")],
        };
        let (result, schemas, seen) = run_recorded(&plan, "SELECT COUNT(*) AS n FROM v").await;
        assert_eq!(seen, [["n"]]);
        assert_eq!(result.rows[0][0], Some(json!(2)));
        assert_eq!(
            schemas[0].columns[0].fhir_type,
            helios_sof::sqlquery::ColumnFhirType::Integer64,
            "fallback rewrite to `'1'` must not mutate reported leaf schema type to string"
        );
    }

    /// A dropped column is still validated: an invalid `ansi/type` tag on a
    /// column the SQL never reads is the same client error as before.
    #[tokio::test]
    async fn an_unread_column_with_an_invalid_type_tag_is_still_rejected() {
        let mut view = wide_view("wide", &["id", "gender"]);
        view["select"][0]["column"][1]["tag"] = json!([{"name": "ansi/type", "value": "NOPE"}]);
        let plan = GraphPlan {
            nodes: vec![PlanNode::Leaf {
                internal_name: "__sof_node_0".to_string(),
                view,
            }],
            dependencies: Vec::new(),
            subject_edges: vec![edge("p", "__sof_node_0")],
        };
        let runner: Arc<dyn SofRunner> = Arc::new(RecordingRunner::default());
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let err = execute_plan(
            &runner,
            &tenant,
            &ViewFilters::default(),
            &plan,
            "SELECT id FROM p",
            &[],
            limits(100, 100),
        )
        .await
        .err()
        .expect("invalid tag is rejected");
        assert!(matches!(err, SqlQueryError::MalformedLibrary(_)), "{err:?}");
    }

    struct SlowLeafRunner {
        delay: Duration,
    }

    #[async_trait]
    impl SofRunner for SlowLeafRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            tokio::time::sleep(self.delay).await;
            Ok(Box::pin(futures::stream::iter(vec![Ok(
                json!({"id": "p1"}),
            )])))
        }

        fn runner_name(&self) -> &'static str {
            "slow-leaf-test-runner"
        }
    }

    struct NativeMockRunner {
        called: AtomicUsize,
    }

    #[async_trait]
    impl SofRunner for NativeMockRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            unreachable!("native runner executes via run_sql_query")
        }

        fn runner_name(&self) -> &'static str {
            "native-mock-test-runner"
        }

        fn native_sql_dialect(&self) -> Option<NativeDialect> {
            Some(NativeDialect::Sqlite)
        }

        async fn run_sql_query(
            &self,
            _tenant: &TenantContext,
            _query: NativeSqlQuery,
        ) -> Result<QueryResult, SqlQueryError> {
            self.called.fetch_add(1, Ordering::Relaxed);
            Ok(QueryResult {
                columns: vec!["id".to_string()],
                column_types: vec![helios_sof::ColumnFhirType::String("string".to_string())],
                rows: Vec::new(),
            })
        }
    }

    /// R12: `execute_plan_counting` enforces a single shared `ExecLimits.deadline`
    /// across multiple sequential leaves without any outer timeout wrapper.
    #[tokio::test]
    async fn shared_deadline_bounds_two_slow_leaves_without_outer_timeout() {
        let plan = GraphPlan {
            nodes: vec![
                PlanNode::Leaf {
                    internal_name: "__sof_node_0".to_string(),
                    view: view_definition("http://example.org/leaf-0"),
                },
                PlanNode::Leaf {
                    internal_name: "__sof_node_1".to_string(),
                    view: view_definition("http://example.org/leaf-1"),
                },
            ],
            dependencies: Vec::new(),
            subject_edges: vec![edge("a", "__sof_node_0"), edge("b", "__sof_node_1")],
        };
        let runner: Arc<dyn SofRunner> = Arc::new(SlowLeafRunner {
            delay: Duration::from_millis(500),
        });
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let started = Instant::now();
        let mut exec_limits = limits(100, 100);
        exec_limits.timeout_secs = 1;
        exec_limits.deadline = Some(started + Duration::from_millis(750));
        exec_limits.peek = true;
        let materialized = AtomicUsize::new(0);

        let err = execute_plan_counting(
            &runner,
            &tenant,
            &ViewFilters::default(),
            &plan,
            "SELECT a.id FROM a INNER JOIN b ON a.id = b.id",
            &[],
            exec_limits,
            LeafSlices::Unbounded,
            &materialized,
        )
        .await
        .err()
        .expect("two 500 ms leaves must time out under a 750 ms shared deadline");
        let elapsed = started.elapsed();

        assert!(matches!(err, SqlQueryError::Timeout { .. }), "{err:?}");
        assert!(
            elapsed < Duration::from_millis(950),
            "expected shared deadline timeout under ~900 ms, took {elapsed:?}"
        );
    }

    /// R12: `LeafSlices::Bounded` missing a leaf entry fails closed with
    /// `SqlQueryError::Internal` on both the embedded and native paths.
    #[tokio::test]
    async fn bounded_leaf_slices_missing_entry_fails_closed_on_embedded_and_native() {
        let plan = GraphPlan {
            nodes: vec![
                PlanNode::Leaf {
                    internal_name: "__sof_node_0".to_string(),
                    view: view_definition("http://example.org/leaf-0"),
                },
                PlanNode::Leaf {
                    internal_name: "__sof_node_1".to_string(),
                    view: view_definition("http://example.org/leaf-1"),
                },
            ],
            dependencies: Vec::new(),
            subject_edges: vec![edge("a", "__sof_node_0"), edge("b", "__sof_node_1")],
        };
        let mut partial_slices = HashMap::new();
        partial_slices.insert(
            "__sof_node_0".to_string(),
            ViewSlice::Range {
                after: String::new(),
                through: "z".to_string(),
            },
        );
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let materialized = AtomicUsize::new(0);

        // Embedded path.
        let embedded_runner: Arc<dyn SofRunner> = Arc::new(RecordingRunner::default());
        let embedded_err = execute_plan_counting(
            &embedded_runner,
            &tenant,
            &ViewFilters::default(),
            &plan,
            "SELECT a.id FROM a INNER JOIN b ON a.id = b.id",
            &[],
            limits(100, 100),
            LeafSlices::Bounded(&partial_slices),
            &materialized,
        )
        .await
        .err()
        .expect("missing slice on embedded path must fail closed");
        assert!(
            matches!(embedded_err, SqlQueryError::Internal(_)),
            "{embedded_err:?}"
        );

        // Native path.
        let native_mock = Arc::new(NativeMockRunner {
            called: AtomicUsize::new(0),
        });
        let native_runner: Arc<dyn SofRunner> = native_mock.clone();
        let native_err = execute_plan_counting(
            &native_runner,
            &tenant,
            &ViewFilters::default(),
            &plan,
            "SELECT a.id FROM a INNER JOIN b ON a.id = b.id",
            &[],
            limits(100, 100),
            LeafSlices::Bounded(&partial_slices),
            &materialized,
        )
        .await
        .err()
        .expect("missing slice on native path must fail closed");
        assert!(
            matches!(native_err, SqlQueryError::Internal(_)),
            "{native_err:?}"
        );
        assert_eq!(
            native_mock.called.load(Ordering::Relaxed),
            0,
            "native runner must not execute when a leaf slice is missing"
        );
    }

    /// R8 / S5: Embedded SQLite canonical wrapper preserves raw SQLite syntax
    /// (`0x1F`, `NOTNULL`, `s."1+2"`) while stripping trailing semicolons and
    /// comments (`; -- note`, `/* end */`) without AST re-serialization.
    #[tokio::test]
    async fn embedded_canonical_peek_wrapper_survives_trailing_comments() {
        let plan = wide_leaf_plan();
        let runner: Arc<dyn SofRunner> = Arc::new(RecordingRunner::default());
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let mut exec_limits = limits(100, 100);
        exec_limits.peek = true;
        exec_limits.peek_order = PeekOrder::Canonical { columns: 4 };
        let materialized = AtomicUsize::new(0);

        for sql in ["select * from p; -- note", "select * from p; /* end */"] {
            let (result, _) = execute_plan_counting(
                &runner,
                &tenant,
                &ViewFilters::default(),
                &plan,
                sql,
                &[],
                exec_limits,
                LeafSlices::Unbounded,
                &materialized,
            )
            .await
            .unwrap_or_else(|e| panic!("canonical wrapper failed for `{sql}`: {e:?}"));
            assert_eq!(result.columns, ["id", "gender", "birth", "city"]);
            assert_eq!(result.rows.len(), 2);
            assert_eq!(result.rows[0][0], Some(json!("id0")));
            assert_eq!(result.rows[1][0], Some(json!("id1")));
        }

        // S5: SQLite-specific syntax preserved verbatim (never re-serialized).
        exec_limits.peek_order = PeekOrder::Canonical { columns: 2 };
        for (sql, expected_first_col) in [
            ("SELECT 0x1F AS hex_val, id FROM p; -- hex", json!(31)),
            (
                "SELECT id, gender FROM p WHERE id NOTNULL /* end */",
                json!("id0"),
            ),
            (
                "SELECT s.\"1+2\", s.gender FROM (SELECT id AS \"1+2\", gender FROM p) s;",
                json!("id0"),
            ),
        ] {
            let wrapped = wrap_embedded_peek_order(sql, PeekOrder::Canonical { columns: 2 }, 10)
                .unwrap_or_else(|e| panic!("wrap failed for `{sql}`: {e:?}"));
            assert!(
                !wrapped.contains("-- hex") && !wrapped.contains("/* end */"),
                "trailing comments must be stripped: {wrapped}"
            );
            let (result, _) = execute_plan_counting(
                &runner,
                &tenant,
                &ViewFilters::default(),
                &plan,
                sql,
                &[],
                exec_limits,
                LeafSlices::Unbounded,
                &materialized,
            )
            .await
            .unwrap_or_else(|e| panic!("canonical wrapper execution failed for `{sql}`: {e:?}"));
            assert_eq!(result.rows.len(), 2, "for `{sql}`");
            assert_eq!(result.rows[0][0], Some(expected_first_col), "for `{sql}`");
        }
    }

    /// S2 / C9: Deterministically synchronizes the watchdog to fire *after*
    /// `execute_select` completes `Ok` and *before* `done` is stored, proving
    /// that `run_select_with_timeout` clears the engine's cancel flag and never
    /// poisons subsequent `SqlView` materialization on the same engine.
    #[tokio::test]
    async fn select_watchdog_boundary_never_poisons_sqlview_materialization() {
        let exec_limits = limits(100, 100);
        let engine = InMemorySqlEngine::open().expect("engine");
        let schema = TableSchema {
            columns: vec![ColumnSchema {
                name: "id".to_string(),
                fhir_type: helios_sof::ColumnFhirType::String("id".to_string()),
                ansi: None,
            }],
        };
        engine.create_table("src", &schema).expect("create_table");
        let rows = futures::stream::iter(vec![Ok(json!({"id": "p-1"})), Ok(json!({"id": "p-2"}))]);
        let (engine, _) = engine
            .insert_rows("src", &schema, Box::pin(rows), 10)
            .await
            .expect("insert");
        let cancel_flag = engine.cancel_flag();

        let (select_done_tx, select_done_rx) = tokio::sync::oneshot::channel();
        let (watchdog_fired_tx, watchdog_fired_rx) = tokio::sync::oneshot::channel();
        let (returned_engine, result) = run_select_with_timeout_inner(
            engine,
            "SELECT id FROM src".to_string(),
            Vec::new(),
            10,
            Duration::from_secs(5),
            5,
            Some(WatchdogBoundarySync {
                select_done_tx,
                select_done_rx,
                watchdog_fired_tx,
                watchdog_fired_rx,
            }),
        )
        .await
        .expect("synchronized boundary SELECT must succeed");
        assert_eq!(result.rows.len(), 2);
        assert!(
            !cancel_flag.load(Ordering::Acquire),
            "engine cancel flag must be cleared after boundary watchdog fired"
        );

        // Subsequent SqlView materialization on `returned_engine` MUST succeed
        // because `engine.clear_cancelled()` cleared the flag set by the watchdog.
        let returned_engine =
            materialize_query_result(returned_engine, "sv_out", result, &exec_limits)
                .await
                .expect("SqlView materialization after boundary watchdog must not fail");
        let (_, verify) = run_select_with_timeout(
            returned_engine,
            "SELECT count(*) AS n FROM sv_out".to_string(),
            Vec::new(),
            10,
            Duration::from_secs(5),
            5,
        )
        .await
        .expect("follow-up select on materialized SqlView must succeed");
        assert_eq!(verify.rows, vec![vec![Some(json!(2))]]);
    }

    #[derive(Default)]
    struct RecordingNativeRunner {
        seen_max_rows: std::sync::Mutex<Vec<usize>>,
    }

    #[async_trait]
    impl SofRunner for RecordingNativeRunner {
        async fn run_view(
            &self,
            _tenant: &TenantContext,
            _view_definition: Value,
            _filters: ViewFilters,
        ) -> Result<RowStream, SofError> {
            unreachable!("native SQL runner executes via run_sql_query")
        }

        fn runner_name(&self) -> &'static str {
            "recording-native-test-runner"
        }

        fn native_sql_dialect(&self) -> Option<NativeDialect> {
            Some(NativeDialect::Postgres)
        }

        async fn run_sql_query(
            &self,
            _tenant: &TenantContext,
            query: NativeSqlQuery,
        ) -> Result<QueryResult, SqlQueryError> {
            self.seen_max_rows.lock().unwrap().push(query.max_rows);
            let rows = (0..5usize)
                .take(query.max_rows)
                .map(|i| vec![Some(json!(format!("p{i}")))])
                .collect();
            Ok(QueryResult {
                columns: vec!["id".to_string()],
                column_types: vec![helios_sof::ColumnFhirType::String("string".to_string())],
                rows,
            })
        }
    }

    #[tokio::test]
    async fn execute_plan_forwards_max_rows_to_native_runner() {
        let recorder = Arc::new(RecordingNativeRunner::default());
        let runner: Arc<dyn SofRunner> = recorder.clone();
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let plan = leaf_plan(vec![edge("obs", "__sof_node_0")]);

        for max_rows in [2, 0, 100] {
            let (result, _) = execute_plan(
                &runner,
                &tenant,
                &ViewFilters::default(),
                &plan,
                "SELECT id FROM obs",
                &[],
                limits(100, max_rows),
            )
            .await
            .expect("native plan runs");
            assert_eq!(result.columns, vec!["id"]);
            assert_eq!(result.rows.len(), max_rows.min(5));
        }

        assert_eq!(*recorder.seen_max_rows.lock().unwrap(), vec![2, 0, 100]);
    }

    #[tokio::test]
    async fn execute_plan_embedded_respects_max_rows_including_zero() {
        let plan = leaf_plan(vec![edge("obs", "__sof_node_0")]);

        let (below, _) = run_plan(5, limits(100, 2), &plan, "SELECT id FROM obs ORDER BY id")
            .await
            .expect("below cap");
        assert_eq!(below.columns, vec!["id"]);
        assert_eq!(below.rows.len(), 2);

        let (zero, _) = run_plan(5, limits(100, 0), &plan, "SELECT id FROM obs ORDER BY id")
            .await
            .expect("zero cap");
        assert_eq!(zero.columns, vec!["id"]);
        assert!(zero.rows.is_empty());

        let (above, _) = run_plan(5, limits(100, 100), &plan, "SELECT id FROM obs ORDER BY id")
            .await
            .expect("above row count");
        assert_eq!(above.columns, vec!["id"]);
        assert_eq!(above.rows.len(), 5);
    }
}
