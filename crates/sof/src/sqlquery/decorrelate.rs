//! Strictly-gated PostgreSQL decorrelation of correlated `EXISTS` and scalar
//! aggregate subqueries in `SELECT` projection lists.
//!
//! PostgreSQL turns a correlated `EXISTS (...)` in `WHERE` into a semi-join,
//! but plans one that sits in a `SELECT` projection (directly, or inside a
//! `CASE`/comparison/function expression there) as a `SubPlan` that runs once
//! per outer row. A correlated scalar aggregate such as
//! `(SELECT count(*) FROM t WHERE t.k = outer.k)` is planned the same way. On
//! multi-million-row FHIR tables that is a quadratic rescan, and
//! `enable_nestloop = off` has no effect on a `SubPlan`.
//!
//! This pass rewrites three shapes into joins against helper CTEs. It visits
//! each top-level CTE body and the main query, never a nested subquery. It is
//! opt-in: the caller enables it only when the operator asked for it, and then
//! only for full PostgreSQL SQL Queries (never peek, sliced or `$sql-export`
//! runs). Left off, the query is not analyzed at all.
//!
//! # Rewrites
//!
//! ## `EXISTS` flag in an ungrouped `SELECT`
//!
//! ```sql
//! SELECT o.a, EXISTS (SELECT 1 FROM inner AS n
//!                     WHERE n.k = o.k AND n.t > o.t AND n.c = 'x') AS hit
//! FROM outer AS o
//! WHERE o.w
//! ```
//! becomes:
//! ```sql
//! WITH
//!   "__sof_dc_o0" AS MATERIALIZED (
//!     SELECT row_number() OVER () AS "__sof_rn",
//!            o.a AS "__sof_c0", o.k AS "__sof_c1", o.t AS "__sof_c2"
//!     FROM outer AS o
//!     WHERE o.w
//!   ),
//!   "__sof_dc_ex1" AS (
//!     SELECT DISTINCT "__sof_o"."__sof_rn"
//!     FROM "__sof_dc_o0" AS "__sof_o"
//!     JOIN inner AS n ON n.k = "__sof_o"."__sof_c1" AND n.t > "__sof_o"."__sof_c2"
//!     WHERE n.c = 'x'
//!   )
//! SELECT "__sof_o"."__sof_c0" AS a, ("__sof_dc_ex1"."__sof_rn" IS NOT NULL) AS hit
//! FROM "__sof_dc_o0" AS "__sof_o"
//! LEFT JOIN "__sof_dc_ex1" ON "__sof_dc_ex1"."__sof_rn" = "__sof_o"."__sof_rn"
//! ```
//!
//! `"__sof_rn"` numbers the outer rows, so duplicate outer rows stay distinct.
//! The semi-join CTE holds the row numbers that have at least one matching
//! inner row, and `DISTINCT` keeps each of them once, so the final `LEFT JOIN`
//! returns every outer row exactly once however many inner rows match it.
//! `EXISTS` is then "the row number was found" and `NOT EXISTS` is `IS NULL`.
//! A `NULL` correlation key matches nothing in the join, which is what the
//! subquery's `WHERE` did with it. The wrapper is `MATERIALIZED` because it is
//! read more than once and `row_number() OVER ()` is only stable within one
//! evaluation.
//!
//! ## Scalar aggregate in an ungrouped `SELECT`
//!
//! ```sql
//! SELECT o.a, (SELECT count(*) FROM inner AS n WHERE n.k = o.k AND n.c = 'x') AS cnt
//! FROM outer AS o
//! ```
//! becomes:
//! ```sql
//! WITH "__sof_dc_sc0" AS (
//!   SELECT n.k AS "__sof_k0", count(*) AS "__sof_val"
//!   FROM inner AS n
//!   WHERE n.c = 'x' AND n.k IS NOT NULL
//!   GROUP BY 1
//! )
//! SELECT o.a, coalesce("__sof_dc_sc0"."__sof_val", CAST(0 AS BIGINT)) AS cnt
//! FROM outer AS o
//! LEFT JOIN "__sof_dc_sc0" ON "__sof_dc_sc0"."__sof_k0" = o.k
//! ```
//!
//! The subquery aggregates the inner rows whose keys equal the outer row's
//! keys. Grouping the inner relation by those keys computes that aggregate once
//! per distinct key, and the grouped keys are unique, so the `LEFT JOIN` finds
//! at most one group per outer row and never multiplies outer rows. That
//! requires the join's `=` and the `GROUP BY` to agree on key equality, so
//! scalar-aggregate correlation keys are restricted to matching hash-safe
//! PostgreSQL types (`text`, exact `integer`, or `boolean`) inferred from leaf
//! ViewDefinition schemas and typed SQL expressions (excluding `numeric`,
//! floats, timestamps, unknown types, and cross-type comparisons). An outer row
//! without a group (no matching inner row, or a `NULL` key) gets `NULL` from
//! the join. That is already the answer for `sum`, `min`, `max`, `avg` and
//! `string_agg` over no rows; `count` over no rows is `0`, hence the
//! `coalesce`, typed `BIGINT` like `count` itself.
//!
//! ## Scalar aggregate in a grouped `SELECT`
//!
//! ```sql
//! SELECT o.g, count(*) AS n,
//!        (SELECT count(*) FROM inner AS t WHERE t.k = o.g) AS cnt
//! FROM outer AS o
//! GROUP BY o.g
//! ```
//! becomes:
//! ```sql
//! WITH
//!   "__sof_dc_g0" AS (
//!     SELECT o.g AS "__sof_c0", count(*) AS "__sof_c1", o.g AS "__sof_gk0"
//!     FROM outer AS o
//!     GROUP BY o.g
//!   ),
//!   "__sof_dc_sc1" AS (
//!     SELECT t.k AS "__sof_k0", count(*) AS "__sof_val"
//!     FROM inner AS t
//!     WHERE t.k IS NOT NULL
//!     GROUP BY 1
//!   )
//! SELECT "__sof_g"."__sof_c0" AS g, "__sof_g"."__sof_c1" AS "count",
//!        coalesce("__sof_dc_sc1"."__sof_val", CAST(0 AS BIGINT)) AS cnt
//! FROM "__sof_dc_g0" AS "__sof_g"
//! LEFT JOIN "__sof_dc_sc1" ON "__sof_dc_sc1"."__sof_k0" = "__sof_g"."__sof_gk0"
//! ```
//!
//! A subquery in a grouped projection is evaluated once per group and may only
//! read the grouping keys, so it is the same value for the whole group. The
//! outer `GROUP BY` (with its `WHERE` and `HAVING`) therefore runs once in its
//! own CTE, and the pre-aggregated inner relation is joined to its one row per
//! group.
//!
//! # Exactness contract (strict allowlist)
//!
//! A subquery is rewritten **only** when the enclosing query unit, its `FROM`
//! joins, its `GROUP BY` / `ORDER BY` clauses, and every expression that moves
//! or is lifted match a positive allowlist of explicitly modeled shapes;
//! anything else is left untouched, and the query runs as written.
//!
//! The enclosing query unit:
//! - is a single plain `SELECT` (no set operation, `DISTINCT ON`, `WITH`,
//!   `LIMIT`, `OFFSET`, `FETCH`, locking clause, `QUALIFY`, named windows, or
//!   `GROUP BY ALL`/`ROLLUP`/`CUBE`/`GROUPING SETS`), is not part of a
//!   `WITH RECURSIVE`, a query containing `DISTINCT ON` anywhere (including
//!   CTEs, derived tables, or subqueries), a query containing an explicit
//!   `COLLATE` clause anywhere, a query containing any unquoted non-ASCII
//!   identifier, a query or leaf schema containing any identifier exceeding
//!   PostgreSQL's default 63-byte `NAMEDATALEN - 1` limit (servers built with
//!   a smaller `NAMEDATALEN` are not supported), or a query calling any
//!   volatile or unrecognized function anywhere (filters, CTEs, subqueries);
//!   and (when it is a CTE) every downstream CTE and the main query
//!   satisfies a strict order-insensitivity allowlist (no
//!   `LIMIT`/`OFFSET`/`FETCH`, `DISTINCT ON`, `INTERSECT`/`EXCEPT`, window
//!   functions, `WITHIN GROUP`, `ARRAY(SELECT ...)`, `string_agg`, or
//!   unallowlisted/order-sensitive aggregates, and any downstream `DISTINCT`,
//!   `GROUP BY`, or deduplicating `UNION` keys are proven hash-safe types);
//! - reads only plain tables and non-`LATERAL` derived tables joined via
//!   `INNER`/`LEFT`/`RIGHT`/`FULL ... ON` or `CROSS JOIN` (refusing `USING`,
//!   `NATURAL JOIN`, `LATERAL`, table functions, and duplicate aliases — both
//!   in the outer `FROM` and inside CTEs/derived tables during column/type
//!   inference);
//! - uses only strictly allowlisted expressions, scalar functions, and
//!   order-invariant aggregates (no window functions, volatile functions,
//!   set-returning functions, bare SQL value keywords such as
//!   `current_role`/`current_schema`/`user`, whole-row alias references,
//!   `alias.*` function arguments, row-constructor tuples, `WITHIN GROUP`
//!   aggregates, aggregate-level `ORDER BY` outside `string_agg`, or
//!   unrecognized/user-defined aggregates);
//! - has no unaliased output literals (`true`, `1`, `'x'`, `DATE '...'`,
//!   `INTERVAL '...'`) and preserves PostgreSQL 14–18 derived output column
//!   names on every rewritten or lifted unaliased projection item;
//! - permits `GROUP BY` ordinals only when the target projection item is a
//!   plain qualified column `alias.col`, `ORDER BY` ordinals only when the
//!   projection contains no wildcards, and never parenthesized ordinals or
//!   parenthesized aliases (`(1)`, `(hit)`).
//!
//! The subquery:
//! - sits at a position of the projection that is evaluated for every row:
//!   not in a `CASE` branch, a later `WHEN`, the right-hand side of
//!   `AND`/`OR`, or a later argument of `COALESCE`/`NULLIF`, because the join
//!   evaluates it for every outer row;
//! - is a single `SELECT` over plain tables, without `WITH`, `DISTINCT`,
//!   `GROUP BY`, `HAVING`, `ORDER BY`, `LIMIT`, `OFFSET` or `FETCH`, whose
//!   aliases do not shadow an outer alias;
//! - correlates through at least one top-level `AND`ed equality between an
//!   inner-only and an outer-only expression;
//! - references columns unambiguously: qualified, or unqualified against a
//!   single inner relation whose columns are known;
//! - has no nested subquery, window function, or volatile or set-returning
//!   function in the parts that move.
//!
//! `EXISTS` additionally requires:
//! - inner joins only, and an inner select list of plain inner-row
//!   expressions (`EXISTS (SELECT count(*) ...)` is always true);
//! - an outer `SELECT` that is plain or `DISTINCT` over proven hash-safe
//!   column types (`text`, exact `integer`, or `boolean`), never `DISTINCT ON`;
//! - wildcards (`*`, `alias.*`) whose columns are statically known and free of
//!   duplicate column names within any expanded relation;
//! - every other subquery of the projection to be rewritten too, since the
//!   outer `FROM` is replaced.
//!
//! Other correlated predicates (ranges, outer-only conditions) are allowed
//! next to the equality and move into the join condition (or `WHERE` when the
//! inner `FROM` joins multiple tables).
//!
//! A scalar aggregate additionally requires:
//! - an inner select list that is exactly one `count`, `sum`, `min`, `max`,
//!   `avg` or `string_agg` call over inner columns (any other built-in or
//!   user-defined aggregate is refused):
//!   - `DISTINCT` aggregates are permitted only over exact `integer` or plain
//!     uncollated `text` (`sum(DISTINCT ...)` and `avg(DISTINCT ...)` over
//!     exact `integer` only, refusing `numeric` where equal values with
//!     different scales such as `5.0` vs `5.00` keep an order-dependent scale;
//!     `count(DISTINCT ...)` over `integer` or uncollated `text`);
//!   - non-`DISTINCT` `sum`/`avg` only over proven exact types
//!     (`int2`/`int4`/`int8`/`numeric`, refusing floats);
//!   - `min`/`max` only over proven types whose equal values print identically
//!     (`int2`/`int4`/`int8` and uncollated `text`/`varchar` under PostgreSQL's
//!     deterministic database collation, refusing `numeric` and floats);
//!   - `string_agg` only when order-invariant over plain uncollated `text`
//!     with a literal separator;
//! - every correlated predicate to be one of the equalities: a range would
//!   need the outer row inside the aggregate;
//! - every correlation equality's inner and outer keys to have the same
//!   statically proven hash-safe PostgreSQL type (`text`, exact `integer`, or
//!   `boolean`, never expressions carrying `COLLATE`);
//! - only allowlisted simple scalar expressions and functions
//!   ([`TOTAL_SAFE_INNER_FUNCTIONS`]) in the aggregate's arguments/filter/order
//!   clause, inner-only predicates, and correlation keys (when extra evaluation
//!   of an upstream CTE cast or dynamic pattern still raises a PostgreSQL data
//!   error, the PostgreSQL runner rolls back its savepoint and retries the
//!   original SQL once);
//! - when the outer `SELECT` is ungrouped: a `FROM` that is one join tree, no
//!   bare `*`, and (when `SELECT DISTINCT`) every projected column of a proven
//!   hash-safe type;
//! - when it is grouped: correlation keys built only from the `GROUP BY` keys,
//!   every `GROUP BY` key of a proven hash-safe type, every outer aggregate on
//!   the strict order-invariant allowlist, no `DISTINCT`, no wildcard, no
//!   subquery in `HAVING`, and guarded expressions (`CASE` branches, `AND`/`OR`
//!   RHS, `COALESCE`/`NULLIF` fallback args) stay guarded in the final
//!   `SELECT` rather than being evaluated unconditionally in the grouped CTE.

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;

use sqlparser::ast::{
    BinaryOperator, CastKind, Cte, CteAsMaterialized, DataType, Distinct, DuplicateTreatment, Expr,
    Function, FunctionArg, FunctionArgExpr, FunctionArgumentClause, FunctionArgumentList,
    FunctionArguments, GroupByExpr, Ident, Join, JoinConstraint, JoinOperator, ObjectName, OrderBy,
    OrderByExpr, Query, Select, SelectItem, SetExpr, SetOperator, SetQuantifier, TableAlias,
    TableFactor, TableWithJoins, UnaryOperator, Value, Visit, VisitMut, Visitor, VisitorMut,
    WildcardAdditionalOptions, WindowSpec, WindowType, With,
    helpers::attached_token::AttachedToken,
};

use super::engine::{ColumnFhirType, TableSchema};
use super::native::{NativeDialect, POSTGRES_FUNCTIONS, RESERVED_RELATION_PREFIX};

/// Maximum PostgreSQL identifier length in UTF-8 bytes under the default
/// compile-time `NAMEDATALEN = 64` (`max_identifier_length = 63`).
///
/// Servers compiled with a smaller `NAMEDATALEN` are not supported for opt-in
/// decorrelation.
const PG_MAX_IDENTIFIER_BYTES: usize = 63;

/// Functions in [`POSTGRES_FUNCTIONS`] that are volatile (`provolatile = 'v'`)
/// in PostgreSQL and therefore sensitive to evaluation order and count. Sorted.
const PG_VOLATILE_FUNCTIONS: &[&str] = &["clock_timestamp", "random"];

/// Non-volatile PostgreSQL table-valued functions permitted in `FROM` clauses
/// (mirrors `native::POSTGRES_TABLE_FUNCTIONS`). Sorted.
const NON_VOLATILE_PG_TABLE_FUNCTIONS: &[&str] = &[
    "generate_series",
    "json_array_elements",
    "json_array_elements_text",
    "json_each",
    "json_each_text",
    "json_object_keys",
    "jsonb_array_elements",
    "jsonb_array_elements_text",
    "jsonb_each",
    "jsonb_each_text",
    "jsonb_object_keys",
    "jsonb_path_query",
    "regexp_matches",
    "regexp_split_to_table",
    "string_to_table",
    "unnest",
];

/// PostgreSQL scalar types tracked for scalar-aggregate correlation keys and
/// aggregate argument safety.
///
/// Only `{Text, Integer, Boolean}` satisfy [`Self::is_safe_key`] (for
/// `GROUP BY inner_key` + `LEFT JOIN ON inner_key = outer_key`, and for
/// deduplicating `DISTINCT`/`GROUP BY`/`UNION` keys). `Numeric` is tracked
/// solely to distinguish exact `numeric`/`decimal` values (safe for
/// non-`DISTINCT` `sum`/`avg`, refused for `DISTINCT` aggregates, `min`/`max`,
/// and join/grouping keys) from floating-point and unknown types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PgKeyType {
    /// PostgreSQL `text` / `varchar` (queries with any explicit `COLLATE`
    /// clause are refused at pass entry).
    Text,
    /// PostgreSQL exact integers (`int2`, `int4`, `int8`).
    Integer,
    /// PostgreSQL exact `numeric` / `decimal`: safe for non-`DISTINCT`
    /// `sum`/`avg`, never a safe join/grouping key or `min`/`max` input
    /// (`5.0` vs `5.00`).
    Numeric,
    /// PostgreSQL `boolean`.
    Boolean,
    /// Untyped SQL `NULL` literal: adopts the sibling type when merging
    /// `VALUES`, `UNION`, `CASE`, or `COALESCE`, but is never a safe
    /// correlation key on its own.
    Null,
    /// Any other or unknown type (floats, dates/timestamps, `bpchar`, `jsonb`,
    /// arrays, unknown): refused as a correlation key and as a typed aggregate
    /// argument.
    Other,
}

impl PgKeyType {
    fn is_safe_key(self) -> bool {
        matches!(self, Self::Text | Self::Integer | Self::Boolean)
    }

    /// Strict type agreement (used for `nullif(a, b)`): `NULL` adopts the
    /// sibling, and any disagreement yields `Other`.
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Other, _) | (_, Self::Other) => Self::Other,
            (Self::Null, x) | (x, Self::Null) => x,
            (a, b) if a == b => a,
            _ => Self::Other,
        }
    }

    /// PostgreSQL common-type resolution for `VALUES`, `UNION`, `CASE`,
    /// `COALESCE`, `greatest`, and `least`: behaves like [`Self::merge`] and
    /// additionally promotes `(Integer, Numeric)` to `Numeric`.
    fn merge_common(self, other: Self) -> Self {
        match (self, other) {
            (Self::Integer, Self::Numeric) | (Self::Numeric, Self::Integer) => Self::Numeric,
            _ => self.merge(other),
        }
    }
}

fn pg_key_type_from_fhir(ty: &ColumnFhirType) -> PgKeyType {
    match ty {
        ColumnFhirType::Boolean => PgKeyType::Boolean,
        ColumnFhirType::Integer | ColumnFhirType::Integer64 => PgKeyType::Integer,
        ColumnFhirType::Decimal => PgKeyType::Numeric,
        ColumnFhirType::String(_)
        | ColumnFhirType::Date
        | ColumnFhirType::DateTime
        | ColumnFhirType::Instant
        | ColumnFhirType::Time
        | ColumnFhirType::Base64Binary => PgKeyType::Text,
    }
}

/// A statically known output column of a relation (name + inferred PG key type).
#[derive(Debug, Clone)]
struct ColumnInfo {
    ident: Ident,
    ty: PgKeyType,
}

/// Output columns of the relations whose columns are statically known, by
/// PostgreSQL relation key: the leaf ViewDefinitions and the CTEs defined
/// before the query unit being rewritten.
type KnownColumns = HashMap<String, Vec<ColumnInfo>>;

/// Rewrites eligible correlated `EXISTS` and scalar aggregate subqueries inside
/// `SELECT` projections for PostgreSQL full-mode SQL Queries.
///
/// Returns `true` if at least one subquery was rewritten.
///
/// `leaf_schemas`, when supplied, provides the column names and types of leaf
/// ViewDefinition labels, so wildcards (`alias.*` / `*`) over them can be
/// expanded and scalar-aggregate correlation key types can be verified.
///
/// See the module documentation for the shapes this accepts and refuses. A
/// refused subquery, and the query around it, is left as written.
pub(crate) fn decorrelate_select_subqueries(
    query: &mut Query,
    leaf_schemas: Option<&HashMap<String, TableSchema>>,
) -> bool {
    // Refuse `WITH RECURSIVE` (a helper hoisted in front of a recursive CTE
    // cannot see the CTE), any query containing `DISTINCT ON` anywhere (whose
    // winner among tied rows depends on scan order), any query containing an
    // explicit `COLLATE` clause anywhere (nondeterministic collations make
    // `DISTINCT`, `GROUP BY`, `min`/`max`, `string_agg(DISTINCT)`, and `=`
    // sensitive to input row order even across casts and multi-hop CTEs), any
    // query or leaf schema with an unquoted non-ASCII identifier or an
    // identifier exceeding PostgreSQL's default 63-byte `NAMEDATALEN - 1`
    // limit (where PostgreSQL folding/truncation disagrees with `pg_key`), and
    // any query calling a volatile or unrecognized function anywhere (filters,
    // CTEs, or nested subqueries).
    if query.with.as_ref().is_some_and(|with| with.recursive)
        || query_contains_distinct_on(query)
        || query_contains_collate(query)
        || query_or_schema_has_unsupported_ident(query, leaf_schemas)
        || query_has_non_stable_or_unknown_function(query)
    {
        return false;
    }

    let names = NameGen::collect(query, leaf_schemas);
    let mut known_cols = leaf_columns(leaf_schemas);
    let user_ctes = query
        .with
        .take()
        .map(|with| with.cte_tables)
        .unwrap_or_default();
    let mut out = CteList {
        ctes: Vec::with_capacity(user_ctes.len()),
        names,
        changed: false,
    };

    let mut rest = user_ctes.into_iter();
    while let Some(mut cte) = rest.next() {
        let key = pg_key(&cte.alias.name);
        if cte.from.is_some() {
            out.ctes.push(cte);
            bind_cte_columns(&mut known_cols, key, None);
            continue;
        }
        let columns = infer_cte_columns(&cte, &known_cols);
        // Rewriting a CTE unit introduces joins that can change its scan
        // order; allow rewriting only when every downstream CTE and the main
        // query satisfy the strict order-insensitivity allowlist.
        let mut downstream_known = known_cols.clone();
        bind_cte_columns(&mut downstream_known, key.clone(), columns.clone());
        let mut downstream_ok = true;
        for later in rest.as_slice() {
            if later.from.is_some()
                || !query_is_order_insensitive_consumer(&later.query, &downstream_known)
            {
                downstream_ok = false;
                break;
            }
            let later_cols = infer_cte_columns(later, &downstream_known);
            bind_cte_columns(&mut downstream_known, pg_key(&later.alias.name), later_cols);
        }
        if downstream_ok && !query_is_order_insensitive_consumer(query, &downstream_known) {
            downstream_ok = false;
        }
        if downstream_ok {
            rewrite_query_unit(&mut cte.query, &known_cols, &mut out);
        }
        out.ctes.push(cte);
        // Registered only now: a non-recursive CTE is not visible to its own
        // body, where the same name still means whatever it meant before.
        bind_cte_columns(&mut known_cols, key, columns);
    }
    rewrite_query_unit(query, &known_cols, &mut out);

    if !out.ctes.is_empty() {
        query.with = Some(With {
            with_token: AttachedToken::empty(),
            recursive: false,
            cte_tables: out.ctes,
        });
    }
    out.changed
}

/// The `WITH` list under construction: every user CTE in its original order,
/// each preceded by the helper CTEs its body needs. A helper therefore sees
/// exactly the CTEs that the subquery it replaces could see.
struct CteList {
    ctes: Vec<Cte>,
    names: NameGen,
    changed: bool,
}

/// Allocates helper CTE names, wrapper aliases and synthetic column names
/// guaranteed not to collide with any identifier appearing in the user query
/// or leaf schemas.
#[derive(Clone)]
struct NameGen {
    /// Both exact `pg_key` and lowercased spellings of every identifier in the
    /// input query and leaf schemas.
    reserved: HashSet<String>,
    /// Helper CTE names already allocated across the query.
    allocated_ctes: HashSet<String>,
    next_id: usize,
}

impl NameGen {
    fn collect(query: &Query, leaf_schemas: Option<&HashMap<String, TableSchema>>) -> Self {
        let mut reserved = HashSet::new();
        let record_str = |set: &mut HashSet<String>, s: &str| {
            set.insert(s.to_string());
            set.insert(s.to_ascii_lowercase());
        };
        let _ = visit_query_idents(query, |ident| {
            record_str(&mut reserved, &pg_key(ident));
            record_str(&mut reserved, &ident.value);
            ControlFlow::Continue(())
        });
        if let Some(schemas) = leaf_schemas {
            for (table_key, schema) in schemas {
                record_str(&mut reserved, table_key);
                for col in &schema.columns {
                    record_str(&mut reserved, &col.name);
                }
            }
        }
        Self {
            reserved,
            allocated_ctes: HashSet::new(),
            next_id: 0,
        }
    }

    fn is_reserved(&self, candidate: &str) -> bool {
        self.reserved.contains(candidate) || self.reserved.contains(&candidate.to_ascii_lowercase())
    }

    /// Allocates a unique helper CTE identifier `"__sof_dc_<kind><id>"`.
    fn fresh_cte(&mut self, kind: &str) -> Ident {
        loop {
            let id = self.next_id;
            self.next_id += 1;
            let candidate = format!("{RESERVED_RELATION_PREFIX}dc_{kind}{id}");
            if !self.is_reserved(&candidate) && self.allocated_ctes.insert(candidate.clone()) {
                return Ident::with_quote('"', candidate);
            }
        }
    }

    /// Allocates a helper alias or column identifier `"__sof_<base>"` (or
    /// `"__sof_<base>_<n>"` on collision) disjoint from `reserved` and
    /// `local_used`.
    fn fresh_local(&self, base: &str, local_used: &mut HashSet<String>) -> Ident {
        let first = format!("{RESERVED_RELATION_PREFIX}{base}");
        if !self.is_reserved(&first) && local_used.insert(first.clone()) {
            return Ident::with_quote('"', first);
        }
        let mut suffix = 1usize;
        loop {
            let candidate = format!("{RESERVED_RELATION_PREFIX}{base}_{suffix}");
            suffix += 1;
            if !self.is_reserved(&candidate) && local_used.insert(candidate.clone()) {
                return Ident::with_quote('"', candidate);
            }
        }
    }
}

/// Returns the table alias attached to `factor`, if any.
fn table_factor_alias(factor: &TableFactor) -> Option<&TableAlias> {
    match factor {
        TableFactor::Table { alias, .. }
        | TableFactor::Derived { alias, .. }
        | TableFactor::TableFunction { alias, .. }
        | TableFactor::Function { alias, .. }
        | TableFactor::UNNEST { alias, .. }
        | TableFactor::JsonTable { alias, .. }
        | TableFactor::OpenJsonTable { alias, .. }
        | TableFactor::NestedJoin { alias, .. }
        | TableFactor::Pivot { alias, .. }
        | TableFactor::Unpivot { alias, .. }
        | TableFactor::MatchRecognize { alias, .. } => alias.as_ref(),
    }
}

fn visit_table_alias_idents(
    alias: &TableAlias,
    f: &mut impl FnMut(&Ident) -> ControlFlow<()>,
) -> ControlFlow<()> {
    f(&alias.name)?;
    for col in &alias.columns {
        f(&col.name)?;
    }
    ControlFlow::Continue(())
}

fn visit_set_expr_idents(
    body: &SetExpr,
    f: &mut impl FnMut(&Ident) -> ControlFlow<()>,
) -> ControlFlow<()> {
    match body {
        SetExpr::Select(select) => {
            for item in &select.projection {
                match item {
                    SelectItem::ExprWithAlias { alias, .. } => f(alias)?,
                    SelectItem::QualifiedWildcard(name, _) => {
                        for id in &name.0 {
                            f(id)?;
                        }
                    }
                    SelectItem::UnnamedExpr(_) | SelectItem::Wildcard(_) => {}
                }
            }
            for twj in &select.from {
                for join in &twj.joins {
                    if let JoinOperator::Inner(JoinConstraint::Using(names))
                    | JoinOperator::LeftOuter(JoinConstraint::Using(names))
                    | JoinOperator::RightOuter(JoinConstraint::Using(names))
                    | JoinOperator::FullOuter(JoinConstraint::Using(names)) = &join.join_operator
                    {
                        for name in names {
                            for id in &name.0 {
                                f(id)?;
                            }
                        }
                    }
                }
            }
            for win in &select.named_window {
                f(&win.0)?;
            }
            ControlFlow::Continue(())
        }
        SetExpr::SetOperation { left, right, .. } => {
            visit_set_expr_idents(left, f)?;
            visit_set_expr_idents(right, f)
        }
        // `Visit` invokes `pre_visit_query` on nested `SetExpr::Query` nodes.
        _ => ControlFlow::Continue(()),
    }
}

