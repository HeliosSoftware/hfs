//! Intermediate representation for the FHIRPath → SQL compiler.
//!
//! Two layered IRs:
//!
//! - [`SqlExpr`] is a dialect-independent value-level expression. Every FHIRPath
//!   sub-expression compiles to one of these. The [`Dialect`](super::dialect::Dialect)
//!   trait lowers an `SqlExpr` to a SQL string per backend.
//! - [`PlanNode`] is the row-source-level plan: scans, lateral unnests, filters,
//!   projections, unions, and recursive descents (`repeat:`).
//!
//! Stages 2–5 progressively populate the consumers of these types. Stage 1 just
//! defines the shapes so later work has a stable target.

#![allow(dead_code)] // Stage 1 scaffold; consumers land in stages 2–5.

use std::sync::Arc;

/// A JSONB containment test equivalent to one [`SqlExpr::WhereExists`], for
/// PostgreSQL.
///
/// The `EXISTS` form unnests every focus step leniently: an array yields its
/// elements, any other stored value yields itself, a missing field yields
/// nothing. It then compares each leaf as text (`->>`). `@>` is strict about
/// both: a pattern array matches only a stored array, and a pattern string
/// matches only a stored string. So one pattern cannot stand for the `EXISTS`
/// form on JSON that does not follow the FHIR schema, and this type carries
/// what makes the two agree on every input:
///
/// - `variants` holds one pattern per storage shape the `EXISTS` form
///   accepts (each focus step stored as an array or as a single value). The
///   criterion holds when `<focus root>->'<first focus field>'` contains any
///   of them.
/// - `non_string_guards` covers a leaf stored as a JSON number or boolean
///   whose text equals the literal (`"code": 8462` against `code = '8462'`).
///   No pattern can express that comparison, because `@>` compares numbers by
///   value and `->>` by text (`8462.0` equals `8462` but prints differently).
///   Each entry is a pattern, as JSON text, that contains every such value
///   and possibly more; where one matches, the `EXISTS` form decides.
#[derive(Debug, Clone, PartialEq)]
pub struct ContainsPattern {
    /// Patterns for `<focus root>->'<first focus field>'`, the shape the FHIR
    /// schema declares first. Never empty.
    pub variants: Vec<serde_json::Value>,
    /// Patterns for the same value, as JSON text, with one leaf as a JSON
    /// number or boolean; empty when no literal is also the text of one.
    pub non_string_guards: Vec<String>,
}

/// A dialect-independent value-level SQL expression.
///
/// Each variant lowers to a SQL fragment via the [`Dialect`](super::dialect::Dialect)
/// trait. Subqueries hold a [`PlanNode`] together with the scalar projection
/// extracted from each row.
#[derive(Debug, Clone)]
pub enum SqlExpr {
    /// Literal scalar.
    Lit(LitValue),

    /// Navigation through a JSON document.
    ///
    /// `root` is the alias provided by the surrounding plan node — typically
    /// `r.data` (resource scan), `fe.value` (lateral unnest), or `rec.node`
    /// (recursive CTE). `path` is the chain of steps applied to it.
    JsonPath {
        /// JSON root alias (e.g., `r.data`).
        root: String,
        /// Ordered navigation steps applied to `root`.
        path: JsonPath,
        /// Schema-resolved cardinality of the first `PathStep::Field` off
        /// `root` when known from FHIR StructureDefinitions: `Some(false)`
        /// proves the first field is a singleton (not a JSON array), allowing
        /// multi-field paths to emit a single JSON traversal instead of
        /// `coalesce(<array-first>, <plain>)`.
        first_is_array: Option<bool>,
    },

    /// Bound query parameter, 1-based.
    ///
    /// Indices 1 and 2 are reserved for `tenant_id` and `resource_type`.
    /// Constants from `ViewDefinition.constant[]` allocate from index 3 upward
    /// (FHIRPath string literals are not lifted into parameters; they are
    /// inlined as [`LitValue::Str`]).
    Param(usize),

    /// Reference to a column projected by a CTE or subquery.
    ColRef(String),

    /// Type coercion. The dialect lowerer chooses the appropriate cast syntax.
    Cast {
        /// Expression being coerced.
        inner: Box<SqlExpr>,
        /// Target SQL type.
        ty: SqlType,
    },

    /// Binary operator.
    BinOp {
        /// Operator kind.
        op: BinOp,
        /// Left-hand operand.
        lhs: Box<SqlExpr>,
        /// Right-hand operand.
        rhs: Box<SqlExpr>,
    },

