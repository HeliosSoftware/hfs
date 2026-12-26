//! FHIRPath expression → [`SqlExpr`] compiler.
//!
//! Walks the AST produced by `helios_fhirpath::parser::parser()` and emits a
//! dialect-independent [`SqlExpr`]. The translation covers the subset needed
//! by the SoF v2 conformance corpus, expanded one feature at a time across
//! stages 2–5.
//!
//! ## Coverage by stage
//!
//! - Stage 2 (this file's current state): literals, member navigation, bracket
//!   indexing, comparison & logical operators, polarity, basic function calls
//!   (`exists`, `empty`, `count`, `first`, `last`, `iif`, `not`, `ofType`
//!   primitive), `$this`.
//! - Stage 3: focus-as-collection threading (`.where(...).select(...)` chains
//!   that nest into lateral subqueries).
//! - Stage 4: `%name` constants bound as parameters, `extension(url)`,
//!   reference keys, `ofType(complex)`, `join(sep)`.
//! - Stage 5: `lowBoundary` / `highBoundary`.

use std::collections::{HashMap, HashSet};

use helios_fhir::FhirVersion;
use helios_fhirpath::parse_expression;
use helios_fhirpath::parser::{Expression, Invocation, Literal, Term, TypeSpecifier};

use crate::core::sof_runner::SofError;

use super::dialect::is_plain_member_name;
use super::ir::{
    BinOp, BoundaryKind, BoundarySide, ContainsPattern, JsonPath, JsonType, LitValue, PathStep,
    RowIndexScope, SqlExpr, SqlType, UnaryOp,
};

/// Compile-time environment threaded through expression lowering.
///
/// Tracks the current row-source alias (for [`SqlExpr::JsonPath`] rooting),
/// the next free parameter slot (constants and lifted string literals allocate
/// from here), and any user-supplied `ViewDefinition.constant[]` values so
/// `%name` lookups resolve to a stable parameter index.
#[derive(Debug)]
pub struct CompileEnv {
    /// SQL alias of the current focus row (typically `r`, `fe`, `it1`, …).
    pub root_alias: String,
    /// Next parameter index to allocate (1-based). Initialised to 3 (after
    /// `tenant_id` = $1 and `resource_type` = $2).
    pub next_param: usize,
    /// `ViewDefinition.constant[]` lookup. Each entry is the typed value plus
    /// the parameter slot it has been bound to (or `None` if unallocated).
    pub constants: HashMap<String, Constant>,
    /// Resolved constant values in the order they were bound — emitted by
    /// the runners as additional bound parameters after `tenant_id` /
    /// `resource_type`.
    pub param_bindings: Vec<LitValue>,
    /// Hint for the current column's declared type — used by
    /// `lowBoundary()` / `highBoundary()` to pick decimal vs.
    /// date/dateTime/time semantics. Set per column by `read_columns`.
    pub column_type_hint: Option<String>,
    /// Sequential alias counter for `<focus>.where(...)` lateral subqueries.
    /// Distinct from the plan-level `AliasSeq` so expression-internal
    /// aliases never collide with `forEach` / `repeat` aliases.
    pub next_where_alias: usize,
    /// Root FHIR resource type the ViewDefinition runs over (the
    /// `ViewDefinition.resource` value). Used to seed per-segment field-type
    /// lookups via `helios_fhir::*::get_field_type` — empty when the
    /// compiler is invoked outside the ViewDefinition entry point (e.g.
    /// expression-only unit tests).
    pub resource_type: String,
    /// FHIR version for the field-type lookup tables. Defaults to R4 when
    /// the caller doesn't supply one.
    pub fhir_version: FhirVersion,
    /// True when the scan SQL explicitly restricts rows to `fhir_version`
    /// (`AND r.fhir_version = $N`). When `false`, schema-driven shortcuts
    /// (`first_is_array`, PostgreSQL `@>` containment) only fire when the
    /// field cardinality/type agrees across every compiled FHIR version, so
    /// mixed-version tenants never misread rows stored under another version.
    pub version_pinned: bool,
    /// FHIR type of each `forEach` / `repeat` focus (`fe1.value`,
    /// `rec1.node`, …), registered by the view compiler as it builds the
    /// iteration chain. Foci absent from the map have an unknown type.
    pub focus_types: HashMap<String, String>,
    /// Focus aliases whose FHIR element type disagrees across compiled FHIR
    /// versions when `!version_pinned` (e.g. `Organization.contact` is
    /// `OrganizationContact` in R4 vs `ExtendedContactDetail` in R5). Any
    /// schema-driven shortcut (`first_is_array`, `array_source`, PostgreSQL
    /// `@>` containment) rooted at an ambiguous focus stays generic.
    pub focus_version_ambiguous: HashSet<String>,
}

/// A `ViewDefinition.constant[]` entry resolved to a typed value.
#[derive(Debug, Clone)]
pub struct Constant {
    /// Typed value parsed from the `ViewDefinition.constant[]` entry.
    pub value: LitValue,
    /// Set on first reference; subsequent `%name` references reuse the same
    /// parameter slot.
    pub bound_to: Option<usize>,
}

impl CompileEnv {
    /// Creates an env rooted at `root_alias` with no resource-type context.
    /// Use [`Self::new_for_resource`] when cardinality lookups need the
    /// ViewDefinition's resource type.
    pub fn new(root_alias: impl Into<String>) -> Self {
        Self {
            root_alias: root_alias.into(),
            next_param: 3,
            constants: HashMap::new(),
            param_bindings: Vec::new(),
            column_type_hint: None,
            next_where_alias: 0,
            resource_type: String::new(),
            fhir_version: FhirVersion::default_enabled(),
            version_pinned: false,
            focus_types: HashMap::new(),
            focus_version_ambiguous: HashSet::new(),
        }
    }

    /// Same as [`Self::new`] but seeds the FHIR resource type and version so
    /// downstream cardinality checks can consult the per-version
    /// `get_field_type` tables.
    pub fn new_for_resource(
        root_alias: impl Into<String>,
        resource_type: impl Into<String>,
        fhir_version: FhirVersion,
    ) -> Self {
        let mut env = Self::new(root_alias);
        env.resource_type = resource_type.into();
        env.fhir_version = fhir_version;
        env
    }
}

/// Root alias used by `compile_view` for the resource document
/// (`{ROOT_ALIAS}.data` → `"r.data"`). Polymorphic-rewrite parent walks only
/// proceed when the path's SQL root matches this alias, since paths rooted
/// at sub-scope iter aliases (`w0.value`, `fe1.value`, …) navigate off an
/// element whose FHIR type we don't track at compile time.
const RESOURCE_ROOT: &str = "r.data";

/// The resource row's `id` column, the SQL form of `getResourceKey()` on the
/// resource itself.
pub(super) const RESOURCE_ID_COLUMN: &str = "r.id";

/// Parse `src` and compile it to [`SqlExpr`].
///
/// # Errors
///
/// Returns [`SofError::Uncompilable`] for syntax errors and FHIRPath shapes
/// not yet covered by this stage.
pub fn compile_fhirpath_expr(src: &str, env: &mut CompileEnv) -> Result<SqlExpr, SofError> {
    let trimmed = src.trim();
    if trimmed.is_empty() {
        return Err(SofError::Uncompilable {
            reason: "empty FHIRPath expression".to_string(),
        });
    }
    let parsed = parse_expression(trimmed).map_err(|e| SofError::Uncompilable { reason: e })?;
    lower_expression(&parsed, env)
}

/// Compiles an already-parsed FHIRPath expression (see [`split_for_each_where`]).
pub(super) fn compile_fhirpath_ast(
    expr: &Expression,
    env: &mut CompileEnv,
) -> Result<SqlExpr, SofError> {
    lower_expression(expr, env)
}

/// A `forEach` / `forEachOrNull` path of the shape
/// `<base>.where(<crit>)[.first() | [N]]`, split on the parsed AST.
#[derive(Debug)]
pub(super) struct ForEachWhere {
    /// Collection the criterion filters.
    pub base: Expression,
    /// The `where()` criterion, evaluated against each element of `base`.
    pub criterion: Expression,
    /// Trailing `.first()` (`Some(0)`) or integer-literal `[N]` applied to
    /// the filtered collection.
    pub index: Option<i64>,
}

/// Splits a `forEach` source ending in `where(crit)`, optionally followed by
/// `.first()` or `[N]`, into its parts. Returns `Ok(None)` for any other
/// shape so the caller lowers the source as a plain path. Works on the parsed
/// AST, so parentheses and string literals inside the criterion are never
/// mistaken for the structure around it.
pub(super) fn split_for_each_where(src: &str) -> Result<Option<ForEachWhere>, SofError> {
    let parsed = parse_expression(src.trim()).map_err(|e| SofError::Uncompilable { reason: e })?;
    let (call, index) = match &parsed {
        Expression::Invocation(base, Invocation::Function(name, args))
            if name == "first" && args.is_empty() =>
        {
            (base.as_ref(), Some(0))
        }
        Expression::Indexer(base, idx) => match idx.as_ref() {
            Expression::Term(Term::Literal(Literal::Integer(n))) => (base.as_ref(), Some(*n)),
            _ => return Ok(None),
        },
        other => (other, None),
    };
    match call {
        Expression::Invocation(base, Invocation::Function(name, args))
            if name == "where" && args.len() == 1 =>
        {
            Ok(Some(ForEachWhere {
                base: base.as_ref().clone(),
                criterion: args[0].clone(),
                index,
            }))
        }
        _ => Ok(None),
    }
}

// ============================================================================
// AST walk
// ============================================================================

