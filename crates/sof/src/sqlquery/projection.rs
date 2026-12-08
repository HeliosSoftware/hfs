//! Column projection for dependency ViewDefinitions (#2574).
//!
//! A SQL query over ViewDefinition tables rarely reads every column of every
//! view, but each view is materialized in full before the SQL runs: a
//! `count(*)` over a twenty-column view pays for extracting, transferring and
//! inserting all twenty. This module works out, from the SQL text alone, which
//! column names the SQL can possibly resolve, and drops the other columns from
//! a ViewDefinition before it is run.
//!
//! Both halves are deliberately conservative:
//!
//! - [`referenced_identifiers`] collects every identifier-like token of the
//!   SQL text (bare, quoted, and string literals, which SQLite may resolve as
//!   identifiers), so the result is a superset of the columns the SQL reads,
//!   wherever in the statement they are read. When the SQL uses `NATURAL JOIN`,
//!   cannot be tokenized, or contains a wildcard (`*`, `t.*`) that may expand
//!   an external dependency relation (rather than a closed CTE or closed
//!   derived subquery whose own column list is explicit), it returns `None`
//!   and nothing is pruned.
//! - [`project_view_definition`] only removes entries of `column` arrays. The
//!   `select` / `forEach` / `forEachOrNull` / `repeat` / `unionAll` / `where`
//!   structure that decides which rows the view yields is left untouched, and
//!   every `column` array keeps at least one entry, so the pruned view yields
//!   exactly the rows of the original.

use std::collections::HashSet;
use std::ops::ControlFlow;

use serde_json::Value;
use sqlparser::ast::{
    Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, JoinConstraint, JoinOperator,
    ObjectName, Query, Select, SelectItem, SetExpr, Statement, TableFactor, TableWithJoins, Visit,
    Visitor,
};
use sqlparser::dialect::{PostgreSqlDialect, SQLiteDialect};
use sqlparser::keywords::Keyword;
use sqlparser::parser::Parser;
use sqlparser::tokenizer::{Token, Tokenizer};

/// Every identifier-like token of `sql`, lower-cased, or `None` when the SQL
/// may depend on columns of an external dependency table it does not name.
///
/// `None` is returned when:
///
/// - the SQL cannot be tokenized or parsed as a single query (the SQL engine
///   reports that error itself);
/// - it uses `NATURAL JOIN`, which joins on every column name two tables
///   share;
/// - it binds positional column aliases (`FROM t AS p(a, b)`) on an external
///   dependency table, which depend on column order;
/// - it contains a bare identifier matching an external dependency relation's
///   exposed name or alias (e.g., PostgreSQL whole-row references like
///   `row_to_json(o)`, `to_jsonb(o)`, `o::text`, `ROW(o)`, or `SELECT o`);
/// - it selects a wildcard (`*` or `t.*`) that cannot be proven to expand only
///   closed CTEs or closed derived subqueries (queries whose own column lists
///   do not expand any external dependency table with a wildcard). `COUNT(*)`
///   is allowed and ordinary multiplication is not a wildcard.
///
/// Uses [`SQLiteDialect`] first, falling back to [`PostgreSqlDialect`] when
/// the SQL uses PostgreSQL-specific syntax (e.g. `TIMESTAMPTZ`, `EXTRACT`,
/// `DISTINCT ON`).
pub fn referenced_identifiers(sql: &str) -> Option<HashSet<String>> {
    let dialect = SQLiteDialect {};
    let tokens = Tokenizer::new(&dialect, sql).tokenize().ok()?;
    let mut identifiers = HashSet::new();
    for token in &tokens {
        match token {
            Token::Whitespace(_) => continue,
            Token::Word(word) => {
                if word.quote_style.is_none() && word.keyword == Keyword::NATURAL {
                    return None;
                }
                identifiers.insert(word.value.to_lowercase());
            }
            // SQLite falls back to reading a string literal as an identifier
            // (and the reverse) when the literal reading does not resolve.
            Token::SingleQuotedString(text)
            | Token::DoubleQuotedString(text)
            | Token::NationalStringLiteral(text)
            | Token::EscapedStringLiteral(text)
            | Token::UnicodeStringLiteral(text) => {
                identifiers.insert(text.to_lowercase());
            }
            _ => {}
        }
    }
    if !sql_is_projection_safe(sql) {
        return None;
    }
    Some(identifiers)
}

