//! Strictly-gated PostgreSQL double eager aggregation for grouped `COUNT(*)`
//! over an inner equi-join of two leaf ViewDefinitions.
//!
//! Transforms:
//! ```sql
//! SELECT a.g, COUNT(*) AS n
//! FROM A AS a
//! JOIN B AS b ON a.k = b.k
//! [WHERE <A-only predicate>]
//! GROUP BY a.g
//! [ORDER BY ...] [LIMIT ...] [OFFSET ...]
//! ```
//! into:
//! ```sql
//! WITH
//!   "__sof_ea_g" AS (
//!     SELECT a.g AS "__sof_g0", a.k AS "__sof_k0", COUNT(*) AS "__sof_cnt"
//!     FROM A AS a
//!     WHERE [(<A-only predicate>) AND] a.k IS NOT NULL
//!     GROUP BY 1, 2
//!   ),
//!   "__sof_ea_m" AS (
//!     SELECT b.k AS "__sof_k0", COUNT(*) AS "__sof_cnt"
//!     FROM B AS b
//!     WHERE b.k IS NOT NULL
//!     GROUP BY 1
//!   )
//! SELECT
//!   "__sof_ea_g"."__sof_g0" AS g,
//!   CAST(SUM("__sof_ea_g"."__sof_cnt" * "__sof_ea_m"."__sof_cnt") AS bigint) AS n
//! FROM "__sof_ea_g"
//! JOIN "__sof_ea_m" ON "__sof_ea_g"."__sof_k0" = "__sof_ea_m"."__sof_k0"
//! GROUP BY "__sof_ea_g"."__sof_g0"
//! [ORDER BY ...] [LIMIT ...] [OFFSET ...]
//! ```
//!
//! When both sides have many rows per join key (for example Observations joined
//! to Procedures on `subject_id`), eager pre-aggregation shrinks the join from
//! $O(\sum |A_k| \cdot |B_k|)$ to $O(\sum |G_k|)$, avoiding temp-file spills
//! while allowing both scans to stay parallel.
//!
//! # Exactness contract
//!
//! The rewrite fires **only** when every one of the following holds:
//! - PostgreSQL dialect, non-peek, non-sliced, non-export execution;
//! - no `WITH` clause, no `DISTINCT` / `DISTINCT ON`, no `HAVING`, no
//!   `QUALIFY`, no window definitions, no locking clauses;
//! - `FROM` is exactly two leaf ViewDefinitions (whose exact [`TableSchema`]s
//!   are provided) joined by `INNER JOIN ... ON`;
//! - `ON` is a conjunction of plain column equalities `t0.k_i = t1.k_i` where
//!   both sides have the exact same hash-safe PostgreSQL type in
//!   `{text, bigint, boolean}` (rejecting `numeric`/decimal and cross-type
//!   comparisons);
//! - `GROUP BY` is non-empty (so zero join matches yield zero rows identically),
//!   has no `ROLLUP`/`CUBE`/`GROUPING SETS`/`ALL` modifiers, and references only
//!   plain hash-safe (`text`/`bigint`/`boolean`) columns of one side (`G`);
//! - the other side (`M`) is referenced nowhere outside the `ON` join keys;
//! - `WHERE`, if present, uses only total non-throwing predicates over `G`
//!   columns (boolean/comparison/`IN`/`BETWEEN`/`LIKE` without casts,
//!   division/modulo, functions, field/array/json accesses, or subqueries);
//! - every `SELECT` item is either one of the `GROUP BY` columns or plain
//!   `COUNT(*)` (no `DISTINCT`, `FILTER`, `OVER`, or `COUNT(expr)`), with at
//!   least one `COUNT(*)`, preserving exact output column aliases and `bigint`
//!   return type;
//! - `ORDER BY`, if present, uses only output aliases, ordinals, `GROUP BY`
//!   columns, or `COUNT(*)`;
//! - both pre-aggregation CTEs filter every join key with `IS NOT NULL` so
//!   `NULL` join keys are discarded before `GROUP BY` (matching `INNER JOIN`
//!   semantics while still grouping `NULL` values of `GROUP BY` columns).

use std::collections::{HashMap, HashSet};

use sqlparser::ast::{
    BinaryOperator, CastKind, Cte, DataType, Expr, Function, FunctionArg, FunctionArgExpr,
    FunctionArgumentList, FunctionArguments, GroupByExpr, Ident, Join, JoinConstraint,
    JoinOperator, ObjectName, OrderBy, OrderByExpr, Query, Select, SelectItem, SetExpr, TableAlias,
    TableFactor, TableWithJoins, UnaryOperator, Value, With,
};

use super::engine::{ColumnFhirType, TableSchema};
use super::native::{NativeDialect, RESERVED_RELATION_PREFIX};

/// PostgreSQL SQL type categories that leaf ViewDefinitions produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PgColType {
    Text,
    Bigint,
    Boolean,
    /// Excluded from eager aggregation (numeric scale / representation subtleties).
    Numeric,
}