/// Visits every SQL identifier in `query` (CTE aliases/column lists, relation
/// names, table-factor aliases/column lists, projection aliases, qualified
/// wildcards, `USING` columns, named windows, column/function references, named
/// function arguments, and composite field accesses).
///
/// Shared by [`NameGen::collect`] (helper-name reservation) and
/// [`query_or_schema_has_unsupported_ident`] (entry-point refusal) so both walk
/// the exact same identifier positions.
fn visit_query_idents<F>(query: &Query, f: F) -> ControlFlow<()>
where
    F: FnMut(&Ident) -> ControlFlow<()>,
{
    struct IdentVisitor<F> {
        f: F,
    }

    impl<F> Visitor for IdentVisitor<F>
    where
        F: FnMut(&Ident) -> ControlFlow<()>,
    {
        type Break = ();

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
            if let Some(with) = &query.with {
                for cte in &with.cte_tables {
                    visit_table_alias_idents(&cte.alias, &mut self.f)?;
                }
            }
            visit_set_expr_idents(&query.body, &mut self.f)
        }

        fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<Self::Break> {
            for ident in &relation.0 {
                (self.f)(ident)?;
            }
            ControlFlow::Continue(())
        }

        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Self::Break> {
            if let Some(alias) = table_factor_alias(factor) {
                visit_table_alias_idents(alias, &mut self.f)?;
            }
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
            match expr {
                Expr::Identifier(id) => (self.f)(id)?,
                Expr::CompoundIdentifier(parts) => {
                    for id in parts {
                        (self.f)(id)?;
                    }
                }
                Expr::Function(func) => {
                    for id in &func.name.0 {
                        (self.f)(id)?;
                    }
                    if let FunctionArguments::List(list) = &func.args {
                        for arg in &list.args {
                            match arg {
                                FunctionArg::Named { name, .. }
                                | FunctionArg::ExprNamed {
                                    name: Expr::Identifier(name),
                                    ..
                                } => (self.f)(name)?,
                                FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(name)) => {
                                    for id in &name.0 {
                                        (self.f)(id)?;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    if let Some(WindowType::NamedWindow(id)) = &func.over {
                        (self.f)(id)?;
                    }
                }
                Expr::CompositeAccess { key, .. } => (self.f)(key)?,
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }

    Visit::visit(query, &mut IdentVisitor { f })
}

/// Rewrites one query unit (a top-level CTE body or the main query) in place.
fn rewrite_query_unit(q: &mut Query, known_cols: &KnownColumns, out: &mut CteList) {
    if !is_allowed_outer_query(q) {
        return;
    }
    let SetExpr::Select(select) = q.body.as_ref() else {
        return;
    };
    if !is_allowed_outer_select(select) {
        return;
    }
    // Refuse unaliased output literals (`SELECT true`, `SELECT 1`,
    // `SELECT DATE '...'`, `SELECT INTERVAL '...'`): PostgreSQL's derived
    // output names vary across versions (for example `bool` on PG 14 vs
    // `?column?` on PG 16 for boolean literals).
    if select.projection.iter().any(is_unaliased_literal_item) {
        return;
    }

    let is_grouped = match &select.group_by {
        GroupByExpr::Expressions(exprs, modifiers) if modifiers.is_empty() => !exprs.is_empty(),
        _ => return,
    };
    if is_grouped {
        rewrite_grouped_scalar_aggs(q, known_cols, out);
        return;
    }

    // Without `GROUP BY`, `HAVING` turns the query into an implicit aggregate.
    if select.having.is_some() {
        return;
    }

    // Scalar aggregates first: the `EXISTS` rewrite then lifts the joined
    // value columns into its wrapper like any other outer column.
    rewrite_ungrouped_scalar_aggs(q, known_cols, out);
    rewrite_exists_flags(q, known_cols, out);
}

/// Strict allowlist for outer `Query`-level clauses.
///
/// Refuses `LIMIT`, `OFFSET`, and `FETCH` unconditionally: the joins emitted by
/// decorrelation do not preserve outer row scan order, so slicing the result
/// without a provably total order can return different rows than the original.
fn is_allowed_outer_query(q: &Query) -> bool {
    q.with.is_none()
        && q.limit.is_none()
        && q.offset.is_none()
        && q.fetch.is_none()
        && q.locks.is_empty()
        && q.limit_by.is_empty()
        && q.for_clause.is_none()
        && q.settings.is_none()
        && q.format_clause.is_none()
}

fn set_expr_has_distinct_on(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(select) => matches!(select.distinct, Some(Distinct::On(_))),
        SetExpr::SetOperation { left, right, .. } => {
            set_expr_has_distinct_on(left) || set_expr_has_distinct_on(right)
        }
        SetExpr::Query(q) => set_expr_has_distinct_on(&q.body),
        _ => false,
    }
}

/// Returns `true` when `DISTINCT ON (...)` appears anywhere in `query`
/// (main query, any CTE, derived table, `UNION` branch, or nested subquery).
fn query_contains_distinct_on(query: &Query) -> bool {
    struct DistinctOnFinder;

    impl Visitor for DistinctOnFinder {
        type Break = ();

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
            if set_expr_has_distinct_on(&query.body) {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }
    }

    Visit::visit(query, &mut DistinctOnFinder).is_break()
}

fn is_non_ascii_unquoted(ident: &Ident) -> bool {
    ident.quote_style.is_none() && !ident.value.is_ascii()
}

/// Returns `true` when any identifier in `query` (quoted or unquoted) or in
/// `leaf_schemas` (table keys or column names) exceeds PostgreSQL's default
/// 63-byte `NAMEDATALEN - 1` limit, or when any unquoted identifier in `query`
/// contains a non-ASCII character.
///
/// PostgreSQL truncates identifiers at `NAMEDATALEN - 1` bytes (63 by default,
/// on a UTF-8 character boundary) and folds only ASCII `A`–`Z` on unquoted
/// identifiers, whereas [`pg_key`] keeps full length and uses Unicode
/// lowercasing (`str::to_lowercase`). Refusing both cases keeps [`pg_key`] in
/// agreement with PostgreSQL on servers built with the standard
/// `NAMEDATALEN = 64` (servers compiled with a smaller `NAMEDATALEN` are not
/// supported), while leaving short quoted non-ASCII identifiers (such as `"Ä"`
/// / `"ä"`) and Unicode string literals unaffected.
fn query_or_schema_has_unsupported_ident(
    query: &Query,
    leaf_schemas: Option<&HashMap<String, TableSchema>>,
) -> bool {
    if let Some(schemas) = leaf_schemas
        && schemas.iter().any(|(table, schema)| {
            table.len() > PG_MAX_IDENTIFIER_BYTES
                || schema
                    .columns
                    .iter()
                    .any(|c| c.name.len() > PG_MAX_IDENTIFIER_BYTES)
        })
    {
        return true;
    }
    visit_query_idents(query, |ident| {
        if ident.value.len() > PG_MAX_IDENTIFIER_BYTES || is_non_ascii_unquoted(ident) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

/// Returns `true` when any function call anywhere in `query` (including `WHERE`
/// filters, CTEs, derived tables, `ORDER BY`, `HAVING`, `FROM` table functions,
/// and opaque sibling subqueries) is volatile or outside the known
/// immutable/stable subset of [`POSTGRES_FUNCTIONS`].
fn query_has_non_stable_or_unknown_function(query: &Query) -> bool {
    struct FunctionVolatilityChecker;

    impl Visitor for FunctionVolatilityChecker {
        type Break = ();

        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Self::Break> {
            match factor {
                TableFactor::Table {
                    name,
                    args: Some(_),
                    ..
                }
                | TableFactor::Function { name, .. } => {
                    let ok = unqualified_function_name(name).is_some_and(|n| {
                        NON_VOLATILE_PG_TABLE_FUNCTIONS
                            .binary_search(&n.as_str())
                            .is_ok()
                    });
                    if ok {
                        ControlFlow::Continue(())
                    } else {
                        ControlFlow::Break(())
                    }
                }
                TableFactor::TableFunction { .. } => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            }
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
            if let Expr::Function(func) = expr {
                let Some(name) = unqualified_function_name(&func.name) else {
                    return ControlFlow::Break(());
                };
                if POSTGRES_FUNCTIONS.binary_search(&name.as_str()).is_err()
                    || PG_VOLATILE_FUNCTIONS.binary_search(&name.as_str()).is_ok()
                {
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        }
    }

    Visit::visit(query, &mut FunctionVolatilityChecker).is_break()
}

/// Strict positive allowlist for a downstream CTE or main query consuming an
/// upstream CTE whose row arrival order may change after decorrelation.
///
/// Refuses `LIMIT`/`OFFSET`/`FETCH`, `DISTINCT ON`, `WITH RECURSIVE`, window
/// functions (`OVER`), ordered-set aggregates (`WITHIN GROUP`),
/// `ARRAY(SELECT ...)`, `string_agg`, any function outside
/// [`ALLOWED_SCALAR_FUNCTIONS`] and [`ALLOWED_AGGREGATE_FUNCTIONS`] (including
/// `any_value`, `percentile_cont`, `percentile_disc`, `mode`,
/// `json_object_agg`, `jsonb_object_agg`, `bit_and`, `bit_or`, `array_agg`,
/// `json_agg`, `jsonb_agg`, `xmlagg`, `variance`, `stddev`, and user-defined
/// aggregates), any aggregate failing [`is_order_invariant_agg_args`], and any
/// `DISTINCT`, `GROUP BY`, or deduplicating set operation over non-hash-safe
/// column types (such as `numeric` or `float8`).
fn query_is_order_insensitive_consumer(q: &Query, known_cols: &KnownColumns) -> bool {
    if q.limit.is_some()
        || q.offset.is_some()
        || q.fetch.is_some()
        || !q.locks.is_empty()
        || !q.limit_by.is_empty()
        || q.for_clause.is_some()
        || q.settings.is_some()
        || q.format_clause.is_some()
    {
        return false;
    }
    let mut local_known = known_cols.clone();
    if let Some(with) = &q.with {
        if with.recursive {
            return false;
        }
        for cte in &with.cte_tables {
            if cte.from.is_some() || !query_is_order_insensitive_consumer(&cte.query, &local_known)
            {
                return false;
            }
            let cols = infer_cte_columns(cte, &local_known);
            bind_cte_columns(&mut local_known, pg_key(&cte.alias.name), cols);
        }
    }
    let order_scopes = match q.body.as_ref() {
        SetExpr::Select(select) => {
            let Some(scopes) = select_is_order_insensitive_consumer(select, &local_known) else {
                return false;
            };
            scopes
        }
        body => {
            if !set_expr_is_order_insensitive_consumer(body, &local_known) {
                return false;
            }
            Vec::new()
        }
    };
    if let Some(order_by) = &q.order_by {
        if order_by.interpolate.is_some() {
            return false;
        }
        for ob in &order_by.exprs {
            if ob.with_fill.is_some()
                || !consumer_expr_is_order_insensitive(&ob.expr, &order_scopes, &local_known)
            {
                return false;
            }
        }
    }
    true
}

fn set_expr_is_order_insensitive_consumer(body: &SetExpr, known_cols: &KnownColumns) -> bool {
    match body {
        SetExpr::Select(select) => {
            select_is_order_insensitive_consumer(select, known_cols).is_some()
        }
        SetExpr::SetOperation {
            op: SetOperator::Union,
            set_quantifier: SetQuantifier::All,
            left,
            right,
        } => {
            set_expr_is_order_insensitive_consumer(left, known_cols)
                && set_expr_is_order_insensitive_consumer(right, known_cols)
        }
        SetExpr::SetOperation {
            op: SetOperator::Union,
            set_quantifier: SetQuantifier::None | SetQuantifier::Distinct,
            left,
            right,
        } => {
            // Deduplicating `UNION` picks one representative among equal values
            // (`5.0` vs `5.00`); require every output column to have a proven
            // hash-safe type. `INTERSECT` and `EXCEPT` (both `DISTINCT` and
            // `ALL`) match/cancel equal values in scan order and are refused.
            let Some(cols) = infer_set_expr_columns(body, known_cols) else {
                return false;
            };
            cols.iter().all(|c| c.ty.is_safe_key())
                && set_expr_is_order_insensitive_consumer(left, known_cols)
                && set_expr_is_order_insensitive_consumer(right, known_cols)
        }
        SetExpr::Values(values) => values
            .rows
            .iter()
            .flatten()
            .all(|e| consumer_expr_is_order_insensitive(e, &[], known_cols)),
        SetExpr::Query(sub) => query_is_order_insensitive_consumer(sub, known_cols),
        _ => false,
    }
}

fn select_is_order_insensitive_consumer(
    select: &Select,
    known_cols: &KnownColumns,
) -> Option<Vec<FromScope>> {
    if !is_allowed_outer_select(select) {
        return None;
    }
    let scopes = if select.from.is_empty() {
        Vec::new()
    } else {
        collect_from_scopes(&select.from, known_cols)?
    };
    let scope_key_set = scope_keys(&scopes);
    if !from_clause_is_order_insensitive(&select.from, &scopes, known_cols) {
        return None;
    }
    for item in &select.projection {
        match item {
            SelectItem::Wildcard(opts) | SelectItem::QualifiedWildcard(_, opts) => {
                if !is_plain_wildcard(opts) {
                    return None;
                }
            }
            SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => {
                if !consumer_expr_is_order_insensitive(e, &scopes, known_cols) {
                    return None;
                }
            }
        }
    }
    if let Some(selection) = &select.selection
        && !consumer_expr_is_order_insensitive(selection, &scopes, known_cols)
    {
        return None;
    }
    if let Some(having) = &select.having
        && !consumer_expr_is_order_insensitive(having, &scopes, known_cols)
    {
        return None;
    }
    // `SELECT DISTINCT` picks one representative among equal values (`5.0` vs
    // `5.00`); require every projected column to have a proven hash-safe type.
    if matches!(select.distinct, Some(Distinct::Distinct))
        && !projection_types_are_safe_keys(&select.projection, &scopes, known_cols)
    {
        return None;
    }
    match &select.group_by {
        GroupByExpr::Expressions(exprs, modifiers) if modifiers.is_empty() => {
            for group_expr in exprs {
                if !consumer_expr_is_order_insensitive(group_expr, &scopes, known_cols) {
                    return None;
                }
                if !consumer_group_key_is_safe_type(
                    group_expr,
                    &select.projection,
                    &scopes,
                    &scope_key_set,
                    known_cols,
                ) {
                    return None;
                }
            }
        }
        _ => return None,
    }
    Some(scopes)
}

fn projection_types_are_safe_keys(
    projection: &[SelectItem],
    scopes: &[FromScope],
    known_cols: &KnownColumns,
) -> bool {
    for item in projection {
        match item {
            SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => {
                if !infer_expr_type(e, scopes, known_cols).is_safe_key() {
                    return false;
                }
            }
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => {
                let Some(expanded) = wildcard_columns(item, Some(scopes)) else {
                    return false;
                };
                if !expanded.iter().all(|(_, col)| col.ty.is_safe_key()) {
                    return false;
                }
            }
        }
    }
    true
}

fn consumer_group_key_is_safe_type(
    group_expr: &Expr,
    projection: &[SelectItem],
    scopes: &[FromScope],
    scope_keys: &HashSet<String>,
    known_cols: &KnownColumns,
) -> bool {
    // Strict allowlist for downstream `GROUP BY` keys (refuses parenthesized
    // items such as `GROUP BY (1)`, bare non-ordinal literals, and ordinals
    // when wildcards could shift target-list positions).
    match group_expr {
        Expr::CompoundIdentifier(_) if is_plain_qualified_outer_col(group_expr, scope_keys) => {
            infer_expr_type(group_expr, scopes, known_cols).is_safe_key()
        }
        Expr::Identifier(name) => {
            match resolve_bare_group_name(name, projection, scopes, scope_keys) {
                Some(ResolvedGroupName::InputColumn(ty)) => ty.is_safe_key(),
                Some(ResolvedGroupName::OutputExpr(expr)) => {
                    infer_expr_type(expr, scopes, known_cols).is_safe_key()
                }
                None => false,
            }
        }
        _ => {
            let Some(ordinal) = parse_positive_ordinal(group_expr) else {
                return false;
            };
            let has_wildcards = projection.iter().any(|item| {
                matches!(
                    item,
                    SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
                )
            });
            if has_wildcards {
                return false;
            }
            projection
                .get(ordinal - 1)
                .and_then(select_item_expr)
                .is_some_and(|e| infer_expr_type(e, scopes, known_cols).is_safe_key())
        }
    }
}

fn from_clause_is_order_insensitive(
    from: &[TableWithJoins],
    scopes: &[FromScope],
    known_cols: &KnownColumns,
) -> bool {
    from.iter().all(|twj| {
        table_factor_is_order_insensitive(&twj.relation, scopes, known_cols)
            && twj.joins.iter().all(|join| {
                table_factor_is_order_insensitive(&join.relation, scopes, known_cols)
                    && match &join.join_operator {
                        JoinOperator::Inner(JoinConstraint::On(e))
                        | JoinOperator::LeftOuter(JoinConstraint::On(e))
                        | JoinOperator::RightOuter(JoinConstraint::On(e))
                        | JoinOperator::FullOuter(JoinConstraint::On(e)) => {
                            consumer_expr_is_order_insensitive(e, scopes, known_cols)
                        }
                        JoinOperator::CrossJoin => true,
                        _ => false,
                    }
            })
    })
}

fn table_factor_is_order_insensitive(
    factor: &TableFactor,
    scopes: &[FromScope],
    known_cols: &KnownColumns,
) -> bool {
    match factor {
        TableFactor::Table { .. } => true,
        TableFactor::Derived {
            lateral: false,
            subquery,
            ..
        } => query_is_order_insensitive_consumer(subquery, known_cols),
        TableFactor::NestedJoin {
            table_with_joins,
            alias: None,
        } => from_clause_is_order_insensitive(
            std::slice::from_ref(table_with_joins),
            scopes,
            known_cols,
        ),
        _ => false,
    }
}

fn is_allowed_consumer_binary_op(op: &BinaryOperator) -> bool {
    is_allowed_binary_op(op)
        || matches!(
            op,
            BinaryOperator::PGRegexMatch
                | BinaryOperator::PGRegexIMatch
                | BinaryOperator::PGRegexNotMatch
                | BinaryOperator::PGRegexNotIMatch
        )
}

fn consumer_expr_is_order_insensitive(
    expr: &Expr,
    scopes: &[FromScope],
    known_cols: &KnownColumns,
) -> bool {
    match expr {
        Expr::Nested(inner) => consumer_expr_is_order_insensitive(inner, scopes, known_cols),
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::TypedString { .. } => true,
        Expr::Value(val) => is_allowed_value_literal(val),
        Expr::Interval(iv) => is_allowed_interval(iv),
        Expr::UnaryOp { op, expr } => {
            is_allowed_unary_op(op) && consumer_expr_is_order_insensitive(expr, scopes, known_cols)
        }
        Expr::BinaryOp { left, op, right } => {
            is_allowed_consumer_binary_op(op)
                && consumer_expr_is_order_insensitive(left, scopes, known_cols)
                && consumer_expr_is_order_insensitive(right, scopes, known_cols)
        }
        Expr::Cast {
            kind: CastKind::Cast | CastKind::DoubleColon,
            expr,
            format: None,
            ..
        } => consumer_expr_is_order_insensitive(expr, scopes, known_cols),
        Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::IsTrue(inner)
        | Expr::IsNotTrue(inner)
        | Expr::IsFalse(inner)
        | Expr::IsNotFalse(inner) => consumer_expr_is_order_insensitive(inner, scopes, known_cols),
        Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => {
            consumer_expr_is_order_insensitive(left, scopes, known_cols)
                && consumer_expr_is_order_insensitive(right, scopes, known_cols)
        }
        Expr::InList { expr, list, .. } => {
            consumer_expr_is_order_insensitive(expr, scopes, known_cols)
                && list
                    .iter()
                    .all(|e| consumer_expr_is_order_insensitive(e, scopes, known_cols))
        }
        Expr::InSubquery { expr, subquery, .. } => {
            consumer_expr_is_order_insensitive(expr, scopes, known_cols)
                && query_is_order_insensitive_consumer(subquery, known_cols)
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            consumer_expr_is_order_insensitive(expr, scopes, known_cols)
                && consumer_expr_is_order_insensitive(low, scopes, known_cols)
                && consumer_expr_is_order_insensitive(high, scopes, known_cols)
        }
        Expr::Like { expr, pattern, .. }
        | Expr::ILike { expr, pattern, .. }
        | Expr::SimilarTo { expr, pattern, .. } => {
            consumer_expr_is_order_insensitive(expr, scopes, known_cols)
                && consumer_expr_is_order_insensitive(pattern, scopes, known_cols)
        }
        Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            operand
                .as_deref()
                .is_none_or(|e| consumer_expr_is_order_insensitive(e, scopes, known_cols))
                && conditions
                    .iter()
                    .all(|e| consumer_expr_is_order_insensitive(e, scopes, known_cols))
                && results
                    .iter()
                    .all(|e| consumer_expr_is_order_insensitive(e, scopes, known_cols))
                && else_result
                    .as_deref()
                    .is_none_or(|e| consumer_expr_is_order_insensitive(e, scopes, known_cols))
        }
        Expr::Substring {
            expr,
            substring_from,
            substring_for,
            special: false,
        } => {
            consumer_expr_is_order_insensitive(expr, scopes, known_cols)
                && substring_from
                    .as_deref()
                    .is_none_or(|e| consumer_expr_is_order_insensitive(e, scopes, known_cols))
                && substring_for
                    .as_deref()
                    .is_none_or(|e| consumer_expr_is_order_insensitive(e, scopes, known_cols))
        }
        Expr::Trim {
            expr,
            trim_what,
            trim_characters: None,
            ..
        } => {
            consumer_expr_is_order_insensitive(expr, scopes, known_cols)
                && trim_what
                    .as_deref()
                    .is_none_or(|e| consumer_expr_is_order_insensitive(e, scopes, known_cols))
        }
        Expr::Extract { expr, .. } => consumer_expr_is_order_insensitive(expr, scopes, known_cols),
        Expr::Position { expr, r#in } => {
            consumer_expr_is_order_insensitive(expr, scopes, known_cols)
                && consumer_expr_is_order_insensitive(r#in, scopes, known_cols)
        }
        Expr::AtTimeZone {
            timestamp,
            time_zone,
        } => {
            consumer_expr_is_order_insensitive(timestamp, scopes, known_cols)
                && consumer_expr_is_order_insensitive(time_zone, scopes, known_cols)
        }
        Expr::Tuple(items) => items
            .iter()
            .all(|e| consumer_expr_is_order_insensitive(e, scopes, known_cols)),
        Expr::Subquery(sub) | Expr::Exists { subquery: sub, .. } => {
            query_is_order_insensitive_consumer(sub, known_cols)
        }
        Expr::Function(func) => {
            if let Some(list) = is_allowed_scalar_function_header(func) {
                return list.args.iter().all(|arg| match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                        consumer_expr_is_order_insensitive(e, scopes, known_cols)
                    }
                    _ => false,
                });
            }
            if let Some((name, list)) = is_allowed_aggregate_function_header(func) {
                if !is_order_invariant_agg_args(name, list, scopes, known_cols) {
                    return false;
                }
                let filter_ok = func
                    .filter
                    .as_deref()
                    .is_none_or(|f| consumer_expr_is_order_insensitive(f, scopes, known_cols));
                let args_ok = list.args.iter().all(|arg| match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Wildcard) => name == "count",
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                        consumer_expr_is_order_insensitive(e, scopes, known_cols)
                    }
                    _ => false,
                });
                return filter_ok && args_ok;
            }
            false
        }
        _ => false,
    }
}

/// Strict allowlist for inner subquery `Query`-level clauses.
fn is_allowed_inner_query(q: &Query) -> bool {
    q.with.is_none()
        && q.order_by.is_none()
        && q.limit.is_none()
        && q.offset.is_none()
        && q.fetch.is_none()
        && q.locks.is_empty()
        && q.limit_by.is_empty()
        && q.for_clause.is_none()
        && q.settings.is_none()
        && q.format_clause.is_none()
}

/// Strict allowlist for `SELECT`-level clauses on an outer query unit.
fn is_allowed_outer_select(select: &Select) -> bool {
    matches!(select.distinct, None | Some(Distinct::Distinct))
        && select.top.is_none()
        && select.into.is_none()
        && select.lateral_views.is_empty()
        && select.prewhere.is_none()
        && select.qualify.is_none()
        && select.named_window.is_empty()
        && select.cluster_by.is_empty()
        && select.distribute_by.is_empty()
        && select.sort_by.is_empty()
        && select.value_table_mode.is_none()
        && select.connect_by.is_none()
}

/// Strict allowlist for `SELECT`-level clauses on an inner subquery.
fn is_allowed_inner_select(select: &Select) -> bool {
    select.distinct.is_none()
        && select.having.is_none()
        && select.top.is_none()
        && select.into.is_none()
        && select.lateral_views.is_empty()
        && select.prewhere.is_none()
        && select.qualify.is_none()
        && select.named_window.is_empty()
        && select.cluster_by.is_empty()
        && select.distribute_by.is_empty()
        && select.sort_by.is_empty()
        && select.value_table_mode.is_none()
        && select.connect_by.is_none()
}

/// Whether `item` is an unaliased literal output (`true`, `1`, `'x'`, `NULL`,
/// `DATE '...'`, `INTERVAL '...'`, including parenthesized literals).
fn is_unaliased_literal_item(item: &SelectItem) -> bool {
    match item {
        SelectItem::UnnamedExpr(expr) => matches!(
            unwrap_nested(expr),
            Expr::Value(_) | Expr::TypedString { .. } | Expr::Interval(_)
        ),
        SelectItem::ExprWithAlias { .. }
        | SelectItem::Wildcard(_)
        | SelectItem::QualifiedWildcard(..) => false,
    }
}

// ---------------------------------------------------------------------------
// Helper names and AST builders
// ---------------------------------------------------------------------------

fn pg_key(ident: &Ident) -> String {
    NativeDialect::Postgres.relation_key(ident)
}

fn single_part_ident(name: &ObjectName) -> Option<&Ident> {
    match name.0.as_slice() {
        [ident] => Some(ident),
        _ => None,
    }
}

fn unwrap_nested(mut expr: &Expr) -> &Expr {
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    expr
}

fn parse_positive_ordinal(expr: &Expr) -> Option<usize> {
    match expr {
        Expr::Value(Value::Number(s, false)) => s.parse::<usize>().ok().filter(|&n| n >= 1),
        _ => None,
    }
}

fn select_item_expr(item: &SelectItem) -> Option<&Expr> {
    match item {
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => Some(expr),
        SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => None,
    }
}

fn select_item_expr_mut(item: &mut SelectItem) -> Option<&mut Expr> {
    match item {
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => Some(expr),
        SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => None,
    }
}

fn function_arg_expr(arg: &FunctionArg) -> Option<&Expr> {
    match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(expr))
        | FunctionArg::Named {
            arg: FunctionArgExpr::Expr(expr),
            ..
        } => Some(expr),
        _ => None,
    }
}

fn function_arg_expr_mut(arg: &mut FunctionArg) -> Option<&mut Expr> {
    match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(expr))
        | FunctionArg::Named {
            arg: FunctionArgExpr::Expr(expr),
            ..
        } => Some(expr),
        _ => None,
    }
}

/// `relation.column`.
fn column_ref(relation: &Ident, column: &Ident) -> Expr {
    Expr::CompoundIdentifier(vec![relation.clone(), column.clone()])
}

/// Parenthesizes `expr` unless it is an expression with strictly higher
/// precedence than `=` in PostgreSQL, preventing `k = a OR b` or `k = a = b`
/// precedence inversions.
fn parenthesize_for_eq(expr: Expr) -> Expr {
    match &expr {
        Expr::Nested(_)
        | Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Value(_)
        | Expr::Function(_)
        | Expr::BinaryOp {
            op:
                BinaryOperator::StringConcat
                | BinaryOperator::Plus
                | BinaryOperator::Minus
                | BinaryOperator::Multiply,
            ..
        } => expr,
        _ => Expr::Nested(Box::new(expr)),
    }
}

/// Parenthesizes `expr` unless it is an atomic operand for postfix `IS NOT NULL`.
fn parenthesize_for_postfix(expr: Expr) -> Expr {
    match &expr {
        Expr::Nested(_)
        | Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Value(_)
        | Expr::Function(_) => expr,
        _ => Expr::Nested(Box::new(expr)),
    }
}

/// Parenthesizes `expr` unless its top-level operator binds strictly tighter
/// than (or is associative with) `AND`, preserving `(a OR b) AND c`.
fn parenthesize_for_and(expr: Expr) -> Expr {
    match &expr {
        Expr::Nested(_)
        | Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::Value(_)
        | Expr::Function(_)
        | Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::IsTrue(_)
        | Expr::IsNotTrue(_)
        | Expr::IsFalse(_)
        | Expr::IsNotFalse(_)
        | Expr::IsDistinctFrom(_, _)
        | Expr::IsNotDistinctFrom(_, _)
        | Expr::InList { .. }
        | Expr::Between { .. }
        | Expr::Like { .. }
        | Expr::ILike { .. }
        | Expr::BinaryOp {
            op:
                BinaryOperator::And
                | BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq,
            ..
        } => expr,
        _ => Expr::Nested(Box::new(expr)),
    }
}

fn equals(left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp {
        left: Box::new(parenthesize_for_eq(left)),
        op: BinaryOperator::Eq,
        right: Box::new(parenthesize_for_eq(right)),
    }
}

fn is_not_null(expr: Expr) -> Expr {
    Expr::IsNotNull(Box::new(parenthesize_for_postfix(expr)))
}

fn and_all(exprs: Vec<Expr>) -> Option<Expr> {
    if exprs.len() <= 1 {
        return exprs.into_iter().next();
    }
    exprs
        .into_iter()
        .map(parenthesize_for_and)
        .reduce(|acc, rhs| Expr::BinaryOp {
            left: Box::new(acc),
            op: BinaryOperator::And,
            right: Box::new(rhs),
        })
}

/// The top-level `AND`ed conjuncts of `expr`, in order.
///
/// Only strips `Expr::Nested` around an `AND` tree; parentheses around `OR` or
/// other expressions stay intact so re-joining with [`and_all`] preserves
/// exact operator grouping.
fn conjuncts(expr: &Expr) -> Vec<&Expr> {
    fn split<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
        match expr {
            Expr::Nested(inner) => match unwrap_nested(inner) {
                Expr::BinaryOp {
                    op: BinaryOperator::And,
                    ..
                } => split(inner, out),
                _ => out.push(expr),
            },
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } => {
                split(left, out);
                split(right, out);
            }
            other => out.push(other),
        }
    }
    let mut out = Vec::new();
    split(expr, &mut out);
    out
}

fn table_ref(name: Ident, alias: Option<Ident>) -> TableFactor {
    TableFactor::Table {
        name: ObjectName(vec![name]),
        alias: alias.map(|name| TableAlias {
            name,
            columns: Vec::new(),
        }),
        args: None,
        with_hints: Vec::new(),
        version: None,
        with_ordinality: false,
        partitions: Vec::new(),
        json_path: None,
        sample: None,
    }
}

fn join_on(relation: TableFactor, operator: fn(JoinConstraint) -> JoinOperator, on: Expr) -> Join {
    Join {
        relation,
        global: false,
        join_operator: operator(JoinConstraint::On(on)),
    }
}

fn build_cte(name: Ident, select: Select, materialized: Option<CteAsMaterialized>) -> Cte {
    Cte {
        alias: TableAlias {
            name,
            columns: Vec::new(),
        },
        query: Box::new(Query {
            with: None,
            body: Box::new(SetExpr::Select(Box::new(select))),
            order_by: None,
            limit: None,
            limit_by: Vec::new(),
            offset: None,
            fetch: None,
            locks: Vec::new(),
            for_clause: None,
            settings: None,
            format_clause: None,
        }),
        from: None,
        materialized,
        closing_paren_token: AttachedToken::empty(),
    }
}

fn plain_select(
    projection: Vec<SelectItem>,
    from: Vec<TableWithJoins>,
    selection: Option<Expr>,
    group_by: Vec<Expr>,
) -> Select {
    Select {
        select_token: AttachedToken::empty(),
        distinct: None,
        top: None,
        top_before_distinct: false,
        projection,
        into: None,
        from,
        lateral_views: Vec::new(),
        prewhere: None,
        selection,
        group_by: GroupByExpr::Expressions(group_by, Vec::new()),
        cluster_by: Vec::new(),
        distribute_by: Vec::new(),
        having: None,
        named_window: Vec::new(),
        qualify: None,
        window_before_qualify: false,
        value_table_mode: None,
        connect_by: None,
        sort_by: Vec::new(),
    }
}

fn call(name: &str, args: Vec<Expr>, over: Option<WindowType>) -> Expr {
    Expr::Function(Function {
        name: ObjectName(vec![Ident::new(name)]),
        uses_odbc_syntax: false,
        parameters: FunctionArguments::None,
        args: FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment: None,
            args: args
                .into_iter()
                .map(|arg| FunctionArg::Unnamed(FunctionArgExpr::Expr(arg)))
                .collect(),
            clauses: Vec::new(),
        }),
        filter: None,
        null_treatment: None,
        over,
        within_group: Vec::new(),
    })
}

/// A planned replacement of an outer `SELECT`, applied only once every step of
/// the planning succeeded, so a refusal part-way leaves the query untouched.
struct SelectRewrite {
    /// Helper CTEs in dependency order.
    helper_ctes: Vec<Cte>,
    projection: Vec<SelectItem>,
    /// The new `FROM`. It replaces the original `FROM`, `WHERE`, `GROUP BY` and
    /// `HAVING`, which now live in the first helper CTE.
    from: TableWithJoins,
    order_by: Option<OrderBy>,
    names: NameGen,
}

impl SelectRewrite {
    fn apply(self, q: &mut Query, out: &mut CteList) {
        let SetExpr::Select(select) = q.body.as_mut() else {
            unreachable!("a rewrite is only planned for a SELECT body");
        };
        out.names = self.names;
        out.ctes.extend(self.helper_ctes);
        out.changed = true;
        select.projection = self.projection;
        select.from = vec![self.from];
        select.selection = None;
        select.group_by = GroupByExpr::Expressions(Vec::new(), Vec::new());
        select.having = None;
        q.order_by = self.order_by;
    }
}

// ---------------------------------------------------------------------------
// FROM scopes, statically known columns, and PostgreSQL column naming
// ---------------------------------------------------------------------------

/// A relation exposed by a `FROM` clause.
#[derive(Debug, Clone)]
struct FromScope {
    exposed_key: String,
    exposed_ident: Ident,
    /// Output columns of this relation in order, when statically known.
    columns: Option<Vec<ColumnInfo>>,
}

fn scope_keys(scopes: &[FromScope]) -> HashSet<String> {
    scopes.iter().map(|s| s.exposed_key.clone()).collect()
}

/// Collects the relations a `FROM` clause exposes, refusing anything whose
/// scoping this pass does not model (table functions, `LATERAL`, `UNNEST`,
/// schema-qualified names, aliased nested joins, duplicate aliases).
struct ScopeCollector<'a> {
    known_cols: &'a KnownColumns,
    scopes: Vec<FromScope>,
    seen: HashSet<String>,
}

/// Strict allowlist for `JOIN` operators modeled by this pass.
///
/// Refuses `JOIN ... USING`, `NATURAL JOIN`, semi/anti/apply/asof joins, and
/// constraintless inner joins.
fn is_allowed_join_operator(op: &JoinOperator) -> bool {
    matches!(
        op,
        JoinOperator::Inner(JoinConstraint::On(_))
            | JoinOperator::LeftOuter(JoinConstraint::On(_))
            | JoinOperator::RightOuter(JoinConstraint::On(_))
            | JoinOperator::FullOuter(JoinConstraint::On(_))
            | JoinOperator::CrossJoin
    )
}

impl ScopeCollector<'_> {
    fn add_joined(&mut self, twj: &TableWithJoins) -> bool {
        self.add_factor(&twj.relation)
            && twj.joins.iter().all(|join| {
                !join.global
                    && is_allowed_join_operator(&join.join_operator)
                    && self.add_factor(&join.relation)
            })
    }

    fn add_factor(&mut self, factor: &TableFactor) -> bool {
        let known_cols = self.known_cols;
        match factor {
            TableFactor::Table {
                name,
                alias,
                args: None,
                with_hints,
                version: None,
                with_ordinality: false,
                partitions,
                json_path: None,
                sample: None,
            } => {
                if !with_hints.is_empty() || !partitions.is_empty() {
                    return false;
                }
                if alias
                    .as_ref()
                    .is_some_and(|a| a.columns.iter().any(|c| c.data_type.is_some()))
                {
                    return false;
                }
                let Some(table) = single_part_ident(name) else {
                    return false;
                };
                let exposed = alias.as_ref().map_or(table, |alias| &alias.name);
                let table_key = pg_key(table);
                self.add_scope(exposed, || {
                    apply_alias_columns(alias.as_ref(), known_cols.get(&table_key).cloned())
                })
            }
            TableFactor::Derived {
                lateral: false,
                subquery,
                alias: Some(alias),
            } => {
                if alias.columns.iter().any(|c| c.data_type.is_some()) {
                    return false;
                }
                self.add_scope(&alias.name, || {
                    apply_alias_columns(Some(alias), infer_query_columns(subquery, known_cols))
                })
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias: None,
            } => self.add_joined(table_with_joins),
            _ => false,
        }
    }

    fn add_scope(
        &mut self,
        exposed: &Ident,
        columns: impl FnOnce() -> Option<Vec<ColumnInfo>>,
    ) -> bool {
        let exposed_key = pg_key(exposed);
        if !self.seen.insert(exposed_key.clone()) {
            return false;
        }
        let columns = columns();
        self.scopes.push(FromScope {
            exposed_key,
            exposed_ident: exposed.clone(),
            columns,
        });
        true
    }
}

fn collect_from_scopes(
    from: &[TableWithJoins],
    known_cols: &KnownColumns,
) -> Option<Vec<FromScope>> {
    if from.is_empty() {
        return None;
    }
    let mut collector = ScopeCollector {
        known_cols,
        scopes: Vec::new(),
        seen: HashSet::new(),
    };
    from.iter()
        .all(|twj| collector.add_joined(twj))
        .then_some(collector.scopes)
}

/// Applies an optional `TableAlias` column list (`AS t(a, b)`) to the
/// underlying relation's statically known columns.
///
/// PostgreSQL allows a partial alias column list that renames only the leading
/// columns while keeping all trailing columns unchanged, so we require the
/// underlying columns to be known whenever an alias column list is present.
fn apply_alias_columns(
    alias: Option<&TableAlias>,
    underlying: Option<Vec<ColumnInfo>>,
) -> Option<Vec<ColumnInfo>> {
    let mut cols = underlying?;
    if let Some(alias) = alias
        && !alias.columns.is_empty()
    {
        if alias.columns.len() > cols.len() || alias.columns.iter().any(|c| c.data_type.is_some()) {
            return None;
        }
        for (col, renamed) in cols.iter_mut().zip(&alias.columns) {
            col.ident = renamed.name.clone();
        }
    }
    Some(cols)
}

fn leaf_columns(leaf_schemas: Option<&HashMap<String, TableSchema>>) -> KnownColumns {
    leaf_schemas
        .into_iter()
        .flatten()
        .map(|(key, schema)| {
            let columns = schema
                .columns
                .iter()
                .map(|c| ColumnInfo {
                    ident: Ident::with_quote('"', &c.name),
                    ty: pg_key_type_from_fhir(&c.fhir_type),
                })
                .collect();
            (key.clone(), columns)
        })
        .collect()
}

/// Makes `key` name a CTE that has just come into scope, whose output columns
/// are `columns` when they could be inferred.
///
/// The CTE shadows any outer CTE or leaf label of the same name. When its
/// columns are unknown the shadowed entry is removed rather than kept, so a
/// later wildcard expansion never reads the columns of the relation it hides.
fn bind_cte_columns(known_cols: &mut KnownColumns, key: String, columns: Option<Vec<ColumnInfo>>) {
    match columns {
        Some(columns) => {
            known_cols.insert(key, columns);
        }
        None => {
            known_cols.remove(&key);
        }
    }
}

fn infer_cte_columns(cte: &Cte, known_cols: &KnownColumns) -> Option<Vec<ColumnInfo>> {
    if cte.from.is_some() {
        return None;
    }
    apply_alias_columns(
        Some(&cte.alias),
        infer_query_columns(&cte.query, known_cols),
    )
}

fn infer_query_columns(query: &Query, known_cols: &KnownColumns) -> Option<Vec<ColumnInfo>> {
    let mut local_known = known_cols.clone();
    if let Some(with) = &query.with {
        if with.recursive {
            return None;
        }
        for cte in &with.cte_tables {
            let columns = infer_cte_columns(cte, &local_known);
            bind_cte_columns(&mut local_known, pg_key(&cte.alias.name), columns);
        }
    }
    infer_set_expr_columns(&query.body, &local_known)
}

fn infer_set_expr_columns(body: &SetExpr, known_cols: &KnownColumns) -> Option<Vec<ColumnInfo>> {
    match body {
        SetExpr::Select(select) => {
            // If FROM is non-empty, it must satisfy the strict FROM/JOIN
            // allowlist (refusing USING, NATURAL JOIN, LATERAL, UNNEST, etc.)
            // so column counts and types can never be mis-inferred.
            let scopes = if select.from.is_empty() {
                Vec::new()
            } else {
                collect_from_scopes(&select.from, known_cols)?
            };
            let mut columns = Vec::with_capacity(select.projection.len());
            for item in &select.projection {
                match item {
                    SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                        let ident = derived_output_ident(item)?;
                        let ty = infer_expr_type(expr, &scopes, known_cols);
                        columns.push(ColumnInfo { ident, ty });
                    }
                    SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => {
                        let expanded = wildcard_columns(item, Some(&scopes))?;
                        columns.extend(expanded.into_iter().map(|(_, col)| col.clone()));
                    }
                }
            }
            Some(columns)
        }
        SetExpr::Values(values) => {
            let width = values.rows.first()?.len();
            if width == 0 || values.rows.iter().any(|r| r.len() != width) {
                return None;
            }
            let mut columns = Vec::with_capacity(width);
            for col_idx in 0..width {
                let mut ty = PgKeyType::Null;
                for row in &values.rows {
                    ty = ty.merge_common(infer_expr_type(&row[col_idx], &[], known_cols));
                }
                columns.push(ColumnInfo {
                    ident: Ident::new(format!("column{}", col_idx + 1)),
                    ty,
                });
            }
            Some(columns)
        }
        // A set operation takes its column names from its left branch and
        // merges column types across both branches.
        SetExpr::SetOperation {
            op: SetOperator::Union | SetOperator::Intersect | SetOperator::Except,
            set_quantifier: SetQuantifier::None | SetQuantifier::All | SetQuantifier::Distinct,
            left,
            right,
        } => {
            let mut left_cols = infer_set_expr_columns(left, known_cols)?;
            if let Some(right_cols) = infer_set_expr_columns(right, known_cols)
                && right_cols.len() == left_cols.len()
            {
                for (l, r) in left_cols.iter_mut().zip(right_cols) {
                    l.ty = l.ty.merge_common(r.ty);
                }
            } else {
                for l in &mut left_cols {
                    l.ty = PgKeyType::Other;
                }
            }
            Some(left_cols)
        }
        SetExpr::Query(q) => infer_query_columns(q, known_cols),
        _ => None,
    }
}

struct CollateFinder;

