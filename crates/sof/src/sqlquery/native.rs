//! Preparing a SQL Query's own SQL to run inside the primary database.
//!
//! A storage backend that speaks SQL (SQLite, PostgreSQL) runs a SQL Query or
//! SQL View Library as **one statement in that database**: every `depends-on`
//! ViewDefinition becomes a common table expression holding the view's
//! compiled SQL, and the Library's SQL reads those expressions by label
//! (#2902). Nothing is copied out of the database first.
//!
//! That puts caller-written SQL in the same statement as the tables that hold
//! every tenant's resources, so this module is the boundary that keeps it
//! from reaching them. [`prepare_native_sql_with_options`] (and its
//! no-options form [`prepare_native_sql`]) parses the SQL and accepts it only
//! when all of the following hold:
//!
//! - it is exactly one statement and every statement nested in it is a query;
//! - every relation it reads is a single-part name that is either a label the
//!   caller lets it read or a CTE the SQL defines itself, and no CTE is read
//!   from a place where the database would resolve the name to a stored table
//!   instead;
//! - it has no `SELECT ... INTO`, no `TABLE name`, no locking clause, and no
//!   `FROM` item other than a table, a subquery, a join, `UNNEST` or an
//!   allow-listed table function;
//! - every function it calls is on the allow-list of its database and is not
//!   schema-qualified (PostgreSQL has functions that read files, run SQL held
//!   in a string, change session settings or take locks; SQLite has functions
//!   that load code, name the build or report on the connection), and it uses
//!   no custom `OPERATOR(...)`;
//! - every placeholder is a `:name` the caller declared.
//!
//! The statement that is executed is the **re-serialized syntax tree**, not
//! the text that was received. Whatever the database parses is therefore
//! something this module's parser understood and checked; text the two would
//! read differently cannot carry a relation past the checks.
//!
//! The backends add their own layer below this one: a read-only transaction
//! and statement timeout on PostgreSQL, a read-only authorizer on SQLite.

use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;

use sqlparser::ast::{
    BinaryOperator, Expr, Ident, ObjectName, Query, SetExpr, Statement, TableFactor, Value, Visit,
    VisitMut, Visitor, VisitorMut, visit_relations,
};
use sqlparser::dialect::{Dialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::parser::Parser;

use super::{BoundParam, SqlQueryError, TableSchema};

/// Prefix of the relation names the server defines around a Library's SQL.
/// A Library may not define a CTE under it.
pub const RESERVED_RELATION_PREFIX: &str = "__sof_";

/// A SQL database a Library's SQL can run in directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeDialect {
    /// SQLite.
    Sqlite,
    /// PostgreSQL.
    Postgres,
}

impl NativeDialect {
    /// The `dialect` codes of an `application/sql;dialect=...` attachment
    /// written for this database, most specific first. The first is the one
    /// named in messages.
    pub fn library_dialects(self) -> &'static [&'static str] {
        match self {
            NativeDialect::Sqlite => &["sqlite"],
            NativeDialect::Postgres => &["postgresql", "postgres"],
        }
    }

    /// Display name of the database.
    pub fn display_name(self) -> &'static str {
        match self {
            NativeDialect::Sqlite => "SQLite",
            NativeDialect::Postgres => "PostgreSQL",
        }
    }

    pub(crate) fn parser_dialect(self) -> Box<dyn Dialect> {
        match self {
            NativeDialect::Sqlite => Box::new(SQLiteDialect {}),
            NativeDialect::Postgres => Box::new(PostgreSqlDialect {}),
        }
    }

    /// The name a relation or CTE is looked up under: SQLite compares
    /// identifiers without case; PostgreSQL folds an unquoted identifier to
    /// lower case and keeps a quoted one as written.
    pub fn relation_key(self, ident: &Ident) -> String {
        match self {
            NativeDialect::Sqlite => ident.value.to_lowercase(),
            NativeDialect::Postgres if ident.quote_style.is_none() => ident.value.to_lowercase(),
            NativeDialect::Postgres => ident.value.clone(),
        }
    }

    /// The text that stands for bound slot `slot` of a parameter declared
    /// with FHIR type `fhir_type`.
    ///
    /// PostgreSQL infers a parameter's type from where it is used, and the
    /// driver then refuses a value of another type. Every parameter is
    /// therefore sent as text and cast, in the SQL, to the type its
    /// declaration names.
    fn placeholder(self, slot: usize, fhir_type: &str) -> String {
        match self {
            NativeDialect::Sqlite => format!("?{slot}"),
            NativeDialect::Postgres => match fhir_type {
                "boolean" => format!("CAST(CAST(${slot} AS text) AS boolean)"),
                "integer" | "positiveInt" | "unsignedInt" | "integer64" => {
                    format!("CAST(CAST(${slot} AS text) AS bigint)")
                }
                "decimal" => format!("CAST(CAST(${slot} AS text) AS numeric)"),
                _ => format!("CAST(${slot} AS text)"),
            },
        }
    }
}

/// A Library's SQL, checked and re-serialized for one database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeSql {
    /// Whether the SQL's own top-level `WITH` is `WITH RECURSIVE`.
    pub recursive: bool,
    /// The SQL's own top-level CTEs, each as `name AS (...)`, in order.
    pub ctes: Vec<String>,
    /// The lookup keys ([`NativeDialect::relation_key`]) of [`Self::ctes`].
    pub cte_names: Vec<String>,
    /// The query without its top-level `WITH` clause.
    pub body: String,
    /// The whole statement, `WITH` clause included.
    pub statement: String,
    /// Indexes into the caller's bindings, in slot order: slot
    /// `first_slot + i` is bound to `bindings[parameters[i]]`.
    pub parameters: Vec<usize>,
    /// Whether the query contains any join (`JOIN`, comma-separated `FROM`,
    /// nested join) or subquery existence/membership predicate (`EXISTS`,
    /// `IN (SELECT ...)`, `ANY`/`SOME`/`ALL (SELECT ...)`) anywhere in its
    /// CTEs, body, or subqueries.
    pub has_join: bool,
    /// Whether [`super::decorrelate::decorrelate_select_subqueries`] rewrote at
    /// least one correlated subquery in this statement.
    pub decorrelated: bool,
}

fn rejected(message: impl Into<String>) -> SqlQueryError {
    SqlQueryError::Unsupported(message.into())
}

/// Options of [`prepare_native_sql_with_options`]: PostgreSQL planner-hint
/// rewrites, and the declared labels that make a refusal more precise. None of
/// them changes which SQL is accepted.
#[derive(Debug, Clone, Copy, Default)]
pub struct NativeSqlOptions<'a> {
    /// When `true` on PostgreSQL, mark non-recursive top-level CTEs that
    /// contain a `JOIN` and project an expensive expression (e.g. `regexp_*`)
    /// evaluated 2+ times downstream as `AS MATERIALIZED`, provided no
    /// downstream consumer has a filter, join, or ungrouped `LIMIT` that would
    /// lose pushdown or early-stop behavior.
    ///
    /// Callers must leave this `false` for peek, sliced, and `$sql-export` runs.
    pub materialize_expensive_join_ctes: bool,
    /// When `true` on PostgreSQL, decorrelate strictly-gated correlated `EXISTS`
    /// and scalar aggregate subqueries inside `SELECT` projection lists into
    /// hash-joinable CTEs. Opt-in: `false` (the default) skips the pass, so the
    /// statement is the caller's SQL re-serialized as before.
    ///
    /// Callers must leave this `false` for peek, sliced, and `$sql-export` runs.
    pub decorrelate_select_subqueries: bool,
    /// When `Some` on PostgreSQL, maps leaf ViewDefinition relation lookup keys
    /// to their declared [`TableSchema`]s so strictly-gated grouped `COUNT(*)`
    /// inner equi-joins can apply double eager aggregation (and decorrelation
    /// can safely expand wildcards over leaf ViewDefinitions).
    ///
    /// Callers must leave this `None` for peek, sliced, and `$sql-export` runs.
    pub eager_agg_schemas: Option<&'a HashMap<String, TableSchema>>,
    /// Lookup keys ([`NativeDialect::relation_key`]) of every label declared in
    /// the request's dependency graph, for the SQL of a dependency SQL View,
    /// which may read only some of them (the `relations` argument). Naming one
    /// of the others is refused with a message that says this SQL View cannot
    /// read it, instead of calling it undeclared. Only the message depends on
    /// this: a label is readable only when it is in `relations`.
    ///
    /// `None` for a subject's SQL, which may read every label.
    pub declared_labels: Option<&'a HashSet<String>>,
}

