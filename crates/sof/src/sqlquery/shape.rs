//! Positive-allowlist shape classifier for SQL Query / SQL View peek mode.
//!
//! Peek mode runs each leaf ViewDefinition over a bounded slice rather than the
//! whole type. To choose between the adaptive RowWise page loop and the OneShot
//! growth ladder, and to assign honest `X-HFS-Peek` receipt fidelity
//! (`exact`, `subset`, `estimate`) and `joins=unaligned` flags, the handler
//! classifies the subject SQL and every SQL View node in its dependency graph.
//!
//! This module is a **positive allowlist**: a parse error or any construct not
//! explicitly recognised produces `row_wise = false, monotone = false` so the
//! receipt degrades conservatively to `estimate`.

use std::collections::HashMap;
use std::ops::ControlFlow;

use sqlparser::ast::{
    BinaryOperator, Distinct, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments,
    GroupByExpr, Ident, JoinConstraint, JoinOperator, ObjectName, Query, Select, SelectItem,
    SetExpr, SetOperator, SetQuantifier, Statement, TableFactor, TableWithJoins, UnaryOperator,
    Value, Visit, Visitor, WildcardAdditionalOptions,
};
use sqlparser::parser::Parser;

use super::NativeDialect;

/// Classification of one SQL query (a Library subject or an interior SQL View).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryShape {
    /// True when the SQL is a single plain `SELECT` over one unqualified table
    /// with no joins, CTEs, set operations, aggregates, windows, `DISTINCT`,
    /// `ORDER BY`, `LIMIT`/`OFFSET`/`FETCH`, or subqueries, and every
    /// projection/WHERE expression is on the positive allowlist.
    ///
    /// Plan-level callers must also verify that the plan holds exactly one
    /// node, no SQL Views, and that [`Self::row_wise_label`] resolves to a
    /// `PlanNode::Leaf`.
    pub row_wise: bool,
    /// When [`Self::row_wise`] is true, the lookup key
    /// ([`NativeDialect::relation_key`]) of the single table read by the query.
    pub row_wise_label: Option<String>,
    /// True when adding rows to the input relations can only add (never remove
    /// or alter) rows in the output multiset, and every construct is on the
    /// positive allowlist.
    pub monotone: bool,
    /// True when the query invokes any time-, random-, or session-dependent
    /// function (or SQLite date/time function with `'now'` or no timestring
    /// argument). Forces `complete=?0, fidelity=estimate` in every mode.
    pub volatile: bool,
    /// True when the top-level query specifies an explicit `ORDER BY` clause.
    pub has_top_level_order_by: bool,
    /// Weighted count of external relation uses in the query's AST (self-joins
    /// and aliases count each occurrence; CTE references expand to the sum of
    /// relation uses in the CTE body). Used to decide `joins=unaligned`.
    pub relation_uses: usize,
}

impl QueryShape {
    fn fallback() -> Self {
        Self {
            row_wise: false,
            row_wise_label: None,
            monotone: false,
            volatile: false,
            has_top_level_order_by: false,
            relation_uses: 0,
        }
    }
}

/// Classifies `sql` under `dialect`, treating every external (non-CTE) table
/// reference as weight `1`.
pub fn classify_query_shape(sql: &str, dialect: NativeDialect) -> QueryShape {
    classify_query_shape_with_weights(sql, dialect, &HashMap::new())
}

/// Classifies `sql` under `dialect`, using `label_weights` (keyed by
/// [`NativeDialect::relation_key`]) to weight external relation references when
/// computing [`QueryShape::relation_uses`]. External labels absent from
/// `label_weights` default to weight `1`.
pub fn classify_query_shape_with_weights(
    sql: &str,
    dialect: NativeDialect,
    label_weights: &HashMap<String, usize>,
) -> QueryShape {
    let Ok(statements) = Parser::parse_sql(dialect.parser_dialect().as_ref(), sql) else {
        return QueryShape::fallback();
    };
    let [Statement::Query(query)] = statements.as_slice() else {
        return QueryShape::fallback();
    };

    let volatile = has_volatile_call(query);
    let has_top_level_order_by = query_has_top_level_order_by(query);
    let row_wise_label = extract_row_wise_label(query, dialect);
    let row_wise = row_wise_label.is_some();
    let monotone = !volatile && is_monotone_query(query, dialect);
    let relation_uses = count_query_relation_uses(query, dialect, label_weights, &[]);

    QueryShape {
        row_wise,
        row_wise_label,
        monotone,
        volatile,
        has_top_level_order_by,
        relation_uses,
    }
}

/// True when `query` (or a single parenthesized query body) carries an
/// explicit `ORDER BY` clause.
fn query_has_top_level_order_by(query: &Query) -> bool {
    if query
        .order_by
        .as_ref()
        .is_some_and(|ob| !ob.exprs.is_empty())
    {
        return true;
    }
    if let SetExpr::Query(inner) = query.body.as_ref() {
        return query_has_top_level_order_by(inner);
    }
    false
}

/// Returns `Some(label_key)` iff `query` satisfies every `row_wise` rule:
/// - no `WITH`, `ORDER BY`, `LIMIT`, `OFFSET`, `FETCH`, `LIMIT BY`, locks, etc.
/// - body is a single `Select` with no `DISTINCT`, `TOP`, `GROUP BY`, `HAVING`,
///   `QUALIFY`, `NAMED WINDOW`, `LATERAL VIEWS`, `INTO`, etc.
/// - `FROM` has exactly one `TableFactor::Table { args: None, .. }` with no
///   joins and a single-part unqualified name
/// - projection and `WHERE` use only allowlisted pure scalar expressions (which
///   automatically excludes aggregates, windows, volatile calls, and subqueries).
fn extract_row_wise_label(query: &Query, dialect: NativeDialect) -> Option<String> {
    if query.with.is_some()
        || query.order_by.is_some()
        || query.limit.is_some()
        || !query.limit_by.is_empty()
        || query.offset.is_some()
        || query.fetch.is_some()
        || !query.locks.is_empty()
        || query.for_clause.is_some()
        || query.settings.is_some()
        || query.format_clause.is_some()
    {
        return None;
    }
    let SetExpr::Select(select) = query.body.as_ref() else {
        return None;
    };
    if select.distinct.is_some() || !select_has_no_clauses_forbidden_in_monotone(select) {
        return None;
    }
    let [from] = select.from.as_slice() else {
        return None;
    };
    if !from.joins.is_empty() {
        return None;
    }
    let TableFactor::Table {
        name,
        args: None,
        with_hints,
        version: None,
        partitions,
        json_path: None,
        sample: None,
        ..
    } = &from.relation
    else {
        return None;
    };
    if !with_hints.is_empty() || !partitions.is_empty() {
        return None;
    }
    let ident = single_part_ident(name)?;

    if select.projection.is_empty() || !select.projection.iter().all(is_allowlisted_select_item) {
        return None;
    }
    if let Some(selection) = &select.selection
        && !is_allowlisted_expr(selection)
    {
        return None;
    }

    Some(dialect.relation_key(ident))
}