    /// Unary operator.
    UnaryOp {
        /// Operator kind.
        op: UnaryOp,
        /// Operand the operator is applied to.
        inner: Box<SqlExpr>,
    },

    /// `CASE WHEN .. THEN .. ... ELSE .. END`.
    Case {
        /// `(condition, value)` pairs evaluated in order.
        arms: Vec<(SqlExpr, SqlExpr)>,
        /// Optional default branch.
        else_: Option<Box<SqlExpr>>,
    },

    /// `COALESCE(a, b, ...)`.
    Coalesce(Vec<SqlExpr>),

    /// `NULLIF(a, b)`.
    NullIf(Box<SqlExpr>, Box<SqlExpr>),

    /// Wrap a scalar as a JSON value (`to_jsonb` / `json`).
    AsJson(Box<SqlExpr>),

    /// Aggregate the rows produced by a subquery into a JSON array
    /// (`jsonb_agg` / `json_group_array`). Used for `column.collection: true`.
    JsonAgg(Box<SubQuery>),

    /// Scalar subquery — the inner plan must project exactly one value per row
    /// and return at most one row.
    Scalar(Box<SubQuery>),

    /// `EXISTS(subquery)` — collapses to a boolean.
    Exists(Box<SubQuery>),

    /// `(SELECT count(*) FROM subquery)`.
    CountSub(Box<SubQuery>),

    /// Names an inner expression for reuse (lowered as a CTE column reference
    /// when the same scalar appears in multiple projections).
    Alias {
        /// Alias to assign to `inner`.
        name: String,
        /// Expression being aliased.
        inner: Box<SqlExpr>,
    },

    /// Extracts the id portion of a `Reference.reference` string. When
    /// `expected_type` is supplied, returns NULL unless the reference's type
    /// segment matches (e.g. `getReferenceKey(Patient)` over `Observation/123`
    /// returns NULL).
    ReferenceKey {
        /// Reference string to inspect.
        reference: Box<SqlExpr>,
        /// FHIR resource type the reference must match, when set.
        expected_type: Option<String>,
    },

    /// FHIRPath `lowBoundary()` / `highBoundary()` — emits a precision-driven
    /// CASE expression over the source's text form (decimal expands by a
    /// half-step in the last digit; date/dateTime/time pad with the first or
    /// last instant of the largest unspecified unit). The expected
    /// `column.type` is supplied so the dialect can pick decimal vs.
    /// date/dateTime/time logic.
    Boundary {
        /// Whether to take the low or high boundary.
        side: BoundarySide,
        /// Source value kind (decimal vs. date/dateTime/time).
        kind: BoundaryKind,
        /// Expression whose boundary is being computed.
        source: Box<SqlExpr>,
    },

    /// FHIRPath `<focus>.where(<crit>).exists()` — lowers to an `EXISTS`
    /// subquery that iterates the focus collection (a lateral unnest of a
    /// JSON path) and tests `crit` against each element. The criterion is
    /// pre-lowered with `iter_alias.value` set as its path root.
    WhereExists {
        /// Collection expression to iterate.
        focus: Box<SqlExpr>,
        /// Iteration alias used by `predicate`.
        iter_alias: String,
        /// Criterion evaluated against each element.
        predicate: Box<SqlExpr>,
        /// Mirrors `where(crit).empty()` — negate the EXISTS.
        negate: bool,
        /// Optional schema-verified JSONB containment test for PostgreSQL
        /// that returns exactly what the `EXISTS` subquery returns, for any
        /// stored JSON. See [`ContainsPattern`].
        contains_pattern: Option<ContainsPattern>,
    },

    /// FHIRPath `<focus>.where(<crit>).<navigation>` collapsed to a scalar
    /// subquery: iterate the focus collection, filter by the criterion,
    /// project the navigation off the iteration alias, return at most one
    /// row. Used when a column's path threads a `where()` call somewhere in
    /// the middle (e.g. `name.where(use='official').family`).
    WhereScalar {
        /// Collection expression to iterate.
        focus: Box<SqlExpr>,
        /// Iteration alias used by `predicate` and `projection`.
        iter_alias: String,
        /// Filter applied to each iteration row.
        predicate: Box<SqlExpr>,
        /// Scalar projection extracted from the surviving row.
        projection: Box<SqlExpr>,
    },

