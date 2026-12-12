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

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;

use serde_json::Value;
use sqlparser::ast::{
    Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, JoinConstraint, JoinOperator,
    ObjectName, Query, Select, SelectItem, SetExpr, Statement, TableFactor, TableWithJoins,
    Value as SqlAstValue, Visit, Visitor,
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

/// Column names referenced by a SQL query, partitioned per external table
/// when qualifier resolution proves which table a column belongs to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReferencedColumns {
    /// Lower-cased column names attributed to a specific external table's
    /// lower-cased name.
    pub per_table: HashMap<String, HashSet<String>>,
    /// Lower-cased column names that could resolve against any external table
    /// (for example multi-part compound identifiers whose qualifier is not in
    /// lexical scope).
    pub unscoped: HashSet<String>,
}

impl ReferencedColumns {
    /// Lower-cased column names this SQL query can possibly resolve on the
    /// external table exposed under `table_label`.
    pub fn columns_for(&self, table_label: &str) -> HashSet<String> {
        let mut out = self.unscoped.clone();
        if let Some(cols) = self.per_table.get(&table_label.to_lowercase()) {
            out.extend(cols.iter().cloned());
        }
        out
    }

    /// Flat union of every referenced column name across all external tables.
    pub fn all_columns(&self) -> HashSet<String> {
        let mut out = self.unscoped.clone();
        for cols in self.per_table.values() {
            out.extend(cols.iter().cloned());
        }
        out
    }

    fn record_for_table(&mut self, target_table_lower: &str, col_lower: String) {
        self.per_table
            .entry(target_table_lower.to_string())
            .or_default()
            .insert(col_lower);
    }

    fn record_for_all_in_scope(&mut self, scope: &[Vec<FromSource>], col_lower: &str) {
        for frame in scope {
            for src in frame {
                if let Some(target) = &src.external_target {
                    self.record_for_table(target, col_lower.to_string());
                }
            }
        }
    }
}

/// Per-table version of [`referenced_identifiers`].
///
/// Returns `None` under the exact same safety conditions as
/// [`referenced_identifiers`] (parse/tokenize failure, `NATURAL JOIN`,
/// positional column alias lists on external tables, whole-row composite
/// references to external tables, or unclosed wildcards). Otherwise returns
/// the lower-cased columns each external table can possibly resolve:
///
/// - `alias.col` attributes `col` only to the external table(s) bound to
///   `alias` in the nearest lexical scope frame (falling back to `unscoped`
///   if `alias` does not match any source in scope).
/// - Unqualified `col`, SQLite double-quoted strings, and `USING (col)` are
///   attributed to every external table in lexical scope (including enclosing
///   scopes for correlated subqueries).
pub fn referenced_columns_by_table(sql: &str) -> Option<ReferencedColumns> {
    let dialect = SQLiteDialect {};
    let tokens = Tokenizer::new(&dialect, sql).tokenize().ok()?;
    for token in &tokens {
        if let Token::Word(word) = token
            && word.quote_style.is_none()
            && word.keyword == Keyword::NATURAL
        {
            return None;
        }
    }
    let parsed = Parser::parse_sql(&SQLiteDialect {}, sql)
        .or_else(|_| Parser::parse_sql(&PostgreSqlDialect {}, sql))
        .ok()?;
    let [Statement::Query(query)] = parsed.as_slice() else {
        return None;
    };
    let mut cols = ReferencedColumns::default();
    let mut scopes = Vec::new();
    if !analyze_query(query, &HashSet::new(), &mut scopes, &mut cols) {
        return None;
    }
    Some(cols)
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
    let mut cols = ReferencedColumns::default();
    let mut scopes = Vec::new();
    analyze_query(query, &HashSet::new(), &mut scopes, &mut cols)
}