fn select_has_no_clauses_forbidden_in_monotone(select: &Select) -> bool {
    let empty_group_by = matches!(
        &select.group_by,
        GroupByExpr::Expressions(exprs, mods) if exprs.is_empty() && mods.is_empty()
    );
    select.into.is_none()
        && select.top.is_none()
        && empty_group_by
        && select.having.is_none()
        && select.qualify.is_none()
        && select.named_window.is_empty()
        && select.lateral_views.is_empty()
        && select.cluster_by.is_empty()
        && select.distribute_by.is_empty()
        && select.sort_by.is_empty()
        && select.value_table_mode.is_none()
        && select.prewhere.is_none()
        && select.connect_by.is_none()
}

/// Positive allowlist for monotonicity.
fn is_monotone_query(query: &Query, dialect: NativeDialect) -> bool {
    if query.limit.is_some()
        || !query.limit_by.is_empty()
        || query.offset.is_some()
        || query.fetch.is_some()
        || !query.locks.is_empty()
        || query.for_clause.is_some()
        || query.settings.is_some()
        || query.format_clause.is_some()
    {
        return false;
    }
    if let Some(order_by) = &query.order_by {
        if order_by.interpolate.is_some() {
            return false;
        }
        if !order_by
            .exprs
            .iter()
            .all(|ob| is_allowlisted_expr(&ob.expr))
        {
            return false;
        }
    }
    if let Some(with) = &query.with {
        if with.recursive {
            return false;
        }
        for cte in &with.cte_tables {
            if cte.from.is_some() || !is_monotone_query(&cte.query, dialect) {
                return false;
            }
        }
    }
    is_monotone_set_expr(&query.body, dialect)
}

fn is_monotone_set_expr(body: &SetExpr, dialect: NativeDialect) -> bool {
    match body {
        SetExpr::Select(select) => is_monotone_select(select, dialect),
        SetExpr::Query(inner) => is_monotone_query(inner, dialect),
        SetExpr::SetOperation {
            op: SetOperator::Union,
            set_quantifier,
            left,
            right,
        } => {
            matches!(
                set_quantifier,
                SetQuantifier::None | SetQuantifier::All | SetQuantifier::Distinct
            ) && is_monotone_set_expr(left, dialect)
                && is_monotone_set_expr(right, dialect)
        }
        SetExpr::Values(values) => values
            .rows
            .iter()
            .all(|row| row.iter().all(is_allowlisted_expr)),
        // EXCEPT, INTERSECT, INSERT, UPDATE, TABLE are not monotone.
        _ => false,
    }
}

fn is_monotone_select(select: &Select, dialect: NativeDialect) -> bool {
    if !select_has_no_clauses_forbidden_in_monotone(select) {
        return false;
    }
    // `DISTINCT` is monotone; `DISTINCT ON (...)` is not (depends on which
    // representative row appears first).
    match &select.distinct {
        None | Some(Distinct::Distinct) => {}
        Some(Distinct::On(_)) => return false,
    }
    if select.projection.is_empty() || !select.projection.iter().all(is_allowlisted_select_item) {
        return false;
    }
    if let Some(selection) = &select.selection
        && !is_allowlisted_expr(selection)
    {
        return false;
    }
    select
        .from
        .iter()
        .all(|twj| is_monotone_table_with_joins(twj, dialect))
}

fn is_monotone_table_with_joins(twj: &TableWithJoins, dialect: NativeDialect) -> bool {
    if !is_monotone_table_factor(&twj.relation, dialect) {
        return false;
    }
    for join in &twj.joins {
        if join.global {
            return false;
        }
        if !is_monotone_table_factor(&join.relation, dialect) {
            return false;
        }
        let ok_op = match &join.join_operator {
            JoinOperator::Inner(constraint) => is_monotone_join_constraint(constraint),
            JoinOperator::CrossJoin => true,
            _ => false,
        };
        if !ok_op {
            return false;
        }
    }
    true
}

fn is_monotone_join_constraint(constraint: &JoinConstraint) -> bool {
    match constraint {
        JoinConstraint::On(expr) => is_allowlisted_expr(expr),
        JoinConstraint::Using(_) | JoinConstraint::Natural | JoinConstraint::None => true,
    }
}

fn is_monotone_table_factor(factor: &TableFactor, dialect: NativeDialect) -> bool {
    match factor {
        TableFactor::Table {
            name,
            args: None,
            with_hints,
            version: None,
            partitions,
            json_path: None,
            sample: None,
            ..
        } => single_part_ident(name).is_some() && with_hints.is_empty() && partitions.is_empty(),
        TableFactor::Derived {
            lateral: false,
            subquery,
            ..
        } => is_monotone_query(subquery, dialect),
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => is_monotone_table_with_joins(table_with_joins, dialect),
        // Table-valued functions (`json_each(...)`, `unnest(...)`, etc.),
        // LATERAL derived tables, PIVOT/UNPIVOT, etc. are excluded.
        _ => false,
    }
}