impl Visitor for CollateFinder {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        if matches!(expr, Expr::Collate { .. }) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

fn query_contains_collate(query: &Query) -> bool {
    Visit::visit(query, &mut CollateFinder).is_break()
}

fn column_ref_type(expr: &Expr, scopes: &[FromScope]) -> PgKeyType {
    match expr {
        Expr::Identifier(id) => {
            if is_bare_sql_value_keyword(id) {
                return PgKeyType::Other;
            }
            // An unqualified name can only be attributed when the columns of
            // every relation in scope are known and exactly one carries it.
            let Some(all_columns) = scopes
                .iter()
                .map(|scope| scope.columns.as_deref())
                .collect::<Option<Vec<_>>>()
            else {
                return PgKeyType::Other;
            };
            unambiguous_column_type(all_columns.into_iter().flatten(), &pg_key(id))
        }
        Expr::CompoundIdentifier(parts) => {
            let [qualifier, column] = parts.as_slice() else {
                return PgKeyType::Other;
            };
            let qualifier_key = pg_key(qualifier);
            let Some(scope) = scopes
                .iter()
                .find(|scope| scope.exposed_key == qualifier_key)
            else {
                return PgKeyType::Other;
            };
            scope
                .columns
                .as_deref()
                .map_or(PgKeyType::Other, |columns| {
                    unambiguous_column_type(columns, &pg_key(column))
                })
        }
        _ => PgKeyType::Other,
    }
}

/// Infers the PostgreSQL type of `expr` in `scopes`, returning
/// [`PgKeyType::Other`] whenever the type is not provably in
/// `{text, integer, numeric, boolean, null}`.
fn infer_expr_type(expr: &Expr, scopes: &[FromScope], known_cols: &KnownColumns) -> PgKeyType {
    match expr {
        Expr::Nested(inner) => infer_expr_type(inner, scopes, known_cols),
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => column_ref_type(expr, scopes),
        Expr::Value(value) => infer_literal_type(value),
        Expr::UnaryOp { op, expr } => match op {
            UnaryOperator::Not => PgKeyType::Boolean,
            UnaryOperator::Plus | UnaryOperator::Minus => {
                match infer_expr_type(expr, scopes, known_cols) {
                    PgKeyType::Integer => PgKeyType::Integer,
                    PgKeyType::Numeric => PgKeyType::Numeric,
                    _ => PgKeyType::Other,
                }
            }
            _ => PgKeyType::Other,
        },
        Expr::Cast { data_type, .. } => pg_key_type_from_data_type(data_type),
        Expr::BinaryOp { left, op, right } => {
            infer_binary_op_type(left, op, right, scopes, known_cols)
        }
        Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::IsTrue(_)
        | Expr::IsNotTrue(_)
        | Expr::IsFalse(_)
        | Expr::IsNotFalse(_)
        | Expr::IsDistinctFrom(_, _)
        | Expr::IsNotDistinctFrom(_, _)
        | Expr::InList { .. }
        | Expr::Between { .. }
        | Expr::Like { .. }
        | Expr::ILike { .. }
        | Expr::Exists { .. } => PgKeyType::Boolean,
        Expr::Trim {
            expr, trim_what, ..
        } => {
            if infer_expr_type(expr, scopes, known_cols) == PgKeyType::Text
                && trim_what
                    .as_deref()
                    .is_none_or(|w| infer_expr_type(w, scopes, known_cols) == PgKeyType::Text)
            {
                PgKeyType::Text
            } else {
                PgKeyType::Other
            }
        }
        Expr::Substring { expr, .. } => {
            if infer_expr_type(expr, scopes, known_cols) == PgKeyType::Text {
                PgKeyType::Text
            } else {
                PgKeyType::Other
            }
        }
        Expr::Case {
            results,
            else_result,
            ..
        } => merged_common_type(
            results.iter().chain(else_result.as_deref()),
            scopes,
            known_cols,
        ),
        Expr::Function(func) => infer_function_type(func, scopes, known_cols),
        Expr::Subquery(sub) => infer_query_columns(sub, known_cols)
            .and_then(|cols| (cols.len() == 1).then(|| cols[0].ty))
            .unwrap_or(PgKeyType::Other),
        _ => PgKeyType::Other,
    }
}

/// The type of the column named `column_key` when exactly one of `columns`
/// carries that name; [`PgKeyType::Other`] when none or several do.
fn unambiguous_column_type<'a>(
    columns: impl IntoIterator<Item = &'a ColumnInfo>,
    column_key: &str,
) -> PgKeyType {
    let mut matching = columns
        .into_iter()
        .filter(|column| pg_key(&column.ident) == column_key);
    match (matching.next(), matching.next()) {
        (Some(only), None) => only.ty,
        _ => PgKeyType::Other,
    }
}

/// Strict merged type of `exprs` (used by `nullif`): `NULL` adopts the sibling
/// type, and any other disagreement is `Other`.
fn merged_type<'a>(
    exprs: impl IntoIterator<Item = &'a Expr>,
    scopes: &[FromScope],
    known_cols: &KnownColumns,
) -> PgKeyType {
    exprs.into_iter().fold(PgKeyType::Null, |ty, expr| {
        ty.merge(infer_expr_type(expr, scopes, known_cols))
    })
}

/// Common type of `exprs` (the branches of a `CASE`, arguments of `COALESCE`,
/// `greatest`, `least`): promotes `(Integer, Numeric)` to `Numeric`.
fn merged_common_type<'a>(
    exprs: impl IntoIterator<Item = &'a Expr>,
    scopes: &[FromScope],
    known_cols: &KnownColumns,
) -> PgKeyType {
    exprs.into_iter().fold(PgKeyType::Null, |ty, expr| {
        ty.merge_common(infer_expr_type(expr, scopes, known_cols))
    })
}

fn is_pg_numeric_literal(s: &str) -> bool {
    let mut saw_dot = false;
    let mut saw_digit = false;
    for b in s.bytes() {
        if b.is_ascii_digit() {
            saw_digit = true;
        } else if b == b'.' && !saw_dot {
            saw_dot = true;
        } else {
            return false;
        }
    }
    saw_digit
}

fn infer_literal_type(value: &Value) -> PgKeyType {
    match value {
        Value::SingleQuotedString(_)
        | Value::EscapedStringLiteral(_)
        | Value::DollarQuotedString(_) => PgKeyType::Text,
        Value::Boolean(_) => PgKeyType::Boolean,
        Value::Null => PgKeyType::Null,
        // Digits within `bigint` are `int4`/`int8`; decimal-point literals and
        // wider digit sequences are `numeric` to PostgreSQL.
        Value::Number(s, false) => {
            if s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<i64>().is_ok() {
                PgKeyType::Integer
            } else if is_pg_numeric_literal(s) {
                PgKeyType::Numeric
            } else {
                PgKeyType::Other
            }
        }
        _ => PgKeyType::Other,
    }
}

fn infer_binary_op_type(
    left: &Expr,
    op: &BinaryOperator,
    right: &Expr,
    scopes: &[FromScope],
    known_cols: &KnownColumns,
) -> PgKeyType {
    match op {
        BinaryOperator::StringConcat => {
            let l = infer_expr_type(left, scopes, known_cols);
            let r = infer_expr_type(right, scopes, known_cols);
            match (l, r) {
                (
                    PgKeyType::Text,
                    PgKeyType::Text | PgKeyType::Integer | PgKeyType::Boolean | PgKeyType::Null,
                )
                | (PgKeyType::Integer | PgKeyType::Boolean | PgKeyType::Null, PgKeyType::Text) => {
                    PgKeyType::Text
                }
                _ => PgKeyType::Other,
            }
        }
        BinaryOperator::Eq
        | BinaryOperator::NotEq
        | BinaryOperator::Lt
        | BinaryOperator::LtEq
        | BinaryOperator::Gt
        | BinaryOperator::GtEq
        | BinaryOperator::And
        | BinaryOperator::Or => PgKeyType::Boolean,
        BinaryOperator::Plus | BinaryOperator::Minus | BinaryOperator::Multiply => {
            let l = infer_expr_type(left, scopes, known_cols);
            let r = infer_expr_type(right, scopes, known_cols);
            match (l, r) {
                (PgKeyType::Integer, PgKeyType::Integer) => PgKeyType::Integer,
                (PgKeyType::Numeric, PgKeyType::Numeric)
                | (PgKeyType::Numeric, PgKeyType::Integer)
                | (PgKeyType::Integer, PgKeyType::Numeric) => PgKeyType::Numeric,
                _ => PgKeyType::Other,
            }
        }
        _ => PgKeyType::Other,
    }
}

/// The result type of a call to one of the functions whose result type is
/// provably fixed or uniquely determined by its proven argument types.
///
/// Polymorphic PostgreSQL functions whose return type varies with their
/// argument types (`length(lseg)` -> `float8`, `length(path)` -> `float8`,
/// `lower(tsrange)` -> `timestamp`, `lower(tstzrange)` -> `timestamptz`,
/// `btrim(bytea, bytea)` -> `bytea`, `substr(bytea, ...)` -> `bytea`) are
/// typed ONLY when their input argument types are proven `PgKeyType::Text`;
/// any unknown or non-text operand yields [`PgKeyType::Other`].
fn infer_function_type(
    func: &Function,
    scopes: &[FromScope],
    known_cols: &KnownColumns,
) -> PgKeyType {
    if func.over.is_some()
        || !func.within_group.is_empty()
        || matches!(func.args, FunctionArguments::None)
    {
        return PgKeyType::Other;
    }
    let Some(name) = unqualified_function_name(&func.name) else {
        return PgKeyType::Other;
    };
    let all_text = |args: &[&Expr]| -> bool {
        args.iter()
            .all(|e| infer_expr_type(e, scopes, known_cols) == PgKeyType::Text)
    };
    match name.as_str() {
        // Functions whose PostgreSQL return type is unconditionally `text`
        // across every overload (queries carrying `COLLATE` are rejected up
        // front at entry).
        "concat" | "concat_ws" | "md5" | "split_part" | "to_char" => {
            plain_call_args(func).map_or(PgKeyType::Other, |_| PgKeyType::Text)
        }
        // Overloaded functions that return `text` ONLY on `text` inputs
        // (e.g., `lower(tsrange)` returns `timestamp`, `btrim(bytea, bytea)`
        // returns `bytea`, `substr(bytea, ...)` returns `bytea`).
        "lower" | "upper" | "reverse" => match plain_call_args(func).as_deref() {
            Some([arg]) if infer_expr_type(arg, scopes, known_cols) == PgKeyType::Text => {
                PgKeyType::Text
            }
            _ => PgKeyType::Other,
        },
        "btrim" | "ltrim" | "rtrim" | "trim" => match plain_call_args(func).as_deref() {
            Some(args @ ([_] | [_, _])) if all_text(args) => PgKeyType::Text,
            _ => PgKeyType::Other,
        },
        "replace" => match plain_call_args(func).as_deref() {
            Some(args @ [_, _, _]) if all_text(args) => PgKeyType::Text,
            _ => PgKeyType::Other,
        },
        "substr" | "substring" => match plain_call_args(func).as_deref() {
            Some([first, ..]) if infer_expr_type(first, scopes, known_cols) == PgKeyType::Text => {
                PgKeyType::Text
            }
            _ => PgKeyType::Other,
        },
        "string_agg" => {
            let FunctionArguments::List(list) = &func.args else {
                return PgKeyType::Other;
            };
            if list.args.len() != 2 {
                return PgKeyType::Other;
            }
            let Some(val) = list.args.first().and_then(function_arg_expr) else {
                return PgKeyType::Other;
            };
            let Some(sep) = list.args.get(1).and_then(function_arg_expr) else {
                return PgKeyType::Other;
            };
            if infer_expr_type(val, scopes, known_cols) == PgKeyType::Text
                && infer_expr_type(sep, scopes, known_cols) == PgKeyType::Text
            {
                PgKeyType::Text
            } else {
                PgKeyType::Other
            }
        }
        // `count` unconditionally returns `bigint` (`int8`).
        "count" => PgKeyType::Integer,
        // `length(lseg)` / `length(path)` return `double precision`; require a
        // proven `text` operand for every string-length/position function.
        "length" | "char_length" | "character_length" | "octet_length" => {
            match plain_call_args(func).as_deref() {
                Some([arg]) if infer_expr_type(arg, scopes, known_cols) == PgKeyType::Text => {
                    PgKeyType::Integer
                }
                _ => PgKeyType::Other,
            }
        }
        "strpos" => match plain_call_args(func).as_deref() {
            Some(args @ [_, _]) if all_text(args) => PgKeyType::Integer,
            _ => PgKeyType::Other,
        },
        "starts_with" => {
            if plain_call_args(func).is_some() {
                PgKeyType::Boolean
            } else {
                PgKeyType::Other
            }
        }
        "bool_and" | "bool_or" | "every" => PgKeyType::Boolean,
        "coalesce" | "greatest" | "least" => plain_call_args(func)
            .filter(|args| !args.is_empty())
            .map_or(PgKeyType::Other, |args| {
                merged_common_type(args, scopes, known_cols)
            }),
        // PostgreSQL resolves `nullif(a, b)` via the `=` operator between both
        // operands, promoting e.g. `nullif(int8, float8)` to `float8`. Merge
        // both argument types so cross-type promotions become `Other`.
        "nullif" => match plain_call_args(func).as_deref() {
            Some(&[left, right]) => merged_type([left, right], scopes, known_cols),
            _ => PgKeyType::Other,
        },
        "min" | "max" => {
            let FunctionArguments::List(list) = &func.args else {
                return PgKeyType::Other;
            };
            if list.args.len() != 1 {
                return PgKeyType::Other;
            }
            match list
                .args
                .first()
                .and_then(function_arg_expr)
                .map_or(PgKeyType::Other, |e| infer_expr_type(e, scopes, known_cols))
            {
                ty if ty.is_safe_key() => ty,
                _ => PgKeyType::Other,
            }
        }
        // `sum(bigint)` returns `numeric`, `avg` returns `numeric`/`float8`.
        _ => PgKeyType::Other,
    }
}

/// The arguments of a plain call `f(a, b, ...)`. `None` when the call carries
/// `FILTER`, `WITHIN GROUP`, `DISTINCT`/`ALL`, a trailing clause such as
/// `ORDER BY`, or an argument that is not an expression (`*`, `alias.*`).
fn plain_call_args(func: &Function) -> Option<Vec<&Expr>> {
    if func.filter.is_some() || !func.within_group.is_empty() {
        return None;
    }
    let FunctionArguments::List(list) = &func.args else {
        return None;
    };
    if list.duplicate_treatment.is_some() || !list.clauses.is_empty() {
        return None;
    }
    list.args.iter().map(function_arg_expr).collect()
}

fn pg_key_type_from_data_type(data_type: &DataType) -> PgKeyType {
    match data_type {
        DataType::Text | DataType::Varchar(_) | DataType::CharacterVarying(_) => PgKeyType::Text,
        DataType::SmallInt(_)
        | DataType::Int2(_)
        | DataType::Int(_)
        | DataType::Int4(_)
        | DataType::Integer(_)
        | DataType::BigInt(_)
        | DataType::Int8(_) => PgKeyType::Integer,
        DataType::Numeric(_) | DataType::Decimal(_) | DataType::Dec(_) => PgKeyType::Numeric,
        DataType::Boolean | DataType::Bool => PgKeyType::Boolean,
        DataType::Custom(name, mods) if mods.is_empty() => {
            match unqualified_function_name(name).as_deref() {
                Some("text" | "varchar") => PgKeyType::Text,
                Some("int2" | "int4" | "int8") => PgKeyType::Integer,
                Some("numeric" | "decimal") => PgKeyType::Numeric,
                Some("bool" | "boolean") => PgKeyType::Boolean,
                _ => PgKeyType::Other,
            }
        }
        _ => PgKeyType::Other,
    }
}

enum DerivedColName {
    /// Preserves the exact source identifier and its quoting style.
    Source(Ident),
    /// A PostgreSQL-synthesized name (always emitted double-quoted).
    Synthesized(String),
}

impl DerivedColName {
    fn into_ident(self) -> Ident {
        match self {
            Self::Source(id) => id,
            Self::Synthesized(s) => Ident::with_quote('"', s),
        }
    }

    fn synthesized(name: &str) -> Self {
        Self::Synthesized(name.to_string())
    }
}

/// How firmly PostgreSQL settles on the name it derives for an expression
/// (the return value of `FigureColnameInternal`). A wrapping `CAST` or
/// `CASE ... ELSE` keeps the name of what it wraps only when that name is
/// [`NameStrength::Strong`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameStrength {
    /// No name of its own: the column is `?column?`.
    Unnamed,
    /// A fallback name (`case`), which a wrapping construct replaces.
    Weak,
    /// A name taken from a column, a function or a subquery's column.
    Strong,
}

/// `?column?`, the name PostgreSQL gives an expression it derives no name for.
fn unnamed_column() -> (NameStrength, DerivedColName) {
    (
        NameStrength::Unnamed,
        DerivedColName::synthesized("?column?"),
    )
}

fn strong_name(name: &str) -> (NameStrength, DerivedColName) {
    (NameStrength::Strong, DerivedColName::synthesized(name))
}

/// Functions whose PostgreSQL `FigureColnameInternal` output name is guaranteed
/// identical to their folded identifier across PostgreSQL 14 through 18 (sorted
/// for binary search; excludes `trim`, `character_length`, `char_length`, etc.,
/// whose catalog/parser name can differ from the SQL spelling).
const KNOWN_COLNAME_FUNCTIONS: &[&str] = &[
    "abs",
    "array_agg",
    "avg",
    "bool_and",
    "bool_or",
    "btrim",
    "ceil",
    "ceiling",
    "coalesce",
    "concat",
    "concat_ws",
    "count",
    "date_part",
    "date_trunc",
    "div",
    "every",
    "floor",
    "greatest",
    "initcap",
    "isfinite",
    "json_extract_path",
    "json_extract_path_text",
    "jsonb_array_length",
    "jsonb_extract_path",
    "jsonb_extract_path_text",
    "jsonb_typeof",
    "least",
    "left",
    "length",
    "lower",
    "lpad",
    "ltrim",
    "max",
    "md5",
    "min",
    "mod",
    "nullif",
    "octet_length",
    "regexp_match",
    "regexp_replace",
    "replace",
    "reverse",
    "right",
    "round",
    "rpad",
    "rtrim",
    "sign",
    "split_part",
    "starts_with",
    "string_agg",
    "strpos",
    "substr",
    "substring",
    "sum",
    "to_char",
    "to_date",
    "to_number",
    "to_timestamp",
    "trunc",
    "upper",
    "width_bucket",
];

/// Models PostgreSQL's `FigureColnameInternal` (`parse_target.c`) on a strict
/// allowlist of expressions whose derived output column name is identical
/// across PostgreSQL 14–18.
///
/// Returns `None` for any unaliased literal (`true`/`false` is `"bool"` on
/// PG 14 and `"?column?"` on PG 15+, typed strings/intervals depend on type
/// names), bare SQL value keywords, or unrecognized expressions.
fn figure_colname(expr: &Expr) -> Option<(NameStrength, DerivedColName)> {
    match expr {
        Expr::Nested(inner) => figure_colname(inner),
        Expr::Identifier(id) if !is_bare_sql_value_keyword(id) => {
            Some((NameStrength::Strong, DerivedColName::Source(id.clone())))
        }
        Expr::CompoundIdentifier(parts) if parts.len() == 2 => Some((
            NameStrength::Strong,
            DerivedColName::Source(parts[1].clone()),
        )),
        Expr::Function(func) => {
            if matches!(func.args, FunctionArguments::None) {
                return None;
            }
            let ident = single_part_ident(&func.name)?;
            let key = pg_key(ident);
            KNOWN_COLNAME_FUNCTIONS
                .binary_search(&key.as_str())
                .ok()
                .map(|_| strong_name(&key))
        }
        Expr::Exists { negated: false, .. } => Some(strong_name("exists")),
        // `NOT EXISTS (...)` is a `NOT` expression, which has no name.
        Expr::Exists { negated: true, .. } => Some(unnamed_column()),
        Expr::Subquery(sub) => {
            let SetExpr::Select(select) = sub.body.as_ref() else {
                return None;
            };
            let [item] = select.projection.as_slice() else {
                return None;
            };
            let name = match item {
                SelectItem::ExprWithAlias { alias, .. } => DerivedColName::Source(alias.clone()),
                SelectItem::UnnamedExpr(inner) => figure_colname(inner)?.1,
                _ => return None,
            };
            // In PostgreSQL `FigureColnameInternal`, an `EXPR_SUBLINK` calls
            // `FigureColname` on its single target entry and returns strength 2
            // (`Strong`).
            Some((NameStrength::Strong, name))
        }
        Expr::Cast { expr: inner, .. } => {
            let (strength, name) = figure_colname(inner)?;
            // Without a strong inner name PostgreSQL substitutes the catalog
            // type name (e.g. `int4`, `timestamptz`), which we do not guess.
            (strength == NameStrength::Strong).then_some((strength, name))
        }
        Expr::Case { else_result, .. } => {
            if let Some(el) = else_result {
                // Non-boolean scalar literals carry strength 0 on PG 14–18, so
                // a wrapping `CASE ... ELSE 'n' END` or `ELSE 0 END` derives
                // `"case"` identically on all supported versions.
                if matches!(
                    unwrap_nested(el),
                    Expr::Value(
                        Value::SingleQuotedString(_)
                            | Value::EscapedStringLiteral(_)
                            | Value::DollarQuotedString(_)
                            | Value::Number(_, false)
                            | Value::Null
                    )
                ) {
                    return Some((NameStrength::Weak, DerivedColName::synthesized("case")));
                }
                let (strength, name) = figure_colname(el)?;
                if strength == NameStrength::Strong {
                    return Some((strength, name));
                }
            }
            Some((NameStrength::Weak, DerivedColName::synthesized("case")))
        }
        Expr::Substring { .. } => Some(strong_name("substring")),
        Expr::Extract { .. } => Some(strong_name("extract")),
        Expr::Position { .. } => Some(strong_name("position")),
        Expr::BinaryOp { .. }
        | Expr::UnaryOp { .. }
        | Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::IsTrue(_)
        | Expr::IsNotTrue(_)
        | Expr::IsFalse(_)
        | Expr::IsNotFalse(_)
        | Expr::IsDistinctFrom(_, _)
        | Expr::IsNotDistinctFrom(_, _)
        | Expr::InList { .. }
        | Expr::Between { .. }
        | Expr::Like { .. }
        | Expr::ILike { .. } => Some(unnamed_column()),
        _ => None,
    }
}

/// The exact PostgreSQL output column name of `item`, either its explicit alias
/// or its statically derived name via [`figure_colname`].
fn derived_output_ident(item: &SelectItem) -> Option<Ident> {
    match item {
        SelectItem::ExprWithAlias { alias, .. } => Some(alias.clone()),
        SelectItem::UnnamedExpr(expr) => figure_colname(expr).map(|(_, name)| name.into_ident()),
        SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => None,
    }
}

/// How many output columns carry each name, so `ORDER BY name` can be told
/// apart from an ambiguous or an input-column reference.
fn count_output_names<'a>(names: impl IntoIterator<Item = &'a Ident>) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for name in names {
        *counts.entry(pg_key(name)).or_insert(0) += 1;
    }
    counts
}

/// A wildcard without `EXCLUDE`/`EXCEPT`/`RENAME`/`REPLACE`/`ILIKE`.
fn is_plain_wildcard(options: &WildcardAdditionalOptions) -> bool {
    options.opt_exclude.is_none()
        && options.opt_except.is_none()
        && options.opt_rename.is_none()
        && options.opt_replace.is_none()
        && options.opt_ilike.is_none()
}

/// The `(relation, column)` pairs a wildcard item (`*` or `alias.*`) stands
/// for, in output order, or `None` when any of them is not statically known.
fn wildcard_columns<'a>(
    item: &SelectItem,
    scopes: Option<&'a [FromScope]>,
) -> Option<Vec<(&'a Ident, &'a ColumnInfo)>> {
    let (qualifier, options) = match item {
        SelectItem::QualifiedWildcard(name, options) => (Some(name), options),
        SelectItem::Wildcard(options) => (None, options),
        SelectItem::UnnamedExpr(_) | SelectItem::ExprWithAlias { .. } => return None,
    };
    if !is_plain_wildcard(options) {
        return None;
    }
    let expanded: Vec<&FromScope> = match qualifier {
        Some(name) => {
            let key = pg_key(single_part_ident(name)?);
            vec![scopes?.iter().find(|s| s.exposed_key == key)?]
        }
        None => scopes?.iter().collect(),
    };
    let mut columns = Vec::new();
    for scope in expanded {
        for column in scope.columns.as_ref()? {
            columns.push((&scope.exposed_ident, column));
        }
    }
    Some(columns)
}

fn has_duplicate_column_keys(cols: &[ColumnInfo]) -> bool {
    let mut seen = HashSet::with_capacity(cols.len());
    cols.iter().any(|col| !seen.insert(pg_key(&col.ident)))
}

// ---------------------------------------------------------------------------
// Strict expression allowlists
// ---------------------------------------------------------------------------

/// PostgreSQL bare SQL value keywords that evaluate session/transaction state
/// rather than referencing a table column (sorted for binary search).
///
/// Unquoted occurrences of these identifiers (or zero-argument calls to them)
/// are refused everywhere so they can never collide with a same-named column or
/// shift evaluation semantics.
const SQL_VALUE_KEYWORDS: &[&str] = &[
    "current_catalog",
    "current_date",
    "current_path",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "localtime",
    "localtimestamp",
    "session_user",
    "system_user",
    "user",
];

fn is_bare_sql_value_keyword(ident: &Ident) -> bool {
    ident.quote_style.is_none()
        && SQL_VALUE_KEYWORDS
            .binary_search(&ident.value.to_ascii_lowercase().as_str())
            .is_ok()
}

/// Strict allowlist of non-volatile, non-aggregate, non-SRF PostgreSQL scalar
/// functions permitted in expressions rewritten or lifted by this pass (sorted
/// for binary search).
const ALLOWED_SCALAR_FUNCTIONS: &[&str] = &[
    "abs",
    "btrim",
    "ceil",
    "ceiling",
    "char_length",
    "character_length",
    "coalesce",
    "concat",
    "concat_ws",
    "date_part",
    "date_trunc",
    "div",
    "floor",
    "greatest",
    "initcap",
    "isfinite",
    "json_extract_path",
    "json_extract_path_text",
    "jsonb_array_length",
    "jsonb_extract_path",
    "jsonb_extract_path_text",
    "jsonb_typeof",
    "least",
    "left",
    "length",
    "lower",
    "lpad",
    "ltrim",
    "md5",
    "mod",
    "nullif",
    "octet_length",
    "position",
    "regexp_match",
    "regexp_replace",
    "replace",
    "reverse",
    "right",
    "round",
    "rpad",
    "rtrim",
    "sign",
    "split_part",
    "starts_with",
    "strpos",
    "substr",
    "substring",
    "to_char",
    "to_date",
    "to_number",
    "to_timestamp",
    "trim",
    "trunc",
    "upper",
    "width_bucket",
];

/// Strict allowlist of order-independent PostgreSQL aggregate functions
/// permitted in grouped outer `SELECT` / `HAVING` / `ORDER BY` expressions
/// (sorted for binary search). Order-sensitive aggregates (`array_agg`,
/// `string_agg`, `json_agg`, `jsonb_agg`, `xmlagg`) are excluded so changing
/// join/scan plans can never alter concatenated or array element order.
const ALLOWED_AGGREGATE_FUNCTIONS: &[&str] = &[
    "avg", "bool_and", "bool_or", "count", "every", "max", "min", "sum",
];

/// Strict allowlist of PostgreSQL scalar functions that are total (cannot
/// raise a runtime error on valid typed inputs) and therefore safe to evaluate
/// across all inner rows in a scalar-aggregate helper CTE (sorted for binary
/// search).
const TOTAL_SAFE_INNER_FUNCTIONS: &[&str] = &[
    "btrim",
    "char_length",
    "character_length",
    "coalesce",
    "concat",
    "concat_ws",
    "greatest",
    "least",
    "length",
    "lower",
    "ltrim",
    "md5",
    "nullif",
    "octet_length",
    "replace",
    "reverse",
    "rtrim",
    "starts_with",
    "strpos",
    "trim",
    "upper",
];

/// The lower-cased name of an unqualified function, as the allowlists above
/// spell it. `None` for a schema-qualified name.
fn unqualified_function_name(name: &ObjectName) -> Option<String> {
    single_part_ident(name).map(|ident| ident.value.to_ascii_lowercase())
}

fn is_allowed_scalar_function_header(func: &Function) -> Option<&FunctionArgumentList> {
    if func.over.is_some()
        || func.filter.is_some()
        || !func.within_group.is_empty()
        || func.null_treatment.is_some()
        || func.uses_odbc_syntax
        || !matches!(func.parameters, FunctionArguments::None)
    {
        return None;
    }
    let name = unqualified_function_name(&func.name)?;
    if ALLOWED_SCALAR_FUNCTIONS
        .binary_search(&name.as_str())
        .is_err()
    {
        return None;
    }
    let FunctionArguments::List(list) = &func.args else {
        return None;
    };
    if list.duplicate_treatment.is_some() || !list.clauses.is_empty() {
        return None;
    }
    Some(list)
}

fn is_allowed_aggregate_function_header(func: &Function) -> Option<(&str, &FunctionArgumentList)> {
    if func.over.is_some()
        || !func.within_group.is_empty()
        || func.null_treatment.is_some()
        || func.uses_odbc_syntax
        || !matches!(func.parameters, FunctionArguments::None)
    {
        return None;
    }
    let name = unqualified_function_name(&func.name)?;
    let idx = ALLOWED_AGGREGATE_FUNCTIONS
        .binary_search(&name.as_str())
        .ok()?;
    let FunctionArguments::List(list) = &func.args else {
        return None;
    };
    if !matches!(
        list.duplicate_treatment,
        None | Some(DuplicateTreatment::Distinct) | Some(DuplicateTreatment::All)
    ) {
        return None;
    }
    Some((ALLOWED_AGGREGATE_FUNCTIONS[idx], list))
}

fn is_allowed_value_literal(value: &Value) -> bool {
    matches!(
        value,
        Value::SingleQuotedString(_)
            | Value::EscapedStringLiteral(_)
            | Value::DollarQuotedString(_)
            | Value::Number(_, false)
            | Value::Boolean(_)
            | Value::Null
            | Value::Placeholder(_)
    )
}

fn is_allowed_unary_op(op: &UnaryOperator) -> bool {
    matches!(
        op,
        UnaryOperator::Plus | UnaryOperator::Minus | UnaryOperator::Not
    )
}

fn is_allowed_binary_op(op: &BinaryOperator) -> bool {
    matches!(
        op,
        BinaryOperator::Plus
            | BinaryOperator::Minus
            | BinaryOperator::Multiply
            | BinaryOperator::Divide
            | BinaryOperator::Modulo
            | BinaryOperator::StringConcat
            | BinaryOperator::Gt
            | BinaryOperator::Lt
            | BinaryOperator::GtEq
            | BinaryOperator::LtEq
            | BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::And
            | BinaryOperator::Or
    )
}

fn is_allowed_interval(interval: &sqlparser::ast::Interval) -> bool {
    matches!(
        interval.value.as_ref(),
        Expr::Value(
            Value::SingleQuotedString(_)
                | Value::EscapedStringLiteral(_)
                | Value::DollarQuotedString(_)
        )
    )
}

/// Whether `expr` contains a call to any aggregate in
/// [`ALLOWED_AGGREGATE_FUNCTIONS`] (used only on expressions already validated
/// by the strict allowlist).
fn expr_has_allowed_aggregate(expr: &Expr) -> bool {
    struct AggCheck;
    impl Visitor for AggCheck {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
            if let Expr::Function(func) = expr
                && is_allowed_aggregate_function_header(func).is_some()
            {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }
    }
    Visit::visit(expr, &mut AggCheck).is_break()
}

/// Controls which extra constructs [`is_strict_outer_expr`] permits in an outer
/// query expression.
#[derive(Clone, Copy)]
struct OuterExprPolicy {
    /// Permit standard PostgreSQL aggregate calls (for grouped queries).
    allow_aggregates: bool,
    /// Permit opaque nested subqueries (`EXISTS` / scalar `Subquery`) to stay
    /// unrewritten when the outer `FROM` is preserved (ungrouped scalar aggs).
    allow_opaque_subqueries: bool,
}

/// Strict positive allowlist for outer query expressions (`SELECT`, `HAVING`,
/// `ORDER BY`). Refuses any unrecognized AST node, window function, volatile
/// function, set-returning function, bare SQL value keyword, whole-row alias
/// reference, non-expression function argument (except `count(*)`), and any
/// aggregate failing [`is_order_invariant_agg_args`].
fn is_strict_outer_expr(
    expr: &Expr,
    outer_scopes: &[FromScope],
    outer_keys: &HashSet<String>,
    known_cols: &KnownColumns,
    policy: OuterExprPolicy,
) -> bool {
    match expr {
        Expr::Nested(inner) => {
            is_strict_outer_expr(inner, outer_scopes, outer_keys, known_cols, policy)
        }
        Expr::Identifier(id) => !is_bare_sql_value_keyword(id) && !outer_keys.contains(&pg_key(id)),
        Expr::CompoundIdentifier(parts) => parts.len() == 2,
        Expr::Value(val) => is_allowed_value_literal(val),
        Expr::TypedString { .. } => true,
        Expr::Interval(iv) => is_allowed_interval(iv),
        Expr::UnaryOp { op, expr } => {
            is_allowed_unary_op(op)
                && is_strict_outer_expr(expr, outer_scopes, outer_keys, known_cols, policy)
        }
        Expr::BinaryOp { left, op, right } => {
            is_allowed_binary_op(op)
                && is_strict_outer_expr(left, outer_scopes, outer_keys, known_cols, policy)
                && is_strict_outer_expr(right, outer_scopes, outer_keys, known_cols, policy)
        }
        Expr::Cast {
            kind: CastKind::Cast | CastKind::DoubleColon,
            expr,
            format: None,
            ..
        } => is_strict_outer_expr(expr, outer_scopes, outer_keys, known_cols, policy),
        Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::IsTrue(inner)
        | Expr::IsNotTrue(inner)
        | Expr::IsFalse(inner)
        | Expr::IsNotFalse(inner) => {
            is_strict_outer_expr(inner, outer_scopes, outer_keys, known_cols, policy)
        }
        Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => {
            is_strict_outer_expr(left, outer_scopes, outer_keys, known_cols, policy)
                && is_strict_outer_expr(right, outer_scopes, outer_keys, known_cols, policy)
        }
        Expr::InList { expr, list, .. } => {
            is_strict_outer_expr(expr, outer_scopes, outer_keys, known_cols, policy)
                && list
                    .iter()
                    .all(|e| is_strict_outer_expr(e, outer_scopes, outer_keys, known_cols, policy))
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            is_strict_outer_expr(expr, outer_scopes, outer_keys, known_cols, policy)
                && is_strict_outer_expr(low, outer_scopes, outer_keys, known_cols, policy)
                && is_strict_outer_expr(high, outer_scopes, outer_keys, known_cols, policy)
        }
        Expr::Like { expr, pattern, .. } | Expr::ILike { expr, pattern, .. } => {
            is_strict_outer_expr(expr, outer_scopes, outer_keys, known_cols, policy)
                && is_strict_outer_expr(pattern, outer_scopes, outer_keys, known_cols, policy)
        }
        Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            operand.as_deref().is_none_or(|e| {
                is_strict_outer_expr(e, outer_scopes, outer_keys, known_cols, policy)
            }) && conditions
                .iter()
                .all(|e| is_strict_outer_expr(e, outer_scopes, outer_keys, known_cols, policy))
                && results
                    .iter()
                    .all(|e| is_strict_outer_expr(e, outer_scopes, outer_keys, known_cols, policy))
                && else_result.as_deref().is_none_or(|e| {
                    is_strict_outer_expr(e, outer_scopes, outer_keys, known_cols, policy)
                })
        }
        Expr::Substring {
            expr,
            substring_from,
            substring_for,
            special: false,
        } => {
            is_strict_outer_expr(expr, outer_scopes, outer_keys, known_cols, policy)
                && substring_from.as_deref().is_none_or(|e| {
                    is_strict_outer_expr(e, outer_scopes, outer_keys, known_cols, policy)
                })
                && substring_for.as_deref().is_none_or(|e| {
                    is_strict_outer_expr(e, outer_scopes, outer_keys, known_cols, policy)
                })
        }
        Expr::Trim {
            expr,
            trim_what,
            trim_characters: None,
            ..
        } => {
            is_strict_outer_expr(expr, outer_scopes, outer_keys, known_cols, policy)
                && trim_what.as_deref().is_none_or(|e| {
                    is_strict_outer_expr(e, outer_scopes, outer_keys, known_cols, policy)
                })
        }
        Expr::Extract { expr, .. } => {
            is_strict_outer_expr(expr, outer_scopes, outer_keys, known_cols, policy)
        }
        Expr::Position { expr, r#in } => {
            is_strict_outer_expr(expr, outer_scopes, outer_keys, known_cols, policy)
                && is_strict_outer_expr(r#in, outer_scopes, outer_keys, known_cols, policy)
        }
        Expr::Function(func) => {
            if let Some(list) = is_allowed_scalar_function_header(func) {
                return list.args.iter().all(|arg| match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                        is_strict_outer_expr(e, outer_scopes, outer_keys, known_cols, policy)
                    }
                    _ => false,
                });
            }
            if policy.allow_aggregates
                && let Some((name, list)) = is_allowed_aggregate_function_header(func)
            {
                if !is_order_invariant_agg_args(name, list, outer_scopes, known_cols) {
                    return false;
                }
                // Inside an aggregate call, nested aggregates and subqueries
                // are forbidden.
                let arg_policy = OuterExprPolicy {
                    allow_aggregates: false,
                    allow_opaque_subqueries: false,
                };
                let filter_ok = func.filter.as_deref().is_none_or(|f| {
                    is_strict_outer_expr(f, outer_scopes, outer_keys, known_cols, arg_policy)
                });
                let args_ok = list.args.iter().all(|arg| match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Wildcard) => name == "count",
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                        is_strict_outer_expr(e, outer_scopes, outer_keys, known_cols, arg_policy)
                    }
                    _ => false,
                });
                return filter_ok && args_ok;
            }
            false
        }
        Expr::Subquery(_) | Expr::Exists { .. } if policy.allow_opaque_subqueries => true,
        _ => false,
    }
}