/// The refusal of `name`, a label declared in the request's dependency graph
/// that the SQL View naming it cannot read.
fn unreadable_label_message(name: &ObjectName) -> String {
    format!(
        "table '{name}' is a label declared in this request's dependency graph, but this SQL \
         View cannot read it: it is the SQL View's own label, or the label of an artifact that \
         is not one of its dependencies; to read another artifact, list it in this SQL View's \
         own relatedArtifact (depends-on)"
    )
}

/// The refusal of a SQL View whose `sql` reads `label`, a declared label it
/// cannot read, for the embedded SQLite engine, which runs the SQL without
/// [`prepare_native_sql_with_options`] and only finds the table missing. Names
/// are compared as SQLite does: quoted or not, folding only ASCII letters.
///
/// `None` when no `FROM` item of `sql` is `label` by unqualified name, or when
/// it is a CTE there: the name is then missing for another reason, such as a
/// qualifier that names nothing (`SELECT label.* FROM other`).
pub fn unreadable_label_refusal(sql: &str, label: &str) -> Option<SqlQueryError> {
    struct Finder<'a> {
        label: &'a str,
        /// For each enclosing query, whether it defines a CTE named `label`.
        shadowed: Vec<bool>,
        /// Set between a table function's `FROM` item and its name, which the
        /// visitor reports as a relation right after.
        table_function: bool,
    }

    impl Finder<'_> {
        fn is_label(&self, ident: &Ident) -> bool {
            ident.value.eq_ignore_ascii_case(self.label)
        }
    }

    impl Visitor for Finder<'_> {
        type Break = SqlQueryError;

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
            let ctes = query.with.iter().flat_map(|with| &with.cte_tables);
            let shadowed = ctes.into_iter().any(|cte| self.is_label(&cte.alias.name));
            self.shadowed.push(shadowed);
            ControlFlow::Continue(())
        }

        fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<Self::Break> {
            self.shadowed.pop();
            ControlFlow::Continue(())
        }

        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Self::Break> {
            self.table_function = matches!(factor, TableFactor::Table { args: Some(_), .. });
            ControlFlow::Continue(())
        }

        fn pre_visit_relation(&mut self, name: &ObjectName) -> ControlFlow<Self::Break> {
            if std::mem::take(&mut self.table_function) || self.shadowed.contains(&true) {
                return ControlFlow::Continue(());
            }
            match name.0.as_slice() {
                [ident] if self.is_label(ident) => {
                    ControlFlow::Break(rejected(unreadable_label_message(name)))
                }
                _ => ControlFlow::Continue(()),
            }
        }
    }

    let statements = Parser::parse_sql(&SQLiteDialect {}, sql).ok()?;
    let mut finder = Finder {
        label,
        shadowed: Vec::new(),
        table_function: false,
    };
    match statements.visit(&mut finder) {
        ControlFlow::Break(refusal) => Some(refusal),
        ControlFlow::Continue(()) => None,
    }
}

/// Returns `true` only when `sql` is a single plain `SELECT` over one unjoined
/// table (no `WITH` CTEs, no `JOIN`s, no set operations, and no subqueries
/// referencing any other or repeated table).
///
/// Used by the PostgreSQL native composer to decide whether a single
/// zero-`r.data` view can safely omit its `generate_series(1, 1)` barrier
/// without risking self-join / CTE-join cardinality distortion.
pub fn is_single_unjoined_table_query(sql: &str) -> bool {
    let Ok(stmts) = Parser::parse_sql(&PostgreSqlDialect {}, sql) else {
        return false;
    };
    let [Statement::Query(query)] = stmts.as_slice() else {
        return false;
    };
    if query.with.is_some() {
        return false;
    }
    let SetExpr::Select(select) = query.body.as_ref() else {
        return false;
    };
    if select.from.len() != 1
        || !select.from[0].joins.is_empty()
        || !matches!(select.from[0].relation, TableFactor::Table { .. })
    {
        return false;
    }
    let mut relation_refs = 0usize;
    let _ = visit_relations(query, |_| {
        relation_refs += 1;
        ControlFlow::<()>::Continue(())
    });
    relation_refs == 1
}

/// Checks `sql` (see the module documentation) and re-serializes it for
/// `dialect`.
///
/// `relations` are the lookup keys of the relations the caller defines for
/// this SQL (its labels). `bindings` are the declared parameters; each
/// distinct `:name` the SQL uses is assigned one slot, numbered from
/// `first_slot`.
pub fn prepare_native_sql(
    sql: &str,
    dialect: NativeDialect,
    relations: &HashSet<String>,
    bindings: &[BoundParam],
    first_slot: usize,
) -> Result<NativeSql, SqlQueryError> {
    prepare_native_sql_with_options(
        sql,
        dialect,
        relations,
        bindings,
        first_slot,
        NativeSqlOptions::default(),
    )
}

/// Like [`prepare_native_sql`], with [`NativeSqlOptions`].
pub fn prepare_native_sql_with_options(
    sql: &str,
    dialect: NativeDialect,
    relations: &HashSet<String>,
    bindings: &[BoundParam],
    first_slot: usize,
    options: NativeSqlOptions<'_>,
) -> Result<NativeSql, SqlQueryError> {
    let mut statements = Parser::parse_sql(dialect.parser_dialect().as_ref(), sql)
        .map_err(|e| rejected(format!("SQL parse error: {e}")))?;
    if statements.len() != 1 {
        return Err(rejected(format!(
            "exactly one SQL statement is required, got {}",
            statements.len()
        )));
    }
    let Statement::Query(mut query) = statements.remove(0) else {
        return Err(SqlQueryError::NotSelect(
            "only SELECT queries are allowed".to_string(),
        ));
    };

    let mut checker = Checker {
        dialect,
        relations,
        declared: options.declared_labels,
        frames: Vec::new(),
        table_function: false,
    };
    if let ControlFlow::Break(error) = Visit::visit(&query, &mut checker) {
        return Err(error);
    }

    let mut binder = Binder {
        dialect,
        bindings,
        first_slot,
        parameters: Vec::new(),
    };
    if let ControlFlow::Break(error) = VisitMut::visit(&mut query, &mut binder) {
        return Err(error);
    }

    let mut decorrelated = false;
    if dialect == NativeDialect::Postgres {
        if options.decorrelate_select_subqueries {
            decorrelated = super::decorrelate::decorrelate_select_subqueries(
                &mut query,
                options.eager_agg_schemas,
            );
        }
        if options.materialize_expensive_join_ctes {
            super::cte_materialize::materialize_expensive_join_ctes(&mut query);
        }
        if let Some(schemas) = options.eager_agg_schemas {
            super::eager_agg::rewrite_double_eager_agg(&mut query, schemas);
        }
    }

    let has_join = query_has_join(&query);
    let statement = query.to_string();
    let with = query.with.take();
    let body = query.to_string();
    let (recursive, ctes, cte_names) = match with {
        Some(with) => (
            with.recursive,
            with.cte_tables.iter().map(ToString::to_string).collect(),
            with.cte_tables
                .iter()
                .map(|cte| dialect.relation_key(&cte.alias.name))
                .collect(),
        ),
        None => (false, Vec::new(), Vec::new()),
    };
    Ok(NativeSql {
        recursive,
        ctes,
        cte_names,
        body,
        statement,
        parameters: binder.parameters,
        has_join,
        decorrelated,
    })
}