fn is_allowlisted_select_item(item: &SelectItem) -> bool {
    match item {
        SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
            is_allowlisted_expr(expr)
        }
        SelectItem::Wildcard(opts) | SelectItem::QualifiedWildcard(_, opts) => {
            is_plain_wildcard(opts)
        }
    }
}

fn is_plain_wildcard(opts: &WildcardAdditionalOptions) -> bool {
    opts.opt_ilike.is_none()
        && opts.opt_exclude.is_none()
        && opts.opt_except.is_none()
        && opts.opt_replace.is_none()
        && opts.opt_rename.is_none()
}

/// Positive allowlist for scalar expressions.
///
/// Permits column references, literals/placeholders, casts, `CASE`, comparisons,
/// boolean ops, `IS [NOT] NULL/TRUE/FALSE/UNKNOWN`, `IS [NOT] DISTINCT FROM`,
/// `LIKE`/`ILIKE`, `BETWEEN`, `IN (list)`, arithmetic, string concat, JSON
/// extraction operators, and explicit pure scalar functions. Rejects every
/// subquery (`Subquery`, `Exists`, `InSubquery`, `AnyOp`, `AllOp`), aggregate,
/// window (`OVER`), `FILTER`, `WITHIN GROUP`, `DISTINCT` function argument,
/// volatile function, and any unrecognised AST node.
fn is_allowlisted_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Identifier(ident) => !is_bare_volatile_keyword(ident),
        Expr::CompoundIdentifier(_) => true,
        Expr::Value(_) => true,
        Expr::TypedString { .. } => true,
        Expr::Nested(inner) | Expr::Collate { expr: inner, .. } => is_allowlisted_expr(inner),
        Expr::UnaryOp { op, expr } => {
            matches!(
                op,
                UnaryOperator::Plus
                    | UnaryOperator::Minus
                    | UnaryOperator::Not
                    | UnaryOperator::PGBitwiseNot
            ) && is_allowlisted_expr(expr)
        }
        Expr::BinaryOp { left, op, right } => {
            is_allowlisted_binary_op(op) && is_allowlisted_expr(left) && is_allowlisted_expr(right)
        }
        Expr::IsNull(e)
        | Expr::IsNotNull(e)
        | Expr::IsTrue(e)
        | Expr::IsNotTrue(e)
        | Expr::IsFalse(e)
        | Expr::IsNotFalse(e)
        | Expr::IsUnknown(e)
        | Expr::IsNotUnknown(e) => is_allowlisted_expr(e),
        Expr::IsDistinctFrom(l, r) | Expr::IsNotDistinctFrom(l, r) => {
            is_allowlisted_expr(l) && is_allowlisted_expr(r)
        }
        Expr::Between {
            expr, low, high, ..
        } => is_allowlisted_expr(expr) && is_allowlisted_expr(low) && is_allowlisted_expr(high),
        Expr::InList { expr, list, .. } => {
            is_allowlisted_expr(expr) && list.iter().all(is_allowlisted_expr)
        }
        Expr::Like { expr, pattern, .. }
        | Expr::ILike { expr, pattern, .. }
        | Expr::SimilarTo { expr, pattern, .. } => {
            is_allowlisted_expr(expr) && is_allowlisted_expr(pattern)
        }
        Expr::Case {
            operand,
            conditions,
            results,
            else_result,
        } => {
            operand.as_deref().is_none_or(is_allowlisted_expr)
                && conditions.iter().all(is_allowlisted_expr)
                && results.iter().all(is_allowlisted_expr)
                && else_result.as_deref().is_none_or(is_allowlisted_expr)
        }
        Expr::Cast { expr, .. } => is_allowlisted_expr(expr),
        Expr::Extract { expr, .. } => is_allowlisted_expr(expr),
        Expr::Position { expr, r#in } => is_allowlisted_expr(expr) && is_allowlisted_expr(r#in),
        Expr::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => {
            is_allowlisted_expr(expr)
                && substring_from.as_deref().is_none_or(is_allowlisted_expr)
                && substring_for.as_deref().is_none_or(is_allowlisted_expr)
        }
        Expr::Trim {
            expr,
            trim_what,
            trim_characters,
            ..
        } => {
            is_allowlisted_expr(expr)
                && trim_what.as_deref().is_none_or(is_allowlisted_expr)
                && trim_characters
                    .as_ref()
                    .is_none_or(|chars| chars.iter().all(is_allowlisted_expr))
        }
        Expr::Overlay {
            expr,
            overlay_what,
            overlay_from,
            overlay_for,
        } => {
            is_allowlisted_expr(expr)
                && is_allowlisted_expr(overlay_what)
                && is_allowlisted_expr(overlay_from)
                && overlay_for.as_deref().is_none_or(is_allowlisted_expr)
        }
        Expr::Ceil { expr, .. } | Expr::Floor { expr, .. } => is_allowlisted_expr(expr),
        Expr::Interval(interval) => is_allowlisted_expr(&interval.value),
        Expr::Tuple(exprs) => exprs.iter().all(is_allowlisted_expr),
        Expr::Function(func) => is_allowlisted_pure_function(func),
        // Subquery, Exists, InSubquery, AnyOp, AllOp, ArraySubquery, and any
        // other construct are rejected.
        _ => false,
    }
}

fn is_allowlisted_binary_op(op: &BinaryOperator) -> bool {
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
            | BinaryOperator::Xor
            | BinaryOperator::BitwiseOr
            | BinaryOperator::BitwiseAnd
            | BinaryOperator::BitwiseXor
            | BinaryOperator::PGBitwiseShiftLeft
            | BinaryOperator::PGBitwiseShiftRight
            | BinaryOperator::Arrow
            | BinaryOperator::LongArrow
            | BinaryOperator::HashArrow
            | BinaryOperator::HashLongArrow
            | BinaryOperator::AtArrow
            | BinaryOperator::ArrowAt
            | BinaryOperator::HashMinus
            | BinaryOperator::AtQuestion
            | BinaryOperator::Question
            | BinaryOperator::QuestionAnd
            | BinaryOperator::QuestionPipe
            | BinaryOperator::PGRegexMatch
            | BinaryOperator::PGRegexIMatch
            | BinaryOperator::PGRegexNotMatch
            | BinaryOperator::PGRegexNotIMatch
    )
}