/// What a scalar aggregate returns when no inner row matches, which decides
/// how the unmatched side of the `LEFT JOIN` is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScalarAggKind {
    /// `count`: `0` over no rows, so the joined `NULL` becomes `0`.
    Count,
    /// `sum`, `min`, `max`, `avg`, `string_agg`: `NULL` over no rows, which is
    /// what the join already yields.
    NullOnEmpty,
}

fn is_string_literal(expr: &Expr) -> bool {
    matches!(
        unwrap_nested(expr),
        Expr::Value(
            Value::SingleQuotedString(_)
                | Value::EscapedStringLiteral(_)
                | Value::DollarQuotedString(_)
        )
    )
}

/// Returns `true` when a `string_agg` aggregate call is provably invariant to
/// input row arrival order on PostgreSQL:
/// - its delimiter (2nd arg) is a constant string literal,
/// - its value expression (1st arg) has proven `PgKeyType::Text`, and
/// - either `DISTINCT` is set (PostgreSQL sorts `agg(DISTINCT ...)` ascending
///   by its arguments before deduplicating, with any explicit `ORDER BY`
///   matching the value expression), or an explicit `ORDER BY` clause includes
///   the value expression itself (so rows that tie on `ORDER BY` have identical
///   values and constant separators, making every tie permutation yield the
///   exact same string).
///
/// Refuses un-ordered `string_agg(x, ',')`, non-covering `ORDER BY` such as
/// `string_agg(x, ',' ORDER BY y)` when `y != x`, and non-literal separators.
fn is_order_invariant_string_agg(
    func: &Function,
    scopes: &[FromScope],
    known_cols: &KnownColumns,
) -> bool {
    let FunctionArguments::List(list) = &func.args else {
        return false;
    };
    if list.args.len() != 2 {
        return false;
    }
    let Some(val_expr) = list.args.first().and_then(function_arg_expr) else {
        return false;
    };
    let Some(sep_expr) = list.args.get(1).and_then(function_arg_expr) else {
        return false;
    };
    if !is_string_literal(sep_expr)
        || infer_expr_type(val_expr, scopes, known_cols) != PgKeyType::Text
    {
        return false;
    }
    let val_core = unwrap_nested(val_expr);
    let mut order_exprs: Vec<&sqlparser::ast::OrderByExpr> = Vec::new();
    for clause in &list.clauses {
        match clause {
            FunctionArgumentClause::OrderBy(obs) => {
                if obs.iter().any(|ob| ob.with_fill.is_some()) {
                    return false;
                }
                order_exprs.extend(obs.iter());
            }
            _ => return false,
        }
    }
    match list.duplicate_treatment {
        Some(DuplicateTreatment::Distinct) => {
            // `string_agg(DISTINCT x, '<lit>')` sorts by `x` ascending in
            // PostgreSQL; allow either no explicit ORDER BY or an ORDER BY over
            // `x` itself.
            order_exprs
                .iter()
                .all(|ob| unwrap_nested(&ob.expr) == val_core)
        }
        None | Some(DuplicateTreatment::All) => {
            // Without DISTINCT, require an explicit ORDER BY that covers the
            // value expression so ties cannot reorder distinct strings.
            order_exprs
                .iter()
                .any(|ob| unwrap_nested(&ob.expr) == val_core)
        }
    }
}

/// Returns `true` when an allowlisted aggregate call (other than `string_agg`,
/// which is validated separately by [`is_order_invariant_string_agg`]) is
/// provably invariant to input row arrival order on PostgreSQL.
///
/// Rules:
/// - No aggregate-level `ORDER BY` or other trailing clauses (`list.clauses`
///   must be empty).
/// - `DISTINCT` is permitted ONLY over proven `Integer` or uncollated `Text`:
///   - `sum(DISTINCT x)` / `avg(DISTINCT x)`: `Integer` only — refuses
///     `Numeric` because equal decimals with different scales (`5.0` vs `5.00`)
///     keep an input-order-dependent representative scale.
///   - `count(DISTINCT x)`: `Integer` or uncollated `Text` only.
///   - `min(DISTINCT x)` / `max(DISTINCT x)`: `Integer` or uncollated `Text`.
///   - `bool_and` / `bool_or` / `every`: never `DISTINCT`.
/// - Without `DISTINCT`:
///   - `count(*)` or single-argument `count(e)`: always order-invariant.
///   - `sum(e)` / `avg(e)`: proven exact `Integer` or `Numeric` only (refuses
///     `real` / `double precision` and unknown types).
///   - `min(e)` / `max(e)`: proven `Integer` or uncollated `Text` only
///     (safe under PostgreSQL's deterministic database default collation,
///     including ICU deterministic collations, because `varstr_cmp` breaks ties
///     with `memcmp`; refuses `Numeric`, floats, collated text, and unknowns).
///   - `bool_and(e)` / `bool_or(e)` / `every(e)`: proven `Boolean` argument.
fn is_order_invariant_agg_args(
    name: &str,
    list: &FunctionArgumentList,
    scopes: &[FromScope],
    known_cols: &KnownColumns,
) -> bool {
    if !list.clauses.is_empty() {
        return false;
    }
    let is_distinct = match list.duplicate_treatment {
        None | Some(DuplicateTreatment::All) => false,
        Some(DuplicateTreatment::Distinct) => true,
    };
    let [arg] = list.args.as_slice() else {
        return false;
    };
    match name {
        "count" => match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Wildcard) => !is_distinct,
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                if is_distinct {
                    matches!(
                        infer_expr_type(e, scopes, known_cols),
                        PgKeyType::Integer | PgKeyType::Text
                    )
                } else {
                    true
                }
            }
            _ => false,
        },
        "sum" | "avg" => {
            let Some(e) = function_arg_expr(arg) else {
                return false;
            };
            let ty = infer_expr_type(e, scopes, known_cols);
            if is_distinct {
                ty == PgKeyType::Integer
            } else {
                matches!(ty, PgKeyType::Integer | PgKeyType::Numeric)
            }
        }
        "min" | "max" => {
            let Some(e) = function_arg_expr(arg) else {
                return false;
            };
            matches!(
                infer_expr_type(e, scopes, known_cols),
                PgKeyType::Integer | PgKeyType::Text
            )
        }
        "bool_and" | "bool_or" | "every" => {
            !is_distinct
                && function_arg_expr(arg)
                    .is_some_and(|e| infer_expr_type(e, scopes, known_cols) == PgKeyType::Boolean)
        }
        _ => false,
    }
}

fn classify_scalar_agg(
    func: &Function,
    inner_scopes: &[FromScope],
    known_cols: &KnownColumns,
) -> Option<ScalarAggKind> {
    if func.over.is_some()
        || func.null_treatment.is_some()
        || !func.within_group.is_empty()
        || func.uses_odbc_syntax
        || !matches!(func.parameters, FunctionArguments::None)
    {
        return None;
    }
    let name = unqualified_function_name(&func.name)?;
    if name == "string_agg" {
        return is_order_invariant_string_agg(func, inner_scopes, known_cols)
            .then_some(ScalarAggKind::NullOnEmpty);
    }
    if !matches!(name.as_str(), "count" | "sum" | "avg" | "min" | "max") {
        return None;
    }
    let FunctionArguments::List(list) = &func.args else {
        return None;
    };
    if !is_order_invariant_agg_args(&name, list, inner_scopes, known_cols) {
        return None;
    }
    Some(if name == "count" {
        ScalarAggKind::Count
    } else {
        ScalarAggKind::NullOnEmpty
    })
}

/// Structural allowlist of simple scalar expressions admitted inside a
/// pre-aggregated scalar-aggregate CTE (arguments, `FILTER`, inner-only
/// predicates, and correlation keys).
///
/// Rejects obviously fallible forms (such as explicit casts, division,
/// regular expressions, and arbitrary functions), but cannot guarantee that
/// every evaluation on an unmatched row is error-free (for example, a column
/// read from an upstream CTE that contains a cast, or a dynamic `LIKE` pattern
/// with a trailing escape character). When extra evaluation raises a
/// PostgreSQL data error (class `22`), the PostgreSQL runner rolls back its
/// savepoint and retries the original SQL once.
fn is_total_inner_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => is_total_inner_expr(inner),
        Expr::Identifier(id) => !is_bare_sql_value_keyword(id),
        Expr::CompoundIdentifier(parts) => parts.len() == 2,
        Expr::Value(val) => is_allowed_value_literal(val),
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => is_total_inner_expr(expr),
        Expr::UnaryOp {
            op: UnaryOperator::Plus | UnaryOperator::Minus,
            expr,
        } => matches!(unwrap_nested(expr), Expr::Value(Value::Number(_, false))),
        Expr::BinaryOp {
            left,
            op:
                BinaryOperator::And
                | BinaryOperator::Or
                | BinaryOperator::Eq
                | BinaryOperator::NotEq
                | BinaryOperator::Lt
                | BinaryOperator::LtEq
                | BinaryOperator::Gt
                | BinaryOperator::GtEq
                | BinaryOperator::StringConcat,
            right,
        } => is_total_inner_expr(left) && is_total_inner_expr(right),
        Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::IsTrue(inner)
        | Expr::IsNotTrue(inner)
        | Expr::IsFalse(inner)
        | Expr::IsNotFalse(inner) => is_total_inner_expr(inner),
        Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => {
            is_total_inner_expr(left) && is_total_inner_expr(right)
        }
        Expr::InList { expr, list, .. } => {
            is_total_inner_expr(expr) && list.iter().all(is_total_inner_expr)
        }
        Expr::Between {
            expr, low, high, ..
        } => is_total_inner_expr(expr) && is_total_inner_expr(low) && is_total_inner_expr(high),
        Expr::Like {
            expr,
            pattern,
            escape_char: None,
            ..
        }
        | Expr::ILike {
            expr,
            pattern,
            escape_char: None,
            ..
        } => is_total_inner_expr(expr) && is_total_inner_expr(pattern),
        Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            operand.as_deref().is_none_or(is_total_inner_expr)
                && conditions.iter().all(is_total_inner_expr)
                && results.iter().all(is_total_inner_expr)
                && else_result.as_deref().is_none_or(is_total_inner_expr)
        }
        Expr::Function(func) => {
            if func.over.is_some()
                || func.filter.is_some()
                || !func.within_group.is_empty()
                || func.null_treatment.is_some()
                || func.uses_odbc_syntax
                || !matches!(func.parameters, FunctionArguments::None)
            {
                return false;
            }
            let Some(name) = unqualified_function_name(&func.name) else {
                return false;
            };
            if TOTAL_SAFE_INNER_FUNCTIONS
                .binary_search(&name.as_str())
                .is_err()
            {
                return false;
            }
            let FunctionArguments::List(list) = &func.args else {
                return false;
            };
            if list.duplicate_treatment.is_some() || !list.clauses.is_empty() {
                return false;
            }
            list.args.iter().all(|arg| match arg {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => is_total_inner_expr(e),
                _ => false,
            })
        }
        _ => false,
    }
}

/// Checks that the aggregate call's arguments, `FILTER` predicate, and
/// aggregate `ORDER BY` expressions are all total (non-throwing).
fn is_total_scalar_agg(func: &Function) -> bool {
    let Some(name) = unqualified_function_name(&func.name) else {
        return false;
    };
    if let Some(filter) = &func.filter
        && !is_total_inner_expr(filter)
    {
        return false;
    }
    let FunctionArguments::List(list) = &func.args else {
        return false;
    };
    if !matches!(
        list.duplicate_treatment,
        None | Some(DuplicateTreatment::Distinct) | Some(DuplicateTreatment::All)
    ) {
        return false;
    }
    let args_ok = list.args.iter().all(|arg| match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Wildcard) => name == "count",
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => is_total_inner_expr(e),
        _ => false,
    });
    let clauses_ok = list.clauses.iter().all(|clause| match clause {
        FunctionArgumentClause::OrderBy(exprs) => exprs
            .iter()
            .all(|ob| ob.with_fill.is_none() && is_total_inner_expr(&ob.expr)),
        _ => false,
    });
    args_ok && clauses_ok
}

fn expr_references_any_alias(expr: &Expr, aliases: &HashSet<String>) -> bool {
    struct AliasCheck<'a> {
        aliases: &'a HashSet<String>,
    }
    impl Visitor for AliasCheck<'_> {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
            if let Expr::CompoundIdentifier(parts) = expr
                && parts.len() == 2
                && self.aliases.contains(&pg_key(&parts[0]))
            {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }
    }
    Visit::visit(expr, &mut AliasCheck { aliases }).is_break()
}

fn expr_has_any_column_ref(expr: &Expr) -> bool {
    struct ColumnCheck;
    impl Visitor for ColumnCheck {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
            match expr {
                Expr::Identifier(_)
                | Expr::CompoundIdentifier(_)
                | Expr::Wildcard(_)
                | Expr::QualifiedWildcard(..)
                | Expr::CompositeAccess { .. } => {
                    return ControlFlow::Break(());
                }
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }
    Visit::visit(expr, &mut ColumnCheck).is_break()
}

/// Which side of a correlated subquery the column references of an expression
/// belong to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefScope {
    /// References no column (literals, parameters).
    Constant,
    /// References only inner columns.
    InnerOnly,
    /// References only outer columns.
    OuterOnly,
    /// References both inner and outer columns.
    Mixed,
    /// A reference that cannot be attributed, or a construct outside the
    /// strict expression allowlist.
    Invalid,
}

impl RefScope {
    fn merge(self, other: Self) -> Self {
        use RefScope::*;
        match (self, other) {
            (Invalid, _) | (_, Invalid) => Invalid,
            (Constant, x) | (x, Constant) => x,
            (InnerOnly, InnerOnly) => InnerOnly,
            (OuterOnly, OuterOnly) => OuterOnly,
            (InnerOnly, OuterOnly) | (OuterOnly, InnerOnly) | (Mixed, _) | (_, Mixed) => Mixed,
        }
    }
}

/// The relation aliases visible to an expression inside a correlated subquery.
struct SubqueryScopes<'a> {
    inner_keys: HashSet<String>,
    /// Column keys of the inner relation when there is exactly one and its
    /// columns are known: only then can an unqualified name be attributed.
    inner_single_cols: Option<HashSet<String>>,
    outer_keys: &'a HashSet<String>,
}

impl SubqueryScopes<'_> {
    /// Classifies a scalar inner/correlating expression under a strict positive
    /// allowlist. Any unrecognized AST node, bare SQL value keyword, window
    /// function, aggregate, volatile function, or SRF yields
    /// [`RefScope::Invalid`].
    fn classify(&self, expr: &Expr) -> RefScope {
        self.classify_expr(expr, false)
    }

    /// Classifies a top-level scalar aggregate expression in a matched scalar
    /// aggregate subquery (`count(...)`, `sum(...)`, `string_agg(...)`, etc.).
    fn classify_scalar_agg(&self, expr: &Expr) -> RefScope {
        self.classify_expr(expr, true)
    }

    fn classify_expr(&self, expr: &Expr, allow_top_level_agg: bool) -> RefScope {
        match expr {
            Expr::Nested(inner) => self.classify_expr(inner, allow_top_level_agg),
            Expr::Identifier(id) => {
                if is_bare_sql_value_keyword(id) {
                    return RefScope::Invalid;
                }
                let known_inner = self
                    .inner_single_cols
                    .as_ref()
                    .is_some_and(|cols| cols.contains(&pg_key(id)));
                // Never guess whether an unqualified column belongs to the
                // inner or the outer scope.
                if known_inner {
                    RefScope::InnerOnly
                } else {
                    RefScope::Invalid
                }
            }
            Expr::CompoundIdentifier(parts) => {
                let [qualifier, _column] = parts.as_slice() else {
                    return RefScope::Invalid;
                };
                let key = pg_key(qualifier);
                if self.inner_keys.contains(&key) {
                    RefScope::InnerOnly
                } else if self.outer_keys.contains(&key) {
                    RefScope::OuterOnly
                } else {
                    RefScope::Invalid
                }
            }
            Expr::Value(val) if is_allowed_value_literal(val) => RefScope::Constant,
            Expr::TypedString { .. } => RefScope::Constant,
            Expr::Interval(iv) if is_allowed_interval(iv) => RefScope::Constant,
            Expr::UnaryOp { op, expr } if is_allowed_unary_op(op) => {
                self.classify_expr(expr, false)
            }
            Expr::BinaryOp { left, op, right } if is_allowed_binary_op(op) => self
                .classify_expr(left, false)
                .merge(self.classify_expr(right, false)),
            Expr::Cast {
                kind: CastKind::Cast | CastKind::DoubleColon,
                expr,
                format: None,
                ..
            } => self.classify_expr(expr, false),
            Expr::IsNull(inner)
            | Expr::IsNotNull(inner)
            | Expr::IsTrue(inner)
            | Expr::IsNotTrue(inner)
            | Expr::IsFalse(inner)
            | Expr::IsNotFalse(inner) => self.classify_expr(inner, false),
            Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => self
                .classify_expr(left, false)
                .merge(self.classify_expr(right, false)),
            Expr::InList { expr, list, .. } => {
                let mut acc = self.classify_expr(expr, false);
                for item in list {
                    acc = acc.merge(self.classify_expr(item, false));
                }
                acc
            }
            Expr::Between {
                expr, low, high, ..
            } => self
                .classify_expr(expr, false)
                .merge(self.classify_expr(low, false))
                .merge(self.classify_expr(high, false)),
            Expr::Like { expr, pattern, .. } | Expr::ILike { expr, pattern, .. } => self
                .classify_expr(expr, false)
                .merge(self.classify_expr(pattern, false)),
            Expr::Case {
                operand,
                conditions,
                results,
                else_result,
            } => {
                let mut acc = operand
                    .as_deref()
                    .map_or(RefScope::Constant, |e| self.classify_expr(e, false));
                for e in conditions.iter().chain(results) {
                    acc = acc.merge(self.classify_expr(e, false));
                }
                if let Some(el) = else_result {
                    acc = acc.merge(self.classify_expr(el, false));
                }
                acc
            }
            Expr::Substring {
                expr,
                substring_from,
                substring_for,
                special: false,
            } => {
                let mut acc = self.classify_expr(expr, false);
                if let Some(from) = substring_from {
                    acc = acc.merge(self.classify_expr(from, false));
                }
                if let Some(for_expr) = substring_for {
                    acc = acc.merge(self.classify_expr(for_expr, false));
                }
                acc
            }
            Expr::Trim {
                expr,
                trim_what,
                trim_characters: None,
                ..
            } => {
                let mut acc = self.classify_expr(expr, false);
                if let Some(what) = trim_what {
                    acc = acc.merge(self.classify_expr(what, false));
                }
                acc
            }
            Expr::Extract { expr, .. } => self.classify_expr(expr, false),
            Expr::Position { expr, r#in } => self
                .classify_expr(expr, false)
                .merge(self.classify_expr(r#in, false)),
            Expr::Function(func) => {
                if let Some(list) = is_allowed_scalar_function_header(func) {
                    let mut acc = RefScope::Constant;
                    for arg in &list.args {
                        let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = arg else {
                            return RefScope::Invalid;
                        };
                        acc = acc.merge(self.classify_expr(e, false));
                    }
                    return acc;
                }
                if allow_top_level_agg {
                    // `classify_scalar_agg` has already gated order-sensitive
                    // aggregates (allowing `string_agg` only when provably
                    // order-invariant); accept either an order-independent
                    // aggregate header or a `string_agg` list here.
                    let header = is_allowed_aggregate_function_header(func).or_else(|| {
                        let name = unqualified_function_name(&func.name)?;
                        if name != "string_agg"
                            || func.over.is_some()
                            || !func.within_group.is_empty()
                            || func.null_treatment.is_some()
                            || func.uses_odbc_syntax
                            || !matches!(func.parameters, FunctionArguments::None)
                        {
                            return None;
                        }
                        let FunctionArguments::List(list) = &func.args else {
                            return None;
                        };
                        Some(("string_agg", list))
                    });
                    if let Some((name, list)) = header {
                        let mut acc = func
                            .filter
                            .as_deref()
                            .map_or(RefScope::Constant, |f| self.classify_expr(f, false));
                        for arg in &list.args {
                            match arg {
                                FunctionArg::Unnamed(FunctionArgExpr::Wildcard)
                                    if name == "count" => {}
                                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                                    acc = acc.merge(self.classify_expr(e, false));
                                }
                                _ => return RefScope::Invalid,
                            }
                        }
                        for clause in &list.clauses {
                            let FunctionArgumentClause::OrderBy(obs) = clause else {
                                return RefScope::Invalid;
                            };
                            for ob in obs {
                                if ob.with_fill.is_some() {
                                    return RefScope::Invalid;
                                }
                                acc = acc.merge(self.classify_expr(&ob.expr, false));
                            }
                        }
                        return acc;
                    }
                }
                RefScope::Invalid
            }
            _ => RefScope::Invalid,
        }
    }

    fn is_inner_or_constant(&self, expr: &Expr) -> bool {
        matches!(
            self.classify(expr),
            RefScope::InnerOnly | RefScope::Constant
        )
    }

    /// Splits an equality `lhs = rhs` into `(inner_expr, outer_expr)` when one
    /// side is strictly inner-only and the other strictly outer-only.
    fn split_equi_correlation(&self, expr: &Expr) -> Option<(Expr, Expr)> {
        let Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } = unwrap_nested(expr)
        else {
            return None;
        };
        match (self.classify(left), self.classify(right)) {
            (RefScope::InnerOnly, RefScope::OuterOnly) => {
                Some(((**left).clone(), (**right).clone()))
            }
            (RefScope::OuterOnly, RefScope::InnerOnly) => {
                Some(((**right).clone(), (**left).clone()))
            }
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Matching eligible subqueries
// ---------------------------------------------------------------------------

/// Which joins the inner `FROM` of a subquery may use.
#[derive(Clone, Copy, PartialEq, Eq)]
enum InnerJoins {
    /// `INNER JOIN ... ON` only. The `EXISTS` rewrite joins the outer rows in
    /// front of the inner relations, which is only neutral when every join
    /// after it is an inner join.
    InnerOnly,
    /// Inner and outer joins with `ON`. The scalar aggregate rewrite keeps the
    /// inner `FROM` whole inside its own CTE.
    AnyWithOn,
}

/// An inner subquery that passed the structural gates shared by both
/// rewrites: a single `SELECT` over plain tables, without `WITH`, `DISTINCT`,
/// `GROUP BY`, `HAVING`, `ORDER BY`, `LIMIT`, `OFFSET` or `FETCH`, whose
/// aliases are disjoint from the outer ones and whose join conditions read
/// inner columns only.
struct ValidatedInner<'a> {
    select: &'a Select,
    from: &'a TableWithJoins,
    inner_scopes: Vec<FromScope>,
    scopes: SubqueryScopes<'a>,
}

fn validate_inner_query<'a>(
    inner_query: &'a Query,
    outer_keys: &'a HashSet<String>,
    known_cols: &KnownColumns,
    allowed_joins: InnerJoins,
) -> Option<ValidatedInner<'a>> {
    if !is_allowed_inner_query(inner_query) {
        return None;
    }
    let SetExpr::Select(select) = inner_query.body.as_ref() else {
        return None;
    };
    if !is_allowed_inner_select(select) {
        return None;
    }
    match &select.group_by {
        GroupByExpr::Expressions(exprs, modifiers) if exprs.is_empty() && modifiers.is_empty() => {}
        _ => return None,
    }
    let [from] = select.from.as_slice() else {
        return None;
    };
    // Every inner FROM factor must be a plain table (no subquery or LATERAL).
    if !matches!(from.relation, TableFactor::Table { .. }) {
        return None;
    }
    for join in &from.joins {
        if join.global || !matches!(join.relation, TableFactor::Table { .. }) {
            return None;
        }
        if allowed_joins == InnerJoins::InnerOnly
            && !matches!(
                join.join_operator,
                JoinOperator::Inner(JoinConstraint::On(_))
            )
        {
            return None;
        }
    }

    let inner_scopes = collect_from_scopes(&select.from, known_cols)?;
    // An inner alias that shadows an outer one would make the lifted outer
    // references read the inner relation.
    if inner_scopes
        .iter()
        .any(|scope| outer_keys.contains(&scope.exposed_key))
    {
        return None;
    }
    let inner_single_cols = match inner_scopes.as_slice() {
        [only] => only
            .columns
            .as_ref()
            .filter(|cols| !has_duplicate_column_keys(cols))
            .map(|cols| cols.iter().map(|c| pg_key(&c.ident)).collect()),
        _ => None,
    };
    let scopes = SubqueryScopes {
        inner_keys: scope_keys(&inner_scopes),
        inner_single_cols,
        outer_keys,
    };

    // A join condition that reads an outer column is a correlation this pass
    // does not move.
    for join in &from.joins {
        let (JoinOperator::Inner(JoinConstraint::On(on))
        | JoinOperator::LeftOuter(JoinConstraint::On(on))
        | JoinOperator::RightOuter(JoinConstraint::On(on))
        | JoinOperator::FullOuter(JoinConstraint::On(on))) = &join.join_operator
        else {
            return None;
        };
        if !scopes.is_inner_or_constant(on) {
            return None;
        }
    }

    Some(ValidatedInner {
        select,
        from,
        inner_scopes,
        scopes,
    })
}

/// A correlated scalar aggregate subquery that can be pre-aggregated per
/// correlation key.
struct MatchedScalarAgg {
    kind: ScalarAggKind,
    /// The aggregate call, reading inner columns only.
    aggregate: Expr,
    inner_from: TableWithJoins,
    inner_only_preds: Vec<Expr>,
    /// `(inner_key_expr, outer_key_expr)` of each correlating equality.
    equi_pairs: Vec<(Expr, Expr)>,
}

/// Non-colliding column identifiers for one scalar-aggregate helper CTE.
struct ScalarAggNames {
    cte: Ident,
    key_cols: Vec<Ident>,
    val_col: Ident,
}

impl ScalarAggNames {
    fn allocate(names: &mut NameGen, key_count: usize) -> Self {
        let cte = names.fresh_cte("sc");
        let mut local = HashSet::new();
        let key_cols = (0..key_count)
            .map(|i| names.fresh_local(&format!("k{i}"), &mut local))
            .collect();
        let val_col = names.fresh_local("val", &mut local);
        Self {
            cte,
            key_cols,
            val_col,
        }
    }
}

fn match_scalar_agg(
    subquery: &Query,
    outer_scopes: &[FromScope],
    outer_keys: &HashSet<String>,
    known_cols: &KnownColumns,
) -> Option<MatchedScalarAgg> {
    let inner = validate_inner_query(subquery, outer_keys, known_cols, InnerJoins::AnyWithOn)?;
    let [item] = inner.select.projection.as_slice() else {
        return None;
    };
    let aggregate = unwrap_nested(select_item_expr(item)?);
    let Expr::Function(func) = aggregate else {
        return None;
    };
    let kind = classify_scalar_agg(func, &inner.inner_scopes, known_cols)?;

    // The subquery evaluated the aggregate argument, and its inner-only
    // filters, on the inner rows matching one outer row. The CTE evaluates
    // them on every inner row, so only total allowlisted expressions may move.
    if !is_total_scalar_agg(func) {
        return None;
    }
    // An aggregate that reads an outer column cannot be computed per key.
    if !matches!(
        inner.scopes.classify_scalar_agg(aggregate),
        RefScope::InnerOnly | RefScope::Constant
    ) {
        return None;
    }

    let mut inner_only_preds = Vec::new();
    let mut equi_pairs = Vec::new();
    for conjunct in conjuncts(inner.select.selection.as_ref()?) {
        match inner.scopes.classify(conjunct) {
            RefScope::InnerOnly | RefScope::Constant => {
                if !is_total_inner_expr(conjunct) {
                    return None;
                }
                inner_only_preds.push(conjunct.clone());
            }
            // The only correlation a per-key aggregate can express is key
            // equality: a range such as `n.ts > o.ts` selects a different set
            // of inner rows for each outer row.
            RefScope::Mixed => {
                let (inner_key, outer_key) = inner.scopes.split_equi_correlation(conjunct)?;
                if !is_total_inner_expr(&inner_key) || !is_total_inner_expr(&outer_key) {
                    return None;
                }
                // `GROUP BY inner_key` + `LEFT JOIN ON inner_key = outer_key`
                // is exact only when both sides share the same hash-safe type
                // (`text`, exact `integer`, or `boolean`), rejecting cross-type
                // comparisons such as `numeric = float8` that can match
                // multiple inner groups to one outer row.
                let inner_ty = infer_expr_type(&inner_key, &inner.inner_scopes, known_cols);
                let outer_ty = infer_expr_type(&outer_key, outer_scopes, known_cols);
                if !inner_ty.is_safe_key() || inner_ty != outer_ty {
                    return None;
                }
                equi_pairs.push((inner_key, outer_key));
            }
            // An outer-only predicate (`o.active`) empties the subquery for
            // some outer rows without filtering any inner row, which turns
            // `count(*)` into `0` for them; the join cannot express that.
            RefScope::OuterOnly | RefScope::Invalid => return None,
        }
    }
    if equi_pairs.is_empty() {
        return None;
    }

    Some(MatchedScalarAgg {
        kind,
        aggregate: aggregate.clone(),
        inner_from: inner.from.clone(),
        inner_only_preds,
        equi_pairs,
    })
}

/// A correlated `EXISTS` / `NOT EXISTS` subquery that can become a semi-join.
struct MatchedExists {
    inner_from: TableWithJoins,
    /// Conjuncts over inner columns only: the `WHERE` of the semi-join.
    inner_only_preds: Vec<Expr>,
    /// Conjuncts that read an outer column (the correlating equalities, plus
    /// any range or outer-only condition): the `ON` (or `WHERE` when multi-table)
    /// of the semi-join.
    join_conds: Vec<Expr>,
    /// The single inner alias and its known columns, when unqualified inner
    /// column names may appear and must be qualified once they are moved.
    inner_single_qual: Option<(Ident, HashSet<String>)>,
}

/// Strict allowlist for the dropped `SELECT` list inside `EXISTS (SELECT ...)`.
///
/// Permits only plain wildcards (`*`, `inner.*`), scalar literals (`1`, `true`,
/// `'x'`, `NULL`), and plain inner column references (`n.id`, known `id`).
/// Refuses every function call (eliminating all aggregates, SRFs such as
/// `jsonb_path_query`, and volatile functions) and every expression that could
/// change row multiplicity or raise an error.
fn is_allowed_exists_projection_item(
    item: &SelectItem,
    scopes: &SubqueryScopes<'_>,
    inner_scopes: &[FromScope],
) -> bool {
    match item {
        SelectItem::Wildcard(opts) => is_plain_wildcard(opts),
        SelectItem::QualifiedWildcard(name, opts) => {
            is_plain_wildcard(opts)
                && single_part_ident(name).is_some_and(|id| scopes.inner_keys.contains(&pg_key(id)))
        }
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
            match unwrap_nested(expr) {
                Expr::Value(val) => is_allowed_value_literal(val),
                Expr::Identifier(id) if !is_bare_sql_value_keyword(id) => {
                    scopes.is_inner_or_constant(expr)
                }
                Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
                    let [qualifier, column] = parts.as_slice() else {
                        return false;
                    };
                    let qual_key = pg_key(qualifier);
                    let col_key = pg_key(column);
                    inner_scopes
                        .iter()
                        .find(|scope| scope.exposed_key == qual_key)
                        .and_then(|scope| scope.columns.as_deref())
                        .is_some_and(|cols| {
                            cols.iter().filter(|c| pg_key(&c.ident) == col_key).count() == 1
                        })
                }
                _ => false,
            }
        }
    }
}

fn match_exists(
    subquery: &Query,
    outer_keys: &HashSet<String>,
    known_cols: &KnownColumns,
) -> Option<MatchedExists> {
    let inner = validate_inner_query(subquery, outer_keys, known_cols, InnerJoins::InnerOnly)?;

    // The inner select list is dropped, so only side-effect-free literals,
    // plain inner columns, and plain wildcards are permitted.
    if !inner
        .select
        .projection
        .iter()
        .all(|item| is_allowed_exists_projection_item(item, &inner.scopes, &inner.inner_scopes))
    {
        return None;
    }

    let mut inner_only_preds = Vec::new();
    let mut join_conds = Vec::new();
    let mut has_equi_key = false;
    for conjunct in conjuncts(inner.select.selection.as_ref()?) {
        match inner.scopes.classify(conjunct) {
            RefScope::InnerOnly | RefScope::Constant => inner_only_preds.push(conjunct.clone()),
            RefScope::OuterOnly => join_conds.push(conjunct.clone()),
            RefScope::Mixed => {
                has_equi_key |= inner.scopes.split_equi_correlation(conjunct).is_some();
                join_conds.push(conjunct.clone());
            }
            RefScope::Invalid => return None,
        }
    }
    // Without an equality the semi-join would be a nested loop over the cross
    // product, which is no better than the `SubPlan`.
    if !has_equi_key {
        return None;
    }

    let inner_single_qual = inner
        .scopes
        .inner_single_cols
        .map(|cols| (inner.inner_scopes[0].exposed_ident.clone(), cols));

    Some(MatchedExists {
        inner_from: inner.from.clone(),
        inner_only_preds,
        join_conds,
        inner_single_qual,
    })
}