fn lower_expression(expr: &Expression, env: &mut CompileEnv) -> Result<SqlExpr, SofError> {
    // Detect chains of the form `<base>.where(crit).<field>(.<field>...)?[.first()]`
    // and lift them into a scalar subquery. Done before normal lowering so we
    // can capture both the focus and the post-where projection in a single IR
    // node.
    if let Some(scalar) = try_lower_where_scalar(expr, env)? {
        return Ok(scalar);
    }
    // Detect `<base>.<field>.join(<sep>)` and lift to a string-aggregate
    // subquery before falling through to general invocation lowering.
    if let Some(agg) = try_lower_join_aggregate(expr, env)? {
        return Ok(agg);
    }
    match expr {
        Expression::Term(term) => lower_term(term, env),
        Expression::Invocation(base, inv) => lower_invocation(base, inv, env),
        Expression::Indexer(base, idx) => lower_indexer(base, idx, env),
        Expression::Polarity(sign, inner) => {
            let inner_sql = lower_expression(inner, env)?;
            Ok(match sign {
                '+' => inner_sql,
                '-' => SqlExpr::UnaryOp {
                    op: UnaryOp::Neg,
                    inner: Box::new(inner_sql),
                },
                other => {
                    return Err(SofError::Uncompilable {
                        reason: format!("unsupported polarity operator '{other}'"),
                    });
                }
            })
        }
        Expression::Equality(l, op, r) => {
            let lhs = lower_expression(l, env)?;
            let rhs = lower_expression(r, env)?;
            let bin = match op.as_str() {
                "=" => BinOp::Eq,
                "!=" => BinOp::Neq,
                "~" | "!~" => {
                    return Err(SofError::Uncompilable {
                        reason: format!(
                            "equivalence operator '{op}' is not supported by the in-DB runner"
                        ),
                    });
                }
                other => {
                    return Err(SofError::Uncompilable {
                        reason: format!("unsupported equality operator '{other}'"),
                    });
                }
            };
            Ok(SqlExpr::BinOp {
                op: bin,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            })
        }
        Expression::Inequality(l, op, r) => {
            let lhs = lower_expression(l, env)?;
            let rhs = lower_expression(r, env)?;
            let bin = match op.as_str() {
                "<" => BinOp::Lt,
                "<=" => BinOp::Lte,
                ">" => BinOp::Gt,
                ">=" => BinOp::Gte,
                other => {
                    return Err(SofError::Uncompilable {
                        reason: format!("unsupported inequality operator '{other}'"),
                    });
                }
            };
            Ok(SqlExpr::BinOp {
                op: bin,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            })
        }
        Expression::And(l, r) => {
            let lhs = lower_expression(l, env)?;
            let rhs = lower_expression(r, env)?;
            Ok(SqlExpr::BinOp {
                op: BinOp::And,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            })
        }
        Expression::Or(l, op, r) => {
            if op == "xor" {
                return Err(SofError::Uncompilable {
                    reason: "xor operator is not supported by the in-DB runner".to_string(),
                });
            }
            let lhs = lower_expression(l, env)?;
            let rhs = lower_expression(r, env)?;
            Ok(SqlExpr::BinOp {
                op: BinOp::Or,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            })
        }
        Expression::Type(expr, op, ts) => lower_type_op(expr, op, ts, env),
        Expression::Additive(l, op, r) => lower_arithmetic(l, op, r, env),
        Expression::Multiplicative(l, op, r) => lower_arithmetic(l, op, r, env),
        Expression::Union(_, _)
        | Expression::Membership(_, _, _)
        | Expression::Implies(_, _)
        | Expression::Lambda(_, _)
        | Expression::InstanceSelector(_, _) => Err(SofError::Uncompilable {
            reason: format!("FHIRPath construct {expr:?} is not yet supported by the in-DB runner"),
        }),
    }
}

/// Lowers an arithmetic operator (`+`, `-`, `*`, `/`) between two expressions.
/// Both operands are wrapped in a numeric cast so PG accepts arithmetic on
/// the text projections that JSON paths produce by default; SQLite is
/// dynamic-typed so the cast is a no-op there but keeps the IR uniform.
fn lower_arithmetic(
    l: &Expression,
    op: &str,
    r: &Expression,
    env: &mut CompileEnv,
) -> Result<SqlExpr, SofError> {
    let lhs = lower_expression(l, env)?;
    let rhs = lower_expression(r, env)?;
    let bin = match op {
        "+" => BinOp::Add,
        "-" => BinOp::Sub,
        "*" => BinOp::Mul,
        "/" => BinOp::Div,
        "div" | "mod" => {
            return Err(SofError::Uncompilable {
                reason: format!("integer-division operator '{op}' is not yet supported"),
            });
        }
        other => {
            return Err(SofError::Uncompilable {
                reason: format!("unsupported arithmetic operator '{other}'"),
            });
        }
    };
    Ok(SqlExpr::BinOp {
        op: bin,
        lhs: Box::new(SqlExpr::Cast {
            inner: Box::new(lhs),
            ty: SqlType::Decimal,
        }),
        rhs: Box::new(SqlExpr::Cast {
            inner: Box::new(rhs),
            ty: SqlType::Decimal,
        }),
    })
}

fn lower_term(term: &Term, env: &mut CompileEnv) -> Result<SqlExpr, SofError> {
    match term {
        Term::Literal(lit) => lower_literal(lit),
        Term::Invocation(inv) => lower_root_invocation(inv, env),
        Term::Parenthesized(inner) => lower_expression(inner, env),
        Term::ExternalConstant(name) => resolve_external_constant(name, env),
    }
}

fn lower_literal(lit: &Literal) -> Result<SqlExpr, SofError> {
    Ok(match lit {
        Literal::Null => SqlExpr::Lit(LitValue::Null),
        Literal::Boolean(b) => SqlExpr::Lit(LitValue::Bool(*b)),
        Literal::Integer(n) => SqlExpr::Lit(LitValue::Int(*n)),
        Literal::Number(d) => SqlExpr::Lit(LitValue::Decimal(d.to_string())),
        // String literals are inlined into the SQL text (not bound), and they
        // are caller-supplied: the emitter renders every one through
        // `Dialect::string_literal`, which handles quotes and backslashes for
        // the target dialect.
        Literal::String(s) => SqlExpr::Lit(LitValue::Str(s.clone())),
        Literal::Date(_) | Literal::DateTime(_) | Literal::Time(_) | Literal::Quantity(_, _) => {
            return Err(SofError::Uncompilable {
                reason: format!("literal {lit:?} is not yet supported by the in-DB runner"),
            });
        }
    })
}

/// Lowers a top-level invocation that appears as the head of a path (not
/// applied to a preceding expression). Member-access from the root resolves
/// to a field navigation off `env.root_alias`.
fn lower_root_invocation(inv: &Invocation, env: &mut CompileEnv) -> Result<SqlExpr, SofError> {
    match inv {
        Invocation::Member(name) => {
            check_plain_identifier(name, "member name")?;
            // Storage keeps `resources.id` equal to the document's top-level
            // `id` across every write path (the same invariant `getResourceKey()`
            // relies on). Reading the native column skips JSON extraction on
            // PostgreSQL and SQLite, and gives PostgreSQL exact `n_distinct = -1`
            // planner statistics on id joins. MongoDB's emitter maps
            // `RESOURCE_ID_COLUMN` back to `$data.id`.
            if name == "id" && env.root_alias == RESOURCE_ROOT {
                return Ok(SqlExpr::ColRef(RESOURCE_ID_COLUMN.to_string()));
            }
            let path = JsonPath(vec![PathStep::Field(name.clone())]);
            let first_is_array = resolve_first_is_array(&env.root_alias, &path, env);
            Ok(SqlExpr::JsonPath {
                root: env.root_alias.clone(),
                path,
                first_is_array,
            })
        }
        Invocation::This => Ok(SqlExpr::JsonPath {
            root: env.root_alias.clone(),
            path: JsonPath::new(),
            first_is_array: None,
        }),
        // `exists(crit)` against the current (single-element) focus is
        // `where(crit).exists()`, i.e. the criterion itself.
        Invocation::Function(name, args) if name == "exists" && args.len() == 1 => {
            lower_where_exists(None, &args[0], false, env)
        }
        Invocation::Function(name, args) => {
            // Zero-arg builtins that resolve against the current focus only
            // are unusual at root; defer to call site.
            lower_function_call(
                &SqlExpr::JsonPath {
                    root: env.root_alias.clone(),
                    path: JsonPath::new(),
                    first_is_array: None,
                },
                name,
                args,
                env,
            )
        }
        Invocation::Index | Invocation::Total => Err(SofError::Uncompilable {
            reason: "$index / $total are not yet supported by the in-DB runner".to_string(),
        }),
    }
}

fn lower_invocation(
    base: &Expression,
    inv: &Invocation,
    env: &mut CompileEnv,
) -> Result<SqlExpr, SofError> {
    // Special-case the chained pattern `<focus>.where(crit).exists()` /
    // `.empty()` — lowers to an EXISTS subquery over a lateral unnest of
    // `focus`. The focus may either be a path expression (`name.where(...)`,
    // form A) or implicit (`where(...)`, form B) where the implicit focus is
    // the current FHIRPath root.
    if let Invocation::Function(term, term_args) = inv
        && term_args.is_empty()
        && (term == "exists" || term == "empty")
    {
        // Form A: `<focus>.where(crit).<term>()`.
        if let Expression::Invocation(inner_base, Invocation::Function(name, args)) = base
            && name == "where"
            && args.len() == 1
        {
            return lower_where_exists(Some(inner_base), &args[0], term == "empty", env);
        }
        // Form B: `where(crit).<term>()` — the parser wraps the leading
        // function call in `Term::Invocation`.
        if let Expression::Term(Term::Invocation(Invocation::Function(name, args))) = base
            && name == "where"
            && args.len() == 1
        {
            return lower_where_exists(None, &args[0], term == "empty", env);
        }
    }

    // `<focus>.exists(crit)` is shorthand for `<focus>.where(crit).exists()`.
    if let Invocation::Function(name, args) = inv
        && name == "exists"
        && args.len() == 1
    {
        return lower_where_exists(Some(base), &args[0], false, env);
    }

    if let Invocation::Function(name, _) = inv
        && is_boundary_function(name)
        && ast_calls_boundary(base)
    {
        return Err(SofError::Uncompilable {
            reason: "lowBoundary()/highBoundary() of a value that is itself a boundary is not \
                     supported by the in-DB runner"
                .to_string(),
        });
    }

    let base_sql = lower_expression(base, env)?;
    match inv {
        Invocation::Member(name) => extend_path(base_sql, PathStep::Field(name.clone()), env),
        Invocation::Function(name, args) => lower_function_call(&base_sql, name, args, env),
        Invocation::This => Ok(base_sql),
        Invocation::Index | Invocation::Total => Err(SofError::Uncompilable {
            reason: "$index / $total are not yet supported by the in-DB runner".to_string(),
        }),
    }
}