/// Returns `true` when `sql` parses as a single query and every wildcard,
/// positional column alias, and whole-row reference is closed over CTEs or
/// derived subqueries (never depending on unreferenced columns or column
/// positions of any external dependency table).
fn sql_is_projection_safe(sql: &str) -> bool {
    let parsed = Parser::parse_sql(&SQLiteDialect {}, sql)
        .or_else(|_| Parser::parse_sql(&PostgreSqlDialect {}, sql));
    let Ok(statements) = parsed else {
        return false;
    };
    let [Statement::Query(query)] = statements.as_slice() else {
        return false;
    };
    query_is_projection_safe(query, &HashSet::new(), &HashSet::new())
}

fn query_is_projection_safe(
    query: &Query,
    outer_closed: &HashSet<String>,
    outer_external: &HashSet<String>,
) -> bool {
    let mut local_closed = outer_closed.clone();
    if let Some(with) = &query.with {
        if with.recursive {
            return false;
        }
        for cte in &with.cte_tables {
            if !query_is_projection_safe(&cte.query, &local_closed, outer_external) {
                return false;
            }
            local_closed.insert(normalized_ident(&cte.alias.name));
        }
    }
    let mut query_external = outer_external.clone();
    if !set_expr_is_projection_safe(
        &query.body,
        &local_closed,
        outer_external,
        &mut query_external,
    ) {
        return false;
    }
    // Check any subqueries, expression-position wildcards, or whole-row refs
    // inside ORDER BY / LIMIT / LIMIT BY / OFFSET / FETCH expressions.
    let mut visitor = NestedQueryChecker::new(&local_closed, &query_external);
    if let Some(order_by) = &query.order_by
        && order_by.visit(&mut visitor).is_break()
    {
        return false;
    }
    if let Some(limit) = &query.limit
        && limit.visit(&mut visitor).is_break()
    {
        return false;
    }
    if !query.limit_by.is_empty() && query.limit_by.visit(&mut visitor).is_break() {
        return false;
    }
    if let Some(offset) = &query.offset
        && offset.visit(&mut visitor).is_break()
    {
        return false;
    }
    if let Some(fetch) = &query.fetch
        && fetch.visit(&mut visitor).is_break()
    {
        return false;
    }
    true
}

fn set_expr_is_projection_safe(
    body: &SetExpr,
    closed: &HashSet<String>,
    outer_external: &HashSet<String>,
    exposed_external: &mut HashSet<String>,
) -> bool {
    match body {
        SetExpr::Select(select) => {
            select_is_projection_safe(select, closed, outer_external, exposed_external)
        }
        SetExpr::Query(inner) => query_is_projection_safe(inner, closed, outer_external),
        SetExpr::SetOperation { left, right, .. } => {
            let mut left_ext = outer_external.clone();
            let mut right_ext = outer_external.clone();
            set_expr_is_projection_safe(left, closed, outer_external, &mut left_ext)
                && set_expr_is_projection_safe(right, closed, outer_external, &mut right_ext)
        }
        SetExpr::Values(values) => {
            let mut visitor = NestedQueryChecker::new(closed, outer_external);
            values.visit(&mut visitor).is_continue()
        }
        _ => false,
    }
}

struct FromSource {
    exposed_name: Option<String>,
    is_closed: bool,
}

fn collect_from_sources<'a>(
    twj: &'a TableWithJoins,
    closed: &HashSet<String>,
    outer_external: &HashSet<String>,
    out: &mut Vec<FromSource>,
    on_exprs: &mut Vec<&'a Expr>,
) -> bool {
    if !collect_table_factor(&twj.relation, closed, outer_external, out, on_exprs) {
        return false;
    }
    for join in &twj.joins {
        let constraint = match &join.join_operator {
            JoinOperator::Inner(c)
            | JoinOperator::LeftOuter(c)
            | JoinOperator::RightOuter(c)
            | JoinOperator::FullOuter(c)
            | JoinOperator::Semi(c)
            | JoinOperator::LeftSemi(c)
            | JoinOperator::RightSemi(c)
            | JoinOperator::Anti(c)
            | JoinOperator::LeftAnti(c)
            | JoinOperator::RightAnti(c) => Some(c),
            JoinOperator::CrossJoin | JoinOperator::CrossApply | JoinOperator::OuterApply => None,
            _ => return false,
        };
        if let Some(c) = constraint {
            match c {
                JoinConstraint::Natural => return false,
                JoinConstraint::On(expr) => on_exprs.push(expr),
                JoinConstraint::Using(_) | JoinConstraint::None => {}
            }
        }
        if !collect_table_factor(&join.relation, closed, outer_external, out, on_exprs) {
            return false;
        }
    }
    true
}