fn pg_col_type(ty: &ColumnFhirType) -> PgColType {
    match ty {
        ColumnFhirType::Boolean => PgColType::Boolean,
        ColumnFhirType::Integer | ColumnFhirType::Integer64 => PgColType::Bigint,
        ColumnFhirType::Decimal => PgColType::Numeric,
        ColumnFhirType::String(_)
        | ColumnFhirType::Date
        | ColumnFhirType::DateTime
        | ColumnFhirType::Instant
        | ColumnFhirType::Time
        | ColumnFhirType::Base64Binary => PgColType::Text,
    }
}

fn is_hash_safe(ty: PgColType) -> bool {
    matches!(ty, PgColType::Text | PgColType::Bigint | PgColType::Boolean)
}

fn pg_key(ident: &Ident) -> String {
    NativeDialect::Postgres.relation_key(ident)
}

fn single_part_ident(name: &ObjectName) -> Option<&Ident> {
    match name.0.as_slice() {
        [ident] => Some(ident),
        _ => None,
    }
}

/// Attempts to rewrite `query` using double eager aggregation when all
/// exactness gates pass. Leaves `query` untouched otherwise.
pub(crate) fn rewrite_double_eager_agg(
    query: &mut Query,
    relation_schemas: &HashMap<String, TableSchema>,
) {
    if let Some(rewritten) = try_rewrite(query, relation_schemas) {
        *query = rewritten;
    }
}

struct SideInfo {
    table_name: ObjectName,
    table_alias: Option<TableAlias>,
    /// Exposed identifier used to qualify columns inside the pre-agg CTE.
    qual_ident: Ident,
    /// PostgreSQL lookup key of `qual_ident`.
    exposed_key: String,
    /// Column PG key -> `(exact schema column name, PgColType)`.
    columns: HashMap<String, (String, PgColType)>,
}

impl SideInfo {
    fn from_factor(
        factor: &TableFactor,
        relation_schemas: &HashMap<String, TableSchema>,
    ) -> Option<Self> {
        let TableFactor::Table {
            name,
            alias,
            args: None,
            with_hints,
            version: None,
            with_ordinality: false,
            partitions,
            json_path: None,
            sample: None,
        } = factor
        else {
            return None;
        };
        if !with_hints.is_empty() || !partitions.is_empty() {
            return None;
        }
        if alias.as_ref().is_some_and(|a| !a.columns.is_empty()) {
            return None;
        }
        let tbl_ident = single_part_ident(name)?;
        let tbl_key = pg_key(tbl_ident);
        let schema = relation_schemas.get(&tbl_key)?;

        let mut columns = HashMap::with_capacity(schema.columns.len());
        for col in &schema.columns {
            // ViewDefinition columns are exposed as exact double-quoted names
            // in `__sof_node_N`, so match their exact PostgreSQL key AND fold
            // unquoted lowercase lookups safely. Reject duplicate keys.
            let exact_key = col.name.clone();
            let ty = pg_col_type(&col.fhir_type);
            if columns.insert(exact_key, (col.name.clone(), ty)).is_some() {
                return None;
            }
        }
        let qual_ident = alias
            .as_ref()
            .map(|a| a.name.clone())
            .unwrap_or_else(|| tbl_ident.clone());
        let exposed_key = pg_key(&qual_ident);
        Some(Self {
            table_name: name.clone(),
            table_alias: alias.clone(),
            qual_ident,
            exposed_key,
            columns,
        })
    }

    fn lookup_col(&self, ident: &Ident) -> Option<&(String, PgColType)> {
        self.columns.get(&pg_key(ident))
    }
}

#[derive(Clone, Debug)]
struct ResolvedRef {
    side: usize,
    col_key: String,
    col_ident: Ident,
    ty: PgColType,
}

fn resolve_column_ref(expr: &Expr, sides: &[SideInfo; 2]) -> Option<ResolvedRef> {
    match expr {
        Expr::Nested(inner) => resolve_column_ref(inner, sides),
        Expr::Identifier(ident) => {
            let in0 = sides[0].lookup_col(ident);
            let in1 = sides[1].lookup_col(ident);
            match (in0, in1) {
                (Some((_, ty)), None) => Some(ResolvedRef {
                    side: 0,
                    col_key: pg_key(ident),
                    col_ident: ident.clone(),
                    ty: *ty,
                }),
                (None, Some((_, ty))) => Some(ResolvedRef {
                    side: 1,
                    col_key: pg_key(ident),
                    col_ident: ident.clone(),
                    ty: *ty,
                }),
                // Absent or ambiguous across both tables: reject.
                _ => None,
            }
        }
        Expr::CompoundIdentifier(idents) => {
            let [qual, col] = idents.as_slice() else {
                return None;
            };
            let qk = pg_key(qual);
            let side = if qk == sides[0].exposed_key {
                0
            } else if qk == sides[1].exposed_key {
                1
            } else {
                return None;
            };
            let (_, ty) = sides[side].lookup_col(col)?;
            Some(ResolvedRef {
                side,
                col_key: pg_key(col),
                col_ident: col.clone(),
                ty: *ty,
            })
        }
        _ => None,
    }
}

