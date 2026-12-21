//! Predicate push-down for dependency ViewDefinitions (#2574).
//!
//! A SQL query over ViewDefinition tables materializes each dependency in
//! full before its own `WHERE` runs, so a query that keeps one patient's rows
//! out of a million pays for extracting, transferring and inserting the
//! million. This module takes the simplest and most common filters of the
//! query's `WHERE` and turns them into `where` entries of the dependency
//! ViewDefinition, so the store yields only the rows the SQL can keep. The
//! SQL still runs its whole `WHERE` over what arrives.
//!
//! Soundness is the one requirement: a pushed filter must keep every row the
//! SQL's `WHERE` would keep. Both halves are conservative about it:
//!
//! - [`pushable_predicates`] parses the SQL and takes only a `SELECT` whose
//!   `FROM` is exactly the one table, with no join, subquery, CTE or set
//!   operation, and from its `WHERE` only the top-level `AND` conjuncts of the
//!   forms `col = literal`, `col <> literal`, `col IS NULL` and
//!   `col IS NOT NULL` (either operand order; `t.col` with the table's own
//!   name or alias). Any other conjunct is left to the SQL. An `OR` at the
//!   top level pushes nothing.
//! - [`selective_code_filter_from_sql`] extracts selective clinical code
//!   (`code` / `vaccineCode`) filters (`=` and bounded `IN`) from multi-table,
//!   CTE, `UNION`, and subquery statements where the dependency label is
//!   referenced **exactly once** in a non-nullable, unconditionally filtered
//!   position, without mutating the ViewDefinition's `where` clause so a
//!   `search_index` prefilter fallback keeps the exact unprefiltered SQL.
//! - [`push_down_view_definition`] turns a predicate into FHIRPath only for a
//!   column declared at the top level of the view (not under `forEach`,
//!   `forEachOrNull`, `unionAll`, `repeat` or a nested `select`), with a
//!   plain navigation `path`, `collection` unset or `false`, and a declared
//!   `type` whose comparison semantics match the literal's: string literals
//!   on string-family types (`string`, `code`, `id`, `uri`, …), numeric
//!   literals of at most 15 significant digits on `integer`, `integer64`, `positiveInt`, `unsignedInt` and
//!   `decimal`, boolean literals on `boolean`. Date, time and binary types are
//!   never compared (a string literal against a FHIRPath date is not the text
//!   comparison SQL makes), and a column without a declared `type` is never
//!   compared, since the engine's affinity-based comparison can match where
//!   FHIRPath would not. `IS NULL` / `IS NOT NULL` need no type.
//!
//! The pushed `where` reads the column's own `path` (`(path) = 'x'`,
//! `(path).exists()`), so it selects exactly the resources whose column holds
//! that value, and a view with `where` entries already keeps them.

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;

use serde_json::{Map, Value, json};
use sqlparser::ast::{
    BinaryOperator, Expr, Ident, Join, JoinConstraint, JoinOperator, ObjectName, Query, Select,
    SetExpr, Statement, TableFactor, Value as SqlValue, Visit, Visitor, visit_expressions,
    visit_relations,
};
use sqlparser::dialect::{PostgreSqlDialect, SQLiteDialect};
use sqlparser::parser::Parser;

use super::native::NativeDialect;

/// Maximum number of deduplicated literals accepted in a pushed `IN (...)` list.
const MAX_IN_LIST_LITERALS: usize = 32;
/// A literal a predicate compares a column with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Literal {
    /// A single-quoted SQL string, unescaped.
    Str(String),
    /// A numeric literal, as written (digits, an optional sign and point).
    Num(String),
    Bool(bool),
}

/// One conjunct of a SQL `WHERE` that can be pushed into a dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Predicate {
    Eq { column: String, literal: Literal },
    Ne { column: String, literal: Literal },
    IsNull { column: String },
    IsNotNull { column: String },
}

impl Predicate {
    /// The column the predicate reads, lower-cased.
    pub fn column(&self) -> &str {
        match self {
            Predicate::Eq { column, .. }
            | Predicate::Ne { column, .. }
            | Predicate::IsNull { column }
            | Predicate::IsNotNull { column } => column,
        }
    }
}

/// The predicates of `sql`'s `WHERE` that may be pushed into the table
/// `table` (a `depends-on` label), or `None` when the SQL is not one plain
/// `SELECT` over that one table, or has no `WHERE` worth pushing.
///
/// Column names are lower-cased; the SQL engine resolves them without regard
/// to case, as the ViewDefinition's column names are matched here.
pub fn pushable_predicates(sql: &str, table: &str) -> Option<Vec<Predicate>> {
    let statements = Parser::parse_sql(&SQLiteDialect {}, sql)
        .or_else(|_| Parser::parse_sql(&PostgreSqlDialect {}, sql))
        .ok()?;
    pushable_predicates_from_statements(&statements, table)
}

/// Like [`pushable_predicates`], but parses `sql` strictly in the running
/// database's `dialect`.
///
/// SQLite and PostgreSQL disagree on valid SQL text — PostgreSQL nests block
/// comments and supports `$$`-quoted strings — so a predicate seen only by
/// the other dialect's parser would filter out rows the statement returns.
pub fn pushable_predicates_for_dialect(
    sql: &str,
    table: &str,
    dialect: NativeDialect,
) -> Option<Vec<Predicate>> {
    let statements = Parser::parse_sql(dialect.parser_dialect().as_ref(), sql).ok()?;
    pushable_predicates_from_statements(&statements, table)
}

fn pushable_predicates_from_statements(
    statements: &[Statement],
    table: &str,
) -> Option<Vec<Predicate>> {
    let [Statement::Query(query)] = statements else {
        return None;
    };
    // A subquery anywhere in the statement could read the same table under
    // another name, and would then see the pushed filter too: push nothing.
    if has_nested_query(query) {
        return None;
    }
    let select = single_table_select(query)?;
    let (relation, alias) = match select.from.as_slice() {
        [from] if from.joins.is_empty() => match &from.relation {
            TableFactor::Table {
                name, alias, args, ..
            } if args.is_none() => {
                // Positional column aliases (`FROM obs AS o(code_code, id)`)
                // rebind column names by position, so `o.code_code` may refer
                // to a completely different ViewDefinition column.
                if alias.as_ref().is_some_and(|a| !a.columns.is_empty()) {
                    return None;
                }
                (name, alias.as_ref().map(|a| &a.name))
            }
            _ => return None,
        },
        _ => return None,
    };
    if !object_name_is(relation, table) {
        return None;
    }
    // A column may be qualified by the table's alias (or its table name when
    // unaliased). Quoted mixed-case qualifiers are skipped so we never conflate
    // case-sensitive PostgreSQL identifiers with folded lowercase names.
    let qualifiers: Vec<String> = match alias {
        Some(a) => ident_value(a).into_iter().collect(),
        None => vec![table.to_lowercase()],
    };
    let selection = select.selection.as_ref()?;
    let mut conjuncts = Vec::new();
    collect_conjuncts(selection, &mut conjuncts);
    let predicates: Vec<Predicate> = conjuncts
        .into_iter()
        .filter_map(|expr| predicate_of(expr, &qualifiers, true))
        .collect();
    if predicates.is_empty() {
        None
    } else {
        Some(predicates)
    }
}

/// `query` as the one `SELECT` it is, or `None` when it has a CTE or a set
/// operation.
fn single_table_select(query: &Query) -> Option<&Select> {
    if query.with.is_some() {
        return None;
    }
    match query.body.as_ref() {
        SetExpr::Select(select) => Some(select),
        _ => None,
    }
}

/// True when `query` contains another query anywhere: a subquery in the
/// projection, `WHERE`, `HAVING`, a derived table, an `IN (SELECT …)`.
fn has_nested_query(query: &Query) -> bool {
    struct Counter(usize);
    impl Visitor for Counter {
        type Break = ();
        fn pre_visit_query(&mut self, _query: &Query) -> ControlFlow<()> {
            self.0 += 1;
            if self.0 > 1 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        }
    }
    query.visit(&mut Counter(0)).is_break()
}

/// A non-empty string equality or bounded `IN (...)` list extracted for
/// selective clinical code (`code` / `vaccineCode`) pushdown.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SelectiveCodePredicate {
    Eq { column: String, value: String },
    InList { column: String, values: Vec<String> },
}

impl SelectiveCodePredicate {
    fn column(&self) -> &str {
        match self {
            SelectiveCodePredicate::Eq { column, .. }
            | SelectiveCodePredicate::InList { column, .. } => column,
        }
    }
}