/// Returns `true` when `expr` contains any `SELECT` with multiple `FROM` items
/// (comma join) or a non-empty `JOIN` list anywhere across set-operation
/// branches.
fn set_expr_has_from_join(expr: &SetExpr) -> bool {
    match expr {
        SetExpr::Select(select) => {
            select.from.len() > 1 || select.from.iter().any(|twj| !twj.joins.is_empty())
        }
        SetExpr::SetOperation { left, right, .. } => {
            set_expr_has_from_join(left) || set_expr_has_from_join(right)
        }
        SetExpr::Query(query) => set_expr_has_from_join(&query.body),
        _ => false,
    }
}

/// Strips wrapping parentheses (`Expr::Nested`) to inspect the underlying
/// expression.
fn unwrap_nested_expr(mut expr: &Expr) -> &Expr {
    while let Expr::Nested(inner) = expr {
        expr = inner;
    }
    expr
}

/// Returns `true` when `query` contains any explicit or comma `JOIN`, nested
/// join, or subquery existence/membership predicate (`EXISTS`, `IN`,
/// `ANY`/`SOME`/`ALL`, `LIKE ANY` over a subquery) anywhere in its CTEs, body,
/// or subqueries.
///
/// Syntactic detection is intentionally simple and mildly over-inclusive (e.g.
/// `NOT IN (SELECT ...)` or `EXISTS` inside `CASE` that PostgreSQL plans as a
/// SubPlan rather than a semi-join): on PostgreSQL 18+, `enable_nestloop = off`
/// uses `disabled_nodes` without distorting costs, so benign false positives on
/// SubPlans carry no planner penalty.
fn query_has_join(query: &Query) -> bool {
    struct JoinVisitor;

    impl Visitor for JoinVisitor {
        type Break = ();

        fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
            if set_expr_has_from_join(&query.body) {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }

        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Self::Break> {
            if let TableFactor::NestedJoin {
                table_with_joins, ..
            } = factor
                && !table_with_joins.joins.is_empty()
            {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
            match expr {
                Expr::Exists { .. } | Expr::InSubquery { .. } => ControlFlow::Break(()),
                // `x IN ((SELECT ...))` parses as a single-element `InList`
                // wrapping a parenthesized `Subquery`, which PostgreSQL treats
                // identically to `x IN (SELECT ...)`.
                Expr::InList { list, .. }
                    if list.len() == 1
                        && matches!(unwrap_nested_expr(&list[0]), Expr::Subquery(_)) =>
                {
                    ControlFlow::Break(())
                }
                Expr::AnyOp { right, .. } | Expr::AllOp { right, .. }
                    if matches!(unwrap_nested_expr(right), Expr::Subquery(_)) =>
                {
                    ControlFlow::Break(())
                }
                Expr::Like {
                    any: true, pattern, ..
                }
                | Expr::ILike {
                    any: true, pattern, ..
                } if matches!(unwrap_nested_expr(pattern), Expr::Subquery(_)) => {
                    ControlFlow::Break(())
                }
                _ => ControlFlow::Continue(()),
            }
        }
    }

    Visit::visit(query, &mut JoinVisitor).is_break()
}

/// Read-only pass: every rule except placeholders.
struct Checker<'a> {
    dialect: NativeDialect,
    relations: &'a HashSet<String>,
    /// See [`NativeSqlOptions::declared_labels`].
    declared: Option<&'a HashSet<String>>,
    /// CTE names in scope, one frame per enclosing query.
    frames: Vec<Vec<String>>,
    /// Set between a table function's `FROM` item and its name, which the
    /// visitor reports as a relation right after.
    table_function: bool,
}

impl Checker<'_> {
    fn single_part<'n>(
        &self,
        name: &'n ObjectName,
        what: &str,
    ) -> Result<&'n Ident, SqlQueryError> {
        match name.0.as_slice() {
            [ident] => Ok(ident),
            _ => Err(rejected(format!(
                "{what} '{name}' is qualified; only the labels this Library declares in \
                 relatedArtifact (depends-on) and its own CTEs can be read, by unqualified name"
            ))),
        }
    }

    fn in_scope(&self, key: &str) -> bool {
        self.frames
            .iter()
            .any(|frame| frame.iter().any(|n| n == key))
    }

    fn check_relation(&self, name: &ObjectName) -> Result<(), SqlQueryError> {
        let ident = self.single_part(name, "table")?;
        let key = self.dialect.relation_key(ident);
        if self.relations.contains(&key) || self.in_scope(&key) {
            return Ok(());
        }
        if self.declared.is_some_and(|labels| labels.contains(&key)) {
            return Err(rejected(unreadable_label_message(name)));
        }
        Err(rejected(format!(
            "table '{name}' is not a label this Library declares in relatedArtifact \
             (depends-on), nor a CTE of this query"
        )))
    }

    fn check_function(&self, name: &ObjectName, table_valued: bool) -> Result<(), SqlQueryError> {
        let ident = self.single_part(name, "function")?;
        let lower = ident.value.to_lowercase();
        let allowed = match self.dialect {
            // SQLite compares a function name without case, quoted or not.
            // The authorizer applies the same list to the statement that runs.
            NativeDialect::Sqlite => {
                if table_valued {
                    SQLITE_TABLE_FUNCTIONS
                        .binary_search(&lower.as_str())
                        .is_ok()
                } else {
                    SQLITE_FUNCTIONS.binary_search(&lower.as_str()).is_ok()
                }
            }
            NativeDialect::Postgres => {
                // A quoted name is taken as written, so only an all-lower-case
                // one can name a function of the list.
                (ident.quote_style.is_none() || ident.value == lower)
                    && if table_valued {
                        POSTGRES_TABLE_FUNCTIONS
                            .binary_search(&lower.as_str())
                            .is_ok()
                    } else {
                        POSTGRES_FUNCTIONS.binary_search(&lower.as_str()).is_ok()
                    }
            }
        };
        if allowed {
            Ok(())
        } else {
            Err(rejected(format!(
                "function '{name}' is not available to SQL Queries on {}",
                self.dialect.display_name()
            )))
        }
    }

    /// The parts of a query body the visitor does not report on their own.
    fn check_body(&self, body: &SetExpr) -> Result<(), SqlQueryError> {
        match body {
            SetExpr::Select(select) => {
                if select.into.is_some() {
                    return Err(SqlQueryError::NotSelect(
                        "only SELECT queries are allowed; SELECT ... INTO is not permitted"
                            .to_string(),
                    ));
                }
                Ok(())
            }
            // A nested query is visited as a query of its own.
            SetExpr::Query(_) | SetExpr::Values(_) => Ok(()),
            SetExpr::SetOperation { left, right, .. } => {
                self.check_body(left)?;
                self.check_body(right)
            }
            SetExpr::Insert(_) | SetExpr::Update(_) => Err(SqlQueryError::NotSelect(
                "only SELECT queries are allowed; INSERT and UPDATE statements are not permitted"
                    .to_string(),
            )),
            SetExpr::Table(_) => Err(rejected(
                "the 'TABLE name' form is not supported; write SELECT * FROM name",
            )),
        }
    }

    /// Refuses a CTE read from where the database would not see it.
    ///
    /// In a `WITH` that is not `RECURSIVE`, PostgreSQL shows a CTE only to the
    /// CTEs after it. A CTE body that reads the name of itself or of a later
    /// sibling would read a stored table of that name instead, so that is
    /// refused unless the name is a label or an enclosing query's CTE, which
    /// is what the database resolves it to.
    fn check_cte_order(&self, query: &Query, names: &[String]) -> Result<(), SqlQueryError> {
        let Some(with) = &query.with else {
            return Ok(());
        };
        if with.recursive {
            return Ok(());
        }
        for (index, cte) in with.cte_tables.iter().enumerate() {
            let later = &names[index..];
            let early = visit_relations(&cte.query, |name: &ObjectName| {
                let [ident] = name.0.as_slice() else {
                    return ControlFlow::Continue(());
                };
                let key = self.dialect.relation_key(ident);
                if later.contains(&key) && !self.relations.contains(&key) && !self.in_scope(&key) {
                    ControlFlow::Break(key)
                } else {
                    ControlFlow::Continue(())
                }
            });
            if let ControlFlow::Break(name) = early {
                return Err(rejected(format!(
                    "CTE '{}' reads '{name}' before '{name}' is defined; reorder the CTEs, \
                     rename one, or use WITH RECURSIVE",
                    cte.alias.name
                )));
            }
        }
        Ok(())
    }
}