fn collect_table_factor<'a>(
    factor: &'a TableFactor,
    closed: &HashSet<String>,
    outer_external: &HashSet<String>,
    out: &mut Vec<FromSource>,
    on_exprs: &mut Vec<&'a Expr>,
) -> bool {
    match factor {
        TableFactor::Table {
            name, alias, args, ..
        } if args.is_none() => {
            let is_closed = single_ident_normalized(name).is_some_and(|n| closed.contains(&n));
            // A positional column alias list on an external relation (`FROM t AS p(k)`)
            // binds names by column position, so dropping earlier columns shifts the
            // binding. Refuse pruning whenever one is present.
            if !is_closed && alias.as_ref().is_some_and(|a| !a.columns.is_empty()) {
                return false;
            }
            let exposed_name = alias
                .as_ref()
                .map(|a| normalized_ident(&a.name))
                .or_else(|| last_ident_normalized(name));
            out.push(FromSource {
                exposed_name,
                is_closed,
            });
            true
        }
        TableFactor::Derived {
            lateral: false,
            subquery,
            alias,
            ..
        } => {
            if !query_is_projection_safe(subquery, closed, outer_external) {
                return false;
            }
            out.push(FromSource {
                exposed_name: alias.as_ref().map(|a| normalized_ident(&a.name)),
                is_closed: true,
            });
            true
        }
        TableFactor::NestedJoin {
            table_with_joins,
            alias: None,
        } => collect_from_sources(table_with_joins, closed, outer_external, out, on_exprs),
        _ => false,
    }
}

/// Normalizes an identifier using PostgreSQL case-folding rules: unquoted
/// identifiers fold to lowercase while quoted identifiers preserve exact case.
/// This is also conservatively safe on SQLite (a mixed-case quoted CTE will not
/// falsely claim an unquoted external table as closed).
fn normalized_ident(ident: &Ident) -> String {
    if ident.quote_style.is_some() {
        ident.value.clone()
    } else {
        ident.value.to_lowercase()
    }
}

fn single_ident_normalized(name: &ObjectName) -> Option<String> {
    match name.0.as_slice() {
        [ident] => Some(normalized_ident(ident)),
        _ => None,
    }
}

fn last_ident_normalized(name: &ObjectName) -> Option<String> {
    name.0.last().map(normalized_ident)
}

fn select_is_projection_safe(
    select: &Select,
    closed: &HashSet<String>,
    outer_external: &HashSet<String>,
    exposed_external: &mut HashSet<String>,
) -> bool {
    let mut sources = Vec::new();
    let mut on_exprs = Vec::new();
    for twj in &select.from {
        if !collect_from_sources(twj, closed, outer_external, &mut sources, &mut on_exprs) {
            return false;
        }
    }
    let mut local_external = outer_external.clone();
    for source in &sources {
        if !source.is_closed
            && let Some(name) = &source.exposed_name
        {
            local_external.insert(name.to_lowercase());
            exposed_external.insert(name.to_lowercase());
        }
    }
    for expr in on_exprs {
        let mut visitor = NestedQueryChecker::new(closed, &local_external);
        if expr.visit(&mut visitor).is_break() {
            return false;
        }
    }
    for item in &select.projection {
        match item {
            SelectItem::Wildcard(_) => {
                if sources.is_empty() || sources.iter().any(|s| !s.is_closed) {
                    return false;
                }
            }
            SelectItem::QualifiedWildcard(obj, _) => {
                let Some(qual) = single_ident_normalized(obj) else {
                    return false;
                };
                let mut matched = false;
                for source in &sources {
                    if source.exposed_name.as_deref() == Some(qual.as_str()) {
                        matched = true;
                        if !source.is_closed {
                            return false;
                        }
                    }
                }
                if !matched {
                    return false;
                }
            }
            SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                let mut visitor = NestedQueryChecker::new(closed, &local_external);
                if expr.visit(&mut visitor).is_break() {
                    return false;
                }
            }
        }
    }
    let mut visitor = NestedQueryChecker::new(closed, &local_external);
    if let Some(distinct) = &select.distinct
        && distinct.visit(&mut visitor).is_break()
    {
        return false;
    }
    for opt in [&select.selection, &select.having, &select.qualify] {
        if let Some(expr) = opt
            && expr.visit(&mut visitor).is_break()
        {
            return false;
        }
    }
    if select.group_by.visit(&mut visitor).is_break() {
        return false;
    }
    if !select.cluster_by.is_empty() && select.cluster_by.visit(&mut visitor).is_break() {
        return false;
    }
    if !select.distribute_by.is_empty() && select.distribute_by.visit(&mut visitor).is_break() {
        return false;
    }
    if select.named_window.visit(&mut visitor).is_break() {
        return false;
    }
    if select.sort_by.visit(&mut visitor).is_break() {
        return false;
    }
    true
}