fn is_allowlisted_pure_function(func: &Function) -> bool {
    if func.over.is_some()
        || func.filter.is_some()
        || !func.within_group.is_empty()
        || func.uses_odbc_syntax
        || func.null_treatment.is_some()
    {
        return false;
    }
    if !matches!(func.parameters, FunctionArguments::None) {
        return false;
    }
    let Some(ident) = single_part_ident(&func.name) else {
        return false;
    };
    let lower = ident.value.to_ascii_lowercase();
    if is_volatile_function(func) {
        return false;
    }
    if PURE_SCALAR_FUNCTIONS
        .binary_search(&lower.as_str())
        .is_err()
    {
        return false;
    }
    match &func.args {
        FunctionArguments::List(arg_list) => {
            if arg_list.duplicate_treatment.is_some() || !arg_list.clauses.is_empty() {
                return false;
            }
            arg_list.args.iter().all(|arg| match arg {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => is_allowlisted_expr(e),
                _ => false,
            })
        }
        FunctionArguments::None | FunctionArguments::Subquery(_) => false,
    }
}

fn single_part_ident(name: &ObjectName) -> Option<&Ident> {
    match name.0.as_slice() {
        [ident] => Some(ident),
        _ => None,
    }
}

/// Scans the entire AST (including CTEs, subqueries, ORDER BY, HAVING, etc.)
/// for any volatile function or bare SQL time keyword.
fn has_volatile_call(query: &Query) -> bool {
    struct VolatileVisitor;
    impl Visitor for VolatileVisitor {
        type Break = ();
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::Function(func) if is_volatile_function(func) => ControlFlow::Break(()),
                Expr::Identifier(ident) if is_bare_volatile_keyword(ident) => {
                    ControlFlow::Break(())
                }
                _ => ControlFlow::Continue(()),
            }
        }
    }
    query.visit(&mut VolatileVisitor).is_break()
}

fn is_bare_volatile_keyword(ident: &Ident) -> bool {
    if ident.quote_style.is_some() {
        return false;
    }
    let lower = ident.value.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "current_date" | "current_time" | "current_timestamp" | "localtime" | "localtimestamp"
    )
}

fn is_volatile_function(func: &Function) -> bool {
    let Some(ident) = single_part_ident(&func.name) else {
        return false;
    };
    let lower = ident.value.to_ascii_lowercase();
    if VOLATILE_FUNCTIONS.binary_search(&lower.as_str()).is_ok()
        || lower.starts_with("random")
        || lower.starts_with("current_")
        || lower.ends_with("_timestamp")
        || lower.starts_with("localtime")
        || lower.starts_with("uuid_generate")
    {
        return true;
    }
    // PostgreSQL `age(timestamp)` (1 arg) subtracts from `current_date`;
    // `age(ts1, ts2)` (2 args) is pure.
    if lower == "age" {
        let arg_count = match &func.args {
            FunctionArguments::List(l) => l.args.len(),
            _ => 0,
        };
        return arg_count < 2;
    }
    // SQLite date/time functions with `'now'` or missing timestring default to
    // the current clock.
    if matches!(
        lower.as_str(),
        "date" | "time" | "datetime" | "julianday" | "strftime" | "unixepoch"
    ) {
        return sqlite_datetime_is_volatile(&lower, &func.args);
    }
    false
}

fn sqlite_datetime_is_volatile(lower: &str, args: &FunctionArguments) -> bool {
    let FunctionArguments::List(list) = args else {
        return true;
    };
    let min_args = if lower == "strftime" { 2 } else { 1 };
    if list.args.len() < min_args {
        return true;
    }
    list.args.iter().any(|arg| match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => expr_is_now_literal(e),
        _ => false,
    })
}

fn expr_is_now_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => expr_is_now_literal(inner),
        Expr::Value(Value::SingleQuotedString(s)) => s.trim().eq_ignore_ascii_case("now"),
        _ => false,
    }
}

/// Weighted count of external relation uses in `query`.
///
/// CTE frames map each CTE's lookup key to the weighted relation-use count of
/// its body so `WITH c AS (SELECT * FROM v) SELECT * FROM c a JOIN c b` counts
/// as 2 uses, whereas `WITH c AS (SELECT * FROM v) SELECT * FROM c` counts as 1.
fn count_query_relation_uses(
    query: &Query,
    dialect: NativeDialect,
    label_weights: &HashMap<String, usize>,
    outer_ctes: &[HashMap<String, usize>],
) -> usize {
    let mut frames: Vec<HashMap<String, usize>> = outer_ctes.to_vec();
    if let Some(with) = &query.with {
        let mut frame = HashMap::new();
        for cte in &with.cte_tables {
            let key = dialect.relation_key(&cte.alias.name);
            let mut body_frames = frames.clone();
            body_frames.push(frame.clone());
            let weight =
                count_query_relation_uses(&cte.query, dialect, label_weights, &body_frames);
            frame.insert(key, weight);
        }
        frames.push(frame);
    }
    count_set_expr_relation_uses(&query.body, dialect, label_weights, &frames)
}

fn count_set_expr_relation_uses(
    body: &SetExpr,
    dialect: NativeDialect,
    label_weights: &HashMap<String, usize>,
    frames: &[HashMap<String, usize>],
) -> usize {
    match body {
        SetExpr::Select(select) => {
            let mut total = 0usize;
            for twj in &select.from {
                total = total.saturating_add(count_twj_relation_uses(
                    twj,
                    dialect,
                    label_weights,
                    frames,
                ));
            }
            // Also count external relations referenced inside subqueries in
            // projection / WHERE / HAVING so semi-joins / scalar subqueries
            // over another relation count as multi-relation too.
            for item in &select.projection {
                match item {
                    SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => {
                        total = total.saturating_add(count_expr_subquery_uses(
                            e,
                            dialect,
                            label_weights,
                            frames,
                        ));
                    }
                    _ => {}
                }
            }
            if let Some(sel) = &select.selection {
                total = total.saturating_add(count_expr_subquery_uses(
                    sel,
                    dialect,
                    label_weights,
                    frames,
                ));
            }
            if let Some(hav) = &select.having {
                total = total.saturating_add(count_expr_subquery_uses(
                    hav,
                    dialect,
                    label_weights,
                    frames,
                ));
            }
            total
        }
        SetExpr::Query(inner) => count_query_relation_uses(inner, dialect, label_weights, frames),
        SetExpr::SetOperation { left, right, .. } => {
            count_set_expr_relation_uses(left, dialect, label_weights, frames).saturating_add(
                count_set_expr_relation_uses(right, dialect, label_weights, frames),
            )
        }
        _ => 0,
    }
}