fn selective_code_predicates(
    sql: &str,
    table: &str,
    dialect: NativeDialect,
) -> Option<Vec<SelectiveCodePredicate>> {
    // Read the SQL exactly as the database that runs it does. The two
    // dialects disagree on valid text (PostgreSQL nests block comments and
    // has `$$` strings), and a conjunct seen only by the other dialect's
    // reading would filter rows the statement returns.
    let statements = Parser::parse_sql(dialect.parser_dialect().as_ref(), sql).ok()?;
    let [Statement::Query(query)] = statements.as_slice() else {
        return None;
    };

    // SQL can distinguish aliases that Unicode lowercasing merges (even
    // `K` and `k`). Require ASCII identifiers on both sides of the match,
    // including the table alias in match_direct_table. Literals are unrestricted.
    if !sql.is_ascii()
        && visit_expressions(query, |expr| match expr {
            Expr::Identifier(id) if !id.value.is_ascii() => ControlFlow::Break(()),
            Expr::CompoundIdentifier(ids) if ids.iter().any(|id| !id.value.is_ascii()) => {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        })
        .is_break()
    {
        return None;
    }

    // Never push if any CTE anywhere in the query shadows `table` (case-insensitively).
    if has_shadowing_cte(query, table) {
        return None;
    }

    // Require `table` to be referenced **exactly once** across the entire query
    // AST (CTEs, UNION branches, joins, subqueries). Matching the final segment
    // case-insensitively ensures schema-qualified or mixed-case second
    // references (`public.obs`, `"Obs"`) can never slip past.
    let mut total_refs = 0usize;
    let _ = visit_relations(query, |name| {
        if object_name_matches_any_case(name, table) {
            total_refs += 1;
            if total_refs > 1 {
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    });
    if total_refs != 1 {
        return None;
    }

    let site = find_single_table_site(query, table, false)?;
    let mut conjuncts = Vec::new();
    if let Some(selection) = site.select.selection.as_ref() {
        collect_conjuncts(selection, &mut conjuncts);
    }
    for join in site.visible_joins {
        if let JoinOperator::Inner(JoinConstraint::On(on_expr)) = &join.join_operator {
            collect_conjuncts(on_expr, &mut conjuncts);
        }
    }
    let predicates: Vec<SelectiveCodePredicate> = conjuncts
        .into_iter()
        .filter_map(|expr| {
            selective_code_predicate_of(expr, &site.qualifiers, site.allow_unqualified)
        })
        .collect();
    if predicates.is_empty() {
        None
    } else {
        Some(predicates)
    }
}

struct PushSite<'a> {
    select: &'a Select,
    visible_joins: &'a [Join],
    qualifiers: Vec<String>,
    allow_unqualified: bool,
}

fn has_shadowing_cte(query: &Query, table: &str) -> bool {
    struct CteFinder<'a> {
        table: &'a str,
        found: bool,
    }
    impl Visitor for CteFinder<'_> {
        type Break = ();
        fn pre_visit_query(&mut self, q: &Query) -> ControlFlow<()> {
            if let Some(with) = &q.with
                && with
                    .cte_tables
                    .iter()
                    .any(|cte| cte.alias.name.value.eq_ignore_ascii_case(self.table))
            {
                self.found = true;
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }
    }
    let mut finder = CteFinder {
        table,
        found: false,
    };
    let _ = query.visit(&mut finder);
    finder.found
}

fn object_name_matches_any_case(name: &ObjectName, table: &str) -> bool {
    name.0
        .last()
        .is_some_and(|ident| ident.value.eq_ignore_ascii_case(table))
}

fn exposed_alias_key(factor: &TableFactor) -> Option<String> {
    match factor {
        TableFactor::Table { name, alias, .. } => {
            if let Some(a) = alias {
                Some(a.name.value.to_lowercase())
            } else {
                match name.0.as_slice() {
                    [ident] => Some(ident.value.to_lowercase()),
                    _ => None,
                }
            }
        }
        TableFactor::Derived { alias: Some(a), .. } => Some(a.name.value.to_lowercase()),
        _ => None,
    }
}

/// Locates the unique reference to `table` inside `query` when it sits at a
/// non-nullable, unconditionally filtered `FROM` / `INNER JOIN` position.
fn find_single_table_site<'a>(
    query: &'a Query,
    table: &str,
    has_enclosing_scope: bool,
) -> Option<PushSite<'a>> {
    if let Some(with) = &query.with {
        // Recursive CTEs are excluded for safety.
        if with.recursive {
            return None;
        }
        for cte in &with.cte_tables {
            if cte.from.is_some() {
                return None;
            }
            if let Some(site) = find_single_table_site(&cte.query, table, false) {
                return Some(site);
            }
        }
    }
    find_site_in_set_expr(&query.body, table, has_enclosing_scope)
}

fn find_site_in_set_expr<'a>(
    body: &'a SetExpr,
    table: &str,
    has_enclosing_scope: bool,
) -> Option<PushSite<'a>> {
    match body {
        SetExpr::Select(select) => find_site_in_select(select, table, has_enclosing_scope),
        SetExpr::SetOperation { left, right, .. } => {
            find_site_in_set_expr(left, table, has_enclosing_scope)
                .or_else(|| find_site_in_set_expr(right, table, has_enclosing_scope))
        }
        SetExpr::Query(q) => find_single_table_site(q, table, has_enclosing_scope),
        _ => None,
    }
}

fn find_site_in_select<'a>(
    select: &'a Select,
    table: &str,
    has_enclosing_scope: bool,
) -> Option<PushSite<'a>> {
    // Check direct FROM / JOIN positions of this SELECT first.
    let total_from_tables: usize = select.from.iter().map(|twj| 1 + twj.joins.len()).sum();
    let mut alias_counts: HashMap<String, usize> = HashMap::new();
    for twj in &select.from {
        if let Some(k) = exposed_alias_key(&twj.relation) {
            *alias_counts.entry(k).or_insert(0) += 1;
        }
        for join in &twj.joins {
            if let Some(k) = exposed_alias_key(&join.relation) {
                *alias_counts.entry(k).or_insert(0) += 1;
            }
        }
    }

    // Skip direct extraction when any FROM item contains an unmodeled table
    // factor (such as parenthesized `NestedJoin`, `UNNEST`, or table functions)
    // so nested outer joins or unmodeled aliases cannot hide nullability or
    // alias collisions.
    let has_unmodeled_table_factor = select.from.iter().any(|twj| {
        !matches!(
            twj.relation,
            TableFactor::Table { .. } | TableFactor::Derived { .. }
        ) || twj.joins.iter().any(|j| {
            !matches!(
                j.relation,
                TableFactor::Table { .. } | TableFactor::Derived { .. }
            )
        })
    });

    for twj in &select.from {
        // Any RIGHT/FULL/non-standard join in this chain can null-pad the base
        // relation or reorder nullability: skip direct extraction on this chain.
        let has_right_or_full = twj.joins.iter().any(|j| {
            !matches!(
                j.join_operator,
                JoinOperator::Inner(_) | JoinOperator::CrossJoin | JoinOperator::LeftOuter(_)
            )
        });
        let has_left_outer = twj
            .joins
            .iter()
            .any(|j| matches!(j.join_operator, JoinOperator::LeftOuter(_)));

        if !has_unmodeled_table_factor && !has_right_or_full {
            // The first table is kept whole by the LEFT JOINs after it, and a
            // table joined INNER or CROSS is never the null-padded side.
            let never_null_padded = std::iter::once((0, &twj.relation)).chain(
                twj.joins
                    .iter()
                    .enumerate()
                    .filter(|(_, join)| {
                        matches!(
                            join.join_operator,
                            JoinOperator::Inner(_) | JoinOperator::CrossJoin
                        )
                    })
                    .map(|(index, join)| (index, &join.relation)),
            );
            for (first_visible, factor) in never_null_padded {
                if let Some(qualifiers) = match_direct_table(factor, table, &alias_counts) {
                    return Some(PushSite {
                        select,
                        // An earlier ON can reference an outer alias with the same
                        // spelling. This factor enters scope at its own join.
                        visible_joins: if !has_left_outer && select.from.len() == 1 {
                            &twj.joins[first_visible..]
                        } else {
                            &[]
                        },
                        qualifiers,
                        allow_unqualified: !has_enclosing_scope && total_from_tables == 1,
                    });
                }
            }
        }

        // Recurse into non-lateral derived subqueries in FROM / JOINs (they
        // cannot see outer FROM aliases).
        if let TableFactor::Derived {
            lateral: false,
            subquery,
            ..
        } = &twj.relation
            && let Some(site) = find_single_table_site(subquery, table, false)
        {
            return Some(site);
        }
        for join in &twj.joins {
            if let TableFactor::Derived {
                lateral: false,
                subquery,
                ..
            } = &join.relation
                && let Some(site) = find_single_table_site(subquery, table, false)
            {
                return Some(site);
            }
        }
    }

    // Recurse into subqueries inside WHERE (e.g. `EXISTS (SELECT 1 FROM table WHERE ...)`).
    if let Some(selection) = &select.selection
        && let Some(site) = find_site_in_expr(selection, table)
    {
        return Some(site);
    }

    None
}