fn is_plain_count_star(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => is_plain_count_star(inner),
        Expr::Function(func) => {
            if func.filter.is_some()
                || func.over.is_some()
                || !func.within_group.is_empty()
                || func.null_treatment.is_some()
                || !func.parameters.eq(&FunctionArguments::None)
            {
                return false;
            }
            let Some(ident) = single_part_ident(&func.name) else {
                return false;
            };
            if !ident.value.eq_ignore_ascii_case("count") {
                return false;
            }
            let FunctionArguments::List(list) = &func.args else {
                return false;
            };
            if list.duplicate_treatment.is_some()
                || !list.clauses.is_empty()
                || list.args.len() != 1
            {
                return false;
            }
            matches!(
                list.args.first(),
                Some(FunctionArg::Unnamed(FunctionArgExpr::Wildcard))
            )
        }
        _ => false,
    }
}

fn unwrap_nested(mut expr: &Expr) -> &Expr {
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    expr
}

/// Only a bare, unparenthesized positive integer literal is a 1-based ordinal
/// in PostgreSQL `GROUP BY` / `ORDER BY`; `(1)` is a constant integer expression.
fn parse_positive_ordinal(expr: &Expr) -> Option<usize> {
    match expr {
        Expr::Value(Value::Number(s, false)) => s.parse::<usize>().ok().filter(|&n| n >= 1),
        _ => None,
    }
}

fn extract_equi_join_pairs(
    expr: &Expr,
    sides: &[SideInfo; 2],
    out: &mut Vec<(ResolvedRef, ResolvedRef)>,
) -> bool {
    match expr {
        Expr::Nested(inner) => extract_equi_join_pairs(inner, sides, out),
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            extract_equi_join_pairs(left, sides, out) && extract_equi_join_pairs(right, sides, out)
        }
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => {
            let Some(l) = resolve_column_ref(left, sides) else {
                return false;
            };
            let Some(r) = resolve_column_ref(right, sides) else {
                return false;
            };
            if l.side == r.side || l.ty != r.ty || !is_hash_safe(l.ty) {
                return false;
            }
            let (s0, s1) = if l.side == 0 { (l, r) } else { (r, l) };
            out.push((s0, s1));
            true
        }
        _ => false,
    }
}

/// Strictly allowlists total, non-throwing predicates referencing only
/// `g_side` columns. Rejecting casts, arithmetic division/modulo, functions,
/// field/array/JSON accesses, and subqueries ensures pushing `WHERE` ahead of
/// `JOIN B` cannot raise an error on rows that would not have joined (or when
/// `B` is empty).
fn where_only_touches_side(where_expr: &Expr, g_side: usize, sides: &[SideInfo; 2]) -> bool {
    match where_expr {
        Expr::Nested(inner) => where_only_touches_side(inner, g_side, sides),
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => {
            resolve_column_ref(where_expr, sides).is_some_and(|r| r.side == g_side)
        }
        Expr::Value(
            Value::SingleQuotedString(_)
            | Value::Number(_, _)
            | Value::Boolean(_)
            | Value::Null
            | Value::Placeholder(_)
            | Value::EscapedStringLiteral(_)
            | Value::NationalStringLiteral(_),
        ) => true,
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => where_only_touches_side(expr, g_side, sides),
        Expr::UnaryOp {
            op: UnaryOperator::Plus | UnaryOperator::Minus,
            expr,
        } => matches!(unwrap_nested(expr), Expr::Value(Value::Number(_, _))),
        Expr::BinaryOp { left, op, right }
            if matches!(
                op,
                BinaryOperator::And
                    | BinaryOperator::Or
                    | BinaryOperator::Eq
                    | BinaryOperator::NotEq
                    | BinaryOperator::Lt
                    | BinaryOperator::LtEq
                    | BinaryOperator::Gt
                    | BinaryOperator::GtEq
            ) =>
        {
            where_only_touches_side(left, g_side, sides)
                && where_only_touches_side(right, g_side, sides)
        }
        Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::IsTrue(inner)
        | Expr::IsNotTrue(inner)
        | Expr::IsFalse(inner)
        | Expr::IsNotFalse(inner) => where_only_touches_side(inner, g_side, sides),
        Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => {
            where_only_touches_side(left, g_side, sides)
                && where_only_touches_side(right, g_side, sides)
        }
        Expr::InList { expr, list, .. } => {
            where_only_touches_side(expr, g_side, sides)
                && list
                    .iter()
                    .all(|item| where_only_touches_side(item, g_side, sides))
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            where_only_touches_side(expr, g_side, sides)
                && where_only_touches_side(low, g_side, sides)
                && where_only_touches_side(high, g_side, sides)
        }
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
        } => {
            where_only_touches_side(expr, g_side, sides)
                && where_only_touches_side(pattern, g_side, sides)
        }
        _ => false,
    }
}

enum OutputProjection {
    GroupCol { group_idx: usize, alias: Ident },
    CountStar { alias: Ident },
}