/// Walks an expression along the positions that are evaluated for **every**
/// row: never into a `CASE` branch result or a later `WHEN`, the right-hand
/// side of `AND`/`OR`, or a later argument of `COALESCE`/`NULLIF`.
///
/// A rewritten subquery is evaluated for every outer row by its join. At a
/// position the original query could skip, that could raise an error (from a
/// cast in the subquery's `WHERE`, say) for a row the query was written to
/// guard.
///
/// `f` is called on each visited node; returning `true` means it replaced the
/// node, and the walk does not descend into the replacement.
fn visit_unconditional_mut<F>(expr: &mut Expr, f: &mut F)
where
    F: FnMut(&mut Expr) -> bool,
{
    if f(expr) {
        return;
    }
    match expr {
        Expr::Nested(inner)
        | Expr::UnaryOp { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::IsTrue(inner)
        | Expr::IsNotTrue(inner)
        | Expr::IsFalse(inner)
        | Expr::IsNotFalse(inner) => {
            visit_unconditional_mut(inner, f);
        }
        Expr::BinaryOp { left, op, right } => {
            visit_unconditional_mut(left, f);
            // `AND` and `OR` can short-circuit the right-hand side.
            if !matches!(op, BinaryOperator::And | BinaryOperator::Or) {
                visit_unconditional_mut(right, f);
            }
        }
        Expr::Case {
            operand,
            conditions,
            ..
        } => {
            if let Some(operand) = operand {
                visit_unconditional_mut(operand, f);
            }
            // Only the first WHEN condition is evaluated for every row.
            if let Some(first_condition) = conditions.first_mut() {
                visit_unconditional_mut(first_condition, f);
            }
        }
        Expr::Function(func) => {
            let is_short_circuit = unqualified_function_name(&func.name)
                .is_some_and(|name| matches!(name.as_str(), "coalesce" | "nullif"));
            if let FunctionArguments::List(list) = &mut func.args {
                let evaluated = if is_short_circuit { 1 } else { list.args.len() };
                for arg in list.args.iter_mut().take(evaluated) {
                    if let Some(arg) = function_arg_expr_mut(arg) {
                        visit_unconditional_mut(arg, f);
                    }
                }
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Scalar aggregates
// ---------------------------------------------------------------------------

/// The pre-aggregated inner relation of a scalar aggregate subquery:
///
/// ```sql
/// SELECT <inner_k0> AS "__sof_k0", ..., <aggregate> AS "__sof_val"
/// FROM <inner from>
/// WHERE <inner-only predicates> AND <inner_k0> IS NOT NULL ...
/// GROUP BY 1, ...
/// ```
///
/// The `IS NOT NULL` guards drop inner rows that no outer row can match
/// (`NULL = x` is never true) before they are grouped.
fn scalar_agg_cte(names: &ScalarAggNames, matched: &MatchedScalarAgg) -> Cte {
    let key_count = matched.equi_pairs.len();
    let mut projection = Vec::with_capacity(key_count + 1);
    let mut group_by = Vec::with_capacity(key_count);
    let mut filters = matched.inner_only_preds.clone();

    for (index, (inner_key, _)) in matched.equi_pairs.iter().enumerate() {
        projection.push(SelectItem::ExprWithAlias {
            expr: inner_key.clone(),
            alias: names.key_cols[index].clone(),
        });
        group_by.push(Expr::Value(Value::Number((index + 1).to_string(), false)));
        filters.push(is_not_null(inner_key.clone()));
    }
    projection.push(SelectItem::ExprWithAlias {
        expr: matched.aggregate.clone(),
        alias: names.val_col.clone(),
    });

    build_cte(
        names.cte.clone(),
        plain_select(
            projection,
            vec![matched.inner_from.clone()],
            and_all(filters),
            group_by,
        ),
        None,
    )
}

/// `LEFT JOIN <cte> ON <cte>."__sof_k0" = <outer_keys[0]> AND ...`.
///
/// The CTE is unique on its key columns, so this join never multiplies the
/// rows on its left.
fn scalar_agg_join(names: &ScalarAggNames, outer_keys: impl IntoIterator<Item = Expr>) -> Join {
    let on = outer_keys
        .into_iter()
        .enumerate()
        .map(|(index, outer_key)| equals(column_ref(&names.cte, &names.key_cols[index]), outer_key))
        .collect();
    join_on(
        table_ref(names.cte.clone(), None),
        JoinOperator::LeftOuter,
        and_all(on).expect("a matched scalar aggregate has at least one correlation key"),
    )
}

/// The expression that stands in for the subquery: the joined value, read as
/// `0` for `count` when no group matched.
fn scalar_agg_value(names: &ScalarAggNames, kind: ScalarAggKind) -> Expr {
    let value = column_ref(&names.cte, &names.val_col);
    match kind {
        ScalarAggKind::Count => {
            let zero = Expr::Cast {
                kind: CastKind::Cast,
                expr: Box::new(Expr::Value(Value::Number("0".to_string(), false))),
                data_type: DataType::BigInt(None),
                format: None,
            };
            call("coalesce", vec![value, zero], None)
        }
        ScalarAggKind::NullOnEmpty => value,
    }
}

/// Decorrelates scalar aggregate subqueries in an ungrouped `SELECT` by
/// appending one `LEFT JOIN "__sof_dc_scN"` per subquery to its `FROM`.
///
/// Validates the outer projection and `ORDER BY` against the strict expression
/// allowlist before committing any rewrite.
fn rewrite_ungrouped_scalar_aggs(q: &mut Query, known_cols: &KnownColumns, out: &mut CteList) {
    let SetExpr::Select(select) = q.body.as_ref() else {
        return;
    };
    // One join tree (no comma-separated FROM), so the appended joins can read
    // every outer alias in `ON`; no `DISTINCT ON`; and no bare `*`, which would
    // start returning the helper CTE's columns.
    if !matches!(select.distinct, None | Some(Distinct::Distinct))
        || select.from.len() != 1
        || select.projection.iter().any(|item| match item {
            SelectItem::Wildcard(_) => true,
            SelectItem::QualifiedWildcard(_, opts) => !is_plain_wildcard(opts),
            SelectItem::UnnamedExpr(_) | SelectItem::ExprWithAlias { .. } => false,
        })
    {
        return;
    }
    let Some(outer_scopes) = collect_from_scopes(&select.from, known_cols) else {
        return;
    };
    let outer_keys = scope_keys(&outer_scopes);

    // `SELECT DISTINCT` picks one representative among equal values (`5.0` vs
    // `5.00`, `-0.0` vs `0.0`); require every projected column to have a
    // proven hash-safe type before reordering outer rows through a join.
    if matches!(select.distinct, Some(Distinct::Distinct))
        && !projection_types_are_safe_keys(&select.projection, &outer_scopes, known_cols)
    {
        return;
    }

    let has_wildcards = select.projection.iter().any(|item| {
        matches!(
            item,
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
        )
    });

    // Validate `ORDER BY` against the strict allowlist before mutating.
    if let Some(order_by) = &q.order_by {
        let mut output_idents = Vec::with_capacity(select.projection.len());
        for item in &select.projection {
            match item {
                SelectItem::QualifiedWildcard(..) => {
                    let Some(expanded) = wildcard_columns(item, Some(&outer_scopes)) else {
                        return;
                    };
                    output_idents.extend(expanded.into_iter().map(|(_, col)| col.ident.clone()));
                }
                SelectItem::Wildcard(_) => return,
                SelectItem::UnnamedExpr(_) | SelectItem::ExprWithAlias { .. } => {
                    let Some(ident) = derived_output_ident(item) else {
                        return;
                    };
                    output_idents.push(ident);
                }
            }
        }
        let output_names = count_output_names(&output_idents);
        if !validate_ungrouped_order_by(
            order_by,
            output_idents.len(),
            has_wildcards,
            &output_names,
            &outer_scopes,
            &outer_keys,
            known_cols,
        ) {
            return;
        }
    }

    let mut names = out.names.clone();
    let mut new_projection = select.projection.clone();
    let mut new_ctes = Vec::new();
    let mut joins = Vec::new();
    let mut any_changed = false;

    for item in &mut new_projection {
        // Compute PostgreSQL's derived column name BEFORE rewriting any
        // subquery in an unaliased item so we can preserve it with an explicit
        // alias. If an unaliased item's derived name is unknown, leave it alone.
        let unnamed_alias = match item {
            SelectItem::UnnamedExpr(_) => match derived_output_ident(item) {
                Some(ident) => Some(ident),
                None => continue,
            },
            SelectItem::ExprWithAlias { .. } => None,
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => continue,
        };
        let Some(expr) = select_item_expr_mut(item) else {
            continue;
        };
        let mut item_changed = false;
        visit_unconditional_mut(expr, &mut |node| {
            let Expr::Subquery(subquery) = node else {
                return false;
            };
            let Some(matched) = match_scalar_agg(subquery, &outer_scopes, &outer_keys, known_cols)
            else {
                return false;
            };
            let agg_names = ScalarAggNames::allocate(&mut names, matched.equi_pairs.len());
            new_ctes.push(scalar_agg_cte(&agg_names, &matched));
            joins.push(scalar_agg_join(
                &agg_names,
                matched.equi_pairs.iter().map(|(_, outer)| outer.clone()),
            ));
            *node = scalar_agg_value(&agg_names, matched.kind);
            item_changed = true;
            true
        });
        if item_changed {
            any_changed = true;
            if let Some(alias) = unnamed_alias
                && let SelectItem::UnnamedExpr(expr) = item
            {
                let moved = std::mem::replace(expr, Expr::Value(Value::Null));
                *item = SelectItem::ExprWithAlias { expr: moved, alias };
            }
        }
    }

    if !any_changed {
        return;
    }

    // Every non-wildcard projection expression (outside any untouched nested
    // subquery) must satisfy the strict outer scalar expression allowlist.
    let policy = OuterExprPolicy {
        allow_aggregates: false,
        allow_opaque_subqueries: true,
    };
    if !new_projection
        .iter()
        .filter_map(select_item_expr)
        .all(|expr| is_strict_outer_expr(expr, &outer_scopes, &outer_keys, known_cols, policy))
    {
        return;
    }

    let SetExpr::Select(select) = q.body.as_mut() else {
        unreachable!("checked above");
    };
    out.names = names;
    out.ctes.extend(new_ctes);
    out.changed = true;
    select.projection = new_projection;
    select.from[0].joins.extend(joins);
}

/// Decorrelates scalar aggregate subqueries in a grouped `SELECT` whose
/// correlation keys depend only on the `GROUP BY` keys: the outer `GROUP BY`
/// runs once in `"__sof_dc_gN"`, and each `"__sof_dc_scM"` is joined to its one
/// row per group.
fn rewrite_grouped_scalar_aggs(q: &mut Query, known_cols: &KnownColumns, out: &mut CteList) {
    if let Some(plan) = plan_grouped_scalar_aggs(q, known_cols, out.names.clone()) {
        plan.apply(q, out);
    }
}

fn plan_grouped_scalar_aggs(
    q: &Query,
    known_cols: &KnownColumns,
    mut names: NameGen,
) -> Option<SelectRewrite> {
    let SetExpr::Select(select) = q.body.as_ref() else {
        return None;
    };
    if select.distinct.is_some()
        || select
            .projection
            .iter()
            .any(|item| select_item_expr(item).is_none())
    {
        return None;
    }
    let GroupByExpr::Expressions(group_exprs, modifiers) = &select.group_by else {
        return None;
    };
    if group_exprs.is_empty() || !modifiers.is_empty() {
        return None;
    }
    let outer_scopes = collect_from_scopes(&select.from, known_cols)?;
    let outer_keys = scope_keys(&outer_scopes);

    let grouped_policy = OuterExprPolicy {
        allow_aggregates: true,
        allow_opaque_subqueries: false,
    };
    // `HAVING` moves into the grouped CTE as written; it must satisfy the
    // strict grouped allowlist (no subqueries, windows, volatile/SRFs, bare
    // SQL value keywords, or order-sensitive aggregates).
    if let Some(having) = &select.having
        && !is_strict_outer_expr(
            having,
            &outer_scopes,
            &outer_keys,
            known_cols,
            grouped_policy,
        )
    {
        return None;
    }

    // Derive exact PostgreSQL output column names BEFORE rewriting subqueries.
    let orig_names: Vec<Ident> = select
        .projection
        .iter()
        .map(derived_output_ident)
        .collect::<Option<Vec<_>>>()?;

    let group_keys =
        resolve_group_keys(group_exprs, &select.projection, &outer_scopes, &outer_keys)?;
    // Grouping keys over `numeric` (`5.0` vs `5.00`) or `float8` (`-0.0` vs
    // `0.0`) can pick a different representative value if the planner switches
    // aggregate strategy inside the grouped CTE.
    if !group_keys
        .iter()
        .all(|key| infer_expr_type(key, &outer_scopes, known_cols).is_safe_key())
    {
        return None;
    }
    let group_key_set: HashSet<String> = group_keys.iter().map(canonical_expr_key).collect();

    let grouped_cte = names.fresh_cte("g");
    let mut alias_used = HashSet::new();
    let grouped_alias = names.fresh_local("g", &mut alias_used);

    // Step 1: on a copy of the projection, replace each eligible subquery with
    // the value column of its (not yet built) helper CTE.
    let mut matches: Vec<(ScalarAggNames, MatchedScalarAgg)> = Vec::new();
    let mut helper_keys: HashSet<String> = HashSet::new();
    let mut items: Vec<(Expr, bool)> = Vec::with_capacity(select.projection.len());
    for item in &select.projection {
        let mut expr = select_item_expr(item)?.clone();
        let mut has_match = false;
        visit_unconditional_mut(&mut expr, &mut |node| {
            let Expr::Subquery(subquery) = node else {
                return false;
            };
            let Some(matched) = match_scalar_agg(subquery, &outer_scopes, &outer_keys, known_cols)
            else {
                return false;
            };
            // The subquery must be one value per group, which holds when its
            // outer keys are built from the grouping keys alone.
            if !matched
                .equi_pairs
                .iter()
                .all(|(_, outer_key)| is_group_invariant(outer_key, &group_key_set))
            {
                return false;
            }
            let agg_names = ScalarAggNames::allocate(&mut names, matched.equi_pairs.len());
            helper_keys.insert(pg_key(&agg_names.cte));
            *node = scalar_agg_value(&agg_names, matched.kind);
            matches.push((agg_names, matched));
            has_match = true;
            true
        });
        items.push((expr, has_match));
    }
    if matches.is_empty() {
        return None;
    }

    // Step 2: split every output expression between the grouped CTE, which
    // computes whatever reads outer columns or aggregates, and the final
    // SELECT, which combines those results with the joined values.
    let output_names = count_output_names(&orig_names);
    let mut grouped = GroupedLift {
        alias: &grouped_alias,
        names: &names,
        outer_scopes: &outer_scopes,
        outer_keys: &outer_keys,
        known_cols,
        helper_keys: &helper_keys,
        group_keys: &group_key_set,
        projection: Vec::new(),
        local_cols: HashSet::new(),
        next_column: 0,
    };
    let mut projection = Vec::with_capacity(items.len());
    for (alias, (mut expr, has_match)) in orig_names.into_iter().zip(items) {
        if has_match {
            if !grouped.lift_outer_parts(&mut expr, false) {
                return None;
            }
        } else {
            if !is_strict_outer_expr(
                &expr,
                &outer_scopes,
                &outer_keys,
                known_cols,
                grouped_policy,
            ) {
                return None;
            }
            expr = grouped.project(expr);
        }
        projection.push(SelectItem::ExprWithAlias { expr, alias });
    }
    let order_by = match &q.order_by {
        Some(order_by) => Some(rebind_order_by(
            order_by,
            projection.len(),
            false,
            &output_names,
            &outer_scopes,
            &outer_keys,
            |expr| grouped.lift_outer_parts(expr, false),
        )?),
        None => None,
    };

    // Step 3: expose each distinct outer correlation key from the grouped CTE
    // and join the pre-aggregated inner relations on them.
    let mut key_columns: HashMap<String, Ident> = HashMap::new();
    let mut scalar_ctes = Vec::with_capacity(matches.len());
    let mut joins = Vec::with_capacity(matches.len());
    for (agg_names, matched) in matches {
        let mut outer_sides = Vec::with_capacity(matched.equi_pairs.len());
        for (_, outer_key) in &matched.equi_pairs {
            let next = key_columns.len();
            let column = key_columns
                .entry(canonical_expr_key(outer_key))
                .or_insert_with(|| {
                    let column = names.fresh_local(&format!("gk{next}"), &mut grouped.local_cols);
                    grouped.projection.push(SelectItem::ExprWithAlias {
                        expr: outer_key.clone(),
                        alias: column.clone(),
                    });
                    column
                });
            outer_sides.push(column_ref(&grouped_alias, column));
        }
        joins.push(scalar_agg_join(&agg_names, outer_sides));
        scalar_ctes.push(scalar_agg_cte(&agg_names, &matched));
    }

    let mut grouped_select = plain_select(
        grouped.projection,
        select.from.clone(),
        select.selection.clone(),
        group_keys,
    );
    grouped_select.having = select.having.clone();

    let mut helper_ctes = vec![build_cte(grouped_cte.clone(), grouped_select, None)];
    helper_ctes.extend(scalar_ctes);
    Some(SelectRewrite {
        helper_ctes,
        projection,
        from: TableWithJoins {
            relation: table_ref(grouped_cte, Some(grouped_alias)),
            joins,
        },
        order_by,
        names,
    })
}

/// Whether `expr` is a plain qualified outer column reference (`alias.col`)
/// against `outer_keys`.
fn is_plain_qualified_outer_col(expr: &Expr, outer_keys: &HashSet<String>) -> bool {
    matches!(
        expr,
        Expr::CompoundIdentifier(parts)
            if parts.len() == 2 && outer_keys.contains(&pg_key(&parts[0]))
    )
}

/// Looks up an unqualified column `name` across `scopes`.
///
/// Returns:
/// - `Some(Some(ty))` when every scope's columns are known and `name`
///   unambiguously matches a single input column of type `ty`,
/// - `Some(None)` when every scope's columns are known and no input column
///   matches `name`,
/// - `None` when `name` is a bare SQL value keyword or table alias, any scope
///   has unknown columns, or multiple input columns share `name`.
fn lookup_bare_input_col(
    name: &Ident,
    scopes: &[FromScope],
    scope_keys: &HashSet<String>,
) -> Option<Option<PgKeyType>> {
    if is_bare_sql_value_keyword(name) || scope_keys.contains(&pg_key(name)) {
        return None;
    }
    if !scopes.iter().all(|s| s.columns.is_some()) {
        return None;
    }
    let target = pg_key(name);
    let mut matches = scopes
        .iter()
        .filter_map(|s| s.columns.as_deref())
        .flatten()
        .filter(|c| pg_key(&c.ident) == target);
    match (matches.next(), matches.next()) {
        (None, _) => Some(None),
        (Some(only), None) => Some(Some(only.ty)),
        (Some(_), Some(_)) => None,
    }
}

/// Whether `name` unambiguously matches a single input column across
/// `outer_scopes` (requiring every outer scope's columns to be known).
fn is_unambiguous_input_col(
    name: &Ident,
    outer_scopes: &[FromScope],
    outer_keys: &HashSet<String>,
) -> bool {
    matches!(
        lookup_bare_input_col(name, outer_scopes, outer_keys),
        Some(Some(_))
    )
}

/// Whether `expr` is a plain (non-parenthesized, non-literal) outer column
/// reference: either `alias.col` or an unambiguous bare input column `col`.
fn is_plain_outer_column_ref(
    expr: &Expr,
    outer_scopes: &[FromScope],
    outer_keys: &HashSet<String>,
) -> bool {
    match expr {
        Expr::CompoundIdentifier(_) => is_plain_qualified_outer_col(expr, outer_keys),
        Expr::Identifier(name) => is_unambiguous_input_col(name, outer_scopes, outer_keys),
        _ => false,
    }
}

/// How PostgreSQL resolves an unqualified `GROUP BY name` reference.
enum ResolvedGroupName<'a> {
    /// Unambiguous input column from `FROM` scopes, carrying its proven type.
    InputColumn(PgKeyType),
    /// Unique output column expression (only when no input column matches).
    OutputExpr(&'a Expr),
}

/// Resolves a bare `GROUP BY name` with PostgreSQL precedence: input columns
/// take precedence over output aliases. Refuses whenever any scope's columns
/// are unknown, multiple input columns match, `name` is a bare SQL value
/// keyword or table alias, or output names are wildcards/ambiguous/unresolvable.
///
/// Shared between [`consumer_group_key_is_safe_type`] and [`resolve_group_keys`]
/// so outer grouped queries and downstream CTE consumers never drift on
/// same-named output aliases shadowing unsafe input columns.
fn resolve_bare_group_name<'a>(
    name: &Ident,
    projection: &'a [SelectItem],
    scopes: &[FromScope],
    scope_keys: &HashSet<String>,
) -> Option<ResolvedGroupName<'a>> {
    if let Some(ty) = lookup_bare_input_col(name, scopes, scope_keys)? {
        return Some(ResolvedGroupName::InputColumn(ty));
    }

    // No input column matches `name`: fall back to a unique output column name.
    let target = pg_key(name);
    let mut matched_output: Option<&'a Expr> = None;
    for item in projection {
        let (SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. }) = item else {
            return None;
        };
        let out_ident = derived_output_ident(item)?;
        if pg_key(&out_ident) == target {
            if matched_output.is_some() {
                return None;
            }
            matched_output = Some(expr);
        }
    }
    matched_output.map(ResolvedGroupName::OutputExpr)
}

/// Strict allowlist for `GROUP BY` keys.
///
/// Permits only:
/// - plain qualified outer columns (`e.class_code`),
/// - unambiguous bare input columns (`class_code`),
/// - bare unparenthesized unique output aliases whose projection expression is
///   itself a plain outer column reference (`SELECT e.id AS lbl ... GROUP BY lbl`),
/// - and a 1-based ordinal pointing to a plain qualified outer column.
///
/// Refuses literals (which PostgreSQL would re-interpret as ordinals or reject
/// in the grouped CTE), parenthesized aliases (`GROUP BY (k)`), expressions,
/// `ROLLUP`/`CUBE`/`GROUPING SETS`, and bare SQL value keywords.
fn resolve_group_keys(
    group_exprs: &[Expr],
    projection: &[SelectItem],
    outer_scopes: &[FromScope],
    outer_keys: &HashSet<String>,
) -> Option<Vec<Expr>> {
    group_exprs
        .iter()
        .map(|group_expr| match group_expr {
            Expr::CompoundIdentifier(_) if is_plain_qualified_outer_col(group_expr, outer_keys) => {
                Some(group_expr.clone())
            }
            Expr::Identifier(name) => {
                match resolve_bare_group_name(name, projection, outer_scopes, outer_keys)? {
                    ResolvedGroupName::InputColumn(_) => Some(group_expr.clone()),
                    ResolvedGroupName::OutputExpr(expr)
                        if is_plain_outer_column_ref(expr, outer_scopes, outer_keys) =>
                    {
                        Some(expr.clone())
                    }
                    ResolvedGroupName::OutputExpr(_) => None,
                }
            }
            _ => {
                let ordinal = parse_positive_ordinal(group_expr)?;
                let target = select_item_expr(projection.get(ordinal - 1)?)?;
                is_plain_qualified_outer_col(target, outer_keys).then(|| target.clone())
            }
        })
        .collect()
}

fn canonical_expr_key(expr: &Expr) -> String {
    unwrap_nested(expr).to_string()
}

/// True when `expr` is built only from `GROUP BY` key expressions, allowlisted
/// literals, operators and pure scalar functions, so it has one value per
/// group.
fn is_group_invariant(expr: &Expr, group_keys: &HashSet<String>) -> bool {
    let expr = unwrap_nested(expr);
    if group_keys.contains(&canonical_expr_key(expr)) {
        return true;
    }
    match expr {
        Expr::Value(val) => is_allowed_value_literal(val),
        Expr::TypedString { .. } => true,
        Expr::Interval(iv) => is_allowed_interval(iv),
        Expr::UnaryOp { op, expr: inner } => {
            is_allowed_unary_op(op) && is_group_invariant(inner, group_keys)
        }
        Expr::Cast {
            kind: CastKind::Cast | CastKind::DoubleColon,
            expr: inner,
            format: None,
            ..
        }
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::IsTrue(inner)
        | Expr::IsNotTrue(inner)
        | Expr::IsFalse(inner)
        | Expr::IsNotFalse(inner) => is_group_invariant(inner, group_keys),
        Expr::BinaryOp { left, op, right } => {
            is_allowed_binary_op(op)
                && is_group_invariant(left, group_keys)
                && is_group_invariant(right, group_keys)
        }
        Expr::Function(func) => {
            let Some(list) = is_allowed_scalar_function_header(func) else {
                return false;
            };
            list.args.iter().all(|arg| match arg {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => is_group_invariant(e, group_keys),
                _ => false,
            })
        }
        // A column that is not itself a grouping key, a subquery, or anything
        // this function does not model.
        _ => false,
    }
}

/// Moves the parts of a grouped `SELECT`'s output expressions that must be
/// computed by the `GROUP BY` into the grouped CTE's projection.
struct GroupedLift<'a> {
    /// Alias the final `SELECT` reads the grouped CTE under.
    alias: &'a Ident,
    names: &'a NameGen,
    outer_scopes: &'a [FromScope],
    outer_keys: &'a HashSet<String>,
    known_cols: &'a KnownColumns,
    /// Relation keys of the scalar aggregate CTEs, whose value columns stay in
    /// the final `SELECT`.
    helper_keys: &'a HashSet<String>,
    group_keys: &'a HashSet<String>,
    /// Projection of the grouped CTE, built up as expressions are lifted.
    projection: Vec<SelectItem>,
    local_cols: HashSet<String>,
    next_column: usize,
}

impl GroupedLift<'_> {
    /// Adds `expr` to the grouped CTE and returns the reference that reads it
    /// back in the final `SELECT`.
    fn project(&mut self, expr: Expr) -> Expr {
        let column = self
            .names
            .fresh_local(&format!("c{}", self.next_column), &mut self.local_cols);
        self.next_column += 1;
        self.projection.push(SelectItem::ExprWithAlias {
            expr,
            alias: column.clone(),
        });
        column_ref(self.alias, &column)
    }

    /// Whether `expr`, at a position the original query may skip, can still be
    /// computed for every group in the grouped CTE: a grouping key or a column
    /// built from one, or an allowlisted aggregate call. Reading those cannot
    /// raise an error the guard was written to prevent, and PostgreSQL
    /// evaluates aggregates in its `Agg` node before any `CASE` anyway.
    fn is_liftable_when_guarded(&self, expr: &Expr) -> bool {
        match unwrap_nested(expr) {
            Expr::Identifier(id) if !is_bare_sql_value_keyword(id) => {
                is_group_invariant(expr, self.group_keys)
            }
            Expr::CompoundIdentifier(parts) if parts.len() == 2 => {
                is_group_invariant(expr, self.group_keys)
            }
            Expr::Function(func) if is_allowed_aggregate_function_header(func).is_some() => true,
            other => self.group_keys.contains(&canonical_expr_key(other)),
        }
    }

    /// Rewrites `expr`, which may combine joined scalar aggregate values with
    /// outer grouping keys and aggregates, so that every outer part is read
    /// from the grouped CTE. Returns `false` when a part can live in neither
    /// place.
    ///
    /// When `guarded` is `true` (inside a `CASE` branch, later `WHEN`,
    /// `AND`/`OR` right-hand side, `COALESCE`/`NULLIF` fallback arg, etc.),
    /// compound non-aggregate expressions are NOT lifted whole into the grouped
    /// CTE so they remain guarded in the final `SELECT`; only atomic group-key
    /// references and aggregate calls (which PostgreSQL already evaluates in
    /// the `Agg` node before `CASE`) are lifted.
    fn lift_outer_parts(&mut self, expr: &mut Expr, guarded: bool) -> bool {
        // A joined value column already lives in the final SELECT.
        if let Expr::CompoundIdentifier(parts) = unwrap_nested(expr)
            && parts.len() == 2
            && self.helper_keys.contains(&pg_key(&parts[0]))
        {
            return true;
        }
        // A sub-expression free of joined values:
        if !expr_references_any_alias(expr, self.helper_keys) {
            let policy = OuterExprPolicy {
                allow_aggregates: true,
                allow_opaque_subqueries: false,
            };
            if !is_strict_outer_expr(
                expr,
                self.outer_scopes,
                self.outer_keys,
                self.known_cols,
                policy,
            ) {
                return false;
            }
            let has_agg = expr_has_allowed_aggregate(expr);
            if !expr_has_any_column_ref(expr) && !has_agg {
                // Pure constant: stays in place (stays guarded if guarded).
                return true;
            }
            if !guarded {
                // Unconditionally evaluated in the original query: lift whole.
                if !has_agg && !is_group_invariant(expr, self.group_keys) {
                    return false;
                }
                *expr = self.project(expr.clone());
                return true;
            }
            // Guarded position: descend through compound operators, casts and
            // functions so they stay guarded in the final SELECT.
            if self.is_liftable_when_guarded(expr) {
                *expr = self.project(expr.clone());
                return true;
            }
        }
        // Descend through strictly allowlisted per-row operators, tracking
        // short-circuit guards.
        match expr {
            Expr::Nested(inner) => self.lift_outer_parts(inner, guarded),
            Expr::UnaryOp { op, expr: inner } => {
                is_allowed_unary_op(op) && self.lift_outer_parts(inner, guarded)
            }
            Expr::Cast {
                kind: CastKind::Cast | CastKind::DoubleColon,
                expr: inner,
                format: None,
                ..
            } => self.lift_outer_parts(inner, guarded),
            Expr::IsNull(inner)
            | Expr::IsNotNull(inner)
            | Expr::IsTrue(inner)
            | Expr::IsNotTrue(inner)
            | Expr::IsFalse(inner)
            | Expr::IsNotFalse(inner) => self.lift_outer_parts(inner, guarded),
            Expr::BinaryOp { left, op, right } => {
                if !is_allowed_binary_op(op) {
                    return false;
                }
                let rhs_guarded = guarded || matches!(op, BinaryOperator::And | BinaryOperator::Or);
                self.lift_outer_parts(left, guarded) && self.lift_outer_parts(right, rhs_guarded)
            }
            Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => {
                self.lift_outer_parts(left, guarded) && self.lift_outer_parts(right, guarded)
            }
            Expr::InList { expr, list, .. } => {
                self.lift_outer_parts(expr, guarded)
                    && list.iter_mut().all(|e| self.lift_outer_parts(e, true))
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.lift_outer_parts(expr, guarded)
                    && self.lift_outer_parts(low, guarded)
                    && self.lift_outer_parts(high, true)
            }
            Expr::Like { expr, pattern, .. } | Expr::ILike { expr, pattern, .. } => {
                self.lift_outer_parts(expr, guarded) && self.lift_outer_parts(pattern, guarded)
            }
            Expr::Case {
                operand,
                conditions,
                results,
                else_result,
            } => {
                operand
                    .as_deref_mut()
                    .is_none_or(|e| self.lift_outer_parts(e, guarded))
                    && conditions
                        .iter_mut()
                        .enumerate()
                        .all(|(idx, e)| self.lift_outer_parts(e, guarded || idx > 0))
                    && results.iter_mut().all(|e| self.lift_outer_parts(e, true))
                    && else_result
                        .as_deref_mut()
                        .is_none_or(|e| self.lift_outer_parts(e, true))
            }
            Expr::Substring {
                expr,
                substring_from,
                substring_for,
                special: false,
            } => {
                self.lift_outer_parts(expr, guarded)
                    && substring_from
                        .as_deref_mut()
                        .is_none_or(|e| self.lift_outer_parts(e, guarded))
                    && substring_for
                        .as_deref_mut()
                        .is_none_or(|e| self.lift_outer_parts(e, guarded))
            }
            Expr::Trim {
                expr,
                trim_what,
                trim_characters: None,
                ..
            } => {
                self.lift_outer_parts(expr, guarded)
                    && trim_what
                        .as_deref_mut()
                        .is_none_or(|e| self.lift_outer_parts(e, guarded))
            }
            Expr::Extract { expr, .. } => self.lift_outer_parts(expr, guarded),
            Expr::Position { expr, r#in } => {
                self.lift_outer_parts(expr, guarded) && self.lift_outer_parts(r#in, guarded)
            }
            Expr::Function(func) => {
                if is_allowed_scalar_function_header(func).is_none() {
                    return false;
                }
                let is_short_circuit = unqualified_function_name(&func.name)
                    .is_some_and(|name| matches!(name.as_str(), "coalesce" | "nullif"));
                let FunctionArguments::List(list) = &mut func.args else {
                    return false;
                };
                list.args.iter_mut().enumerate().all(|(idx, arg)| {
                    let arg_guarded = guarded || (is_short_circuit && idx > 0);
                    match arg {
                        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                            self.lift_outer_parts(e, arg_guarded)
                        }
                        _ => false,
                    }
                })
            }
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// EXISTS flags
// ---------------------------------------------------------------------------

/// Decorrelates correlated `EXISTS` / `NOT EXISTS` subqueries in an ungrouped
/// `SELECT` through a materialized, row-numbered wrapper CTE of the outer rows
/// and one semi-join CTE per subquery.
///
/// All or nothing: the wrapper replaces the outer `FROM`, so every outer
/// reference left in the projection and `ORDER BY` must be liftable, and any
/// subquery that is not rewritten refuses the whole `SELECT`.
fn rewrite_exists_flags(q: &mut Query, known_cols: &KnownColumns, out: &mut CteList) {
    if let Some(plan) = plan_exists_flags(q, known_cols, out.names.clone()) {
        plan.apply(q, out);
    }
}

fn plan_exists_flags(
    q: &Query,
    known_cols: &KnownColumns,
    mut names: NameGen,
) -> Option<SelectRewrite> {
    let SetExpr::Select(select) = q.body.as_ref() else {
        return None;
    };
    // `DISTINCT ON` keys are order-sensitive and would also have to be lifted;
    // plain `DISTINCT` is accepted below only when every projected column has a
    // proven hash-safe type.
    if !matches!(select.distinct, None | Some(Distinct::Distinct)) {
        return None;
    }
    let outer_scopes = collect_from_scopes(&select.from, known_cols)?;
    let outer_keys = scope_keys(&outer_scopes);

    // The wrapper exposes only the columns it is asked for, under generated
    // names, so `*` and `alias.*` must be spelled out first.
    let mut projection = expand_wildcards(&select.projection, &outer_scopes)?;

    // `SELECT DISTINCT` picks one representative among equal values (`5.0` vs
    // `5.00`, `-0.0` vs `0.0`); require every projected column to have a
    // proven hash-safe type before reordering outer rows through a join.
    if matches!(select.distinct, Some(Distinct::Distinct))
        && !projection_types_are_safe_keys(&projection, &outer_scopes, known_cols)
    {
        return None;
    }

    // Derive exact PostgreSQL output column names BEFORE replacing EXISTS
    // nodes (otherwise unaliased `EXISTS (...)` would lose its `"exists"` name).
    let orig_names: Vec<Ident> = projection
        .iter()
        .map(derived_output_ident)
        .collect::<Option<Vec<_>>>()?;

    let outer_cte = names.fresh_cte("o");
    let mut alias_used = HashSet::new();
    let outer_alias = names.fresh_local("o", &mut alias_used);
    let mut wrapper_cols = HashSet::new();
    let row_number = names.fresh_local("rn", &mut wrapper_cols);

    // Step 1: replace each eligible EXISTS with "its row number was found".
    let mut matches: Vec<(Ident, MatchedExists)> = Vec::new();
    for expr in projection.iter_mut().filter_map(select_item_expr_mut) {
        visit_unconditional_mut(expr, &mut |node| {
            let Expr::Exists { subquery, negated } = node else {
                return false;
            };
            let Some(matched) = match_exists(subquery, &outer_keys, known_cols) else {
                return false;
            };
            let cte = names.fresh_cte("ex");
            let found_row = Box::new(column_ref(&cte, &row_number));
            *node = Expr::Nested(Box::new(if *negated {
                Expr::IsNull(found_row)
            } else {
                Expr::IsNotNull(found_row)
            }));
            matches.push((cte, matched));
            true
        });
    }
    if matches.is_empty() {
        return None;
    }

    // Step 2: route every outer column the final SELECT still reads through
    // the wrapper, keeping exact PostgreSQL output column names.
    let output_names = count_output_names(&orig_names);
    let helper_keys: HashSet<String> = matches.iter().map(|(cte, _)| pg_key(cte)).collect();
    let mut lifted = LiftedOuterColumns::new(
        &outer_scopes,
        &outer_keys,
        &names,
        outer_alias.clone(),
        wrapper_cols,
    );

    let mut final_projection = Vec::with_capacity(projection.len());
    for (item, alias) in projection.into_iter().zip(orig_names) {
        let (SelectItem::UnnamedExpr(mut expr) | SelectItem::ExprWithAlias { mut expr, .. }) = item
        else {
            return None;
        };
        if !lifted.lift_outer_expr(&mut expr, &helper_keys) {
            return None;
        }
        final_projection.push(SelectItem::ExprWithAlias { expr, alias });
    }
    let has_wildcards = select.projection.iter().any(|item| {
        matches!(
            item,
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)
        )
    });
    let order_by = match &q.order_by {
        Some(order_by) => Some(rebind_order_by(
            order_by,
            final_projection.len(),
            has_wildcards,
            &output_names,
            &outer_scopes,
            &outer_keys,
            |expr| lifted.lift_outer_expr(expr, &helper_keys),
        )?),
        None => None,
    };

    // Step 3: one semi-join CTE per EXISTS, joining the wrapper to the inner
    // relations on the predicates that read outer columns.
    let wrapper = WrapperRef {
        cte: &outer_cte,
        alias: &outer_alias,
        row_number: &row_number,
    };
    let mut semi_join_ctes = Vec::with_capacity(matches.len());
    let mut flag_joins = Vec::with_capacity(matches.len());
    for (cte, mut matched) in matches {
        qualify_inner_columns(&mut matched);
        for condition in &mut matched.join_conds {
            if !lifted.lift_inner_predicate(condition) {
                return None;
            }
        }
        semi_join_ctes.push(semi_join_cte(cte.clone(), matched, &wrapper)?);
        flag_joins.push(join_on(
            table_ref(cte.clone(), None),
            JoinOperator::LeftOuter,
            equals(
                column_ref(&cte, &row_number),
                column_ref(&outer_alias, &row_number),
            ),
        ));
    }

    // Step 4: the wrapper itself, over the original FROM and WHERE.
    let wrapper_cte = row_numbered_wrapper_cte(&wrapper, lifted.columns, select);

    let mut helper_ctes = vec![wrapper_cte];
    helper_ctes.extend(semi_join_ctes);
    Some(SelectRewrite {
        helper_ctes,
        projection: final_projection,
        from: TableWithJoins {
            relation: table_ref(outer_cte, Some(outer_alias)),
            joins: flag_joins,
        },
        order_by,
        names,
    })
}

/// How the helper CTEs of one `EXISTS` rewrite name the wrapper of the outer
/// rows: its CTE name, the alias it is read under and its row-number column.
struct WrapperRef<'a> {
    cte: &'a Ident,
    alias: &'a Ident,
    row_number: &'a Ident,
}

/// Qualifies the unqualified inner column names of `matched`'s predicates with
/// the inner alias, so they still name the inner column once they sit next to
/// the wrapper CTE.
fn qualify_inner_columns(matched: &mut MatchedExists) {
    let Some((inner_alias, inner_cols)) = &matched.inner_single_qual else {
        return;
    };
    let mut qualifier = InnerQualifier {
        inner_alias,
        inner_single_cols: inner_cols,
    };
    for predicate in matched
        .join_conds
        .iter_mut()
        .chain(&mut matched.inner_only_preds)
    {
        let _ = VisitMut::visit(predicate, &mut qualifier);
    }
}

/// The semi-join of one `EXISTS`: the row numbers of the outer rows that have
/// at least one matching inner row.
///
/// ```sql
/// SELECT DISTINCT "__sof_o"."__sof_rn"
/// FROM "__sof_dc_o0" AS "__sof_o" JOIN <inner> ON <correlating predicates>
/// WHERE <inner-only predicates>
/// ```
///
/// `DISTINCT`: an outer row with several matching inner rows must still
/// appear once, or the final `LEFT JOIN` would multiply it.
fn semi_join_cte(name: Ident, matched: MatchedExists, wrapper: &WrapperRef<'_>) -> Option<Cte> {
    // When the inner FROM joins multiple tables, correlation predicates may
    // reference any of them (not only the first), so join the first inner
    // relation via CROSS JOIN, preserve the inner JOIN chain, and place all
    // correlation and inner-only predicates in WHERE where every alias is
    // in scope. Every inner join was validated to be an INNER JOIN.
    let (joins, selection) = if matched.inner_from.joins.is_empty() {
        (
            vec![join_on(
                matched.inner_from.relation,
                JoinOperator::Inner,
                and_all(matched.join_conds)?,
            )],
            and_all(matched.inner_only_preds),
        )
    } else {
        let mut joins = Vec::with_capacity(1 + matched.inner_from.joins.len());
        joins.push(Join {
            relation: matched.inner_from.relation,
            global: false,
            join_operator: JoinOperator::CrossJoin,
        });
        joins.extend(matched.inner_from.joins);
        let mut where_preds = matched.join_conds;
        where_preds.extend(matched.inner_only_preds);
        (joins, and_all(where_preds))
    };

    let mut semi_join = plain_select(
        vec![SelectItem::UnnamedExpr(column_ref(
            wrapper.alias,
            wrapper.row_number,
        ))],
        vec![TableWithJoins {
            relation: table_ref(wrapper.cte.clone(), Some(wrapper.alias.clone())),
            joins,
        }],
        selection,
        Vec::new(),
    );
    semi_join.distinct = Some(Distinct::Distinct);
    Some(build_cte(name, semi_join, None))
}

/// The wrapper of the outer rows: the original `FROM` and `WHERE` of `outer`,
/// projecting a row number and the lifted outer columns.
///
/// `MATERIALIZED`: it is read once per semi-join and once by the final
/// `SELECT`, and `row_number() OVER ()` must give a row the same number in all
/// of them.
fn row_numbered_wrapper_cte(
    wrapper: &WrapperRef<'_>,
    lifted_columns: Vec<(Expr, Ident)>,
    outer: &Select,
) -> Cte {
    let row_number_over_all = call(
        "row_number",
        Vec::new(),
        Some(WindowType::WindowSpec(WindowSpec {
            window_name: None,
            partition_by: Vec::new(),
            order_by: Vec::new(),
            window_frame: None,
        })),
    );
    let mut projection = vec![SelectItem::ExprWithAlias {
        expr: row_number_over_all,
        alias: wrapper.row_number.clone(),
    }];
    projection.extend(
        lifted_columns
            .into_iter()
            .map(|(expr, alias)| SelectItem::ExprWithAlias { expr, alias }),
    );
    build_cte(
        wrapper.cte.clone(),
        plain_select(
            projection,
            outer.from.clone(),
            outer.selection.clone(),
            Vec::new(),
        ),
        Some(CteAsMaterialized::Materialized),
    )
}

/// Spells out `*` and `alias.*` as `alias.col AS col` items. `None` when a
/// wildcard's columns are not statically known, or when any expanded relation
/// itself has duplicate column names (which would make `alias.col` ambiguous).
fn expand_wildcards(projection: &[SelectItem], scopes: &[FromScope]) -> Option<Vec<SelectItem>> {
    let mut expanded = Vec::with_capacity(projection.len());
    for item in projection {
        match item {
            SelectItem::UnnamedExpr(_) | SelectItem::ExprWithAlias { .. } => {
                expanded.push(item.clone());
            }
            SelectItem::Wildcard(options) => {
                if !is_plain_wildcard(options) {
                    return None;
                }
                for scope in scopes {
                    expanded.extend(scope_columns_as_items(scope)?);
                }
            }
            SelectItem::QualifiedWildcard(name, options) => {
                if !is_plain_wildcard(options) {
                    return None;
                }
                let key = pg_key(single_part_ident(name)?);
                let scope = scopes.iter().find(|s| s.exposed_key == key)?;
                expanded.extend(scope_columns_as_items(scope)?);
            }
        }
    }
    Some(expanded)
}

/// Every column of `scope` as an `alias.col AS col` item, in order. `None`
/// when the columns are unknown or two of them share a name.
fn scope_columns_as_items(scope: &FromScope) -> Option<Vec<SelectItem>> {
    let cols = scope.columns.as_ref()?;
    if has_duplicate_column_keys(cols) {
        return None;
    }
    Some(
        cols.iter()
            .map(|col| SelectItem::ExprWithAlias {
                expr: column_ref(&scope.exposed_ident, &col.ident),
                alias: col.ident.clone(),
            })
            .collect(),
    )
}

/// Whether `expr` contains any unqualified `Expr::Identifier`.
fn expr_contains_bare_ident(expr: &Expr) -> bool {
    struct BareIdentCheck;
    impl Visitor for BareIdentCheck {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
            if matches!(expr, Expr::Identifier(_)) {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }
    }
    Visit::visit(expr, &mut BareIdentCheck).is_break()
}

/// Validates `ORDER BY` for an ungrouped scalar-aggregate rewrite under the
/// same strict allowlist as [`rebind_order_by`].
fn validate_ungrouped_order_by(
    order_by: &OrderBy,
    output_len: usize,
    has_wildcards: bool,
    output_names: &HashMap<String, usize>,
    outer_scopes: &[FromScope],
    outer_keys: &HashSet<String>,
    known_cols: &KnownColumns,
) -> bool {
    let policy = OuterExprPolicy {
        allow_aggregates: false,
        allow_opaque_subqueries: false,
    };
    rebind_order_by(
        order_by,
        output_len,
        has_wildcards,
        output_names,
        outer_scopes,
        outer_keys,
        |expr| is_strict_outer_expr(expr, outer_scopes, outer_keys, known_cols, policy),
    )
    .is_some()
}

/// Rebinds `ORDER BY` under a strict allowlist for a `SELECT` whose `FROM` is
/// being replaced (or validated).
///
/// Accepts only:
/// - a bare unparenthesized unique output alias (not a SQL value keyword),
/// - a bare unparenthesized unambiguous input column (not colliding with any
///   output alias or outer relation alias, not a SQL value keyword),
/// - a non-parenthesized expression referencing only qualified outer columns
///   (never bare identifiers, so `ORDER BY (hit)` and `ORDER BY hit + 1` can
///   never confuse an output alias with an input column),
/// - and (when the projection contains no wildcards) a 1-based ordinal in
///   `1..=output_len`.
///
/// Refuses `INTERPOLATE`, `WITH FILL`, parenthesized aliases (`ORDER BY (hit)`),
/// bare SQL value keywords, window/volatile/SRF expressions, and ordinals when
/// disallowed.
fn rebind_order_by(
    order_by: &OrderBy,
    output_len: usize,
    has_wildcards: bool,
    output_names: &HashMap<String, usize>,
    outer_scopes: &[FromScope],
    outer_keys: &HashSet<String>,
    mut lift: impl FnMut(&mut Expr) -> bool,
) -> Option<OrderBy> {
    if order_by.interpolate.is_some() {
        return None;
    }
    let mut exprs = Vec::with_capacity(order_by.exprs.len());
    for key in &order_by.exprs {
        if key.with_fill.is_some() {
            return None;
        }
        let mut expr = key.expr.clone();
        let refers_to_output = match &expr {
            // Refuse parenthesized expressions at top level (`ORDER BY (hit)`).
            Expr::Nested(_) => return None,
            Expr::Value(Value::Number(_, false)) if parse_positive_ordinal(&expr).is_some() => {
                if has_wildcards {
                    return None;
                }
                let ordinal = parse_positive_ordinal(&expr)?;
                if ordinal > output_len {
                    return None;
                }
                true
            }
            Expr::Identifier(name) => {
                if is_bare_sql_value_keyword(name) {
                    return None;
                }
                match output_names.get(&pg_key(name)).copied() {
                    Some(1) => true,
                    // Ambiguous between several output columns.
                    Some(_) => return None,
                    None => {
                        if !is_unambiguous_input_col(name, outer_scopes, outer_keys) {
                            return None;
                        }
                        false
                    }
                }
            }
            _ => {
                // Compound ORDER BY expressions may only reference qualified
                // outer columns (no bare identifiers that could refer to an
                // output alias or SQL value keyword).
                if expr_contains_bare_ident(&expr) {
                    return None;
                }
                false
            }
        };
        if !refers_to_output && !lift(&mut expr) {
            return None;
        }
        exprs.push(OrderByExpr {
            expr,
            asc: key.asc,
            nulls_first: key.nulls_first,
            with_fill: None,
        });
    }
    Some(OrderBy {
        exprs,
        interpolate: None,
    })
}

/// The outer columns lifted into the wrapper CTE of the `EXISTS` rewrite, each
/// under a generated name, in first-use order.
struct LiftedOuterColumns<'a> {
    /// Alias the wrapper is read under (e.g. `"__sof_o"`).
    outer_alias: Ident,
    outer_scopes: &'a [FromScope],
    outer_keys: &'a HashSet<String>,
    names: &'a NameGen,
    /// The only outer relation, if there is exactly one: an unqualified column
    /// then names the same column as its qualified form.
    single_outer_key: Option<String>,
    /// `(original reference, generated column name)`.
    columns: Vec<(Expr, Ident)>,
    /// Column names already used in the wrapper CTE (`row_number` + lifted cols).
    local_cols: HashSet<String>,
    /// `(relation key, column key)` to its position in `columns`.
    index: HashMap<(Option<String>, String), usize>,
}