fn find_site_in_expr<'a>(expr: &'a Expr, table: &str) -> Option<PushSite<'a>> {
    match expr {
        Expr::Nested(inner) | Expr::UnaryOp { expr: inner, .. } => find_site_in_expr(inner, table),
        Expr::BinaryOp { left, right, .. } => {
            find_site_in_expr(left, table).or_else(|| find_site_in_expr(right, table))
        }
        Expr::Exists { subquery, .. } | Expr::Subquery(subquery) => {
            find_single_table_site(subquery, table, true)
        }
        Expr::InSubquery { subquery, .. } => find_single_table_site(subquery, table, true),
        _ => None,
    }
}

fn match_direct_table(
    factor: &TableFactor,
    table: &str,
    alias_counts: &HashMap<String, usize>,
) -> Option<Vec<String>> {
    let TableFactor::Table {
        name, alias, args, ..
    } = factor
    else {
        return None;
    };
    if args.is_some() || !object_name_is(name, table) {
        return None;
    }
    // Positional column aliases (`FROM obs AS o(code_code, id)`) rebind column
    // names by position, so `o.code_code` may refer to another ViewDefinition column.
    if alias.as_ref().is_some_and(|a| !a.columns.is_empty()) {
        return None;
    }
    // A column may be qualified by the table's alias (or its table name when
    // unaliased). Quoted mixed-case qualifiers are skipped so we never conflate
    // case-sensitive PostgreSQL identifiers with folded lowercase names.
    let qualifier = match alias {
        Some(a) if !a.name.value.is_ascii() => return None,
        Some(a) => ident_value(&a.name)?,
        None => ident_value(name.0.first()?)?,
    };
    // Never match if another relation in the same FROM exposes the same alias.
    if alias_counts.get(&qualifier).copied().unwrap_or(0) > 1 {
        return None;
    }
    Some(vec![qualifier])
}

fn object_name_is(name: &ObjectName, table: &str) -> bool {
    match name.0.as_slice() {
        [ident] => {
            if ident.quote_style.is_some() {
                ident.value == table
            } else {
                ident.value.eq_ignore_ascii_case(table)
            }
        }
        _ => false,
    }
}

/// The top-level `AND` conjuncts of `expr`, parentheses removed.
fn collect_conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            collect_conjuncts(left, out);
            collect_conjuncts(right, out);
        }
        Expr::Nested(inner) => collect_conjuncts(inner, out),
        other => out.push(other),
    }
}

/// `expr` as a pushable predicate, when it is one.
fn predicate_of(expr: &Expr, qualifiers: &[String], allow_unqualified: bool) -> Option<Predicate> {
    match expr {
        Expr::Nested(inner) => predicate_of(inner, qualifiers, allow_unqualified),
        Expr::IsNull(inner) => Some(Predicate::IsNull {
            column: column_of(inner, qualifiers, allow_unqualified)?,
        }),
        Expr::IsNotNull(inner) => Some(Predicate::IsNotNull {
            column: column_of(inner, qualifiers, allow_unqualified)?,
        }),
        Expr::BinaryOp { left, op, right } => {
            let (column, literal) = column_and_literal(left, right, qualifiers, allow_unqualified)?;
            match op {
                BinaryOperator::Eq => Some(Predicate::Eq { column, literal }),
                BinaryOperator::NotEq => Some(Predicate::Ne { column, literal }),
                _ => None,
            }
        }
        _ => None,
    }
}

/// `expr` as a non-empty string equality or bounded `IN (...)` list for
/// selective clinical code pushdown.
fn selective_code_predicate_of(
    expr: &Expr,
    qualifiers: &[String],
    allow_unqualified: bool,
) -> Option<SelectiveCodePredicate> {
    match expr {
        Expr::Nested(inner) => selective_code_predicate_of(inner, qualifiers, allow_unqualified),
        Expr::InList {
            expr,
            list,
            negated: false,
        } => {
            if list.is_empty() {
                return None;
            }
            let column = column_of(expr, qualifiers, allow_unqualified)?;
            let mut values: Vec<String> = Vec::with_capacity(list.len().min(MAX_IN_LIST_LITERALS));
            for item in list {
                let value = code_value(literal_of(item)?)?;
                if !values.contains(&value) {
                    if values.len() == MAX_IN_LIST_LITERALS {
                        return None;
                    }
                    values.push(value);
                }
            }
            if values.is_empty() {
                return None;
            }
            Some(SelectiveCodePredicate::InList { column, values })
        }
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => {
            let (column, literal) = column_and_literal(left, right, qualifiers, allow_unqualified)?;
            let value = code_value(literal)?;
            Some(SelectiveCodePredicate::Eq { column, value })
        }
        _ => None,
    }
}

/// The column and the literal of a comparison written either way round:
/// `column op literal` or `literal op column`.
fn column_and_literal(
    left: &Expr,
    right: &Expr,
    qualifiers: &[String],
    allow_unqualified: bool,
) -> Option<(String, Literal)> {
    match (
        column_of(left, qualifiers, allow_unqualified),
        literal_of(right),
    ) {
        (Some(column), Some(literal)) => Some((column, literal)),
        _ => Some((
            column_of(right, qualifiers, allow_unqualified)?,
            literal_of(left)?,
        )),
    }
}

/// A code the `search_index` can be asked for: a non-empty string without
/// control characters.
fn code_value(literal: Literal) -> Option<String> {
    match literal {
        Literal::Str(text) if !text.is_empty() && !text.chars().any(char::is_control) => Some(text),
        _ => None,
    }
}

/// The column `expr` names, lower-cased: a bare identifier (only when
/// `allow_unqualified` is true), or one qualified by the table's name or alias.
/// Returns `None` for quoted identifiers that contain uppercase characters so
/// case-sensitive PostgreSQL names like `"Code"` are never folded onto `"code"`.
fn column_of(expr: &Expr, qualifiers: &[String], allow_unqualified: bool) -> Option<String> {
    match expr {
        Expr::Identifier(ident) if allow_unqualified => ident_value(ident),
        Expr::CompoundIdentifier(parts) => match parts.as_slice() {
            [qualifier, column]
                if ident_value(qualifier).is_some_and(|q| qualifiers.contains(&q)) =>
            {
                ident_value(column)
            }
            _ => None,
        },
        Expr::Nested(inner) => column_of(inner, qualifiers, allow_unqualified),
        _ => None,
    }
}

fn ident_value(ident: &Ident) -> Option<String> {
    let lower = ident.value.to_lowercase();
    if ident.quote_style.is_some() && ident.value != lower {
        return None;
    }
    Some(lower)
}

fn literal_of(expr: &Expr) -> Option<Literal> {
    match expr {
        Expr::Value(SqlValue::SingleQuotedString(text)) => Some(Literal::Str(text.clone())),
        Expr::Value(SqlValue::Boolean(value)) => Some(Literal::Bool(*value)),
        Expr::Value(SqlValue::Number(text, _))
            if is_plain_number(text) && significant_digits(text) <= MAX_PUSHED_DIGITS =>
        {
            Some(Literal::Num(text.clone()))
        }
        Expr::Nested(inner) => literal_of(inner),
        _ => None,
    }
}

/// The most significant digits a pushed numeric literal may have.
///
/// Two reasons, both about keeping every row the SQL would keep. A FHIRPath
/// integer is an `i64` and a decimal a `rust_decimal`, so a longer literal
/// (`99999999999999999999`) does not parse and the view fails instead of
/// returning the rows. And the SQL engine compares numbers as `f64`, while a
/// store may compare the pushed `where` exactly (PostgreSQL's `numeric`), so
/// `= 5.0000000000000001` is `5` to the SQL but not to the store. Any decimal
/// of at most 15 significant digits survives the round trip through `f64`.
const MAX_PUSHED_DIGITS: usize = 15;