    /// FHIRPath `<base>.<field>.join(<sep>)` — aggregates the values of
    /// `<field>` across each element of `<base>` (flattened) into a single
    /// separator-joined string. Lowers to `string_agg` (PG) /
    /// `group_concat` (SQLite) over a chained lateral unnest. Without an
    /// `inner_field` (`line.join(sep)` relative to the current focus) the
    /// elements of `outer_focus` are joined directly.
    JoinAggregate {
        /// Outer collection expression to iterate.
        outer_focus: Box<SqlExpr>,
        /// Outer iteration alias.
        outer_alias: String,
        /// Field name to flatten on each outer row, if any.
        inner_field: Option<String>,
        /// Inner iteration alias.
        inner_alias: String,
        /// Separator inserted between joined elements.
        separator: String,
    },

    /// `column.collection: true` projection — aggregates the flattened
    /// values of a JSON path into a JSON array. Each `Field` step in `path`
    /// becomes a lateral unnest; the final element values feed into a
    /// `json_agg` / `json_group_array`.
    CollectionAgg {
        /// JSON root alias for the aggregation source.
        root: String,
        /// Path navigation aggregated into an array.
        path: JsonPath,
    },

    /// Correlated scalar subquery used for `forEach: "<chain>[N]"` paths —
    /// FHIRPath indexes the FLATTENED iteration result, but SQLite forbids
    /// correlated subqueries in `FROM`. Lowering each column to a
    /// scalar-subquery in the SELECT side bypasses that limitation:
    ///
    /// `(SELECT <projection> FROM <chain_sql> LIMIT 1 OFFSET <offset>)`.
    ScalarFromChain {
        /// Pre-built `FROM`-clause SQL for the flattened chain.
        chain_sql: String,
        /// Scalar projection extracted from the row at `offset`.
        projection: Box<SqlExpr>,
        /// Optional `WHERE` criterion over the chain's innermost element —
        /// `forEach: "<chain>.where(crit).first()"` indexes the FILTERED
        /// collection.
        filter: Option<Box<SqlExpr>>,
        /// Zero-based index into the flattened chain.
        offset: i64,
    },

    /// Flattened JSON array of the innermost elements of a pre-built chain
    /// (the same `FROM` shape as [`ScalarFromChain`](Self::ScalarFromChain)),
    /// computed as a correlated scalar subquery. A multi-step
    /// `forEachOrNull` unnests this array once so the null row appears only
    /// when the whole flattened collection is empty.
    ChainArray {
        /// Pre-built `FROM`-clause SQL for the flattened chain.
        chain_sql: String,
        /// Alias of the chain's innermost iteration row.
        leaf_alias: String,
        /// Optional `WHERE` criterion over the chain's innermost element
        /// (`<chain>.where(crit)[N]`). Only used with `offset`.
        filter: Option<Box<SqlExpr>>,
        /// When set, the array holds ONLY the element at this position of the
        /// (filtered) flattened chain — `[]` when absent. A trailing-`[N]`
        /// `forEach` with a nested `select` unnests it like any other
        /// iteration, so nested clauses resolve against that one element.
        offset: Option<i64>,
        /// Focus the chain navigates from (`r.data`, `fe.value`, ...), used to
        /// place this source in the iteration scope chain.
        scope_root: String,
    },

    /// FHIRPath `%rowIndex` environment variable — the 0-based position of the
    /// current element during iteration. The lowering depends on the enclosing
    /// scope, which is captured at compile time (see [`RowIndexScope`]).
    RowIndex(RowIndexScope),
}

/// The iteration scope a [`SqlExpr::RowIndex`] reference was compiled in.
///
/// Captured from the compiler's current focus alias so the emitter can pick the
/// right source for the index without re-deriving scope at emit time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowIndexScope {
    /// Resource/top level or any non-iterating scope — `%rowIndex` is always 0.
    Top,
    /// Inside a `forEach`/`forEachOrNull` whose lateral unnest uses the given
    /// alias. SQLite reads `<alias>.key`; PostgreSQL reads `<alias>.ordinality`.
    ForEach(String),
    /// Inside a `repeat` whose recursive CTE uses the given alias. The CTE
    /// projects a 0-based pre-order index column for `%rowIndex`.
    Repeat(String),
}

/// Selects between `lowBoundary()` and `highBoundary()` semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundarySide {
    /// Low boundary (`lowBoundary()`).
    Low,
    /// High boundary (`highBoundary()`).
    High,
}

/// Source value type for [`SqlExpr::Boundary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundaryKind {
    /// FHIR `decimal`.
    Decimal,
    /// FHIR `date`.
    Date,
    /// FHIR `dateTime` (or `instant`).
    DateTime,
    /// FHIR `time`.
    Time,
}

