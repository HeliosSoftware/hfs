//! Conservative PostgreSQL CTE materialization (`AS MATERIALIZED`) for
//! non-peek, non-recursive, non-export SQL Queries.
//!
//! PostgreSQL 12+ inlines any non-recursive CTE referenced once (even if a
//! downstream pass-through CTE chains into multiple expression evaluations).
//! When a CTE joins two relations and computes an expensive expression such as
//! `regexp_like(...)` + `CAST(... AS TIMESTAMPTZ)`, inlining evaluates that
//! expression multiple times per joined row (once per downstream reference).
//!
//! Adding `AS MATERIALIZED` blocks predicate pushdown and join reordering, so
//! this pass is intentionally conservative and only marks a top-level CTE when
//! ALL of the following hold:
//!
//! 1. The query is non-recursive (`!with.recursive`) and the CTE carries no
//!    explicit materialization hint (`cte.materialized.is_none()`).
//! 2. The CTE body is a plain `SELECT` (no nested `WITH`, `GROUP BY`,
//!    `DISTINCT`, `HAVING`, `QUALIFY`, `LIMIT`/`OFFSET`/`FETCH`, or wildcards),
//!    contains a `JOIN`, contains no volatile functions (`random`,
//!    `clock_timestamp`), and projects at least one expensive computed column
//!    (`regexp_*`, regex match operator, `SIMILAR TO`, or
//!    `to_timestamp`/`to_date`/`to_number`).
//! 3. At least one of those expensive columns is evaluated 2 or more times
//!    downstream (directly or transitively through unmaterialized pass-through
//!    CTEs).
//! 4. No downstream consumer (direct or transitive) has an outer filter that
//!    could have pushed down selectively into the CTE:
//!    - no `WHERE` predicate referencing any pass-through column of the CTE;
//!    - no `WHERE` equality / `IN` filter comparing an expensive column to a
//!      literal or bound parameter;
//!    - no downstream `INNER` / `RIGHT` / `FULL` / `SEMI` / `ANTI` / `CROSS`
//!      join consuming the CTE (only `LEFT OUTER JOIN` with the tracked CTE on
//!      the preserved left side is allowed);
//!    - no reference to the CTE inside a `WHERE` / `ON` / `HAVING` subquery;
//!    - no ungrouped `LIMIT` / `FETCH` on a downstream consumer that could
//!      otherwise early-stop without materializing the full join.

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;

use sqlparser::ast::{
    BinaryOperator, Cte, CteAsMaterialized, Expr, GroupByExpr, Ident, JoinOperator, ObjectName,
    Query, Select, SelectItem, SetExpr, TableFactor, Value, Visit, Visitor, visit_relations,
};

use super::native::NativeDialect;

/// Marks eligible top-level PostgreSQL CTEs with `AS MATERIALIZED`.
///
/// Callers must only invoke this for PostgreSQL queries that are neither peek,
/// sliced, nor export runs.
pub(crate) fn materialize_expensive_join_ctes(query: &mut Query) {
    let Some(with) = &query.with else {
        return;
    };
    if with.recursive || with.cte_tables.is_empty() {
        return;
    }

    let mut to_materialize = Vec::new();
    for (idx, cte) in with.cte_tables.iter().enumerate() {
        let Some(candidate) = analyze_candidate_cte(cte) else {
            continue;
        };
        if should_materialize_candidate(
            idx,
            &candidate,
            &with.cte_tables,
            &query.body,
            query.order_by.as_ref(),
            query.limit.as_ref(),
            query.fetch.as_ref(),
        ) {
            to_materialize.push(idx);
        }
    }

    if let Some(with) = &mut query.with {
        for idx in to_materialize {
            with.cte_tables[idx].materialized = Some(CteAsMaterialized::Materialized);
        }
    }
}

struct CandidateCte {
    /// PostgreSQL relation lookup key for this CTE.
    name_key: String,
    /// Projected expensive column names (PG-normalized column keys) -> index.
    expensive_cols: HashMap<String, usize>,
    /// Projected pass-through column names (PG-normalized column keys).
    pass_through_cols: HashSet<String>,
}

fn pg_col_key(ident: &Ident) -> String {
    NativeDialect::Postgres.relation_key(ident)
}

fn single_part_pg_key(name: &ObjectName) -> Option<String> {
    match name.0.as_slice() {
        [ident] => Some(NativeDialect::Postgres.relation_key(ident)),
        _ => None,
    }
}

fn group_by_is_empty(group_by: &GroupByExpr) -> bool {
    match group_by {
        GroupByExpr::Expressions(exprs, modifiers) => exprs.is_empty() && modifiers.is_empty(),
        GroupByExpr::All(_) => false,
    }
}