/// Lowers `<base>.where(<crit>).exists()` (and the negated `.empty()` form).
///
/// The base path navigates to a JSON value (typically an array). The criterion
/// is compiled with the iteration alias's `value` field as its FHIRPath root
/// so `name.where(use = 'official')` lowers as
/// `EXISTS(SELECT 1 FROM <unnest of name> w WHERE w.value->>'use' = 'official')`
/// in the dialect's preferred form.
/// Recognises chains of the form
/// `<base>.where(<crit>).<navigation>` (or `extension(url)` as sugar for the
/// same shape — `extension.where(url = <url>)`) and lifts the chain into a
/// [`SqlExpr::WhereScalar`] subquery. Returns `Ok(None)` when the expression
/// doesn't fit the shape so the caller falls back to normal lowering.
///
/// Navigation steps after the lifted where include `.field`, `[N]`, indexed
/// access, `.first()`, and `.ofType(T)` (which lowers via the polymorphic
/// path rewrite the rest of the compiler already handles).
fn try_lower_where_scalar(
    expr: &Expression,
    env: &mut CompileEnv,
) -> Result<Option<SqlExpr>, SofError> {
    let mut steps: Vec<PostStep> = Vec::new();
    let mut cur = expr;
    loop {
        match cur {
            Expression::Invocation(base, Invocation::Member(name)) => {
                steps.push(PostStep::Field(name.clone()));
                cur = base;
            }
            Expression::Invocation(base, Invocation::Function(name, args))
                if name == "first" && args.is_empty() =>
            {
                cur = base;
            }
            Expression::Invocation(base, Invocation::Function(name, args))
                if name == "ofType" && args.len() == 1 =>
            {
                let ty = type_name_from_arg(&args[0])?;
                steps.push(PostStep::OfType(ty));
                cur = base;
            }
            Expression::Indexer(base, idx) => {
                if let Expression::Term(Term::Literal(Literal::Integer(n))) = idx.as_ref() {
                    steps.push(PostStep::Index(*n));
                    cur = base;
                } else {
                    return Ok(None);
                }
            }
            // Found a where call: lift the rest of the chain into a scalar
            // projection over a filtered lateral subquery.
            Expression::Invocation(inner_base, Invocation::Function(name, args))
                if name == "where" && args.len() == 1 =>
            {
                if steps.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(build_where_scalar(
                    inner_base, None, &args[0], steps, env,
                )?));
            }
            // `extension(url)` — sugar for `extension.where(url = url)`.
            // Lifts into a scalar subquery the same way as `where(...)`.
            Expression::Invocation(inner_base, Invocation::Function(name, args))
                if name == "extension" && args.len() == 1 =>
            {
                if steps.is_empty() {
                    return Ok(None);
                }
                let url_arg = args[0].clone();
                return Ok(Some(build_where_scalar(
                    inner_base,
                    Some("extension".to_string()),
                    &url_arg,
                    steps,
                    env,
                )?));
            }
            // `Term::Invocation(Function("extension", [url]))` — same as
            // above but with an implicit base (the FHIRPath root).
            Expression::Term(Term::Invocation(Invocation::Function(name, args)))
                if name == "extension" && args.len() == 1 =>
            {
                if steps.is_empty() {
                    return Ok(None);
                }
                let url_arg = args[0].clone();
                return Ok(Some(build_where_scalar_at_root(
                    Some("extension".to_string()),
                    &url_arg,
                    steps,
                    env,
                )?));
            }
            _ => return Ok(None),
        }
    }
}

/// Builds a WhereScalar IR node from an extracted base path, optional
/// extension-style sugar, criterion, and post-projection steps.
fn build_where_scalar(
    base: &Expression,
    sugar_field: Option<String>,
    crit_or_url: &Expression,
    steps: Vec<PostStep>,
    env: &mut CompileEnv,
) -> Result<SqlExpr, SofError> {
    let is_ext = sugar_field.is_some();
    let mut focus = lower_expression(base, env)?;
    if let Some(field) = sugar_field {
        focus = extend_path(focus, PathStep::Field(field), env)?;
    }
    finish_where_scalar(focus, crit_or_url, steps, is_ext, env)
}

fn build_where_scalar_at_root(
    sugar_field: Option<String>,
    crit_or_url: &Expression,
    steps: Vec<PostStep>,
    env: &mut CompileEnv,
) -> Result<SqlExpr, SofError> {
    let is_ext = sugar_field.is_some();
    let mut focus = SqlExpr::JsonPath {
        root: env.root_alias.clone(),
        path: super::ir::JsonPath::new(),
        first_is_array: None,
    };
    if let Some(field) = sugar_field {
        focus = extend_path(focus, PathStep::Field(field), env)?;
    }
    finish_where_scalar(focus, crit_or_url, steps, is_ext, env)
}

fn finish_where_scalar(
    focus: SqlExpr,
    crit_or_url: &Expression,
    steps: Vec<PostStep>,
    is_extension_sugar: bool,
    env: &mut CompileEnv,
) -> Result<SqlExpr, SofError> {
    let alias = format!("w{}", env.next_where_alias);
    env.next_where_alias += 1;
    let prev_root = env.root_alias.clone();
    let iter_root = format!("{alias}.value");
    let prev_focus = if let SqlExpr::JsonPath { root, path, .. } = &focus {
        Some(push_scoped_focus_from_path(&iter_root, root, path, env))
    } else {
        None
    };
    env.root_alias = iter_root;
    let restore_env = |env: &mut CompileEnv, prev_root: String, prev_focus: Option<SavedFocus>| {
        env.root_alias = prev_root;
        if let Some(saved) = prev_focus {
            restore_scoped_focus(saved, env);
        }
    };
    let predicate = if is_extension_sugar {
        // Build `url = <arg>` as a SqlExpr: lhs is `<alias>.value->>'url'`,
        // rhs is the lowered argument.
        let url_path = SqlExpr::JsonPath {
            root: env.root_alias.clone(),
            path: super::ir::JsonPath(vec![PathStep::Field("url".to_string())]),
            first_is_array: Some(false),
        };
        let rhs = lower_expression(crit_or_url, env);
        let rhs_expr = match rhs {
            Ok(e) => e,
            Err(e) => {
                restore_env(env, prev_root, prev_focus);
                return Err(e);
            }
        };
        SqlExpr::BinOp {
            op: BinOp::Eq,
            lhs: Box::new(url_path),
            rhs: Box::new(rhs_expr),
        }
    } else {
        match lower_expression(crit_or_url, env) {
            Ok(e) => e,
            Err(e) => {
                restore_env(env, prev_root, prev_focus);
                return Err(e);
            }
        }
    };
    // Build the projection by replaying collected steps in reverse.
    let mut projection = SqlExpr::JsonPath {
        root: env.root_alias.clone(),
        path: super::ir::JsonPath::new(),
        first_is_array: None,
    };
    for step in steps.into_iter().rev() {
        let next = match step {
            PostStep::Field(name) => extend_path(projection, PathStep::Field(name), env),
            PostStep::Index(n) => extend_path(projection, PathStep::Index(n), env),
            PostStep::OfType(t) => extend_path(projection, PathStep::OfType(t), env),
        };
        projection = match next {
            Ok(p) => p,
            Err(e) => {
                restore_env(env, prev_root, prev_focus);
                return Err(e);
            }
        };
    }
    restore_env(env, prev_root, prev_focus);
    Ok(SqlExpr::WhereScalar {
        focus: Box::new(focus),
        iter_alias: alias,
        predicate: Box::new(predicate),
        projection: Box::new(projection),
    })
}

#[derive(Debug)]
enum PostStep {
    Field(String),
    Index(i64),
    OfType(String),
}

/// Recognises `<base>.<field>.join(<sep>)` and lifts it to a
/// [`SqlExpr::JoinAggregate`] (string aggregate over a flattened collection).
/// `<base>` is unnested as the outer scope; `<field>` is unnested per element
/// as the inner scope; the inner values are aggregated with the supplied
/// separator (defaults to `''` when no argument is given).
fn try_lower_join_aggregate(
    expr: &Expression,
    env: &mut CompileEnv,
) -> Result<Option<SqlExpr>, SofError> {
    // Outer call must be `Function("join", [sep?])` on `<base>.<field>`.
    let (call_base, sep_arg_opt) = match expr {
        Expression::Invocation(b, Invocation::Function(name, args))
            if name == "join" && args.len() <= 1 =>
        {
            (b.as_ref(), args.first())
        }
        _ => return Ok(None),
    };
    // `<base>.<field>` shape.
    let (outer_base_expr, inner_field) = match call_base {
        Expression::Invocation(b, Invocation::Member(field)) => (b.as_ref(), field.clone()),
        _ => return Ok(None),
    };
    // `inner_field` becomes a `PathStep::Field` at emit time without passing
    // through `extend_path`, so it needs its own check.
    check_plain_identifier(&inner_field, "member name")?;
    // Separator must be a string literal (or absent → empty).
    let sep = match sep_arg_opt {
        None => String::new(),
        Some(Expression::Term(Term::Literal(Literal::String(s)))) => s.clone(),
        Some(_) => return Ok(None),
    };
    let outer_focus = lower_expression(outer_base_expr, env)?;
    let outer_alias = format!("ja{}", env.next_where_alias);
    env.next_where_alias += 1;
    let inner_alias = format!("ja{}", env.next_where_alias);
    env.next_where_alias += 1;
    Ok(Some(SqlExpr::JoinAggregate {
        outer_focus: Box::new(outer_focus),
        outer_alias,
        inner_field: Some(inner_field),
        inner_alias,
        separator: sep,
    }))
}