/// Visits expressions owned by a single `Select` / `Query` clause to ensure:
/// - any nested subquery (`EXISTS (SELECT * ...)`, `IN (SELECT * ...)`, scalar
///   subquery) is checked once with its own CTE scope (avoiding re-visiting
///   inner subqueries under an outer scope);
/// - any wildcard inside an expression (`row_to_json(o.*)`, `ROW(o.*)`,
///   `(o.*)::text`, `concat_ws('|', o.*)`) disables pruning, except `COUNT(*)`;
/// - any bare identifier matching an external dependency relation's exposed
///   name or alias (`row_to_json(o)`, `to_jsonb(o)`, `o::text`, `ROW(o)`,
///   `SELECT o`) disables pruning, since PostgreSQL resolves it as a whole-row
///   composite reference whose shape changes if columns are dropped.
struct NestedQueryChecker<'a> {
    closed: &'a HashSet<String>,
    external_names: &'a HashSet<String>,
    query_depth: usize,
}

impl<'a> NestedQueryChecker<'a> {
    fn new(closed: &'a HashSet<String>, external_names: &'a HashSet<String>) -> Self {
        Self {
            closed,
            external_names,
            query_depth: 0,
        }
    }
}

fn is_count_function(name: &ObjectName) -> bool {
    matches!(name.0.as_slice(), [ident] if ident.value.eq_ignore_ascii_case("count"))
}

fn function_has_disallowed_wildcard(name: &ObjectName, args: &FunctionArguments) -> bool {
    let FunctionArguments::List(list) = args else {
        return false;
    };
    let allow_unqualified_star =
        is_count_function(name) && list.args.len() == 1 && list.duplicate_treatment.is_none();
    for arg in &list.args {
        let arg_expr = match arg {
            FunctionArg::Unnamed(e)
            | FunctionArg::Named { arg: e, .. }
            | FunctionArg::ExprNamed { arg: e, .. } => e,
        };
        match arg_expr {
            FunctionArgExpr::QualifiedWildcard(_) => return true,
            FunctionArgExpr::Wildcard if !allow_unqualified_star => return true,
            _ => {}
        }
    }
    false
}

impl Visitor for NestedQueryChecker<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        let depth = self.query_depth;
        self.query_depth += 1;
        if depth == 0 && !query_is_projection_safe(query, self.closed, self.external_names) {
            return ControlFlow::Break(());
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
            Expr::Wildcard(_) | Expr::QualifiedWildcard(_, _) => ControlFlow::Break(()),
            Expr::Function(func) if function_has_disallowed_wildcard(&func.name, &func.args) => {
                ControlFlow::Break(())
            }
            Expr::Identifier(ident)
                if self.external_names.contains(&ident.value.to_lowercase()) =>
            {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        }
    }
}