fn analyze_candidate_cte(cte: &Cte) -> Option<CandidateCte> {
    if cte.materialized.is_some()
        || cte.query.with.is_some()
        || cte.query.limit.is_some()
        || cte.query.fetch.is_some()
        || cte.query.offset.is_some()
    {
        return None;
    }
    let SetExpr::Select(select) = cte.query.body.as_ref() else {
        return None;
    };
    if select.distinct.is_some()
        || select.having.is_some()
        || select.qualify.is_some()
        || !group_by_is_empty(&select.group_by)
    {
        return None;
    }
    // Must perform a JOIN across at least two relations.
    let has_join = select.from.len() >= 2 || select.from.iter().any(|twj| !twj.joins.is_empty());
    if !has_join {
        return None;
    }
    if query_has_volatile_function(&cte.query) {
        return None;
    }

    let mut expensive_cols = HashMap::new();
    let mut pass_through_cols = HashSet::new();
    for (pos, item) in select.projection.iter().enumerate() {
        let (expr, explicit_alias) = match item {
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _) => return None,
            SelectItem::UnnamedExpr(expr) => (expr, None),
            SelectItem::ExprWithAlias { expr, alias } => (expr, Some(alias)),
        };
        let out_name = cte
            .alias
            .columns
            .get(pos)
            .map(|c| pg_col_key(&c.name))
            .or_else(|| explicit_alias.map(pg_col_key))
            .or_else(|| bare_column_name(expr).map(|(_, col)| col));

        let Some(col_key) = out_name else {
            continue;
        };

        if bare_column_name(expr).is_some() {
            pass_through_cols.insert(col_key);
        } else if expr_is_expensive(expr) {
            let next_id = expensive_cols.len();
            expensive_cols.entry(col_key).or_insert(next_id);
        }
    }

    if expensive_cols.is_empty() {
        return None;
    }

    Some(CandidateCte {
        name_key: NativeDialect::Postgres.relation_key(&cte.alias.name),
        expensive_cols,
        pass_through_cols,
    })
}

/// Unwraps parentheses and returns `(optional_qualifier_key, col_key)` for a
/// plain column reference (`col` or `alias.col`).
fn bare_column_name(expr: &Expr) -> Option<(Option<String>, String)> {
    match expr {
        Expr::Nested(inner) => bare_column_name(inner),
        Expr::Identifier(ident) => Some((None, pg_col_key(ident))),
        Expr::CompoundIdentifier(idents) => match idents.as_slice() {
            [qual, col] => Some((Some(pg_col_key(qual)), pg_col_key(col))),
            _ => None,
        },
        _ => None,
    }
}

fn query_has_volatile_function(query: &Query) -> bool {
    struct VolatileChecker;
    impl Visitor for VolatileChecker {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if let Expr::Function(func) = expr
                && let [ident] = func.name.0.as_slice()
                && matches!(
                    ident.value.to_lowercase().as_str(),
                    "random" | "clock_timestamp"
                )
            {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }
    }
    query.visit(&mut VolatileChecker).is_break()
}

fn expr_is_expensive(expr: &Expr) -> bool {
    struct ExpensiveChecker;
    impl Visitor for ExpensiveChecker {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::Function(func) => {
                    if let [ident] = func.name.0.as_slice() {
                        let lower = ident.value.to_lowercase();
                        if matches!(
                            lower.as_str(),
                            "regexp_like"
                                | "regexp_match"
                                | "regexp_matches"
                                | "regexp_replace"
                                | "regexp_split_to_array"
                                | "regexp_split_to_table"
                                | "regexp_count"
                                | "regexp_instr"
                                | "regexp_substr"
                                | "to_timestamp"
                                | "to_date"
                                | "to_number"
                        ) {
                            return ControlFlow::Break(());
                        }
                    }
                }
                Expr::BinaryOp {
                    op:
                        BinaryOperator::PGRegexMatch
                        | BinaryOperator::PGRegexIMatch
                        | BinaryOperator::PGRegexNotMatch
                        | BinaryOperator::PGRegexNotIMatch,
                    ..
                }
                | Expr::SimilarTo { .. } => return ControlFlow::Break(()),
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }
    expr.visit(&mut ExpensiveChecker).is_break()
}

#[derive(Default, Clone)]
struct TrackedCte {
    /// Column key -> expensive expression index in the candidate CTE.
    expensive_cols: HashMap<String, usize>,
    /// Column keys passed through uncomputed from the candidate CTE's inputs.
    pass_through_cols: HashSet<String>,
}

impl TrackedCte {
    fn is_empty(&self) -> bool {
        self.expensive_cols.is_empty() && self.pass_through_cols.is_empty()
    }
}

fn should_materialize_candidate(
    cand_idx: usize,
    cand: &CandidateCte,
    ctes: &[Cte],
    outer_body: &SetExpr,
    outer_order_by: Option<&sqlparser::ast::OrderBy>,
    outer_limit: Option<&Expr>,
    outer_fetch: Option<&sqlparser::ast::Fetch>,
) -> bool {
    let mut tracked: HashMap<String, TrackedCte> = HashMap::new();
    tracked.insert(
        cand.name_key.clone(),
        TrackedCte {
            expensive_cols: cand.expensive_cols.clone(),
            pass_through_cols: cand.pass_through_cols.clone(),
        },
    );
    let mut eval_counts = vec![0usize; cand.expensive_cols.len()];

    for cte in &ctes[cand_idx + 1..] {
        let step_key = NativeDialect::Postgres.relation_key(&cte.alias.name);
        if tracked.contains_key(&step_key) {
            return false;
        }
        if !query_mentions_any(&cte.query, &tracked) {
            continue;
        }
        if cte.query.with.is_some() {
            return false;
        }
        let Some(next) = analyze_consumer(
            &cte.query.body,
            cte.query.order_by.as_ref(),
            cte.query.limit.as_ref(),
            cte.query.fetch.as_ref(),
            Some(&cte.alias.columns),
            false,
            false,
            &tracked,
            &mut eval_counts,
        ) else {
            return false;
        };
        // Stop propagating expensive columns past an explicit `AS MATERIALIZED`
        // downstream CTE (it won't inline further), though a downstream CTE that
        // already consumed the candidate is already checked above.
        if cte.materialized != Some(CteAsMaterialized::Materialized) && !next.is_empty() {
            tracked.insert(step_key, next);
        }
    }

    if body_or_order_mentions_any(outer_body, outer_order_by, &tracked)
        && analyze_consumer(
            outer_body,
            outer_order_by,
            outer_limit,
            outer_fetch,
            None,
            true,
            false,
            &tracked,
            &mut eval_counts,
        )
        .is_none()
    {
        return false;
    }

    eval_counts.iter().any(|&count| count >= 2)
}

