//! VCL AST → `ValueSet` translation.
//!
//! The translator is the gate between the parser and the backends: it only
//! emits compose shapes that both the SQLite and the PostgreSQL backend
//! evaluate correctly, and rejects everything else (the backends turn an
//! unknown filter operator into an empty set without an error).
//!
//! ## Mapping
//!
//! | VCL | `compose` |
//! |-----|-----------|
//! | `;` | several `include` entries |
//! | `,` over filters of one system | one `include` with several `filter`s |
//! | `,` / `;` over plain codes | one `include` with `concept[]` |
//! | `A-B` | `exclude` |
//! | `^(vs)` | `include.valueSet` (an intersection with the rest of the include) |
//! | `(sys)*` | an `include` with only `system` |
//! | `(sys)(…)` | the system is distributed to the inner terms without one |
//! | `=`, `<<`, `~<<`, `<`, `<!`, `>>`, `/`, `^{…}`, `~^{…}` | `=`, `is-a`, `is-not-a`, `descendent-of`, `child-of`, `generalizes`, `regex`, `in`, `not-in` |
//!
//! `concept=X` and `concept^{X,Y}` become `concept[]` (the backends evaluate
//! `=` and `in` against concept properties, not against the code).
//!
//! An `include` never carries both `concept[]` and `filter[]`: SQLite ignores
//! the former and PostgreSQL intersects them. Groups that cannot be flattened
//! (an AND over unions, an exclusion nested inside another expression, a code
//! list combined with a filter) are hoisted into `contained` ValueSets named
//! `vcl-N` and referenced as `#vcl-N`. The backends stop resolving references
//! at depth 4, so more than [`MAX_REF_DEPTH`] levels of hoisting are rejected.
//!
//! ## Limits
//!
//! The expression comes from an unauthenticated client, so the translation work
//! and the number of entries, groups and references produced are bounded.
//!
//! An intersection is distributed over unions while the product has at most
//! `MAX_CROSS_PRODUCT` includes and the products of the whole expression copy
//! at most `MAX_COPIED_ITEMS` items, long ones counting several times; both are
//! checked before a product is built. An `include` merged from several `,`
//! operands carries at most `MAX_CLAUSE_TERMS` filters plus `valueSet`
//! references. Past any of these
//! the intersection is not rejected: it becomes a list of `valueSet`
//! references, where runs of operands that fit in one `include` share a
//! contained group. Codes and filters without a code system take the only one
//! that the other operands name, if one of those lies wholly in it; otherwise
//! they are rejected for the lack of one.
//!
//! The produced ValueSet is rejected when it, counting the contained groups,
//! has more than `MAX_COMPOSE_ENTRIES` includes and excludes, more than
//! `MAX_CONTAINED_GROUPS` contained groups, or more than
//! `MAX_VALUE_SET_REFERENCES` references to other value sets.
//!
//! ## Errors
//!
//! Malformed or incomplete expressions (no code system) are
//! [`HtsError::VsInvalid`] (400); constructs HTS cannot evaluate (`!!<`, `?`,
//! `of`, `p^URI`, nested filter lists, `concept~^{…}`, hierarchy operators on
//! properties other than `concept`) are [`HtsError::NotSupported`] (501).
//! Both carry the 1-based column of the construct.
//!
//! ## Deviation from the reference parsers
//!
//! `,` between plain codes
//! (`(sys)(A,B)`) is a union, as in the published test cases; any other `,` is
//! an intersection.

use std::collections::HashMap;

use indexmap::{IndexMap, IndexSet};
use serde_json::{Map, Value, json};

use super::parser::{Expr, ExprKind, Filter, FilterOp, FilterValue, UriRef};
use crate::error::HtsError;

/// Deepest chain of `#vcl-N` references the translator will emit. The backends
/// silently skip references at depth 4 and beyond.
pub const MAX_REF_DEPTH: usize = 3;

/// Most includes a flattened intersection may produce before the translator
/// falls back to contained groups.
const MAX_CROSS_PRODUCT: usize = 64;

/// Most items (clauses and their codes, filters and references) that
/// flattening may copy in one expression before the translator falls back to
/// contained groups.
const MAX_COPIED_ITEMS: usize = 10_000;

/// Most filters plus `valueSet` references in one `include` merged from
/// several `,` operands.
const MAX_CLAUSE_TERMS: usize = 64;

/// Bytes of text that count as one item against [`MAX_COPIED_ITEMS`]. A value
/// set reference, a code or a filter value can be nearly as long as the whole
/// expression, so counting it once would allow megabytes of copies.
const COPIED_ITEM_BYTES: usize = 128;

/// Most `include` plus `exclude` entries in the produced ValueSet, contained
/// groups included.
const MAX_COMPOSE_ENTRIES: usize = 1000;

/// Most contained groups (`#vcl-N`) in the produced ValueSet.
const MAX_CONTAINED_GROUPS: usize = 64;

/// Most `valueSet` references in the produced ValueSet, contained groups
/// included and `#vcl-N` references excluded.
const MAX_VALUE_SET_REFERENCES: usize = 256;

fn invalid(pos: usize, message: impl std::fmt::Display) -> HtsError {
    HtsError::VsInvalid(format!(
        "Invalid VCL expression at position {pos}: {message}"
    ))
}

fn unsupported(pos: usize, what: impl std::fmt::Display) -> HtsError {
    HtsError::NotSupported(format!(
        "VCL construct not supported at position {pos}: {what}"
    ))
}

fn too_large(pos: usize, limit: usize, what: &str) -> HtsError {
    invalid(
        pos,
        format!("the value set is too large to evaluate (more than {limit} {what})"),
    )
}

/// Translates `expr` into a synthetic `ValueSet` with `url` set to `url`.
pub fn to_value_set(expr: &Expr, url: &str) -> Result<Value, HtsError> {
    let mut t = Translator::default();
    let set = t.set(expr, None)?;
    let compose = t.compose_json(&set)?;
    let mut vs = Map::new();
    vs.insert("resourceType".into(), json!("ValueSet"));
    vs.insert("status".into(), json!("active"));
    vs.insert("url".into(), json!(url));
    vs.insert("compose".into(), compose);
    if !t.contained.is_empty() {
        vs.insert("contained".into(), Value::Array(t.contained));
    }
    Ok(Value::Object(vs))
}

// ── Intermediate form ─────────────────────────────────────────────────────────

/// Index of a code system in [`Translator::systems`]. Clauses carry this
/// instead of the URI, so distributing a system costs nothing per term.
type SystemId = usize;