/// Returns `view` without the columns `referenced` cannot name, or `None`
/// when no column can be dropped.
///
/// `referenced` holds lower-cased identifiers (see [`referenced_identifiers`]);
/// column names are matched case-insensitively, as SQLite matches them. A
/// column whose name is not a plain identifier is always kept: its spelling in
/// SQL text need not match the name token for token.
///
/// A `column` array none of whose entries is referenced keeps its first one.
/// That name is then kept everywhere it is declared, so the branches of a
/// `unionAll`, which must declare the same columns, are pruned alike.
pub fn project_view_definition(view: &Value, referenced: &HashSet<String>) -> Option<Value> {
    let mut keep: HashSet<String> = HashSet::new();
    // Each pass can only add names, so this ends after at most one pass per
    // `column` array.
    loop {
        let mut added = Vec::new();
        collect_fallback_columns(view, referenced, &keep, true, &mut added);
        if added.is_empty() {
            break;
        }
        keep.extend(added);
    }
    let mut projected = view.clone();
    let mut dropped = false;
    prune_columns(&mut projected, referenced, &keep, true, &mut dropped);
    dropped.then_some(projected)
}

fn is_kept(name: &str, referenced: &HashSet<String>, keep: &HashSet<String>) -> bool {
    let plain = name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !name.is_empty();
    let lower = name.to_lowercase();
    !plain || referenced.contains(&lower) || keep.contains(&lower)
}

fn column_name(column: &Value) -> Option<&str> {
    column.get("name").and_then(Value::as_str)
}

/// Child select nodes of a ViewDefinition (`root`) or of a select node.
fn child_selects(node: &Value, root: bool) -> impl Iterator<Item = &Value> {
    let keys: &[&str] = if root {
        &["select"]
    } else {
        &["select", "unionAll"]
    };
    keys.iter()
        .filter_map(move |key| node.get(*key).and_then(Value::as_array))
        .flatten()
}

/// Pushes the first column of every `column` array that would otherwise end
/// up empty.
fn collect_fallback_columns(
    node: &Value,
    referenced: &HashSet<String>,
    keep: &HashSet<String>,
    root: bool,
    added: &mut Vec<String>,
) {
    if !root
        && let Some(columns) = node.get("column").and_then(Value::as_array)
        && !columns.iter().any(|column| {
            // A nameless column is malformed; it is kept as is (see
            // `prune_columns`), so the array is not empty either way.
            column_name(column).is_none_or(|name| is_kept(name, referenced, keep))
        })
        && let Some(first) = columns.first().and_then(column_name)
    {
        added.push(first.to_lowercase());
    }
    for child in child_selects(node, root) {
        collect_fallback_columns(child, referenced, keep, false, added);
    }
}