fn analyze_query(
    query: &Query,
    outer_closed: &HashSet<String>,
    outer_scopes: &mut Vec<Vec<FromSource>>,
    cols: &mut ReferencedColumns,
) -> bool {
    let mut local_closed = outer_closed.clone();
    if let Some(with) = &query.with {
        if with.recursive {
            return false;
        }
        for cte in &with.cte_tables {
            if !analyze_query(&cte.query, &local_closed, outer_scopes, cols) {
                return false;
            }
            local_closed.insert(normalized_ident(&cte.alias.name));
        }
    }
    let Some(body_frame) = analyze_set_expr(&query.body, &local_closed, outer_scopes, cols) else {
        return false;
    };
    // ORDER BY / LIMIT / OFFSET / FETCH on a plain SELECT can reference
    // unselected columns of that SELECT's FROM clause (e.g. `SELECT o.id FROM
    // obs o ORDER BY o.birth_date`). Push the SELECT's FROM frame while
    // checking query-level clauses so qualified and unqualified column refs
    // resolve against the right external table(s).
    let pushed = !body_frame.is_empty();
    if pushed {
        outer_scopes.push(body_frame);
    }
    let ok = {
        let mut visitor = ScopeVisitor::new(&local_closed, outer_scopes, cols);
        let mut ok = true;
        if let Some(order_by) = &query.order_by
            && order_by.visit(&mut visitor).is_break()
        {
            ok = false;
        }
        if ok
            && let Some(limit) = &query.limit
            && limit.visit(&mut visitor).is_break()
        {
            ok = false;
        }
        if ok && !query.limit_by.is_empty() && query.limit_by.visit(&mut visitor).is_break() {
            ok = false;
        }
        if ok
            && let Some(offset) = &query.offset
            && offset.visit(&mut visitor).is_break()
        {
            ok = false;
        }
        if ok
            && let Some(fetch) = &query.fetch
            && fetch.visit(&mut visitor).is_break()
        {
            ok = false;
        }
        ok
    };
    if pushed {
        outer_scopes.pop();
    }
    ok
}

/// Analyzes a `SetExpr`, returning the `FROM` sources exposed to an enclosing
/// `Query`'s `ORDER BY` clause (non-empty for a plain `Select`, empty for
/// `SetOperation`/`Values`).
fn analyze_set_expr(
    body: &SetExpr,
    closed: &HashSet<String>,
    outer_scopes: &mut Vec<Vec<FromSource>>,
    cols: &mut ReferencedColumns,
) -> Option<Vec<FromSource>> {
    match body {
        SetExpr::Select(select) => analyze_select(select, closed, outer_scopes, cols),
        SetExpr::Query(inner) => {
            analyze_query(inner, closed, outer_scopes, cols).then_some(Vec::new())
        }
        SetExpr::SetOperation { left, right, .. } => {
            analyze_set_expr(left, closed, outer_scopes, cols)?;
            analyze_set_expr(right, closed, outer_scopes, cols)?;
            Some(Vec::new())
        }
        SetExpr::Values(values) => {
            let mut visitor = ScopeVisitor::new(closed, outer_scopes, cols);
            values
                .visit(&mut visitor)
                .is_continue()
                .then_some(Vec::new())
        }
        _ => None,
    }
}

#[derive(Clone)]
struct FromSource {
    /// Exposed name normalized with PostgreSQL case-folding rules (exact case
    /// if quoted, lowercase if unquoted) for wildcard and CTE-closure matching.
    exposed_name: Option<String>,
    /// Lower-cased exposed name for conservative column-qualifier and
    /// whole-row reference matching.
    exposed_lower: Option<String>,
    /// Lower-cased underlying external dependency table name when `!is_closed`.
    external_target: Option<String>,
    is_closed: bool,
}

fn collect_from_sources<'a>(
    twj: &'a TableWithJoins,
    closed: &HashSet<String>,
    outer_scopes: &mut Vec<Vec<FromSource>>,
    cols: &mut ReferencedColumns,
    out: &mut Vec<FromSource>,
    on_exprs: &mut Vec<&'a Expr>,
    using_cols: &mut Vec<String>,
) -> bool {
    if !collect_table_factor(
        &twj.relation,
        closed,
        outer_scopes,
        cols,
        out,
        on_exprs,
        using_cols,
    ) {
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
                JoinConstraint::Using(names) => {
                    for name in names {
                        if let Some(ident) = name.0.last() {
                            using_cols.push(ident.value.to_lowercase());
                        }
                    }
                }
                JoinConstraint::None => {}
            }
        }
        if !collect_table_factor(
            &join.relation,
            closed,
            outer_scopes,
            cols,
            out,
            on_exprs,
            using_cols,
        ) {
            return false;
        }
    }
    true
}