/// Where the expression whose outer references are being lifted came from.
#[derive(Clone, Copy)]
enum LiftContext<'a> {
    /// The outer projection or `ORDER BY`: every column must come from the
    /// wrapper, except the flags that read the semi-join CTEs (`helper_keys`).
    OuterExpr { helper_keys: &'a HashSet<String> },
    /// A predicate moved out of an inner subquery: only qualified outer
    /// references are redirected, inner references stay as they are.
    InnerPredicate,
}

impl<'a> LiftedOuterColumns<'a> {
    fn new(
        outer_scopes: &'a [FromScope],
        outer_keys: &'a HashSet<String>,
        names: &'a NameGen,
        outer_alias: Ident,
        local_cols: HashSet<String>,
    ) -> Self {
        let single_outer_key = match outer_scopes {
            [only] => Some(only.exposed_key.clone()),
            _ => None,
        };
        Self {
            outer_alias,
            outer_scopes,
            outer_keys,
            names,
            single_outer_key,
            columns: Vec::new(),
            local_cols,
            index: HashMap::new(),
        }
    }

    /// Redirects the outer column references of an outer projection or
    /// `ORDER BY` expression to the wrapper under a strict positive expression
    /// allowlist. Returns `false` when it holds any unmodeled construct, window
    /// function, aggregate, volatile/SRF function, bare SQL value keyword, or
    /// unrewritten subquery.
    fn lift_outer_expr(&mut self, expr: &mut Expr, helper_keys: &HashSet<String>) -> bool {
        self.lift_strict_expr(expr, LiftContext::OuterExpr { helper_keys })
    }

    /// Redirects the qualified outer column references of a predicate taken
    /// from an inner subquery to the wrapper under the same strict expression
    /// allowlist.
    fn lift_inner_predicate(&mut self, expr: &mut Expr) -> bool {
        self.lift_strict_expr(expr, LiftContext::InnerPredicate)
    }

    /// Resolves the unique outer relation key of a bare identifier when there
    /// are multiple outer scopes.
    fn resolve_bare_outer_relation(&self, column: &Ident) -> Option<String> {
        if let Some(only) = &self.single_outer_key {
            return Some(only.clone());
        }
        if !self.outer_scopes.iter().all(|s| s.columns.is_some()) {
            return None;
        }
        let target = pg_key(column);
        let mut owner: Option<&str> = None;
        for scope in self.outer_scopes {
            for col in scope.columns.as_ref()? {
                if pg_key(&col.ident) == target {
                    if owner.is_some() {
                        return None;
                    }
                    owner = Some(&scope.exposed_key);
                }
            }
        }
        owner.map(ToOwned::to_owned)
    }

    fn lift_strict_expr(&mut self, expr: &mut Expr, context: LiftContext<'_>) -> bool {
        match expr {
            Expr::Nested(inner) => self.lift_strict_expr(inner, context),
            Expr::Value(val) => is_allowed_value_literal(val),
            Expr::TypedString { .. } => true,
            Expr::Interval(iv) => is_allowed_interval(iv),
            Expr::Identifier(column) => {
                if is_bare_sql_value_keyword(column) {
                    return false;
                }
                match context {
                    LiftContext::OuterExpr { .. } => {
                        // A bare identifier matching an outer relation alias may be
                        // a whole-row reference (`to_jsonb(e)`, `e::text`).
                        if self.outer_keys.contains(&pg_key(column)) {
                            return false;
                        }
                        let Some(rel_key) = self.resolve_bare_outer_relation(column) else {
                            return false;
                        };
                        let orig = Expr::Identifier(column.clone());
                        *expr = self.wrapper_ref_by_key(Some(rel_key), column, orig);
                        true
                    }
                    // All valid unqualified inner columns were qualified by
                    // `qualify_inner_columns` before lifting predicates.
                    LiftContext::InnerPredicate => false,
                }
            }
            Expr::CompoundIdentifier(parts) => {
                let [relation, column] = parts.as_slice() else {
                    return false;
                };
                let key = pg_key(relation);
                if let LiftContext::OuterExpr { helper_keys } = context
                    && helper_keys.contains(&key)
                {
                    return true;
                }
                if self.outer_keys.contains(&key) {
                    let orig = Expr::CompoundIdentifier(parts.clone());
                    *expr = self.wrapper_ref_by_key(Some(key), column, orig);
                    true
                } else {
                    matches!(context, LiftContext::InnerPredicate)
                }
            }
            Expr::UnaryOp { op, expr: inner } => {
                is_allowed_unary_op(op) && self.lift_strict_expr(inner, context)
            }
            Expr::BinaryOp { left, op, right } => {
                is_allowed_binary_op(op)
                    && self.lift_strict_expr(left, context)
                    && self.lift_strict_expr(right, context)
            }
            Expr::Cast {
                kind: CastKind::Cast | CastKind::DoubleColon,
                expr: inner,
                format: None,
                ..
            } => self.lift_strict_expr(inner, context),
            Expr::IsNull(inner)
            | Expr::IsNotNull(inner)
            | Expr::IsTrue(inner)
            | Expr::IsNotTrue(inner)
            | Expr::IsFalse(inner)
            | Expr::IsNotFalse(inner) => self.lift_strict_expr(inner, context),
            Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => {
                self.lift_strict_expr(left, context) && self.lift_strict_expr(right, context)
            }
            Expr::InList { expr, list, .. } => {
                self.lift_strict_expr(expr, context)
                    && list.iter_mut().all(|e| self.lift_strict_expr(e, context))
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.lift_strict_expr(expr, context)
                    && self.lift_strict_expr(low, context)
                    && self.lift_strict_expr(high, context)
            }
            Expr::Like { expr, pattern, .. } | Expr::ILike { expr, pattern, .. } => {
                self.lift_strict_expr(expr, context) && self.lift_strict_expr(pattern, context)
            }
            Expr::Case {
                operand,
                conditions,
                results,
                else_result,
            } => {
                operand
                    .as_deref_mut()
                    .is_none_or(|e| self.lift_strict_expr(e, context))
                    && conditions
                        .iter_mut()
                        .all(|e| self.lift_strict_expr(e, context))
                    && results
                        .iter_mut()
                        .all(|e| self.lift_strict_expr(e, context))
                    && else_result
                        .as_deref_mut()
                        .is_none_or(|e| self.lift_strict_expr(e, context))
            }
            Expr::Substring {
                expr,
                substring_from,
                substring_for,
                special: false,
            } => {
                self.lift_strict_expr(expr, context)
                    && substring_from
                        .as_deref_mut()
                        .is_none_or(|e| self.lift_strict_expr(e, context))
                    && substring_for
                        .as_deref_mut()
                        .is_none_or(|e| self.lift_strict_expr(e, context))
            }
            Expr::Trim {
                expr,
                trim_what,
                trim_characters: None,
                ..
            } => {
                self.lift_strict_expr(expr, context)
                    && trim_what
                        .as_deref_mut()
                        .is_none_or(|e| self.lift_strict_expr(e, context))
            }
            Expr::Extract { expr, .. } => self.lift_strict_expr(expr, context),
            Expr::Position { expr, r#in } => {
                self.lift_strict_expr(expr, context) && self.lift_strict_expr(r#in, context)
            }
            Expr::Function(func) => {
                if is_allowed_scalar_function_header(func).is_none() {
                    return false;
                }
                let FunctionArguments::List(list) = &mut func.args else {
                    return false;
                };
                list.args.iter_mut().all(|arg| match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => {
                        self.lift_strict_expr(e, context)
                    }
                    _ => false,
                })
            }
            _ => false,
        }
    }

    /// The wrapper reference for outer column `column` of `relation_key`,
    /// allocating its generated column on first use.
    fn wrapper_ref_by_key(
        &mut self,
        relation_key: Option<String>,
        column: &Ident,
        original: Expr,
    ) -> Expr {
        let position = *self
            .index
            .entry((relation_key, pg_key(column)))
            .or_insert_with(|| {
                let col_name = self
                    .names
                    .fresh_local(&format!("c{}", self.columns.len()), &mut self.local_cols);
                self.columns.push((original, col_name));
                self.columns.len() - 1
            });
        column_ref(&self.outer_alias, &self.columns[position].1)
    }
}

/// Qualifies unqualified inner column names with the inner alias, so that a
/// predicate moved next to the wrapper CTE still names the inner column.
struct InnerQualifier<'a> {
    inner_alias: &'a Ident,
    inner_single_cols: &'a HashSet<String>,
}

impl VisitorMut for InnerQualifier<'_> {
    type Break = ();

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Self::Break> {
        if let Expr::Identifier(id) = expr
            && !is_bare_sql_value_keyword(id)
            && self.inner_single_cols.contains(&pg_key(id))
        {
            *expr = column_ref(self.inner_alias, id);
        }
        ControlFlow::Continue(())
    }
}

#[cfg(test)]
mod tests {
    use sqlparser::ast::Statement;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    use super::*;
    use crate::sqlquery::engine::{ColumnFhirType, ColumnSchema};

    fn rewrite_with_schemas(
        sql: &str,
        schemas: Option<&HashMap<String, TableSchema>>,
    ) -> (String, bool) {
        let mut stmts = Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("valid SQL");
        let Statement::Query(mut q) = stmts.remove(0) else {
            panic!("expected query");
        };
        let changed = decorrelate_select_subqueries(&mut q, schemas);
        (q.to_string(), changed)
    }

    fn rewrite(sql: &str) -> String {
        rewrite_with_schemas(sql, None).0
    }

    fn schema(cols: &[(&str, ColumnFhirType)]) -> TableSchema {
        TableSchema {
            columns: cols
                .iter()
                .map(|(name, ty)| ColumnSchema {
                    name: (*name).to_string(),
                    fhir_type: ty.clone(),
                    ansi: None,
                })
                .collect(),
        }
    }

    fn standard_schemas() -> HashMap<String, TableSchema> {
        let s = |ty: &str| ColumnFhirType::String(ty.to_string());
        HashMap::from([
            (
                "idx".to_string(),
                schema(&[
                    ("id", s("id")),
                    ("pat", s("string")),
                    ("a", ColumnFhirType::Integer),
                    ("b", ColumnFhirType::Integer),
                    ("d", ColumnFhirType::Integer),
                    ("f", ColumnFhirType::Decimal),
                    ("ok", ColumnFhirType::Boolean),
                ]),
            ),
            (
                "encounters".to_string(),
                schema(&[
                    ("id", s("id")),
                    ("pat", s("string")),
                    ("subject_reference", s("string")),
                    ("class_code", s("code")),
                    ("reason_display", s("string")),
                    ("type_display", s("string")),
                    ("a", ColumnFhirType::Integer),
                    ("b", ColumnFhirType::Integer),
                    ("v", ColumnFhirType::Integer),
                    ("vn", ColumnFhirType::Decimal),
                ]),
            ),
            (
                "conditions".to_string(),
                schema(&[
                    ("id", s("id")),
                    ("encounter_reference", s("string")),
                    ("code_display", s("string")),
                ]),
            ),
            (
                "pend".to_string(),
                schema(&[("id", s("id")), ("p", s("string"))]),
            ),
            (
                "base_idx".to_string(),
                schema(&[("pair", s("string")), ("enc", s("id"))]),
            ),
            (
                "base_re".to_string(),
                schema(&[("pair", s("string")), ("re_enc", s("id"))]),
            ),
            (
                "re".to_string(),
                schema(&[("b", s("string")), ("pair", s("string"))]),
            ),
        ])
    }

    #[track_caller]
    fn assert_contains_all(out: &str, fragments: &[&str]) {
        for fragment in fragments {
            assert!(out.contains(fragment), "missing `{fragment}` in:\n{out}");
        }
    }

    #[track_caller]
    fn assert_contains_none(out: &str, fragments: &[&str]) {
        for fragment in fragments {
            assert!(
                !out.contains(fragment),
                "unexpected `{fragment}` in:\n{out}"
            );
        }
    }

    /// The rewritten SQL must still be valid PostgreSQL syntax.
    #[track_caller]
    fn assert_reparses(out: &str) {
        Parser::parse_sql(&PostgreSqlDialect {}, out).expect("rewritten SQL must parse");
    }

    #[test]
    fn rewrites_multiple_exists_in_cte_with_qualified_wildcard() {
        let sql = "\
            WITH \
            idx AS (SELECT e.id, e.subject_reference AS p, e.period_end::TIMESTAMPTZ AS de \
                    FROM encounters AS e WHERE e.class_code = 'IMP'), \
            f AS (SELECT i.*, \
                    EXISTS (SELECT 1 FROM encounters AS n \
                            WHERE n.subject_reference = i.p AND n.class_code = 'IMP' \
                              AND n.id <> i.id AND n.period_start::TIMESTAMPTZ > i.de \
                              AND n.period_start::TIMESTAMPTZ <= i.de + INTERVAL '30 days') AS readm, \
                    EXISTS (SELECT 1 FROM observations AS o \
                            WHERE o.encounter_reference = 'Encounter/' || i.id \
                              AND o.issued::TIMESTAMPTZ > i.de) AS pend \
                  FROM idx AS i) \
            SELECT readm, count(*) FROM f GROUP BY readm";
        let (out, changed) = rewrite_with_schemas(sql, None);
        assert!(changed);
        assert_contains_none(&out, &["EXISTS"]);
        assert_contains_all(
            &out,
            &[
                "\"__sof_dc_o0\" AS MATERIALIZED",
                "row_number() OVER ()",
                "\"__sof_dc_ex1\"",
                "\"__sof_dc_ex2\"",
                "AS readm",
                "AS pend",
                // `i.*` keeps the original column names.
                "AS id",
                "AS p",
                "AS de",
            ],
        );
        assert_reparses(&out);
    }

    #[test]
    fn rewrites_exists_with_explicit_columns_and_not_exists() {
        let sql = "\
            WITH \
            idx AS (SELECT e.id, e.subject_reference AS pat, e.period_end::TIMESTAMPTZ AS pe, o.val::INT AS lace \
                    FROM observations AS o JOIN encounters AS e ON o.enc_ref = 'Encounter/' || e.id), \
            flag AS (SELECT idx.lace, \
                       EXISTS (SELECT 1 FROM encounters AS r \
                               WHERE r.subject_reference = idx.pat AND r.class_code = 'IMP' \
                                 AND r.id <> idx.id AND r.period_start::TIMESTAMPTZ > idx.pe) AS re, \
                       NOT EXISTS (SELECT 1 FROM observations AS o2 \
                                   WHERE o2.enc_ref = 'Encounter/' || idx.id) AS no_obs \
                     FROM idx) \
            SELECT lace, re, no_obs FROM flag";
        let out = rewrite(sql);
        assert_contains_none(&out, &["EXISTS"]);
        assert_contains_all(
            &out,
            &["IS NOT NULL) AS re", "IS NULL) AS no_obs", "AS lace"],
        );
        assert_reparses(&out);
    }

    #[test]
    fn rewrites_nongrouped_scalar_string_agg_inside_function_call() {
        let schemas = standard_schemas();
        let sql = "\
            WITH \
            re AS (SELECT p.*, r.id AS re_id, \
                     concat_ws('; ', r.reason_display, r.type_display, \
                       (SELECT string_agg(DISTINCT c.code_display, '; ') \
                        FROM conditions AS c \
                        WHERE c.encounter_reference = 'Encounter/' || r.id)) AS re_reason \
                   FROM pend AS p \
                   LEFT JOIN encounters AS r ON r.subject_reference = p.p) \
            SELECT * FROM re";
        let (out, changed) = rewrite_with_schemas(sql, Some(&schemas));
        assert!(changed);
        assert_contains_all(
            &out,
            &[
                "\"__sof_dc_sc0\"",
                "c.encounter_reference IS NOT NULL",
                "GROUP BY 1",
                "LEFT JOIN \"__sof_dc_sc0\"",
                "concat_ws('; ', r.reason_display, r.type_display, \"__sof_dc_sc0\".\"__sof_val\")",
            ],
        );
        // `string_agg` over no rows stays NULL: it must not be coalesced to 0.
        assert_contains_none(&out, &["coalesce(\"__sof_dc_sc0\""]);
        assert_reparses(&out);
    }

    #[test]
    fn reads_an_unmatched_count_as_zero_and_other_aggregates_as_null() {
        let schemas = standard_schemas();
        // (aggregate, expected replacement of the subquery)
        let cases = [
            (
                "count(*)",
                "coalesce(\"__sof_dc_sc0\".\"__sof_val\", CAST(0 AS BIGINT)) AS v",
            ),
            (
                "count(n.v)",
                "coalesce(\"__sof_dc_sc0\".\"__sof_val\", CAST(0 AS BIGINT)) AS v",
            ),
            ("sum(n.v)", "\"__sof_dc_sc0\".\"__sof_val\" AS v"),
            ("min(n.v)", "\"__sof_dc_sc0\".\"__sof_val\" AS v"),
            ("max(n.v)", "\"__sof_dc_sc0\".\"__sof_val\" AS v"),
            ("avg(n.v)", "\"__sof_dc_sc0\".\"__sof_val\" AS v"),
        ];
        for (aggregate, replacement) in cases {
            let sql = format!(
                "SELECT i.id, (SELECT {aggregate} FROM encounters AS n WHERE n.pat = i.pat) AS v \
                 FROM idx AS i"
            );
            let (out, changed) = rewrite_with_schemas(&sql, Some(&schemas));
            assert!(changed);
            assert_contains_all(
                &out,
                &[
                    replacement,
                    "LEFT JOIN \"__sof_dc_sc0\" ON \"__sof_dc_sc0\".\"__sof_k0\" = i.pat",
                ],
            );
            assert_reparses(&out);
        }
    }

    #[test]
    fn allowlist_tables_are_strictly_sorted() {
        for (name, table) in [
            ("SQL_VALUE_KEYWORDS", SQL_VALUE_KEYWORDS),
            ("PG_VOLATILE_FUNCTIONS", PG_VOLATILE_FUNCTIONS),
            (
                "NON_VOLATILE_PG_TABLE_FUNCTIONS",
                NON_VOLATILE_PG_TABLE_FUNCTIONS,
            ),
            ("ALLOWED_SCALAR_FUNCTIONS", ALLOWED_SCALAR_FUNCTIONS),
            ("ALLOWED_AGGREGATE_FUNCTIONS", ALLOWED_AGGREGATE_FUNCTIONS),
            ("TOTAL_SAFE_INNER_FUNCTIONS", TOTAL_SAFE_INNER_FUNCTIONS),
            ("KNOWN_COLNAME_FUNCTIONS", KNOWN_COLNAME_FUNCTIONS),
        ] {
            for pair in table.windows(2) {
                assert!(
                    pair[0] < pair[1],
                    "{name} is not strictly sorted: {:?} >= {:?}",
                    pair[0],
                    pair[1]
                );
            }
        }
    }

    #[test]
    fn rewrites_grouped_scalar_count_after_group_by() {
        let schemas = standard_schemas();
        let sql = "\
            WITH \
            idx AS (SELECT pair, enc FROM base_idx), \
            re AS (SELECT pair, re_enc FROM base_re) \
            SELECT i.pair AS question, count(DISTINCT i.enc) AS discharges_pending, \
                   (SELECT count(*) FROM re WHERE re.pair = i.pair) AS readmissions \
            FROM idx AS i \
            GROUP BY i.pair \
            ORDER BY i.pair";
        let (out, changed) = rewrite_with_schemas(sql, Some(&schemas));
        assert!(changed);
        assert_contains_all(
            &out,
            &[
                "\"__sof_dc_g0\"",
                "\"__sof_dc_sc1\"",
                "coalesce(\"__sof_dc_sc1\".\"__sof_val\", CAST(0 AS BIGINT)) AS readmissions",
                "GROUP BY i.pair",
            ],
        );
        assert_contains_none(&out, &["(SELECT count(*)"]);
        assert_reparses(&out);

        // Safe ordinal form (`GROUP BY 1 ORDER BY 1`) targeting plain qualified column `i.pair`.
        let ordinal_sql = "\
            WITH \
            idx AS (SELECT pair, enc FROM base_idx), \
            re AS (SELECT pair, re_enc FROM base_re) \
            SELECT i.pair AS question, count(DISTINCT i.enc) AS discharges_pending, \
                   (SELECT count(*) FROM re WHERE re.pair = i.pair) AS readmissions \
            FROM idx AS i \
            GROUP BY 1 \
            ORDER BY 1";
        let (ord_out, ord_changed) = rewrite_with_schemas(ordinal_sql, Some(&schemas));
        assert!(ord_changed, "{ord_out}");
        assert_reparses(&ord_out);
    }

    #[test]
    fn rewrites_grouped_scalar_count_with_values_cte() {
        let schemas = standard_schemas();
        let sql = "\
            WITH \
            pairs(test_text, pair, dx) AS (VALUES ('t1', 'p1', 'd1'), ('t2', 'p2', 'd2')), \
            idx AS (SELECT p.pair, e.id AS enc FROM pairs AS p JOIN encounters AS e ON e.class_code = p.test_text), \
            re AS (SELECT i.pair, i.enc FROM idx AS i) \
            SELECT i.pair AS question, count(DISTINCT i.enc) AS n, \
                   (SELECT count(*) FROM re WHERE re.pair = i.pair) AS readmissions \
            FROM idx AS i \
            GROUP BY i.pair \
            ORDER BY question";
        let (out, changed) = rewrite_with_schemas(sql, Some(&schemas));
        assert!(changed);
        assert_contains_all(&out, &["\"__sof_dc_g0\"", "\"__sof_dc_sc1\""]);
        assert_reparses(&out);
    }

    #[test]
    fn rewrites_exists_inside_first_case_when_condition() {
        let sql = "\
            SELECT i.id, \
                   CASE WHEN EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = i.pat) \
                        THEN 'yes' ELSE 'no' END AS flag \
            FROM idx AS i";
        let out = rewrite(sql);
        assert_contains_none(&out, &["EXISTS"]);
        assert_contains_all(
            &out,
            &[
                "CASE WHEN (\"__sof_dc_ex1\".\"__sof_rn\" IS NOT NULL) THEN 'yes' ELSE 'no' END AS flag",
            ],
        );
        assert_reparses(&out);
    }

    #[test]
    fn expands_leaf_schema_wildcard_for_exists() {
        let mut schemas = HashMap::new();
        schemas.insert(
            "idx".to_string(),
            schema(&[
                ("id", ColumnFhirType::String("id".to_string())),
                ("pat", ColumnFhirType::String("string".to_string())),
            ]),
        );
        let sql = "\
            SELECT i.*, EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = i.pat) AS hit \
            FROM idx AS i";
        let (out, changed) = rewrite_with_schemas(sql, Some(&schemas));
        assert!(changed);
        assert_contains_none(&out, &["EXISTS"]);
        assert_contains_all(&out, &["AS \"id\"", "AS \"pat\""]);
        assert_reparses(&out);
    }