/// Literal scalar value embedded directly in SQL.
///
/// FHIRPath string literals are inlined as [`LitValue::Str`], so the emitter
/// never splices a `Str` verbatim: it is rendered through
/// [`Dialect::string_literal`](super::dialect::Dialect::string_literal), which
/// quotes it for the target dialect. Values that must stay out of the SQL text
/// altogether (`ViewDefinition.constant[]`) are bound as parameters via
/// [`SqlExpr::Param`] instead.
#[derive(Debug, Clone)]
pub enum LitValue {
    /// `NULL`.
    Null,
    /// Boolean — lowered to `true`/`false` (PG) or `1`/`0` (SQLite).
    Bool(bool),
    /// Integer.
    Int(i64),
    /// Decimal as a string to preserve precision. Inlined as written, so the
    /// emitter refuses anything that is not a plain numeral.
    Decimal(String),
    /// String literal, rendered through the dialect's string literal. NUL is
    /// refused (it cannot be represented in SQL text).
    Str(String),
}

/// SQL type tag used by [`SqlExpr::Cast`] and column projections.
///
/// The dialect lowerer maps each variant to its native cast syntax
/// (`::text` / `CAST(.. AS TEXT)` etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlType {
    /// SQL `text` / `TEXT`.
    Text,
    /// SQL `bigint` / `INTEGER`.
    Integer,
    /// SQL `numeric` / `REAL`.
    Decimal,
    /// SQL `boolean` (projected as `'true'`/`'false'` text for the runner).
    Boolean,
    /// JSON value (PG: `jsonb`; SQLite: `json` returned by `json()` function).
    Json,
}

/// JSON value-type predicate, used by [`PathStep::TypeFilter`] and
/// polymorphic-field guards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonType {
    /// JSON object.
    Object,
    /// JSON array.
    Array,
    /// JSON string.
    String,
    /// JSON number.
    Number,
    /// JSON boolean.
    Boolean,
    /// JSON `null`.
    Null,
}

/// Binary operator for [`SqlExpr::BinOp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    /// `=` equality.
    Eq,
    /// `!=` inequality.
    Neq,
    /// `<` less than.
    Lt,
    /// `<=` less than or equal.
    Lte,
    /// `>` greater than.
    Gt,
    /// `>=` greater than or equal.
    Gte,
    /// `+` addition.
    Add,
    /// `-` subtraction.
    Sub,
    /// `*` multiplication.
    Mul,
    /// `/` division.
    Div,
    /// `AND` with SQL three-valued logic.
    And,
    /// `OR` with SQL three-valued logic.
    Or,
    /// String concatenation (PG: `||`; SQLite: `||`).
    Concat,
    /// `LIKE`.
    Like,
    /// `regexp_match` / dialect-specific regex.
    RegexMatch,
}

/// Unary operator for [`SqlExpr::UnaryOp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// `NOT`.
    Not,
    /// `IS NULL`.
    IsNull,
    /// `IS NOT NULL`.
    IsNotNull,
    /// Negation (`-x`).
    Neg,
}

/// Ordered sequence of [`PathStep`]s applied to a JSON root.
#[derive(Debug, Clone, Default)]
pub struct JsonPath(pub Vec<PathStep>);

impl JsonPath {
    /// Creates an empty path.
    pub fn new() -> Self {
        Self(Vec::new())
    }

    /// Appends a navigation step to the end of the path.
    pub fn push(&mut self, step: PathStep) {
        self.0.push(step);
    }

    /// Returns true when no steps have been added.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// One navigation step in a [`JsonPath`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathStep {
    /// `.field` (object key).
    Field(String),
    /// `[N]` (array index).
    Index(i64),
    /// `value.ofType(X)` resolved against FHIR's polymorphic-element JSON
    /// convention. The contained string is the FHIR type name (`Quantity`,
    /// `string`, ...). The lowerer rewrites the previous `Field` step to its
    /// `value{X}` sibling.
    OfType(String),
    /// Restricts the focus to JSON values of a given type — used by
    /// `ofType(primitive)` to make sibling polymorphic fields evaluate to NULL.
    TypeFilter(JsonType),
}