fn collect_table_factor<'a>(
    factor: &'a TableFactor,
    closed: &HashSet<String>,
    outer_scopes: &mut Vec<Vec<FromSource>>,
    cols: &mut ReferencedColumns,
    out: &mut Vec<FromSource>,
    on_exprs: &mut Vec<&'a Expr>,
    using_cols: &mut Vec<String>,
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
            let exposed_lower = exposed_name.as_ref().map(|s| s.to_lowercase());
            let external_target = if is_closed {
                None
            } else {
                name.0.last().map(|ident| ident.value.to_lowercase())
            };
            out.push(FromSource {
                exposed_name,
                exposed_lower,
                external_target,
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
            if !analyze_query(subquery, closed, outer_scopes, cols) {
                return false;
            }
            let exposed_name = alias.as_ref().map(|a| normalized_ident(&a.name));
            let exposed_lower = exposed_name.as_ref().map(|s| s.to_lowercase());
            out.push(FromSource {
                exposed_name,
                exposed_lower,
                external_target: None,
                is_closed: true,
            });
            true
        }
        TableFactor::NestedJoin {
            table_with_joins,
            alias: None,
        } => collect_from_sources(
            table_with_joins,
            closed,
            outer_scopes,
            cols,
            out,
            on_exprs,
            using_cols,
        ),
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

fn analyze_select(
    select: &Select,
    closed: &HashSet<String>,
    outer_scopes: &mut Vec<Vec<FromSource>>,
    cols: &mut ReferencedColumns,
) -> Option<Vec<FromSource>> {
    let mut sources = Vec::new();
    let mut on_exprs = Vec::new();
    let mut using_cols = Vec::new();
    for twj in &select.from {
        if !collect_from_sources(
            twj,
            closed,
            outer_scopes,
            cols,
            &mut sources,
            &mut on_exprs,
            &mut using_cols,
        ) {
            return None;
        }
    }
    for col in &using_cols {
        for src in &sources {
            if let Some(target) = &src.external_target {
                cols.record_for_table(target, col.clone());
            }
        }
    }

    for item in &select.projection {
        match item {
            SelectItem::Wildcard(_) => {
                if sources.is_empty() || sources.iter().any(|s| !s.is_closed) {
                    return None;
                }
            }
            SelectItem::QualifiedWildcard(obj, _) => {
                let qual = single_ident_normalized(obj)?;
                let mut matched = false;
                for source in &sources {
                    if source.exposed_name.as_deref() == Some(qual.as_str()) {
                        matched = true;
                        if !source.is_closed {
                            return None;
                        }
                    }
                }
                if !matched {
                    return None;
                }
            }
            SelectItem::UnnamedExpr(_) | SelectItem::ExprWithAlias { .. } => {}
        }
    }

    outer_scopes.push(sources.clone());
    let ok = {
        let mut visitor = ScopeVisitor::new(closed, outer_scopes, cols);
        let mut ok = true;
        for expr in on_exprs {
            if expr.visit(&mut visitor).is_break() {
                ok = false;
                break;
            }
        }
        if ok {
            for item in &select.projection {
                if let SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } = item
                    && expr.visit(&mut visitor).is_break()
                {
                    ok = false;
                    break;
                }
            }
        }
        if ok
            && let Some(distinct) = &select.distinct
            && distinct.visit(&mut visitor).is_break()
        {
            ok = false;
        }
        if ok {
            for opt in [&select.selection, &select.having, &select.qualify] {
                if let Some(expr) = opt
                    && expr.visit(&mut visitor).is_break()
                {
                    ok = false;
                    break;
                }
            }
        }
        if ok && select.group_by.visit(&mut visitor).is_break() {
            ok = false;
        }
        if ok && !select.cluster_by.is_empty() && select.cluster_by.visit(&mut visitor).is_break() {
            ok = false;
        }
        if ok
            && !select.distribute_by.is_empty()
            && select.distribute_by.visit(&mut visitor).is_break()
        {
            ok = false;
        }
        if ok && select.named_window.visit(&mut visitor).is_break() {
            ok = false;
        }
        if ok && select.sort_by.visit(&mut visitor).is_break() {
            ok = false;
        }
        ok
    };
    outer_scopes.pop();
    ok.then_some(sources)
}