/// One `include` / `exclude` entry before serialisation.
#[derive(Debug, Clone)]
struct Clause<'a> {
    pos: usize,
    system: Option<SystemId>,
    concepts: IndexSet<&'a str>,
    filters: Vec<Value>,
    /// Each reference with the position of the operand it comes from.
    value_sets: IndexMap<String, usize>,
    /// Levels of `#vcl-N` references below this clause.
    ref_depth: usize,
}

impl<'a> Clause<'a> {
    fn new(pos: usize, system: Option<SystemId>) -> Self {
        Self {
            pos,
            system,
            concepts: IndexSet::new(),
            filters: Vec::new(),
            value_sets: IndexMap::new(),
            ref_depth: 0,
        }
    }

    fn is_pure_concepts(&self) -> bool {
        !self.concepts.is_empty() && self.filters.is_empty() && self.value_sets.is_empty()
    }

    fn is_unrestricted(&self) -> bool {
        self.concepts.is_empty() && self.filters.is_empty() && self.value_sets.is_empty()
    }

    /// Whether the clause restricts an intersection by its references alone.
    /// True for a `*` without a system, which has none and restricts nothing.
    fn is_only_references(&self) -> bool {
        self.system.is_none() && self.concepts.is_empty() && self.filters.is_empty()
    }

    fn add_references(&mut self, other: &Clause<'a>) {
        for (reference, pos) in &other.value_sets {
            self.value_sets.entry(reference.clone()).or_insert(*pos);
        }
        self.ref_depth = self.ref_depth.max(other.ref_depth);
    }

    /// Narrows this clause to its intersection with `other`. Returns `false`
    /// and leaves the clause as it was when a single `include` cannot express
    /// that: different systems, a code list next to a filter or reference, no
    /// code in common, or more than [`MAX_CLAUSE_TERMS`] terms.
    fn try_and(&mut self, other: &Clause<'a>) -> bool {
        let new_references = other
            .value_sets
            .keys()
            .filter(|r| !self.value_sets.contains_key(*r))
            .count();
        let terms =
            self.filters.len() + other.filters.len() + self.value_sets.len() + new_references;
        if terms > MAX_CLAUSE_TERMS {
            return false;
        }
        if let (Some(a), Some(b)) = (self.system, other.system)
            && a != b
        {
            return false;
        }
        let codes_combine = match (self.concepts.is_empty(), other.concepts.is_empty()) {
            (true, true) => true,
            (false, true) => other.is_unrestricted(),
            (true, false) => self.is_unrestricted(),
            (false, false) => {
                self.is_pure_concepts()
                    && other.is_pure_concepts()
                    && self.concepts.iter().any(|c| other.concepts.contains(c))
            }
        };
        if !codes_combine {
            return false;
        }

        self.system = self.system.or(other.system);
        if self.concepts.is_empty() {
            self.concepts = other.concepts.clone();
        } else if !other.concepts.is_empty() {
            self.concepts.retain(|c| other.concepts.contains(c));
        }
        self.filters.extend(other.filters.iter().cloned());
        self.add_references(other);
        true
    }
}

/// A compose: the union of `includes` (never empty) minus the union of
/// `excludes`.
#[derive(Debug, Clone)]
struct Set<'a> {
    includes: Vec<Clause<'a>>,
    excludes: Vec<Clause<'a>>,
}

impl<'a> Set<'a> {
    fn union_of(includes: Vec<Clause<'a>>) -> Self {
        Self {
            includes,
            excludes: Vec::new(),
        }
    }

    fn single(clause: Clause<'a>) -> Self {
        Self::union_of(vec![clause])
    }

    fn max_ref_depth(&self) -> usize {
        self.includes
            .iter()
            .chain(&self.excludes)
            .map(|c| c.ref_depth)
            .max()
            .unwrap_or(0)
    }

    fn pos(&self) -> usize {
        self.includes.first().map_or(1, |c| c.pos)
    }
}