fn lower_where_exists(
    base: Option<&Expression>,
    crit: &Expression,
    negate: bool,
    env: &mut CompileEnv,
) -> Result<SqlExpr, SofError> {
    // Form B (implicit focus, `where(crit).exists()` at top level): the focus
    // is the current single resource, so `where(crit)` returns either
    // `[resource]` or `[]` and `.exists()` collapses to evaluating `crit`
    // against the resource directly. No lateral subquery needed.
    if base.is_none() {
        let predicate = lower_expression(crit, env)?;
        return Ok(if negate {
            SqlExpr::UnaryOp {
                op: UnaryOp::Not,
                inner: Box::new(predicate),
            }
        } else {
            predicate
        });
    }

    // Form A (`<focus>.where(crit).exists()`): build an EXISTS subquery that
    // unnests the focus collection and tests `crit` against each element.
    let focus = lower_expression(base.unwrap(), env)?;
    let alias = format!("w{}", env.next_where_alias);
    env.next_where_alias += 1;
    let prev_root = env.root_alias.clone();
    let iter_root = format!("{alias}.value");
    let prev_focus = if let SqlExpr::JsonPath { root, path, .. } = &focus {
        Some(push_scoped_focus_from_path(&iter_root, root, path, env))
    } else {
        None
    };
    env.root_alias = iter_root.clone();
    let predicate = lower_expression(crit, env);
    env.root_alias = prev_root;
    if let Some(saved) = prev_focus {
        restore_scoped_focus(saved, env);
    }
    let predicate = predicate?;
    let contains_pattern = try_build_pg_contains_pattern(&focus, &iter_root, &predicate, env);
    Ok(SqlExpr::WhereExists {
        focus: Box::new(focus),
        iter_alias: alias,
        predicate: Box::new(predicate),
        negate,
        contains_pattern,
    })
}

/// Returns `true` when `fhir_type` is always serialized as a JSON string in
/// valid FHIR resources, so PostgreSQL JSONB `@>` string matching is
/// equivalent to `->>` text comparison.
fn is_json_string_fhir_type(fhir_type: &str) -> bool {
    matches!(
        fhir_type,
        "string"
            | "code"
            | "uri"
            | "url"
            | "canonical"
            | "id"
            | "oid"
            | "uuid"
            | "markdown"
            | "date"
            | "dateTime"
            | "instant"
            | "time"
            | "base64Binary"
    )
}

struct SchemaArrayFocus {
    first_array_idx: usize,
    steps: Vec<(String, bool)>,
    elem_type: String,
}

/// Resolves every `PathStep::Field` of `focus` through the given FHIR version's
/// schema and returns the step chain and leaf element type when `focus` is a
/// plain-field `JsonPath` containing at least one schema-proven array step.
fn schema_array_focus_steps_for_version(
    focus: &SqlExpr,
    env: &CompileEnv,
    version: FhirVersion,
) -> Option<SchemaArrayFocus> {
    let SqlExpr::JsonPath { root, path, .. } = focus else {
        return None;
    };
    if path.0.is_empty() {
        return None;
    }
    let mut current = focus_fhir_type(root, env)?;
    let mut steps = Vec::with_capacity(path.0.len());
    let mut first_array_idx = None;
    for (idx, step) in path.0.iter().enumerate() {
        let PathStep::Field(name) = step else {
            return None;
        };
        let (ty, is_array) = super::lookup_field_type(version, &current, name)?;
        if is_array && first_array_idx.is_none() {
            first_array_idx = Some(idx);
        }
        steps.push((name.clone(), is_array));
        current = ty.to_string();
    }
    let first_array_idx = first_array_idx?;
    Some(SchemaArrayFocus {
        first_array_idx,
        steps,
        elem_type: current,
    })
}