/// Visits expressions owned by a single `Select` / `Query` clause to both
/// enforce projection safety and attribute column references per external
/// table:
/// - nested subqueries (`EXISTS (SELECT ...)`, `IN (SELECT ...)`, scalar
///   subqueries) are analyzed once with their own CTE and FROM scopes;
/// - any wildcard inside an expression (`row_to_json(o.*)`, `ROW(o.*)`,
///   `(o.*)::text`, `concat_ws('|', o.*)`) disables pruning, except `COUNT(*)`;
/// - any bare identifier matching an external dependency relation's exposed
///   name or alias (`row_to_json(o)`, `to_jsonb(o)`, `o::text`, `ROW(o)`,
///   `SELECT o`) disables pruning, since PostgreSQL resolves it as a whole-row
///   composite reference whose shape changes if columns are dropped;
/// - `CompoundIdentifier([q, col])` attributes `col` only to the matching
///   external source(s) in the innermost lexical scope frame binding `q`;
/// - unqualified `Identifier(col)` and SQLite double-quoted strings attribute
///   `col` to every external table currently in lexical scope.
struct ScopeVisitor<'a> {
    closed: &'a HashSet<String>,
    scopes: &'a mut Vec<Vec<FromSource>>,
    cols: &'a mut ReferencedColumns,
    query_depth: usize,
}

impl<'a> ScopeVisitor<'a> {
    fn new(
        closed: &'a HashSet<String>,
        scopes: &'a mut Vec<Vec<FromSource>>,
        cols: &'a mut ReferencedColumns,
    ) -> Self {
        Self {
            closed,
            scopes,
            cols,
            query_depth: 0,
        }
    }

    fn is_in_scope_external_name(&self, name_lower: &str) -> bool {
        self.scopes.iter().any(|frame| {
            frame
                .iter()
                .any(|src| !src.is_closed && src.exposed_lower.as_deref() == Some(name_lower))
        })
    }