/// Folds pure code clauses of the same system into one clause.
fn merge_pure(clauses: Vec<Clause<'_>>) -> Vec<Clause<'_>> {
    let mut out: Vec<Clause<'_>> = Vec::with_capacity(clauses.len());
    // The index in `out` of each system's pure clause.
    let mut pure: HashMap<Option<SystemId>, usize> = HashMap::new();
    for c in clauses {
        if c.is_pure_concepts() {
            if let Some(&i) = pure.get(&c.system) {
                out[i].concepts.extend(c.concepts);
                continue;
            }
            pure.insert(c.system, out.len());
        }
        out.push(c);
    }
    out
}

/// Gives the operands of an intersection without a code system the only one
/// that the others name, when some operand lies wholly in it: a code is then
/// only in the intersection if it is in that system. Without this, whether such
/// an operand is accepted would depend on the group it falls into. Otherwise
/// the operands are left as they are, to be rejected for the lack of one.
fn inherit_single_system(ops: &mut [Set<'_>]) {
    let mut systems = ops
        .iter()
        .flat_map(|s| &s.includes)
        .filter_map(|c| c.system);
    let Some(system) = systems.next() else {
        return;
    };
    if systems.any(|other| other != system) {
        return;
    }
    // `(sys)a;^(vs)` also has the codes of the value set, of any system.
    let scoped = |s: &Set<'_>| s.includes.iter().all(|c| c.system == Some(system));
    if !ops.iter().any(scoped) {
        return;
    }
    for c in ops.iter_mut().flat_map(|s| &mut s.includes) {
        if c.system.is_none() && !c.is_only_references() {
            c.system = Some(system);
        }
    }
}

/// What copying `clauses` once costs against [`MAX_COPIED_ITEMS`].
fn copy_cost(clauses: &[Clause<'_>]) -> usize {
    clauses
        .iter()
        .map(|c| {
            let concepts = c.concepts.iter().map(|code| text_cost(code.len()));
            let filters = c.filters.iter().map(|f| text_cost(filter_text_len(f)));
            let references = c.value_sets.keys().map(|r| text_cost(r.len()));
            1 + concepts.chain(filters).chain(references).sum::<usize>()
        })
        .sum()
}

/// What copying one item with `len` bytes of text costs.
fn text_cost(len: usize) -> usize {
    len.div_ceil(COPIED_ITEM_BYTES).max(1)
}

/// Bytes of client text in a filter built by [`filter_json`].
fn filter_text_len(filter: &Value) -> usize {
    ["property", "value"]
        .iter()
        .filter_map(|key| filter[key].as_str())
        .map(str::len)
        .sum()
}

fn is_concept_property(property: &str) -> bool {
    property == "concept" || property == "code"
}

/// A code, optionally scoped to a system: the operands of a `,` that the
/// published test cases read as a union.
fn is_plain_code(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Code(_) => true,
        ExprKind::Scoped { expr, .. } => is_plain_code(expr),
        _ => false,
    }
}

fn uri_text(r: &UriRef) -> String {
    match &r.version {
        Some(v) => format!("{}|{v}", r.uri),
        None => r.uri.clone(),
    }
}

// ── Translator ────────────────────────────────────────────────────────────────

#[derive(Default)]
struct Translator<'a> {
    contained: Vec<Value>,
    /// The distinct code systems (URI and version), indexed by [`SystemId`].
    systems: IndexSet<(&'a str, Option<&'a str>)>,
    /// Items copied by [`Self::cross_product`], see [`MAX_COPIED_ITEMS`].
    copied: usize,
    /// Entries serialised, see [`MAX_COMPOSE_ENTRIES`].
    entries: usize,
    /// References serialised, see [`MAX_VALUE_SET_REFERENCES`].
    references: usize,
}

impl<'a> Translator<'a> {
    fn set(&mut self, expr: &'a Expr, sys: Option<SystemId>) -> Result<Set<'a>, HtsError> {
        match &expr.kind {
            ExprKind::All => Ok(Set::single(Clause::new(expr.pos, sys))),
            ExprKind::Code(code) => {
                let mut c = Clause::new(expr.pos, sys);
                c.concepts.insert(code);
                Ok(Set::single(c))
            }
            ExprKind::Filter(f) => Ok(Set::single(filter_clause(f, sys)?)),
            ExprKind::IncludeValueSet(r) => {
                let mut c = Clause::new(expr.pos, sys);
                c.value_sets.insert(uri_text(r), expr.pos);
                Ok(Set::single(c))
            }
            ExprKind::Scoped {
                system,
                expr: inner,
            } => {
                let (id, _) = self
                    .systems
                    .insert_full((system.uri.as_str(), system.version.as_deref()));
                self.set(inner, Some(id))
            }
            ExprKind::Disjunction(items) => {
                let sets = self.operands(items, sys)?;
                self.union(sets)
            }
            ExprKind::Conjunction(items) => {
                let sets = self.operands(items, sys)?;
                if items.iter().all(is_plain_code) {
                    self.union(sets)
                } else {
                    self.intersect(sets, expr.pos)
                }
            }
            ExprKind::Exclusion { left, right } => {
                let l = self.set(left, sys)?;
                let r = self.set(right, sys)?;
                Ok(Set {
                    includes: self.without_excludes(l)?.includes,
                    excludes: self.without_excludes(r)?.includes,
                })
            }
        }
    }

    fn operands(
        &mut self,
        items: &'a [Expr],
        sys: Option<SystemId>,
    ) -> Result<Vec<Set<'a>>, HtsError> {
        items.iter().map(|e| self.set(e, sys)).collect()
    }

    /// `set` itself, or a reference to it when it has excludes: those cannot
    /// be flattened into another expression (`(A-B);C` is not `A;C` minus `B`).
    fn without_excludes(&mut self, set: Set<'a>) -> Result<Set<'a>, HtsError> {
        if set.excludes.is_empty() {
            Ok(set)
        } else {
            Ok(Set::single(self.hoist(set)?))
        }
    }

    /// `A;B`: concatenated includes.
    fn union(&mut self, sets: Vec<Set<'a>>) -> Result<Set<'a>, HtsError> {
        let mut includes = Vec::with_capacity(sets.len());
        for s in sets {
            includes.extend(self.without_excludes(s)?.includes);
        }
        Ok(Set::union_of(merge_pure(includes)))
    }

    /// `A,B`: the intersection, distributed over unions when every pair of
    /// clauses combines into one `include`, otherwise as the intersection of
    /// hoisted groups.
    fn intersect(&mut self, sets: Vec<Set<'a>>, pos: usize) -> Result<Set<'a>, HtsError> {
        let mut ops = Vec::with_capacity(sets.len());
        for s in sets {
            ops.push(self.without_excludes(s)?);
        }
        if let Some(flat) = self.cross_product(&ops) {
            return Ok(Set::union_of(merge_pure(flat)));
        }
        inherit_single_system(&mut ops);

        let mut out = Clause::new(pos, None);
        // The run of single-include operands being folded into one group.
        let mut run: Option<Clause<'a>> = None;
        for mut s in ops {
            let single = if s.includes.len() == 1 {
                s.includes.pop()
            } else {
                None
            };
            match single {
                Some(c) if c.is_only_references() => out.add_references(&c),
                Some(c) => {
                    // `try_and` would give an operand without a system that
                    // of its neighbour.
                    if let Some(r) = &mut run
                        && r.system == c.system
                        && r.try_and(&c)
                    {
                        continue;
                    }
                    if let Some(done) = run.replace(c) {
                        out.add_references(&self.hoist(Set::single(done))?);
                    }
                }
                None => {
                    if let Some(done) = run.take() {
                        out.add_references(&self.hoist(Set::single(done))?);
                    }
                    out.add_references(&self.hoist(s)?);
                }
            }
        }
        if let Some(done) = run {
            out.add_references(&self.hoist(Set::single(done))?);
        }
        Ok(Set::single(out))
    }

    /// The intersection of `ops` as a union of merged clauses, or `None` when
    /// it is over a limit or a pair of clauses does not combine.
    fn cross_product(&mut self, ops: &[Set<'a>]) -> Option<Vec<Clause<'a>>> {
        let (first, rest) = ops.split_first()?;
        if first.includes.len() > MAX_CROSS_PRODUCT {
            return None;
        }
        let mut acc = first.includes.clone();
        for next in rest {
            let size = acc.len() * next.includes.len();
            if size > MAX_CROSS_PRODUCT {
                return None;
            }
            let (last, init) = next.includes.split_last()?;
            // Every clause is used once for free, so a 1 x 1 step costs nothing.
            self.copied += copy_cost(&acc) * init.len()
                + copy_cost(&next.includes) * acc.len().saturating_sub(1);
            if self.copied > MAX_COPIED_ITEMS {
                return None;
            }
            let mut out = Vec::with_capacity(size);
            for mut a in acc {
                for b in init {
                    let mut copy = a.clone();
                    if !copy.try_and(b) {
                        return None;
                    }
                    out.push(copy);
                }
                if !a.try_and(last) {
                    return None;
                }
                out.push(a);
            }
            acc = out;
        }
        Some(acc)
    }

    /// Moves a compose into `contained` and returns a clause that references
    /// it.
    fn hoist(&mut self, set: Set<'a>) -> Result<Clause<'a>, HtsError> {
        let pos = set.pos();
        if self.contained.len() >= MAX_CONTAINED_GROUPS {
            return Err(too_large(pos, MAX_CONTAINED_GROUPS, "contained groups"));
        }
        let ref_depth = set.max_ref_depth() + 1;
        if ref_depth > MAX_REF_DEPTH {
            return Err(invalid(
                pos,
                format!(
                    "expression is too deeply grouped to evaluate (more than {MAX_REF_DEPTH} levels of nested exclusions or intersections)"
                ),
            ));
        }
        let compose = self.compose_json(&set)?;
        let id = format!("vcl-{}", self.contained.len() + 1);
        let mut c = Clause::new(pos, None);
        c.value_sets.insert(format!("#{id}"), pos);
        c.ref_depth = ref_depth;
        self.contained.push(json!({
            "resourceType": "ValueSet",
            "id": id,
            "status": "active",
            "compose": compose,
        }));
        Ok(c)
    }

    // ── Serialisation ─────────────────────────────────────────────────────────

    fn compose_json(&mut self, set: &Set<'a>) -> Result<Value, HtsError> {
        let mut m = Map::new();
        m.insert("include".into(), self.entries_json(&set.includes)?);
        if !set.excludes.is_empty() {
            m.insert("exclude".into(), self.entries_json(&set.excludes)?);
        }
        Ok(Value::Object(m))
    }

    fn entries_json(&mut self, clauses: &[Clause<'a>]) -> Result<Value, HtsError> {
        let entries: Result<Vec<Value>, HtsError> =
            clauses.iter().map(|c| self.clause_json(c)).collect();
        entries.map(Value::Array)
    }

    fn clause_json(&mut self, c: &Clause<'a>) -> Result<Value, HtsError> {
        if c.system.is_none() && c.value_sets.is_empty() {
            return Err(invalid(
                c.pos,
                "a code system is required, e.g. '(http://snomed.info/sct)…'",
            ));
        }
        self.entries += 1;
        if self.entries > MAX_COMPOSE_ENTRIES {
            return Err(too_large(
                c.pos,
                MAX_COMPOSE_ENTRIES,
                "include and exclude entries",
            ));
        }
        for (reference, pos) in &c.value_sets {
            // A URI in an expression starts with a letter, so '#' is ours.
            if !reference.starts_with('#') {
                self.references += 1;
                if self.references > MAX_VALUE_SET_REFERENCES {
                    return Err(too_large(
                        *pos,
                        MAX_VALUE_SET_REFERENCES,
                        "valueSet references",
                    ));
                }
            }
        }

        let mut m = Map::new();
        if let Some(id) = c.system {
            let (uri, version) = self.systems[id];
            m.insert("system".into(), json!(uri));
            if let Some(v) = version.filter(|v| !v.is_empty()) {
                m.insert("version".into(), json!(v));
            }
        }
        if !c.concepts.is_empty() {
            let codes: Vec<Value> = c
                .concepts
                .iter()
                .map(|code| json!({ "code": code }))
                .collect();
            m.insert("concept".into(), Value::Array(codes));
        }
        if !c.filters.is_empty() {
            m.insert("filter".into(), Value::Array(c.filters.clone()));
        }
        if !c.value_sets.is_empty() {
            let references: Vec<&String> = c.value_sets.keys().collect();
            m.insert("valueSet".into(), json!(references));
        }
        Ok(Value::Object(m))
    }
}

// ── Filters ───────────────────────────────────────────────────────────────────

fn filter_json(property: &str, op: &str, value: &str) -> Value {
    json!({ "property": property, "op": op, "value": value })
}

fn filter_clause(f: &Filter, sys: Option<SystemId>) -> Result<Clause<'_>, HtsError> {
    let mut c = Clause::new(f.pos, sys);
    let concept_property = is_concept_property(&f.property);
    let hierarchy_op = match f.op {
        FilterOp::IsA => Some("is-a"),
        FilterOp::IsNotA => Some("is-not-a"),
        FilterOp::DescendantOf => Some("descendent-of"),
        FilterOp::ChildOf => Some("child-of"),
        FilterOp::Generalizes => Some("generalizes"),
        _ => None,
    };
    if let Some(op) = hierarchy_op {
        if !concept_property {
            return Err(unsupported(
                f.pos,
                format!(
                    "the '{op}' operator on property '{}' (only 'concept' is supported)",
                    f.property
                ),
            ));
        }
        let FilterValue::Code(code) = &f.value else {
            return Err(unsupported(
                f.pos,
                "a hierarchy operator without a single code",
            ));
        };
        c.filters.push(filter_json(&f.property, op, code));
        return Ok(c);
    }
    match (&f.op, &f.value) {
        (FilterOp::Eq, FilterValue::Code(code)) => {
            if concept_property {
                c.concepts.insert(code);
            } else {
                c.filters.push(filter_json(&f.property, "=", code));
            }
        }
        (FilterOp::Regex, FilterValue::Regex(pattern)) => {
            c.filters.push(filter_json(&f.property, "regex", pattern));
        }
        (FilterOp::In, FilterValue::CodeList(codes)) => {
            let codes = distinct_codes(f, codes)?;
            if concept_property {
                c.concepts = codes;
            } else {
                c.filters
                    .push(filter_json(&f.property, "in", &comma_separated(&codes)));
            }
        }
        (FilterOp::NotIn, FilterValue::CodeList(codes)) => {
            let codes = distinct_codes(f, codes)?;
            if concept_property {
                return Err(unsupported(f.pos, "'~^' on the 'concept' property"));
            }
            c.filters
                .push(filter_json(&f.property, "not-in", &comma_separated(&codes)));
        }
        (FilterOp::In | FilterOp::NotIn, FilterValue::Uri(_)) => {
            return Err(unsupported(
                f.pos,
                "a value set URI after '^' / '~^' in a property filter",
            ));
        }
        (FilterOp::In | FilterOp::NotIn, FilterValue::FilterList(_)) => {
            return Err(unsupported(f.pos, "a nested filter list after '^' / '~^'"));
        }
        (FilterOp::DescendantLeaf, _) => {
            return Err(unsupported(f.pos, "the '!!<' (descendent-leaf) operator"));
        }
        (FilterOp::Exists, _) => {
            return Err(unsupported(f.pos, "the '?' (exists) operator"));
        }
        (FilterOp::Of, _) => {
            return Err(unsupported(f.pos, "the 'of' operator ('{…}.property')"));
        }
        _ => return Err(unsupported(f.pos, "this filter form")),
    }
    Ok(c)
}

/// The codes of a `{…}` list without repeats. Lists are serialised
/// comma-separated, so a code containing a comma would be split by the
/// backends.
fn distinct_codes<'a>(f: &Filter, codes: &'a [String]) -> Result<IndexSet<&'a str>, HtsError> {
    if codes.iter().any(|c| c.contains(',')) {
        return Err(unsupported(
            f.pos,
            "a code containing ',' inside a '{…}' list",
        ));
    }
    Ok(codes.iter().map(String::as_str).collect())
}

fn comma_separated(codes: &IndexSet<&str>) -> String {
    codes.iter().copied().collect::<Vec<_>>().join(",")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vcl::parser::parse;

    const URL: &str = "http://fhir.org/VCL?v1=x";

    fn vs(expr: &str) -> Value {
        to_value_set(&parse(expr).unwrap(), URL).unwrap()
    }

    fn compose(expr: &str) -> Value {
        vs(expr)["compose"].clone()
    }

    fn err(expr: &str) -> HtsError {
        to_value_set(&parse(expr).unwrap(), URL).unwrap_err()
    }

    fn include_one(system: &str, member: (&str, Value)) -> Value {
        json!({ "include": [{ "system": system, member.0: member.1 }] })
    }

    #[test]
    fn value_set_envelope() {
        let v = vs("(http://s)A");
        assert_eq!(v["resourceType"], "ValueSet");
        assert_eq!(v["status"], "active");
        assert_eq!(v["url"], URL);
        assert!(v.get("contained").is_none());
    }

    #[test]
    fn code_becomes_concept() {
        assert_eq!(
            compose("(http://s)A"),
            include_one("http://s", ("concept", json!([{ "code": "A" }])))
        );
    }

    #[test]
    fn system_version_is_split() {
        assert_eq!(
            compose("(http://s|20210131)123"),
            json!({ "include": [{
                "system": "http://s",
                "version": "20210131",
                "concept": [{ "code": "123" }],
            }] })
        );
    }

    #[test]
    fn code_list_and_comma_over_codes_are_one_include() {
        let expected = include_one(
            "http://s",
            ("concept", json!([{ "code": "A" }, { "code": "B" }])),
        );
        assert_eq!(compose("(http://s)(A;B)"), expected);
        assert_eq!(compose("(http://s)(A,B)"), expected);
    }

    #[test]
    fn disjunction_makes_separate_includes() {
        assert_eq!(
            compose("(http://s)A;(http://t)B"),
            json!({ "include": [
                { "system": "http://s", "concept": [{ "code": "A" }] },
                { "system": "http://t", "concept": [{ "code": "B" }] },
            ] })
        );
    }

    #[test]
    fn conjunction_of_filters_shares_one_include() {
        assert_eq!(
            compose("(http://s)(a=1,b=2)"),
            include_one(
                "http://s",
                (
                    "filter",
                    json!([
                        { "property": "a", "op": "=", "value": "1" },
                        { "property": "b", "op": "=", "value": "2" },
                    ])
                )
            )
        );
    }

    #[test]
    fn conjunction_distributes_over_disjunction() {
        let c = compose("(http://s)(a=1;b=2),(http://s)(c=3;d=4)");
        assert_eq!(c["include"].as_array().unwrap().len(), 4);
        assert_eq!(c["include"][1]["filter"][0]["property"], "a");
        assert_eq!(c["include"][1]["filter"][1]["property"], "d");
    }

    #[test]
    fn exclusion_becomes_exclude() {
        assert_eq!(
            compose("(http://snomed.info/sct)<<404684003 - (http://snomed.info/sct)<<64572001"),
            json!({
                "include": [{
                    "system": "http://snomed.info/sct",
                    "filter": [{ "property": "concept", "op": "is-a", "value": "404684003" }],
                }],
                "exclude": [{
                    "system": "http://snomed.info/sct",
                    "filter": [{ "property": "concept", "op": "is-a", "value": "64572001" }],
                }],
            })
        );
    }

    #[test]
    fn system_is_distributed_into_exclusion() {
        let c = compose("(http://s)((A;B)-(C))");
        assert_eq!(c["include"][0]["system"], "http://s");
        assert_eq!(c["exclude"][0]["system"], "http://s");
        assert_eq!(c["exclude"][0]["concept"], json!([{ "code": "C" }]));
    }

    #[test]
    fn star_is_a_whole_system_include() {
        assert_eq!(
            compose("(http://snomed.info/sct)*"),
            json!({ "include": [{ "system": "http://snomed.info/sct" }] })
        );
    }

    #[test]
    fn value_set_inclusion() {
        assert_eq!(
            compose("^(http://hl7.org/fhir/ValueSet/example)"),
            json!({ "include": [{ "valueSet": ["http://hl7.org/fhir/ValueSet/example"] }] })
        );
        assert_eq!(
            compose("^(http://example.org/vs|1.0)")["include"][0]["valueSet"],
            json!(["http://example.org/vs|1.0"])
        );
    }

    #[test]
    fn value_set_inclusion_intersects_with_system_filter() {
        assert_eq!(
            compose("(http://s)(p=1,^(http://vs))"),
            json!({ "include": [{
                "system": "http://s",
                "filter": [{ "property": "p", "op": "=", "value": "1" }],
                "valueSet": ["http://vs"],
            }] })
        );
    }

    fn only_filter(expr: &str) -> Value {
        compose(expr)["include"][0]["filter"][0].clone()
    }

    #[test]
    fn property_equals() {
        assert_eq!(
            only_filter("(http://s)COMPONENT=LP15653-6"),
            json!({ "property": "COMPONENT", "op": "=", "value": "LP15653-6" })
        );
    }

    #[test]
    fn concept_equals_is_a_code() {
        assert_eq!(
            compose("(http://s)concept=X")["include"][0]["concept"],
            json!([{ "code": "X" }])
        );
    }

    #[test]
    fn is_a() {
        assert_eq!(
            only_filter("(http://s)concept<<5"),
            json!({ "property": "concept", "op": "is-a", "value": "5" })
        );
    }

    #[test]
    fn missing_property_defaults_to_concept() {
        assert_eq!(
            only_filter("(http://s)<<5"),
            json!({ "property": "concept", "op": "is-a", "value": "5" })
        );
    }

    #[test]
    fn is_not_a() {
        assert_eq!(
            only_filter("(http://s)concept~<<5"),
            json!({ "property": "concept", "op": "is-not-a", "value": "5" })
        );
    }

    #[test]
    fn descendant_of() {
        assert_eq!(
            only_filter("(http://s)concept<5"),
            json!({ "property": "concept", "op": "descendent-of", "value": "5" })
        );
    }

    #[test]
    fn child_of() {
        assert_eq!(
            only_filter("(http://s)concept<!5"),
            json!({ "property": "concept", "op": "child-of", "value": "5" })
        );
    }

    #[test]
    fn generalizes() {
        assert_eq!(
            only_filter("(http://s)concept>>5"),
            json!({ "property": "concept", "op": "generalizes", "value": "5" })
        );
    }

    #[test]
    fn regex() {
        assert_eq!(
            only_filter(r#"(http://s)COMPONENT/".*test.*""#),
            json!({ "property": "COMPONENT", "op": "regex", "value": ".*test.*" })
        );
    }

    #[test]
    fn in_list() {
        assert_eq!(
            only_filter("(http://s)parent^{a,b}"),
            json!({ "property": "parent", "op": "in", "value": "a,b" })
        );
        assert_eq!(
            only_filter("(http://s)parent^{a}"),
            json!({ "property": "parent", "op": "in", "value": "a" })
        );
    }

    #[test]
    fn concept_in_list_is_a_code_list() {
        assert_eq!(
            compose("(http://s)concept^{a,b}")["include"][0]["concept"],
            json!([{ "code": "a" }, { "code": "b" }])
        );
    }

    #[test]
    fn not_in_list() {
        assert_eq!(
            only_filter("(http://s)parent~^{a,b}"),
            json!({ "property": "parent", "op": "not-in", "value": "a,b" })
        );
    }

    #[test]
    fn code_filter_and_filter_group_hoists_into_contained() {
        let v = vs("(http://s)A,(http://s)p=1");
        assert_eq!(
            v["compose"],
            json!({ "include": [{ "valueSet": ["#vcl-1", "#vcl-2"] }] })
        );
        let contained = v["contained"].as_array().unwrap();
        assert_eq!(contained.len(), 2);
        assert_eq!(contained[0]["id"], "vcl-1");
        assert_eq!(contained[0]["resourceType"], "ValueSet");
        assert_eq!(
            contained[0]["compose"],
            include_one("http://s", ("concept", json!([{ "code": "A" }])))
        );
        assert_eq!(contained[1]["id"], "vcl-2");
    }

    #[test]
    fn nested_exclusion_is_hoisted() {
        let v = vs("(((http://s)(A))-((http://s)(B)))-((http://s)(C))");
        assert_eq!(
            v["compose"],
            json!({
                "include": [{ "valueSet": ["#vcl-1"] }],
                "exclude": [{ "system": "http://s", "concept": [{ "code": "C" }] }],
            })
        );
        let inner = &v["contained"][0]["compose"];
        assert_eq!(inner["include"][0]["concept"], json!([{ "code": "A" }]));
        assert_eq!(inner["exclude"][0]["concept"], json!([{ "code": "B" }]));
    }

    #[test]
    fn exclusion_inside_union_is_hoisted() {
        let v = vs("(((http://s)(A))-((http://s)(B)));(http://s)(C)");
        let includes = v["compose"]["include"].as_array().unwrap();
        assert_eq!(includes.len(), 2);
        assert_eq!(includes[0]["valueSet"], json!(["#vcl-1"]));
        assert!(v["compose"].get("exclude").is_none());
    }

    fn nested_exclusions(n: usize) -> String {
        let mut e = "(http://s)(A)".to_string();
        for x in ["B", "C", "D", "E", "F", "G"].iter().take(n) {
            e = format!("({e})-((http://s)({x}))");
        }
        e
    }

    #[test]
    fn three_levels_of_nesting_are_accepted() {
        let v = vs(&nested_exclusions(4));
        assert_eq!(v["contained"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn more_than_three_levels_are_rejected() {
        match err(&nested_exclusions(5)) {
            HtsError::VsInvalid(m) => assert!(m.contains("too deeply"), "{m}"),
            e => panic!("unexpected {e:?}"),
        }
    }

    #[test]
    fn missing_system_is_a_400_with_position() {
        match err("A") {
            HtsError::VsInvalid(m) => {
                assert!(
                    m.starts_with("Invalid VCL expression at position 1:"),
                    "{m}"
                );
                assert!(m.contains("code system is required"), "{m}");
            }
            e => panic!("unexpected {e:?}"),
        }
        assert!(matches!(err("p=1"), HtsError::VsInvalid(_)));
        assert!(matches!(err("(http://s)A;B"), HtsError::VsInvalid(_)));
        assert!(matches!(err("*"), HtsError::VsInvalid(_)));
    }

    #[test]
    fn unsupported_constructs_are_501_with_position() {
        for expr in [
            "(http://s)p!!<5",
            "(http://s)p?true",
            "(http://s){a,b}.p",
            "(http://s)p^http://vs/x",
            "(http://s)p^{q=1}",
            "(http://s)concept~^{a,b}",
            "(http://s)parent<<5",
        ] {
            match err(expr) {
                HtsError::NotSupported(m) => {
                    assert!(m.contains("not supported at position"), "{expr}: {m}")
                }
                e => panic!("{expr}: unexpected {e:?}"),
            }
        }
    }

    #[test]
    fn unsupported_position_points_at_the_filter() {
        match err("(http://s)(A;p?true)") {
            HtsError::NotSupported(m) => assert!(m.contains("position 14"), "{m}"),
            e => panic!("unexpected {e:?}"),
        }
    }

    #[test]
    fn output_is_deterministic() {
        let e = "((http://s)(a=1;b=2),(http://s)(A))-((http://s)(B))";
        assert_eq!(vs(e).to_string(), vs(e).to_string());
    }

    #[test]
    fn repeated_codes_in_a_list_are_dropped() {
        assert_eq!(
            compose("(http://s)concept^{b,a,b,a}")["include"][0]["concept"],
            json!([{ "code": "b" }, { "code": "a" }])
        );
        assert_eq!(only_filter("(http://s)parent^{b,a,b}")["value"], "b,a");
        assert_eq!(only_filter("(http://s)parent~^{b,a,b}")["value"], "b,a");
    }

    // ── Limits ────────────────────────────────────────────────────────────────

    /// `(p=1;p=2;…;p=n)`: a union of `n` distinct filters.
    fn filter_union(p: &str, n: usize) -> String {
        let terms: Vec<String> = (1..=n).map(|i| format!("{p}={i}")).collect();
        format!("({})", terms.join(";"))
    }

    /// `(p=1,p=2,…,p=n)`: a flat chain of `n` distinct filters.
    fn filter_chain(p: &str, n: usize) -> String {
        filter_union(p, n).replace(';', ",")
    }

    /// `c0,c1,…`: `n` distinct codes.
    fn code_list(n: usize) -> String {
        let codes: Vec<String> = (0..n).map(|i| format!("c{i}")).collect();
        codes.join(",")
    }

    /// The 1-based column of the `n`-th (1-based) `needle` in `expr`.
    fn column_of(expr: &str, needle: &str, n: usize) -> usize {
        expr.match_indices(needle).nth(n - 1).unwrap().0 + 1
    }

    fn assert_invalid(expr: &str, pos: usize, message: &str) {
        match err(expr) {
            HtsError::VsInvalid(m) => {
                assert!(m.contains(&format!("at position {pos}: ")), "{m}");
                assert!(m.contains(message), "{m}");
            }
            e => panic!("unexpected {e:?}"),
        }
    }

    fn assert_too_large(expr: &str, pos: usize, limit: &str) {
        assert_invalid(
            expr,
            pos,
            &format!("the value set is too large to evaluate (more than {limit})"),
        );
    }

    fn len(v: &Value) -> usize {
        v.as_array().unwrap().len()
    }

    /// Asserts that `v` is the intersection of two contained groups, and
    /// returns their only includes.
    fn two_groups(v: &Value) -> [&Value; 2] {
        assert_eq!(
            v["compose"],
            json!({ "include": [{ "valueSet": ["#vcl-1", "#vcl-2"] }] })
        );
        assert_eq!(len(&v["contained"]), 2);
        [0usize, 1].map(|i| &v["contained"][i]["compose"]["include"])
    }

    #[test]
    fn cross_product_at_the_limit_is_flattened() {
        let v = vs(&format!(
            "(http://s)({},{})",
            filter_union("a", 8),
            filter_union("b", 8)
        ));
        assert_eq!(len(&v["compose"]["include"]), 64);
        assert!(v.get("contained").is_none());
    }

    #[test]
    fn cross_product_over_the_limit_is_hoisted() {
        // 5 x 13 = 65 includes.
        let v = vs(&format!(
            "(http://s)({},{})",
            filter_union("a", 5),
            filter_union("b", 13)
        ));
        assert_eq!(two_groups(&v).map(len), [5, 13]);
        // 65 x 1: the first operand alone is over the limit.
        let v = vs(&format!("(http://s)({},b=1)", filter_union("a", 65)));
        assert_eq!(two_groups(&v).map(len), [65, 1]);
    }

    #[test]
    fn oversized_intersection_without_a_system_asks_for_one() {
        // The first example of #3984: a cross product of 16 million includes.
        let expr = format!("{},{}", filter_union("a", 4000), filter_union("b", 4000));
        assert_invalid(&expr, 2, "a code system is required");
    }

    #[test]
    fn code_list_is_not_copied_into_every_include() {
        // 64 includes with 8000 codes each would be half a million codes.
        let codes = code_list(8000);
        let v = vs(&format!(
            "(http://s)(concept^{{{codes}}},({}))",
            ["*"; 64].join(";")
        ));
        let [list, stars] = two_groups(&v);
        assert_eq!(len(&list[0]["concept"]), 8000);
        assert_eq!(len(stars), 64);
        assert_eq!(v.to_string().matches("\"code\"").count(), 8000);

        // Codes that get their system from the other operand cannot stand in
        // a group of their own.
        let systems: Vec<String> = (1..=64).map(|i| format!("(http://s{i})*")).collect();
        let systems = systems.join(";");
        assert_invalid(
            &format!("concept^{{{codes}}},({systems})"),
            1,
            "a code system is required",
        );
        // Within the budget they are still distributed.
        let v = vs(&format!("concept^{{a,b}},({systems})"));
        assert_eq!(len(&v["compose"]["include"]), 64);
        assert_eq!(v["compose"]["include"][63]["system"], "http://s64");
        assert_eq!(len(&v["compose"]["include"][63]["concept"]), 2);
    }

    #[test]
    fn copy_budget_is_shared_by_the_whole_expression() {
        // One product copies 63 x 101 items, two are over the budget.
        let product = format!(
            "(http://s)(concept^{{{}}},({}))",
            code_list(100),
            ["*"; 64].join(";")
        );
        assert!(vs(&product).get("contained").is_none());
        let v = vs(&format!("({product});({product})"));
        assert_eq!(len(&v["contained"]), 2);
    }

    #[test]
    fn long_text_is_not_copied_into_every_include() {
        // 64 includes with 60 KB each would be close to 4 MB.
        let long = "x".repeat(60_000);
        let others = filter_union("p", 64);
        for (operand, other) in [
            (format!("^(http://{long})"), &others),
            (format!("q={long}"), &others),
            (format!("{long}=1"), &others),
            (
                format!("concept={long}"),
                &format!("({})", ["*"; 64].join(";")),
            ),
        ] {
            let v = vs(&format!("(http://s)({operand},{other})"));
            assert_eq!(v["compose"]["include"].as_array().unwrap().len(), 1);
            assert_eq!(v.to_string().matches(&long).count(), 1);
        }

        // An ordinary reference is still distributed.
        let v = vs(&format!("(http://s)(^(http://v/a),{others})"));
        assert_eq!(len(&v["compose"]["include"]), 64);
        assert!(v.get("contained").is_none());
    }

    #[test]
    fn intersection_with_a_single_include_does_not_use_the_copy_budget() {
        let n = MAX_COPIED_ITEMS + 500;
        let v = vs(&format!("(http://s)(concept^{{{}}},*)", code_list(n)));
        assert_eq!(len(&v["compose"]["include"]), 1);
        assert_eq!(len(&v["compose"]["include"][0]["concept"]), n);
        assert!(v.get("contained").is_none());
    }

    #[test]
    fn filter_chain_shares_one_include_up_to_the_clause_limit() {
        let v = vs(&format!("(http://s){}", filter_chain("p", 64)));
        assert_eq!(len(&v["compose"]["include"]), 1);
        assert_eq!(len(&v["compose"]["include"][0]["filter"]), 64);
        assert!(v.get("contained").is_none());
    }

    #[test]
    fn longer_filter_chain_is_split_into_groups() {
        let v = vs(&format!("(http://s){}", filter_chain("p", 65)));
        let [a, b] = two_groups(&v);
        assert_eq!((len(a), len(b)), (1, 1));
        assert_eq!(a[0]["system"], "http://s");
        assert_eq!(len(&a[0]["filter"]), 64);
        assert_eq!(
            *b,
            json!([{
                "system": "http://s",
                "filter": [{ "property": "p", "op": "=", "value": "65" }],
            }])
        );
    }

    #[test]
    fn a_filter_without_a_system_is_accepted_anywhere_in_a_split_chain() {
        // 70 operands make a group of 64 and one of 6.
        let chain = |without: usize, system: &dyn Fn(usize) -> &'static str| {
            let operands: Vec<String> = (0..70)
                .map(|i| match i {
                    _ if i == without => format!("p={i}"),
                    _ => format!("({})p={i}", system(i)),
                })
                .collect();
            operands.join(",")
        };
        for without in [0, 1, 63, 64, 65, 69] {
            let v = vs(&chain(without, &|_| "http://s"));
            let groups = two_groups(&v);
            assert_eq!(groups.map(|g| len(&g[0]["filter"])), [64, 6], "{without}");
            assert!(groups.iter().all(|g| g[0]["system"] == "http://s"));
        }
    }

    #[test]
    fn a_filter_without_a_system_is_rejected_between_two_systems() {
        // Wherever it stands, not only when it starts a group of its own.
        for expr in [
            "(http://s|1)p=1,r=1,(http://s|2)q=1",
            "(http://s|1)p=1,(http://s|2)q=1,r=1",
            "r=1,(http://s|1)p=1,(http://s|2)q=1",
        ] {
            assert_invalid(expr, column_of(expr, "r=1", 1), "a code system is required");
            two_groups(&vs(&expr.replace("r=1,", "").replace(",r=1", "")));
        }
    }

    #[test]
    fn a_system_is_inherited_only_from_an_operand_wholly_in_it() {
        // Codes of http://vs can be in the intersection, whatever their system.
        let expr = "((http://s)a;^(http://vs)),(p=1;^(http://vs2))";
        assert_invalid(expr, column_of(expr, "p=1", 1), "a code system is required");
        // Here every code of the intersection is in http://s.
        let v = vs(&format!("{expr},(http://s)q=1"));
        assert_eq!(
            v["contained"][1]["compose"]["include"][0]["system"],
            "http://s"
        );
    }

    #[test]
    fn nested_filter_chains_over_the_clause_limit_are_two_groups() {
        let v = vs(&format!(
            "(http://s)({},{})",
            filter_chain("a", 40),
            filter_chain("b", 40)
        ));
        assert_eq!(two_groups(&v).map(|g| len(&g[0]["filter"])), [40, 40]);
    }

    #[test]
    fn contained_groups_are_limited() {
        let exclusions = |n: usize| format!("(http://s)({})", vec!["((a)-(b))"; n].join(";"));
        assert_eq!(len(&vs(&exclusions(64))["contained"]), 64);
        let expr = exclusions(65);
        assert_too_large(&expr, column_of(&expr, "a)", 65), "64 contained groups");

        // A chain fills 64 groups of 64 filters.
        let full = 64 * MAX_CLAUSE_TERMS;
        let chain = |n: usize| format!("(http://s){}", filter_chain("p", n));
        assert_eq!(len(&vs(&chain(full))["contained"]), 64);
        let expr = chain(full + 1);
        assert_too_large(
            &expr,
            column_of(&expr, &format!("p={}", full + 1), 1),
            "64 contained groups",
        );
    }

    #[test]
    fn value_set_references_are_limited() {
        for sep in [",", ";"] {
            let refs = |n: usize| {
                let terms: Vec<String> = (1..=n).map(|i| format!("^(a:{i:04})")).collect();
                terms.join(sep)
            };
            let v = vs(&refs(256));
            assert_eq!(v.to_string().matches("\"a:").count(), 256);
            assert!(v.get("contained").is_none());

            // The second example of #3984 is the 4000-operand ',' chain.
            for n in [257, 4000] {
                let expr = refs(n);
                assert_too_large(&expr, column_of(&expr, "^", 257), "256 valueSet references");
            }
        }
    }

    #[test]
    fn value_set_operands_over_the_clause_limit_need_no_groups() {
        let terms: Vec<String> = (1..=65).map(|i| format!("^(a:{i})")).collect();
        let v = vs(&terms.join(","));
        assert_eq!(len(&v["compose"]["include"]), 1);
        assert_eq!(len(&v["compose"]["include"][0]["valueSet"]), 65);
        assert!(v.get("contained").is_none());
    }

    #[test]
    fn compose_entries_are_limited() {
        let stars = |n: usize| vec!["*"; n].join(";");
        let v = vs(&format!("(http://s)(({});({}))", stars(700), stars(300)));
        assert_eq!(len(&v["compose"]["include"]), 1000);

        let expr = format!("(http://s)(({});({}))", stars(700), stars(700));
        assert_too_large(
            &expr,
            column_of(&expr, "*", 1001),
            "1000 include and exclude entries",
        );
        // Excludes count too.
        let expr = format!("(http://s)(({})-({}))", stars(700), stars(301));
        assert_too_large(
            &expr,
            column_of(&expr, "*", 1001),
            "1000 include and exclude entries",
        );
        // So do the entries of contained groups, which come first; the
        // top-level include that refers to them is the 1001st.
        let expr = format!("(http://s)(({}),({}))", stars(500), stars(500));
        assert_too_large(
            &expr,
            column_of(&expr, "*", 1),
            "1000 include and exclude entries",
        );
    }

    #[test]
    fn repeated_value_set_is_referenced_once() {
        assert_eq!(
            compose("^(http://v/a),^(http://v/a)"),
            json!({ "include": [{ "valueSet": ["http://v/a"] }] })
        );
        // Repeats do not count towards the clause limit.
        let many = vec!["^(http://v/a)"; MAX_CLAUSE_TERMS + 10].join(",");
        assert_eq!(
            compose(&many),
            json!({ "include": [{ "valueSet": ["http://v/a"] }] })
        );
    }

    #[test]
    fn large_union_of_codes_is_one_include() {
        for sep in [";", ","] {
            let codes = code_list(6500).replace(',', sep);
            let c = compose(&format!("(http://s)({codes})"));
            assert_eq!(len(&c["include"]), 1);
            assert_eq!(len(&c["include"][0]["concept"]), 6500);
        }
    }

    #[test]
    fn union_of_many_code_systems_keeps_one_include_per_system() {
        let terms: Vec<String> = (0..3000)
            .map(|i| format!("(http://s{})C{i}", i % 3))
            .collect();
        let c = compose(&terms.join(";"));
        assert_eq!(len(&c["include"]), 3);
        assert_eq!(c["include"][0]["system"], "http://s0");
        assert_eq!(len(&c["include"][0]["concept"]), 1000);
        assert_eq!(c["include"][0]["concept"][1]["code"], "C3");
    }
}