fn count_twj_relation_uses(
    twj: &TableWithJoins,
    dialect: NativeDialect,
    label_weights: &HashMap<String, usize>,
    frames: &[HashMap<String, usize>],
) -> usize {
    let mut total = count_table_factor_uses(&twj.relation, dialect, label_weights, frames);
    for join in &twj.joins {
        total = total.saturating_add(count_table_factor_uses(
            &join.relation,
            dialect,
            label_weights,
            frames,
        ));
        if let JoinOperator::Inner(JoinConstraint::On(e))
        | JoinOperator::LeftOuter(JoinConstraint::On(e))
        | JoinOperator::RightOuter(JoinConstraint::On(e))
        | JoinOperator::FullOuter(JoinConstraint::On(e)) = &join.join_operator
        {
            total =
                total.saturating_add(count_expr_subquery_uses(e, dialect, label_weights, frames));
        }
    }
    total
}

fn count_table_factor_uses(
    factor: &TableFactor,
    dialect: NativeDialect,
    label_weights: &HashMap<String, usize>,
    frames: &[HashMap<String, usize>],
) -> usize {
    match factor {
        TableFactor::Table {
            name, args: None, ..
        } => {
            let Some(ident) = single_part_ident(name) else {
                return 0;
            };
            let key = dialect.relation_key(ident);
            for frame in frames.iter().rev() {
                if let Some(&weight) = frame.get(&key) {
                    return weight;
                }
            }
            label_weights.get(&key).copied().unwrap_or(1)
        }
        TableFactor::Derived { subquery, .. } => {
            count_query_relation_uses(subquery, dialect, label_weights, frames)
        }
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => count_twj_relation_uses(table_with_joins, dialect, label_weights, frames),
        _ => 0,
    }
}

fn count_expr_subquery_uses(
    expr: &Expr,
    dialect: NativeDialect,
    label_weights: &HashMap<String, usize>,
    frames: &[HashMap<String, usize>],
) -> usize {
    struct SubqueryCounter<'a> {
        dialect: NativeDialect,
        label_weights: &'a HashMap<String, usize>,
        frames: &'a [HashMap<String, usize>],
        total: usize,
        depth: usize,
    }
    impl Visitor for SubqueryCounter<'_> {
        type Break = ();
        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            // Only count top-level nested subqueries directly; recursive calls
            // handle anything inside them.
            if self.depth == 0 {
                self.total = self.total.saturating_add(count_query_relation_uses(
                    query,
                    self.dialect,
                    self.label_weights,
                    self.frames,
                ));
            }
            self.depth += 1;
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
            self.depth -= 1;
            ControlFlow::Continue(())
        }
    }
    let mut counter = SubqueryCounter {
        dialect,
        label_weights,
        frames,
        total: 0,
        depth: 0,
    };
    let _ = expr.visit(&mut counter);
    counter.total
}