/// The significant digits of a plain number: its digits without the point,
/// leading zeros and a fraction's trailing zeros.
fn significant_digits(text: &str) -> usize {
    let text = if text.contains('.') {
        text.trim_end_matches('0')
    } else {
        text
    };
    text.chars()
        .filter(char::is_ascii_digit)
        .skip_while(|c| *c == '0')
        .count()
}

/// Digits with at most one point: the shape of a FHIRPath number literal.
/// Exponents and other spellings are not pushed.
fn is_plain_number(text: &str) -> bool {
    let mut points = 0;
    !text.is_empty()
        && text.chars().all(|c| {
            if c == '.' {
                points += 1;
                true
            } else {
                c.is_ascii_digit()
            }
        })
        && points <= 1
        && !text.starts_with('.')
        && !text.ends_with('.')
}

/// The type family a declared column `type` belongs to, for matching a
/// literal; `None` for types this module never compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypeFamily {
    Str,
    Num,
    Bool,
}

fn type_family(type_code: &str) -> Option<TypeFamily> {
    match type_code {
        "boolean" => Some(TypeFamily::Bool),
        "integer" | "integer64" | "positiveInt" | "unsignedInt" | "decimal" => {
            Some(TypeFamily::Num)
        }
        "string" | "code" | "id" | "uri" | "url" | "canonical" | "oid" | "uuid" | "markdown" => {
            Some(TypeFamily::Str)
        }
        _ => None,
    }
}

fn literal_family(literal: &Literal) -> TypeFamily {
    match literal {
        Literal::Str(_) => TypeFamily::Str,
        Literal::Num(_) => TypeFamily::Num,
        Literal::Bool(_) => TypeFamily::Bool,
    }
}

/// A column the predicates may apply to: a top-level column of `view` with a
/// plain navigation path and no collection, keyed by its lower-cased name.
struct TopLevelColumn {
    exact_name: String,
    path: String,
    type_code: Option<String>,
}

/// Returns every lower-cased column name that appears more than once in the
/// view's output row schema or has multiple distinct case spellings across the
/// ViewDefinition (e.g., `"Code"` and `"code"`, or `"code"` declared both at
/// top level and inside a `forEach`). Such names are excluded from pushdown so
/// case-folding can never bind a predicate to the wrong column.
fn colliding_column_names(view: &Value) -> HashSet<String> {
    fn walk_select(
        node: &Value,
        spellings: &mut HashMap<String, HashSet<String>>,
    ) -> HashMap<String, usize> {
        let mut counts: HashMap<String, usize> = HashMap::new();
        if let Some(columns) = node.get("column").and_then(Value::as_array) {
            for col in columns {
                if let Some(name) = col.get("name").and_then(Value::as_str) {
                    let lower = name.to_lowercase();
                    *counts.entry(lower.clone()).or_insert(0) += 1;
                    spellings.entry(lower).or_default().insert(name.to_string());
                }
            }
        }
        if let Some(children) = node.get("select").and_then(Value::as_array) {
            for child in children {
                for (name, count) in walk_select(child, spellings) {
                    *counts.entry(name).or_insert(0) += count;
                }
            }
        }
        if let Some(branches) = node.get("unionAll").and_then(Value::as_array) {
            let mut branch_max: HashMap<String, usize> = HashMap::new();
            for branch in branches {
                for (name, count) in walk_select(branch, spellings) {
                    let entry = branch_max.entry(name).or_insert(0);
                    *entry = (*entry).max(count);
                }
            }
            for (name, count) in branch_max {
                *counts.entry(name).or_insert(0) += count;
            }
        }
        counts
    }

    let mut total_counts: HashMap<String, usize> = HashMap::new();
    let mut spellings: HashMap<String, HashSet<String>> = HashMap::new();
    if let Some(selects) = view.get("select").and_then(Value::as_array) {
        for select in selects {
            for (name, count) in walk_select(select, &mut spellings) {
                *total_counts.entry(name).or_insert(0) += count;
            }
        }
    }
    let mut colliding = HashSet::new();
    for (name, count) in total_counts {
        if count > 1 {
            colliding.insert(name);
        }
    }
    for (name, exact_set) in spellings {
        if exact_set.len() > 1 {
            colliding.insert(name);
        }
    }
    colliding
}

fn top_level_columns(view: &Value) -> Vec<(String, TopLevelColumn)> {
    let colliding = colliding_column_names(view);
    let mut out = Vec::new();
    let Some(selects) = view.get("select").and_then(Value::as_array) else {
        return out;
    };
    for select in selects {
        let Some(select) = select.as_object() else {
            continue;
        };
        // Only a select that is nothing but columns: its paths read the
        // resource itself, as a `where` does.
        if select.keys().any(|key| {
            !matches!(
                key.as_str(),
                "column" | "id" | "extension" | "modifierExtension"
            )
        }) {
            continue;
        }
        let Some(columns) = select.get("column").and_then(Value::as_array) else {
            continue;
        };
        for column in columns {
            let (Some(name), Some(path)) = (
                column.get("name").and_then(Value::as_str),
                column.get("path").and_then(Value::as_str),
            ) else {
                continue;
            };
            let lower = name.to_lowercase();
            if colliding.contains(&lower) {
                continue;
            }
            if column.get("collection").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if !is_plain_navigation(path) {
                continue;
            }
            out.push((
                lower,
                TopLevelColumn {
                    exact_name: name.to_string(),
                    path: path.to_string(),
                    type_code: column
                        .get("type")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                },
            ));
        }
    }
    out
}

/// A path of identifiers joined by `.`, with `first()` and `last()` steps
/// allowed: the shape whose value the column holds verbatim, so comparing
/// it in a `where` compares the column.
fn is_plain_navigation(path: &str) -> bool {
    !path.is_empty()
        && path.split('.').all(|step| {
            step == "first()"
                || step == "last()"
                || (!step.is_empty()
                    && step
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '`'))
        })
}

/// FHIRPath string literal of `text`.
fn fhirpath_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('\'');
    out
}

fn fhirpath_literal(literal: &Literal) -> String {
    match literal {
        Literal::Str(text) => fhirpath_string(text),
        Literal::Num(text) => text.clone(),
        Literal::Bool(value) => value.to_string(),
    }
}

/// `view` with a `where` entry for every predicate that applies to one of its
/// top-level typed columns, or `None` when none applies. Predicates that do
/// not apply are simply not pushed; the SQL still enforces them.
pub fn push_down_view_definition(view: &Value, predicates: &[Predicate]) -> Option<Value> {
    let columns = top_level_columns(view);
    let mut pushed: Vec<Value> = Vec::new();
    for predicate in predicates {
        let Some((_, column)) = columns.iter().find(|(name, _)| name == predicate.column()) else {
            continue;
        };
        let expr = match predicate {
            Predicate::IsNull { .. } => format!("({}).empty()", column.path),
            Predicate::IsNotNull { .. } => format!("({}).exists()", column.path),
            Predicate::Eq { literal, .. } | Predicate::Ne { literal, .. } => {
                let family = column.type_code.as_deref().and_then(type_family);
                if family != Some(literal_family(literal)) {
                    continue;
                }
                let op = if matches!(predicate, Predicate::Eq { .. }) {
                    "="
                } else {
                    "!="
                };
                format!("({}) {op} {}", column.path, fhirpath_literal(literal))
            }
        };
        pushed.push(json!({ "path": expr }));
    }
    append_where_entries(view, pushed)
}

fn append_where_entries(view: &Value, pushed: Vec<Value>) -> Option<Value> {
    if pushed.is_empty() {
        return None;
    }
    let mut out = view.clone();
    let object: &mut Map<String, Value> = out.as_object_mut()?;
    let wheres = object
        .entry("where")
        .or_insert_with(|| Value::Array(Vec::new()));
    wheres.as_array_mut()?.extend(pushed);
    Some(out)
}

/// Maps a scalar selective clinical token code path (`code` or `vaccineCode`)
/// onto its root FHIR element name and standard SearchParameter code.
/// Multi-valued `code.coding.code` is intentionally excluded because scalar
/// SQL equality does not match FHIRPath collection equality when `coding` has
/// multiple entries.
fn selective_code_field_param(path: &str) -> Option<(&'static str, &'static str)> {
    match path {
        "code.coding.first().code" | "code.code" => Some(("code", "code")),
        "vaccineCode.coding.first().code" | "vaccineCode.code" => {
            Some(("vaccineCode", "vaccine-code"))
        }
        _ => None,
    }
}