/// Bound runtime predicates applied to every SQL scan of a resource.
///
/// Slots are allocated once, after the view's consumed constants, and reused
/// by every union branch, recursive seed and resource rejoin. Values stay in
/// the runner's parameter list instead of the rendered SQL.
#[derive(Debug, Clone, Default)]
pub struct ResourceFilter {
    /// Parameter holding the inclusive last-modified lower bound.
    pub since: Option<usize>,
    /// Parameter holding the stored FHIR version (`"4.0"`, `"5.0"`, …) every
    /// scanned resource must carry (#2254).
    pub fhir_version: Option<usize>,
    /// Resolved compartment membership, when requested.
    pub compartment: Option<CompartmentFilter>,
    /// Slots holding the exclusive lower and inclusive upper resource-id
    /// bounds of one keyset page (export reads and prefix peek slices).
    pub id_range: Option<(usize, usize)>,
    /// Slot holding an explicit list of resource IDs to include (cohort peek
    /// slices), kept separate from `compartment`.
    pub ids: Option<usize>,
    /// Slot holding a sound superset of candidate resource IDs obtained from
    /// `search_index` for selective clinical code filters (kept separate from
    /// `ids` and `compartment`; the full FHIRPath WHERE recheck always runs).
    pub prefilter_ids: Option<usize>,
}

/// Structural compartment predicate with preallocated parameter slots.
#[derive(Debug, Clone)]
pub enum CompartmentFilter {
    /// The scanned resource owns the compartment; match its id to this list.
    Owner {
        /// Slot holding the compartment owners' ids.
        refs: usize,
    },
    /// Match the compartment's linking search parameters and reference list.
    SearchIndex {
        /// Slots holding the spec-defined linking search-parameter names.
        param_names: Vec<usize>,
        /// Slot holding all canonical compartment references.
        refs: usize,
    },
    /// The resource type does not belong to the requested compartment.
    NoMatches,
}

/// Row-source plan node.
///
/// Plans are trees: a [`Project`](PlanNode::Project) at the root, descending
/// through filters and lateral unnests to a [`Scan`](PlanNode::Scan) over
/// `resources`. [`Union`](PlanNode::Union) and [`Recurse`](PlanNode::Recurse)
/// wrap multiple sub-plans.
#[derive(Debug, Clone)]
pub enum PlanNode {
    /// Top-level scan over the `resources` table for a single resource type.
    /// Tenant isolation and the runtime filter are lowered by the emitter.
    Scan {
        /// SQL alias for the scanned row (e.g., `r`).
        alias: String,
        /// FHIR resource type to scan.
        resource_type: String,
        /// Bound predicates reused at every SQL scan generated from this node.
        filter: ResourceFilter,
    },

    /// Lateral unnest of a JSON-array source. `out_alias` names the iteration
    /// row; `left_join` distinguishes `forEach` from `forEachOrNull`.
    /// `on_filter`, if set, is appended to the JOIN ON clause and lets a
    /// trailing `where(crit)` on the forEach path filter rows in-place
    /// (preserving LEFT JOIN semantics for `forEachOrNull`). `flat_index`,
    /// if set, restricts the unnest to the Nth element of the flattened
    /// collection (FHIRPath `name[0]` style indexing applied to the result
    /// of an array-flattening navigation).
    LateralUnnest {
        /// Plan whose rows are being unnested.
        parent: Box<PlanNode>,
        /// JSON-array source expression.
        source: SqlExpr,
        /// SQL alias bound to each iteration row.
        out_alias: String,
        /// True for `forEachOrNull` (LEFT JOIN), false for `forEach` (INNER JOIN).
        left_join: bool,
        /// Optional filter appended to the JOIN ON clause.
        on_filter: Option<SqlExpr>,
        /// When set, restrict the unnest to the Nth element of the flattened collection.
        flat_index: Option<i64>,
        /// True when the schema says `source` is one field holding a FHIR
        /// array (`max = *`), which FHIR JSON always serializes as an array.
        /// SQLite then iterates it with two-argument `json_each` instead of
        /// the guard that wraps singleton objects.
        array_source: bool,
    },

    /// `WHERE` filter applied to `parent`. Multiple `Filter` nodes compose
    /// AND-wise.
    Filter {
        /// Plan whose rows are being filtered.
        parent: Box<PlanNode>,
        /// Boolean predicate the rows must satisfy.
        predicate: SqlExpr,
    },

    /// Output projection.
    Project {
        /// Plan supplying the rows to project.
        parent: Box<PlanNode>,
        /// Output column definitions.
        columns: Vec<Column>,
    },

    /// `UNION ALL` of N row-compatible plans. Output schemas must align;
    /// the emitter validates this and leaves the compound query unordered.
    Union(Vec<PlanNode>),