/// Pure, deterministic scalar functions allowed inside `row_wise` and
/// `monotone` queries (sorted for binary search).
///
/// Covers PostgreSQL pure scalars (from `native::POSTGRES_FUNCTIONS`) plus
/// standard SQLite pure scalars. Deliberately excludes:
/// - every aggregate (`count`, `sum`, `avg`, `min`, `max`, `total`,
///   `group_concat`, `string_agg`, `array_agg`, `json_agg`, `jsonb_agg`,
///   `json_group_array`, `any_value`, `bit_and`, `bit_or`, `bool_and`,
///   `bool_or`, `every`, `stddev*`, `var*`, `percentile_*`, `mode`, `corr`,
///   `covar_*`, `regr_*`, etc.);
/// - every window function (`row_number`, `rank`, `dense_rank`, `lag`, `lead`,
///   `first_value`, `last_value`, `nth_value`, `ntile`, `cume_dist`,
///   `percent_rank`);
/// - every set-returning function (`unnest`, `json*_array_elements*`);
/// - every volatile time-, random-, or session-dependent function (see
///   [`VOLATILE_FUNCTIONS`]; `age` with <2 args and SQLite date/time functions
///   with `'now'` or no timestring are rejected separately by
///   [`is_volatile_function`]).
pub(crate) const PURE_SCALAR_FUNCTIONS: &[&str] = &[
    "abs",
    "acos",
    "acosh",
    "age",
    "array_append",
    "array_cat",
    "array_length",
    "array_position",
    "array_prepend",
    "array_remove",
    "array_replace",
    "array_to_json",
    "array_to_string",
    "ascii",
    "asin",
    "asinh",
    "atan",
    "atan2",
    "atanh",
    "bit_length",
    "btrim",
    "cardinality",
    "cbrt",
    "ceil",
    "ceiling",
    "char",
    "char_length",
    "character_length",
    "chr",
    "coalesce",
    "concat",
    "concat_ws",
    "cos",
    "cosh",
    "cot",
    "date",
    "date_bin",
    "date_part",
    "date_trunc",
    "datetime",
    "decode",
    "degrees",
    "div",
    "encode",
    "exp",
    "extract",
    "floor",
    "format",
    "gcd",
    "glob",
    "greatest",
    "hex",
    "ifnull",
    "iif",
    "initcap",
    "instr",
    "isfinite",
    "json",
    "json_array",
    "json_array_length",
    "json_build_array",
    "json_build_object",
    "json_error_position",
    "json_extract",
    "json_extract_path",
    "json_extract_path_text",
    "json_insert",
    "json_object",
    "json_patch",
    "json_pretty",
    "json_quote",
    "json_remove",
    "json_replace",
    "json_set",
    "json_type",
    "json_typeof",
    "json_valid",
    "jsonb",
    "jsonb_array",
    "jsonb_array_length",
    "jsonb_build_array",
    "jsonb_build_object",
    "jsonb_extract",
    "jsonb_extract_path",
    "jsonb_extract_path_text",
    "jsonb_insert",
    "jsonb_object",
    "jsonb_patch",
    "jsonb_path_exists",
    "jsonb_path_query_array",
    "jsonb_path_query_first",
    "jsonb_remove",
    "jsonb_replace",
    "jsonb_set",
    "jsonb_type",
    "jsonb_typeof",
    "jsonb_valid",
    "julianday",
    "justify_days",
    "justify_hours",
    "justify_interval",
    "lcm",
    "least",
    "left",
    "length",
    "like",
    "likelihood",
    "likely",
    "ln",
    "log",
    "log10",
    "log2",
    "lower",
    "lpad",
    "ltrim",
    "make_date",
    "make_interval",
    "make_time",
    "make_timestamp",
    "make_timestamptz",
    "md5",
    "mod",
    "nullif",
    "num_nonnulls",
    "num_nulls",
    "octet_length",
    "overlay",
    "pi",
    "position",
    "pow",
    "power",
    "printf",
    "quote",
    "quote_ident",
    "quote_literal",
    "quote_nullable",
    "radians",
    "regexp_count",
    "regexp_instr",
    "regexp_like",
    "regexp_match",
    "regexp_replace",
    "regexp_split_to_array",
    "regexp_substr",
    "repeat",
    "replace",
    "reverse",
    "right",
    "round",
    "row_to_json",
    "rpad",
    "rtrim",
    "sha224",
    "sha256",
    "sha384",
    "sha512",
    "sign",
    "sin",
    "sinh",
    "soundex",
    "split_part",
    "sqrt",
    "starts_with",
    "strftime",
    "string_to_array",
    "strpos",
    "substr",
    "substring",
    "tan",
    "tanh",
    "time",
    "timediff",
    "timezone",
    "to_char",
    "to_date",
    "to_hex",
    "to_json",
    "to_jsonb",
    "to_number",
    "to_timestamp",
    "translate",
    "trim",
    "trim_scale",
    "trunc",
    "typeof",
    "unhex",
    "unicode",
    "unixepoch",
    "unlikely",
    "upper",
    "width_bucket",
    "zeroblob",
];