fn is_selective_code_path(path: &str) -> bool {
    selective_code_field_param(path).is_some()
}

/// Extracts a selective clinical concept code equality (`code` or
/// `vaccineCode`) from a single-table SQL `WHERE` clause parsed strictly in
/// `dialect`, without modifying `view`.
///
/// Returns `(field_name, param_name, code)` for the first matching typed
/// top-level string-family column whose navigation path is eligible for
/// `search_index` prefiltering.
pub fn single_table_selective_code_filter(
    view: &Value,
    sql: &str,
    table: &str,
    dialect: NativeDialect,
) -> Option<(&'static str, &'static str, String)> {
    let predicates = pushable_predicates_for_dialect(sql, table, dialect)?;
    let columns = top_level_columns(view);
    for pred in predicates {
        let Predicate::Eq {
            column,
            literal: Literal::Str(code),
        } = pred
        else {
            continue;
        };
        if code.is_empty() {
            continue;
        }
        let Some((_, col)) = columns.iter().find(|(name, _)| *name == column) else {
            continue;
        };
        if col.exact_name != column {
            continue;
        }
        if col.type_code.as_deref().and_then(type_family) != Some(TypeFamily::Str) {
            continue;
        }
        if let Some((field_name, param_name)) = selective_code_field_param(&col.path) {
            return Some((field_name, param_name, code));
        }
    }
    None
}

/// Like [`push_down_view_definition`], but pushes **only** non-empty string
/// equality predicates (`=`) targeting selective clinical concept code columns
/// (`code` / `vaccineCode`).
///
/// Used by native SQL backends (PostgreSQL, SQLite) so a single-view SQL
/// `WHERE code_code = '...'` exposes the selective token equality to the
/// backend's `search_index` prefilter while leaving non-code predicates in the
/// outer SQL (avoiding unnecessary detoast fencing on unfenced flat views).
pub fn push_down_selective_code_predicates(
    view: &Value,
    predicates: &[Predicate],
) -> Option<Value> {
    let columns = top_level_columns(view);
    let selective: Vec<Predicate> = predicates
        .iter()
        .filter(|pred| match pred {
            Predicate::Eq {
                column,
                literal: Literal::Str(s),
            } if !s.is_empty() => {
                columns
                    .iter()
                    .find(|(name, _)| name == column)
                    .is_some_and(|(_, col)| {
                        col.exact_name == *column && is_selective_code_path(&col.path)
                    })
            }
            _ => false,
        })
        .cloned()
        .collect();
    if selective.is_empty() {
        return None;
    }
    push_down_view_definition(view, &selective)
}