    /// Recursive-CTE descent — used for SoF `repeat:` clauses.
    ///
    /// Placement contract: a `Recurse` may sit on a `Scan`, a `Filter`, a
    /// `LateralUnnest` or another `Recurse`, i.e. anywhere in the linear
    /// chain below a `Project`. Each node names its enclosing scope by alias
    /// (`r.data`, `fe.value`, `rec_N.node`), and `seed_root` is that alias for
    /// this descent. Emitters that give a descent a seed-row key (`pkey`) only
    /// need it when `seed_root` is not the resource itself (`r.data`).
    Recurse {
        /// Plan producing the seed rows.
        parent: Box<PlanNode>,
        /// Alias of the scope the step paths are evaluated against for the
        /// first hop: `r.data` for the resource, `fe.value` for a `forEach`
        /// element, `rec_N.node` for the node of an enclosing `repeat`.
        seed_root: String,
        /// Paths walked on each iteration.
        step_paths: Vec<JsonPath>,
        /// CTE alias also used as the `node` column alias.
        out_alias: String,
    },
}

/// Output column projected by a [`Project`](PlanNode::Project) node.
#[derive(Debug, Clone)]
pub struct Column {
    /// Output column name.
    pub name: String,
    /// Expression that produces the column's value.
    pub expr: SqlExpr,
    /// Reserved: the emitters reject `true` as uncompilable. The compiler
    /// always sets `false`; a ViewDefinition `collection: true` column is
    /// lowered to [`SqlExpr::CollectionAgg`] inside `expr` and recorded in
    /// [`decode`](Self::decode) instead.
    pub collection: bool,
    /// SQL type the column is projected as.
    pub ty: SqlType,
    /// How the runners turn the column's text value into JSON.
    pub decode: super::decode::ColumnDecode,
}

/// A subquery embedded inside a [`SqlExpr`]. Holds the inner plan together
/// with the scalar projection extracted from each row.
#[derive(Debug, Clone)]
pub struct SubQuery {
    /// Plan producing the subquery's rows.
    pub plan: PlanNode,
    /// Scalar projection extracted from each row.
    pub select_expr: SqlExpr,
}

/// Boxed dialect handle used by emission helpers.
pub type DialectRef = Arc<dyn super::dialect::Dialect>;

/// The alias (and whether it is an indexed `[N]` step) of the nearest
/// `forEachOrNull` that the scope `root` (a focus such as `fe.value` or
/// `rec_0.node`) depends on, walking the chain of
/// enclosing iteration steps; `None` when the scope is the resource or has no
/// `forEachOrNull` ancestor.
pub(super) fn nearest_left_scope(parent: &PlanNode, root: &str) -> Option<(String, bool)> {
    let mut alias = root.rsplit_once('.').map(|(a, _)| a.to_string())?;
    if alias == "r" {
        return None;
    }
    loop {
        let mut cur = parent;
        let step = loop {
            match cur {
                PlanNode::LateralUnnest {
                    out_alias, parent, ..
                } if *out_alias == alias => break Some(cur),
                PlanNode::Recurse {
                    out_alias, parent, ..
                } if *out_alias == alias => break Some(cur),
                PlanNode::LateralUnnest { parent: p, .. }
                | PlanNode::Recurse { parent: p, .. }
                | PlanNode::Filter { parent: p, .. } => cur = p,
                _ => break None,
            }
        }?;
        match step {
            PlanNode::LateralUnnest {
                left_join: true,
                flat_index,
                ..
            } => return Some((alias, flat_index.is_some())),
            PlanNode::LateralUnnest {
                source: SqlExpr::JsonPath { root, .. },
                ..
            }
            | PlanNode::LateralUnnest {
                source:
                    SqlExpr::ChainArray {
                        scope_root: root, ..
                    },
                ..
            }
            | PlanNode::Recurse {
                seed_root: root, ..
            } => {
                alias = root.rsplit_once('.').map(|(a, _)| a.to_string())?;
                if alias == "r" {
                    return None;
                }
            }
            _ => return None,
        }
    }
}

/// The focus an unnest source navigates from: the root of a plain path, or the
/// scope a computed [`SqlExpr::ChainArray`] hangs off.
pub(super) fn unnest_source_root(source: &SqlExpr) -> Option<&str> {
    match source {
        SqlExpr::JsonPath { root, .. } => Some(root),
        SqlExpr::ChainArray { scope_root, .. } => Some(scope_root),
        _ => None,
    }
}