    #[test]
    fn preserves_parentheses_around_or_in_all_three_rewrites() {
        let schemas = standard_schemas();

        // 1. Ungrouped scalar aggregate
        let sql1 = "SELECT i.id, \
                    (SELECT count(*) FROM encounters AS n \
                     WHERE n.pat = i.pat AND (n.a = 1 OR n.b = 1) AND n.v > 5) AS c \
                    FROM idx AS i";
        let (out1, changed1) = rewrite_with_schemas(sql1, Some(&schemas));
        assert!(changed1);
        assert_contains_all(&out1, &["(n.a = 1 OR n.b = 1) AND n.v > 5"]);
        assert_reparses(&out1);

        // 2. Grouped scalar aggregate
        let sql2 = "SELECT i.pat, count(*) AS n, \
                    (SELECT sum(n.v) FROM encounters AS n \
                     WHERE n.pat = i.pat AND (n.a = 1 OR n.b = 1) AND n.v > 5) AS s \
                    FROM idx AS i GROUP BY i.pat";
        let (out2, changed2) = rewrite_with_schemas(sql2, Some(&schemas));
        assert!(changed2);
        assert_contains_all(&out2, &["(n.a = 1 OR n.b = 1) AND n.v > 5"]);
        assert_reparses(&out2);

        // 3. EXISTS with mixed OR
        let sql3 = "SELECT i.id, \
                    EXISTS (SELECT 1 FROM encounters AS n \
                            WHERE n.pat = i.pat AND (n.a = i.a OR n.b = i.b)) AS hit \
                    FROM idx AS i";
        let (out3, changed3) = rewrite_with_schemas(sql3, Some(&schemas));
        assert!(changed3);
        assert_contains_all(
            &out3,
            &[
                "n.pat = \"__sof_o\".\"__sof_c1\" AND (n.a = \"__sof_o\".\"__sof_c2\" OR n.b = \"__sof_o\".\"__sof_c3\")",
            ],
        );
        assert_reparses(&out3);
    }

    #[test]
    fn rejects_cross_type_and_unsafe_scalar_agg_keys() {
        let schemas = standard_schemas();
        let cases = [
            // numeric vs float8 (via cast)
            "WITH o AS (SELECT id, f::float8 AS f FROM idx) \
             SELECT o.id, (SELECT count(*) FROM encounters AS n WHERE n.vn = o.f) AS c FROM o",
            // numeric vs integer
            "SELECT i.id, (SELECT count(*) FROM encounters AS n WHERE n.vn = i.a) AS c FROM idx AS i",
            // numeric vs numeric (excluded like eager_agg)
            "SELECT i.id, (SELECT count(*) FROM encounters AS n WHERE n.vn = i.f) AS c FROM idx AS i",
            // text vs integer
            "SELECT i.id, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.a) AS c FROM idx AS i",
            // unknown table schema
            "SELECT i.id, (SELECT count(*) FROM mystery AS n WHERE n.pat = i.pat) AS c FROM idx AS i",
        ];
        for sql in cases {
            let (out, changed) = rewrite_with_schemas(sql, Some(&schemas));
            assert!(!changed, "must refuse unsafe/cross-type key:\n{sql}\n{out}");
        }
    }

    #[test]
    fn rewrites_exists_with_multi_table_inner_join_correlated_on_second_table() {
        let schemas = standard_schemas();
        let sql = "SELECT i.id, \
                   EXISTS (SELECT 1 FROM encounters AS a \
                           JOIN conditions AS b ON b.encounter_reference = 'Encounter/' || a.id \
                           WHERE b.encounter_reference = i.pat AND a.a = 1) AS hit \
                   FROM idx AS i";
        let (out, changed) = rewrite_with_schemas(sql, Some(&schemas));
        assert!(changed);
        assert_contains_none(&out, &["EXISTS"]);
        assert_contains_all(
            &out,
            &[
                "CROSS JOIN encounters AS a JOIN conditions AS b ON b.encounter_reference = 'Encounter/' || a.id",
                "WHERE b.encounter_reference = \"__sof_o\".\"__sof_c1\" AND a.a = 1",
            ],
        );
        assert_reparses(&out);
    }

    #[test]
    fn preserves_derived_output_column_names_when_unaliased() {
        let schemas = standard_schemas();

        // Ungrouped scalar aggs
        let sql1 = "SELECT i.id, \
                    (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat), \
                    (SELECT sum(n.v) FROM encounters AS n WHERE n.pat = i.pat) \
                    FROM idx AS i";
        let (out1, changed1) = rewrite_with_schemas(sql1, Some(&schemas));
        assert!(changed1);
        assert_contains_all(&out1, &["AS \"count\"", "AS \"sum\""]);
        assert_reparses(&out1);

        // EXISTS + NOT EXISTS + cast of column
        let sql2 = "SELECT i.a::text, \
                    EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = i.pat), \
                    NOT EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = i.pat) \
                    FROM idx AS i";
        let (out2, changed2) = rewrite_with_schemas(sql2, Some(&schemas));
        assert!(changed2);
        assert_contains_all(&out2, &["AS a", "AS \"exists\"", "AS \"?column?\""]);
        assert_reparses(&out2);

        // Grouped scalar agg with unaliased items
        let sql3 = "SELECT i.pat, count(*), \
                    (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) \
                    FROM idx AS i GROUP BY i.pat";
        let (out3, changed3) = rewrite_with_schemas(sql3, Some(&schemas));
        assert!(changed3);
        assert_contains_all(&out3, &["AS pat", "AS \"count\""]);
        assert_reparses(&out3);
    }

    #[test]
    fn resolves_group_by_on_output_alias() {
        let schemas = standard_schemas();
        let sql = "SELECT i.pat AS lbl, count(*) AS n, \
                   (SELECT count(*) FROM encounters AS e WHERE e.pat = i.pat) AS c \
                   FROM idx AS i GROUP BY lbl";
        let (out, changed) = rewrite_with_schemas(sql, Some(&schemas));
        assert!(changed);
        assert_contains_all(&out, &["GROUP BY i.pat", "AS lbl"]);
        assert_contains_none(&out, &["GROUP BY lbl"]);
        assert_reparses(&out);
    }

    #[test]
    fn partial_alias_column_list_preserves_trailing_columns() {
        let schemas = standard_schemas();
        let sql = "WITH c(i2, p) AS (SELECT id, pat, a FROM idx) \
                   SELECT c.*, EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = c.p) AS f \
                   FROM c";
        let (out, changed) = rewrite_with_schemas(sql, Some(&schemas));
        assert!(changed);
        assert_contains_all(&out, &["AS i2", "AS p", "AS a", "AS f"]);
        assert_reparses(&out);

        let sql2 = "SELECT j.*, EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = j.p) AS f \
                    FROM (SELECT id, pat, a FROM idx) AS j(i2, p)";
        let (out2, changed2) = rewrite_with_schemas(sql2, Some(&schemas));
        assert!(changed2);
        assert_contains_all(&out2, &["AS i2", "AS p", "AS a", "AS f"]);
        assert_reparses(&out2);
    }

    #[test]
    fn refuses_duplicate_column_names_under_wildcard() {
        let schemas = standard_schemas();
        let sql = "WITH c AS (SELECT a.id, b.id FROM idx AS a JOIN encounters AS b ON a.pat = b.pat) \
                   SELECT c.*, EXISTS (SELECT 1 FROM conditions AS x WHERE x.encounter_reference = 'x') AS f \
                   FROM c";
        let (out, changed) = rewrite_with_schemas(sql, Some(&schemas));
        assert!(
            !changed,
            "must refuse duplicate columns under wildcard:\n{out}"
        );

        // The same shape with a correlated EXISTS, which only the duplicate
        // names keep from being rewritten: without them it is rewritten.
        let correlated = |cte_columns: &str| {
            let sql = format!(
                "WITH c AS (SELECT {cte_columns} FROM idx AS a JOIN encounters AS b ON a.pat = b.pat) \
                 SELECT c.*, EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = c.p) AS f \
                 FROM c"
            );
            rewrite_with_schemas(&sql, Some(&schemas))
        };
        let (out, changed) = correlated("a.id, b.id, a.pat AS p");
        assert!(
            !changed,
            "must refuse duplicate columns under wildcard:\n{out}"
        );
        let (out, changed) = correlated("a.id, a.pat AS p");
        assert!(changed, "distinct names must still be rewritten:\n{out}");
    }

    #[test]
    fn refuses_fallible_function_not_in_allowlist() {
        let schemas = standard_schemas();
        let sql = "SELECT i.id, (SELECT sum(mod(n.a, n.b)) FROM encounters AS n WHERE n.pat = i.pat) AS s \
                   FROM idx AS i";
        let (out, changed) = rewrite_with_schemas(sql, Some(&schemas));
        assert!(!changed, "must refuse mod() in scalar agg:\n{out}");
    }

    #[test]
    fn grouped_lift_keeps_case_guarded_division_in_final_select() {
        let schemas = standard_schemas();
        let sql = "SELECT i.pat, \
                   CASE WHEN (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) > 0 \
                        THEN 100 / min(i.d) ELSE 0 END AS ratio \
                   FROM idx AS i GROUP BY i.pat";
        let (out, changed) = rewrite_with_schemas(sql, Some(&schemas));
        assert!(changed);
        // `100 / ...` must stay inside `THEN`, NOT be lifted into `__sof_dc_g0`.
        assert_contains_all(
            &out,
            &[
                "min(i.d) AS \"__sof_c1\"",
                "THEN 100 / \"__sof_g\".\"__sof_c1\"",
            ],
        );
        assert_contains_none(&out, &["100 / min(i.d) AS"]);
        assert_reparses(&out);
    }

    #[test]
    fn avoids_collision_with_user_alias_named_like_helper() {
        let schemas = standard_schemas();
        let sql = "SELECT \"__sof_o\".id, \
                   EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = \"__sof_o\".pat) AS hit \
                   FROM idx AS \"__sof_o\"";
        let (out, changed) = rewrite_with_schemas(sql, Some(&schemas));
        assert!(changed);
        assert_contains_all(&out, &["AS \"__sof_o_1\""]);
        assert_reparses(&out);
    }

    #[test]
    fn rejects_unsafe_or_ineligible_subqueries() {
        let schemas = standard_schemas();
        // (why the query must stay as written, SQL)
        let untouched = [
            (
                "uncorrelated scalar subquery: no equi-correlation predicate",
                "SELECT 1 AS step, (SELECT count(*) FROM idx) AS n",
            ),
            (
                "EXISTS over an inner aggregate is always true",
                "SELECT i.id, EXISTS (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS f FROM idx AS i",
            ),
            (
                "EXISTS with a non-equi correlation only: would be a cross join",
                "SELECT i.id, EXISTS (SELECT 1 FROM encounters AS n WHERE n.ts > i.ts) AS f FROM idx AS i",
            ),
            (
                "EXISTS correlated through OR: no top-level AND equi-key",
                "SELECT i.id, EXISTS (SELECT 1 FROM encounters AS n WHERE n.a = i.a OR n.b = i.b) AS f FROM idx AS i",
            ),
            (
                "EXISTS correlated through IS NOT DISTINCT FROM: not an equality",
                "SELECT i.id, EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat IS NOT DISTINCT FROM i.pat) AS f FROM idx AS i",
            ),
            (
                "scalar aggregate with a non-equi mixed predicate",
                "SELECT i.id, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat AND n.ts > i.ts) AS n FROM idx AS i",
            ),
            (
                "scalar aggregate correlated through IS NOT DISTINCT FROM",
                "SELECT i.id, (SELECT count(*) FROM encounters AS n WHERE n.pat IS NOT DISTINCT FROM i.pat) AS c FROM idx AS i",
            ),
            (
                "scalar aggregate with an outer-only predicate in the inner WHERE",
                "SELECT i.id, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat AND i.ok = true) AS n FROM idx AS i",
            ),
            (
                "scalar aggregate whose argument reads an outer column",
                "SELECT i.id, (SELECT sum(n.v + i.a) FROM encounters AS n WHERE n.pat = i.pat) AS s FROM idx AS i",
            ),
            (
                "scalar aggregate over an outer column only",
                "SELECT i.id, (SELECT count(i.a) FROM encounters AS n WHERE n.pat = i.pat) AS s FROM idx AS i",
            ),
            (
                "inner join condition reads an outer column",
                "SELECT i.id, (SELECT count(*) FROM encounters AS n JOIN re AS r ON r.b = i.pat WHERE n.pat = i.pat) AS c FROM idx AS i",
            ),
            (
                "inner alias shadows the outer alias",
                "SELECT e.id, EXISTS (SELECT 1 FROM encounters AS e WHERE e.pat = e.pat) AS f FROM encounters AS e",
            ),
            (
                "unqualified inner column over a relation with unknown columns",
                "SELECT i.id, EXISTS (SELECT 1 FROM unknown_enc WHERE pat = i.pat) AS f FROM idx AS i",
            ),
            (
                "inner GROUP BY",
                "SELECT i.id, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat GROUP BY n.pat) AS n FROM idx AS i",
            ),
            (
                "inner HAVING",
                "SELECT i.id, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat HAVING count(*) > 1) AS c FROM idx AS i",
            ),
            (
                "inner LIMIT",
                "SELECT i.id, EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = i.pat LIMIT 1) AS f FROM idx AS i",
            ),
            (
                "inner OFFSET",
                "SELECT i.id, EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = i.pat OFFSET 1) AS f FROM idx AS i",
            ),
            (
                "inner ORDER BY",
                "SELECT i.id, EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = i.pat ORDER BY n.id) AS f FROM idx AS i",
            ),
            (
                "inner DISTINCT",
                "SELECT i.id, EXISTS (SELECT DISTINCT n.id FROM encounters AS n WHERE n.pat = i.pat) AS f FROM idx AS i",
            ),
            (
                "inner window aggregate",
                "SELECT i.id, (SELECT count(*) OVER () FROM encounters AS n WHERE n.pat = i.pat LIMIT 1) AS c FROM idx AS i",
            ),
            (
                "nested subquery in the inner WHERE",
                "SELECT i.id, EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = i.pat AND EXISTS (SELECT 1 FROM re AS r WHERE r.b = n.pat)) AS f FROM idx AS i",
            ),
            (
                "derived table in the inner FROM",
                "SELECT i.id, EXISTS (SELECT 1 FROM (SELECT * FROM encounters) AS n WHERE n.pat = i.pat) AS f FROM idx AS i",
            ),
            (
                "inner select list is not a bare aggregate (wrapped in COALESCE)",
                "SELECT i.id, (SELECT coalesce(sum(n.v), 0) FROM encounters AS n WHERE n.pat = i.pat) AS s FROM idx AS i",
            ),
            (
                "inner select list is not a bare aggregate (arithmetic on it)",
                "SELECT i.id, (SELECT count(*) + 1 FROM encounters AS n WHERE n.pat = i.pat) AS v FROM idx AS i",
            ),
            (
                "scalar subquery without an aggregate",
                "SELECT i.id, (SELECT n.v FROM encounters AS n WHERE n.pat = i.pat LIMIT 1) AS v FROM idx AS i",
            ),
            (
                "aggregate outside the supported set",
                "SELECT i.id, (SELECT array_agg(n.v) FROM encounters AS n WHERE n.pat = i.pat) AS v FROM idx AS i",
            ),
            (
                "scalar aggregate with a fallible cast on an inner column",
                "SELECT i.id, (SELECT sum(n.v::int) FROM encounters AS n WHERE n.pat = i.pat) AS s FROM idx AS i",
            ),
            (
                "scalar aggregate with a fallible division on inner columns",
                "SELECT i.id, (SELECT sum(n.a / n.b) FROM encounters AS n WHERE n.pat = i.pat) AS s FROM idx AS i",
            ),
            (
                "scalar aggregate with a non-allowlisted function (mod)",
                "SELECT i.id, (SELECT sum(mod(n.a, n.b)) FROM encounters AS n WHERE n.pat = i.pat) AS s FROM idx AS i",
            ),
            (
                "IN (subquery) is not EXISTS: NULLs make it three-valued",
                "SELECT i.id, i.pat IN (SELECT n.pat FROM encounters AS n) AS f FROM idx AS i",
            ),
            (
                "NOT IN (subquery)",
                "SELECT i.id, i.pat NOT IN (SELECT n.pat FROM encounters AS n) AS f FROM idx AS i",
            ),
            (
                "= ANY (subquery)",
                "SELECT i.id, i.pat = ANY (SELECT n.pat FROM encounters AS n WHERE n.a = i.a) AS f FROM idx AS i",
            ),
            (
                "short-circuited CASE branch result",
                "SELECT i.id, CASE WHEN i.ok THEN EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = i.pat) ELSE false END FROM idx AS i",
            ),
            (
                "short-circuited right-hand side of AND",
                "SELECT i.id, i.ok AND EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = i.pat) AS f FROM idx AS i",
            ),
            (
                "EXISTS in WHERE is left to the planner's own semi-join",
                "SELECT i.id FROM idx AS i WHERE EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = i.pat)",
            ),
            (
                "LATERAL subquery in FROM",
                "SELECT i.id, l.c FROM idx AS i, LATERAL (SELECT count(*) AS c FROM encounters AS n WHERE n.pat = i.pat) AS l",
            ),
            (
                "bare wildcard next to a scalar aggregate: would return the helper's columns",
                "SELECT *, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS n FROM idx AS i",
            ),
            (
                "comma-separated outer FROM next to a scalar aggregate",
                "SELECT i.id, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i, re AS r",
            ),
            (
                "EXISTS next to a wildcard over a relation with unknown columns",
                "SELECT i.*, EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = i.pat) AS f FROM unknown_tbl AS i",
            ),
            (
                "outer window function next to EXISTS",
                "SELECT i.id, row_number() OVER (ORDER BY i.id) AS rn, EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = i.pat) AS f FROM idx AS i",
            ),
            (
                "outer aggregate without GROUP BY",
                "SELECT count(*) AS n, EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = 'p1') AS f FROM idx AS i",
            ),
            (
                "grouped query whose correlation key is not a GROUP BY key",
                "SELECT i.a, count(*), (SELECT count(*) FROM re WHERE re.b = i.pat) FROM idx AS i GROUP BY i.a",
            ),
            (
                "grouped query with the subquery inside an outer aggregate",
                "SELECT i.pat, sum((SELECT count(*) FROM encounters AS e WHERE e.pat = i.pat)) AS c FROM idx AS i GROUP BY i.pat",
            ),
            (
                "set operation",
                "SELECT i.id, EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = i.pat) AS f FROM idx AS i UNION ALL SELECT 'z', false",
            ),
            (
                "CTE body with its own WITH",
                "WITH w AS (WITH z AS (SELECT * FROM idx) SELECT z.id, EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = z.pat) AS f FROM z) SELECT * FROM w",
            ),
            (
                "recursive WITH",
                "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 3) SELECT r.x, EXISTS (SELECT 1 FROM t WHERE t.x = r.x) FROM r",
            ),
            (
                "nested WITH shadowing outer CTE with underivable column",
                "WITH a AS (SELECT e.id, e.class_code FROM encounters AS e), b AS (SELECT d.* FROM (WITH a AS (SELECT e.class_code, e.id, (1 + 1)::text FROM encounters AS e) SELECT a.* FROM a) AS d) SELECT b.*, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = b.id) AS hit FROM b",
            ),
            (
                "top-level CTE shadowing leaf schema with underivable column",
                "WITH encounters AS (SELECT e.class_code, e.id, (1 + 1)::text FROM encounters AS e) SELECT encounters.*, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = encounters.id) AS hit FROM encounters",
            ),
            (
                "nullif with mixed int8 and float8 operands promotes to float8",
                "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), o AS (SELECT 9007199254740993 AS k, CAST(1 AS double precision) AS d) SELECT o.k, (SELECT count(*) FROM big AS n WHERE n.k = nullif(o.k, o.d)) AS c FROM o",
            ),
            (
                "coalesce/greatest/least with mixed int8 and float8 operands",
                "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), o AS (SELECT 9007199254740993 AS k, CAST(1 AS double precision) AS d) SELECT o.k, (SELECT count(*) FROM big AS n WHERE n.k = coalesce(o.k, o.d)) AS c FROM o",
            ),
            (
                "qualified wildcard e.* inside function argument next to EXISTS",
                "SELECT e.id, concat_ws(',', e.*) AS j, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = e.id) AS f FROM encounters AS e",
            ),
            (
                "whole-row alias reference next to EXISTS",
                "SELECT e.id, to_jsonb(e) AS j, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = e.id) AS f FROM encounters AS e",
            ),
            (
                "qualified wildcard e.* inside grouped function expression combining subquery",
                "SELECT e.id, concat_ws(',', e.*, (SELECT count(*) FROM conditions AS c WHERE c.encounter_reference = e.id)::text) AS j FROM encounters AS e GROUP BY e.id",
            ),
            (
                "JOIN USING with bare star and EXISTS",
                "SELECT *, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = e.id) AS hit FROM encounters AS e JOIN (SELECT id, 1 AS z FROM encounters) AS e2 USING (id)",
            ),
            (
                "NATURAL JOIN with bare star and EXISTS",
                "SELECT *, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = e.id) AS hit FROM encounters AS e NATURAL JOIN (SELECT id, 1 AS z FROM encounters) AS e2",
            ),
            (
                "RIGHT JOIN USING with bare star and EXISTS",
                "SELECT *, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = e2.id) AS hit FROM (SELECT id, class_code FROM encounters) AS e RIGHT JOIN (SELECT id, 1 AS z FROM encounters) AS e2 USING (id)",
            ),
            (
                "JOIN USING inside CTE with column alias list",
                "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), a AS (SELECT 1 AS j, 2 AS x), b AS (SELECT 1 AS j, CAST(9007199254740993 AS double precision) AS f), d(p, q, r) AS (SELECT * FROM a JOIN b USING (j)) SELECT d.p, (SELECT count(*) FROM big AS n WHERE n.k = d.r) AS c FROM d",
            ),
            (
                "JOIN USING inside derived table with alias column list",
                "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), a AS (SELECT 1 AS j, 2 AS x), b AS (SELECT 1 AS j, CAST(9007199254740993 AS double precision) AS f) SELECT t.p, (SELECT count(*) FROM big AS n WHERE n.k = t.r) AS c FROM (SELECT * FROM a JOIN b USING (j)) AS t(p, q, r)",
            ),
            (
                "bare SQL value keyword current_role colliding with same-named column",
                "WITH c AS (SELECT e.id, e.class_code AS current_role FROM encounters AS e) SELECT current_role, c.current_role, EXISTS (SELECT 1 FROM conditions AS x WHERE x.encounter_reference = c.id) AS hit FROM c",
            ),
            (
                "bare SQL value keyword current_schema colliding with same-named column",
                "WITH c AS (SELECT e.id, e.class_code AS current_schema FROM encounters AS e) SELECT current_schema, c.current_schema, EXISTS (SELECT 1 FROM conditions AS x WHERE x.encounter_reference = c.id) AS hit FROM c",
            ),
            (
                "bare SQL value keyword user",
                "WITH c AS (SELECT e.id, e.class_code AS \"user\" FROM encounters AS e) SELECT user, c.\"user\", EXISTS (SELECT 1 FROM conditions AS x WHERE x.encounter_reference = c.id) AS hit FROM c",
            ),
            (
                "GROUP BY ordinal pointing to integer literal",
                "SELECT e.class_code, 3 AS z, count(*) AS n, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c FROM encounters AS e GROUP BY 1, 2",
            ),
            (
                "GROUP BY alias of integer literal",
                "SELECT e.class_code, 4 AS z, count(*) AS n, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c FROM encounters AS e GROUP BY e.class_code, z",
            ),
            (
                "GROUP BY alias of string literal",
                "SELECT e.class_code, 'all' AS scope, count(*) AS n, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c FROM encounters AS e GROUP BY e.class_code, scope",
            ),
            (
                "GROUP BY parenthesized alias",
                "SELECT e.class_code AS k, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c FROM encounters AS e GROUP BY (k)",
            ),
            (
                "GROUP BY parenthesized ordinal",
                "SELECT e.class_code AS k, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c FROM encounters AS e GROUP BY (1)",
            ),
            (
                "GROUP BY ordinal pointing to cast expression",
                "SELECT e.class_code::text AS k, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c FROM encounters AS e GROUP BY 1",
            ),
            (
                "GROUP BY ordinal pointing to function expression",
                "SELECT lower(e.class_code) AS k, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c FROM encounters AS e GROUP BY 1",
            ),
            (
                "GROUP BY ROLLUP",
                "SELECT e.class_code, e.id, count(*) AS n, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c FROM encounters AS e GROUP BY e.class_code, ROLLUP (e.id)",
            ),
            (
                "ORDER BY parenthesized alias",
                "SELECT e.id, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = e.id) AS hit FROM encounters AS e ORDER BY (hit) DESC, e.id",
            ),
            (
                "ORDER BY parenthesized ordinal",
                "SELECT e.id, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = e.id) AS hit FROM encounters AS e ORDER BY (1) DESC",
            ),
            (
                "ORDER BY ordinal with wildcard projection",
                "SELECT e.*, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = e.id) AS hit FROM encounters AS e ORDER BY 1",
            ),
            (
                "ORDER BY window function",
                "SELECT e.id, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = e.id) AS hit FROM encounters AS e ORDER BY row_number() OVER (ORDER BY e.id DESC)",
            ),
            (
                "unaliased boolean literal in EXISTS projection (PG14 bool vs PG16 ?column?)",
                "SELECT true, false, e.id, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = e.id) AS hit FROM encounters AS e",
            ),
            (
                "unaliased boolean literal in ungrouped scalar agg projection",
                "SELECT true, e.id, (SELECT count(*) FROM conditions AS c WHERE c.encounter_reference = e.id) AS cnt FROM encounters AS e",
            ),
            (
                "unaliased boolean literal in grouped projection",
                "SELECT true, e.class_code, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS cnt FROM encounters AS e GROUP BY e.class_code",
            ),
            (
                "unaliased DATE / INTERVAL / TIMESTAMP literals",
                "SELECT DATE '2020-01-01', INTERVAL '1 day', e.id, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = e.id) AS hit FROM encounters AS e",
            ),
            (
                "SRF jsonb_path_query in EXISTS select list",
                "SELECT e.id, EXISTS (SELECT jsonb_path_query('[]'::jsonb, '$[*]') FROM conditions AS c WHERE c.encounter_reference = e.id) AS hit FROM encounters AS e",
            ),
            (
                "DISTINCT ON with ungrouped scalar aggregate",
                "SELECT DISTINCT ON (e.class_code) e.class_code, e.id, (SELECT count(*) FROM conditions AS c WHERE c.encounter_reference = e.id) AS cnt FROM encounters AS e ORDER BY e.class_code, e.id DESC",
            ),
            (
                "FETCH FIRST WITH TIES",
                "SELECT e.class_code, e.id, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = e.id) AS hit FROM encounters AS e ORDER BY e.class_code FETCH FIRST 1 ROWS WITH TIES",
            ),
            (
                "volatile random() in grouped projection",
                "SELECT e.class_code, random() AS r, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c FROM encounters AS e GROUP BY e.class_code",
            ),
            (
                "row-constructor tuple correlation",
                "SELECT e.id, EXISTS (SELECT 1 FROM encounters AS n WHERE (n.subject_reference, n.class_code) = (e.subject_reference, e.class_code)) AS hit FROM encounters AS e",
            ),
            // F1: polymorphic functions whose PG return type depends on argument types
            (
                "length(lseg) returns float8, not integer (T1)",
                "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                      o AS (SELECT 1 AS id, length('((0,0),(9007199254740993,0))'::lseg) AS d) \
                 SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.d) AS c FROM o",
            ),
            (
                "length(path) returns float8, not integer (T1b)",
                "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                      o AS (SELECT 1 AS id, length(CAST('[(0,0),(9007199254740993,0)]' AS path)) AS d) \
                 SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.d) AS c FROM o",
            ),
            (
                "max(length(lseg)) grouped (T1c)",
                "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                      o AS (SELECT 1 AS id, max(length('((0,0),(9007199254740993,0))'::lseg)) AS d) \
                 SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.d) AS c FROM o",
            ),
            (
                "greatest(length(lseg), 1) with sum (T1d)",
                "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                      o AS (SELECT 1 AS id, greatest(length('((0,0),(9007199254740993,0))'::lseg), 1) AS d) \
                 SELECT o.id, (SELECT sum(n.k) FROM big AS n WHERE n.k = o.d) AS c FROM o",
            ),
            (
                "CASE over length(lseg) and integer (T16)",
                "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                      o AS (SELECT 1 AS id, CASE WHEN true THEN length('((0,0),(9007199254740993,0))'::lseg) ELSE 0 END AS d) \
                 SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.d) AS c FROM o",
            ),
            (
                "length(lseg) over view relation in outer CTE (T17b)",
                "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                      o AS (SELECT e.id, length(CAST('((0,0),(9007199254740993,0))' AS lseg)) AS d FROM encounters AS e) \
                 SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.d) AS c FROM o",
            ),
            (
                "lower(tsrange) vs lower(tstzrange) (T18)",
                "WITH a(k) AS (SELECT lower(CAST('[2021-03-14 02:30,2021-03-15 00:00)' AS tsrange)) \
                               UNION ALL \
                               SELECT lower(CAST('[2021-03-14 03:30,2021-03-15 00:00)' AS tsrange))), \
                      o AS (SELECT 1 AS id, lower(CAST('[2021-03-14 03:30-04,2021-03-15 00:00-04)' AS tstzrange)) AS d) \
                 SELECT o.id, (SELECT count(*) FROM a AS n WHERE n.k = o.d) AS c FROM o",
            ),
            (
                "grouped scalar agg keyed by length(lseg) (T19)",
                "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                      o AS (SELECT e.id, length(CAST('((0,0),(9007199254740993,0))' AS lseg)) AS d FROM encounters AS e) \
                 SELECT o.d, count(*) AS n, (SELECT count(*) FROM big AS b WHERE b.k = o.d) AS c FROM o GROUP BY o.d",
            ),
            (
                "scalar subquery column over length(lseg) (U22)",
                "WITH big(k) AS (VALUES (9007199254740992), (9007199254740993)), \
                      o AS (SELECT 1 AS id, (SELECT length(CAST('((0,0),(9007199254740993,0))' AS lseg))) AS d) \
                 SELECT o.id, (SELECT count(*) FROM big AS n WHERE n.k = o.d) AS c FROM o",
            ),
            (
                "btrim(bytea, bytea) returns bytea, not text",
                "WITH a(k) AS (SELECT btrim(CAST('\\x00ab00' AS bytea), CAST('\\x00' AS bytea))), \
                      o AS (SELECT 1 AS id, btrim(CAST('\\x00ab' AS bytea), CAST('\\x00' AS bytea)) AS d) \
                 SELECT o.id, (SELECT count(*) FROM a AS n WHERE n.k = o.d) AS c FROM o",
            ),
            (
                "TRIM(bytea) returns bytea, not text",
                "WITH a(k) AS (SELECT TRIM(BOTH CAST('\\x00' AS bytea) FROM CAST('\\x00ab00' AS bytea))), \
                      o AS (SELECT 1 AS id, TRIM(BOTH CAST('\\x00' AS bytea) FROM CAST('\\x00ab' AS bytea)) AS d) \
                 SELECT o.id, (SELECT count(*) FROM a AS n WHERE n.k = o.d) AS c FROM o",
            ),
            // F2: order-sensitive aggregates without provably order-invariant ordering
            (
                "string_agg without ORDER BY or DISTINCT (O9)",
                "SELECT e.id, (SELECT string_agg(c.code_display, ',') FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS s FROM encounters AS e",
            ),
            (
                "string_agg ORDER BY non-value column with ties (O10)",
                "SELECT e.id, (SELECT string_agg(c.id, ',' ORDER BY c.code_display) FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS s FROM encounters AS e",
            ),
            (
                "string_agg with non-literal separator",
                "SELECT e.id, (SELECT string_agg(c.id, c.code_display ORDER BY c.id) FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS s FROM encounters AS e",
            ),
            (
                "json_agg in scalar subquery",
                "SELECT e.id, (SELECT json_agg(c.id) FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS s FROM encounters AS e",
            ),
            (
                "jsonb_agg in scalar subquery",
                "SELECT e.id, (SELECT jsonb_agg(c.id) FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS s FROM encounters AS e",
            ),
            (
                "outer grouped string_agg",
                "SELECT e.class_code, string_agg(e.id, ',') AS ids, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c FROM encounters AS e GROUP BY e.class_code",
            ),
            (
                "outer grouped array_agg",
                "SELECT e.class_code, array_agg(e.id) AS ids, (SELECT count(*) FROM encounters AS x WHERE x.class_code = e.class_code) AS c FROM encounters AS e GROUP BY e.class_code",
            ),
            // F3: float sum / avg depend on input arrival order
            (
                "sum over double precision (F3)",
                "WITH x AS (SELECT n.pat AS k, CAST(n.vn AS double precision) AS v FROM encounters AS n) \
                 SELECT i.id, (SELECT sum(x.v) FROM x WHERE x.k = i.pat) AS s FROM idx AS i ORDER BY i.id",
            ),
            (
                "avg over double precision (F3)",
                "WITH x AS (SELECT n.pat AS k, CAST(n.vn AS double precision) AS v FROM encounters AS n) \
                 SELECT i.id, (SELECT avg(x.v) FROM x WHERE x.k = i.pat) AS s FROM idx AS i ORDER BY i.id",
            ),
            (
                "sum over real (F3)",
                "WITH x AS (SELECT n.pat AS k, CAST(n.vn AS real) AS r FROM encounters AS n) \
                 SELECT i.id, (SELECT sum(x.r) FROM x WHERE x.k = i.pat) AS s FROM idx AS i ORDER BY i.id",
            ),
            (
                "avg over real (F3)",
                "WITH x AS (SELECT n.pat AS k, CAST(n.vn AS real) AS r FROM encounters AS n) \
                 SELECT i.id, (SELECT avg(x.r) FROM x WHERE x.k = i.pat) AS s FROM idx AS i ORDER BY i.id",
            ),
            // F3b: min / max over numeric print equal values differently (5.0 vs 5.00)
            (
                "min over numeric column (F3b)",
                "SELECT i.id, (SELECT min(n.vn) FROM encounters AS n WHERE n.pat = i.pat) AS m FROM idx AS i ORDER BY i.id",
            ),
            (
                "max over numeric column (F3b)",
                "SELECT i.id, (SELECT max(n.vn) FROM encounters AS n WHERE n.pat = i.pat) AS m FROM idx AS i ORDER BY i.id",
            ),
            (
                "min over CAST AS numeric (F3b)",
                "WITH x AS (SELECT n.pat AS k, CAST(n.v AS numeric) AS v FROM encounters AS n) \
                 SELECT i.id, (SELECT min(x.v) FROM x WHERE x.k = i.pat) AS m FROM idx AS i ORDER BY i.id",
            ),
            // F4: outer LIMIT / OFFSET / FETCH and order-sensitive CTE consumers
            (
                "outer EXISTS with LIMIT (F4)",
                "SELECT e.id, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS hit \
                 FROM encounters AS e WHERE e.class_code = 'AMB' LIMIT 3",
            ),
            (
                "outer scalar count with LIMIT (F4)",
                "SELECT e.id, (SELECT count(*) FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS n \
                 FROM encounters AS e LIMIT 5",
            ),
            (
                "outer grouped scalar count with LIMIT (F4)",
                "SELECT e.subject_reference, count(*) AS n, \
                        (SELECT count(*) FROM encounters AS x WHERE x.subject_reference = e.subject_reference) AS c \
                 FROM encounters AS e GROUP BY e.subject_reference LIMIT 5",
            ),
            (
                "outer EXISTS with OFFSET (F4)",
                "SELECT e.id, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS hit \
                 FROM encounters AS e OFFSET 1",
            ),
            (
                "outer EXISTS with FETCH FIRST (F4)",
                "SELECT e.id, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS hit \
                 FROM encounters AS e ORDER BY e.class_code FETCH FIRST 3 ROWS ONLY",
            ),
            (
                "CTE rewritten unit consumed by LIMIT (F4)",
                "WITH f AS (SELECT e.id, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS hit FROM encounters AS e) \
                 SELECT f.id, f.hit FROM f LIMIT 3",
            ),
            (
                "CTE rewritten unit consumed by row_number() OVER () (F4)",
                "WITH f AS (SELECT e.id, EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS hit FROM encounters AS e) \
                 SELECT row_number() OVER () AS rn, f.id, f.hit FROM f",
            ),
            // F5: COLLATE anywhere inside an expression (including casts, fixed-Text functions, and multi-hop CTEs)
            (
                "concat(col COLLATE) then string_agg(DISTINCT) (F5 N1)",
                "WITH v AS (SELECT c.encounter_reference AS er, concat(c.code_display COLLATE \"C\") AS cd FROM conditions AS c) \
                 SELECT e.id, (SELECT string_agg(DISTINCT v.cd, ',') FROM v WHERE v.er = 'Encounter/' || e.id) AS s FROM encounters AS e ORDER BY e.id",
            ),
            (
                "CAST(col COLLATE AS text) then string_agg(DISTINCT) (F5 N2)",
                "WITH v AS (SELECT c.encounter_reference AS er, CAST(c.code_display COLLATE \"C\" AS text) AS cd FROM conditions AS c) \
                 SELECT e.id, (SELECT string_agg(DISTINCT v.cd, ',') FROM v WHERE v.er = 'Encounter/' || e.id) AS s FROM encounters AS e ORDER BY e.id",
            ),
            (
                "(col COLLATE) || '' then string_agg(DISTINCT) (F5 N3)",
                "WITH v AS (SELECT c.encounter_reference AS er, (c.code_display COLLATE \"C\") || '' AS cd FROM conditions AS c) \
                 SELECT e.id, (SELECT string_agg(DISTINCT v.cd, ',') FROM v WHERE v.er = 'Encounter/' || e.id) AS s FROM encounters AS e ORDER BY e.id",
            ),
            (
                "concat(col COLLATE) then max (F5 N4)",
                "WITH v AS (SELECT c.encounter_reference AS er, concat(c.code_display COLLATE \"C\") AS cd FROM conditions AS c) \
                 SELECT e.id, (SELECT max(v.cd) FROM v WHERE v.er = 'Encounter/' || e.id) AS s FROM encounters AS e ORDER BY e.id",
            ),
            (
                "split_part(col COLLATE) then ordered string_agg (F5 N5)",
                "WITH v AS (SELECT c.encounter_reference AS er, split_part(c.code_display COLLATE \"C\", '|', 1) AS cd FROM conditions AS c) \
                 SELECT e.id, (SELECT string_agg(v.cd, ',' ORDER BY v.cd) FROM v WHERE v.er = 'Encounter/' || e.id) AS s FROM encounters AS e ORDER BY e.id",
            ),
            (
                "inner concat(col COLLATE) in string_agg(DISTINCT) (F5 N6)",
                "SELECT e.id, (SELECT string_agg(DISTINCT concat(c.code_display COLLATE \"C\"), ',') FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS s \
                 FROM encounters AS e ORDER BY e.id",
            ),
            (
                "concat_ws(col COLLATE) then min (F5 N7)",
                "WITH v AS (SELECT c.encounter_reference AS er, concat_ws('', c.code_display COLLATE \"C\") AS cd FROM conditions AS c) \
                 SELECT e.id, (SELECT min(v.cd) FROM v WHERE v.er = 'Encounter/' || e.id) AS s FROM encounters AS e ORDER BY e.id",
            ),
            (
                "plain col COLLATE then string_agg(DISTINCT) (F5 N9)",
                "WITH v AS (SELECT c.encounter_reference AS er, c.code_display COLLATE \"C\" AS cd FROM conditions AS c) \
                 SELECT e.id, (SELECT string_agg(DISTINCT v.cd, ',') FROM v WHERE v.er = 'Encounter/' || e.id) AS s FROM encounters AS e ORDER BY e.id",
            ),
            (
                "concat(col COLLATE) as join key (F5 N10)",
                "WITH v AS (SELECT concat(c.code_display COLLATE \"C\") AS cd FROM conditions AS c) \
                 SELECT e.id, (SELECT count(*) FROM v WHERE v.cd = e.reason_display) AS n FROM encounters AS e ORDER BY e.id",
            ),
            (
                "multi-hop CTE CAST(v1.cd AS text) after COLLATE (F5)",
                "WITH v1 AS (SELECT c.encounter_reference AS er, c.code_display COLLATE \"C\" AS cd FROM conditions AS c), \
                      v2 AS (SELECT v1.er, CAST(v1.cd AS text) AS cd2 FROM v1) \
                 SELECT e.id, (SELECT string_agg(DISTINCT v2.cd2, ',') FROM v2 WHERE v2.er = 'Encounter/' || e.id) AS s FROM encounters AS e ORDER BY e.id",
            ),
            (
                "multi-hop CTE concat(v1.cd) after COLLATE (F5)",
                "WITH v1 AS (SELECT c.encounter_reference AS er, c.code_display COLLATE \"C\" AS cd FROM conditions AS c), \
                      v2 AS (SELECT v1.er, concat(v1.cd) AS cd2 FROM v1) \
                 SELECT e.id, (SELECT string_agg(DISTINCT v2.cd2, ',') FROM v2 WHERE v2.er = 'Encounter/' || e.id) AS s FROM encounters AS e ORDER BY e.id",
            ),
            // Multi-hop COLLATE laundering through unlisted functions (`left`) and outer DISTINCT/GROUP BY
            (
                "multi-hop CTE left(x.cd, 1000) then CAST after COLLATE (H11)",
                "WITH x AS (SELECT c.encounter_reference AS er, c.code_display COLLATE \"C\" AS cd FROM conditions AS c), \
                      y AS (SELECT x.er, left(x.cd, 1000) AS cd FROM x), \
                      v AS (SELECT y.er, CAST(y.cd AS text) AS cd FROM y) \
                 SELECT e.id, (SELECT min(v.cd) FROM v WHERE v.er = 'Encounter/' || e.id) AS s FROM encounters AS e ORDER BY e.id",
            ),
            (
                "outer SELECT DISTINCT over collated column with EXISTS",
                "WITH v AS (SELECT c.encounter_reference AS er, c.code_display COLLATE \"C\" AS cd FROM conditions AS c) \
                 SELECT DISTINCT v.cd, EXISTS (SELECT 1 FROM encounters AS e WHERE 'Encounter/' || e.id = v.er) AS hit FROM v",
            ),
            // F6: DISTINCT inside sum/avg/count over numeric (equal values with different scales such as 5.0 vs 5.00)
            (
                "sum(DISTINCT numeric) inner scalar aggregate (F6)",
                "SELECT i.id, (SELECT sum(DISTINCT n.vn) FROM encounters AS n WHERE n.pat = i.pat) AS s FROM idx AS i ORDER BY i.id",
            ),
            (
                "avg(DISTINCT numeric) inner scalar aggregate (F6)",
                "SELECT i.id, (SELECT avg(DISTINCT n.vn) FROM encounters AS n WHERE n.pat = i.pat) AS a FROM idx AS i ORDER BY i.id",
            ),
            (
                "count(DISTINCT numeric) inner scalar aggregate (F6)",
                "SELECT i.id, (SELECT count(DISTINCT n.vn) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i ORDER BY i.id",
            ),
            (
                "sum(DISTINCT numeric) in outer grouped SELECT (F6)",
                "SELECT i.pat, sum(DISTINCT i.f) AS s, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i GROUP BY i.pat",
            ),
            (
                "avg(DISTINCT numeric) in outer grouped SELECT (F6)",
                "SELECT i.pat, avg(DISTINCT i.f) AS a, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i GROUP BY i.pat",
            ),
            (
                "count(DISTINCT numeric) in outer grouped SELECT (F6)",
                "SELECT i.pat, count(DISTINCT i.f) AS d, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i GROUP BY i.pat",
            ),
            (
                "sum(DISTINCT numeric) in downstream CTE consumer (F6)",
                "WITH f AS (SELECT i.pat, i.f, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i) \
                 SELECT sum(DISTINCT f.f), sum(f.c) FROM f",
            ),
            (
                "bool_and(DISTINCT boolean) in outer grouped SELECT",
                "SELECT i.pat, bool_and(DISTINCT i.ok) AS b, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i GROUP BY i.pat",
            ),
            // Unrecognized / order-sensitive aggregates everywhere (inner, outer grouped, downstream consumer)
            (
                "inner percentile_cont WITHIN GROUP",
                "SELECT i.id, (SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY n.v) FROM encounters AS n WHERE n.pat = i.pat) AS p FROM idx AS i",
            ),
            (
                "inner mode() WITHIN GROUP",
                "SELECT i.id, (SELECT mode() WITHIN GROUP (ORDER BY n.class_code) FROM encounters AS n WHERE n.pat = i.pat) AS m FROM idx AS i",
            ),
            (
                "inner json_object_agg",
                "SELECT i.id, (SELECT json_object_agg(n.id, n.class_code) FROM encounters AS n WHERE n.pat = i.pat) AS j FROM idx AS i",
            ),
            (
                "inner jsonb_object_agg",
                "SELECT i.id, (SELECT jsonb_object_agg(n.id, n.class_code) FROM encounters AS n WHERE n.pat = i.pat) AS j FROM idx AS i",
            ),
            (
                "inner bit_and",
                "SELECT i.id, (SELECT bit_and(n.v) FROM encounters AS n WHERE n.pat = i.pat) AS b FROM idx AS i",
            ),
            (
                "inner bit_or",
                "SELECT i.id, (SELECT bit_or(n.v) FROM encounters AS n WHERE n.pat = i.pat) AS b FROM idx AS i",
            ),
            (
                "inner any_value",
                "SELECT i.id, (SELECT any_value(n.class_code) FROM encounters AS n WHERE n.pat = i.pat) AS a FROM idx AS i",
            ),
            (
                "inner user-defined aggregate",
                "SELECT i.id, (SELECT custom_first_agg(n.id) FROM encounters AS n WHERE n.pat = i.pat) AS u FROM idx AS i",
            ),
            (
                "inner sum with aggregate ORDER BY (O2)",
                "SELECT i.id, (SELECT sum(n.v ORDER BY n.id) FROM encounters AS n WHERE n.pat = i.pat) AS s FROM idx AS i",
            ),
            (
                "inner min with aggregate ORDER BY (O5)",
                "SELECT i.id, (SELECT min(n.class_code ORDER BY n.v) FROM encounters AS n WHERE n.pat = i.pat) AS m FROM idx AS i",
            ),
            (
                "outer grouped percentile_cont WITHIN GROUP",
                "SELECT i.pat, percentile_cont(0.5) WITHIN GROUP (ORDER BY i.a) AS p, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i GROUP BY i.pat",
            ),
            (
                "outer grouped mode() WITHIN GROUP",
                "SELECT i.pat, mode() WITHIN GROUP (ORDER BY i.id) AS m, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i GROUP BY i.pat",
            ),
            (
                "outer grouped json_object_agg",
                "SELECT i.pat, json_object_agg(i.id, i.a) AS j, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i GROUP BY i.pat",
            ),
            (
                "outer grouped bit_and",
                "SELECT i.pat, bit_and(i.a) AS b, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i GROUP BY i.pat",
            ),
            (
                "outer grouped bit_or",
                "SELECT i.pat, bit_or(i.a) AS b, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i GROUP BY i.pat",
            ),
            (
                "outer grouped user-defined aggregate",
                "SELECT i.pat, custom_first_agg(i.id) AS u, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i GROUP BY i.pat",
            ),
            (
                "outer grouped float8 sum",
                "SELECT i.pat, sum(CAST(i.f AS double precision)) AS s, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i GROUP BY i.pat",
            ),
            (
                "outer grouped numeric min",
                "SELECT i.pat, min(i.f) AS m, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i GROUP BY i.pat",
            ),
            (
                "outer grouped HAVING float8 sum",
                "SELECT i.pat, count(*) AS n, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i GROUP BY i.pat HAVING sum(CAST(i.f AS double precision)) > 0",
            ),
            (
                "outer grouped on numeric key",
                "SELECT i.pat, i.f, count(*) AS n, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i GROUP BY i.pat, i.f",
            ),
            (
                "outer SELECT DISTINCT over numeric column",
                "SELECT DISTINCT i.f, EXISTS (SELECT 1 FROM encounters AS n WHERE n.pat = i.pat) AS hit FROM idx AS i",
            ),
            (
                "downstream CTE consumer sum(float8) (C00)",
                "WITH f AS (SELECT i.pat, i.a, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i) \
                 SELECT sum(CAST(f.a AS double precision)), sum(f.c) FROM f",
            ),
            (
                "downstream CTE consumer avg(float8) (C01)",
                "WITH f AS (SELECT i.pat, i.a, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i) \
                 SELECT avg(CAST(f.a AS double precision)), sum(f.c) FROM f",
            ),
            (
                "downstream CTE consumer string_agg with non-covering ORDER BY (C02)",
                "WITH f AS (SELECT i.id, i.pat, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i) \
                 SELECT string_agg(f.id, ',' ORDER BY f.c) FROM f",
            ),
            (
                "downstream CTE consumer any_value (C03)",
                "WITH f AS (SELECT i.id, i.pat, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i) \
                 SELECT any_value(f.id), sum(f.c) FROM f",
            ),
            (
                "downstream CTE consumer percentile_cont (C04)",
                "WITH f AS (SELECT i.a, i.pat, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i) \
                 SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY f.a), sum(f.c) FROM f",
            ),
            (
                "downstream CTE consumer mode() (C05)",
                "WITH f AS (SELECT i.id, i.pat, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i) \
                 SELECT mode() WITHIN GROUP (ORDER BY f.id), sum(f.c) FROM f",
            ),
            (
                "downstream CTE consumer bit_and/bit_or (C09)",
                "WITH f AS (SELECT i.a, i.pat, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i) \
                 SELECT bit_and(f.a), bit_or(f.a), sum(f.c) FROM f",
            ),
            (
                "downstream CTE consumer user-defined aggregate (C11)",
                "WITH f AS (SELECT i.id, i.pat, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i) \
                 SELECT custom_first_agg(f.id), sum(f.c) FROM f",
            ),
            (
                "downstream CTE consumer variance/stddev (C16/C17)",
                "WITH f AS (SELECT i.a, i.pat, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i) \
                 SELECT variance(CAST(f.a AS double precision)), stddev(CAST(f.a AS double precision)) FROM f",
            ),
            (
                "downstream CTE consumer min/max over numeric (C18/C19)",
                "WITH f AS (SELECT i.f, i.pat, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i) \
                 SELECT min(f.f), max(f.f), sum(f.c) FROM f",
            ),
            (
                "downstream CTE consumer ARRAY(SELECT ...) (D09)",
                "WITH f AS (SELECT i.id, i.pat, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i) \
                 SELECT array_to_string(ARRAY(SELECT f.id FROM f WHERE f.c > 0), ',')",
            ),
            (
                "downstream CTE consumer SELECT DISTINCT numeric",
                "WITH f AS (SELECT i.f, i.pat, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i) \
                 SELECT DISTINCT f.f FROM f",
            ),
            // DISTINCT ON anywhere in query (upstream CTE, downstream CTE, derived table, main query)
            (
                "DISTINCT ON in upstream CTE",
                "WITH d AS (SELECT DISTINCT ON (e.pat) e.id, e.pat FROM encounters AS e ORDER BY e.pat, e.id) \
                 SELECT d.id, (SELECT count(*) FROM conditions AS c WHERE c.encounter_reference = d.id) AS cnt FROM d",
            ),
            (
                "DISTINCT ON in downstream CTE (D01)",
                "WITH f AS (SELECT i.id, i.pat, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i), \
                      g AS (SELECT DISTINCT ON (f.c) f.c, f.id FROM f ORDER BY f.c) \
                 SELECT g.c, g.id FROM g ORDER BY g.c",
            ),
            (
                "DISTINCT ON in main query reading CTE (D00)",
                "WITH f AS (SELECT i.id, i.pat, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i) \
                 SELECT DISTINCT ON (f.c) f.c, f.id FROM f ORDER BY f.c",
            ),
            (
                "DISTINCT ON in derived table",
                "SELECT sub.id, (SELECT count(*) FROM conditions AS c WHERE c.encounter_reference = sub.id) AS cnt \
                 FROM (SELECT DISTINCT ON (e.pat) e.id, e.pat FROM encounters AS e ORDER BY e.pat, e.id) AS sub",
            ),
            // Fix7 Finding 1: same-named output alias shadowing unsafe input column in GROUP BY
            (
                "downstream GROUP BY same-named alias shadowing numeric input column (fix7 F1)",
                "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                      b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                      x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
                 SELECT CAST(v AS TEXT) AS v, n FROM x GROUP BY v, n HAVING CAST(v AS TEXT) = '5.0' OR count(*) > 10",
            ),
            (
                "outer grouped GROUP BY same-named alias shadowing numeric input column (fix7 F1)",
                "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                      b (k) AS (VALUES (1), (2)) \
                 SELECT CAST(v AS TEXT) AS v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a GROUP BY v",
            ),
            // Fix7 Finding 2: parenthesized GROUP BY ordinal and GROUP BY ordinal with wildcards
            (
                "downstream GROUP BY (1) parenthesized ordinal (fix7 F2 pair 1)",
                "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                      b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                      x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
                 SELECT v, n FROM x GROUP BY (1), n HAVING CAST(v AS TEXT) = '5.0' OR count(*) > 10",
            ),
            (
                "downstream GROUP BY ordinal with wildcard projection (fix7 F2 pair 2)",
                "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                      b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                      x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
                 SELECT x.*, 1 AS a FROM (SELECT n, v FROM x) AS x GROUP BY x.n, 2 HAVING CAST(v AS TEXT) = '5.0' OR count(*) > 10",
            ),
            // Fix7 Finding 3: outer SELECT DISTINCT over non-hash-safe type on ungrouped scalar pass
            (
                "outer SELECT DISTINCT numeric with ungrouped scalar count (fix7 F3 pair 1)",
                "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                      b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)) \
                 SELECT DISTINCT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a",
            ),
            (
                "CTE SELECT DISTINCT numeric with ungrouped scalar count (fix7 F3 pair 2)",
                "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                      b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                      y AS MATERIALIZED (SELECT DISTINCT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
                 SELECT CAST(v AS TEXT), n FROM y WHERE CAST(v AS TEXT) = '5.0'",
            ),
            // Fix7 Finding 4: INTERSECT / EXCEPT in any form (ALL or DISTINCT)
            (
                "downstream EXCEPT ALL (fix7 F4 pair 1)",
                "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                      b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                      x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
                 SELECT v, n FROM x EXCEPT ALL SELECT 5.0000, 1",
            ),
            (
                "downstream INTERSECT ALL (fix7 F4 pair 2)",
                "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), \
                      b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                      x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
                 SELECT v, n FROM x INTERSECT ALL VALUES (5.0000, 1), (2.0, 1), (7.0, 1)",
            ),
            (
                "downstream EXCEPT DISTINCT over integers (fix7 F4 strict)",
                "WITH a (k) AS (VALUES (1), (2)), \
                      b (k) AS (VALUES (1), (2)), \
                      x AS (SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
                 SELECT k, n FROM x EXCEPT SELECT 1, 1",
            ),
            (
                "downstream INTERSECT DISTINCT over integers (fix7 F4 strict)",
                "WITH a (k) AS (VALUES (1), (2)), \
                      b (k) AS (VALUES (1), (2)), \
                      x AS (SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
                 SELECT k, n FROM x INTERSECT SELECT 1, 1",
            ),
            // Fix7 Finding 5: unquoted non-ASCII identifiers (Ä vs ä, Kelvin sign K vs k)
            (
                "unquoted non-ASCII columns Ä/ä in EXISTS (fix7 F5 pair 1)",
                "WITH a (k, Ä, ä) AS (VALUES (1, 10, 20)), b (k) AS (VALUES (20)) \
                 SELECT a.Ä AS x, EXISTS (SELECT 1 FROM b WHERE b.k = a.ä) AS hit FROM a ORDER BY a.k",
            ),
            (
                "unquoted non-ASCII columns Ä/ä both projected (fix7 F5 pair 2)",
                "WITH a (k, Ä, ä) AS (VALUES (1, 10, 20)), b (k) AS (VALUES (1)) \
                 SELECT a.Ä AS x, a.ä AS y, EXISTS (SELECT 1 FROM b WHERE b.k = a.k) AS hit FROM a",
            ),
            (
                "unquoted non-ASCII columns Ä/ä mixed types (fix7 F5 pair 3)",
                "WITH a (k, Ä, ä) AS (VALUES (1, 10, 'abc')), b (k) AS (VALUES (1)) \
                 SELECT a.Ä AS x, a.ä AS y, EXISTS (SELECT 1 FROM b WHERE b.k = a.k) AS hit FROM a",
            ),
            (
                "unquoted non-ASCII column in ORDER BY (fix7 F5 pair 4)",
                "WITH a (k, Ä, ä) AS (VALUES (1, 10, 20), (2, 20, 10)), b (k) AS (VALUES (1)) \
                 SELECT a.Ä AS x, EXISTS (SELECT 1 FROM b WHERE b.k = a.k) AS hit FROM a ORDER BY a.ä",
            ),
            (
                "unquoted Kelvin sign K vs k (fix7 F5)",
                "WITH a (k, \u{212A}) AS (VALUES (1, 20)), b (k) AS (VALUES (20)) \
                 SELECT a.k AS x, EXISTS (SELECT 1 FROM b WHERE b.k = a.\u{212A}) AS hit FROM a",
            ),
            (
                "unquoted non-ASCII projection alias (fix7 F5)",
                "WITH a (k) AS (VALUES (1)), b (k) AS (VALUES (1)) \
                 SELECT a.k AS Ä, EXISTS (SELECT 1 FROM b WHERE b.k = a.k) AS hit FROM a",
            ),
            // Fix8 Item 1: identifiers exceeding PostgreSQL's 63-byte NAMEDATALEN - 1 limit
            (
                "64-byte ASCII table alias truncation on scalar count (fix8 item1 pair 1)",
                "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
                 SELECT zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx.k, \
                        (SELECT count(*) FROM b AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz \
                         WHERE zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz.k = zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx.k) AS n \
                 FROM a AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx ORDER BY 1",
            ),
            (
                "64-byte ASCII table alias truncation on EXISTS (fix8 item1 pair 2)",
                "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
                 SELECT zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx.k, \
                        EXISTS (SELECT 1 FROM b AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz \
                                WHERE zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz.k = zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx.k) AS hit \
                 FROM a AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx ORDER BY 1",
            ),
            (
                "64-byte ASCII output alias truncation in ORDER BY (fix8 item1 pair 3)",
                "WITH a (k, zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz) AS (VALUES (1, 20), (2, 10)), b (k) AS (VALUES (1)) \
                 SELECT a.k AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx, \
                        EXISTS (SELECT 1 FROM b WHERE b.k = a.k) AS hit \
                 FROM a ORDER BY zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
            ),
            (
                "64-byte ASCII column alias truncation in GROUP BY (fix8 item1 pair 4)",
                "WITH a (k, zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx) AS (VALUES (2, 5.0), (1, 5.000)), \
                      b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                      x AS (SELECT a.zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
                 SELECT CAST(zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx AS TEXT) AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz, n \
                 FROM x GROUP BY zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz, n \
                 HAVING CAST(zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzx AS TEXT) = '5.0' OR count(*) > 10",
            ),
            (
                "64-byte UTF-8 quoted table alias truncation (fix8 item1 pair 5)",
                "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
                 SELECT \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄä\".k, \
                        EXISTS (SELECT 1 FROM b AS \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄö\" \
                                WHERE \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄö\".k = \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄä\".k) AS hit \
                 FROM a AS \"ÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄÄä\" ORDER BY 1",
            ),
            // Fix8 Item 2: volatile or unknown function calls anywhere in statement
            (
                "random() in outer WHERE on scalar count (fix8 item2 pair 1)",
                "WITH a (k) AS (VALUES (2), (1)), b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)) \
                 SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n \
                 FROM a WHERE random() < 0.5 ORDER BY 1",
            ),
            (
                "random() inside opaque sibling subquery (fix8 item2 pair 2)",
                "WITH a (k) AS (VALUES (2), (1)), b (k) AS (VALUES (1), (2), (3), (4), (5), (6), (7), (8)), \
                      x AS MATERIALIZED (SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n, (SELECT random() < 0.5 WHERE a.k IS NOT NULL) AS r FROM a) \
                 SELECT k, n FROM x WHERE r ORDER BY k",
            ),
            (
                "clock_timestamp() in outer WHERE (fix8 item2)",
                "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
                 SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n \
                 FROM a WHERE clock_timestamp() IS NOT NULL",
            ),
            (
                "gen_random_uuid() in CTE (fix8 item2)",
                "WITH a AS (SELECT e.id, gen_random_uuid() AS u FROM encounters AS e) \
                 SELECT a.id, (SELECT count(*) FROM conditions AS c WHERE c.encounter_reference = a.id) AS n FROM a",
            ),
            (
                "schema-qualified pg_catalog.random() in WHERE (fix8 item2)",
                "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
                 SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n \
                 FROM a WHERE pg_catalog.random() < 0.5",
            ),
            (
                "unrecognized volatile function setseed/nextval/timeofday/pg_sleep (fix8 item2)",
                "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
                 SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n \
                 FROM a WHERE timeofday() IS NOT NULL",
            ),
        ];
        for (reason, sql) in untouched {
            let (out, changed) = rewrite_with_schemas(sql, Some(&schemas));
            assert!(
                !changed && !out.contains("__sof_dc_"),
                "query must NOT be rewritten ({reason}):\ninput:  {sql}\noutput: {out}"
            );
        }
    }