/// Always-volatile functions (time, random, session state). Sorted for binary
/// search.
pub(crate) const VOLATILE_FUNCTIONS: &[&str] = &[
    "changes",
    "clock_timestamp",
    "current_date",
    "current_time",
    "current_timestamp",
    "gen_random_uuid",
    "last_insert_rowid",
    "localtime",
    "localtimestamp",
    "now",
    "random",
    "randomblob",
    "sqlite_compileoption_get",
    "sqlite_compileoption_used",
    "sqlite_offset",
    "sqlite_source_id",
    "sqlite_version",
    "statement_timestamp",
    "timeofday",
    "total_changes",
    "transaction_timestamp",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sqlquery::native::POSTGRES_FUNCTIONS;

    const BOTH: [NativeDialect; 2] = [NativeDialect::Sqlite, NativeDialect::Postgres];

    /// Non-scalar functions present in `native::POSTGRES_FUNCTIONS` (aggregates,
    /// windows, set-returning functions). Kept in lockstep with
    /// `POSTGRES_FUNCTIONS` by `every_postgres_function_is_accounted_for`.
    const POSTGRES_NON_SCALAR_FUNCTIONS: &[&str] = &[
        "any_value",
        "array_agg",
        "avg",
        "bit_and",
        "bit_or",
        "bool_and",
        "bool_or",
        "corr",
        "count",
        "covar_pop",
        "covar_samp",
        "cume_dist",
        "dense_rank",
        "every",
        "first_value",
        "json_agg",
        "json_array_elements",
        "json_array_elements_text",
        "json_object_agg",
        "jsonb_agg",
        "jsonb_array_elements",
        "jsonb_array_elements_text",
        "jsonb_object_agg",
        "lag",
        "last_value",
        "lead",
        "max",
        "min",
        "mode",
        "nth_value",
        "ntile",
        "percent_rank",
        "percentile_cont",
        "percentile_disc",
        "rank",
        "regr_avgx",
        "regr_avgy",
        "regr_count",
        "regr_intercept",
        "regr_r2",
        "regr_slope",
        "regr_sxx",
        "regr_sxy",
        "regr_syy",
        "row_number",
        "stddev",
        "stddev_pop",
        "stddev_samp",
        "string_agg",
        "sum",
        "unnest",
        "var_pop",
        "var_samp",
        "variance",
    ];

    #[test]
    fn function_lists_are_sorted_and_disjoint() {
        for list in [
            PURE_SCALAR_FUNCTIONS,
            VOLATILE_FUNCTIONS,
            POSTGRES_NON_SCALAR_FUNCTIONS,
        ] {
            assert!(
                list.windows(2).all(|w| w[0] < w[1]),
                "list is not strictly sorted: {list:?}"
            );
        }
        for f in PURE_SCALAR_FUNCTIONS {
            assert!(
                VOLATILE_FUNCTIONS.binary_search(f).is_err(),
                "{f} must not be in both PURE_SCALAR_FUNCTIONS and VOLATILE_FUNCTIONS"
            );
            assert!(
                POSTGRES_NON_SCALAR_FUNCTIONS.binary_search(f).is_err(),
                "{f} must not be in both PURE_SCALAR_FUNCTIONS and POSTGRES_NON_SCALAR_FUNCTIONS"
            );
        }
    }

    #[test]
    fn every_postgres_function_is_accounted_for() {
        for f in POSTGRES_FUNCTIONS {
            let in_pure = PURE_SCALAR_FUNCTIONS.binary_search(f).is_ok();
            let in_volatile = VOLATILE_FUNCTIONS.binary_search(f).is_ok();
            let in_non_scalar = POSTGRES_NON_SCALAR_FUNCTIONS.binary_search(f).is_ok();
            assert!(
                in_pure || in_volatile || in_non_scalar,
                "POSTGRES_FUNCTIONS entry '{f}' is not classified in shape.rs"
            );
        }
    }

    #[test]
    fn row_wise_positive_cases() {
        for dialect in BOTH {
            let s = classify_query_shape("SELECT * FROM pts", dialect);
            assert!(s.row_wise);
            assert_eq!(s.row_wise_label.as_deref(), Some("pts"));
            assert!(s.monotone);
            assert!(!s.volatile);
            assert!(!s.has_top_level_order_by);
            assert_eq!(s.relation_uses, 1);

            let s = classify_query_shape(
                "SELECT id, lower(family) AS fam, CASE WHEN active THEN 1 ELSE 0 END \
                 FROM pts WHERE gender = 'female' AND length(id) > 2 AND age(a, b) IS NOT NULL",
                dialect,
            );
            assert!(s.row_wise, "{s:?}");
            assert!(s.monotone);
            assert!(!s.volatile);

            let s = classify_query_shape(
                "SELECT coalesce(family, 'x'), substr(id, 1, 3), CAST(x AS TEXT) \
                 FROM pts WHERE id LIKE 'p-%' AND score BETWEEN 1 AND 10 AND code IN ('a', 'b')",
                dialect,
            );
            assert!(s.row_wise, "{s:?}");
            assert!(s.monotone);
            assert!(!s.volatile);
        }

        // SQLite date/time functions with an explicit non-'now' column are pure.
        let s = classify_query_shape(
            "SELECT strftime('%Y', birth_date), datetime(birth_date), date(birth_date, '+1 day') FROM pts",
            NativeDialect::Sqlite,
        );
        assert!(s.row_wise, "{s:?}");
        assert!(s.monotone);
        assert!(!s.volatile);

        // PostgreSQL keeps quoted mixed-case label keys as written.
        let pg_quoted = classify_query_shape("SELECT * FROM \"Patients\"", NativeDialect::Postgres);
        assert_eq!(pg_quoted.row_wise_label.as_deref(), Some("Patients"));
        let sq_quoted = classify_query_shape("SELECT * FROM \"Patients\"", NativeDialect::Sqlite);
        assert_eq!(sq_quoted.row_wise_label.as_deref(), Some("patients"));
    }

    #[test]
    fn monotone_non_row_wise_cases() {
        let cases = [
            (
                "SELECT a.id, b.code FROM pts a INNER JOIN obs b ON a.id = b.subject_id",
                2,
                false,
            ),
            ("SELECT * FROM pts CROSS JOIN obs", 2, false),
            ("SELECT DISTINCT gender FROM pts", 1, false),
            ("SELECT id FROM pts UNION ALL SELECT id FROM obs", 2, false),
            ("SELECT id FROM pts UNION SELECT id FROM obs", 2, false),
            (
                "WITH f AS (SELECT id FROM pts WHERE gender = 'female') SELECT * FROM f",
                1,
                false,
            ),
            (
                "WITH f AS (SELECT id FROM pts) SELECT * FROM f a JOIN f b ON a.id = b.id",
                2,
                false,
            ),
            (
                "SELECT * FROM (SELECT id FROM pts WHERE active) AS sub",
                1,
                false,
            ),
            ("SELECT id FROM pts ORDER BY id", 1, true),
        ];
        for dialect in BOTH {
            for (sql, expected_uses, expected_order_by) in cases {
                let s = classify_query_shape(sql, dialect);
                assert!(!s.row_wise, "{dialect:?} {sql}: expected not row_wise");
                assert!(s.monotone, "{dialect:?} {sql}: expected monotone");
                assert!(!s.volatile, "{dialect:?} {sql}: expected not volatile");
                assert_eq!(s.relation_uses, expected_uses, "{dialect:?} {sql}");
                assert_eq!(
                    s.has_top_level_order_by, expected_order_by,
                    "{dialect:?} {sql}"
                );
            }
        }
    }

    #[test]
    fn adversarial_non_monotone_and_aggregate_table() {
        let aggregates = [
            "SELECT count(*) FROM pts",
            "SELECT sum(v) FROM pts",
            "SELECT avg(v) FROM pts",
            "SELECT min(v) FROM pts",
            "SELECT max(v) FROM pts",
            "SELECT total(v) FROM pts",
            "SELECT group_concat(v) FROM pts",
            "SELECT string_agg(v, ',') FROM pts",
            "SELECT array_agg(v) FROM pts",
            "SELECT json_agg(v) FROM pts",
            "SELECT jsonb_agg(v) FROM pts",
            "SELECT bool_and(v) FROM pts",
            "SELECT bool_or(v) FROM pts",
            "SELECT every(v) FROM pts",
            "SELECT stddev(v) FROM pts",
            "SELECT stddev_pop(v) FROM pts",
            "SELECT stddev_samp(v) FROM pts",
            "SELECT var_pop(v) FROM pts",
            "SELECT var_samp(v) FROM pts",
            "SELECT variance(v) FROM pts",
            "SELECT json_group_array(v) FROM pts",
            "SELECT any_value(v) FROM pts",
            "SELECT bit_and(v) FROM pts",
            "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY v) FROM pts",
            "SELECT count(*) FILTER (WHERE v > 0) FROM pts",
            "SELECT count(DISTINCT v) FROM pts",
            "SELECT gender, count(*) FROM pts GROUP BY gender",
            "SELECT gender FROM pts GROUP BY gender HAVING count(*) > 1",
        ];
        let other_non_monotone = [
            "SELECT DISTINCT ON (gender) id, gender FROM pts",
            "SELECT * FROM pts WHERE NOT (id IN (SELECT subject_id FROM obs))",
            "SELECT * FROM pts WHERE id IN (SELECT subject_id FROM obs)",
            "SELECT * FROM pts WHERE EXISTS (SELECT 1 FROM obs WHERE obs.subject_id = pts.id)",
            "SELECT * FROM pts WHERE NOT EXISTS (SELECT 1 FROM obs WHERE obs.subject_id = pts.id)",
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM obs) THEN 1 ELSE 0 END FROM pts",
            "SELECT * FROM pts WHERE score > ALL (SELECT score FROM obs)",
            "SELECT * FROM pts WHERE score > ANY (SELECT score FROM obs)",
            "SELECT * FROM pts WHERE score = (SELECT max(score) FROM obs)",
            "SELECT * FROM pts a JOIN obs b ON a.id = (SELECT c.id FROM obs c)",
            "SELECT (SELECT count(*) FROM obs) FROM pts",
            "SELECT * FROM pts LEFT JOIN obs ON pts.id = obs.subject_id",
            "SELECT * FROM pts RIGHT JOIN obs ON pts.id = obs.subject_id",
            "SELECT * FROM pts FULL OUTER JOIN obs ON pts.id = obs.subject_id",
            "SELECT id FROM pts EXCEPT SELECT subject_id FROM obs",
            "SELECT id FROM pts INTERSECT SELECT subject_id FROM obs",
            "SELECT id, row_number() OVER (ORDER BY id) FROM pts",
            "SELECT id, lower(id) OVER (PARTITION BY gender) FROM pts",
            "SELECT * FROM pts LIMIT 10",
            "SELECT * FROM pts ORDER BY id LIMIT 10",
            "SELECT * FROM pts OFFSET 5",
            "SELECT * FROM pts FETCH FIRST 5 ROWS ONLY",
            "SELECT * FROM json_each('[1,2,3]')",
            "SELECT * FROM pts, json_each(pts.codes)",
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n < 5) SELECT * FROM r",
            "SELECT unknown_custom_fn(id) FROM pts",
        ];

        for sql in aggregates.into_iter().chain(other_non_monotone) {
            for dialect in BOTH {
                let s = classify_query_shape(sql, dialect);
                assert!(!s.row_wise, "{dialect:?} `{sql}` must not be row_wise");
                assert!(!s.monotone, "{dialect:?} `{sql}` must not be monotone");
            }
        }
    }

    #[test]
    fn adversarial_volatile_table() {
        let volatile_queries = [
            "SELECT id, total_changes() FROM pts",
            "SELECT id, changes() FROM pts",
            "SELECT id, last_insert_rowid() FROM pts",
            "SELECT id, datetime('now') FROM pts",
            "SELECT id, date('now', '-1 day') FROM pts",
            "SELECT id, date() FROM pts",
            "SELECT id, time() FROM pts",
            "SELECT id, datetime() FROM pts",
            "SELECT id, julianday('now') FROM pts",
            "SELECT id, strftime('%Y') FROM pts",
            "SELECT id, strftime('%Y', 'now') FROM pts",
            "SELECT id, unixepoch() FROM pts",
            "SELECT id, unixepoch('now') FROM pts",
            "SELECT id, randomblob(4) FROM pts",
            "SELECT id, random() FROM pts",
            "SELECT id, now() FROM pts",
            "SELECT id, current_date FROM pts",
            "SELECT id, current_time FROM pts",
            "SELECT id, current_timestamp FROM pts",
            "SELECT id, localtime FROM pts",
            "SELECT id, localtimestamp FROM pts",
            "SELECT id, clock_timestamp() FROM pts",
            "SELECT id, statement_timestamp() FROM pts",
            "SELECT id, transaction_timestamp() FROM pts",
            "SELECT id, gen_random_uuid() FROM pts",
            "SELECT id, uuid_generate_v4() FROM pts",
            "SELECT id, age(birth_date) FROM pts",
            "SELECT * FROM pts ORDER BY random()",
        ];

        for sql in volatile_queries {
            for dialect in BOTH {
                let s = classify_query_shape(sql, dialect);
                assert!(!s.row_wise, "{dialect:?} `{sql}` must not be row_wise");
                assert!(!s.monotone, "{dialect:?} `{sql}` must not be monotone");
                assert!(s.volatile, "{dialect:?} `{sql}` must be volatile");
            }
        }
    }

    #[test]
    fn parse_errors_and_non_queries_degrade_conservatively() {
        for sql in [
            "SELECT (((",
            "SELECT FROM WHERE",
            "DELETE FROM pts",
            "SELECT * FROM pts; SELECT * FROM obs",
            "",
        ] {
            for dialect in BOTH {
                let s = classify_query_shape(sql, dialect);
                assert!(!s.row_wise);
                assert!(s.row_wise_label.is_none());
                assert!(!s.monotone);
                assert!(!s.volatile);
            }
        }
    }

    #[test]
    fn weighted_relation_uses_handles_self_joins_terminology_and_sql_views() {
        let mut weights = HashMap::new();
        weights.insert("pts".to_string(), 1);
        weights.insert("vs".to_string(), 0); // terminology table
        weights.insert("sv_one".to_string(), 1); // SQL View over 1 leaf
        weights.insert("sv_two".to_string(), 2); // SQL View over 2 leaves

        let self_join = classify_query_shape_with_weights(
            "SELECT a.id, b.id FROM pts a JOIN pts b ON a.id = b.id",
            NativeDialect::Sqlite,
            &weights,
        );
        assert_eq!(self_join.relation_uses, 2);

        let with_term = classify_query_shape_with_weights(
            "SELECT p.id FROM pts p JOIN vs ON p.code = vs.code",
            NativeDialect::Sqlite,
            &weights,
        );
        assert_eq!(with_term.relation_uses, 1);

        let sv_plus_leaf = classify_query_shape_with_weights(
            "SELECT * FROM sv_one JOIN pts ON sv_one.id = pts.id",
            NativeDialect::Sqlite,
            &weights,
        );
        assert_eq!(sv_plus_leaf.relation_uses, 2);

        let sv_two_only = classify_query_shape_with_weights(
            "SELECT * FROM sv_two",
            NativeDialect::Sqlite,
            &weights,
        );
        assert_eq!(sv_two_only.relation_uses, 2);
    }
}