/// Extracts a selective clinical concept code candidate
/// `(field_name, param_name, codes)` targeting `code` / `vaccineCode` for a
/// dependency label `table` referenced **exactly once** in `sql` (including
/// inside CTEs, `UNION` branches, non-nullable `FROM` / `INNER JOIN`
/// positions, derived subqueries, and `WHERE` subqueries).
///
/// Unlike [`push_down_view_definition`], this does not mutate `view.where`:
/// native SQL runners use the returned candidate only to probe `search_index`
/// and inject `id = ANY(...)` when within the candidate cap. Whenever the
/// prefilter falls back (`exceeded_cap`, `index_pending`, etc.) or `table` has
/// no selective code predicate, `view` and its compiled SQL stay byte-identical
/// to an unprefiltered run and the outer SQL enforces the full `WHERE`.
///
/// `sql` is parsed in `dialect`, the dialect of the database that runs it.
#[doc(hidden)]
pub fn selective_code_filter_from_sql(
    view: &Value,
    sql: &str,
    table: &str,
    dialect: NativeDialect,
) -> Option<(&'static str, &'static str, Vec<String>)> {
    let predicates = selective_code_predicates(sql, table, dialect)?;
    let columns = top_level_columns(view);
    let mut best: Option<(&'static str, &'static str, Vec<String>)> = None;
    for predicate in predicates {
        let Some((_, column)) = columns.iter().find(|(name, _)| name == predicate.column()) else {
            continue;
        };
        if column.exact_name != predicate.column() {
            continue;
        }
        let Some((field_name, param_name)) = selective_code_field_param(&column.path) else {
            continue;
        };
        // Native SQL runners project both string-typed and untyped (`type`
        // omitted) selective code columns as text (`#>>` on PostgreSQL,
        // `json_extract` on SQLite), matching the SQL string comparison
        // verbatim. Explicitly non-string declared types (e.g. `integer`,
        // `boolean`) are still refused.
        if column
            .type_code
            .as_deref()
            .is_some_and(|ty| type_family(ty) != Some(TypeFamily::Str))
        {
            continue;
        }
        let codes = match predicate {
            SelectiveCodePredicate::Eq { value, .. } => vec![value],
            SelectiveCodePredicate::InList { values, .. } => values,
        };
        let replace = match &best {
            None => true,
            Some((_, _, prev)) => codes.len() < prev.len(),
        };
        if replace {
            best = Some((field_name, param_name, codes));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`selective_code_filter_from_sql`] for a statement PostgreSQL runs.
    fn code_filter(
        view: &Value,
        sql: &str,
        table: &str,
    ) -> Option<(&'static str, &'static str, Vec<String>)> {
        selective_code_filter_from_sql(view, sql, table, NativeDialect::Postgres)
    }

    fn eq(column: &str, literal: Literal) -> Predicate {
        Predicate::Eq {
            column: column.into(),
            literal,
        }
    }

    #[test]
    fn takes_top_level_conjuncts_in_either_operand_order_and_with_a_qualifier() {
        let predicates = pushable_predicates(
            "SELECT id FROM obs o WHERE o.status = 'final' AND 5 = value AND (o.unit IS NOT NULL) \
             AND flag = true AND lower(code) = 'x' AND note IS NULL",
            "obs",
        )
        .expect("a plain select over obs");
        assert_eq!(
            predicates,
            vec![
                eq("status", Literal::Str("final".into())),
                eq("value", Literal::Num("5".into())),
                Predicate::IsNotNull {
                    column: "unit".into()
                },
                eq("flag", Literal::Bool(true)),
                Predicate::IsNull {
                    column: "note".into()
                },
            ]
        );
    }

    /// A numeric literal past 15 significant digits is left to the SQL: past
    /// `i64` it does not parse as FHIRPath (the view failed with a 500), and
    /// past `f64` precision the store's exact comparison drops rows the SQL's
    /// float comparison keeps (`= 5.0000000000000001` on PostgreSQL).
    #[test]
    fn a_numeric_literal_past_fifteen_significant_digits_is_not_pushed() {
        let predicates = pushable_predicates(
            "SELECT id FROM t WHERE a = 99999999999999999999 AND b = 9223372036854775808 \
             AND c = 5.0000000000000001 AND d = 0.1000000000000000000001 \
             AND e = 123456789012345 AND f = 0.000000000000000000001 AND g = 1.500000000000000000 \
             AND h = 00000000000000000000042",
            "t",
        )
        .expect("the short literals are pushable");
        assert_eq!(
            predicates,
            vec![
                eq("e", Literal::Num("123456789012345".into())),
                eq("f", Literal::Num("0.000000000000000000001".into())),
                eq("g", Literal::Num("1.500000000000000000".into())),
                eq("h", Literal::Num("00000000000000000000042".into())),
            ]
        );

        let columns: Vec<Value> = ["e", "f", "g", "h"]
            .map(|name| json!({"name": name, "path": "valueQuantity.value", "type": "decimal"}))
            .into();
        let view = json!({
            "resourceType": "ViewDefinition", "resource": "Observation",
            "select": [{"column": columns}]
        });
        let pushed = push_down_view_definition(&view, &predicates).expect("pushed");
        for entry in pushed["where"].as_array().expect("where entries") {
            let path = entry["path"].as_str().expect("a path");
            helios_fhirpath::parse_expression(path)
                .unwrap_or_else(|e| panic!("pushed `{path}` must parse as FHIRPath: {e}"));
        }
    }

    #[test]
    fn significant_digits_ignore_the_point_leading_zeros_and_fraction_trailing_zeros() {
        assert_eq!(significant_digits("0"), 0);
        assert_eq!(significant_digits("100"), 3);
        assert_eq!(significant_digits("007"), 1);
        assert_eq!(significant_digits("0.0010"), 1);
        assert_eq!(significant_digits("12.340"), 4);
        assert_eq!(significant_digits("5.0000000000000001"), 17);
    }

    #[test]
    fn not_equal_is_pushed_and_other_comparisons_are_not() {
        let predicates =
            pushable_predicates("select * from t where a <> 'x' and b != 2 and c > 3", "t")
                .expect("pushable");
        assert_eq!(
            predicates,
            vec![
                Predicate::Ne {
                    column: "a".into(),
                    literal: Literal::Str("x".into())
                },
                Predicate::Ne {
                    column: "b".into(),
                    literal: Literal::Num("2".into())
                },
            ]
        );
    }

    #[test]
    fn an_or_at_the_top_level_joins_subqueries_ctes_and_other_tables_push_nothing() {
        for sql in [
            "SELECT id FROM obs WHERE status = 'final' OR status = 'amended'",
            "SELECT id FROM obs JOIN pat ON pat.id = obs.subject WHERE obs.status = 'final'",
            "SELECT id FROM obs WHERE status = 'final' AND id IN (SELECT id FROM other)",
            "WITH x AS (SELECT 1) SELECT id FROM obs WHERE status = 'final'",
            "SELECT id FROM obs WHERE status = 'final' UNION SELECT id FROM obs",
            "SELECT (SELECT count(*) FROM obs) FROM obs WHERE status = 'final'",
            "SELECT id FROM other WHERE status = 'final'",
            "SELECT id FROM obs",
            "SELECT id FROM obs WHERE other.status = 'final'",
            "SELECT id FROM obs WHERE status = 'final' AND value = -1 AND v = 1e3",
        ] {
            let predicates = pushable_predicates(sql, "obs");
            assert!(
                predicates.is_none() || sql.contains("-1 AND"),
                "{sql}: {predicates:?}"
            );
        }
        // Only the pushable conjunct of the mixed one.
        assert_eq!(
            pushable_predicates(
                "SELECT id FROM obs WHERE status = 'final' AND value = -1 AND v = 1e3",
                "obs"
            ),
            Some(vec![eq("status", Literal::Str("final".into()))])
        );
    }

    #[test]
    fn selective_code_respects_distinct_non_ascii_aliases() {
        // Neither database folds these distinct aliases together.
        for dialect in [NativeDialect::Postgres, NativeDialect::Sqlite] {
            for (outer, inner) in [("ä", "Ä"), ("K", "k"), ("k", "K")] {
                let sql = format!(
                    "SELECT {outer}.id FROM cond {outer} WHERE EXISTS (\
                     SELECT 1 FROM obs {inner} WHERE {outer}.code = 'A' AND {inner}.id = 'o06')"
                );
                assert_eq!(
                    selective_code_filter_from_sql(&view(), &sql, "obs", dialect),
                    None,
                    "{sql}"
                );
            }
        }
    }

    #[test]
    fn selective_code_respects_join_visibility() {
        // The first ON sees the outer o. The local o is introduced later,
        // and the subquery may need a row with a completely different code.
        let sql = "SELECT o.id FROM cond o WHERE EXISTS (\
                   SELECT 1 FROM pat p JOIN pat q ON o.code = 'A' \
                   CROSS JOIN obs o WHERE o.id = 'o06')";
        assert_eq!(code_filter(&view(), sql, "obs"), None);

        let sql = "SELECT p.id FROM pat p JOIN obs o ON o.code = 'A' \
                   JOIN pat q ON q.id = p.id";
        assert_eq!(
            code_filter(&view(), sql, "obs"),
            Some(("code", "code", vec!["A".into()]))
        );
    }

    #[test]
    fn selective_code_from_sql_refuses_unsafe_or_ambiguous_queries() {
        for sql in [
            // Top-level OR
            "SELECT id FROM obs WHERE code = '5905-5' OR code = '89579-7'",
            // Multi-reference label (UNION)
            "SELECT id FROM obs WHERE code = '5905-5' UNION SELECT id FROM obs",
            // Multi-reference label (self-join)
            "SELECT a.id FROM obs a JOIN obs b ON a.id = b.id WHERE a.code = '5905-5'",
            // Multi-reference label (subquery also reads obs)
            "SELECT (SELECT count(*) FROM obs) FROM obs WHERE code = '5905-5'",
            // Schema-qualified second reference
            "SELECT a.id FROM obs a JOIN public.obs b ON a.id = b.id WHERE a.code = '5905-5'",
            // Different table
            "SELECT id FROM other WHERE code = '5905-5'",
            // No WHERE
            "SELECT id FROM obs",
            // Wrong qualifier
            "SELECT id FROM obs WHERE other.code = '5905-5'",
            // LEFT JOIN nullable side must NEVER push
            "SELECT p.id FROM pat p LEFT JOIN obs o ON o.pat = p.id WHERE o.code = '5905-5'",
            // RIGHT JOIN base side can be null-padded: must NEVER push
            "SELECT o.id FROM obs o RIGHT JOIN pat p ON p.id = o.pat WHERE o.code = '5905-5'",
            // FULL JOIN must NEVER push
            "SELECT o.id FROM obs o FULL JOIN pat p ON p.id = o.pat WHERE o.code = '5905-5'",
            // Parenthesized nested join hides outer-join nullability: must NEVER push
            "SELECT o.id FROM (pat p LEFT JOIN obs o ON o.pat = p.id) WHERE o.code = '5905-5'",
            // Unqualified column in a multi-table join is ambiguous: must NEVER push
            "SELECT obs.id FROM obs JOIN pat ON pat.id = obs.subject WHERE code = '5905-5'",
            // CTE shadowing the dependency label name
            "WITH obs AS (SELECT '5905-5' AS code) SELECT code FROM obs WHERE code = '5905-5'",
            // LEFT JOIN ON filter on preserved side does NOT filter rows of obs
            "SELECT o.id FROM obs o LEFT JOIN pat p ON p.id = o.pat AND o.code = '5905-5'",
            // NOT IN is not pushed
            "SELECT id FROM obs WHERE code NOT IN ('a', 'b')",
            // IN list containing NULL is not pushed
            "SELECT id FROM obs WHERE code IN ('a', NULL)",
            // IN list containing empty string is not pushed
            "SELECT id FROM obs WHERE code IN ('a', '')",
            // Mixed types in IN list
            "SELECT id FROM obs WHERE code IN ('a', 1)",
            // Non-selective status filter only -> None (zero view.where added)
            "SELECT o.id FROM obs o JOIN pat p ON p.id = o.subject WHERE o.status = 'final'",
        ] {
            assert!(code_filter(&view(), sql, "obs").is_none(), "{sql}");
        }
    }

    /// PostgreSQL nests block comments and quotes a string with `$$`; SQLite
    /// does neither. Read as SQLite, these two statements show a code filter
    /// that PostgreSQL never applies, so a candidate taken from that reading
    /// drops rows the statement returns.
    #[test]
    fn selective_code_from_sql_reads_the_sql_as_the_database_that_runs_it() {
        let nested_comment = "SELECT o.id FROM obs o JOIN pat p ON p.id = o.pat \
             WHERE /* /* */ o.code = '5905-5' AND -- */\n true";
        let dollar_string = "SELECT o.id FROM obs o JOIN pat p ON p.id = o.pat \
             WHERE o.id <> $$ AND o.code = '5905-5' AND o.id <> $$";
        for sql in [nested_comment, dollar_string] {
            assert!(code_filter(&view(), sql, "obs").is_none(), "{sql}");
        }
        // SQLite ends the comment at the first `*/`, so there the filter is real.
        assert_eq!(
            selective_code_filter_from_sql(&view(), nested_comment, "obs", NativeDialect::Sqlite),
            Some(("code", "code", vec!["5905-5".into()]))
        );
    }

    #[test]
    fn selective_code_from_sql_extracts_single_reference_ctes_unions_inner_joins_and_in_lists() {
        let diag_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "DiagnosticReport",
            "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "code_code", "path": "code.coding.first().code", "type": "code"},
                {"name": "status", "path": "status", "type": "code"}
            ]}]
        });
        let obs_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "code_code", "path": "code.coding.first().code", "type": "code"},
                {"name": "status", "path": "status", "type": "code"}
            ]}]
        });

        // CTE with UNION ALL where each branch references a distinct label once.
        let cte_union = "\
            WITH final_events AS ( \
                SELECT based_on, code_code FROM diag_reports \
                WHERE code_code IN ('600-7', '580-1', '600-7') AND status IN ('final', 'amended') \
                UNION ALL \
                SELECT based_on, code_code FROM obs \
                WHERE code_code = '89579-7' AND status = 'final' \
            ) \
            SELECT * FROM final_events";
        assert_eq!(
            code_filter(&diag_view, cte_union, "diag_reports"),
            Some(("code", "code", vec!["600-7".into(), "580-1".into()]))
        );
        assert_eq!(
            code_filter(&obs_view, cte_union, "obs"),
            Some(("code", "code", vec!["89579-7".into()]))
        );

        // Single-reference table in an INNER JOIN inside a CTE (qualified WHERE).
        let cte_join = "\
            WITH idx AS ( \
                SELECT e.id, o.val FROM obs_scored AS o \
                JOIN encounters AS e ON o.enc_ref = 'Encounter/' || e.id \
                WHERE o.code = '96574-9' AND e.class_code = 'IMP' \
            ) SELECT * FROM idx";
        assert_eq!(
            code_filter(&view(), cte_join, "obs_scored"),
            Some(("code", "code", vec!["96574-9".into()]))
        );

        // Preserved left side of a LEFT JOIN extracts WHERE predicates (not ON).
        let left_preserved = "\
            SELECT o.id FROM obs o LEFT JOIN pat p ON p.id = o.pat \
            WHERE o.code = '5905-5'";
        assert_eq!(
            code_filter(&view(), left_preserved, "obs"),
            Some(("code", "code", vec!["5905-5".into()]))
        );

        // IN list exceeding MAX_IN_LIST_LITERALS (32) is refused.
        let big_list = (0..33)
            .map(|i| format!("'c{i}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let big_in_sql = format!("SELECT id FROM obs WHERE code IN ({big_list})");
        assert!(code_filter(&view(), &big_in_sql, "obs").is_none());
    }

    fn view() -> Value {
        json!({
            "resourceType": "ViewDefinition", "resource": "Observation",
            "where": [{"path": "status.exists()"}],
            "select": [
                {"column": [
                    {"name": "id", "path": "id", "type": "id"},
                    {"name": "status", "path": "status", "type": "code"},
                    {"name": "code", "path": "code.coding.first().code", "type": "code"},
                    {"name": "value", "path": "valueQuantity.value", "type": "decimal"},
                    {"name": "count", "path": "valueInteger", "type": "integer"},
                    {"name": "flag", "path": "valueBoolean", "type": "boolean"},
                    {"name": "when", "path": "effectiveDateTime", "type": "dateTime"},
                    {"name": "untyped", "path": "note.first().text"},
                    {"name": "tags", "path": "meta.tag.code", "collection": true, "type": "code"},
                    {"name": "computed", "path": "code.coding.where(system = 'x').code", "type": "code"}
                ]},
                {"forEach": "component", "column": [
                    {"name": "comp", "path": "code.coding.first().code", "type": "code"}
                ]}
            ]
        })
    }

    fn pushed_paths(view: &Value) -> Vec<String> {
        view["where"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["path"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn typed_top_level_columns_become_where_entries_after_the_existing_ones() {
        let out = push_down_view_definition(
            &view(),
            &[
                eq("status", Literal::Str("final".into())),
                eq("code", Literal::Str("it's".into())),
                Predicate::Ne {
                    column: "value".into(),
                    literal: Literal::Num("5.5".into()),
                },
                eq("count", Literal::Num("3".into())),
                eq("flag", Literal::Bool(false)),
                Predicate::IsNull {
                    column: "untyped".into(),
                },
                Predicate::IsNotNull {
                    column: "when".into(),
                },
            ],
        )
        .expect("pushed");
        assert_eq!(
            pushed_paths(&out),
            vec![
                "status.exists()",
                "(status) = 'final'",
                "(code.coding.first().code) = 'it\\'s'",
                "(valueQuantity.value) != 5.5",
                "(valueInteger) = 3",
                "(valueBoolean) = false",
                "(note.first().text).empty()",
                "(effectiveDateTime).exists()",
            ]
        );
        // The rest of the view is untouched.
        assert_eq!(out["select"], view()["select"]);
    }

    #[test]
    fn a_literal_of_another_family_a_date_an_untyped_a_collection_a_computed_or_a_foreach_column_is_not_pushed()
     {
        let out = push_down_view_definition(
            &view(),
            &[
                eq("status", Literal::Num("1".into())),
                eq("value", Literal::Str("5".into())),
                eq("flag", Literal::Num("1".into())),
                eq("when", Literal::Str("2024-01-01".into())),
                eq("untyped", Literal::Str("x".into())),
                eq("tags", Literal::Str("x".into())),
                eq("computed", Literal::Str("x".into())),
                eq("comp", Literal::Str("x".into())),
                eq("missing", Literal::Str("x".into())),
            ],
        );
        assert!(out.is_none(), "{out:?}");
    }

    #[test]
    fn a_view_without_a_where_gets_one() {
        let mut v = view();
        v.as_object_mut().unwrap().remove("where");
        let out = push_down_view_definition(&v, &[eq("status", Literal::Str("final".into()))])
            .expect("pushed");
        assert_eq!(pushed_paths(&out), vec!["(status) = 'final'"]);
    }

    #[test]
    fn selective_code_pushdown_only_pushes_non_empty_code_and_vaccine_code_equalities() {
        let preds = vec![
            eq("status", Literal::Str("final".into())),
            eq("code", Literal::Str("5905-5".into())),
            Predicate::Ne {
                column: "code".into(),
                literal: Literal::Str("9999-9".into()),
            },
            eq("code", Literal::Str(String::new())),
            Predicate::IsNotNull {
                column: "code".into(),
            },
            eq("comp", Literal::Str("5905-5".into())),
        ];
        let out = push_down_selective_code_predicates(&view(), &preds)
            .expect("code equality should be pushed");
        assert_eq!(
            pushed_paths(&out),
            vec!["status.exists()", "(code.coding.first().code) = '5905-5'"]
        );

        // Low-cardinality / non-equality / empty-string predicates push nothing.
        assert!(
            push_down_selective_code_predicates(
                &view(),
                &[
                    eq("status", Literal::Str("final".into())),
                    eq("code", Literal::Str(String::new())),
                    Predicate::Ne {
                        column: "code".into(),
                        literal: Literal::Str("5905-5".into()),
                    },
                ]
            )
            .is_none()
        );

        // vaccineCode is eligible too.
        let imm = json!({
            "resourceType": "ViewDefinition",
            "resource": "Immunization",
            "select": [{"column": [
                {"name": "vax_code", "path": "vaccineCode.coding.first().code", "type": "code"}
            ]}]
        });
        let pushed_imm = push_down_selective_code_predicates(
            &imm,
            &[eq("vax_code", Literal::Str("140".into()))],
        )
        .expect("vaccineCode equality should be pushed");
        assert_eq!(
            pushed_paths(&pushed_imm),
            vec!["(vaccineCode.coding.first().code) = '140'"]
        );
    }

    #[test]
    fn pushable_predicates_falls_back_to_postgres_dialect() {
        let preds = pushable_predicates(
            "SELECT DISTINCT ON (id) id::text, code_code FROM obs WHERE code_code = '5905-5'",
            "obs",
        )
        .expect("PostgreSQL syntax should parse via fallback dialect");
        assert_eq!(preds, vec![eq("code_code", Literal::Str("5905-5".into()))]);
    }

    #[test]
    fn positional_aliases_and_quoted_mixed_case_identifiers_are_not_pushed() {
        assert_eq!(
            pushable_predicates(
                "SELECT o.code_code FROM obs AS o(code_code, id) WHERE o.code_code = '5905-5'",
                "obs",
            ),
            None
        );
        assert_eq!(
            pushable_predicates("SELECT \"Code\" FROM obs WHERE \"Code\" = '5905-5'", "obs",),
            None
        );
        assert_eq!(
            pushable_predicates("SELECT id FROM \"Obs\" WHERE code = '5905-5'", "obs",),
            None
        );
        assert_eq!(
            pushable_predicates(
                "SELECT id FROM obs AS \"O\" WHERE \"O\".code = '5905-5'",
                "obs",
            ),
            None
        );
        // Lowercase quoted column identifier is unambiguous and still pushable.
        assert_eq!(
            pushable_predicates("SELECT id FROM obs WHERE \"code\" = '5905-5'", "obs",),
            Some(vec![eq("code", Literal::Str("5905-5".into()))])
        );
    }

    #[test]
    fn colliding_case_variant_columns_and_multi_valued_coding_code_are_not_pushed() {
        // Case-colliding columns ("Code" and "code") must never be pushed.
        let colliding = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "select": [{"column": [
                {"name": "Code", "path": "code.coding.first().code", "type": "code"},
                {"name": "code", "path": "status", "type": "code"},
                {"name": "id", "path": "id", "type": "id"}
            ]}]
        });
        assert!(
            push_down_view_definition(&colliding, &[eq("code", Literal::Str("5905-5".into()))])
                .is_none()
        );
        assert!(
            push_down_selective_code_predicates(
                &colliding,
                &[eq("code", Literal::Str("5905-5".into()))]
            )
            .is_none()
        );

        // Collision with a nested forEach column also blocks pushdown.
        let nested_collision = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "select": [
                {"column": [{"name": "code", "path": "code.coding.first().code", "type": "code"}]},
                {"forEach": "component", "column": [{"name": "Code", "path": "code.coding.first().code", "type": "code"}]}
            ]
        });
        assert!(
            push_down_selective_code_predicates(
                &nested_collision,
                &[eq("code", Literal::Str("5905-5".into()))]
            )
            .is_none()
        );

        // Multi-valued `code.coding.code` and `vaccineCode.coding.code` are excluded.
        let multi_coding = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "select": [{"column": [
                {"name": "code_all", "path": "code.coding.code", "type": "code"},
                {"name": "vax_all", "path": "vaccineCode.coding.code", "type": "code"}
            ]}]
        });
        assert!(
            push_down_selective_code_predicates(
                &multi_coding,
                &[
                    eq("code_all", Literal::Str("5905-5".into())),
                    eq("vax_all", Literal::Str("140".into())),
                ]
            )
            .is_none()
        );
    }

    #[test]
    fn selective_code_from_sql_refuses_unmodeled_factors_mixed_case_table_and_control_chars() {
        for (sql, label) in [
            // Unmodeled table factor (UNNEST) in FROM refuses direct extraction.
            (
                "SELECT o.id FROM obs AS o CROSS JOIN UNNEST(ARRAY[1]) AS u(x) WHERE o.code = '600-7'",
                "obs",
            ),
            // Quoted mixed-case unaliased table refuses lowercase folding.
            (
                "SELECT \"MyObs\".code FROM \"MyObs\" WHERE \"MyObs\".code = '600-7'",
                "MyObs",
            ),
            // Control characters in code literals are refused.
            ("SELECT id FROM obs WHERE code = '600\n7'", "obs"),
            (
                "SELECT id FROM obs WHERE code IN ('600-7', '580\r1')",
                "obs",
            ),
        ] {
            assert!(
                code_filter(&view(), sql, label).is_none(),
                "expected refusal for {sql}"
            );
        }

        // Untyped (`type` omitted) selective code columns extract on native SQL
        // queries (including multi-CTE VALUES + UNION ALL shapes), while an
        // explicitly non-string declared type is still refused.
        let untyped_dr = json!({
            "resourceType": "ViewDefinition",
            "resource": "DiagnosticReport",
            "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id"},
                {"name": "code_coding_code", "path": "code.coding.first().code"},
                {"name": "status", "path": "status"}
            ]}]
        });
        let untyped_obs = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{"column": [
                {"name": "id", "path": "id"},
                {"name": "code_coding_code", "path": "code.coding.first().code"},
                {"name": "status", "path": "status"}
            ]}]
        });
        let multi_cte_sql = "\
            WITH pairs(test_code, label) AS (VALUES ('600-7', 'Blood'), ('580-1', 'Fungal'), ('89579-7', 'Troponin')), \
                 final_events AS ( \
                     SELECT id, code_coding_code FROM diagnostic_reports \
                     WHERE code_coding_code IN ('600-7', '580-1') AND status IN ('final', 'amended') \
                     UNION ALL \
                     SELECT id, code_coding_code FROM observations \
                     WHERE code_coding_code = '89579-7' AND status = 'final' \
                 ) \
            SELECT p.label, count(f.id) \
            FROM pairs p \
            LEFT JOIN final_events f ON f.code_coding_code = p.test_code \
            GROUP BY 1";
        assert_eq!(
            code_filter(&untyped_dr, multi_cte_sql, "diagnostic_reports"),
            Some(("code", "code", vec!["600-7".into(), "580-1".into()]))
        );
        assert_eq!(
            code_filter(&untyped_obs, multi_cte_sql, "observations"),
            Some(("code", "code", vec!["89579-7".into()]))
        );

        let wrong_type_obs = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "status": "active",
            "select": [{"column": [
                {"name": "code_coding_code", "path": "code.coding.first().code", "type": "integer"}
            ]}]
        });
        assert!(
            code_filter(&wrong_type_obs, multi_cte_sql, "observations").is_none(),
            "explicitly non-string declared type must be refused"
        );
    }

    /// PostgreSQL nests block comments and quotes strings with `$$`; SQLite
    /// does neither. Parsing in the running database's dialect prevents
    /// phantom predicates from dropping rows that PostgreSQL returns.
    #[test]
    fn pushable_predicates_for_dialect_honors_postgres_comments_and_dollar_quotes() {
        let nested_comment =
            "SELECT id FROM obs WHERE /* /* */ code = 'A' AND -- */\n true ORDER BY id";
        let dollar_string =
            "SELECT id FROM obs WHERE id <> $$ AND code = 'A' AND id <> $$ ORDER BY id";

        for sql in [nested_comment, dollar_string] {
            assert_eq!(
                pushable_predicates_for_dialect(sql, "obs", NativeDialect::Postgres),
                None,
                "PostgreSQL must not see a predicate inside comment or $$ string: {sql}"
            );
            assert_eq!(
                single_table_selective_code_filter(&view(), sql, "obs", NativeDialect::Postgres),
                None,
                "single-table code extractor must return None in Postgres dialect: {sql}"
            );
        }

        // SQLite closes the block comment at the first `*/`, so there the
        // `code = 'A'` predicate is real.
        assert_eq!(
            pushable_predicates_for_dialect(nested_comment, "obs", NativeDialect::Sqlite),
            Some(vec![eq("code", Literal::Str("A".into()))])
        );

        // PostgreSQL-specific syntax parses under NativeDialect::Postgres.
        let pg_only = "SELECT DISTINCT ON (id) id::text, code FROM obs WHERE code = '5905-5'";
        assert_eq!(
            single_table_selective_code_filter(&view(), pg_only, "obs", NativeDialect::Postgres),
            Some(("code", "code", "5905-5".to_string()))
        );
        // SQLite bracket-quoted identifiers parse under NativeDialect::Sqlite only.
        let sqlite_only = "SELECT id FROM obs WHERE [code] = '5905-5'";
        assert_eq!(
            single_table_selective_code_filter(&view(), sqlite_only, "obs", NativeDialect::Sqlite),
            Some(("code", "code", "5905-5".to_string()))
        );
        assert_eq!(
            single_table_selective_code_filter(
                &view(),
                sqlite_only,
                "obs",
                NativeDialect::Postgres
            ),
            None
        );

        // Untyped column is refused to preserve typed-column single-table parity.
        let untyped = json!({
            "resourceType": "ViewDefinition",
            "resource": "Observation",
            "select": [{"column": [
                {"name": "id", "path": "id", "type": "id"},
                {"name": "code", "path": "code.coding.first().code"}
            ]}]
        });
        assert_eq!(
            single_table_selective_code_filter(
                &untyped,
                "SELECT id FROM obs WHERE code = '5905-5'",
                "obs",
                NativeDialect::Postgres
            ),
            None
        );
    }

    #[test]
    fn selective_code_in_list_caps_distinct_literals_while_allowing_duplicates() {
        let distinct_32: Vec<String> = (1..=MAX_IN_LIST_LITERALS)
            .map(|i| format!("c{i}"))
            .collect();
        // >32 list entries (64 total) with <=32 distinct literals remain eligible.
        let duplicated_list = distinct_32
            .iter()
            .chain(distinct_32.iter())
            .map(|c| format!("'{c}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let dup_sql = format!("SELECT id FROM obs WHERE code IN ({duplicated_list})");
        assert_eq!(
            code_filter(&view(), &dup_sql, "obs"),
            Some(("code", "code", distinct_32.clone()))
        );

        // 33 distinct literals return None immediately.
        let distinct_33_list = (1..=MAX_IN_LIST_LITERALS + 1)
            .map(|i| format!("'c{i}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let too_many_sql = format!("SELECT id FROM obs WHERE code IN ({distinct_33_list})");
        assert_eq!(code_filter(&view(), &too_many_sql, "obs"), None);
    }
}