    #[test]
    fn aliased_literals_still_rewrite_while_unaliased_literals_are_refused() {
        let schemas = standard_schemas();

        // Explicit aliases on literals remove any PG14 vs PG16 naming ambiguity.
        let (aliased_out, aliased_changed) = rewrite_with_schemas(
            "SELECT true AS flag, DATE '2020-01-01' AS d, e.id, \
                    EXISTS (SELECT 1 FROM conditions AS c WHERE c.encounter_reference = e.id) AS hit \
             FROM encounters AS e",
            Some(&schemas),
        );
        assert!(aliased_changed, "{aliased_out}");
        assert_contains_all(&aliased_out, &["true AS flag", "DATE '2020-01-01' AS d"]);
        assert_reparses(&aliased_out);

        // Unaliased `CASE ... ELSE (SELECT 2) END` contains an unaliased literal
        // subquery and is refused under the strict allowlist.
        let (case_sub_out, case_sub_changed) = rewrite_with_schemas(
            "SELECT e.id, \
                    CASE WHEN (SELECT count(*) FROM conditions AS c WHERE c.encounter_reference = e.id) > 0 \
                         THEN 1 ELSE (SELECT 2) END \
             FROM encounters AS e",
            Some(&schemas),
        );
        assert!(!case_sub_changed, "{case_sub_out}");
    }

    /// The counterpart of the mixed-type `nullif` refusal: with both arguments
    /// exact integers the key keeps its type and the subquery is rewritten.
    #[test]
    fn nullif_key_with_same_type_arguments_still_rewrites() {
        let (out, changed) = rewrite_with_schemas(
            "WITH big(k) AS (VALUES (1), (2)), o AS (SELECT 1 AS k, 0 AS d) \
             SELECT o.k, (SELECT count(*) FROM big AS n WHERE n.k = nullif(o.k, o.d)) AS c FROM o",
            Some(&standard_schemas()),
        );
        assert!(changed, "{out}");
    }

    /// Counterparts of F3/F3b/F5/F6: exact-type `sum`/`avg` over `numeric` (and
    /// `integer`), `DISTINCT` aggregates over exact `integer` or plain
    /// uncollated `text`, `min`/`max` over `integer` and plain uncollated
    /// `text`, and `string_agg(DISTINCT plain_text, literal)` continue to
    /// rewrite.
    #[test]
    fn exact_numeric_sum_avg_and_uncollated_text_min_max_string_agg_still_rewrite() {
        let schemas = standard_schemas();
        let accepted = [
            "SELECT i.id, (SELECT sum(n.vn) FROM encounters AS n WHERE n.pat = i.pat) AS s FROM idx AS i ORDER BY i.id",
            "SELECT i.id, (SELECT avg(n.vn) FROM encounters AS n WHERE n.pat = i.pat) AS a FROM idx AS i ORDER BY i.id",
            "SELECT i.id, (SELECT sum(DISTINCT n.v) FROM encounters AS n WHERE n.pat = i.pat) AS s FROM idx AS i ORDER BY i.id",
            "SELECT i.id, (SELECT avg(DISTINCT n.v) FROM encounters AS n WHERE n.pat = i.pat) AS a FROM idx AS i ORDER BY i.id",
            "SELECT i.id, (SELECT count(DISTINCT n.v) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i ORDER BY i.id",
            "SELECT i.id, (SELECT count(DISTINCT n.class_code) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i ORDER BY i.id",
            "WITH x AS (SELECT n.pat AS k, CAST(n.v AS numeric) AS v FROM encounters AS n) \
             SELECT i.id, (SELECT sum(x.v) FROM x WHERE x.k = i.pat) AS s FROM idx AS i ORDER BY i.id",
            "SELECT i.id, (SELECT min(n.class_code) FROM encounters AS n WHERE n.pat = i.pat) AS m FROM idx AS i ORDER BY i.id",
            "SELECT i.id, (SELECT max(n.class_code) FROM encounters AS n WHERE n.pat = i.pat) AS m FROM idx AS i ORDER BY i.id",
            "SELECT e.id, (SELECT string_agg(DISTINCT c.code_display, '; ') FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || e.id) AS s FROM encounters AS e ORDER BY e.id",
            "WITH f AS (SELECT i.pat, i.a, (SELECT count(*) FROM encounters AS n WHERE n.pat = i.pat) AS c FROM idx AS i) \
             SELECT every(f.a > 0), bool_and(f.a > 0), sum(f.c), count(DISTINCT f.pat) FROM f",
            // Positive counterparts for fix7:
            // - F1: distinct non-shadowing output alias over text still rewrites.
            "WITH a (k, v) AS (VALUES (2, 5.0), (1, 5.000)), b (k) AS (VALUES (1), (2)), \
                  x AS (SELECT a.v, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
             SELECT CAST(v AS TEXT) AS v_txt, n FROM x GROUP BY v_txt, n",
            // - F2: unparenthesized GROUP BY 1 without wildcards over safe text CASE still rewrites.
            "WITH a (k, score) AS (VALUES (1, 12), (2, 4)), b (k) AS (VALUES (1)), \
                  flag AS (SELECT a.score, EXISTS (SELECT 1 FROM b WHERE b.k = a.k) AS re FROM a) \
             SELECT CASE WHEN score >= 10 THEN 'High (10+)' ELSE 'Lower (0-9)' END AS grp, count(*) AS n \
             FROM flag GROUP BY 1 ORDER BY 1",
            // - F3: outer SELECT DISTINCT with all proven hash-safe columns + scalar count(*) still rewrites.
            "WITH a (k, label) AS (VALUES (1, 'a'), (2, 'b')), b (k) AS (VALUES (1), (2)) \
             SELECT DISTINCT a.k, a.label, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a",
            // - F4: downstream UNION ALL still rewrites.
            "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1), (2)), \
                  x AS (SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n FROM a) \
             SELECT k, n FROM x UNION ALL SELECT 3, 0",
            // - F5: quoted non-ASCII identifiers and Unicode string literals still rewrite.
            "WITH a (k, \"Ä\", \"ä\") AS (VALUES (1, 10, 20)), b (k) AS (VALUES (20)) \
             SELECT a.\"Ä\" AS x, 'Lower (0–9)' AS lbl, EXISTS (SELECT 1 FROM b WHERE b.k = a.\"ä\") AS hit FROM a ORDER BY a.k",
            // Positive counterparts for fix8:
            // - Item 1: identifiers at exactly 63 bytes (ASCII or quoted UTF-8 <= 63 bytes) still rewrite.
            "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
             SELECT zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz.k, \
                    (SELECT count(*) FROM b WHERE b.k = zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz.k) AS n \
             FROM a AS zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz ORDER BY 1",
            // - Item 2: stable PostgreSQL time functions (`now()`, `current_date`) in WHERE still rewrite.
            "WITH a (k) AS (VALUES (1), (2)), b (k) AS (VALUES (1)) \
             SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k) AS n \
             FROM a WHERE now() IS NOT NULL AND current_date IS NOT NULL ORDER BY 1",
        ];
        for sql in accepted {
            let (out, changed) = rewrite_with_schemas(sql, Some(&schemas));
            assert!(
                changed && out.contains("__sof_dc_"),
                "expected query to rewrite:\ninput:  {sql}\noutput: {out}"
            );
            assert_reparses(&out);
        }

        // Schema-supplied table or column names exceeding 63 UTF-8 bytes must also be refused.
        let s = |ty: &str| ColumnFhirType::String(ty.to_string());
        let long_col = "c".repeat(64);
        let mut long_col_schemas = standard_schemas();
        long_col_schemas.insert(
            "long_cols".to_string(),
            schema(&[("id", s("string")), (long_col.as_str(), s("string"))]),
        );
        let simple_sql = "SELECT e.id, (SELECT count(*) FROM conditions AS c WHERE c.encounter_reference = e.id) AS n FROM encounters AS e";
        let (out_col, changed_col) = rewrite_with_schemas(simple_sql, Some(&long_col_schemas));
        assert!(
            !changed_col,
            "64-byte schema column must refuse rewrite:\n{out_col}"
        );

        let mut long_tbl_schemas = standard_schemas();
        long_tbl_schemas.insert("t".repeat(64), schema(&[("id", s("string"))]));
        let (out_tbl, changed_tbl) = rewrite_with_schemas(simple_sql, Some(&long_tbl_schemas));
        assert!(
            !changed_tbl,
            "64-byte schema table must refuse rewrite:\n{out_tbl}"
        );
    }

    /// Dropping the `SELECT` projection of `EXISTS (SELECT i.col ...)` is only
    /// sound when `col` is statically proven to exist unambiguously on `i`;
    /// otherwise a nonexistent column or an uninferred inner relation could
    /// silently turn a `42703` PostgreSQL error into a valid semi-join.
    #[test]
    fn exists_qualified_projection_requires_known_unambiguous_inner_column() {
        let schemas = standard_schemas();

        // Control: known unambiguous inner column rewrites.
        let (ok_out, ok_changed) = rewrite_with_schemas(
            "SELECT i.id, \
                    EXISTS (SELECT c.id FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || i.id) AS hit \
             FROM idx AS i ORDER BY i.id",
            Some(&schemas),
        );
        assert!(ok_changed && ok_out.contains("__sof_dc_"), "{ok_out}");
        assert_reparses(&ok_out);

        // Nonexistent column on a known inner table must NOT be rewritten.
        let (missing_out, missing_changed) = rewrite_with_schemas(
            "SELECT i.id, \
                    EXISTS (SELECT c.nonexistent_col FROM conditions AS c WHERE c.encounter_reference = 'Encounter/' || i.id) AS hit \
             FROM idx AS i ORDER BY i.id",
            Some(&schemas),
        );
        assert!(
            !missing_changed,
            "EXISTS projecting nonexistent inner column must not rewrite:\n{missing_out}"
        );

        // Ambiguous duplicate column in inner CTE must NOT be rewritten.
        let (ambig_out, ambig_changed) = rewrite_with_schemas(
            "WITH dup AS (SELECT c.id AS x, c.id AS x, c.encounter_reference FROM conditions AS c) \
             SELECT i.id, \
                    EXISTS (SELECT d.x FROM dup AS d WHERE d.encounter_reference = 'Encounter/' || i.id) AS hit \
             FROM idx AS i ORDER BY i.id",
            Some(&schemas),
        );
        assert!(
            !ambig_changed,
            "EXISTS projecting ambiguous inner column must not rewrite:\n{ambig_out}"
        );

        // Inner relation whose `FromScope.columns` is `None` (uninferred CTE
        // expanding `*` from a table absent from `schemas`): `SELECT 1` still
        // rewrites (control), while `SELECT u.id` must NOT rewrite.
        let (uninferred_lit_out, uninferred_lit_changed) = rewrite_with_schemas(
            "WITH u AS (SELECT * FROM unmodeled_rel) \
             SELECT i.id, \
                    EXISTS (SELECT 1 FROM u WHERE u.encounter_reference = 'Encounter/' || i.id) AS hit \
             FROM idx AS i ORDER BY i.id",
            Some(&schemas),
        );
        assert!(
            uninferred_lit_changed && uninferred_lit_out.contains("__sof_dc_"),
            "control EXISTS (SELECT 1 FROM uninferred_cte) should still rewrite:\n{uninferred_lit_out}"
        );

        let (uninferred_col_out, uninferred_col_changed) = rewrite_with_schemas(
            "WITH u AS (SELECT * FROM unmodeled_rel) \
             SELECT i.id, \
                    EXISTS (SELECT u.id FROM u WHERE u.encounter_reference = 'Encounter/' || i.id) AS hit \
             FROM idx AS i ORDER BY i.id",
            Some(&schemas),
        );
        assert!(
            !uninferred_col_changed,
            "EXISTS projecting qualified column from inner relation with columns=None must not rewrite:\n{uninferred_col_out}"
        );
    }
}