fn try_rewrite(query: &Query, relation_schemas: &HashMap<String, TableSchema>) -> Option<Query> {
    if query.with.is_some()
        || !query.locks.is_empty()
        || !query.limit_by.is_empty()
        || query.for_clause.is_some()
        || query.settings.is_some()
        || query.format_clause.is_some()
    {
        return None;
    }

    let SetExpr::Select(select) = query.body.as_ref() else {
        return None;
    };
    if select.distinct.is_some()
        || select.top.is_some()
        || select.into.is_some()
        || !select.lateral_views.is_empty()
        || select.prewhere.is_some()
        || select.having.is_some()
        || select.qualify.is_some()
        || !select.named_window.is_empty()
        || !select.cluster_by.is_empty()
        || !select.distribute_by.is_empty()
        || !select.sort_by.is_empty()
    {
        return None;
    }

    let GroupByExpr::Expressions(group_exprs, modifiers) = &select.group_by else {
        return None;
    };
    if group_exprs.is_empty() || !modifiers.is_empty() {
        return None;
    }

    // FROM must be `A INNER JOIN B ON <equi-join keys>`.
    let [twj] = select.from.as_slice() else {
        return None;
    };
    let [join] = twj.joins.as_slice() else {
        return None;
    };
    let JoinOperator::Inner(JoinConstraint::On(on_expr)) = &join.join_operator else {
        return None;
    };

    let side0 = SideInfo::from_factor(&twj.relation, relation_schemas)?;
    let side1 = SideInfo::from_factor(&join.relation, relation_schemas)?;
    if side0.exposed_key == side1.exposed_key {
        return None;
    }
    let sides = [side0, side1];

    let mut raw_join_pairs = Vec::new();
    if !extract_equi_join_pairs(on_expr, &sides, &mut raw_join_pairs) || raw_join_pairs.is_empty() {
        return None;
    }

    // Deduplicate join key pairs preserving order.
    let mut join_pairs: Vec<(ResolvedRef, ResolvedRef)> = Vec::with_capacity(raw_join_pairs.len());
    let mut seen_pairs: HashSet<(String, String)> = HashSet::new();
    for (k0, k1) in raw_join_pairs {
        if seen_pairs.insert((k0.col_key.clone(), k1.col_key.clone())) {
            join_pairs.push((k0, k1));
        }
    }

    // Resolve GROUP BY columns (supporting 1-based ordinals referring to plain
    // SELECT columns) and verify all come from a single hash-safe side `g_side`.
    let mut g_side: Option<usize> = None;
    let mut group_cols: Vec<ResolvedRef> = Vec::new();
    let mut group_idx_by_key: HashMap<String, usize> = HashMap::new();
    for gexpr in group_exprs {
        let resolved = if let Some(ord) = parse_positive_ordinal(gexpr) {
            let item = select.projection.get(ord - 1)?;
            let item_expr = match item {
                SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => e,
                _ => return None,
            };
            resolve_column_ref(item_expr, &sides)?
        } else {
            resolve_column_ref(gexpr, &sides)?
        };
        if !is_hash_safe(resolved.ty) {
            return None;
        }
        match g_side {
            None => g_side = Some(resolved.side),
            Some(prev) if prev != resolved.side => return None,
            Some(_) => {}
        }
        if !group_idx_by_key.contains_key(&resolved.col_key) {
            let idx = group_cols.len();
            group_idx_by_key.insert(resolved.col_key.clone(), idx);
            group_cols.push(resolved);
        }
    }
    let g_side = g_side?;
    let m_side = 1 - g_side;

    // Check WHERE references only `g_side` cleanly.
    if let Some(where_expr) = &select.selection
        && !where_only_touches_side(where_expr, g_side, &sides)
    {
        return None;
    }

    // Check SELECT projection: every item must be a grouped `g_side` column or
    // plain `COUNT(*)`, with at least one `COUNT(*)`.
    let mut outputs: Vec<OutputProjection> = Vec::with_capacity(select.projection.len());
    let mut output_alias_counts: HashMap<String, usize> = HashMap::new();
    let mut has_count_star = false;
    for item in &select.projection {
        let (expr, explicit_alias) = match item {
            SelectItem::UnnamedExpr(e) => (e, None),
            SelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias.clone())),
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _) => return None,
        };
        if is_plain_count_star(expr) {
            has_count_star = true;
            let alias = explicit_alias.unwrap_or_else(|| Ident::new("count"));
            *output_alias_counts.entry(pg_key(&alias)).or_insert(0) += 1;
            outputs.push(OutputProjection::CountStar { alias });
        } else {
            let col = resolve_column_ref(expr, &sides)?;
            if col.side != g_side {
                return None;
            }
            let &group_idx = group_idx_by_key.get(&col.col_key)?;
            let alias = explicit_alias.unwrap_or_else(|| col.col_ident.clone());
            *output_alias_counts.entry(pg_key(&alias)).or_insert(0) += 1;
            outputs.push(OutputProjection::GroupCol { group_idx, alias });
        }
    }
    if !has_count_star {
        return None;
    }

    let ea_g_name = format!("{RESERVED_RELATION_PREFIX}ea_g");
    let ea_m_name = format!("{RESERVED_RELATION_PREFIX}ea_m");
    let ea_g_ident = Ident::with_quote('"', &ea_g_name);
    let ea_m_ident = Ident::with_quote('"', &ea_m_name);
    let cnt_ident = Ident::with_quote('"', format!("{RESERVED_RELATION_PREFIX}cnt"));

    let sum_count_expr = || {
        let product = Expr::BinaryOp {
            left: Box::new(Expr::CompoundIdentifier(vec![
                ea_g_ident.clone(),
                cnt_ident.clone(),
            ])),
            op: BinaryOperator::Multiply,
            right: Box::new(Expr::CompoundIdentifier(vec![
                ea_m_ident.clone(),
                cnt_ident.clone(),
            ])),
        };
        let sum_call = Expr::Function(Function {
            name: ObjectName(vec![Ident::new("sum")]),
            uses_odbc_syntax: false,
            parameters: FunctionArguments::None,
            args: FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: None,
                args: vec![FunctionArg::Unnamed(FunctionArgExpr::Expr(product))],
                clauses: Vec::new(),
            }),
            filter: None,
            null_treatment: None,
            over: None,
            within_group: Vec::new(),
        });
        Expr::Cast {
            kind: CastKind::Cast,
            expr: Box::new(sum_call),
            data_type: DataType::BigInt(None),
            format: None,
        }
    };

    // Rebind ORDER BY (if present).
    let rewritten_order_by = if let Some(ob) = &query.order_by {
        if ob.interpolate.is_some() {
            return None;
        }
        let mut new_exprs = Vec::with_capacity(ob.exprs.len());
        for ob_expr in &ob.exprs {
            let rebound = if let Some(ord) = parse_positive_ordinal(&ob_expr.expr) {
                if ord > outputs.len() {
                    return None;
                }
                ob_expr.expr.clone()
            } else if is_plain_count_star(&ob_expr.expr) {
                sum_count_expr()
            } else if let Expr::Identifier(ident) = unwrap_nested(&ob_expr.expr) {
                let key = pg_key(ident);
                match output_alias_counts.get(&key).copied() {
                    Some(1) => {
                        // Unambiguous output column alias (bare or parenthesized,
                        // e.g. `ORDER BY n` or `ORDER BY (n)`): keep as-is so
                        // PostgreSQL preserves output-alias precedence over an
                        // input column of the same name.
                        ob_expr.expr.clone()
                    }
                    Some(_) => {
                        // Ambiguous output column alias: let PostgreSQL handle it.
                        return None;
                    }
                    None => {
                        // Must resolve to a grouped `g_side` column.
                        let col = resolve_column_ref(&ob_expr.expr, &sides)?;
                        if col.side != g_side {
                            return None;
                        }
                        let &gidx = group_idx_by_key.get(&col.col_key)?;
                        Expr::CompoundIdentifier(vec![
                            ea_g_ident.clone(),
                            Ident::with_quote('"', format!("{RESERVED_RELATION_PREFIX}g{gidx}")),
                        ])
                    }
                }
            } else {
                let col = resolve_column_ref(&ob_expr.expr, &sides)?;
                if col.side != g_side {
                    return None;
                }
                let &gidx = group_idx_by_key.get(&col.col_key)?;
                Expr::CompoundIdentifier(vec![
                    ea_g_ident.clone(),
                    Ident::with_quote('"', format!("{RESERVED_RELATION_PREFIX}g{gidx}")),
                ])
            };
            new_exprs.push(OrderByExpr {
                expr: rebound,
                asc: ob_expr.asc,
                nulls_first: ob_expr.nulls_first,
                with_fill: ob_expr.with_fill.clone(),
            });
        }
        Some(OrderBy {
            exprs: new_exprs,
            interpolate: None,
        })
    } else {
        None
    };

    // Build pre-aggregation CTEs for `g_side` and `m_side`.
    let g_keys: Vec<&ResolvedRef> = join_pairs
        .iter()
        .map(|(k0, k1)| if g_side == 0 { k0 } else { k1 })
        .collect();
    let m_keys: Vec<&ResolvedRef> = join_pairs
        .iter()
        .map(|(k0, k1)| if m_side == 0 { k0 } else { k1 })
        .collect();

    let count_star_expr = || {
        Expr::Function(Function {
            name: ObjectName(vec![Ident::new("count")]),
            uses_odbc_syntax: false,
            parameters: FunctionArguments::None,
            args: FunctionArguments::List(FunctionArgumentList {
                duplicate_treatment: None,
                args: vec![FunctionArg::Unnamed(FunctionArgExpr::Wildcard)],
                clauses: Vec::new(),
            }),
            filter: None,
            null_treatment: None,
            over: None,
            within_group: Vec::new(),
        })
    };

    let qualified_col = |side_info: &SideInfo, col: &ResolvedRef| {
        Expr::CompoundIdentifier(vec![side_info.qual_ident.clone(), col.col_ident.clone()])
    };

    // CTE 1: `__sof_ea_g`
    let mut g_proj = Vec::with_capacity(group_cols.len() + g_keys.len() + 1);
    let mut g_group_by = Vec::with_capacity(group_cols.len() + g_keys.len());
    for (idx, col) in group_cols.iter().enumerate() {
        g_proj.push(SelectItem::ExprWithAlias {
            expr: qualified_col(&sides[g_side], col),
            alias: Ident::with_quote('"', format!("{RESERVED_RELATION_PREFIX}g{idx}")),
        });
        g_group_by.push(Expr::Value(Value::Number((idx + 1).to_string(), false)));
    }
    for (kidx, kcol) in g_keys.iter().enumerate() {
        g_proj.push(SelectItem::ExprWithAlias {
            expr: qualified_col(&sides[g_side], kcol),
            alias: Ident::with_quote('"', format!("{RESERVED_RELATION_PREFIX}k{kidx}")),
        });
        g_group_by.push(Expr::Value(Value::Number(
            (group_cols.len() + kidx + 1).to_string(),
            false,
        )));
    }
    g_proj.push(SelectItem::ExprWithAlias {
        expr: count_star_expr(),
        alias: cnt_ident.clone(),
    });

    // Combine join-key `IS NOT NULL` guards with parenthesized original WHERE.
    let mut g_where: Option<Expr> = None;
    for kcol in &g_keys {
        let not_null = Expr::IsNotNull(Box::new(qualified_col(&sides[g_side], kcol)));
        g_where = Some(match g_where {
            None => not_null,
            Some(prev) => Expr::BinaryOp {
                left: Box::new(prev),
                op: BinaryOperator::And,
                right: Box::new(not_null),
            },
        });
    }
    if let Some(orig) = &select.selection {
        let nested = Expr::Nested(Box::new(orig.clone()));
        g_where = Some(match g_where {
            None => nested,
            Some(prev) => Expr::BinaryOp {
                left: Box::new(prev),
                op: BinaryOperator::And,
                right: Box::new(nested),
            },
        });
    }

    let g_cte = build_cte(
        ea_g_ident.clone(),
        plain_select(
            g_proj,
            table_factor_from_side(&sides[g_side]),
            g_where,
            g_group_by,
        ),
    );

    // CTE 2: `__sof_ea_m`
    let mut m_proj = Vec::with_capacity(m_keys.len() + 1);
    let mut m_group_by = Vec::with_capacity(m_keys.len());
    let mut m_where: Option<Expr> = None;
    for (kidx, kcol) in m_keys.iter().enumerate() {
        m_proj.push(SelectItem::ExprWithAlias {
            expr: qualified_col(&sides[m_side], kcol),
            alias: Ident::with_quote('"', format!("{RESERVED_RELATION_PREFIX}k{kidx}")),
        });
        m_group_by.push(Expr::Value(Value::Number((kidx + 1).to_string(), false)));
        let not_null = Expr::IsNotNull(Box::new(qualified_col(&sides[m_side], kcol)));
        m_where = Some(match m_where {
            None => not_null,
            Some(prev) => Expr::BinaryOp {
                left: Box::new(prev),
                op: BinaryOperator::And,
                right: Box::new(not_null),
            },
        });
    }
    m_proj.push(SelectItem::ExprWithAlias {
        expr: count_star_expr(),
        alias: cnt_ident.clone(),
    });

    let m_cte = build_cte(
        ea_m_ident.clone(),
        plain_select(
            m_proj,
            table_factor_from_side(&sides[m_side]),
            m_where,
            m_group_by,
        ),
    );

    // Outer SELECT over `"__sof_ea_g" JOIN "__sof_ea_m"`.
    let outer_proj: Vec<SelectItem> = outputs
        .into_iter()
        .map(|out| match out {
            OutputProjection::GroupCol { group_idx, alias } => SelectItem::ExprWithAlias {
                expr: Expr::CompoundIdentifier(vec![
                    ea_g_ident.clone(),
                    Ident::with_quote('"', format!("{RESERVED_RELATION_PREFIX}g{group_idx}")),
                ]),
                alias,
            },
            OutputProjection::CountStar { alias } => SelectItem::ExprWithAlias {
                expr: sum_count_expr(),
                alias,
            },
        })
        .collect();

    let mut outer_on: Option<Expr> = None;
    for kidx in 0..join_pairs.len() {
        let k_ident = Ident::with_quote('"', format!("{RESERVED_RELATION_PREFIX}k{kidx}"));
        let eq = Expr::BinaryOp {
            left: Box::new(Expr::CompoundIdentifier(vec![
                ea_g_ident.clone(),
                k_ident.clone(),
            ])),
            op: BinaryOperator::Eq,
            right: Box::new(Expr::CompoundIdentifier(vec![ea_m_ident.clone(), k_ident])),
        };
        outer_on = Some(match outer_on {
            None => eq,
            Some(prev) => Expr::BinaryOp {
                left: Box::new(prev),
                op: BinaryOperator::And,
                right: Box::new(eq),
            },
        });
    }

    let outer_group_by: Vec<Expr> = (0..group_cols.len())
        .map(|gidx| {
            Expr::CompoundIdentifier(vec![
                ea_g_ident.clone(),
                Ident::with_quote('"', format!("{RESERVED_RELATION_PREFIX}g{gidx}")),
            ])
        })
        .collect();

    let mut outer_select = plain_select(
        outer_proj,
        TableWithJoins {
            relation: bare_table(ea_g_ident),
            joins: vec![Join {
                relation: bare_table(ea_m_ident),
                global: false,
                join_operator: JoinOperator::Inner(JoinConstraint::On(outer_on?)),
            }],
        },
        None,
        outer_group_by,
    );
    // Preserve any empty/default fields cleanly.
    outer_select.distinct = None;

    Some(Query {
        with: Some(With {
            with_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
            recursive: false,
            cte_tables: vec![g_cte, m_cte],
        }),
        body: Box::new(SetExpr::Select(Box::new(outer_select))),
        order_by: rewritten_order_by,
        limit: query.limit.clone(),
        limit_by: Vec::new(),
        offset: query.offset.clone(),
        fetch: query.fetch.clone(),
        locks: Vec::new(),
        for_clause: None,
        settings: None,
        format_clause: None,
    })
}