    fn record_qualified(&mut self, qual: &Ident, col_lower: &str) {
        let qual_lower = qual.value.to_lowercase();
        // Walk every enclosing lexical scope frame. SQLite resolves a
        // correlated qualified reference (`t.x`) by falling through to outer
        // scopes if the inner source aliased `t` does not define column `x`
        // (even when the inner alias matches identically), so never stop early
        // at an inner frame.
        let mut matched_any = false;
        for frame in self.scopes.iter().rev() {
            for src in frame {
                if src.exposed_lower.as_deref() == Some(qual_lower.as_str()) {
                    matched_any = true;
                    if let Some(target) = &src.external_target {
                        self.cols.record_for_table(target, col_lower.to_string());
                    }
                }
            }
        }
        if !matched_any {
            // Unknown qualifier (e.g. schema-qualified or unusual syntax): stay
            // conservative and keep the column on every external table.
            self.cols.unscoped.insert(col_lower.to_string());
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

impl Visitor for ScopeVisitor<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
        let depth = self.query_depth;
        self.query_depth += 1;
        if depth == 0 && !analyze_query(query, self.closed, self.scopes, self.cols) {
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
            Expr::Identifier(ident) => {
                let lower = ident.value.to_lowercase();
                if self.is_in_scope_external_name(&lower) {
                    return ControlFlow::Break(());
                }
                self.cols.record_for_all_in_scope(self.scopes, &lower);
                ControlFlow::Continue(())
            }
            Expr::CompoundIdentifier(idents) => {
                match idents.as_slice() {
                    [qual, col] => {
                        let c = col.value.to_lowercase();
                        self.record_qualified(qual, &c);
                    }
                    [first, rest @ ..] if !rest.is_empty() => {
                        // 3+ part names (`schema.table.col` or
                        // `alias.composite_col.field`): attribute conservatively
                        // so no referenced column is ever dropped.
                        let c1 = rest[0].value.to_lowercase();
                        self.record_qualified(first, &c1);
                        for part in rest {
                            self.cols.unscoped.insert(part.value.to_lowercase());
                        }
                    }
                    _ => {}
                }
                ControlFlow::Continue(())
            }
            // SQLite may resolve a double-quoted string literal as an identifier
            // when a column name matches.
            Expr::Value(SqlAstValue::DoubleQuotedString(text)) => {
                let lower = text.to_lowercase();
                self.cols.record_for_all_in_scope(self.scopes, &lower);
                ControlFlow::Continue(())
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
/// A `column` array none of whose entries is referenced keeps one fallback
/// column: at root focus (outside `forEach`/`forEachOrNull`/`repeat`) it
/// prefers a native resource-id column (`path: "id"` or `"getResourceKey()"`)
/// so `SELECT COUNT(*) FROM v` stays an Index-Only Scan; otherwise it keeps
/// the first column name and rewrites fallback-only (unreferenced) entries to
/// a constant string path `"'1'"` so no JSONB field is extracted for an
/// unread column. That fallback name is kept everywhere it is declared so the
/// branches of a `unionAll`, which must declare the same columns, stay aligned.
pub fn project_view_definition(view: &Value, referenced: &HashSet<String>) -> Option<Value> {
    let mut keep: HashSet<String> = HashSet::new();
    // Each pass can only add names, so this ends after at most one pass per
    // `column` array.
    loop {
        let mut added = Vec::new();
        collect_fallback_columns(view, referenced, &keep, true, true, &mut added);
        if added.is_empty() {
            break;
        }
        keep.extend(added);
    }
    let mut projected = view.clone();
    let mut changed = false;
    prune_columns(&mut projected, referenced, &keep, true, true, &mut changed);
    changed.then_some(projected)
}

fn is_plain_ident(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_kept(name: &str, referenced: &HashSet<String>, keep: &HashSet<String>) -> bool {
    let lower = name.to_lowercase();
    !is_plain_ident(name) || referenced.contains(&lower) || keep.contains(&lower)
}

fn column_name(column: &Value) -> Option<&str> {
    column.get("name").and_then(Value::as_str)
}

fn node_enters_nested_focus(node: &Value) -> bool {
    node.get("forEach").is_some()
        || node.get("forEachOrNull").is_some()
        || node.get("repeat").is_some()
}

fn is_root_native_id_column(column: &Value) -> bool {
    if column.get("collection").and_then(Value::as_bool) == Some(true)
        || column.get("tag").is_some()
    {
        return false;
    }
    if !matches!(
        column.get("type").and_then(Value::as_str),
        None | Some("id" | "string")
    ) {
        return false;
    }
    matches!(
        column.get("path").and_then(Value::as_str).map(str::trim),
        Some("id" | "getResourceKey()")
    )
}

fn is_constant_fallback_column(column: &Value) -> bool {
    column.get("path").and_then(Value::as_str) == Some("'1'")
        && column.get("type").and_then(Value::as_str) == Some("string")
        && column.get("collection").is_none()
        && column.get("tag").is_none()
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

/// Pushes the cheapest fallback column name of every `column` array that would
/// otherwise end up empty: prefers a root-level native-id column (`path: "id"`
/// or `"getResourceKey()"`), otherwise falls back to the first column.
fn collect_fallback_columns(
    node: &Value,
    referenced: &HashSet<String>,
    keep: &HashSet<String>,
    root: bool,
    at_root_focus: bool,
    added: &mut Vec<String>,
) {
    let focus_is_root = at_root_focus && (root || !node_enters_nested_focus(node));
    if !root
        && let Some(columns) = node.get("column").and_then(Value::as_array)
        && !columns.iter().any(|column| {
            // A nameless column is malformed; it is kept as is (see
            // `prune_columns`), so the array is not empty either way.
            column_name(column).is_none_or(|name| is_kept(name, referenced, keep))
        })
    {
        let chosen = if focus_is_root {
            columns
                .iter()
                .find(|c| is_root_native_id_column(c))
                .and_then(column_name)
                .or_else(|| columns.first().and_then(column_name))
        } else {
            columns.first().and_then(column_name)
        };
        if let Some(name) = chosen {
            added.push(name.to_lowercase());
        }
    }
    for child in child_selects(node, root) {
        collect_fallback_columns(child, referenced, keep, false, focus_is_root, added);
    }
}

fn prune_columns(
    node: &mut Value,
    referenced: &HashSet<String>,
    keep: &HashSet<String>,
    root: bool,
    at_root_focus: bool,
    changed: &mut bool,
) {
    let focus_is_root = at_root_focus && (root || !node_enters_nested_focus(node));
    if !root && let Some(columns) = node.get_mut("column").and_then(Value::as_array_mut) {
        let before = columns.len();
        columns.retain(|column| {
            column_name(column).is_none_or(|name| is_kept(name, referenced, keep))
        });
        *changed |= columns.len() != before;
        // A column kept solely as a structural fallback (not referenced by any
        // SQL) does not need JSON extraction: keep native root-id columns as
        // is, and rewrite any JSON-reading fallback column to constant `'1'`.
        for column in columns.iter_mut() {
            let Some(name) = column_name(column).map(str::to_string) else {
                continue;
            };
            let lower = name.to_lowercase();
            let fallback_only =
                is_plain_ident(&name) && !referenced.contains(&lower) && keep.contains(&lower);
            if !fallback_only {
                continue;
            }
            if focus_is_root && is_root_native_id_column(column) {
                continue;
            }
            if is_constant_fallback_column(column) {
                continue;
            }
            if let Some(obj) = column.as_object_mut() {
                obj.insert("path".to_string(), Value::String("'1'".to_string()));
                obj.insert("type".to_string(), Value::String("string".to_string()));
                obj.remove("collection");
                obj.remove("tag");
                *changed = true;
            }
        }
    }
    let keys: &[&str] = if root {
        &["select"]
    } else {
        &["select", "unionAll"]
    };
    for key in keys {
        if let Some(children) = node.get_mut(*key).and_then(Value::as_array_mut) {
            for child in children {
                prune_columns(child, referenced, keep, false, focus_is_root, changed);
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
        let projected = project_view_definition(&view, &referenced(&[])).unwrap();
        // Both fallback column names are kept in both branches so unionAll
        // schemas stay aligned, and each unread fallback is rewritten to a
        // constant path so no JSON extraction is paid.
        assert_eq!(names(&projected), ["contact", "kind", "kind", "contact"]);
        assert_eq!(
            projected["select"][0]["unionAll"][0]["column"][0]["path"],
            "'1'"
        );
        assert_eq!(
            projected["select"][0]["unionAll"][1]["select"][1]["column"][0]["path"],
            "'1'"
        );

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

    #[test]
    fn per_table_projection_isolates_qualified_columns_across_joined_views() {
        let cols = referenced_columns_by_table(
            "SELECT o.category_code, count(*) AS n \
             FROM observations o JOIN procedures p ON p.subject_id = o.subject_id \
             GROUP BY 1",
        )
        .expect("join is projection-safe");
        let obs = cols.columns_for("observations");
        let proc_cols = cols.columns_for("procedures");
        assert!(obs.contains("category_code"));
        assert!(obs.contains("subject_id"));
        assert!(proc_cols.contains("subject_id"));
        assert!(
            !proc_cols.contains("category_code"),
            "o.category_code must not leak into procedures: {proc_cols:?}"
        );
    }

    #[test]
    fn per_table_projection_handles_unqualified_correlated_using_and_order_by() {
        // Unqualified column in a multi-table SELECT goes to all in-scope tables.
        let cols = referenced_columns_by_table(
            "SELECT status, o.code_code FROM observations o JOIN procedures p ON p.subject_id = o.subject_id",
        )
        .unwrap();
        assert!(cols.columns_for("observations").contains("status"));
        assert!(cols.columns_for("procedures").contains("status"));
        assert!(cols.columns_for("observations").contains("code_code"));
        assert!(!cols.columns_for("procedures").contains("code_code"));

        // Correlated subquery resolves outer alias to outer table and inner alias to inner table.
        let corr = referenced_columns_by_table(
            "SELECT o.id FROM observations o \
             WHERE EXISTS (SELECT 1 FROM procedures p WHERE p.code = o.subject_id)",
        )
        .unwrap();
        assert!(corr.columns_for("observations").contains("id"));
        assert!(corr.columns_for("observations").contains("subject_id"));
        assert!(!corr.columns_for("observations").contains("code"));
        assert!(corr.columns_for("procedures").contains("code"));
        assert!(!corr.columns_for("procedures").contains("subject_id"));

        // USING attributes the join column to both joined tables.
        let using = referenced_columns_by_table(
            "SELECT o.code_code FROM observations o JOIN procedures p USING (subject_id)",
        )
        .unwrap();
        assert!(using.columns_for("observations").contains("subject_id"));
        assert!(using.columns_for("procedures").contains("subject_id"));
        assert!(!using.columns_for("procedures").contains("code_code"));

        // ORDER BY referencing an unselected qualified column attributes it only to that table.
        let ord = referenced_columns_by_table(
            "SELECT o.id FROM observations o JOIN procedures p ON p.subject_id = o.subject_id \
             ORDER BY p.performed_at DESC",
        )
        .unwrap();
        assert!(ord.columns_for("procedures").contains("performed_at"));
        assert!(!ord.columns_for("observations").contains("performed_at"));

        // Window OVER (PARTITION BY / ORDER BY) and aggregate FILTER (WHERE ...)
        // must attribute their qualified columns to the right external tables.
        let win = referenced_columns_by_table(
            "SELECT o.id, \
             COUNT(*) FILTER (WHERE p.status = 'completed') AS n, \
             ROW_NUMBER() OVER (PARTITION BY o.subject_id ORDER BY p.performed_at) AS rn \
             FROM observations o JOIN procedures p ON p.subject_id = o.subject_id",
        )
        .unwrap();
        assert!(win.columns_for("procedures").contains("status"));
        assert!(win.columns_for("procedures").contains("performed_at"));
        assert!(!win.columns_for("observations").contains("status"));
        assert!(!win.columns_for("observations").contains("performed_at"));
        assert!(win.columns_for("observations").contains("subject_id"));

        // Quoted mixed-case outer alias `"Obs"` is NOT shadowed on PostgreSQL by an
        // unquoted inner CTE alias `obs`, so `"Obs".code` must still reach outer `observations`.
        let shadow = referenced_columns_by_table(
            "WITH inner_cte AS (SELECT 1 AS k) \
             SELECT \"Obs\".id FROM observations AS \"Obs\" \
             WHERE EXISTS (SELECT 1 FROM inner_cte AS obs WHERE \"Obs\".code = obs.k)",
        )
        .unwrap();
        assert!(shadow.columns_for("observations").contains("id"));
        assert!(shadow.columns_for("observations").contains("code"));

        // SQLite correlated outer-alias fallthrough: when inner `b AS t` lacks
        // column `x`, SQLite resolves `t.x` against outer `a AS t`. Both `a`
        // and `b` must retain `x`.
        let sqlite_fallthrough =
            referenced_columns_by_table("SELECT (SELECT t.x FROM b AS t) FROM a AS t").unwrap();
        assert!(sqlite_fallthrough.columns_for("a").contains("x"));
        assert!(sqlite_fallthrough.columns_for("b").contains("x"));
    }

    #[test]
    fn zero_column_fallback_prefers_native_id_else_constant() {
        // Root view whose `id` column is not first prefers `id` over JSON column 0.
        let view_with_id = json!({
            "resource": "Observation",
            "select": [{"column": [
                {"name": "code_code", "path": "code.coding.first().code", "type": "code"},
                {"name": "obs_id", "path": "id", "type": "id"},
                {"name": "status", "path": "status", "type": "code"}
            ]}]
        });
        let projected = project_view_definition(&view_with_id, &referenced(&[])).unwrap();
        assert_eq!(names(&projected), ["obs_id"]);
        assert_eq!(projected["select"][0]["column"][0]["path"], "id");

        // Root view with no `id` column keeps column 0's name but rewrites path to `'1'`.
        let view_no_id = json!({
            "resource": "Observation",
            "select": [{"column": [
                {"name": "code_code", "path": "code.coding.first().code", "type": "code"},
                {"name": "value_num", "path": "valueQuantity.value", "type": "decimal"}
            ]}]
        });
        let projected = project_view_definition(&view_no_id, &referenced(&[])).unwrap();
        assert_eq!(names(&projected), ["code_code"]);
        assert_eq!(projected["select"][0]["column"][0]["path"], "'1'");
        assert_eq!(projected["select"][0]["column"][0]["type"], "string");

        // Single-column JSON view with 0 referenced columns still rewrites to `'1'`.
        let single_col = json!({
            "resource": "Observation",
            "select": [{"column": [
                {"name": "code_code", "path": "code.coding.first().code", "type": "code"}
            ]}]
        });
        let projected = project_view_definition(&single_col, &referenced(&[])).unwrap();
        assert_eq!(projected["select"][0]["column"][0]["path"], "'1'");

        // Inside `forEach`, `path: "id"` is NOT the root resource id; rewrite to `'1'`.
        let nested_id = json!({
            "resource": "Observation",
            "select": [{"forEach": "component", "column": [
                {"name": "comp_code", "path": "code.coding.first().code", "type": "code"},
                {"name": "comp_id", "path": "id", "type": "string"}
            ]}]
        });
        let projected = project_view_definition(&nested_id, &referenced(&[])).unwrap();
        assert_eq!(names(&projected), ["comp_code"]);
        assert_eq!(projected["select"][0]["column"][0]["path"], "'1'");
    }
}