impl Visitor for Checker<'_> {
    type Break = SqlQueryError;

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
        let mut names = Vec::new();
        if let Some(with) = &query.with {
            for cte in &with.cte_tables {
                let key = self.dialect.relation_key(&cte.alias.name);
                if key.to_lowercase().starts_with(RESERVED_RELATION_PREFIX) {
                    return ControlFlow::Break(rejected(format!(
                        "CTE name '{}' is reserved: names starting with \
                         '{RESERVED_RELATION_PREFIX}' belong to the server",
                        cte.alias.name
                    )));
                }
                names.push(key);
            }
        }
        if let Err(error) = self.check_cte_order(query, &names) {
            return ControlFlow::Break(error);
        }
        if !query.locks.is_empty() {
            return ControlFlow::Break(SqlQueryError::NotSelect(
                "only SELECT queries are allowed; a locking clause (FOR UPDATE / FOR SHARE) is \
                 not permitted"
                    .to_string(),
            ));
        }
        if let Err(error) = self.check_body(&query.body) {
            return ControlFlow::Break(error);
        }
        self.frames.push(names);
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<Self::Break> {
        self.frames.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Self::Break> {
        let checked = match factor {
            TableFactor::Table {
                name,
                args: Some(_),
                ..
            } => {
                self.table_function = true;
                self.check_function(name, true)
            }
            // Checked as a relation, right after this.
            TableFactor::Table { args: None, .. } => Ok(()),
            TableFactor::Function { name, .. } => self.check_function(name, true),
            TableFactor::Derived { .. }
            | TableFactor::NestedJoin { .. }
            | TableFactor::UNNEST { .. } => Ok(()),
            other => Err(rejected(format!(
                "FROM item '{other}' is not supported in a SQL Query"
            ))),
        };
        match checked {
            Ok(()) => ControlFlow::Continue(()),
            Err(error) => ControlFlow::Break(error),
        }
    }

    fn pre_visit_relation(&mut self, relation: &ObjectName) -> ControlFlow<Self::Break> {
        if std::mem::take(&mut self.table_function) {
            return ControlFlow::Continue(());
        }
        match self.check_relation(relation) {
            Ok(()) => ControlFlow::Continue(()),
            Err(error) => ControlFlow::Break(error),
        }
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        let checked = match expr {
            Expr::Function(function) => self.check_function(&function.name, false),
            Expr::BinaryOp {
                op: BinaryOperator::PGCustomBinaryOperator(_),
                ..
            } => Err(rejected("the OPERATOR(...) syntax is not supported")),
            _ => Ok(()),
        };
        match checked {
            Ok(()) => ControlFlow::Continue(()),
            Err(error) => ControlFlow::Break(error),
        }
    }
}

/// Rewrites each `:name` placeholder to its bound slot and refuses any other
/// placeholder.
struct Binder<'a> {
    dialect: NativeDialect,
    bindings: &'a [BoundParam],
    first_slot: usize,
    parameters: Vec<usize>,
}

impl VisitorMut for Binder<'_> {
    type Break = SqlQueryError;

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Self::Break> {
        let Expr::Value(Value::Placeholder(text)) = expr else {
            return ControlFlow::Continue(());
        };
        let Some(name) = text.strip_prefix(':') else {
            return ControlFlow::Break(SqlQueryError::BindParameter(format!(
                "placeholder '{text}' is not supported; use :name with a parameter declared in \
                 Library.parameter"
            )));
        };
        let Some(index) = self.bindings.iter().position(|b| b.name == name) else {
            return ControlFlow::Break(SqlQueryError::BindParameter(format!(
                "placeholder ':{name}' is not declared in Library.parameter"
            )));
        };
        let position = match self.parameters.iter().position(|used| *used == index) {
            Some(position) => position,
            None => {
                self.parameters.push(index);
                self.parameters.len() - 1
            }
        };
        *text = self
            .dialect
            .placeholder(self.first_slot + position, &self.bindings[index].fhir_type);
        ControlFlow::Continue(())
    }
}

/// Functions a SQL Query may call on PostgreSQL. Sorted (binary search).
///
/// Everything here computes a value from its arguments (or is a pure
/// aggregate or window function). Left out on purpose: anything that reads
/// files or large objects, runs SQL held in a string (`query_to_xml`,
/// `dblink`), reads or changes settings (`set_config`, `current_setting`),
/// reports on the server or other sessions, takes locks, sleeps, or touches
/// sequences.
pub(crate) const POSTGRES_FUNCTIONS: &[&str] = &[
    "abs",
    "acos",
    "age",
    "any_value",
    "array_agg",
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
    "atan",
    "atan2",
    "avg",
    "bit_and",
    "bit_length",
    "bit_or",
    "bool_and",
    "bool_or",
    "btrim",
    "cardinality",
    "cbrt",
    "ceil",
    "ceiling",
    "char_length",
    "character_length",
    "chr",
    "clock_timestamp",
    "coalesce",
    "concat",
    "concat_ws",
    "corr",
    "cos",
    "cot",
    "count",
    "covar_pop",
    "covar_samp",
    "cume_dist",
    "current_date",
    "current_time",
    "current_timestamp",
    "date",
    "date_bin",
    "date_part",
    "date_trunc",
    "decode",
    "degrees",
    "dense_rank",
    "div",
    "encode",
    "every",
    "exp",
    "extract",
    "first_value",
    "floor",
    "format",
    "gcd",
    "greatest",
    "initcap",
    "isfinite",
    "json_agg",
    "json_array_elements",
    "json_array_elements_text",
    "json_array_length",
    "json_build_array",
    "json_build_object",
    "json_extract_path",
    "json_extract_path_text",
    "json_object_agg",
    "json_typeof",
    "jsonb_agg",
    "jsonb_array_elements",
    "jsonb_array_elements_text",
    "jsonb_array_length",
    "jsonb_build_array",
    "jsonb_build_object",
    "jsonb_extract_path",
    "jsonb_extract_path_text",
    "jsonb_object_agg",
    "jsonb_path_exists",
    "jsonb_path_query_array",
    "jsonb_path_query_first",
    "jsonb_typeof",
    "justify_days",
    "justify_hours",
    "justify_interval",
    "lag",
    "last_value",
    "lcm",
    "lead",
    "least",
    "left",
    "length",
    "ln",
    "localtime",
    "localtimestamp",
    "log",
    "log10",
    "lower",
    "lpad",
    "ltrim",
    "make_date",
    "make_interval",
    "make_time",
    "make_timestamp",
    "make_timestamptz",
    "max",
    "md5",
    "min",
    "mod",
    "mode",
    "now",
    "nth_value",
    "ntile",
    "nullif",
    "num_nonnulls",
    "num_nulls",
    "octet_length",
    "overlay",
    "percent_rank",
    "percentile_cont",
    "percentile_disc",
    "pi",
    "position",
    "power",
    "quote_ident",
    "quote_literal",
    "quote_nullable",
    "radians",
    "random",
    "rank",
    "regexp_count",
    "regexp_instr",
    "regexp_like",
    "regexp_match",
    "regexp_replace",
    "regexp_split_to_array",
    "regexp_substr",
    "regr_avgx",
    "regr_avgy",
    "regr_count",
    "regr_intercept",
    "regr_r2",
    "regr_slope",
    "regr_sxx",
    "regr_sxy",
    "regr_syy",
    "repeat",
    "replace",
    "reverse",
    "right",
    "round",
    "row_number",
    "row_to_json",
    "rpad",
    "rtrim",
    "sha224",
    "sha256",
    "sha384",
    "sha512",
    "sign",
    "sin",
    "split_part",
    "sqrt",
    "starts_with",
    "statement_timestamp",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "string_agg",
    "string_to_array",
    "strpos",
    "substr",
    "substring",
    "sum",
    "tan",
    "timezone",
    "to_char",
    "to_date",
    "to_hex",
    "to_json",
    "to_jsonb",
    "to_number",
    "to_timestamp",
    "transaction_timestamp",
    "translate",
    "trim",
    "trim_scale",
    "trunc",
    "unnest",
    "upper",
    "var_pop",
    "var_samp",
    "variance",
    "width_bucket",
];