fn bare_table(ident: Ident) -> TableFactor {
    TableFactor::Table {
        name: ObjectName(vec![ident]),
        alias: None,
        args: None,
        with_hints: Vec::new(),
        version: None,
        with_ordinality: false,
        partitions: Vec::new(),
        json_path: None,
        sample: None,
    }
}

fn table_factor_from_side(side: &SideInfo) -> TableWithJoins {
    TableWithJoins {
        relation: TableFactor::Table {
            name: side.table_name.clone(),
            alias: side.table_alias.clone(),
            args: None,
            with_hints: Vec::new(),
            version: None,
            with_ordinality: false,
            partitions: Vec::new(),
            json_path: None,
            sample: None,
        },
        joins: Vec::new(),
    }
}

fn build_cte(alias_ident: Ident, select: Select) -> Cte {
    Cte {
        alias: TableAlias {
            name: alias_ident,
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
        materialized: None,
        closing_paren_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
    }
}

fn plain_select(
    projection: Vec<SelectItem>,
    from: TableWithJoins,
    selection: Option<Expr>,
    group_by: Vec<Expr>,
) -> Select {
    Select {
        select_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
        distinct: None,
        top: None,
        top_before_distinct: false,
        projection,
        into: None,
        from: vec![from],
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

#[cfg(test)]
mod tests {
    use sqlparser::ast::Statement;
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    use super::*;
    use crate::sqlquery::engine::ColumnSchema;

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

    fn default_schemas() -> HashMap<String, TableSchema> {
        let mut map = HashMap::new();
        map.insert(
            "observations".to_string(),
            schema(&[
                ("id", ColumnFhirType::String("id".into())),
                ("subject_id", ColumnFhirType::String("string".into())),
                ("category_code", ColumnFhirType::String("code".into())),
                ("status", ColumnFhirType::String("code".into())),
                ("val_int", ColumnFhirType::Integer),
                ("val_dec", ColumnFhirType::Decimal),
                ("flag", ColumnFhirType::Boolean),
            ]),
        );
        map.insert(
            "procedures".to_string(),
            schema(&[
                ("id", ColumnFhirType::String("id".into())),
                ("subject_id", ColumnFhirType::String("string".into())),
                ("proc_code", ColumnFhirType::String("code".into())),
                ("val_int", ColumnFhirType::Integer),
                ("val_dec", ColumnFhirType::Decimal),
                ("flag", ColumnFhirType::Boolean),
            ]),
        );
        map
    }

    fn rewrite(sql: &str) -> String {
        let mut stmts = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap();
        let Statement::Query(mut q) = stmts.remove(0) else {
            panic!("expected query");
        };
        rewrite_double_eager_agg(&mut q, &default_schemas());
        q.to_string()
    }

    #[test]
    fn rewrites_basic_grouped_inner_join_count_with_null_guards_and_order_limit() {
        let sql = "\
            SELECT o.category_code, COUNT(*) AS n \
            FROM observations o \
            JOIN procedures p ON p.subject_id = o.subject_id \
            WHERE o.status = 'final' OR o.status = 'amended' \
            GROUP BY o.category_code \
            ORDER BY n DESC, o.category_code \
            LIMIT 10 OFFSET 2";
        let out = rewrite(sql);
        assert!(
            out.contains("\"_sof_ea_g\"".replace("_sof_", "__sof_").as_str()),
            "{out}"
        );
        assert!(out.contains("\"__sof_ea_m\""), "{out}");
        assert!(out.contains("o.subject_id IS NOT NULL"), "{out}");
        assert!(out.contains("p.subject_id IS NOT NULL"), "{out}");
        assert!(
            out.contains(
                "o.subject_id IS NOT NULL AND (o.status = 'final' OR o.status = 'amended')"
            ),
            "OR predicate in WHERE must be parenthesized:\n{out}"
        );
        assert!(
            out.contains("CAST(sum(\"__sof_ea_g\".\"__sof_cnt\" * \"__sof_ea_m\".\"__sof_cnt\") AS BIGINT) AS n"),
            "{out}"
        );
        assert!(
            out.contains("ORDER BY n DESC, \"__sof_ea_g\".\"__sof_g0\" LIMIT 10 OFFSET 2"),
            "{out}"
        );
    }

    #[test]
    fn rewrites_symmetric_right_side_grouping_and_group_col_equal_to_join_key() {
        let right = "\
            SELECT p.proc_code, COUNT(*) \
            FROM observations o JOIN procedures p ON o.subject_id = p.subject_id \
            GROUP BY 1";
        let out = rewrite(right);
        assert!(
            out.contains("\"__sof_ea_g\" AS (SELECT p.proc_code"),
            "{out}"
        );
        assert!(out.contains("AS count"), "{out}");

        let same_col = "\
            SELECT o.subject_id, COUNT(*) AS n \
            FROM observations o JOIN procedures p ON o.subject_id = p.subject_id \
            GROUP BY o.subject_id";
        let out2 = rewrite(same_col);
        assert!(out2.contains("\"__sof_g0\""), "{out2}");
        assert!(out2.contains("\"__sof_k0\""), "{out2}");
    }

    #[test]
    fn rejects_all_unsafe_shapes() {
        let cases = [
            // Outer joins
            "SELECT o.category_code, COUNT(*) FROM observations o LEFT JOIN procedures p ON p.subject_id = o.subject_id GROUP BY o.category_code",
            "SELECT o.category_code, COUNT(*) FROM observations o RIGHT JOIN procedures p ON p.subject_id = o.subject_id GROUP BY o.category_code",
            "SELECT o.category_code, COUNT(*) FROM observations o FULL JOIN procedures p ON p.subject_id = o.subject_id GROUP BY o.category_code",
            // HAVING
            "SELECT o.category_code, COUNT(*) AS n FROM observations o JOIN procedures p ON p.subject_id = o.subject_id GROUP BY o.category_code HAVING COUNT(*) > 5",
            // DISTINCT
            "SELECT DISTINCT o.category_code, COUNT(*) FROM observations o JOIN procedures p ON p.subject_id = o.subject_id GROUP BY o.category_code",
            // WHERE touching multiplier table B
            "SELECT o.category_code, COUNT(*) FROM observations o JOIN procedures p ON p.subject_id = o.subject_id WHERE p.proc_code = 'X' GROUP BY o.category_code",
            // Numeric join key or numeric group key
            "SELECT o.category_code, COUNT(*) FROM observations o JOIN procedures p ON p.val_dec = o.val_dec GROUP BY o.category_code",
            "SELECT o.val_dec, COUNT(*) FROM observations o JOIN procedures p ON p.subject_id = o.subject_id GROUP BY o.val_dec",
            // Cross-type join key
            "SELECT o.category_code, COUNT(*) FROM observations o JOIN procedures p ON p.val_int = o.subject_id GROUP BY o.category_code",
            // COUNT(expr) / COUNT(DISTINCT *) / SUM
            "SELECT o.category_code, COUNT(o.status) FROM observations o JOIN procedures p ON p.subject_id = o.subject_id GROUP BY o.category_code",
            "SELECT o.category_code, SUM(o.val_int) FROM observations o JOIN procedures p ON p.subject_id = o.subject_id GROUP BY o.category_code",
            // Ungrouped COUNT(*) (empty join would return 1 row of 0, not 0 rows)
            "SELECT COUNT(*) FROM observations o JOIN procedures p ON p.subject_id = o.subject_id",
            // Grouping on both tables
            "SELECT o.category_code, p.proc_code, COUNT(*) FROM observations o JOIN procedures p ON p.subject_id = o.subject_id GROUP BY o.category_code, p.proc_code",
            // Unknown relation (CTE or un-schematized view)
            "WITH x AS (SELECT subject_id FROM procedures) SELECT o.category_code, COUNT(*) FROM observations o JOIN x p ON p.subject_id = o.subject_id GROUP BY o.category_code",
            // Ambiguous unqualified column in WHERE
            "SELECT o.category_code, COUNT(*) FROM observations o JOIN procedures p ON p.subject_id = o.subject_id WHERE id = '1' GROUP BY o.category_code",
            // Parenthesized integer literal in GROUP BY / ORDER BY is a constant, not an ordinal
            "SELECT o.category_code, COUNT(*) FROM observations o JOIN procedures p ON p.subject_id = o.subject_id GROUP BY (1)",
            "SELECT o.status, o.category_code, COUNT(*) FROM observations o JOIN procedures p ON p.subject_id = o.subject_id GROUP BY o.status, (2)",
            "SELECT o.category_code, COUNT(*) AS n FROM observations o JOIN procedures p ON p.subject_id = o.subject_id GROUP BY o.category_code ORDER BY (1)",
            // Fallible WHERE expressions (cast, division, functions) must not be pushed ahead of JOIN
            "SELECT o.category_code, COUNT(*) FROM observations o JOIN procedures p ON p.subject_id = o.subject_id WHERE o.status::bigint > 0 GROUP BY o.category_code",
            "SELECT o.category_code, COUNT(*) FROM observations o JOIN procedures p ON p.subject_id = o.subject_id WHERE 1 / o.val_int > 0 GROUP BY o.category_code",
            // CompoundFieldAccess / subscript in WHERE
            "SELECT o.category_code, COUNT(*) FROM observations o JOIN procedures p ON p.subject_id = o.subject_id WHERE o.status[1] = 'x' GROUP BY o.category_code",
        ];
        for sql in cases {
            let out = rewrite(sql);
            assert!(
                !out.contains("__sof_ea_g"),
                "unsafe query must NOT be rewritten:\ninput: {sql}\noutput: {out}"
            );
        }
    }

    #[test]
    fn order_by_parenthesized_output_alias_keeps_output_alias_precedence() {
        let sql = "\
            SELECT o.val_int AS grp, COUNT(*) AS val_int \
            FROM observations o JOIN procedures p ON p.subject_id = o.subject_id \
            GROUP BY o.val_int \
            ORDER BY (val_int) ASC, grp ASC LIMIT 1";
        let out = rewrite(sql);
        assert!(out.contains("\"__sof_ea_g\""), "{out}");
        assert!(
            out.contains("ORDER BY (val_int) ASC, grp ASC LIMIT 1"),
            "parenthesized output alias `(val_int)` must NOT be rebound to input column `o.val_int`:\n{out}"
        );
    }
}