#[cfg(test)]
thread_local! {
    static EXISTS_FORM_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` with the PostgreSQL containment form turned off on this thread,
/// so `where(...).exists()` compiles to the `EXISTS` form: what the parity
/// tests compare the containment form against.
#[cfg(test)]
pub(in crate::sof) fn with_exists_form_only<T>(f: impl FnOnce() -> T) -> T {
    EXISTS_FORM_ONLY.with(|flag| flag.set(true));
    let out = f();
    EXISTS_FORM_ONLY.with(|flag| flag.set(false));
    out
}

/// Most patterns one `where(...).exists()` may expand to. Each focus step and
/// each nested `where` doubles the count; past this the `EXISTS` form is kept.
const MAX_CONTAINS_VARIANTS: usize = 16;

/// Most `@>` tests one `where(...).exists()` may emit, the patterns and the
/// guards of [`non_string_guards`] together; past this the `EXISTS` form is
/// kept.
const MAX_CONTAINS_TESTS: usize = 32;

/// Longest literal a guard of [`non_string_guards`] carries as a JSON number.
/// A guard is cast to `jsonb`, and PostgreSQL refuses a number of more than
/// 131,072 digits before the decimal point or 16,383 after it ("value
/// overflows numeric format"), where the `EXISTS` form only compares text.
/// This is far below both limits; a longer literal keeps the `EXISTS` form.
const MAX_NUMBER_GUARD_LITERAL_LEN: usize = 1_000;

/// Whether a stored JSON number or boolean can print (`->>`) as `literal`.
///
/// PostgreSQL prints a JSONB number as an optional `-`, digits without a
/// leading zero, and an optional fraction, never with an exponent, so only a
/// literal of that form can equal one.
fn is_json_number_or_boolean_text(literal: &str) -> bool {
    if literal == "true" || literal == "false" {
        return true;
    }
    let unsigned = literal.strip_prefix('-').unwrap_or(literal);
    let (int, frac) = match unsigned.split_once('.') {
        Some((int, frac)) => (int, Some(frac)),
        None => (unsigned, None),
    };
    let digits = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    digits(int) && (int == "0" || !int.starts_with('0')) && frac.is_none_or(digits)
}

/// The guards for the leaves of `variants` that a stored JSON number or
/// boolean can equal as text: for each such leaf of each variant, the variant
/// with that leaf as the number or boolean itself.
///
/// `@>` compares numbers by value, so a guard also contains `8462.0` for
/// `'8462'`; it only selects the rows the `EXISTS` form then decides. The
/// other leaves of that kind are left out of the guard, because each may be
/// stored as a string or as a number independently. The remaining leaves can
/// only equal a string, and stay.
///
/// `None` when a guard cannot be written: one of those leaves is longer than
/// [`MAX_NUMBER_GUARD_LITERAL_LEN`].
fn non_string_guards(variants: &[serde_json::Value]) -> Option<Vec<String>> {
    use serde_json::Value;

    /// Stands for the number in the serialized guard. A literal never holds
    /// a NUL (the caller refuses one), so nothing else serializes to this.
    const MARK: &str = "\0number\0";

    /// The paths, as object keys and array indexes, of the leaves a number
    /// or boolean can equal, with their literals.
    fn collect(value: &Value, path: &mut Vec<String>, out: &mut Vec<(Vec<String>, String)>) {
        match value {
            Value::String(literal) if is_json_number_or_boolean_text(literal) => {
                out.push((path.clone(), literal.clone()));
            }
            Value::Object(fields) => {
                for (key, child) in fields {
                    path.push(key.clone());
                    collect(child, path, out);
                    path.pop();
                }
            }
            Value::Array(items) => {
                for (idx, child) in items.iter().enumerate() {
                    path.push(idx.to_string());
                    collect(child, path, out);
                    path.pop();
                }
            }
            _ => {}
        }
    }

    /// The object holding the leaf at `path`.
    fn parent<'a>(mut value: &'a mut Value, path: &[String]) -> Option<&'a mut Value> {
        for step in &path[..path.len().checked_sub(1)?] {
            value = match value {
                Value::Object(fields) => fields.get_mut(step)?,
                Value::Array(items) => items.get_mut(step.parse::<usize>().ok()?)?,
                _ => return None,
            };
        }
        Some(value)
    }

    let mark_json = serde_json::to_string(MARK).ok()?;
    let mut guards = Vec::new();
    for variant in variants {
        let mut leaves = Vec::new();
        collect(variant, &mut Vec::new(), &mut leaves);
        if leaves
            .iter()
            .any(|(_, literal)| literal.len() > MAX_NUMBER_GUARD_LITERAL_LEN)
        {
            return None;
        }
        for (kept, (_, literal)) in leaves.iter().enumerate() {
            let mut guard = variant.clone();
            for (idx, (other, _)) in leaves.iter().enumerate() {
                let holder = parent(&mut guard, other)?.as_object_mut()?;
                if idx == kept {
                    *holder.get_mut(other.last()?)? = Value::String(MARK.to_string());
                } else {
                    holder.remove(other.last()?);
                }
            }
            // The literal is JSON number or boolean text: written as it is,
            // so no digit is lost to a float.
            guards.push(
                serde_json::to_string(&guard)
                    .ok()?
                    .replace(&mark_json, literal),
            );
        }
    }
    guards.sort();
    guards.dedup();
    Some(guards)
}

/// Builds the schema-verified JSONB containment test for a `WhereExists`
/// expression ([`ContainsPattern`]) when sound:
/// - `focus` is a plain-field `JsonPath` with at least one schema-proven array
///   step;
/// - `predicate` is a conjunction of `field = 'literal'` (on single non-array
///   string-primitive fields of the leaf element type) and/or nested positive
///   `WhereExists` expressions that themselves produced a containment test
///   rooted on a single direct child field of the leaf element;
/// - when `!env.version_pinned`, every other compiled FHIR version that defines
///   the root field agrees on the step cardinalities and string-primitive leaf
///   fields;
/// - no literal is the text of a JSON object or array, or of a JSON number
///   longer than [`MAX_NUMBER_GUARD_LITERAL_LEN`]; the shapes to cover stay
///   within [`MAX_CONTAINS_VARIANTS`], and with their guards within
///   [`MAX_CONTAINS_TESTS`].
///
/// The schema decides only whether the test is worth emitting and which shape
/// comes first. The result does not rely on the stored JSON following it:
/// every focus step is covered both as an array and as a single value, as the
/// `EXISTS` form reads it.
fn try_build_pg_contains_pattern(
    focus: &SqlExpr,
    iter_root: &str,
    predicate: &SqlExpr,
    env: &CompileEnv,
) -> Option<ContainsPattern> {
    #[cfg(test)]
    if EXISTS_FORM_ONLY.with(std::cell::Cell::get) {
        return None;
    }
    if let SqlExpr::JsonPath { root, .. } = focus
        && !env.version_pinned
        && env.focus_version_ambiguous.contains(root)
    {
        return None;
    }
    let SchemaArrayFocus {
        first_array_idx,
        steps,
        elem_type,
    } = schema_array_focus_steps_for_version(focus, env, env.fhir_version)?;
    let mut conjuncts = Vec::new();
    collect_and_conjuncts(predicate, &mut conjuncts);
    if conjuncts.is_empty() {
        return None;
    }
    let mut obj = serde_json::Map::new();
    let mut leaf_string_fields = Vec::new();
    let mut has_nested_where = false;
    // Nested `where` criteria: the child field and its patterns.
    let mut nested: Vec<(&String, &[serde_json::Value])> = Vec::new();
    for conj in conjuncts {
        match conj {
            SqlExpr::BinOp {
                op: BinOp::Eq,
                lhs,
                rhs,
            } => {
                let (field_name, lit) = match (lhs.as_ref(), rhs.as_ref()) {
                    (SqlExpr::JsonPath { root, path, .. }, SqlExpr::Lit(LitValue::Str(s)))
                    | (SqlExpr::Lit(LitValue::Str(s)), SqlExpr::JsonPath { root, path, .. })
                        if root == iter_root =>
                    {
                        let [PathStep::Field(field_name)] = path.0.as_slice() else {
                            return None;
                        };
                        (field_name, s)
                    }
                    _ => return None,
                };
                // `->>` prints a stored object or array as its JSON text, which
                // no pattern can stand for.
                if lit.contains('\0') || lit.starts_with(['{', '[']) {
                    return None;
                }
                let (field_ty, is_array) =
                    super::lookup_field_type(env.fhir_version, &elem_type, field_name)?;
                if is_array || !is_json_string_fhir_type(field_ty) {
                    return None;
                }
                if let Some(prev) = obj.get(field_name) {
                    if prev.as_str() != Some(lit.as_str()) {
                        return None;
                    }
                } else {
                    obj.insert(field_name.clone(), serde_json::Value::String(lit.clone()));
                    leaf_string_fields.push(field_name.clone());
                }
            }
            SqlExpr::WhereExists {
                focus: inner_focus,
                negate: false,
                contains_pattern: Some(inner),
                ..
            } => {
                let SqlExpr::JsonPath { root, path, .. } = inner_focus.as_ref() else {
                    return None;
                };
                if root != iter_root {
                    return None;
                }
                let [PathStep::Field(sub_field)] = path.0.as_slice() else {
                    return None;
                };
                if obj.contains_key(sub_field) || nested.iter().any(|(f, _)| *f == sub_field) {
                    return None;
                }
                nested.push((sub_field, inner.variants.as_slice()));
                has_nested_where = true;
            }
            _ => return None,
        }
    }
    if obj.is_empty() && nested.is_empty() {
        return None;
    }
    if nested.iter().any(|(f, _)| obj.contains_key(*f)) {
        return None;
    }
    if !env.version_pinned {
        let SqlExpr::JsonPath { root, .. } = focus else {
            return None;
        };
        let start_type = focus_fhir_type(root, env)?;
        let first_field = steps.first()?.0.as_str();
        for &other_ver in super::enabled_fhir_versions() {
            if other_ver == env.fhir_version {
                continue;
            }
            // Only versions where this resource/field exists can hold rows
            // matching it under another schema shape.
            if super::lookup_field_type(other_ver, &start_type, first_field).is_none() {
                continue;
            }
            let other = schema_array_focus_steps_for_version(focus, env, other_ver)?;
            if other.first_array_idx != first_array_idx || other.steps != steps {
                return None;
            }
            if has_nested_where && other.elem_type != elem_type {
                return None;
            }
            for field_name in &leaf_string_fields {
                let (other_ty, other_is_array) =
                    super::lookup_field_type(other_ver, &other.elem_type, field_name)?;
                if other_is_array || !is_json_string_fhir_type(other_ty) {
                    return None;
                }
            }
        }
    }
    // The leaf element: its string equalities, with each nested `where` in
    // every shape that one accepts.
    let mut shapes = vec![serde_json::Value::Object(obj)];
    for (sub_field, inner_variants) in nested {
        if shapes.len().saturating_mul(inner_variants.len()) > MAX_CONTAINS_VARIANTS {
            return None;
        }
        let mut next = Vec::with_capacity(shapes.len() * inner_variants.len());
        for shape in &shapes {
            for inner in inner_variants {
                let mut shape = shape.clone();
                shape
                    .as_object_mut()?
                    .insert(sub_field.clone(), inner.clone());
                next.push(shape);
            }
        }
        shapes = next;
    }
    // Wrap from the last focus step back to the first. The `EXISTS` form
    // reads a step's value as its elements when it is an array and as one
    // element otherwise, so each step is covered in both shapes, the one the
    // schema declares first. The result is a pattern for
    // `<focus root>->'<first step>'`.
    for (idx, (name, is_array)) in steps.iter().enumerate().rev() {
        if shapes.len().saturating_mul(2) > MAX_CONTAINS_VARIANTS {
            return None;
        }
        let mut next = Vec::with_capacity(shapes.len() * 2);
        for element in shapes {
            let as_array = serde_json::Value::Array(vec![element.clone()]);
            let pair = if *is_array {
                [as_array, element]
            } else {
                [element, as_array]
            };
            for value in pair {
                next.push(if idx == 0 {
                    value
                } else {
                    let mut wrapper = serde_json::Map::new();
                    wrapper.insert(name.clone(), value);
                    serde_json::Value::Object(wrapper)
                });
            }
        }
        shapes = next;
    }
    let non_string_guards = non_string_guards(&shapes)?;
    if shapes.len() + non_string_guards.len() > MAX_CONTAINS_TESTS {
        return None;
    }
    Some(ContainsPattern {
        variants: shapes,
        non_string_guards,
    })
}

fn collect_and_conjuncts<'a>(expr: &'a SqlExpr, out: &mut Vec<&'a SqlExpr>) {
    if let SqlExpr::BinOp {
        op: BinOp::And,
        lhs,
        rhs,
    } = expr
    {
        collect_and_conjuncts(lhs, out);
        collect_and_conjuncts(rhs, out);
    } else {
        out.push(expr);
    }
}

/// Resolves whether the first `PathStep::Field` of `path` relative to `root`
/// is repeating in the FHIR schema (`Some(true)` = array, `Some(false)` =
/// singleton, `None` = unknown focus type, unresolved field, or inconsistent
/// cardinality across compiled FHIR versions on an unfiltered scan).
pub(super) fn resolve_first_is_array(
    root: &str,
    path: &JsonPath,
    env: &CompileEnv,
) -> Option<bool> {
    if !env.version_pinned && env.focus_version_ambiguous.contains(root) {
        return None;
    }
    let start_type = focus_fhir_type(root, env)?;
    let first_field = path.0.iter().find_map(|s| match s {
        PathStep::Field(name) => Some(name.as_str()),
        _ => None,
    })?;
    let (_, is_array) = super::lookup_field_type(env.fhir_version, &start_type, first_field)?;
    if !env.version_pinned {
        for &other_ver in super::enabled_fhir_versions() {
            if other_ver == env.fhir_version {
                continue;
            }
            if let Some((_, other_is_array)) =
                super::lookup_field_type(other_ver, &start_type, first_field)
                && other_is_array != is_array
            {
                return None;
            }
        }
    }
    Some(is_array)
}

fn lower_indexer(
    base: &Expression,
    idx: &Expression,
    env: &mut CompileEnv,
) -> Result<SqlExpr, SofError> {
    let base_sql = lower_expression(base, env)?;
    let idx_n = match idx {
        Expression::Term(Term::Literal(Literal::Integer(n))) => *n,
        // `%name_index` — must resolve to an integer-typed constant. The
        // index is inlined at compile time (SQL JSON path syntax doesn't
        // bind parameters inside the path braces).
        Expression::Term(Term::ExternalConstant(name)) => {
            match env.constants.get(name).map(|c| c.value.clone()) {
                Some(LitValue::Int(n)) => n,
                Some(other) => {
                    return Err(SofError::Uncompilable {
                        reason: format!(
                            "constant '%{name}' used as array index must be an integer (got {other:?})"
                        ),
                    });
                }
                None => {
                    return Err(SofError::InvalidViewDefinition(format!(
                        "FHIRPath references undefined constant '%{name}' \
                         in array index position"
                    )));
                }
            }
        }
        _ => {
            return Err(SofError::Uncompilable {
                reason: "only integer-literal or %integer-constant index expressions are \
                         supported by the in-DB runner"
                    .to_string(),
            });
        }
    };
    extend_path(base_sql, PathStep::Index(idx_n), env)
}

/// Extends an existing path-valued expression with another step. Returns
/// `Uncompilable` if the base is not a path (e.g., a function-call result).
///
/// Supports two extra shapes used by chained-call lifts:
/// - `WhereScalar { projection, .. }` — appends the step to the inner
///   projection so `extension(url).value.ofType(Coding).code` keeps lifting
///   into the same scalar subquery.
///
/// When `step` is an [`PathStep::OfType`] following a [`PathStep::Field`],
/// the pair is collapsed to a single polymorphic-field step (e.g.
/// `value.ofType(Quantity)` → `valueQuantity`) iff the FHIR
/// `StructureDefinition`-derived [`super::lookup_field_type`] table
/// confirms the typed-variant field exists. Parent-context resolution walks
/// the existing path from `env.resource_type`; sub-scope paths (rooted at a
/// `where`/`forEach` iter alias) fall back to a parent-free scan via
/// [`super::field_exists_anywhere`].
fn extend_path(base: SqlExpr, step: PathStep, env: &CompileEnv) -> Result<SqlExpr, SofError> {
    if let PathStep::Field(name) = &step {
        check_plain_identifier(name, "member name")?;
    }
    match base {
        SqlExpr::JsonPath {
            root,
            mut path,
            first_is_array,
        } => {
            if root == RESOURCE_ROOT
                && path.0.is_empty()
                && matches!(&step, PathStep::Field(f) if f == "id")
            {
                return Ok(SqlExpr::ColRef(RESOURCE_ID_COLUMN.to_string()));
            }
            let mut next_first_is_array = first_is_array;
            if let PathStep::OfType(type_name) = &step
                && let Some(PathStep::Field(prev)) = path.0.last()
            {
                let variant = format!("{prev}{}", uppercase_first(type_name));
                if polymorphic_variant_exists(&root, &path, &variant, env) {
                    let last = path.0.len() - 1;
                    path.0[last] = PathStep::Field(variant);
                    if last == 0 {
                        next_first_is_array = resolve_first_is_array(&root, &path, env);
                    }
                    return Ok(SqlExpr::JsonPath {
                        root,
                        path,
                        first_is_array: next_first_is_array,
                    });
                }
            }
            let was_empty = path.0.is_empty();
            path.push(step);
            if was_empty {
                next_first_is_array = resolve_first_is_array(&root, &path, env);
            }
            Ok(SqlExpr::JsonPath {
                root,
                path,
                first_is_array: next_first_is_array,
            })
        }
        // Further navigation off root `id` (e.g. `id[0]`, `id.ofType(id)`)
        // falls back to the JSON path so indexers and type filters keep working.
        SqlExpr::ColRef(name) if name == RESOURCE_ID_COLUMN => {
            let mut path = JsonPath(vec![PathStep::Field("id".to_string())]);
            path.push(step);
            Ok(SqlExpr::JsonPath {
                root: RESOURCE_ROOT.to_string(),
                path,
                first_is_array: Some(false),
            })
        }
        SqlExpr::WhereScalar {
            focus,
            iter_alias,
            predicate,
            projection,
        } => {
            let new_projection = extend_path(*projection, step, env)?;
            Ok(SqlExpr::WhereScalar {
                focus,
                iter_alias,
                predicate,
                projection: Box::new(new_projection),
            })
        }
        other => Err(SofError::Uncompilable {
            reason: format!("cannot extend non-path expression {other:?} with a path step"),
        }),
    }
}

/// Rejects names that are not plain identifiers (`what` says which kind, for
/// the error message).
///
/// Member names become JSON keys inside SQL string literals, and type names
/// from `getReferenceKey(T)` become `LIKE` patterns. The FHIRPath parser
/// accepts backtick-delimited identifiers with arbitrary characters
/// (`` `a'b` ``, `` `x.y` ``, `` `a"b` ``), none of which is a real FHIR element
/// or type name, and the two backends disagree about how such keys would be
/// addressed in a JSON path. Rather than guess, the in-DB runner refuses them;
/// the dialect layer additionally escapes whatever it is given, as a backstop.
fn check_plain_identifier(name: &str, what: &str) -> Result<(), SofError> {
    if is_plain_member_name(name) {
        return Ok(());
    }
    Err(SofError::Uncompilable {
        reason: format!(
            "{what} {name:?} is not supported by the in-DB runner: only plain \
             identifiers ([A-Za-z_][A-Za-z0-9_]*) can be used"
        ),
    })
}

/// Returns true when the FHIR field `variant` (e.g. `valueQuantity`) exists
/// as a typed-variant of the polymorphic field that's the last segment in
/// `path`. Resource-rooted paths consult the FIELD_TYPES table at the exact
/// `(parent, variant)` pair; sub-scope paths scan for the variant name
/// anywhere in the table.
fn polymorphic_variant_exists(
    root: &str,
    path: &JsonPath,
    variant: &str,
    env: &CompileEnv,
) -> bool {
    match parent_type_of_last_field(root, path, env) {
        Some(parent) => super::lookup_field_type(env.fhir_version, &parent, variant).is_some(),
        None => super::field_exists_anywhere(env.fhir_version, variant),
    }
}

/// Walks `path` from `env.resource_type` through the FIELD_TYPES table to
/// determine the FHIR parent type of the last [`PathStep::Field`]. Returns
/// `None` when the path's root isn't the resource document, the resource
/// type is unset, or any intermediate segment can't be resolved (unknown
/// field, type-filter step, etc.).
fn parent_type_of_last_field(root: &str, path: &JsonPath, env: &CompileEnv) -> Option<String> {
    if root != RESOURCE_ROOT || env.resource_type.is_empty() {
        return None;
    }
    let last_field_pos = path
        .0
        .iter()
        .rposition(|s| matches!(s, PathStep::Field(_)))?;
    let mut parent = env.resource_type.clone();
    for step in &path.0[..last_field_pos] {
        match step {
            PathStep::Field(name) => {
                let (ty, _) = super::lookup_field_type(env.fhir_version, &parent, name)?;
                parent = ty.to_string();
            }
            // Indexing into a collection returns an element of the same type.
            PathStep::Index(_) => {}
            // A surviving `OfType` step means the previous polymorphic-rewrite
            // attempt didn't fire — treat the step as a type cast and adopt
            // the casted type as the new parent.
            PathStep::OfType(t) => parent = t.clone(),
            PathStep::TypeFilter(_) => return None,
        }
    }
    Some(parent)
}

/// FHIR type of the element a SQL `root` points at: the resource itself for
/// [`RESOURCE_ROOT`], or the registered type of a `forEach` / `repeat` focus.
pub(super) fn focus_fhir_type(root: &str, env: &CompileEnv) -> Option<String> {
    if root == RESOURCE_ROOT {
        (!env.resource_type.is_empty()).then(|| env.resource_type.clone())
    } else {
        env.focus_types.get(root).cloned()
    }
}

/// Walks `path` from the focus `root` through the FIELD_TYPES table and
/// returns the FHIR type of the element the whole path lands on (e.g. `code`
/// for `code.coding[0].code` on `Condition`), plus whether the last field step
/// is repeating. `None` when the root's type is unknown or any step can't be
/// resolved.
pub(super) fn walk_fhir_type(
    root: &str,
    path: &JsonPath,
    env: &CompileEnv,
) -> Option<(String, bool)> {
    walk_fhir_type_from(&focus_fhir_type(root, env)?, path, env)
}

/// [`walk_fhir_type`] starting from a known FHIR type under an explicit FHIR
/// version.
pub(super) fn walk_fhir_type_for_version(
    start_type: &str,
    path: &JsonPath,
    version: FhirVersion,
) -> Option<(String, bool)> {
    let mut current = start_type.to_string();
    let mut last_is_array = false;
    for step in &path.0 {
        match step {
            PathStep::Field(name) => {
                let (ty, is_array) = super::lookup_field_type(version, &current, name)?;
                current = ty.to_string();
                last_is_array = is_array;
            }
            PathStep::Index(_) => {}
            PathStep::OfType(t) => current = t.clone(),
            PathStep::TypeFilter(_) => return None,
        }
    }
    Some((current, last_is_array))
}

/// [`walk_fhir_type`] starting from a known FHIR type instead of a focus.
pub(super) fn walk_fhir_type_from(
    start_type: &str,
    path: &JsonPath,
    env: &CompileEnv,
) -> Option<(String, bool)> {
    walk_fhir_type_for_version(start_type, path, env.fhir_version)
}

/// Returns `true` when stepping `path` from `start_type` could land on a
/// different FHIR element type in another compiled FHIR version while
/// `!env.version_pinned`.
pub(super) fn is_type_path_version_ambiguous(
    start_type: &str,
    path: &JsonPath,
    resolved_ty: &str,
    env: &CompileEnv,
) -> bool {
    if env.version_pinned {
        return false;
    }
    let first_field = path.0.iter().find_map(|s| match s {
        PathStep::Field(name) => Some(name.as_str()),
        _ => None,
    });
    for &other_ver in super::enabled_fhir_versions() {
        if other_ver == env.fhir_version {
            continue;
        }
        if let Some(first) = first_field
            && super::lookup_field_type(other_ver, start_type, first).is_none()
        {
            continue;
        }
        match walk_fhir_type_for_version(start_type, path, other_ver) {
            Some((other_ty, _)) if other_ty == resolved_ty => {}
            _ => return true,
        }
    }
    false
}

/// Returns `true` when stepping `path` from `parent_focus` could land on a
/// different FHIR element type in another compiled FHIR version while
/// `!env.version_pinned`.
pub(super) fn is_focus_path_version_ambiguous(
    parent_focus: &str,
    path: &JsonPath,
    resolved_ty: &str,
    env: &CompileEnv,
) -> bool {
    if env.version_pinned {
        return false;
    }
    if env.focus_version_ambiguous.contains(parent_focus) {
        return true;
    }
    let Some(start_type) = focus_fhir_type(parent_focus, env) else {
        return false;
    };
    is_type_path_version_ambiguous(&start_type, path, resolved_ty, env)
}

/// Registers `focus_alias` in `env.focus_types` (and `env.focus_version_ambiguous`
/// when cross-version element types disagree on an unpinned scan).
pub(super) fn register_focus_from_path(
    focus_alias: &str,
    parent_focus: &str,
    path: &JsonPath,
    env: &mut CompileEnv,
) -> Option<(String, bool)> {
    let (ty, is_array) = walk_fhir_type(parent_focus, path, env)?;
    let ambiguous = is_focus_path_version_ambiguous(parent_focus, path, &ty, env);
    env.focus_types.insert(focus_alias.to_string(), ty.clone());
    if ambiguous {
        env.focus_version_ambiguous.insert(focus_alias.to_string());
    } else {
        env.focus_version_ambiguous.remove(focus_alias);
    }
    Some((ty, is_array))
}

struct SavedFocus {
    alias: String,
    prev_type: Option<String>,
    prev_ambiguous: bool,
}

fn push_scoped_focus_from_path(
    focus_alias: &str,
    parent_focus: &str,
    path: &JsonPath,
    env: &mut CompileEnv,
) -> SavedFocus {
    let prev_type = env.focus_types.get(focus_alias).cloned();
    let prev_ambiguous = env.focus_version_ambiguous.contains(focus_alias);
    if register_focus_from_path(focus_alias, parent_focus, path, env).is_none() {
        env.focus_types.remove(focus_alias);
        if !env.version_pinned && env.focus_version_ambiguous.contains(parent_focus) {
            env.focus_version_ambiguous.insert(focus_alias.to_string());
        } else {
            env.focus_version_ambiguous.remove(focus_alias);
        }
    }
    SavedFocus {
        alias: focus_alias.to_string(),
        prev_type,
        prev_ambiguous,
    }
}

fn restore_scoped_focus(saved: SavedFocus, env: &mut CompileEnv) {
    match saved.prev_type {
        Some(v) => {
            env.focus_types.insert(saved.alias.clone(), v);
        }
        None => {
            env.focus_types.remove(&saved.alias);
        }
    }
    if saved.prev_ambiguous {
        env.focus_version_ambiguous.insert(saved.alias);
    } else {
        env.focus_version_ambiguous.remove(&saved.alias);
    }
}

/// FHIR type of the value a column path reads, or `None` when it can't be
/// resolved *or* when the last field repeats: the SQL then yields the whole
/// array as JSON text (the lowering only indexes the first field, and drops
/// a trailing `.first()` index), which must not be decoded as a scalar.
pub(super) fn fhir_type_of_path(root: &str, path: &JsonPath, env: &CompileEnv) -> Option<String> {
    match walk_fhir_type(root, path, env)? {
        (_, true) => None,
        (ty, false) => Some(ty),
    }
}

fn uppercase_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

// ============================================================================
// Function calls
// ============================================================================

fn lower_function_call(
    focus: &SqlExpr,
    name: &str,
    args: &[Expression],
    env: &mut CompileEnv,
) -> Result<SqlExpr, SofError> {
    match name {
        "exists" if args.is_empty() => Ok(SqlExpr::UnaryOp {
            op: UnaryOp::IsNotNull,
            inner: Box::new(focus.clone()),
        }),
        "empty" if args.is_empty() => Ok(SqlExpr::UnaryOp {
            op: UnaryOp::IsNull,
            inner: Box::new(focus.clone()),
        }),
        "not" if args.is_empty() => Ok(SqlExpr::UnaryOp {
            op: UnaryOp::Not,
            inner: Box::new(focus.clone()),
        }),
        "first" if args.is_empty() => {
            // `path.first()` — append `[0]` to the focus's JsonPath so
            // subsequent navigation reads the first element. For scalar
            // (non-array) values, `[0]` returns NULL in SQLite/PG; the
            // emitter wraps multi-Field column paths with a `coalesce`
            // fallback to plain navigation, so common cases still work.
            match focus {
                SqlExpr::JsonPath {
                    root,
                    path,
                    first_is_array,
                } => {
                    let mut new_path = path.clone();
                    new_path.push(PathStep::Index(0));
                    Ok(SqlExpr::JsonPath {
                        root: root.clone(),
                        path: new_path,
                        first_is_array: *first_is_array,
                    })
                }
                _ => Ok(focus.clone()),
            }
        }
        "last" if args.is_empty() => {
            // Without knowing the array length at compile time, last()
            // requires a runtime aggregate. Defer to a future stage; for now
            // treat as identity so scalar/singleton-array cases work.
            Ok(focus.clone())
        }
        "iif" if (args.len() == 2 || args.len() == 3) => {
            let cond = lower_expression(&args[0], env)?;
            let then_expr = lower_expression(&args[1], env)?;
            let else_expr = if args.len() == 3 {
                Some(Box::new(lower_expression(&args[2], env)?))
            } else {
                None
            };
            Ok(SqlExpr::Case {
                arms: vec![(cond, then_expr)],
                else_: else_expr,
            })
        }
        "ofType" if args.len() == 1 => {
            let ty = type_name_from_arg(&args[0])?;
            extend_path(focus.clone(), PathStep::OfType(ty), env)
        }
        "getResourceKey" if args.is_empty() => {
            // Per SoF v2: returns the resource's id. On the resource itself
            // that is the `id` column, which storage keeps equal to the
            // document's `id` and which needs no JSON parse; elsewhere
            // navigate `id` off the focus.
            if matches!(focus, SqlExpr::JsonPath { root, path, .. } if root == RESOURCE_ROOT && path.0.is_empty())
            {
                return Ok(SqlExpr::ColRef(RESOURCE_ID_COLUMN.to_string()));
            }
            extend_path(focus.clone(), PathStep::Field("id".to_string()), env)
        }
        "getReferenceKey" if args.is_empty() => {
            // `Reference.reference` looks like `Type/id`; extract the id —
            // the substring after the LAST `/`. The dialect-specific SQL for
            // that tail comes from `Dialect::last_path_segment`.
            let reference =
                extend_path(focus.clone(), PathStep::Field("reference".to_string()), env)?;
            Ok(SqlExpr::ReferenceKey {
                reference: Box::new(reference),
                expected_type: None,
            })
        }
        "getReferenceKey" if args.len() == 1 => {
            let expected = type_name_from_arg(&args[0])?;
            let reference =
                extend_path(focus.clone(), PathStep::Field("reference".to_string()), env)?;
            Ok(SqlExpr::ReferenceKey {
                reference: Box::new(reference),
                expected_type: Some(expected),
            })
        }
        "count" if args.is_empty() => {
            // For a scalar focus, count is `1` when present and `0` when
            // empty. Multi-element collection focuses (e.g. inside chained
            // `where()` lateral subqueries) lower to a count subquery in
            // stage 5; the conformance corpus uses `.count()` mostly on
            // scalar paths.
            Ok(SqlExpr::Case {
                arms: vec![(
                    SqlExpr::UnaryOp {
                        op: UnaryOp::IsNotNull,
                        inner: Box::new(focus.clone()),
                    },
                    SqlExpr::Lit(LitValue::Int(1)),
                )],
                else_: Some(Box::new(SqlExpr::Lit(LitValue::Int(0)))),
            })
        }
        "join" if args.len() <= 1 => match focus {
            // `<path>.join(sep)` relative to the current focus (`line.join`
            // inside `forEach: "address"`): the `<base>.<field>` shape was
            // already lifted by `try_lower_join_aggregate`, so here the path
            // itself is the collection whose elements are joined.
            SqlExpr::JsonPath { path, .. } if !path.is_empty() => {
                let separator = match args.first() {
                    None => String::new(),
                    Some(Expression::Term(Term::Literal(Literal::String(s)))) => s.clone(),
                    Some(other) => {
                        return Err(SofError::Uncompilable {
                            reason: format!(
                                "join() separator must be a string literal (got {other:?})"
                            ),
                        });
                    }
                };
                let outer_alias = format!("ja{}", env.next_where_alias);
                env.next_where_alias += 1;
                Ok(SqlExpr::JoinAggregate {
                    outer_focus: Box::new(focus.clone()),
                    outer_alias,
                    inner_field: None,
                    inner_alias: String::new(),
                    separator,
                })
            }
            // Scalar focus (`$this`, a where()-lifted scalar): `join(sep)` is
            // identity — the lone value is its own join result.
            _ => Ok(focus.clone()),
        },
        "extension" if args.len() == 1 => {
            // `<focus>.extension(<url>)` — sugar for filtered-extension
            // navigation. Lifts to a WhereScalar over the focus's
            // `.extension` array, projecting the matched element. Used
            // when followed by further navigation (`.value.ofType(...)`)
            // or chained as `extension(...).extension(...)`.
            let alias = format!("w{}", env.next_where_alias);
            env.next_where_alias += 1;
            let ext_focus =
                extend_path(focus.clone(), PathStep::Field("extension".to_string()), env)?;
            let prev_root = env.root_alias.clone();
            env.root_alias = format!("{alias}.value");
            let url_path = SqlExpr::JsonPath {
                root: env.root_alias.clone(),
                path: super::ir::JsonPath(vec![PathStep::Field("url".to_string())]),
                first_is_array: Some(false),
            };
            let url_arg = lower_expression(&args[0], env);
            let projection = SqlExpr::JsonPath {
                root: env.root_alias.clone(),
                path: super::ir::JsonPath::new(),
                first_is_array: None,
            };
            env.root_alias = prev_root;
            let url_arg = url_arg?;
            Ok(SqlExpr::WhereScalar {
                focus: Box::new(ext_focus),
                iter_alias: alias,
                predicate: Box::new(SqlExpr::BinOp {
                    op: BinOp::Eq,
                    lhs: Box::new(url_path),
                    rhs: Box::new(url_arg),
                }),
                projection: Box::new(projection),
            })
        }
        "lowBoundary" if args.is_empty() => Ok(SqlExpr::Boundary {
            side: BoundarySide::Low,
            kind: boundary_kind_from_hint(env)?,
            source: Box::new(focus.clone()),
        }),
        "highBoundary" if args.is_empty() => Ok(SqlExpr::Boundary {
            side: BoundarySide::High,
            kind: boundary_kind_from_hint(env)?,
            source: Box::new(focus.clone()),
        }),
        // Stage 5+ adds the rest (where(crit), select(expr), exists(crit),
        // extension(), boundary fns).
        other => Err(SofError::Uncompilable {
            reason: format!(
                "FHIRPath function {other}({}) is not yet supported by the in-DB runner",
                args.len()
            ),
        }),
    }
}

/// Extracts the type name from a single-argument `ofType(T)` call. The parser
/// allows `T` to be parsed as a member-access term (the simplest shape) or a
/// type literal.
fn type_name_from_arg(arg: &Expression) -> Result<String, SofError> {
    match arg {
        Expression::Term(Term::Invocation(Invocation::Member(name))) => {
            check_plain_identifier(name, "type name")?;
            Ok(name.clone())
        }
        _ => Err(SofError::Uncompilable {
            reason: format!("ofType() argument must be a bare type identifier (got {arg:?})"),
        }),
    }
}

/// Picks the [`BoundaryKind`] for the current column based on its declared
/// `column.type`. Required because the FHIRPath compiler can't reliably
/// infer the source's value type after the polymorphic-field rewrite has
/// collapsed `value.ofType(X)` into `valueX`.
fn boundary_kind_from_hint(env: &CompileEnv) -> Result<BoundaryKind, SofError> {
    match env.column_type_hint.as_deref() {
        Some("decimal") | Some("integer") | Some("positiveInt") | Some("unsignedInt") => {
            Ok(BoundaryKind::Decimal)
        }
        Some("date") => Ok(BoundaryKind::Date),
        Some("dateTime") | Some("instant") => Ok(BoundaryKind::DateTime),
        Some("time") => Ok(BoundaryKind::Time),
        Some(other) => Err(SofError::Uncompilable {
            reason: format!(
                "lowBoundary()/highBoundary() requires a column.type of decimal/date/dateTime/time \
                 to disambiguate the source value type (got '{other}')"
            ),
        }),
        None => Err(SofError::Uncompilable {
            reason: "lowBoundary()/highBoundary() requires the enclosing column to declare a \
                     `type` so the compiler can pick decimal vs. date/dateTime/time semantics"
                .to_string(),
        }),
    }
}

/// Resolves a `%name` external-constant reference to a typed
/// [`SqlExpr::Param`].
///
/// Each constant is bound to a single SQL parameter slot on first reference
/// and reused on subsequent references in the same compilation. The runner
/// receives the resolved values via [`CompileEnv::param_bindings`].
fn resolve_external_constant(name: &str, env: &mut CompileEnv) -> Result<SqlExpr, SofError> {
    // `%rowIndex` is a reserved environment variable, not a declared constant.
    // Its value depends on the enclosing iteration scope, which we capture here
    // from the current focus alias (`<alias>.value` for forEach, `<alias>.node`
    // for repeat, the resource root otherwise).
    if name == "rowIndex" {
        let scope = if let Some(alias) = env.root_alias.strip_suffix(".value") {
            RowIndexScope::ForEach(alias.to_string())
        } else if let Some(alias) = env.root_alias.strip_suffix(".node") {
            RowIndexScope::Repeat(alias.to_string())
        } else {
            RowIndexScope::Top
        };
        return Ok(SqlExpr::RowIndex(scope));
    }
    let constant = env.constants.get(name).cloned().ok_or_else(|| {
        SofError::InvalidViewDefinition(format!(
            "FHIRPath references undefined constant '%{name}' (not declared in ViewDefinition.constant[])"
        ))
    })?;
    if let Some(idx) = constant.bound_to {
        return Ok(SqlExpr::Param(idx));
    }
    let idx = env.next_param;
    env.next_param += 1;
    env.param_bindings.push(constant.value.clone());
    if let Some(slot) = env.constants.get_mut(name) {
        slot.bound_to = Some(idx);
    }
    Ok(SqlExpr::Param(idx))
}

fn lower_type_op(
    expr: &Expression,
    op: &str,
    ts: &TypeSpecifier,
    env: &mut CompileEnv,
) -> Result<SqlExpr, SofError> {
    let TypeSpecifier::QualifiedIdentifier(a, b) = ts;
    let type_name = match b {
        Some(t) => t.clone(),
        None => a.clone(),
    };
    let base = lower_expression(expr, env)?;
    match op {
        "is" => {
            // For the conformance subset, `x is T` reduces to "x has the
            // appropriate JSON type" — full implementation lands in stage 4.
            let _ = base;
            let _ = type_name;
            Err(SofError::Uncompilable {
                reason: "'is' operator is not yet implemented in the in-DB runner".to_string(),
            })
        }
        "as" => extend_path(base, PathStep::OfType(type_name), env),
        other => Err(SofError::Uncompilable {
            reason: format!("unsupported type operator '{other}'"),
        }),
    }
}

fn is_boundary_function(name: &str) -> bool {
    name == "lowBoundary" || name == "highBoundary"
}

/// Returns true if the parsed FHIRPath `expr` calls `lowBoundary()` or
/// `highBoundary()` anywhere in its AST. Each boundary lowers to an
/// expression that repeats its operand several times, so one applied to
/// another multiplies the emitted query at every level.
fn ast_calls_boundary(expr: &Expression) -> bool {
    match expr {
        Expression::Term(term) => match term {
            Term::Invocation(inv) => invocation_calls_boundary(inv),
            Term::Parenthesized(inner) => ast_calls_boundary(inner),
            Term::ExternalConstant(_) | Term::Literal(_) => false,
        },
        Expression::Invocation(base, inv) => {
            ast_calls_boundary(base) || invocation_calls_boundary(inv)
        }
        Expression::Polarity(_, inner)
        | Expression::Type(inner, _, _)
        | Expression::Lambda(_, inner) => ast_calls_boundary(inner),
        Expression::Indexer(a, b)
        | Expression::Multiplicative(a, _, b)
        | Expression::Additive(a, _, b)
        | Expression::Union(a, b)
        | Expression::Inequality(a, _, b)
        | Expression::Equality(a, _, b)
        | Expression::Membership(a, _, b)
        | Expression::And(a, b)
        | Expression::Or(a, _, b)
        | Expression::Implies(a, b) => ast_calls_boundary(a) || ast_calls_boundary(b),
        Expression::InstanceSelector(_, fields) => {
            fields.iter().any(|(_, val)| ast_calls_boundary(val))
        }
    }
}

fn invocation_calls_boundary(inv: &Invocation) -> bool {
    match inv {
        Invocation::Function(name, args) => {
            is_boundary_function(name) || args.iter().any(ast_calls_boundary)
        }
        Invocation::Member(_) | Invocation::This | Invocation::Index | Invocation::Total => false,
    }
}

/// Returns true if the parsed FHIRPath `expr` references the `%rowIndex`
/// environment variable anywhere in its AST.
pub(super) fn ast_reads_row_index(expr: &Expression) -> bool {
    match expr {
        Expression::Term(term) => match term {
            Term::ExternalConstant(name) => name == "rowIndex",
            Term::Invocation(inv) => invocation_reads_row_index(inv),
            Term::Parenthesized(inner) => ast_reads_row_index(inner),
            Term::Literal(_) => false,
        },
        Expression::Invocation(base, inv) => {
            ast_reads_row_index(base) || invocation_reads_row_index(inv)
        }
        Expression::Polarity(_, inner)
        | Expression::Type(inner, _, _)
        | Expression::Lambda(_, inner) => ast_reads_row_index(inner),
        Expression::Indexer(a, b)
        | Expression::Multiplicative(a, _, b)
        | Expression::Additive(a, _, b)
        | Expression::Union(a, b)
        | Expression::Inequality(a, _, b)
        | Expression::Equality(a, _, b)
        | Expression::Membership(a, _, b)
        | Expression::And(a, b)
        | Expression::Or(a, _, b)
        | Expression::Implies(a, b) => ast_reads_row_index(a) || ast_reads_row_index(b),
        Expression::InstanceSelector(_, fields) => {
            fields.iter().any(|(_, val)| ast_reads_row_index(val))
        }
    }
}

fn invocation_reads_row_index(inv: &Invocation) -> bool {
    match inv {
        Invocation::Function(_, args) => args.iter().any(ast_reads_row_index),
        Invocation::Member(_) | Invocation::This | Invocation::Index | Invocation::Total => false,
    }
}

/// Returns true if the FHIRPath source string `src` references `%rowIndex`
/// (including delimited or quoted forms such as `` %`rowIndex` ``).
///
/// Fast-paths strings containing no `%` byte. Returns `true` conservatively if
/// parsing fails so invalid expressions keep the unfused compile path and error
/// identically to base.
pub(super) fn fhirpath_reads_row_index(src: &str) -> bool {
    if !src.contains('%') {
        return false;
    }
    match parse_expression(src.trim()) {
        Ok(ast) => ast_reads_row_index(&ast),
        Err(_) => true,
    }
}

// JsonType is consumed by later stages (TypeFilter / has_json_type lowering).
const _: Option<JsonType> = None;
// SqlType is consumed by Cast lowering in column type projection.
const _: Option<SqlType> = None;