fn query_mentions_any(query: &Query, tracked: &HashMap<String, TrackedCte>) -> bool {
    visit_relations(query, |name: &ObjectName| {
        if single_part_pg_key(name).is_some_and(|k| tracked.contains_key(&k)) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

fn body_or_order_mentions_any(
    body: &SetExpr,
    order_by: Option<&sqlparser::ast::OrderBy>,
    tracked: &HashMap<String, TrackedCte>,
) -> bool {
    let in_body = visit_relations(body, |name: &ObjectName| {
        if single_part_pg_key(name).is_some_and(|k| tracked.contains_key(&k)) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break();
    if in_body {
        return true;
    }
    order_by.is_some_and(|ob| {
        visit_relations(ob, |name: &ObjectName| {
            if single_part_pg_key(name).is_some_and(|k| tracked.contains_key(&k)) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .is_break()
    })
}

struct ConsumerSource<'a> {
    exposed_key: String,
    tracked: Option<&'a TrackedCte>,
}

/// Analyzes one downstream consumer (`SELECT` body + query clauses) against the
/// currently tracked CTEs. Returns `None` if materializing the candidate CTE
/// could block predicate pushdown, join reordering, or early-stop `LIMIT`.
#[allow(clippy::too_many_arguments)]
fn analyze_consumer(
    body: &SetExpr,
    order_by: Option<&sqlparser::ast::OrderBy>,
    limit: Option<&Expr>,
    fetch: Option<&sqlparser::ast::Fetch>,
    cte_col_aliases: Option<&[sqlparser::ast::TableAliasColumnDef]>,
    is_final: bool,
    in_scalar_subquery: bool,
    tracked: &HashMap<String, TrackedCte>,
    eval_counts: &mut [usize],
) -> Option<TrackedCte> {
    let SetExpr::Select(select) = body else {
        return None;
    };

    // Inspect FROM items: allow a tracked CTE either as the sole relation in
    // FROM or as the preserved left base of a chain of LEFT OUTER JOINs (with
    // no tracked CTE on the right side). Any INNER/RIGHT/FULL/SEMI/ANTI/CROSS
    // join or derived subquery over a tracked CTE disqualifies materialization
    // so PostgreSQL remains free to reorder joins or push join filters down.
    let mut sources: Vec<ConsumerSource<'_>> = Vec::new();
    let mut any_from_tracked = false;
    let mut left_join_on_exprs: Vec<&Expr> = Vec::new();

    if select.from.len() > 1 {
        // Comma-join: reject if any item mentions a tracked CTE.
        for twj in &select.from {
            if visit_relations(twj, |name: &ObjectName| {
                if single_part_pg_key(name).is_some_and(|k| tracked.contains_key(&k)) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .is_break()
            {
                return None;
            }
        }
    } else if let Some(twj) = select.from.first() {
        let base_src = parse_consumer_table_factor(&twj.relation, tracked)?;
        let base_is_tracked = base_src.tracked.is_some();
        any_from_tracked |= base_is_tracked;
        sources.push(base_src);

        for join in &twj.joins {
            let right_src = parse_consumer_table_factor(&join.relation, tracked)?;
            let right_is_tracked = right_src.tracked.is_some();
            if base_is_tracked {
                match &join.join_operator {
                    JoinOperator::LeftOuter(constraint) if !right_is_tracked => {
                        if let sqlparser::ast::JoinConstraint::On(expr) = constraint {
                            left_join_on_exprs.push(expr);
                        }
                    }
                    // Joining two CTEs both derived from the same candidate
                    // (e.g. `arrived JOIN ranked` where `ranked` aggregates
                    // `arrived`) introduces no external table that could push
                    // a selective filter below the candidate join.
                    JoinOperator::Inner(constraint) | JoinOperator::LeftOuter(constraint)
                        if right_is_tracked =>
                    {
                        if let sqlparser::ast::JoinConstraint::On(expr) = constraint {
                            left_join_on_exprs.push(expr);
                        }
                    }
                    _ => return None,
                }
            } else if right_is_tracked {
                // Tracked CTE on the right side of a join with an untracked
                // left table: conservative bail-out.
                return None;
            }
            sources.push(right_src);
        }
    }

    // Disallow ungrouped LIMIT/FETCH over a tracked CTE so early-stop streaming
    // plans stay unblocked.
    let is_aggregated = !group_by_is_empty(&select.group_by) || select_has_aggregate(select);
    if any_from_tracked && (limit.is_some() || fetch.is_some()) && !is_aggregated {
        return None;
    }

    // Inside a scalar subquery in SELECT, bail out on any WHERE clause over a
    // tracked CTE (which may be a correlated filter).
    if in_scalar_subquery && any_from_tracked && select.selection.is_some() {
        return None;
    }

    // Check WHERE: any reference to a pass-through column, any selective
    // literal/param equality on an expensive column, or any nested subquery
    // reading a tracked CTE disables materialization.
    if let Some(where_expr) = &select.selection
        && !check_filter_expr(where_expr, &sources, tracked, eval_counts, true)
    {
        return None;
    }

    // Check LEFT JOIN ON expressions: they don't filter the left-side tracked
    // CTE, but still count evaluations of expensive columns and forbid nested
    // subqueries reading tracked CTEs.
    for on_expr in left_join_on_exprs {
        if !check_filter_expr(on_expr, &sources, tracked, eval_counts, false) {
            return None;
        }
    }

    // Check HAVING / QUALIFY / GROUP BY / ORDER BY / named windows / DISTINCT ON.
    for opt in [&select.having, &select.qualify] {
        if let Some(expr) = opt
            && !check_filter_expr(expr, &sources, tracked, eval_counts, false)
        {
            return None;
        }
    }
    if let Some(sqlparser::ast::Distinct::On(exprs)) = &select.distinct {
        for expr in exprs {
            if !check_non_where_expr(expr, &sources, tracked, eval_counts) {
                return None;
            }
        }
    }
    if let GroupByExpr::Expressions(exprs, _) = &select.group_by {
        for expr in exprs {
            if !check_non_where_expr(expr, &sources, tracked, eval_counts) {
                return None;
            }
        }
    }
    if let Some(ob) = order_by {
        for expr in &ob.exprs {
            if !check_non_where_expr(&expr.expr, &sources, tracked, eval_counts) {
                return None;
            }
        }
    }

    // Walk SELECT projection: count evaluations, inspect any scalar subqueries
    // in SELECT (e.g. `(SELECT count(*) FROM tracked)`), and compute columns
    // forwarded to the next CTE.
    let mut next_tracked = TrackedCte::default();
    for (pos, item) in select.projection.iter().enumerate() {
        match item {
            SelectItem::Wildcard(_) => {
                for src in &sources {
                    if let Some(tr) = src.tracked {
                        if is_final {
                            for &exp_id in tr.expensive_cols.values() {
                                eval_counts[exp_id] += 1;
                            }
                        } else {
                            if !is_aggregated {
                                next_tracked
                                    .expensive_cols
                                    .extend(tr.expensive_cols.iter().map(|(k, v)| (k.clone(), *v)));
                            }
                            next_tracked
                                .pass_through_cols
                                .extend(tr.pass_through_cols.iter().cloned());
                        }
                    }
                }
            }
            SelectItem::QualifiedWildcard(obj, _) => {
                let qual = single_part_pg_key(obj)?;
                for src in &sources {
                    if src.exposed_key == qual
                        && let Some(tr) = src.tracked
                    {
                        if is_final {
                            for &exp_id in tr.expensive_cols.values() {
                                eval_counts[exp_id] += 1;
                            }
                        } else {
                            if !is_aggregated {
                                next_tracked
                                    .expensive_cols
                                    .extend(tr.expensive_cols.iter().map(|(k, v)| (k.clone(), *v)));
                            }
                            next_tracked
                                .pass_through_cols
                                .extend(tr.pass_through_cols.iter().cloned());
                        }
                    }
                }
            }
            SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                let explicit_alias = match item {
                    SelectItem::ExprWithAlias { alias, .. } => Some(alias),
                    _ => None,
                };
                if let Some((qual, col)) = bare_column_name(expr) {
                    let resolved = resolve_col(&sources, qual.as_deref(), &col);
                    if is_final {
                        if let ResolvedCol::Expensive(exp_id) = resolved {
                            eval_counts[exp_id] += 1;
                        }
                    } else {
                        let out_name = cte_col_aliases
                            .and_then(|cols| cols.get(pos))
                            .map(|c| pg_col_key(&c.name))
                            .or_else(|| explicit_alias.map(pg_col_key))
                            .unwrap_or(col);
                        match resolved {
                            ResolvedCol::Expensive(exp_id) if !is_aggregated => {
                                next_tracked.expensive_cols.insert(out_name, exp_id);
                            }
                            ResolvedCol::PassThrough => {
                                next_tracked.pass_through_cols.insert(out_name);
                            }
                            _ => {}
                        }
                    }
                } else {
                    if !check_non_where_expr(expr, &sources, tracked, eval_counts) {
                        return None;
                    }
                    // Propagate pass-through taint for expressions derived from
                    // a pass-through column (e.g. `lower(stay_id) AS sid`) so a
                    // downstream `WHERE sid = '...'` still preserves pushdown.
                    if !is_final && expr_touches_pass_through(expr, &sources) {
                        let out_name = cte_col_aliases
                            .and_then(|cols| cols.get(pos))
                            .map(|c| pg_col_key(&c.name))
                            .or_else(|| explicit_alias.map(pg_col_key));
                        if let Some(name) = out_name {
                            next_tracked.pass_through_cols.insert(name);
                        }
                    }
                }
            }
        }
    }

    Some(next_tracked)
}

fn parse_consumer_table_factor<'a>(
    factor: &TableFactor,
    tracked: &'a HashMap<String, TrackedCte>,
) -> Option<ConsumerSource<'a>> {
    match factor {
        TableFactor::Table {
            name, alias, args, ..
        } if args.is_none() => {
            let key = single_part_pg_key(name)?;
            let tr = tracked.get(&key);
            let exposed_key = alias
                .as_ref()
                .map(|a| NativeDialect::Postgres.relation_key(&a.name))
                .unwrap_or_else(|| key.clone());
            // Reject positional column aliases on tracked CTEs to keep column mapping simple.
            if tr.is_some() && alias.as_ref().is_some_and(|a| !a.columns.is_empty()) {
                return None;
            }
            Some(ConsumerSource {
                exposed_key,
                tracked: tr,
            })
        }
        other => {
            // If a derived table / nested join / function mentions a tracked CTE,
            // bail out conservatively.
            if visit_relations(other, |name: &ObjectName| {
                if single_part_pg_key(name).is_some_and(|k| tracked.contains_key(&k)) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .is_break()
            {
                return None;
            }
            let exposed_key = match other {
                TableFactor::Derived { alias: Some(a), .. } => {
                    NativeDialect::Postgres.relation_key(&a.name)
                }
                _ => String::new(),
            };
            Some(ConsumerSource {
                exposed_key,
                tracked: None,
            })
        }
    }
}

#[derive(Clone, Copy)]
enum ResolvedCol {
    Expensive(usize),
    PassThrough,
    Other,
}

fn resolve_col(sources: &[ConsumerSource<'_>], qual: Option<&str>, col: &str) -> ResolvedCol {
    let mut found_expensive = None;
    for src in sources {
        if let Some(q) = qual
            && src.exposed_key != q
        {
            continue;
        }
        let Some(tr) = src.tracked else {
            continue;
        };
        if tr.pass_through_cols.contains(col) {
            return ResolvedCol::PassThrough;
        }
        if let Some(&exp_id) = tr.expensive_cols.get(col) {
            found_expensive = Some(exp_id);
        }
    }
    found_expensive.map_or(ResolvedCol::Other, ResolvedCol::Expensive)
}

fn is_literal_or_param(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner)
        | Expr::Cast { expr: inner, .. }
        | Expr::UnaryOp { expr: inner, .. } => is_literal_or_param(inner),
        Expr::Value(
            Value::SingleQuotedString(_)
            | Value::Number(_, _)
            | Value::Boolean(_)
            | Value::Placeholder(_)
            | Value::EscapedStringLiteral(_)
            | Value::NationalStringLiteral(_),
        ) => true,
        _ => false,
    }
}

fn check_filter_expr(
    expr: &Expr,
    sources: &[ConsumerSource<'_>],
    tracked: &HashMap<String, TrackedCte>,
    eval_counts: &mut [usize],
    is_where: bool,
) -> bool {
    struct FilterVisitor<'a> {
        sources: &'a [ConsumerSource<'a>],
        tracked: &'a HashMap<String, TrackedCte>,
        eval_counts: &'a mut [usize],
        is_where: bool,
    }

    impl Visitor for FilterVisitor<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            // Any subquery inside WHERE/ON/HAVING referencing a tracked CTE
            // might benefit from semi-join or correlation pushdown.
            if query_mentions_any(query, self.tracked) {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if self.is_where {
                match expr {
                    // Reject `expensive_col = <literal/param>` in WHERE in case
                    // it can push down selectively below the CTE join.
                    Expr::BinaryOp {
                        left,
                        op: BinaryOperator::Eq,
                        right,
                    } => {
                        let is_selective_eq = |col_side: &Expr, val_side: &Expr| {
                            bare_column_name(col_side).is_some_and(|(q, c)| {
                                matches!(
                                    resolve_col(self.sources, q.as_deref(), &c),
                                    ResolvedCol::Expensive(_)
                                )
                            }) && is_literal_or_param(val_side)
                        };
                        if is_selective_eq(left, right) || is_selective_eq(right, left) {
                            return ControlFlow::Break(());
                        }
                    }
                    Expr::InList {
                        expr: inner,
                        list,
                        negated: false,
                    } => {
                        if bare_column_name(inner).is_some_and(|(q, c)| {
                            matches!(
                                resolve_col(self.sources, q.as_deref(), &c),
                                ResolvedCol::Expensive(_)
                            )
                        }) && list.iter().all(is_literal_or_param)
                        {
                            return ControlFlow::Break(());
                        }
                    }
                    _ => {}
                }
            }

            match expr {
                Expr::Identifier(ident) => {
                    let col = pg_col_key(ident);
                    match resolve_col(self.sources, None, &col) {
                        ResolvedCol::PassThrough if self.is_where => return ControlFlow::Break(()),
                        ResolvedCol::Expensive(exp_id) => self.eval_counts[exp_id] += 1,
                        _ => {}
                    }
                }
                Expr::CompoundIdentifier(idents) => {
                    if let [qual, col] = idents.as_slice() {
                        let q = pg_col_key(qual);
                        let c = pg_col_key(col);
                        match resolve_col(self.sources, Some(&q), &c) {
                            ResolvedCol::PassThrough if self.is_where => {
                                return ControlFlow::Break(());
                            }
                            ResolvedCol::Expensive(exp_id) => self.eval_counts[exp_id] += 1,
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }

    let mut visitor = FilterVisitor {
        sources,
        tracked,
        eval_counts,
        is_where,
    };
    expr.visit(&mut visitor).is_continue()
}

/// Checks an expression outside `WHERE` (SELECT projection, GROUP BY, ORDER BY,
/// DISTINCT ON). Counts references to expensive columns, and recursively checks
/// any nested scalar subquery referencing a tracked CTE using `analyze_consumer`
/// (ensuring scalar subqueries like `(SELECT count(*) FROM tests)` stay allowed
/// while rejecting correlated or filtered subqueries over tracked CTEs).
fn check_non_where_expr(
    expr: &Expr,
    sources: &[ConsumerSource<'_>],
    tracked: &HashMap<String, TrackedCte>,
    eval_counts: &mut [usize],
) -> bool {
    struct ExprVisitor<'a> {
        sources: &'a [ConsumerSource<'a>],
        tracked: &'a HashMap<String, TrackedCte>,
        eval_counts: &'a mut [usize],
        query_depth: usize,
    }

    impl Visitor for ExprVisitor<'_> {
        type Break = ();

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
            let depth = self.query_depth;
            self.query_depth += 1;
            if depth == 0 && query_mentions_any(query, self.tracked) {
                if query.with.is_some() {
                    return ControlFlow::Break(());
                }
                if analyze_consumer(
                    &query.body,
                    query.order_by.as_ref(),
                    query.limit.as_ref(),
                    query.fetch.as_ref(),
                    None,
                    true,
                    true,
                    self.tracked,
                    self.eval_counts,
                )
                .is_none()
                {
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
            self.query_depth -= 1;
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if self.query_depth > 0 {
                return ControlFlow::Continue(());
            }
            match expr {
                Expr::Identifier(ident) => {
                    let col = pg_col_key(ident);
                    if let ResolvedCol::Expensive(exp_id) = resolve_col(self.sources, None, &col) {
                        self.eval_counts[exp_id] += 1;
                    }
                }
                Expr::CompoundIdentifier(idents) => {
                    if let [qual, col] = idents.as_slice() {
                        let q = pg_col_key(qual);
                        let c = pg_col_key(col);
                        if let ResolvedCol::Expensive(exp_id) =
                            resolve_col(self.sources, Some(&q), &c)
                        {
                            self.eval_counts[exp_id] += 1;
                        }
                    }
                }
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }

    let mut visitor = ExprVisitor {
        sources,
        tracked,
        eval_counts,
        query_depth: 0,
    };
    expr.visit(&mut visitor).is_continue()
}

fn expr_touches_pass_through(expr: &Expr, sources: &[ConsumerSource<'_>]) -> bool {
    struct TaintChecker<'a> {
        sources: &'a [ConsumerSource<'a>],
        query_depth: usize,
    }
    impl Visitor for TaintChecker<'_> {
        type Break = ();
        fn pre_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
            self.query_depth += 1;
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
            self.query_depth -= 1;
            ControlFlow::Continue(())
        }
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if self.query_depth > 0 {
                return ControlFlow::Continue(());
            }
            match expr {
                Expr::Identifier(ident) => {
                    let col = pg_col_key(ident);
                    if matches!(
                        resolve_col(self.sources, None, &col),
                        ResolvedCol::PassThrough
                    ) {
                        return ControlFlow::Break(());
                    }
                }
                Expr::CompoundIdentifier(idents) => {
                    if let [qual, col] = idents.as_slice() {
                        let q = pg_col_key(qual);
                        let c = pg_col_key(col);
                        if matches!(
                            resolve_col(self.sources, Some(&q), &c),
                            ResolvedCol::PassThrough
                        ) {
                            return ControlFlow::Break(());
                        }
                    }
                }
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }
    let mut checker = TaintChecker {
        sources,
        query_depth: 0,
    };
    expr.visit(&mut checker).is_break()
}

fn select_has_aggregate(select: &Select) -> bool {
    struct AggChecker {
        query_depth: usize,
    }
    impl Visitor for AggChecker {
        type Break = ();
        fn pre_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
            self.query_depth += 1;
            ControlFlow::Continue(())
        }
        fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
            self.query_depth -= 1;
            ControlFlow::Continue(())
        }
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            if self.query_depth > 0 {
                return ControlFlow::Continue(());
            }
            if let Expr::Function(func) = expr
                && func.over.is_none()
                && let [ident] = func.name.0.as_slice()
                && matches!(
                    ident.value.to_lowercase().as_str(),
                    "count"
                        | "sum"
                        | "avg"
                        | "min"
                        | "max"
                        | "array_agg"
                        | "string_agg"
                        | "json_agg"
                        | "jsonb_agg"
                        | "bool_and"
                        | "bool_or"
                        | "every"
                        | "percentile_cont"
                        | "percentile_disc"
                )
            {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }
    }
    let mut checker = AggChecker { query_depth: 0 };
    select.projection.visit(&mut checker).is_break()
}

#[cfg(test)]
mod tests {
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::parser::Parser;

    use super::*;

    fn rewrite(sql: &str) -> String {
        let mut stmts = Parser::parse_sql(&PostgreSqlDialect {}, sql).unwrap();
        let sqlparser::ast::Statement::Query(mut q) = stmts.remove(0) else {
            panic!("expected query");
        };
        materialize_expensive_join_ctes(&mut q);
        q.to_string()
    }

    #[test]
    fn materializes_join_cte_with_multi_referenced_regex_expression() {
        let sql = "\
            WITH parsed_orders AS ( \
                SELECT o.order_id, o.stay_id, o.test_name, \
                       CASE WHEN regexp_like(o.ordered_at, '^20[0-9]{2}') THEN CAST(o.ordered_at AS TIMESTAMPTZ) END AS ordered_ts, \
                       CASE WHEN regexp_like(s.discharged_at, '^20[0-9]{2}') THEN CAST(s.discharged_at AS TIMESTAMPTZ) END AS discharged_ts \
                FROM lab_orders AS o JOIN stays AS s ON s.stay_id = o.stay_id \
            ), \
            orders AS (SELECT * FROM parsed_orders WHERE ordered_ts < discharged_ts), \
            first_result AS (SELECT order_id, min(resulted_at) AS resulted_ts FROM results GROUP BY order_id), \
            tests AS ( \
                SELECT o.*, r.resulted_ts, \
                       EXTRACT(EPOCH FROM (r.resulted_ts - o.discharged_ts)) / 86400.0 AS days_after, \
                       EXTRACT(EPOCH FROM (o.discharged_ts - o.ordered_ts)) / 3600.0 AS hours_before \
                FROM orders AS o LEFT JOIN first_result AS r ON r.order_id = o.order_id \
            ) \
            SELECT (SELECT count(*) FROM tests) AS total, count(*) AS pending \
            FROM tests WHERE resulted_ts IS NULL OR days_after > 0";
        let out = rewrite(sql);
        assert!(
            out.contains("parsed_orders AS MATERIALIZED ("),
            "expected parsed_orders to be materialized:\n{out}"
        );
        assert!(
            !out.contains(", orders AS MATERIALIZED ("),
            "single-table pass-through CTE should not be materialized:\n{out}"
        );
        assert!(
            !out.contains("first_result AS MATERIALIZED ("),
            "grouped single-table CTE should not be materialized:\n{out}"
        );
        assert!(
            !out.contains("tests AS MATERIALIZED ("),
            "cheap arithmetic CTE should not be materialized:\n{out}"
        );
    }

    #[test]
    fn leaves_cte_alone_when_outer_where_filters_pass_through_column() {
        let sql = "\
            WITH parsed AS ( \
                SELECT o.order_id, o.stay_id, \
                       CASE WHEN regexp_like(o.ordered_at, '^20') THEN CAST(o.ordered_at AS TIMESTAMPTZ) END AS ordered_ts \
                FROM lab_orders AS o JOIN stays AS s ON s.stay_id = o.stay_id \
            ), \
            mid AS (SELECT * FROM parsed WHERE ordered_ts IS NOT NULL) \
            SELECT ordered_ts, ordered_ts + INTERVAL '1 day' FROM mid WHERE stay_id = 'enc-1'";
        let out = rewrite(sql);
        assert!(
            !out.contains("AS MATERIALIZED"),
            "outer filter on pass-through stay_id must keep CTE unmaterialized:\n{out}"
        );
    }

    #[test]
    fn leaves_cte_alone_when_expensive_col_has_selective_literal_equality() {
        let sql = "\
            WITH parsed AS ( \
                SELECT o.order_id, \
                       CASE WHEN regexp_like(o.ordered_at, '^20') THEN CAST(o.ordered_at AS TIMESTAMPTZ) END AS ordered_ts \
                FROM lab_orders AS o JOIN stays AS s ON s.stay_id = o.stay_id \
            ) \
            SELECT ordered_ts FROM parsed WHERE ordered_ts = '2025-01-01'::timestamptz";
        let out = rewrite(sql);
        assert!(
            !out.contains("AS MATERIALIZED"),
            "selective equality on ordered_ts must not materialize:\n{out}"
        );
    }

    #[test]
    fn leaves_cte_alone_for_single_ref_no_join_explicit_hint_recursive_and_ungrouped_limit() {
        // 1. Single reference (< 2)
        let single_ref = "\
            WITH parsed AS ( \
                SELECT o.order_id, regexp_replace(o.raw, 'x', 'y') AS cleaned \
                FROM lab_orders o JOIN stays s ON s.stay_id = o.stay_id \
            ) SELECT cleaned FROM parsed";
        assert!(!rewrite(single_ref).contains("AS MATERIALIZED"));

        // 2. No JOIN
        let no_join = "\
            WITH parsed AS ( \
                SELECT order_id, regexp_replace(raw, 'x', 'y') AS cleaned FROM lab_orders \
            ) SELECT cleaned FROM parsed WHERE cleaned <> ''";
        assert!(!rewrite(no_join).contains("AS MATERIALIZED"));

        // 3. Explicit NOT MATERIALIZED respected
        let explicit_not = "\
            WITH parsed AS NOT MATERIALIZED ( \
                SELECT o.order_id, regexp_replace(o.raw, 'x', 'y') AS cleaned \
                FROM lab_orders o JOIN stays s ON s.stay_id = o.stay_id \
            ) SELECT cleaned FROM parsed WHERE cleaned <> ''";
        let out = rewrite(explicit_not);
        assert!(out.contains("AS NOT MATERIALIZED"));
        assert!(!out.contains("AS MATERIALIZED"));

        // 4. Recursive WITH untouched
        let recursive = "\
            WITH RECURSIVE parsed AS ( \
                SELECT o.order_id, regexp_replace(o.raw, 'x', 'y') AS cleaned \
                FROM lab_orders o JOIN stays s ON s.stay_id = o.stay_id \
            ) SELECT cleaned FROM parsed WHERE cleaned <> ''";
        assert!(!rewrite(recursive).contains("AS MATERIALIZED"));

        // 5. Ungrouped LIMIT untouched (could early-stop)
        let ungrouped_limit = "\
            WITH parsed AS ( \
                SELECT o.order_id, regexp_replace(o.raw, 'x', 'y') AS cleaned \
                FROM lab_orders o JOIN stays s ON s.stay_id = o.stay_id \
            ) SELECT cleaned FROM parsed WHERE cleaned <> '' LIMIT 10";
        assert!(!rewrite(ungrouped_limit).contains("AS MATERIALIZED"));

        // 6. Downstream INNER JOIN untouched (preserve join reordering)
        let inner_join = "\
            WITH parsed AS ( \
                SELECT o.order_id, regexp_replace(o.raw, 'x', 'y') AS cleaned \
                FROM lab_orders o JOIN stays s ON s.stay_id = o.stay_id \
            ) SELECT p.cleaned FROM parsed p JOIN cohort c ON c.order_id = p.order_id WHERE p.cleaned <> ''";
        assert!(!rewrite(inner_join).contains("AS MATERIALIZED"));

        // 7. Grouped LIMIT IS allowed (must read every row before sorting/limiting)
        let grouped_limit = "\
            WITH parsed AS ( \
                SELECT o.order_id, regexp_replace(o.raw, 'x', 'y') AS cleaned \
                FROM lab_orders o JOIN stays s ON s.stay_id = o.stay_id \
            ) SELECT cleaned, count(*) FROM parsed WHERE cleaned <> '' GROUP BY cleaned ORDER BY 2 DESC LIMIT 15";
        assert!(rewrite(grouped_limit).contains("parsed AS MATERIALIZED ("));

        // 8. Outer filter on an expression derived from a pass-through column is left alone
        let derived_pass_through = "\
            WITH parsed AS ( \
                SELECT o.order_id, o.stay_id, \
                       CASE WHEN regexp_like(o.ordered_at, '^20') THEN CAST(o.ordered_at AS TIMESTAMPTZ) END AS ordered_ts \
                FROM lab_orders o JOIN stays s ON s.stay_id = o.stay_id \
            ), \
            mid AS (SELECT lower(stay_id) AS sid, ordered_ts FROM parsed WHERE ordered_ts IS NOT NULL) \
            SELECT ordered_ts FROM mid WHERE sid = 'enc-1'";
        assert!(!rewrite(derived_pass_through).contains("AS MATERIALIZED"));

        // 9. Downstream self-derived ranking join (arrived JOIN ranked) still materializes parsed_orders
        let self_rank_join = "\
            WITH parsed_orders AS ( \
                SELECT o.order_id, o.stay_id, o.test_name, \
                       CASE WHEN regexp_like(o.ordered_at, '^20') THEN CAST(o.ordered_at AS TIMESTAMPTZ) END AS ordered_ts, \
                       CASE WHEN regexp_like(s.discharged_at, '^20') THEN CAST(s.discharged_at AS TIMESTAMPTZ) END AS discharged_ts \
                FROM lab_orders o JOIN stays s ON s.stay_id = o.stay_id \
            ), \
            orders AS (SELECT * FROM parsed_orders WHERE ordered_ts < discharged_ts), \
            first_result AS (SELECT order_id, min(resulted_at) AS resulted_ts FROM results GROUP BY order_id), \
            tests AS ( \
                SELECT o.*, r.resulted_ts, \
                       EXTRACT(EPOCH FROM (r.resulted_ts - o.discharged_ts)) / 86400.0 AS days_after, \
                       EXTRACT(EPOCH FROM (o.discharged_ts - o.ordered_ts)) / 3600.0 AS hours_before \
                FROM orders o LEFT JOIN first_result r ON r.order_id = o.order_id \
            ), \
            arrived AS (SELECT coalesce(test_name, 'Not named') AS test_name, CAST(FLOOR(days_after) AS INTEGER) AS day FROM tests WHERE days_after > 0), \
            ranked AS (SELECT test_name, row_number() OVER (ORDER BY count(*) DESC, test_name) AS position FROM arrived GROUP BY test_name), \
            grouped AS (SELECT a.day, CASE WHEN r.position <= 5 THEN a.test_name ELSE 'Other' END AS test FROM arrived a JOIN ranked r ON r.test_name = a.test_name) \
            SELECT day, test, count(*) FROM grouped GROUP BY day, test";
        let out = rewrite(self_rank_join);
        assert!(
            out.contains("parsed_orders AS MATERIALIZED ("),
            "self-derived downstream ranking join should still materialize parsed_orders:\n{out}"
        );
    }
}