fn prune_columns(
    node: &mut Value,
    referenced: &HashSet<String>,
    keep: &HashSet<String>,
    root: bool,
    dropped: &mut bool,
) {
    if !root && let Some(columns) = node.get_mut("column").and_then(Value::as_array_mut) {
        let before = columns.len();
        columns.retain(|column| {
            column_name(column).is_none_or(|name| is_kept(name, referenced, keep))
        });
        *dropped |= columns.len() != before;
    }
    let keys: &[&str] = if root {
        &["select"]
    } else {
        &["select", "unionAll"]
    };
    for key in keys {
        if let Some(children) = node.get_mut(*key).and_then(Value::as_array_mut) {
            for child in children {
                prune_columns(child, referenced, keep, false, dropped);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn idents(sql: &str) -> Option<Vec<String>> {
        referenced_identifiers(sql).map(|set| {
            let mut names: Vec<String> = set.into_iter().collect();
            names.sort();
            names
        })
    }

    fn referenced(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    fn names(view: &Value) -> Vec<String> {
        fn walk(node: &Value, out: &mut Vec<String>) {
            for column in node["column"].as_array().into_iter().flatten() {
                out.push(column["name"].as_str().unwrap().to_string());
            }
            for key in ["select", "unionAll"] {
                for child in node[key].as_array().into_iter().flatten() {
                    walk(child, out);
                }
            }
        }
        let mut out = Vec::new();
        for select in view["select"].as_array().into_iter().flatten() {
            walk(select, &mut out);
        }
        out
    }

    #[test]
    fn identifiers_are_collected_from_every_clause_lower_cased() {
        let found = idents(
            "SELECT p.Gender, count(*) AS n FROM patients p JOIN obs o USING (patient_id) \
             WHERE o.\"Code\" = '8867-4' AND [status] = `final` GROUP BY 1 ORDER BY n",
        )
        .unwrap();
        for name in ["gender", "patient_id", "code", "status", "final", "n"] {
            assert!(found.contains(&name.to_string()), "{name} in {found:?}");
        }
        // String literals are kept: SQLite may read one as an identifier.
        assert!(found.contains(&"8867-4".to_string()));
    }

    #[test]
    fn count_star_and_multiplication_are_not_wildcards() {
        assert!(idents("SELECT count(*) FROM t").is_some());
        assert!(idents("SELECT COUNT( * ) FROM t").is_some());
        assert!(idents("SELECT a * 2, (b) * c, 3 * d, 'x' * e FROM t").is_some());
        assert!(idents("SELECT CASE WHEN a THEN 1 END * 2 FROM t").is_some());
    }

    #[test]
    fn wildcards_and_natural_joins_disable_projection() {
        for sql in [
            "SELECT * FROM t",
            "select distinct * from t",
            "SELECT ALL * FROM t",
            "SELECT a, * FROM t",
            "SELECT t.* FROM t",
            "SELECT count(*) FROM (SELECT * FROM t)",
            "SELECT a FROM t WHERE EXISTS (SELECT * FROM u)",
            "SELECT a FROM t NATURAL JOIN u",
            "SELECT a FROM t natural left join u",
        ] {
            assert_eq!(idents(sql), None, "{sql}");
        }
        // A column that merely is called `natural` when quoted is a name.
        assert!(idents("SELECT \"natural\" FROM t").is_some());
    }

    #[test]
    fn wildcards_over_closed_ctes_still_allow_projection() {
        // Multi-CTE pipeline with `SELECT *` and `o.*` over closed CTEs
        // (including PostgreSQL `TIMESTAMPTZ` and `EXTRACT` syntax):
        let sql = "WITH \
            parsed AS (SELECT o.order_id, o.stay_id, CAST(o.ordered_at AS TIMESTAMPTZ) AS ordered_ts, \
                              s.discharged_at FROM lab_orders o JOIN stays s ON s.stay_id = o.stay_id), \
            filtered AS (SELECT * FROM parsed WHERE ordered_ts IS NOT NULL), \
            first_res AS (SELECT order_id, min(resulted_at) AS res_ts FROM results GROUP BY order_id), \
            joined AS (SELECT f.*, r.res_ts, EXTRACT(EPOCH FROM (r.res_ts - f.ordered_ts)) AS dt \
                       FROM filtered f LEFT JOIN first_res r ON r.order_id = f.order_id) \
            SELECT count(*) FROM joined";
        let found = idents(sql).expect("wildcards only expand closed CTEs");
        for name in [
            "order_id",
            "stay_id",
            "ordered_at",
            "discharged_at",
            "resulted_at",
        ] {
            assert!(found.contains(&name.to_string()), "{name} in {found:?}");
        }
        // Unreferenced view columns are not in the set and will be pruned.
        for unused in ["order_status", "test_code", "admitted_at", "result_id"] {
            assert!(
                !found.contains(&unused.to_string()),
                "{unused} in {found:?}"
            );
        }

        // Qualified wildcard on a closed CTE joined with an external table
        // whose column is named explicitly is still closed.
        assert!(
            idents("WITH base AS (SELECT id FROM obs) SELECT base.*, c.code FROM base JOIN cond c ON c.id = base.id")
                .is_some()
        );

        // Derived subquery with explicit columns can be expanded with `*`.
        assert!(idents("SELECT * FROM (SELECT id, code FROM obs) sub").is_some());
    }

    #[test]
    fn wildcards_touching_external_tables_through_ctes_stay_disabled() {
        for sql in [
            // CTE itself expands an external table.
            "WITH a AS (SELECT * FROM obs) SELECT a.id FROM a",
            // Unqualified `*` over a closed CTE joined with an external table.
            "WITH a AS (SELECT id FROM obs) SELECT * FROM a JOIN cond ON cond.id = a.id",
            // Qualified wildcard targets the external table, not the closed CTE.
            "WITH a AS (SELECT id FROM obs) SELECT c.* FROM a JOIN cond c ON c.id = a.id",
            // Nested EXISTS subquery expands an external table.
            "WITH a AS (SELECT id FROM obs) SELECT * FROM a WHERE EXISTS (SELECT * FROM cond)",
            // Recursive CTEs stay conservative.
            "WITH RECURSIVE r AS (SELECT id FROM obs UNION ALL SELECT id FROM r) SELECT * FROM r",
        ] {
            assert_eq!(idents(sql), None, "{sql}");
        }
    }

    #[test]
    fn untokenizable_sql_disables_projection() {
        assert_eq!(idents("SELECT 'unterminated FROM t"), None);
    }

    #[test]
    fn unreferenced_columns_are_dropped_case_insensitively() {
        let view = json!({"resource":"Patient","select":[{"column":[
            {"path":"id","name":"id"},
            {"path":"gender","name":"Gender"},
            {"path":"birthDate","name":"birth_date"}]}]});
        let projected = project_view_definition(&view, &referenced(&["gender"])).unwrap();
        assert_eq!(names(&projected), ["Gender"]);
        // Everything but the columns is untouched.
        assert_eq!(projected["resource"], "Patient");
    }

    #[test]
    fn nothing_to_drop_returns_none() {
        let view = json!({"resource":"Patient","select":[{"column":[
            {"path":"id","name":"id"},{"path":"gender","name":"gender"}]}]});
        assert!(project_view_definition(&view, &referenced(&["id", "gender"])).is_none());
    }

    #[test]
    fn a_column_array_never_ends_up_empty() {
        // `count(*)`: no column is referenced, the row-producing structure
        // (the forEach and its select) must survive with one column each.
        let view = json!({"resource":"Provenance","select":[
            {"column":[{"path":"id","name":"id"},{"path":"recorded","name":"recorded"}]},
            {"forEach":"target","column":[
                {"path":"reference","name":"target_ref"},
                {"path":"display","name":"target_display"}]}]});
        let projected = project_view_definition(&view, &referenced(&[])).unwrap();
        assert_eq!(names(&projected), ["id", "target_ref"]);
        assert_eq!(projected["select"][1]["forEach"], "target");
    }

    #[test]
    fn union_branches_keep_the_same_columns() {
        // The second branch splits its columns over two selects, so its first
        // `column` array differs from the first branch's: the fallback name
        // of one must be kept in both.
        let view = json!({"resource":"Patient","select":[{"unionAll":[
            {"forEach":"telecom","column":[
                {"path":"value","name":"contact"},{"path":"system","name":"kind"}]},
            {"forEach":"address","select":[
                {"column":[{"path":"'postal'","name":"kind"}]},
                {"column":[{"path":"city","name":"contact"}]}]}]}]});
        let projected = project_view_definition(&view, &referenced(&[]));
        // contact (first branch) and kind (second branch) are both fallbacks,
        // so nothing can be dropped.
        assert!(projected.is_none());

        let view = json!({"resource":"Patient","select":[{"unionAll":[
            {"forEach":"telecom","column":[
                {"path":"value","name":"contact"},{"path":"system","name":"kind"},
                {"path":"use","name":"use"}]},
            {"forEach":"address","column":[
                {"path":"city","name":"contact"},{"path":"'postal'","name":"kind"},
                {"path":"use","name":"use"}]}]}]});
        let projected = project_view_definition(&view, &referenced(&["kind"])).unwrap();
        assert_eq!(names(&projected), ["kind", "kind"]);
    }

    #[test]
    fn columns_with_unusual_names_are_always_kept() {
        let view = json!({"resource":"Patient","select":[{"column":[
            {"path":"id","name":"id"},{"path":"gender","name":"my col"},
            {"path":"active","name":"active"}]}]});
        let projected = project_view_definition(&view, &referenced(&["id"])).unwrap();
        assert_eq!(names(&projected), ["id", "my col"]);
    }

    #[test]
    fn expression_wildcards_disable_pruning() {
        for sql in [
            "SELECT row_to_json(o.*) FROM obs o",
            "SELECT to_jsonb(o.*) AS j FROM obs o",
            "SELECT (o.*)::text FROM obs o",
            "SELECT concat_ws('|', o.*) FROM obs o",
            "SELECT ROW(o.*) FROM obs o",
            "WITH a AS (SELECT id FROM obs) SELECT array_agg(c.*) FROM a JOIN cond c ON c.id = a.id",
        ] {
            assert!(
                referenced_identifiers(sql).is_none(),
                "expression wildcard must disable pruning: {sql}"
            );
        }
    }

    #[test]
    fn quoted_mixed_case_cte_does_not_close_unquoted_external_table() {
        assert!(
            referenced_identifiers("WITH \"Obs\" AS (SELECT id FROM other_view) SELECT * FROM obs")
                .is_none()
        );
        assert!(
            referenced_identifiers("WITH obs AS (SELECT 1 AS x) SELECT * FROM \"Obs\"").is_none()
        );
        // Exact quoted match IS closed.
        let ids = referenced_identifiers(
            "WITH \"Obs\" AS (SELECT id FROM other_view) SELECT * FROM \"Obs\"",
        )
        .expect("exact quoted CTE match is closed");
        assert!(ids.contains("id"));
        assert!(!ids.contains("gender"));
    }

    #[test]
    fn positional_column_alias_on_external_relation_disables_pruning() {
        for sql in [
            "WITH q AS (SELECT p.key AS gender FROM patients AS p(key)) SELECT * FROM q",
            // Without any wildcard at all:
            "SELECT p.birthDate FROM patients AS p(birthDate)",
            "SELECT p.a, p.b FROM patients AS p(a, b)",
            "SELECT p.k FROM patients p(k) WHERE p.k = 'x'",
        ] {
            assert!(
                referenced_identifiers(sql).is_none(),
                "positional alias must disable pruning: {sql}"
            );
        }
    }

    #[test]
    fn whole_row_references_to_external_tables_disable_pruning() {
        for sql in [
            "SELECT row_to_json(o) FROM obs o",
            "SELECT to_jsonb(o) AS j FROM obs o",
            "SELECT o::text FROM obs o",
            "SELECT ROW(o) FROM obs o",
            "SELECT o FROM obs o",
            "SELECT row_to_json(obs) FROM obs",
            "SELECT o.id FROM obs o ORDER BY o::text",
            "SELECT o.id FROM obs o WHERE (SELECT row_to_json(o)) IS NOT NULL",
            "SELECT o.id FROM obs o JOIN cond c ON o::text = c::text",
        ] {
            assert!(
                referenced_identifiers(sql).is_none(),
                "whole-row reference must disable pruning: {sql}"
            );
        }

        // Whole-row reference to a closed CTE with explicit columns is safe.
        let ids = referenced_identifiers(
            "WITH a AS (SELECT o.id FROM obs o) SELECT row_to_json(a) FROM a",
        )
        .expect("whole-row reference on closed CTE does not expand obs");
        assert!(ids.contains("id"));
        assert!(!ids.contains("status"));
    }

    #[test]
    fn distinct_on_wildcard_and_subquery_are_checked() {
        assert!(
            referenced_identifiers(
                "SELECT DISTINCT ON (patient_id) * FROM obs ORDER BY patient_id, effective_date DESC"
            )
            .is_none()
        );
        assert!(
            referenced_identifiers(
                "WITH a AS (SELECT id FROM obs) \
                 SELECT DISTINCT ON ((SELECT * FROM cond LIMIT 1)) a.* FROM a"
            )
            .is_none()
        );
        // Closed CTE under DISTINCT ON still prunes, and `(a + b) * c` still prunes.
        let ids = referenced_identifiers(
            "WITH a AS (SELECT id, patient_id FROM obs) \
             SELECT DISTINCT ON (patient_id) * FROM a ORDER BY patient_id",
        )
        .expect("closed CTE under DISTINCT ON is safe");
        assert!(ids.contains("id"));
        assert!(!ids.contains("status"));

        let mul = referenced_identifiers("SELECT (a + b) * c FROM obs")
            .expect("parenthesized multiplication is not a wildcard");
        assert!(mul.contains("a"));
        assert!(!mul.contains("status"));
    }

    #[test]
    fn nested_subquery_with_own_cte_keeps_its_scope_without_rechecking() {
        let ids = referenced_identifiers(
            "WITH b AS (SELECT id FROM patients) \
             SELECT * FROM b \
             WHERE EXISTS (WITH c AS (SELECT id FROM patients) SELECT 1 WHERE EXISTS (SELECT * FROM c))",
        )
        .expect("inner CTE c is closed inside its own EXISTS subquery");
        assert!(ids.contains("id"));
        assert!(!ids.contains("gender"));
    }
}