/// Functions a SQL Query may use as a `FROM` item on PostgreSQL. Sorted.
const POSTGRES_TABLE_FUNCTIONS: &[&str] = &[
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

/// Functions a SQL Query may call on SQLite. Sorted (binary search).
///
/// These are the names SQLite reports to an authorizer, so the operators it
/// runs as functions are here under their function names: `LIKE`, `GLOB`,
/// `->`, `->>`, and `CURRENT_DATE` / `CURRENT_TIME` / `CURRENT_TIMESTAMP`.
///
/// Everything here computes a value from its arguments (or is a pure
/// aggregate or window function, or reads the clock or the random number
/// generator). Left out on purpose: `load_extension`; whatever names the
/// build (`sqlite_version`, `sqlite_source_id`, `sqlite_compileoption_*`);
/// whatever reports on the connection or the database file (`changes`,
/// `total_changes`, `last_insert_rowid`, `sqlite_offset`); `sqlite_log`,
/// which writes to the server's log; the helper functions of the full-text
/// and R-tree modules (`fts3_tokenizer`, `fts5`, `snippet`, `rtreecheck`,
/// ...); and every function the server registers for its own SQL.
const SQLITE_FUNCTIONS: &[&str] = &[
    "->",
    "->>",
    "abs",
    "acos",
    "acosh",
    "asin",
    "asinh",
    "atan",
    "atan2",
    "atanh",
    "avg",
    "ceil",
    "ceiling",
    "char",
    "coalesce",
    "concat",
    "concat_ws",
    "cos",
    "cosh",
    "count",
    "cume_dist",
    "current_date",
    "current_time",
    "current_timestamp",
    "date",
    "datetime",
    "degrees",
    "dense_rank",
    "exp",
    "first_value",
    "floor",
    "format",
    "glob",
    "group_concat",
    "hex",
    "if",
    "ifnull",
    "iif",
    "instr",
    "json",
    "json_array",
    "json_array_length",
    "json_error_position",
    "json_extract",
    "json_group_array",
    "json_group_object",
    "json_insert",
    "json_object",
    "json_patch",
    "json_pretty",
    "json_quote",
    "json_remove",
    "json_replace",
    "json_set",
    "json_type",
    "json_valid",
    "jsonb",
    "jsonb_array",
    "jsonb_extract",
    "jsonb_group_array",
    "jsonb_group_object",
    "jsonb_insert",
    "jsonb_object",
    "jsonb_patch",
    "jsonb_remove",
    "jsonb_replace",
    "jsonb_set",
    "julianday",
    "lag",
    "last_value",
    "lead",
    "length",
    "like",
    "likelihood",
    "likely",
    "ln",
    "log",
    "log10",
    "log2",
    "lower",
    "ltrim",
    "max",
    "min",
    "mod",
    "nth_value",
    "ntile",
    "nullif",
    "octet_length",
    "percent_rank",
    "pi",
    "pow",
    "power",
    "printf",
    "quote",
    "radians",
    "random",
    "randomblob",
    "rank",
    "replace",
    "round",
    "row_number",
    "rtrim",
    "sign",
    "sin",
    "sinh",
    "soundex",
    "sqrt",
    "strftime",
    "string_agg",
    "substr",
    "substring",
    "sum",
    "tan",
    "tanh",
    "time",
    "timediff",
    "total",
    "trim",
    "trunc",
    "typeof",
    "unhex",
    "unicode",
    "unistr",
    "unistr_quote",
    "unixepoch",
    "unlikely",
    "upper",
    "zeroblob",
];

/// Functions a SQL Query may use as a `FROM` item on SQLite. Sorted.
const SQLITE_TABLE_FUNCTIONS: &[&str] = &["json_each", "json_tree", "jsonb_each", "jsonb_tree"];

/// Whether a SQL Query may call the SQLite function `name`, which is compared
/// without case. This is the test a SQLite authorizer applies to every
/// function a statement calls, whatever syntax called it.
pub fn sqlite_function_allowed(name: &str) -> bool {
    SQLITE_FUNCTIONS
        .binary_search(&name.to_ascii_lowercase().as_str())
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::types::Value as SqlValue;

    fn labels(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    fn binding(name: &str, fhir_type: &str) -> BoundParam {
        BoundParam {
            name: name.to_string(),
            value: SqlValue::Null,
            fhir_type: fhir_type.to_string(),
        }
    }

    fn prepare(sql: &str, dialect: NativeDialect) -> Result<NativeSql, SqlQueryError> {
        prepare_native_sql(
            sql,
            dialect,
            &labels(&["obs", "fp"]),
            &[binding("min_height", "decimal"), binding("city", "string")],
            7,
        )
    }

    fn refused(sql: &str, dialect: NativeDialect) -> String {
        prepare(sql, dialect).expect_err(sql).to_string()
    }

    const BOTH: [NativeDialect; 2] = [NativeDialect::Sqlite, NativeDialect::Postgres];

    #[test]
    fn function_lists_are_sorted_for_binary_search() {
        for list in [
            POSTGRES_FUNCTIONS,
            POSTGRES_TABLE_FUNCTIONS,
            SQLITE_FUNCTIONS,
            SQLITE_TABLE_FUNCTIONS,
        ] {
            assert!(list.windows(2).all(|pair| pair[0] < pair[1]), "{list:?}");
        }
    }

    #[test]
    fn a_join_over_labels_is_accepted_and_its_parameters_take_slots() {
        let sql = "SELECT fp.id, MAX(obs.value) AS height FROM fp JOIN obs ON obs.patient_id = fp.id \
                   WHERE obs.value > :min_height AND fp.city = :city AND obs.value < :min_height * 2 \
                   GROUP BY fp.id";
        let sqlite = prepare(sql, NativeDialect::Sqlite).unwrap();
        assert_eq!(sqlite.parameters, vec![0, 1]);
        assert!(sqlite.body.contains("obs.value > ?7"), "{}", sqlite.body);
        assert!(sqlite.body.contains("fp.city = ?8"), "{}", sqlite.body);
        assert!(
            sqlite.body.contains("obs.value < ?7 * 2"),
            "{}",
            sqlite.body
        );
        assert!(sqlite.ctes.is_empty() && !sqlite.recursive);

        let pg = prepare(sql, NativeDialect::Postgres).unwrap();
        assert!(
            pg.body
                .contains("obs.value > CAST(CAST($7 AS text) AS numeric)"),
            "{}",
            pg.body
        );
        assert!(
            pg.body.contains("fp.city = CAST($8 AS text)"),
            "{}",
            pg.body
        );
    }

    #[test]
    fn the_querys_own_ctes_are_split_from_its_body() {
        for dialect in BOTH {
            let prepared = prepare(
                "WITH tall AS (SELECT * FROM obs WHERE value > 150), n AS (SELECT count(*) AS c FROM tall) \
                 SELECT c FROM n ORDER BY c",
                dialect,
            )
            .unwrap();
            assert_eq!(prepared.cte_names, vec!["tall", "n"]);
            assert_eq!(prepared.ctes.len(), 2);
            assert!(
                prepared.ctes[0].starts_with("tall AS ("),
                "{:?}",
                prepared.ctes
            );
            assert_eq!(prepared.body, "SELECT c FROM n ORDER BY c");
            assert!(prepared.statement.starts_with("WITH tall AS ("));
        }
    }

    #[test]
    fn a_table_that_is_not_a_label_is_refused_wherever_it_is_named() {
        for dialect in BOTH {
            for sql in [
                "SELECT * FROM resources",
                "SELECT * FROM obs JOIN resources r ON true",
                "SELECT * FROM obs WHERE EXISTS (SELECT 1 FROM resources)",
                "SELECT (SELECT max(id) FROM resources) FROM obs",
                "SELECT * FROM obs UNION ALL SELECT * FROM resources",
                "WITH x AS (SELECT * FROM resources) SELECT * FROM x",
                "SELECT * FROM (SELECT * FROM resources) t",
                "SELECT * FROM obs WHERE id IN (SELECT id FROM resources)",
                "SELECT * FROM obs, LATERAL (SELECT * FROM resources) r",
            ] {
                let message = refused(sql, dialect);
                assert!(
                    message.contains("'resources' is not a label"),
                    "{sql}: {message}"
                );
            }
        }
    }

    /// A dependency SQL View that names a declared label it may not read (its
    /// own, or a later artifact's) is told so, not told the label is
    /// undeclared; an undeclared table keeps the undeclared message.
    #[test]
    fn a_declared_label_this_sql_may_not_read_is_refused_as_such() {
        // As the composer passes them: every declared label, readable or not.
        let declared = labels(&["obs", "me", "later"]);
        let view = |sql: &str, dialect: NativeDialect| {
            prepare_native_sql_with_options(
                sql,
                dialect,
                &labels(&["obs"]),
                &[],
                1,
                NativeSqlOptions {
                    declared_labels: Some(&declared),
                    ..NativeSqlOptions::default()
                },
            )
        };
        for dialect in BOTH {
            for (sql, table) in [
                ("SELECT * FROM me", "me"),
                ("SELECT * FROM obs JOIN later l ON true", "later"),
                (
                    "SELECT * FROM obs WHERE id IN (SELECT id FROM later)",
                    "later",
                ),
            ] {
                let error = view(sql, dialect).expect_err(sql);
                let expected = format!(
                    "table '{table}' is a label declared in this request's dependency graph, but \
                     this SQL View cannot read it: it is the SQL View's own label, or the label \
                     of an artifact that is not one of its dependencies; to read another \
                     artifact, list it in this SQL View's own relatedArtifact (depends-on)"
                );
                assert!(
                    matches!(&error, SqlQueryError::Unsupported(m) if *m == expected),
                    "{sql}: {error:?}"
                );
            }
            let error = view("SELECT * FROM resources", dialect).expect_err("undeclared");
            assert!(
                matches!(
                    &error,
                    SqlQueryError::Unsupported(m)
                        if m == "table 'resources' is not a label this Library declares in \
                                 relatedArtifact (depends-on), nor a CTE of this query"
                ),
                "{error:?}"
            );
            // A CTE in scope with the label's name is still the CTE.
            view("WITH me AS (SELECT * FROM obs) SELECT * FROM me", dialect).unwrap();
            view("SELECT * FROM obs", dialect).unwrap();
        }
    }

    #[test]
    fn a_label_out_of_reach_is_found_only_where_the_sql_reads_it() {
        let find = |sql: &str| unreadable_label_refusal(sql, "later");
        for (sql, table) in [
            ("SELECT * FROM later", "later"),
            ("SELECT * FROM \"LATER\"", "\"LATER\""),
            // After SQL that only the embedded engine runs.
            ("SELECT * FROM main.enc e JOIN later l ON true", "later"),
            ("SELECT * FROM json_each('[]') j, Later", "Later"),
            // The CTE is of the subquery, not of the JOIN.
            (
                "SELECT * FROM (WITH later AS (SELECT 1) SELECT * FROM later) x JOIN later",
                "later",
            ),
        ] {
            let error = find(sql).expect(sql);
            assert!(
                matches!(&error, SqlQueryError::Unsupported(m)
                    if m.starts_with(&format!("table '{table}' is a label declared"))),
                "{sql}: {error:?}"
            );
        }
        for sql in [
            "SELECT later.* FROM enc",
            "SELECT later.id FROM enc AS later",
            "SELECT * FROM main.later",
            "SELECT * FROM later(1)",
            "WITH later AS (SELECT 1 AS id) SELECT * FROM (SELECT * FROM later) x",
            "not SQL",
        ] {
            assert!(find(sql).is_none(), "{sql}");
        }
    }

    /// SQLite folds only ASCII letters, so `Ä` and `ä` are two tables: the
    /// `ä` that this SQL is missing is the qualifier, not the table it reads.
    #[test]
    fn a_label_out_of_reach_is_folded_in_ascii_only_like_sqlite() {
        let find = |sql: &str| unreadable_label_refusal(sql, "äB");
        assert!(find("SELECT \"äb\".* FROM \"ÄB\"").is_none());
        // Nor does a CTE `Ä` hide the table `ä`.
        assert!(find("WITH \"ÄB\" AS (SELECT 1) SELECT * FROM \"äb\"").is_some());
    }

    #[test]
    fn a_qualified_table_is_refused() {
        for dialect in BOTH {
            for sql in [
                "SELECT * FROM public.resources",
                "SELECT * FROM main.obs",
                "SELECT * FROM pg_catalog.pg_class",
            ] {
                assert!(refused(sql, dialect).contains("is qualified"), "{sql}");
            }
        }
    }

    /// The name a CTE shadows must never be reachable from outside the CTE's
    /// scope, where the database would read the stored table.
    #[test]
    fn a_cte_does_not_make_its_name_readable_outside_its_scope() {
        for dialect in BOTH {
            for sql in [
                // Outer reference; the CTE lives in the subquery only.
                "SELECT * FROM resources WHERE EXISTS (WITH resources AS (SELECT 1 AS a) SELECT 1 FROM resources)",
                // Sibling subquery.
                "SELECT * FROM (WITH resources AS (SELECT 1 AS a) SELECT * FROM resources) x, resources",
            ] {
                let message = refused(sql, dialect);
                assert!(
                    message.contains("'resources' is not a label"),
                    "{sql}: {message}"
                );
            }
            for sql in [
                // An earlier sibling reads the later CTE's name.
                "WITH a AS (SELECT * FROM resources), resources AS (SELECT 1 AS x) SELECT * FROM a",
                // A CTE reads its own name without RECURSIVE.
                "WITH resources AS (SELECT * FROM resources) SELECT * FROM resources",
            ] {
                let message = refused(sql, dialect);
                assert!(
                    message.contains("before 'resources' is defined"),
                    "{sql}: {message}"
                );
            }
        }
    }

    #[test]
    fn a_cte_may_read_earlier_ctes_labels_and_itself_when_recursive() {
        for dialect in BOTH {
            for sql in [
                "WITH a AS (SELECT * FROM obs), b AS (SELECT * FROM a) SELECT * FROM b",
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3) SELECT i FROM n",
                "SELECT * FROM obs WHERE id IN (WITH t AS (SELECT id FROM fp) SELECT id FROM t)",
            ] {
                prepare(sql, dialect).unwrap_or_else(|e| panic!("{sql}: {e}"));
            }
        }
        assert!(
            prepare(
                "WITH RECURSIVE n(i) AS (SELECT 1) SELECT i FROM n",
                NativeDialect::Postgres
            )
            .unwrap()
            .recursive
        );
    }

    #[test]
    fn statements_that_are_not_plain_queries_are_refused() {
        for dialect in BOTH {
            for sql in [
                "DELETE FROM obs",
                "SELECT 1; SELECT 2",
                "WITH x AS (SELECT 1) INSERT INTO obs SELECT * FROM x",
                "SELECT * INTO copy FROM obs",
                "SELECT * FROM obs FOR UPDATE",
            ] {
                assert!(prepare(sql, dialect).is_err(), "{sql}");
            }
        }
        assert!(prepare("TABLE obs", NativeDialect::Postgres).is_err());
    }

    #[test]
    fn postgres_functions_outside_the_list_are_refused() {
        for sql in [
            "SELECT pg_read_file('/etc/passwd')",
            "SELECT query_to_xml('select * from resources', true, false, '')",
            "SELECT set_config('statement_timeout', '0', true)",
            "SELECT current_setting('server_version')",
            "SELECT pg_sleep(100)",
            "SELECT pg_advisory_lock(1)",
            "SELECT pg_catalog.lower('A')",
            "SELECT lo_import('/etc/passwd')",
            "SELECT * FROM dblink('x', 'select 1') AS t(a int)",
            "SELECT * FROM pg_ls_dir('.')",
            "SELECT current_user",
            "SELECT \"Lower\"('A')",
            "SELECT count(*) FILTER (WHERE pg_sleep(1) IS NULL) FROM obs",
            "SELECT * FROM obs ORDER BY pg_sleep(1)",
        ] {
            let message = refused(sql, NativeDialect::Postgres);
            assert!(
                message.contains("is not available") || message.contains("qualified"),
                "{sql}: {message}"
            );
        }
        assert!(
            refused("SELECT 1 OPERATOR(pg_catalog.+) 2", NativeDialect::Postgres)
                .contains("OPERATOR")
        );
    }

    #[test]
    fn ordinary_postgres_sql_is_accepted() {
        for sql in [
            "SELECT lower(code), count(*), round(avg(value), 2), string_agg(id, ',' ORDER BY id) FROM obs GROUP BY 1",
            "SELECT id, row_number() OVER (PARTITION BY patient_id ORDER BY value DESC) FROM obs",
            "SELECT date_trunc('month', effective::timestamptz), coalesce(value, 0)::int FROM obs",
            "SELECT extract(year FROM effective::date), substring(code FROM 1 FOR 3), trim(code) FROM obs",
            "SELECT g FROM generate_series(1, 3) AS g",
            "SELECT * FROM obs CROSS JOIN LATERAL unnest(string_to_array(code, '-')) AS part",
            "SELECT current_date, now(), CASE WHEN value > 1 THEN 'a' ELSE 'b' END FROM obs",
            "SELECT \"patientId\" FROM obs WHERE code ILIKE 'a%' AND value BETWEEN 1 AND 2",
        ] {
            prepare(sql, NativeDialect::Postgres).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }

    #[test]
    fn sqlite_refuses_extension_loading_and_schema_table_functions() {
        for sql in [
            "SELECT load_extension('x')",
            "SELECT * FROM pragma_table_info('resources')",
            "SELECT * FROM sqlite_master",
        ] {
            assert!(prepare(sql, NativeDialect::Sqlite).is_err(), "{sql}");
        }
        for sql in [
            "SELECT j.value FROM obs, json_each(obs.codes) AS j",
            "SELECT strftime('%Y', effective), substr(code, 1, 3), ifnull(value, 0) FROM obs",
        ] {
            prepare(sql, NativeDialect::Sqlite).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }

    #[test]
    fn sqlite_functions_outside_the_list_are_refused() {
        for (sql, name) in [
            ("SELECT sqlite_version()", "sqlite_version"),
            ("SELECT sqlite_source_id()", "sqlite_source_id"),
            (
                "SELECT sqlite_compileoption_get(0)",
                "sqlite_compileoption_get",
            ),
            (
                "SELECT sqlite_compileoption_used('ENABLE_FTS5')",
                "sqlite_compileoption_used",
            ),
            ("SELECT fts5_source_id()", "fts5_source_id"),
            ("SELECT fts3_tokenizer('simple')", "fts3_tokenizer"),
            ("SELECT rtreecheck('t')", "rtreecheck"),
            ("SELECT fhir_last_segment(id) FROM obs", "fhir_last_segment"),
            ("SELECT changes()", "changes"),
            ("SELECT total_changes()", "total_changes"),
            ("SELECT last_insert_rowid()", "last_insert_rowid"),
            ("SELECT sqlite_log(1, 'x')", "sqlite_log"),
            ("SELECT LOAD_EXTENSION('x')", "LOAD_EXTENSION"),
            ("SELECT \"sqlite_version\"()", "\"sqlite_version\""),
            ("SELECT a_function_added_later(1)", "a_function_added_later"),
            (
                "SELECT count(*) FILTER (WHERE sqlite_version() IS NULL) FROM obs",
                "sqlite_version",
            ),
            (
                "SELECT * FROM obs ORDER BY sqlite_version()",
                "sqlite_version",
            ),
            (
                "SELECT id FROM obs WHERE EXISTS (SELECT 1 FROM fp WHERE sqlite_version() > '3')",
                "sqlite_version",
            ),
            (
                "SELECT row_number() OVER (ORDER BY sqlite_version()) FROM obs",
                "sqlite_version",
            ),
            ("SELECT * FROM fts5vocab('a', 'row')", "fts5vocab"),
            ("SELECT * FROM generate_series(1, 3)", "generate_series"),
            ("SELECT * FROM abs(1)", "abs"),
        ] {
            let message = refused(sql, NativeDialect::Sqlite);
            assert_eq!(
                message,
                SqlQueryError::Unsupported(format!(
                    "function '{name}' is not available to SQL Queries on SQLite"
                ))
                .to_string(),
                "{sql}"
            );
        }
        assert!(refused("SELECT main.lower('A')", NativeDialect::Sqlite).contains("qualified"));
    }

    #[test]
    fn ordinary_sqlite_sql_is_accepted() {
        for sql in [
            "SELECT lower(code), COUNT(*), round(avg(value), 2), group_concat(id, ',') FROM obs GROUP BY 1",
            "SELECT id, row_number() OVER (PARTITION BY patient_id ORDER BY value DESC), \
             lag(value) OVER (ORDER BY effective), sum(value) OVER () FROM obs",
            "SELECT date(effective), datetime(effective), strftime('%Y-%m', effective), \
             julianday(effective), unixepoch(effective), time(effective) FROM obs",
            "SELECT CURRENT_TIMESTAMP, CURRENT_DATE, CURRENT_TIME, date('now') FROM obs",
            "SELECT coalesce(value, 0), ifnull(value, 0), nullif(value, 0), iif(value > 1, 'a', 'b'), \
             CAST(value AS INTEGER), typeof(value), max(value, 1), min(value, 1) FROM obs",
            "SELECT substr(code, 1, 3), substring(code, 1, 3), trim(code), ltrim(code), rtrim(code), \
             replace(code, '-', ''), instr(code, '-'), length(code), upper(code), printf('%05d', value), \
             format('%s', code), hex(code), quote(code), concat(code, id), concat_ws('-', code, id) FROM obs",
            "SELECT abs(value), sign(value), ceil(value), floor(value), sqrt(value), power(value, 2), \
             mod(value, 2), ln(value), log10(value), trunc(value), random() FROM obs",
            "SELECT json_extract(codes, '$[0]'), json_array_length(codes), json_type(codes), \
             json_valid(codes), json_object('id', id), json_array(id, code), json_quote(code), \
             json(codes) FROM obs",
            "SELECT json_group_array(id), json_group_object(id, value), total(value), \
             string_agg(id, ',') FROM obs",
            "SELECT j.value FROM obs, json_each(obs.codes) AS j",
            "SELECT t.fullkey FROM obs, json_tree(obs.codes) AS t",
            "SELECT id FROM obs WHERE code LIKE 'a%'",
            "SELECT \"LOWER\"(code), Upper(code) FROM obs",
        ] {
            prepare(sql, NativeDialect::Sqlite).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }

    #[test]
    fn the_sqlite_authorizer_test_ignores_case() {
        for name in [
            "lower",
            "LOWER",
            "Json_Extract",
            "like",
            "->>",
            "current_timestamp",
        ] {
            assert!(sqlite_function_allowed(name), "{name}");
        }
        for name in [
            "sqlite_version",
            "SQLITE_VERSION",
            "load_extension",
            "fts3_tokenizer",
            "fhir_last_segment",
            "json_each",
            "",
        ] {
            assert!(!sqlite_function_allowed(name), "{name}");
        }
    }

    #[test]
    fn only_declared_colon_placeholders_are_bound() {
        for dialect in BOTH {
            assert!(
                matches!(
                    prepare("SELECT * FROM obs WHERE value > :unknown", dialect),
                    Err(SqlQueryError::BindParameter(_))
                ),
                "{dialect:?}"
            );
            // Positional placeholders would address the server's own slots.
            for sql in [
                "SELECT * FROM obs WHERE value > ?",
                "SELECT * FROM obs WHERE value > $1",
            ] {
                assert!(prepare(sql, dialect).is_err(), "{dialect:?}: {sql}");
            }
        }
    }

    #[test]
    fn server_relation_names_cannot_be_defined_or_read() {
        for dialect in BOTH {
            assert!(
                refused(
                    "WITH __sof_node_0 AS (SELECT 1) SELECT * FROM __sof_node_0",
                    dialect
                )
                .contains("reserved")
            );
            assert!(refused("SELECT * FROM __sof_node_0", dialect).contains("is not a label"));
        }
    }

    #[test]
    fn postgres_folds_unquoted_names_and_keeps_quoted_ones() {
        prepare("SELECT * FROM OBS", NativeDialect::Postgres).unwrap();
        prepare("SELECT * FROM \"obs\"", NativeDialect::Postgres).unwrap();
        assert!(prepare("SELECT * FROM \"OBS\"", NativeDialect::Postgres).is_err());
        prepare("SELECT * FROM \"OBS\"", NativeDialect::Sqlite).unwrap();
    }

    #[test]
    fn detects_joins_and_subquery_semi_joins() {
        let mut rels = HashSet::new();
        rels.insert("obs".to_string());
        rels.insert("enc".to_string());

        let has_join = |sql: &str| {
            prepare_native_sql(sql, NativeDialect::Postgres, &rels, &[], 1)
                .unwrap_or_else(|e| panic!("{sql}: {e}"))
                .has_join
        };

        // Positive cases: explicit joins, comma joins, nested/doubly-nested joins,
        // LATERAL joins, CTE / WITH RECURSIVE joins, UNION-branch joins, join inside
        // a scalar subquery, and EXISTS / IN / IN ((...)) / ANY / SOME / ALL / LIKE ANY
        // subquery predicates (including inside HAVING / CASE / FILTER).
        for sql in [
            "SELECT * FROM obs o JOIN enc e ON e.id = o.enc_id",
            "SELECT * FROM obs o LEFT JOIN enc e ON e.id = o.enc_id",
            "SELECT * FROM obs o, enc e WHERE e.id = o.enc_id",
            "SELECT * FROM (obs o JOIN enc e ON e.id = o.enc_id)",
            "SELECT * FROM ((obs o JOIN enc e ON e.id = o.enc_id) JOIN obs o2 ON o2.id = o.id)",
            "SELECT o.id, l.id FROM obs o JOIN LATERAL (SELECT e.id FROM enc e WHERE e.id = o.enc_id) l ON TRUE",
            "WITH j AS (SELECT o.id FROM obs o INNER JOIN enc e ON e.id = o.enc_id) SELECT * FROM j",
            "WITH RECURSIVE r(id) AS (SELECT o.id FROM obs o JOIN enc e ON e.id = o.enc_id UNION ALL SELECT r.id FROM r WHERE FALSE) SELECT * FROM r",
            "SELECT id FROM obs UNION ALL SELECT o.id FROM obs o JOIN enc e ON e.id = o.enc_id",
            "SELECT id, (SELECT COUNT(*) FROM obs o2 JOIN enc e ON e.id = o2.enc_id) AS n FROM obs",
            "SELECT id FROM obs o WHERE EXISTS (SELECT 1 FROM enc e WHERE e.id = o.enc_id)",
            "SELECT id FROM obs o WHERE NOT EXISTS (SELECT 1 FROM enc e WHERE e.id = o.enc_id)",
            "SELECT code FROM obs GROUP BY code HAVING EXISTS (SELECT 1 FROM enc)",
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM enc) THEN 1 ELSE 0 END FROM obs",
            "SELECT COUNT(*) FILTER (WHERE EXISTS (SELECT 1 FROM enc)) FROM obs",
            "SELECT id FROM obs WHERE enc_id IN (SELECT id FROM enc)",
            "SELECT id FROM obs WHERE enc_id NOT IN (SELECT id FROM enc)",
            "SELECT id FROM obs WHERE enc_id IN ((SELECT id FROM enc))",
            "SELECT id FROM obs WHERE enc_id NOT IN ((SELECT id FROM enc))",
            "SELECT id FROM obs WHERE enc_id = ANY (SELECT id FROM enc)",
            "SELECT id FROM obs WHERE enc_id = ANY ((SELECT id FROM enc))",
            "SELECT id FROM obs WHERE enc_id = SOME (SELECT id FROM enc)",
            "SELECT id FROM obs WHERE enc_id <> ALL (SELECT id FROM enc)",
            "SELECT id FROM obs WHERE enc_id LIKE ANY (SELECT id FROM enc)",
            "SELECT id FROM obs WHERE enc_id ILIKE ANY (SELECT id FROM enc)",
        ] {
            assert!(has_join(sql), "expected has_join=true for: {sql}");
        }

        // Negative cases: plain single-table queries, aggregates, set operations
        // without joins, derived single table, scalar subqueries, literal IN lists,
        // and multi-element IN lists.
        for sql in [
            "SELECT * FROM obs",
            "SELECT code, COUNT(*) FROM obs WHERE status = 'final' GROUP BY code",
            "WITH c AS (SELECT * FROM obs WHERE status = 'final') SELECT COUNT(*) FROM c",
            "SELECT id FROM obs UNION ALL SELECT id FROM enc",
            "SELECT * FROM (SELECT * FROM obs) AS sub",
            "SELECT id, (SELECT MAX(id) FROM enc) AS m FROM obs",
            "SELECT id FROM obs WHERE enc_id = ANY(ARRAY['a', 'b'])",
            "SELECT id FROM obs WHERE enc_id IN ('a', 'b')",
            "SELECT id FROM obs WHERE enc_id IN ((SELECT MAX(id) FROM enc), 'x')",
        ] {
            assert!(!has_join(sql), "expected has_join=false for: {sql}");
        }
    }
}
