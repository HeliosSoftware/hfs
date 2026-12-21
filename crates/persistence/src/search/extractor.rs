//! SearchParameter Value Extractor.
//!
//! Uses FHIRPath expressions to extract searchable values from FHIR resources.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use helios_fhir::FhirVersion;
use helios_fhir::search::ABSTRACT_BASE_TYPES;
use helios_fhirpath::EvaluationContext;
use helios_fhirpath::parser::Expression as FhirPathExpression;
use helios_fhirpath_support::EvaluationResult;
use parking_lot::RwLock;
use regex::Regex;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::SearchParamType;

use super::converters::{IndexValue, ValueConverter};
use super::errors::ExtractionError;
use super::registry::{SearchParameterDefinition, SearchParameterRegistry};

/// A value extracted from a resource for indexing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractedValue {
    /// The parameter name (e.g., "name", "identifier").
    pub param_name: String,

    /// The parameter URL.
    pub param_url: String,

    /// The parameter type.
    pub param_type: SearchParamType,

    /// The extracted and converted value.
    pub value: IndexValue,

    /// Composite group ID (for composite parameters).
    /// Values with the same group ID are part of the same composite match.
    pub composite_group: Option<u32>,

    /// Which slot of its column family this composite component occupies.
    ///
    /// A composite's components are stored in the value columns of their own
    /// type — `code-value-quantity` puts `code` in the token columns and
    /// `value-quantity` in the quantity columns. 24 of the 46 R4 composites
    /// have two components of the *same* type (almost all `token`+`token`,
    /// e.g. `Observation.code-value-concept`), which would otherwise collide
    /// in one row. The slot disambiguates them: 1 for the first component of
    /// a given type in the parameter's component list, 2 for the second.
    ///
    /// `None` for non-composite values. Unfolded SQL and MongoDB readers use
    /// this per-type ordinal to distinguish repeated component positions.
    /// The Postgres writer also uses it to fold a group's components into
    /// the corresponding per-type columns (issue #279).
    pub composite_slot: Option<u8>,

    /// How many components the composite parameter's definition declares that
    /// this extractor can actually index — i.e. how many distinct axes a
    /// *complete* instance of this composite contributes.
    ///
    /// A composite search matches only when EVERY component matches, so a group
    /// that is missing a component can never satisfy one. Postgres stores a
    /// composite instance as one denormalized row, and without this the writer
    /// cannot tell a complete row from a partial one — it emitted both. On the
    /// benchmark corpus that was ~5M rows (of 39.5M) that no query can reach:
    /// every Observation with a `code` but no `valueDateTime` still got a
    /// `code-value-date` row.
    ///
    /// `None` for non-composite values.
    pub composite_arity: Option<u8>,
}

impl ExtractedValue {
    /// Creates a new extracted value.
    pub fn new(
        param_name: impl Into<String>,
        param_url: impl Into<String>,
        param_type: SearchParamType,
        value: IndexValue,
    ) -> Self {
        Self {
            param_name: param_name.into(),
            param_url: param_url.into(),
            param_type,
            value,
            composite_group: None,
            composite_slot: None,
            composite_arity: None,
        }
    }

    /// Sets the composite group ID.
    pub fn with_composite_group(mut self, group: u32) -> Self {
        self.composite_group = Some(group);
        self
    }

    /// Sets the composite component's slot within its column family.
    pub fn with_composite_slot(mut self, slot: u8) -> Self {
        self.composite_slot = Some(slot);
        self
    }

    /// Sets how many components a complete instance of this composite has.
    pub fn with_composite_arity(mut self, arity: u8) -> Self {
        self.composite_arity = Some(arity);
        self
    }
}

/// Search values extracted from one `contained[]` entry of a container resource.
#[derive(Debug, Clone)]
pub struct ContainedExtraction {
    /// The contained resource's `resourceType`.
    pub contained_type: String,
    /// The contained resource's local `id` (used for `Container/cid#localid`).
    pub local_id: String,
    /// The contained resource's JSON (the `contained[]` entry itself). Backends
    /// that store content inline (Elasticsearch) index this directly.
    pub content: Value,
    /// The search values extracted from the contained resource.
    pub values: Vec<ExtractedValue>,
}

/// An indexable parameter whose expression evaluated successfully without values.
#[derive(Debug)]
pub struct MissingParameter {
    /// Search parameter code.
    pub name: String,
}

/// A parameter that carries absence metadata and produced at least one value.
///
/// A backend that can drop a value while building its index rows (an
/// unparseable date, say) checks these against the rows it actually writes:
/// a parameter whose values all dropped out is missing too (#2000).
#[derive(Debug)]
pub struct PresentParameter {
    /// Search parameter code.
    pub name: String,
    /// The parameter's declared type, which decides what a presence check reads.
    pub param_type: SearchParamType,
}

/// Values and known absences, without treating extraction failures as missing.
pub struct ExtractionWithMissing {
    /// Successfully extracted values.
    pub values: Vec<ExtractedValue>,
    /// Successfully evaluated parameters without values.
    pub missing: Vec<MissingParameter>,
    /// Parameters that support absence metadata and produced values.
    pub present: Vec<PresentParameter>,
    /// Extraction failures, retained for reindex reporting.
    pub failures: Vec<ExtractionFailure>,
}

/// One search parameter whose extraction failed on one resource (#2002).
#[derive(Debug, Clone)]
pub struct ExtractionFailure {
    /// The failing parameter's code.
    pub code: String,
    /// The extraction error.
    pub error: String,
}

impl std::fmt::Display for ExtractionFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.error)
    }
}

/// Whether a composite component value fits a composite row, which stores one
/// point per component. A quantity `Range` whose high equals its low (an
/// open side never does) is a point and is kept (#2602).
fn is_composite_representable(value: &IndexValue) -> bool {
    match value {
        IndexValue::Quantity { value, high, .. } => high.resolve(*value) == *value,
        _ => true,
    }
}

/// Returns `true` when a resource's selective clinical code fields (`code` or
/// `vaccineCode`, matching `sof::prefilter::selective_code_param`) contain a
/// non-string, non-null JSON value (e.g. a JSON number, boolean, array, or
/// object) or a non-array `coding` element that token indexing does not record.
fn resource_has_unindexed_selective_code(resource: &Value) -> bool {
    const SELECTIVE_FIELDS: [&str; 2] = ["code", "vaccineCode"];
    SELECTIVE_FIELDS
        .iter()
        .any(|field| resource.get(*field).is_some_and(value_has_unindexed_code))
}

fn value_has_unindexed_code(value: &Value) -> bool {
    match value {
        Value::Null | Value::String(_) => false,
        Value::Number(_) | Value::Bool(_) => true,
        Value::Array(items) => items.iter().any(value_has_unindexed_code),
        Value::Object(obj) => {
            if obj.contains_key("code") && obj.contains_key("coding") {
                return true;
            }
            if obj
                .get("code")
                .is_some_and(|v| !v.is_string() && !v.is_null())
            {
                return true;
            }
            if obj
                .get("system")
                .is_some_and(|v| !v.is_string() && !v.is_null())
            {
                return true;
            }
            if let Some(coding) = obj.get("coding") {
                match coding {
                    Value::Null => {}
                    Value::Array(codings) => {
                        if codings.iter().any(|c| {
                            c.as_object().is_some_and(|c_obj| {
                                c_obj
                                    .get("code")
                                    .is_some_and(|v| !v.is_string() && !v.is_null())
                                    || c_obj
                                        .get("system")
                                        .is_some_and(|v| !v.is_string() && !v.is_null())
                            })
                        }) {
                            return true;
                        }
                    }
                    _ => return true,
                }
            }
            false
        }
    }
}

/// Removes the composite groups that can never match a composite search.
///
/// A composite search matches only when every component matches, so an
/// instance missing a component is dead weight: every Observation with a
/// `code` but no `valueString` still produced a `code-value-string` row, and
/// on a Synthea load those single-component groups were 46% of all composite
/// rows and 6% of the whole index. `composite_arity` is how many distinct
/// axes a complete instance has; a group is kept when it produced that many
/// (an axis is a `(slot, value family)` pair, as in the PostgreSQL writer's
/// `fold_composites`, which applies the same rule). Values without an arity —
/// older extractors, hand-built values — are kept as they were. Plain values
/// pass through untouched, and the input order is preserved.
pub fn drop_incomplete_composites(values: Vec<ExtractedValue>) -> Vec<ExtractedValue> {
    use std::collections::HashMap;
    use std::mem::discriminant;

    // Axes seen per (param, group), counted once per (slot, family).
    type Axis = (u8, std::mem::Discriminant<IndexValue>);
    let mut axes: HashMap<(&str, u32), Vec<Axis>> = HashMap::new();
    for v in &values {
        if let Some(group) = v.composite_group {
            let axis = (v.composite_slot.unwrap_or(1), discriminant(&v.value));
            let seen = axes.entry((v.param_name.as_str(), group)).or_default();
            if !seen.contains(&axis) {
                seen.push(axis);
            }
        }
    }
    let incomplete: std::collections::HashSet<(String, u32)> = values
        .iter()
        .filter_map(|v| {
            let group = v.composite_group?;
            let required = usize::from(v.composite_arity?);
            let have = axes
                .get(&(v.param_name.as_str(), group))
                .map_or(0, Vec::len);
            (have < required).then(|| (v.param_name.clone(), group))
        })
        .collect();
    if incomplete.is_empty() {
        return values;
    }
    values
        .into_iter()
        .filter(|v| match v.composite_group {
            Some(group) => !incomplete.contains(&(v.param_name.clone(), group)),
            None => true,
        })
        .collect()
}

/// A search-parameter expression with all of its per-`(expression,
/// resource_type)` preparation already done.
///
/// Everything the extractor did to an expression before evaluating it is a pure
/// function of the expression text and the resource type:
///
/// | step                                        | cost per call            |
/// |---------------------------------------------|--------------------------|
/// | `rewrite_choice_types`                      | 4 regex `replace_all`    |
/// | `filter_expression_for_resource`            | split unions, `String` per member, join |
/// | `helios_fhirpath::parse_expression`         | **build the chumsky parser**, then parse |
/// | `resolve_target_types`                      | split the unions a second time |
///
/// None of it reads the resource and none of it reads the registry —
/// `retained_parts`, `simplify_resolve_pattern`, `strip_abstract_base_prefix`
/// and `resolve_target_type` are free functions of those two strings — yet all
/// of it ran again for every resource written, once per active parameter:
/// 32 parameters for a Patient, 47 for an Observation.
///
/// On the FHIR benchmark's import suite (1.63M resources across 1,000 Synthea
/// transaction bundles) that is on the order of 50M chumsky parser
/// constructions to obtain a few thousand distinct ASTs. Memoizing on exactly
/// the two inputs the computation depends on makes a hit indistinguishable from
/// recomputing it.
///
/// Parse *failures* are cached as well, so a malformed custom SearchParameter
/// costs one parse for the process instead of one per resource; the
/// per-resource warning it produces is unchanged.
///
/// A parameter is only ever prepared against a type in its own `base`, so for
/// the 1,375-parameter R4 spec file the live set is a few thousand entries —
/// the same order as the registry itself. Tenant-defined SearchParameters add
/// to that set without limit, so the cache holding these is an
/// [`ExpressionCache`]: bounded in entries and in bytes, and an expression
/// longer than [`MAX_CACHED_EXPRESSION_BYTES`] is prepared per use instead.
struct PreparedExpression {
    /// `filter_expression_for_resource(rewrite_choice_types(expression), rt)`.
    /// Kept as text because it appears verbatim in `ExtractionError` messages.
    filtered: String,
    /// `filtered`, parsed — or the parse error, verbatim as
    /// `helios_fhirpath::parse_expression` produced it. `None` when `filtered`
    /// is empty and there is nothing to evaluate.
    ast: Option<Result<Arc<FhirPathExpression>, String>>,
    /// `resolve_target_types(rewritten, rt)` — the reference-target restriction.
    /// Computed for every parameter and applied, as before, only to `reference`
    /// ones; computing it eagerly costs one extra union split per cache miss.
    target_types: Option<Vec<String>>,
    /// The top-level JSON keys `filtered` can ever read, when every union
    /// member is a pure `Type.key…` navigation whose result is Empty if `key`
    /// is absent (see [`skippable_root_keys`]). `None` when the shape is
    /// anything else, in which case the expression is always evaluated.
    root_keys: Option<Vec<String>>,
    /// `filtered` split by whether a member reaches an `instant` element, when
    /// one does (#2962). `None` when none does, which is almost always. Only
    /// a `date` parameter reads it.
    instant_split: Option<InstantSplit>,
}

/// The union members of a prepared expression, split into those that reach
/// an `instant` element and the rest (#2962). See [`split_instant_members`].
struct InstantSplit {
    /// The members that reach an `instant`, joined back into one union, and
    /// parsed.
    instant: Arc<FhirPathExpression>,
    /// The other members, joined and parsed; `None` when there are none.
    rest: Option<Arc<FhirPathExpression>>,
}

/// One base instance of a composite parameter: the resource's own root
/// context, borrowed, or a sub-element's context, owned. See
/// [`SearchParameterExtractor::extract_composite`].
pub(crate) enum BaseContext {
    Root,
    Owned(EvaluationContext),
}

impl BaseContext {
    fn get<'a>(&'a self, root: &'a EvaluationContext) -> &'a EvaluationContext {
        match self {
            BaseContext::Root => root,
            BaseContext::Owned(ctx) => ctx,
        }
    }
}

/// A composite component's sub-expression, rewritten and parsed.
///
/// Component expressions evaluate relative to a base instance rather than the
/// resource root, so they are never resource-type filtered.
struct PreparedComponent {
    rewritten: String,
    ast: Result<Arc<FhirPathExpression>, String>,
}

/// Longest expression, in bytes, whose preparation is cached. A longer one is
/// prepared on every use. The longest expression in the R4–R6 spec files is
/// about 3 KiB.
const MAX_CACHED_EXPRESSION_BYTES: usize = 16 * 1024;

/// Ceilings of the prepared-expression cache of one FHIR version. The spec
/// parameters of one version need a few thousand entries and under 2 MiB.
const MAX_PREPARED_ENTRIES: usize = 16_384;
const MAX_PREPARED_BYTES: usize = 16 * 1024 * 1024;

/// Ceilings of the composite-component cache. The spec files define fewer
/// than a hundred distinct component expressions.
const MAX_COMPONENT_ENTRIES: usize = 4_096;
const MAX_COMPONENT_BYTES: usize = 4 * 1024 * 1024;

/// The single scope of the component cache, which is keyed by expression
/// alone.
const COMPONENT_SCOPE: &str = "";

struct CachedPreparation<V> {
    value: Arc<V>,
    weight: usize,
}

/// A cache of prepared expressions with a ceiling on its entry count and on
/// the summed weight of its entries.
///
/// Keyed scope first (the resource type), then expression, so a lookup
/// borrows both keys as `&str` and a hit allocates nothing and takes only a
/// read lock. An insert that would pass either ceiling first evicts entries
/// chosen uniformly at random, so the cache always admits the newest entry
/// and no set of entries can hold its slots permanently.
///
/// The weight of an entry is the byte length of the texts it keeps. The
/// parsed AST is not measured; it grows with the text, whose length is capped
/// by [`MAX_CACHED_EXPRESSION_BYTES`].
struct ExpressionCache<V> {
    scopes: HashMap<String, HashMap<String, CachedPreparation<V>>>,
    entries: usize,
    bytes: usize,
    max_entries: usize,
    max_bytes: usize,
    pick: u64,
}

impl<V> ExpressionCache<V> {
    fn new(max_entries: usize, max_bytes: usize) -> Self {
        use std::hash::{BuildHasher, Hasher};

        let seed = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        Self {
            scopes: HashMap::new(),
            entries: 0,
            bytes: 0,
            max_entries,
            max_bytes,
            pick: seed | 1,
        }
    }

    fn get(&self, scope: &str, expression: &str) -> Option<&Arc<V>> {
        self.scopes
            .get(scope)
            .and_then(|by_expr| by_expr.get(expression))
            .map(|cached| &cached.value)
    }

    /// Caches `value` under `(scope, expression)`, evicting other entries as
    /// needed. An entry that could never fit is not cached.
    fn insert(&mut self, scope: &str, expression: &str, value: Arc<V>, weight: usize) {
        if self.max_entries == 0 || weight > self.max_bytes {
            return;
        }
        self.remove(scope, expression);
        while self.entries >= self.max_entries || self.bytes + weight > self.max_bytes {
            if !self.evict_one() {
                break;
            }
        }
        self.scopes
            .entry(scope.to_string())
            .or_default()
            .insert(expression.to_string(), CachedPreparation { value, weight });
        self.entries += 1;
        self.bytes += weight;
    }

    fn remove(&mut self, scope: &str, expression: &str) {
        let Some(by_expr) = self.scopes.get_mut(scope) else {
            return;
        };
        if let Some(removed) = by_expr.remove(expression) {
            self.entries -= 1;
            self.bytes -= removed.weight;
        }
        if by_expr.is_empty() {
            self.scopes.remove(scope);
        }
    }

    /// Removes one entry chosen uniformly at random. `false` when the cache
    /// is empty.
    fn evict_one(&mut self) -> bool {
        if self.entries == 0 {
            return false;
        }
        self.pick ^= self.pick << 13;
        self.pick ^= self.pick >> 7;
        self.pick ^= self.pick << 17;
        let mut index = (self.pick % self.entries as u64) as usize;
        let mut victim = None;
        for (scope, by_expr) in &self.scopes {
            if index < by_expr.len() {
                victim = by_expr
                    .keys()
                    .nth(index)
                    .map(|expression| (scope.clone(), expression.clone()));
                break;
            }
            index -= by_expr.len();
        }
        match victim {
            Some((scope, expression)) => {
                self.remove(&scope, &expression);
                true
            }
            None => false,
        }
    }
}

/// One cache per FHIR version: which members of an expression reach an
/// `instant` depends on the version's element types (R6 made
/// `DiagnosticReport.issued` a `dateTime`), so the same expression and
/// resource type can prepare differently (#2962). Each version's cache has
/// its own ceilings.
type PreparedCaches = HashMap<FhirVersion, ExpressionCache<PreparedExpression>>;

fn prepared_cache() -> &'static RwLock<PreparedCaches> {
    static CACHE: OnceLock<RwLock<PreparedCaches>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn component_cache() -> &'static RwLock<ExpressionCache<PreparedComponent>> {
    static CACHE: OnceLock<RwLock<ExpressionCache<PreparedComponent>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        RwLock::new(ExpressionCache::new(
            MAX_COMPONENT_ENTRIES,
            MAX_COMPONENT_BYTES,
        ))
    })
}

/// Longest error text logged per failed extraction. The error embeds the
/// parameter's FHIRPath expression, which is caller-supplied and can be
/// megabytes long, and the warning repeats on every write of a matching
/// resource — so it is cut rather than logged whole.
const MAX_LOGGED_ERROR_CHARS: usize = 300;

/// `error` rendered for a log line, cut to [`MAX_LOGGED_ERROR_CHARS`].
fn truncate_for_log(error: &impl std::fmt::Display) -> String {
    let text = error.to_string();
    match text.char_indices().nth(MAX_LOGGED_ERROR_CHARS) {
        Some((cut, _)) => format!("{}… ({} chars total)", &text[..cut], text.chars().count()),
        None => text,
    }
}

/// How long the extraction of one resource may run before the parameters not
/// yet evaluated are given up. Indexing a resource takes milliseconds; a
/// resource that reaches this is held by a parameter whose expression is
/// slow, and every further parameter would hold the write longer.
pub const DEFAULT_EXTRACTION_TIME_BUDGET: Duration = Duration::from_secs(10);

/// Parses `expr` into a shareable AST, keeping the exact error text
/// `helios_fhirpath::parse_expression` produces so a cached failure reads
/// identically to a fresh one.
fn parse_prepared(expr: &str) -> Result<Arc<FhirPathExpression>, String> {
    helios_fhirpath::parse_expression(expr).map(Arc::new)
}

/// See [`SearchParameterExtractor::missing_fingerprint`].
#[cfg(feature = "mongodb")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissingFingerprint {
    /// Stamped next to each `missing_params` array.
    pub fingerprint: String,
    /// Parameter code → digest of its definition(s).
    pub params: std::collections::BTreeMap<String, String>,
}

/// Extracts searchable values from FHIR resources using FHIRPath.
pub struct SearchParameterExtractor {
    registry: Arc<RwLock<SearchParameterRegistry>>,
    /// The FHIR version of the resources indexed, whose element types decide
    /// which values are `instant`s (#2962).
    fhir_version: FhirVersion,
    /// How long one resource's extraction may run before its remaining
    /// parameters are skipped.
    time_budget: Duration,
}

impl SearchParameterExtractor {
    /// Creates an extractor over `registry` for resources of `fhir_version`.
    ///
    /// The version is required: its element types decide which date values
    /// are `instant`s, indexed as a point rather than one unit of their
    /// precision (#2962), and they differ between versions (R6 makes
    /// `DiagnosticReport.issued` a `dateTime`). A backend passes its
    /// configured version.
    pub fn new(registry: Arc<RwLock<SearchParameterRegistry>>, fhir_version: FhirVersion) -> Self {
        Self {
            registry,
            fhir_version,
            time_budget: DEFAULT_EXTRACTION_TIME_BUDGET,
        }
    }

    /// Replaces [`DEFAULT_EXTRACTION_TIME_BUDGET`] for this extractor.
    ///
    /// The budget is checked before each parameter: once a resource's
    /// extraction has run for this long, every parameter not yet evaluated is
    /// recorded as an [`ExtractionFailure`] and left out of the values. A
    /// parameter already being evaluated is not interrupted.
    pub fn with_time_budget(mut self, time_budget: Duration) -> Self {
        self.time_budget = time_budget;
        self
    }

    /// Records `param` as not extracted because the resource's time budget
    /// ran out before it was reached.
    fn record_over_budget(
        &self,
        param: &SearchParameterDefinition,
        extraction: Option<&mut ExtractionWithMissing>,
    ) {
        if let Some(extraction) = extraction {
            extraction.failures.push(ExtractionFailure {
                code: param.code.clone(),
                error: format!(
                    "not extracted: indexing this resource ran past its {} ms limit before \
                     this parameter was evaluated",
                    self.time_budget.as_millis()
                ),
            });
        }
    }

    /// Extracts all searchable values from a resource.
    ///
    /// Returns values for all active search parameters that apply to this resource type.
    pub fn extract(
        &self,
        resource: &Value,
        resource_type: &str,
    ) -> Result<Vec<ExtractedValue>, ExtractionError> {
        self.extract_internal(resource, resource_type, None, None)
    }

    /// Like [`Self::extract`], and also reports whether any search parameter
    /// was skipped due to an evaluation error, conversion failure, or the
    /// per-resource extraction time budget (`incomplete == true`).
    ///
    /// Zero extra allocations on the hot path; callers use the `incomplete`
    /// flag to record a `search_index_dirty` marker so SQL-on-FHIR prefiltering
    /// never trusts a partially-extracted index.
    pub fn extract_checked(
        &self,
        resource: &Value,
        resource_type: &str,
    ) -> Result<(Vec<ExtractedValue>, bool), ExtractionError> {
        let mut incomplete = false;
        let values = self.extract_internal(resource, resource_type, None, Some(&mut incomplete))?;
        Ok((values, incomplete))
    }

    /// The definitions `missing_params` of `resource_type` is computed from:
    /// one digest per parameter code, and the type's fingerprint over all of
    /// them. Backends stamp the fingerprint on each array and keep the
    /// per-code digests so an unchanged parameter stays trusted after
    /// another one changes (#1999).
    #[cfg(feature = "mongodb")]
    pub(crate) fn missing_fingerprint(&self, resource_type: &str) -> MissingFingerprint {
        use sha2::{Digest, Sha256};

        let params = {
            let registry = self.registry.read();
            let mut params = registry.get_active_params(resource_type);
            for base in ABSTRACT_BASE_TYPES {
                params.extend(registry.get_active_params(base));
            }
            params
        };
        let mut entries: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        for param in params
            .iter()
            .filter(|param| self.supports_missing(resource_type, param))
        {
            let mut entry = format!("{:?}\u{1}{}", param.param_type, param.expression);
            if let Some(components) = &param.component {
                for component in components {
                    entry.push('\u{1}');
                    entry.push_str(&component.definition);
                    entry.push('\u{1}');
                    entry.push_str(&component.expression);
                }
            }
            entries.entry(param.code.clone()).or_default().push(entry);
        }
        let hex = |digest: &[u8]| digest[..8].iter().map(|b| format!("{b:02x}")).collect();
        let mut type_hasher = Sha256::new();
        let params = entries
            .into_iter()
            .map(|(code, mut definitions)| {
                definitions.sort();
                let mut hasher = Sha256::new();
                hasher.update(code.as_bytes());
                for definition in &definitions {
                    hasher.update([0u8]);
                    hasher.update(definition.as_bytes());
                }
                let digest: String = hex(&hasher.finalize());
                type_hasher.update(code.as_bytes());
                type_hasher.update([1u8]);
                type_hasher.update(digest.as_bytes());
                type_hasher.update([0u8]);
                (code, digest)
            })
            .collect();
        MissingFingerprint {
            fingerprint: hex(&type_hasher.finalize()),
            params,
        }
    }

    /// Also report absent parameters for backends that index absence.
    pub fn extract_with_missing(
        &self,
        resource: &Value,
        resource_type: &str,
    ) -> Result<ExtractionWithMissing, ExtractionError> {
        let mut extraction = ExtractionWithMissing {
            values: Vec::new(),
            missing: Vec::new(),
            present: Vec::new(),
            failures: Vec::new(),
        };
        extraction.values =
            self.extract_internal(resource, resource_type, Some(&mut extraction), None)?;
        Ok(extraction)
    }

    fn extract_internal(
        &self,
        resource: &Value,
        resource_type: &str,
        mut extraction: Option<&mut ExtractionWithMissing>,
        mut incomplete: Option<&mut bool>,
    ) -> Result<Vec<ExtractedValue>, ExtractionError> {
        // Validate resource
        let obj = resource
            .as_object()
            .ok_or_else(|| ExtractionError::InvalidResource {
                message: "Resource must be a JSON object".to_string(),
            })?;

        // Verify resource type
        if let Some(rt) = obj.get("resourceType").and_then(|v| v.as_str()) {
            if rt != resource_type {
                return Err(ExtractionError::InvalidResource {
                    message: format!(
                        "Resource type mismatch: expected {}, got {}",
                        resource_type, rt
                    ),
                });
            }
        }

        // One conversion of this resource into the evaluator's own tree, shared
        // by every parameter below. It used to live inside `evaluate_fhirpath`,
        // i.e. it was redone from scratch for each of the ~32 (Patient) to ~47
        // (Observation) active parameters — making the deep copy of the
        // resource, not the FHIRPath evaluation, the dominant cost of indexing
        // it. See the `PreparedExpression` note for the arithmetic.
        //
        // A conversion failure used to surface once per parameter, get logged
        // and skipped, and leave `extract` returning an empty vector. It still
        // returns an empty vector, with one warning instead of N. (In practice
        // it cannot fail: the only fallible arm is a `serde_json` number that is
        // neither `i64` nor `f64`, which the parser cannot produce.)
        let context = match Self::evaluation_context(resource) {
            Ok(ctx) => ctx,
            Err(e) => {
                tracing::warn!(
                    "Failed to convert {} into an evaluation tree for indexing: {}",
                    resource_type,
                    e
                );
                if extraction.is_some() {
                    return Err(e);
                }
                if let Some(flag) = incomplete.as_deref_mut() {
                    *flag = true;
                }
                return Ok(Vec::new());
            }
        };

        // Base instances for composite parameters, memoized per resource by
        // base expression. See `extract_composite`.
        let mut composite_bases: HashMap<String, Vec<BaseContext>> = HashMap::new();

        let mut results = Vec::new();
        let started = Instant::now();
        let mut over_budget = 0usize;

        // Get active parameters for this resource type
        let params = {
            let registry = self.registry.read();
            registry.get_active_params(resource_type)
        };

        for param in &params {
            if started.elapsed() >= self.time_budget {
                self.record_over_budget(param, extraction.as_deref_mut());
                if let Some(flag) = incomplete.as_deref_mut() {
                    *flag = true;
                }
                over_budget += 1;
                continue;
            }
            match self.extract_for_param_in(resource, &context, &mut composite_bases, param) {
                Ok(values) => {
                    self.record_absence(
                        resource_type,
                        param,
                        !values.is_empty(),
                        extraction.as_deref_mut(),
                    );
                    results.extend(values);
                }
                Err(e) => {
                    if let Some(flag) = incomplete.as_deref_mut() {
                        *flag = true;
                    }
                    if let Some(extraction) = extraction.as_deref_mut() {
                        extraction.failures.push(ExtractionFailure {
                            code: param.code.clone(),
                            error: e.to_string(),
                        });
                    }
                    // Log the error but continue with other parameters
                    tracing::warn!(
                        "Failed to extract values for parameter '{}': {}",
                        param.code,
                        truncate_for_log(&e)
                    );
                }
            }
        }

        // Also extract the parameters registered against an abstract base. The
        // registry buckets parameters by each declared `base`, so a definition
        // with `base: ["DomainResource"]` (`_text`) lands in its own bucket and
        // is invisible to a lookup of "Resource" alone — both bases have to be
        // consulted, or half of `ABSTRACT_BASE_TYPES` is dead weight.
        let mut seen: HashSet<String> = params.iter().map(|p| p.code.clone()).collect();
        for base in ABSTRACT_BASE_TYPES {
            let common_params = {
                let registry = self.registry.read();
                registry.get_active_params(base)
            };

            for param in &common_params {
                if !seen.insert(param.code.clone()) {
                    continue;
                }
                if started.elapsed() >= self.time_budget {
                    self.record_over_budget(param, extraction.as_deref_mut());
                    if let Some(flag) = incomplete.as_deref_mut() {
                        *flag = true;
                    }
                    over_budget += 1;
                    continue;
                }
                match self.extract_for_param_in(resource, &context, &mut composite_bases, param) {
                    Ok(values) => {
                        self.record_absence(
                            resource_type,
                            param,
                            !values.is_empty(),
                            extraction.as_deref_mut(),
                        );
                        results.extend(values);
                    }
                    Err(e) => {
                        if let Some(flag) = incomplete.as_deref_mut() {
                            *flag = true;
                        }
                        if let Some(extraction) = extraction.as_deref_mut() {
                            extraction.failures.push(ExtractionFailure {
                                code: param.code.clone(),
                                error: e.to_string(),
                            });
                        }
                        tracing::warn!(
                            "Failed to extract values for common parameter '{}': {}",
                            param.code,
                            truncate_for_log(&e)
                        );
                    }
                }
            }
        }

        if over_budget > 0 {
            tracing::warn!(
                resource_type,
                skipped_parameters = over_budget,
                limit_ms = self.time_budget.as_millis() as u64,
                "Search value extraction ran past its time limit; the remaining parameters \
                 of this resource are not indexed"
            );
        }

        // Token indexing only records string codes (`Value::String`). When a
        // resource stores a non-string JSON value in one of the selective
        // clinical code fields (`code` or `vaccineCode`, matching
        // `sof::prefilter::selective_code_param`), SQL-on-FHIR JSON text
        // projections still match that row while `search_index` does not.
        // Mark `incomplete` so the caller records `search_index_dirty` and
        // SQL-on-FHIR falls back to a full scan on this type, without changing
        // extracted index rows, HTTP write status, `$reindex` error counts, or
        // emitting per-write warnings.
        if let Some(flag) = incomplete
            && resource_has_unindexed_selective_code(resource)
        {
            tracing::debug!(
                resource_type,
                "Resource carries a non-string selective clinical code value; \
                 marking search_index_dirty for SQL-on-FHIR prefilter fallback"
            );
            *flag = true;
        }

        Ok(results)
    }

    fn record_absence(
        &self,
        resource_type: &str,
        param: &SearchParameterDefinition,
        has_values: bool,
        extraction: Option<&mut ExtractionWithMissing>,
    ) {
        let Some(extraction) = extraction else { return };
        if !self.supports_missing(resource_type, param) {
            return;
        }
        if has_values {
            extraction.present.push(PresentParameter {
                name: param.code.clone(),
                param_type: param.param_type,
            });
        } else {
            extraction.missing.push(MissingParameter {
                name: param.code.clone(),
            });
        }
    }

    /// Writer and query planner must agree which parameters carry absence metadata.
    pub fn supports_missing(&self, resource_type: &str, param: &SearchParameterDefinition) -> bool {
        param.status.is_usable()
            && param.param_type != SearchParamType::Special
            && !NON_INDEXABLE_PARAM_CODES.contains(&param.code.as_str())
            && !param.expression.is_empty()
            && matches!(
                self.prepared(&param.expression, resource_type).ast,
                Some(Ok(_))
            )
            && (param.param_type != SearchParamType::Composite
                || param.component.as_ref().is_some_and(|components| {
                    !components.is_empty()
                        && components.iter().all(|component| {
                            !component.expression.is_empty()
                                && self.prepared_component(&component.expression).ast.is_ok()
                                && self
                                    .registry
                                    .read()
                                    .get_by_url(&component.definition)
                                    .is_some_and(|definition| {
                                        definition.status.is_usable()
                                            && !matches!(
                                                definition.param_type,
                                                SearchParamType::Composite
                                                    | SearchParamType::Special
                                            )
                                    })
                        })
                }))
    }

    /// Extracts searchable values from a container resource's `contained[]`
    /// entries, for `_contained` search.
    ///
    /// Each contained resource is treated as a standalone resource of its own
    /// `resourceType` and run through the normal [`Self::extract`] path. Contained
    /// resources without a `resourceType` or `id` are skipped — an `id` is
    /// required so the match can be addressed (`Container/cid#localid`) and the
    /// container can return the specific contained resource.
    pub fn extract_contained(&self, container: &Value) -> Vec<ContainedExtraction> {
        let Some(entries) = container.get("contained").and_then(|c| c.as_array()) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        for entry in entries {
            let (Some(contained_type), Some(local_id)) = (
                entry.get("resourceType").and_then(|v| v.as_str()),
                entry.get("id").and_then(|v| v.as_str()),
            ) else {
                continue;
            };
            match self.extract(entry, contained_type) {
                Ok(values) if !values.is_empty() => out.push(ContainedExtraction {
                    contained_type: contained_type.to_string(),
                    local_id: local_id.to_string(),
                    content: entry.clone(),
                    values,
                }),
                Ok(_) => {}
                Err(e) => tracing::warn!(
                    "Failed to extract contained {}/{}: {}",
                    contained_type,
                    local_id,
                    e
                ),
            }
        }
        out
    }

    /// Extracts values for a specific parameter from a resource.
    ///
    /// Builds a one-off evaluation context for `resource`. Callers indexing a
    /// whole resource should go through [`Self::extract`], which builds one
    /// context and reuses it across every parameter.
    pub fn extract_for_param(
        &self,
        resource: &Value,
        param: &SearchParameterDefinition,
    ) -> Result<Vec<ExtractedValue>, ExtractionError> {
        let context = Self::evaluation_context(resource)?;
        let mut composite_bases = HashMap::new();
        self.extract_for_param_in(resource, &context, &mut composite_bases, param)
    }

    /// Extracts values for one parameter against an already-built context.
    ///
    /// `context` must have `resource` as its `this`; `resource` itself is still
    /// read for the `resourceType` the expression is filtered against.
    ///
    /// A parameter whose evaluation panics fails like one whose evaluation
    /// returns an error: its expression is tenant-authored, and a panic would
    /// otherwise unwind through the write that is indexing the resource.
    fn extract_for_param_in(
        &self,
        resource: &Value,
        context: &EvaluationContext,
        composite_bases: &mut HashMap<String, Vec<BaseContext>>,
        param: &SearchParameterDefinition,
    ) -> Result<Vec<ExtractedValue>, ExtractionError> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.extract_for_param_unguarded(resource, context, composite_bases, param)
        }))
        .unwrap_or_else(|_| {
            Err(ExtractionError::EvaluationFailed {
                param_name: param.code.clone(),
                expression: param.expression.clone(),
                error: "evaluating the expression panicked".to_string(),
            })
        })
    }

    fn extract_for_param_unguarded(
        &self,
        resource: &Value,
        context: &EvaluationContext,
        composite_bases: &mut HashMap<String, Vec<BaseContext>>,
        param: &SearchParameterDefinition,
    ) -> Result<Vec<ExtractedValue>, ExtractionError> {
        // The evaluator has no expression that is meant to panic, so the test
        // of the guard in `extract_for_param_in` asks for one here.
        #[cfg(test)]
        if param.expression == tests::PANICKING_EXPRESSION {
            panic!("extraction panicked on request");
        }

        if NON_INDEXABLE_PARAM_CODES.contains(&param.code.as_str()) {
            return Ok(Vec::new());
        }

        // Composite parameters are indexed component-by-component, with all the
        // components of one composite instance sharing a `composite_group`.
        if matches!(param.param_type, SearchParamType::Composite) {
            return self.extract_composite(resource, context, composite_bases, param);
        }

        if param.expression.is_empty() {
            return Ok(Vec::new());
        }

        // Get the resource type from the resource
        let resource_type = resource
            .get("resourceType")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        // Choice-type rewriting, union filtering, parsing, and the reference
        // target restriction are all pure functions of
        // (`param.expression`, `resource_type`) and are done once per pair.
        let prepared = self.prepared(&param.expression, resource_type);
        let Some(ast) = prepared.ast.as_ref() else {
            return Ok(Vec::new());
        };
        let ast = ast.as_ref().map_err(|e| ExtractionError::FhirPathError {
            expression: prepared.filtered.clone(),
            message: e.clone(),
        })?;

        // A pure navigation from a top-level key the resource does not carry
        // evaluates to Empty, so the evaluator need not run at all. Most
        // parameters of most resources are in this position (an Observation
        // without `component`, a Patient without `link`), and `root_key_absent`
        // keeps the cases the evaluator would still resolve — choice-type
        // variants and `_key` extension siblings — on the evaluated path.
        if let Some(keys) = prepared.root_keys.as_deref()
            && let Some(obj) = resource.as_object()
            && keys.iter().all(|k| root_key_absent(obj, k))
        {
            return Ok(Vec::new());
        }

        // A date parameter whose members reach an `instant` evaluates those
        // members on their own, and indexes what they return as points
        // (#2962). Every other parameter evaluates the whole expression.
        let (values, instants) = match &prepared.instant_split {
            Some(split) if param.param_type == SearchParamType::Date => {
                let rest = match &split.rest {
                    Some(rest) => Self::evaluate_prepared(context, rest, &prepared.filtered)?,
                    None => Vec::new(),
                };
                let instants =
                    Self::evaluate_prepared(context, &split.instant, &prepared.filtered)?;
                (rest, instants)
            }
            _ => (
                Self::evaluate_prepared(context, ast, &prepared.filtered)?,
                Vec::new(),
            ),
        };

        let mut results = Vec::new();
        let tagged = values
            .iter()
            .map(|value| (value, false))
            .chain(instants.iter().map(|value| (value, true)));
        for (value, is_instant) in tagged {
            let converted = ValueConverter::convert(value, param.param_type, &param.code)?;
            for idx_value in converted {
                let idx_value = if is_instant {
                    idx_value.into_instant()
                } else {
                    idx_value
                };
                results.push(ExtractedValue::new(
                    &param.code,
                    &param.url,
                    param.param_type,
                    idx_value,
                ));
            }
        }

        // Re-apply the target-type restriction that `simplify_resolve_pattern`
        // had to strip from the expression. See [`Self::resolve_target_types`].
        if matches!(param.param_type, SearchParamType::Reference)
            && let Some(allowed) = prepared.target_types.as_deref()
        {
            Self::restrict_reference_targets(&mut results, allowed);
        }

        Ok(results)
    }

    /// Extracts index rows for a composite search parameter.
    ///
    /// The composite's `expression` (e.g. `Observation` or
    /// `Observation.component`) selects the base instances. Each instance gets a
    /// `composite_group` id, and every component sub-expression is evaluated
    /// relative to that instance and stored as its own row under the composite
    /// parameter's code. Component value types are resolved from the registry by
    /// the component `definition` URL.
    fn extract_composite(
        &self,
        resource: &Value,
        context: &EvaluationContext,
        composite_bases: &mut HashMap<String, Vec<BaseContext>>,
        param: &SearchParameterDefinition,
    ) -> Result<Vec<ExtractedValue>, ExtractionError> {
        let components = match &param.component {
            Some(c) if !c.is_empty() => c,
            _ => return Ok(Vec::new()),
        };

        let resource_type = resource
            .get("resourceType")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        let prepared_base = self.prepared(&param.expression, resource_type);
        let Some(base_ast) = prepared_base.ast.as_ref() else {
            return Ok(Vec::new());
        };
        let base_ast = base_ast
            .as_ref()
            .map_err(|e| ExtractionError::FhirPathError {
                expression: prepared_base.filtered.clone(),
                message: e.clone(),
            })?;

        // Resolve each component's value type from the registry (by definition URL).
        let component_types: Vec<Option<SearchParamType>> = {
            let registry = self.registry.read();
            components
                .iter()
                .map(|c| registry.get_by_url(&c.definition).map(|d| d.param_type))
                .collect()
        };

        // Slot each component within its own column family: 1 for the first
        // component of a given type, 2 for the second. 24 of the 46 R4
        // composites pair two components of the same type, so without this a
        // denormalized row could not tell `code` from `value-concept`. The
        // Postgres query builder derives the same slots from the same registry
        // component order, so the two sides agree without storing a mapping.
        let component_slots: Vec<u8> = {
            let mut seen: std::collections::HashMap<SearchParamType, u8> =
                std::collections::HashMap::new();
            component_types
                .iter()
                .map(|t| match t {
                    Some(t) => {
                        let slot = seen.entry(*t).or_insert(0);
                        *slot += 1;
                        *slot
                    }
                    None => 1,
                })
                .collect()
        };

        // A composite search matches only when every component matches, so the
        // number of components this extractor can index is the arity a complete
        // instance must reach. Components with an unresolvable definition or an
        // empty expression are skipped below and can never contribute an axis,
        // so they do not count toward it.
        let arity = components
            .iter()
            .zip(component_types.iter())
            .filter(|(c, t)| t.is_some() && !c.expression.is_empty())
            .count()
            .min(u8::MAX as usize) as u8;

        // Each base instance becomes a composite group, and each gets its own
        // evaluation context because the component sub-expressions are relative
        // to it.
        //
        // Both halves of that are memoized per resource by base expression,
        // because several composites routinely share one. Observation — 42% of
        // the resources in the benchmark's Synthea corpus — carries eight
        // composite parameters over just three distinct bases:
        //
        //   Observation                            code-value-{concept,date,quantity,string}
        //   Observation | Observation.component    combo-code-value-{concept,quantity}
        //   Observation.component                  component-code-value-{concept,quantity}
        //
        // Six of those eight have a base that selects the resource itself, so
        // each one used to evaluate the base (which clones the whole evaluation
        // tree), rebuild the whole resource as JSON via
        // `evaluation_result_to_json_values`, and then convert that JSON back
        // into a tree — three full deep copies of the resource, eight times
        // over, to obtain three distinct answers.
        //
        // The contexts are built eagerly for every base instance rather than on
        // first use by a component. Every composite in the R4 spec has at least
        // one resolvable component, so nothing is built that is not used; the
        // only behavioural edge is that a conversion failure on a node whose
        // components are all unindexable would now surface. That conversion is
        // infallible in practice (see `extract`).
        if !composite_bases.contains_key(&prepared_base.filtered) {
            // Every composite base in the R4 spec is a union of `Type` and/or
            // `Type.key` members. For that shape the base instances can be
            // read straight off the JSON: the resource itself is the root
            // context already built for this resource (borrowed, zero
            // copies), and `Type.key` is `resource[key]` converted once —
            // instead of the evaluator's clone of the whole tree, a rebuild
            // as JSON, and a re-conversion, three deep copies of the resource
            // per distinct base. Any other shape (only reachable through a
            // custom SearchParameter) takes the general path below,
            // unchanged.
            //
            // The two agree exactly: `Type` is the context's own `this`;
            // `Type.key` navigates to `resource[key]`, flattening an array
            // and dropping nulls, as the evaluator's member access and the
            // JSON round trip do; and a union of several members is a set
            // union, which for JSON-derived nodes is JSON equality
            // (`EvaluationResult`'s equality compares maps structurally and
            // decimals normalised, both of which `serde_json::Value` already
            // does for parsed numbers).
            // A key that is absent but has a choice-type variant
            // (`value` → `valueQuantity`) or a primitive extension sibling
            // is something the evaluator resolves and the JSON lookup does
            // not: those bases take the general path.
            let contexts = match fast_base_members(&prepared_base.filtered, resource_type, resource)
            {
                Some(members) => {
                    // `None` = the resource itself, `Some(v)` = a sub-element.
                    let mut picked: Vec<Option<&Value>> = Vec::new();
                    for member in &members {
                        match member {
                            None => picked.push(None),
                            Some(key) => match resource.get(key) {
                                None | Some(Value::Null) => {}
                                Some(Value::Array(items)) => {
                                    picked.extend(items.iter().filter(|i| !i.is_null()).map(Some))
                                }
                                Some(other) => picked.push(Some(other)),
                            },
                        }
                    }
                    if members.len() > 1 {
                        // `|` is a set union: equal instances collapse to one.
                        let mut unique: Vec<Option<&Value>> = Vec::with_capacity(picked.len());
                        for p in picked {
                            let dup =
                                p.is_some_and(|v| unique.iter().any(|u| u.is_some_and(|w| w == v)));
                            if !dup {
                                unique.push(p);
                            }
                        }
                        picked = unique;
                    }
                    let mut contexts = Vec::with_capacity(picked.len());
                    for p in picked {
                        contexts.push(match p {
                            None => BaseContext::Root,
                            Some(v) => BaseContext::Owned(Self::evaluation_context(v)?),
                        });
                    }
                    contexts
                }
                None => {
                    let nodes =
                        Self::evaluate_prepared(context, base_ast, &prepared_base.filtered)?;
                    let mut contexts = Vec::with_capacity(nodes.len());
                    for node in &nodes {
                        contexts.push(BaseContext::Owned(Self::evaluation_context(node)?));
                    }
                    contexts
                }
            };
            composite_bases.insert(prepared_base.filtered.clone(), contexts);
        }
        let base_contexts = &composite_bases[&prepared_base.filtered];

        let mut results = Vec::new();
        for (group_idx, base) in base_contexts.iter().enumerate() {
            let node_context = base.get(context);
            let group = group_idx as u32;
            for ((component, sub_type), slot) in components
                .iter()
                .zip(component_types.iter())
                .zip(component_slots.iter())
            {
                let sub_type = match sub_type {
                    Some(t) => *t,
                    None => continue, // unknown component definition — skip
                };
                if component.expression.is_empty() {
                    continue;
                }
                let comp = self.prepared_component(&component.expression);
                let comp_ast = comp
                    .ast
                    .as_ref()
                    .map_err(|e| ExtractionError::FhirPathError {
                        expression: comp.rewritten.clone(),
                        message: e.clone(),
                    })?;
                let values = Self::evaluate_prepared(node_context, comp_ast, &comp.rewritten)?;
                for value in values {
                    let converted = ValueConverter::convert(&value, sub_type, &param.code)?;
                    for idx_value in converted {
                        // Composite rows store one point per component; a
                        // Range (low != high) cannot be represented (#2602).
                        if !is_composite_representable(&idx_value) {
                            tracing::debug!(
                                param = %param.code,
                                "Range component of a composite parameter is not indexed"
                            );
                            continue;
                        }
                        results.push(
                            ExtractedValue::new(&param.code, &param.url, sub_type, idx_value)
                                .with_composite_group(group)
                                .with_composite_slot(*slot)
                                .with_composite_arity(arity),
                        );
                    }
                }
            }
        }

        Ok(results)
    }

    /// Filters a FHIRPath expression to only include parts relevant to a specific resource type.
    ///
    /// Many FHIR SearchParameters have expressions that span multiple resource types, joined
    /// with `|` (union). For example, the `patient` parameter has:
    /// `AllergyIntolerance.patient | CarePlan.subject.where(resolve() is Patient) | ...`
    ///
    /// This method extracts only the parts that start with the given resource type and
    /// simplifies common patterns that use `resolve()`.
    ///
    /// Parts prefixed with an abstract base type (`Resource.`, `DomainResource.`)
    /// apply to every resource, so the prefix is stripped instead of being matched
    /// literally — see [`strip_abstract_base_prefix`].
    fn filter_expression_for_resource(&self, expression: &str, resource_type: &str) -> String {
        // Split into union members at top level only, then keep the ones that
        // apply to this resource type.
        match self.retained_parts(expression, resource_type) {
            // If no parts match, return the original expression.
            // This handles expressions that don't use ResourceType prefix.
            None => expression.to_string(),
            Some(parts) => parts
                .iter()
                .map(|p| self.simplify_resolve_pattern(p))
                .collect::<Vec<_>>()
                .join(" | "),
        }
    }

    /// The union members of `expression` that apply to `resource_type`, before
    /// `.where(resolve() is X)` is stripped.
    ///
    /// `None` means no member named this resource type, in which case callers
    /// fall back to the whole expression and nothing can be concluded about the
    /// reference targets.
    fn retained_parts(&self, expression: &str, resource_type: &str) -> Option<Vec<String>> {
        let parts: Vec<String> = split_union_members(expression)
            .into_iter()
            .filter_map(|p| {
                // Abstract-base parts first: when `resource_type` is itself
                // "Resource", the literal prefix match below would keep the
                // unevaluable form.
                if let Some(rest) = strip_abstract_base_prefix(p) {
                    return Some(rest.into_owned());
                }
                // Check if this part starts with our resource type
                let matches_type = p.starts_with(resource_type)
                    && (p.len() == resource_type.len()
                        || p.chars().nth(resource_type.len()) == Some('.'));
                matches_type.then(|| p.to_string())
            })
            .collect();
        (!parts.is_empty()).then_some(parts)
    }

    /// The resource types a reference parameter is restricted to, if the
    /// definition restricts it at all.
    ///
    /// `simplify_resolve_pattern` has to strip `.where(resolve() is Patient)`
    /// before evaluation — `resolve()` cannot follow a reference out of the one
    /// resource being indexed. Stripping it silently widened the parameter:
    /// `Provenance.patient` is defined as `Provenance.target.where(resolve() is
    /// Patient)`, and indexing every `target` made `Provenance?patient=X` match
    /// a Provenance whose target is an *Encounter* with id X. On the benchmark
    /// corpus it also made `Provenance | patient` the second-largest parameter
    /// in the table at 1,626,336 rows — one per target, 1,626 per resource —
    /// nearly all of which no `patient` search should ever return.
    ///
    /// The type a reference points at is already in the reference string, so the
    /// restriction can be applied at extraction time without resolving anything.
    /// Returns `None` — meaning "do not filter" — unless EVERY retained union
    /// member carries a `resolve() is` clause; a member without one contributes
    /// unrestricted references, and dropping those would lose real index rows.
    fn resolve_target_types(&self, expression: &str, resource_type: &str) -> Option<Vec<String>> {
        let parts = self.retained_parts(expression, resource_type)?;
        let mut types = Vec::new();
        for part in &parts {
            let ty = resolve_target_type(part)?;
            if !types.contains(&ty) {
                types.push(ty);
            }
        }
        (!types.is_empty()).then_some(types)
    }

    /// Simplifies common `.where(resolve() is ResourceType)` patterns.
    ///
    /// In FHIR SearchParameters, patterns like `subject.where(resolve() is Patient)`
    /// are used to filter references by target type. Since we're extracting references
    /// for indexing (not actually resolving them), we can safely strip this pattern
    /// and just extract the reference value.
    fn simplify_resolve_pattern(&self, expr: &str) -> String {
        // Pattern: .where(resolve() is SomeType)
        // We want to remove this suffix since we just need the reference value
        if let Some(where_pos) = expr.find(".where(resolve()") {
            // Find the matching closing paren
            let after_where = &expr[where_pos..];
            if after_where.rfind(')').is_some() {
                // Return everything before .where(...)
                return expr[..where_pos].to_string();
            }
        }
        expr.to_string()
    }

    /// Keeps only the reference values whose target type the parameter allows.
    ///
    /// Conservative by construction: a value is dropped only when its type can
    /// be read off the reference AND is not in `allowed`. Contained (`#x`),
    /// `urn:uuid:` and bare-id references carry no type, so they are kept — a
    /// false positive costs a row, a false negative costs a search result.
    fn restrict_reference_targets(values: &mut Vec<ExtractedValue>, allowed: &[String]) {
        values.retain(|v| match &v.value {
            IndexValue::Reference {
                reference,
                resource_type,
                ..
            } => {
                // The converter already parses the plain forms; fall back for
                // the ones it does not (versioned references).
                let ty = resource_type
                    .as_deref()
                    .or_else(|| reference_target_type(reference));
                match ty {
                    Some(ty) => allowed.iter().any(|a| a == ty),
                    None => true,
                }
            }
            _ => true,
        });
    }

    /// The evaluation context for one resource: the resource converted into the
    /// evaluator's `EvaluationResult` tree, installed as `this`.
    ///
    /// This conversion is a full recursive copy of the resource — every string
    /// cloned, every JSON object rebuilt as a `HashMap` — so it is the single
    /// most expensive thing indexing does per resource, and the whole point of
    /// hoisting it is that one is enough for all of a resource's parameters.
    fn evaluation_context(resource: &Value) -> Result<EvaluationContext, ExtractionError> {
        let mut context = EvaluationContext::new_empty_with_default_version();
        context.set_this(json_to_evaluation_result(resource)?);
        Ok(context)
    }

    /// Evaluates an already-parsed expression against an already-built context.
    ///
    /// The error text is assembled exactly as
    /// `helios_fhirpath::evaluate_expression` assembled it, so
    /// `ExtractionError::FhirPathError` messages are unchanged by the split into
    /// parse-once / evaluate-many.
    fn evaluate_prepared(
        context: &EvaluationContext,
        ast: &FhirPathExpression,
        expression: &str,
    ) -> Result<Vec<Value>, ExtractionError> {
        let result = helios_fhirpath::evaluator::evaluate(ast, context, None).map_err(|e| {
            ExtractionError::FhirPathError {
                expression: expression.to_string(),
                message: format!(
                    "Failed to evaluate FHIRPath expression '{}': {}",
                    expression, e
                ),
            }
        })?;

        evaluation_result_to_json_values(&result)
    }

    /// Evaluates a FHIRPath expression against a resource using the
    /// helios-fhirpath evaluator, building a context and parsing the expression
    /// from scratch.
    ///
    /// Test-only: the indexing path goes through [`Self::prepared`] and
    /// [`Self::evaluate_prepared`] so that neither the parse nor the tree
    /// conversion is repeated per resource. The tests below still want to
    /// evaluate a one-off expression against a one-off resource.
    #[cfg(test)]
    fn evaluate_fhirpath(
        &self,
        resource: &Value,
        expression: &str,
    ) -> Result<Vec<Value>, ExtractionError> {
        let context = Self::evaluation_context(resource)?;
        let ast = parse_prepared(expression).map_err(|e| ExtractionError::FhirPathError {
            expression: expression.to_string(),
            message: e,
        })?;
        Self::evaluate_prepared(&context, &ast, expression)
    }

    /// The memoized preparation of `expression` for `resource_type`.
    ///
    /// See the [`PreparedExpression`] note for why this is sound and why it
    /// matters.
    fn prepared(&self, expression: &str, resource_type: &str) -> Arc<PreparedExpression> {
        let cacheable = expression.len() <= MAX_CACHED_EXPRESSION_BYTES;
        if cacheable
            && let Some(hit) = prepared_cache()
                .read()
                .get(&self.fhir_version)
                .and_then(|cache| cache.get(resource_type, expression))
        {
            return Arc::clone(hit);
        }

        // Rewrite choice-type casts (`value as Quantity` -> `valueQuantity`) so
        // they resolve against schema-less JSON, then filter to this resource
        // type, then parse.
        let rewritten = rewrite_choice_types(expression);
        let filtered = self.filter_expression_for_resource(&rewritten, resource_type);
        let ast = (!filtered.is_empty()).then(|| parse_prepared(&filtered));
        let target_types = self.resolve_target_types(&rewritten, resource_type);
        let root_keys = skippable_root_keys(&filtered, resource_type);
        let instant_split = match &ast {
            Some(Ok(_)) => split_instant_members(&filtered, resource_type, self.fhir_version),
            _ => None,
        };

        let entry = Arc::new(PreparedExpression {
            filtered,
            ast,
            target_types,
            root_keys,
            instant_split,
        });
        if cacheable {
            let weight = expression.len() + entry.filtered.len();
            prepared_cache()
                .write()
                .entry(self.fhir_version)
                .or_insert_with(|| ExpressionCache::new(MAX_PREPARED_ENTRIES, MAX_PREPARED_BYTES))
                .insert(resource_type, expression, Arc::clone(&entry), weight);
        }
        entry
    }

    /// The memoized preparation of a composite component's sub-expression.
    ///
    /// Component expressions are evaluated relative to a base instance, not to
    /// the resource root, so they are rewritten but never resource-type
    /// filtered — hence a cache keyed by the expression alone.
    fn prepared_component(&self, expression: &str) -> Arc<PreparedComponent> {
        let cacheable = expression.len() <= MAX_CACHED_EXPRESSION_BYTES;
        if cacheable && let Some(hit) = component_cache().read().get(COMPONENT_SCOPE, expression) {
            return Arc::clone(hit);
        }

        let rewritten = rewrite_choice_types(expression);
        let ast = parse_prepared(&rewritten);
        let entry = Arc::new(PreparedComponent { rewritten, ast });
        if cacheable {
            let weight = expression.len() + entry.rewritten.len();
            component_cache().write().insert(
                COMPONENT_SCOPE,
                expression,
                Arc::clone(&entry),
                weight,
            );
        }
        entry
    }
}

/// Search parameters whose spec `expression` names an element that is *not*
/// the data they filter on. They must never produce index rows, whatever the
/// expression says.
///
/// `_in` (R5/R6) is the whole set today. It carries `expression:
/// "Resource.id"`, but the parameter means "this resource is a member of the
/// referenced List or Group" — the id is a placeholder, not a filter target.
/// Indexing it writes one reference row per resource pointing at the resource
/// itself, so `?_in=42` would match `Patient/42` through the ordinary bare-id
/// reference branch and answer a membership question with an identity test,
/// while every reindex adds a junk row per resource. Membership is resolved
/// application-side instead (#638): the `_in` resolver reads the referenced
/// List or Group and rewrites the parameter into an `_id` filter, so the
/// spec expression stays a placeholder and `_in` stays out of the index.
///
/// This list is deliberately about *expressions that lie*, not about
/// `_`-prefixed parameters in general: `_id`, `_lastUpdated` and the `meta`
/// set carry truthful expressions and are indexed normally, and the
/// `SearchParamType::Special` parameters (`_filter`, `_has`, `_text`, …) ship
/// with an empty expression and are already skipped below.
const NON_INDEXABLE_PARAM_CODES: [&str; 1] = ["_in"];

/// The resource type in a `.where(resolve() is X)` clause, if the part has one.
fn resolve_target_type(part: &str) -> Option<String> {
    let start = part.find(".where(resolve() is ")? + ".where(resolve() is ".len();
    let rest = &part[start..];
    let end = rest.find(')')?;
    let ty = rest[..end].trim();
    // Only a plain resource type name is usable; anything else (a union, a
    // profile URL) leaves the parameter unrestricted.
    let plain = !ty.is_empty()
        && ty.starts_with(|c: char| c.is_ascii_uppercase())
        && ty.chars().all(|c| c.is_ascii_alphanumeric());
    plain.then(|| ty.to_string())
}

/// The resource type a reference string points at, when it is stated.
///
/// Handles the relative (`Patient/123`), versioned (`Patient/123/_history/2`)
/// and absolute (`http://host/fhir/Patient/123`) forms. Returns `None` for
/// contained (`#id`), `urn:` and bare-id references, whose type is not stated.
fn reference_target_type(reference: &str) -> Option<&str> {
    if reference.starts_with('#') || reference.starts_with("urn:") {
        return None;
    }
    let base = reference.split("/_history/").next().unwrap_or(reference);
    let mut segments = base.rsplitn(3, '/');
    let _id = segments.next()?;
    let ty = segments.next()?;
    let plain = !ty.is_empty()
        && ty.starts_with(|c: char| c.is_ascii_uppercase())
        && ty.chars().all(|c| c.is_ascii_alphanumeric());
    plain.then_some(ty)
}

/// Splits a FHIRPath expression into its top-level union (`|`) members.
///
/// A plain `split('|')` also cuts inside string literals and parentheses, and
/// the fragments it leaves are not parseable FHIRPath. That used to be
/// harmless — an unbalanced fragment matched no resource-type prefix and was
/// dropped — but the abstract-base strip accepts a fragment on its prefix
/// alone, so `Resource.x.where(v = 'a|b')` would hand the evaluator
/// `x.where(v = 'a`, whose parse error aborts extraction for *every* member of
/// that parameter, concrete ones included.
///
/// A `|` inside `(...)`, `[...]`, `'...'` (with `\'` escapes) or a backtick
/// delimited identifier therefore stays part of its member. Members are
/// returned trimmed.
pub(crate) fn split_union_members(expression: &str) -> Vec<&str> {
    let bytes = expression.as_bytes();
    let mut members = Vec::new();
    let mut start = 0usize;
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    let mut i = 0usize;

    while i < bytes.len() {
        let c = bytes[i];
        match quote {
            Some(q) => {
                // Skip an escaped character whole, so `\'` does not close the
                // literal and `\\` does not swallow the quote that follows.
                if c == b'\\' {
                    i += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                }
            }
            None => match c {
                b'\'' | b'`' => quote = Some(c),
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth -= 1,
                // `depth <= 0` rather than `== 0`: an expression with more
                // closing than opening parens must still split into members
                // rather than collapsing into one.
                b'|' if depth <= 0 => {
                    members.push(expression[start..i].trim());
                    start = i + 1;
                }
                _ => {}
            },
        }
        i += 1;
    }
    members.push(expression[start..].trim());
    members
}

/// Strips a leading abstract base type from one union member of a FHIRPath
/// expression, returning the resource-relative remainder.
///
/// The `Resource`-level SearchParameters carry expressions like
/// `Resource.meta.source` (`_source`) and `Resource.id` (`_id`). The FHIRPath
/// evaluator now resolves a leading `Resource.`/`DomainResource.` against any
/// resource that conforms to it (#640), so evaluation no longer needs this
/// strip. It is kept because the extractor uses it as a union-member
/// selector, not only as an evaluator workaround: `retained_parts` treats an
/// abstract member as "applies to every type" (so `Patient.name |
/// Resource.meta.source` keeps the abstract member on a Patient and drops
/// foreign-type members), and `resolve_target_types` and the composite-base
/// memo key are derived from the same filtered text (#523, #535).
///
/// Leading parentheses are carried across, so a parenthesized member
/// (`(Resource.meta.source)`) strips to `(meta.source)` rather than falling
/// through and silently extracting nothing. The closing parens sit in the
/// untouched remainder, so the member stays balanced.
///
/// Returns `None` for parts that are not abstract-base-prefixed, so concrete
/// prefixes (`Patient.name`) keep their normal filtering behaviour. The common
/// case borrows from `part`; only the forms needing reassembly allocate.
fn strip_abstract_base_prefix(part: &str) -> Option<Cow<'_, str>> {
    let open = part.len() - part.trim_start_matches('(').len();
    let (parens, body) = part.split_at(open);
    let body = body.trim_start();

    for base in ABSTRACT_BASE_TYPES {
        let Some(rest) = body.strip_prefix(base) else {
            continue;
        };
        let stripped: Cow<'_, str> = if let Some(path) = rest.strip_prefix('.') {
            Cow::Borrowed(path)
        } else if rest.is_empty() {
            // The bare type name selects the resource itself (composite base
            // expressions use this form, e.g. `Observation`).
            Cow::Borrowed("$this")
        } else if rest.starts_with(')') {
            Cow::Owned(format!("$this{rest}"))
        } else {
            // A concrete type that merely starts with the same letters
            // (`ResourceThing.name`) is not an abstract base.
            continue;
        };
        return Some(if parens.is_empty() {
            stripped
        } else {
            Cow::Owned(format!("{parens}{stripped}"))
        });
    }
    None
}

/// Where one union member of a prepared expression ends up, for
/// [`split_instant_members`].
enum MemberType {
    /// The member is a plain path to an `instant` element.
    Instant,
    /// The member is a plain path to a choice element (`effective[x]`) one of
    /// whose types is `instant`: its typed variants, each a member of its own,
    /// and whether that one is the `instant`.
    Choice(Vec<(String, bool)>),
    /// Anything else, evaluated as it is.
    Other,
}

/// Splits the union members of `filtered`, an expression already rewritten
/// and filtered for `resource_type`, into the members that reach an `instant`
/// element of `version` and the rest (#2962).
///
/// The extractor evaluates untyped JSON, so it cannot tell an `instant` from a
/// `dateTime` with the same text by the value. The element type is read off
/// the path instead, from the version's generated `FIELD_TYPES` table: a
/// member that is a plain dotted path (`DiagnosticReport.issued`, and the
/// `Observation.effectiveInstant` that `ofType(instant)` is rewritten to) is
/// followed field by field. A path ending at a choice element with an
/// `instant` type (`Observation.effective` in R4) is expanded into its typed
/// variants, so the `effectiveInstant` arm is told from the `effectiveDateTime`
/// one. Any other shape (a function call, an operator) is not followed and
/// keeps the range of its written precision, as before.
///
/// `None` when no member reaches an `instant`, or when the split forms do not
/// parse; then the whole expression is evaluated as before.
fn split_instant_members(
    filtered: &str,
    resource_type: &str,
    version: FhirVersion,
) -> Option<InstantSplit> {
    let table = helios_fhir::field_types(version)?;
    let mut instant = Vec::new();
    let mut rest = Vec::new();
    for member in split_union_members(filtered) {
        match member_type(member, resource_type, version, table) {
            MemberType::Instant => instant.push(member.to_string()),
            MemberType::Choice(variants) => {
                for (variant, is_instant) in variants {
                    if is_instant {
                        instant.push(variant);
                    } else {
                        rest.push(variant);
                    }
                }
            }
            MemberType::Other => rest.push(member.to_string()),
        }
    }
    if instant.is_empty() {
        return None;
    }
    let instant = parse_prepared(&instant.join(" | ")).ok()?;
    let rest = match rest.is_empty() {
        true => None,
        false => Some(parse_prepared(&rest.join(" | ")).ok()?),
    };
    Some(InstantSplit { instant, rest })
}

/// See [`split_instant_members`]. `member` is one union member, `table` the
/// version's `FIELD_TYPES`.
fn member_type(
    member: &str,
    resource_type: &str,
    version: FhirVersion,
    table: &[(&str, &str, &str, bool)],
) -> MemberType {
    let mut path = member.trim();
    while let Some(inner) = strip_enclosing_parens(path) {
        path = inner.trim();
    }
    // Rooted at the resource type, or relative to it (an abstract-base member
    // such as `meta.lastUpdated` after `Resource.` is stripped).
    let relative = match path.strip_prefix(resource_type) {
        Some(rest) => match rest.strip_prefix('.') {
            Some(rest) => rest,
            None => return MemberType::Other,
        },
        None => path,
    };
    let segments: Vec<&str> = relative.split('.').collect();
    if resource_type.is_empty()
        || !segments
            .iter()
            .all(|s| is_ident(s) && s.starts_with(|c: char| c.is_ascii_lowercase()))
    {
        return MemberType::Other;
    }
    let (leaf, parents) = segments.split_last().expect("split yields one segment");
    let mut parent = resource_type;
    for segment in parents {
        match helios_fhir::get_field_type(version, parent, segment) {
            Some((field_type, _)) => parent = field_type,
            None => return MemberType::Other,
        }
    }
    match helios_fhir::get_field_type(version, parent, leaf) {
        Some(("instant", _)) => return MemberType::Instant,
        // A choice element is either absent from the table or listed with the
        // generated choice enum as its type (`Observation.effective` is
        // `ObservationEffective`). Any other type is an ordinary element,
        // whatever fields happen to extend its name.
        Some((field_type, _))
            if field_type
                .strip_prefix(parent)
                .is_none_or(|rest| !is_type_suffix(rest, leaf)) =>
        {
            return MemberType::Other;
        }
        _ => {}
    }
    // A choice element: its typed variants are the fields named the element
    // plus the type, capitalized (`effective` → `effectiveInstant`).
    let variants: Vec<(&str, &str)> = table
        .iter()
        .filter(|(p, field, field_type, _)| {
            *p == parent
                && field
                    .strip_prefix(*leaf)
                    .is_some_and(|suffix| is_type_suffix(suffix, field_type))
        })
        .map(|(_, field, field_type, _)| (*field, *field_type))
        .collect();
    if !variants.iter().any(|(_, t)| *t == "instant") {
        return MemberType::Other;
    }
    let prefix = &path[..path.len() - leaf.len()];
    MemberType::Choice(
        variants
            .into_iter()
            .map(|(field, field_type)| (format!("{prefix}{field}"), field_type == "instant"))
            .collect(),
    )
}

/// Whether `suffix` is `field_type` with its first letter capitalized: the
/// suffix of a choice variant's name (`Instant` for `instant`, `Period` for
/// `Period`).
fn is_type_suffix(suffix: &str, field_type: &str) -> bool {
    let mut chars = field_type.chars();
    match chars.next() {
        Some(first) => {
            suffix.len() == field_type.len()
                && suffix.starts_with(first.to_ascii_uppercase())
                && suffix[first.len_utf8()..] == *chars.as_str()
        }
        None => false,
    }
}

/// Rewrites FHIRPath choice-type casts to concrete element names.
///
/// The extractor evaluates expressions against schema-less JSON, where a cast
/// like `value as Quantity` cannot resolve `value` to the stored `valueQuantity`
/// field. FHIR choice elements are serialized as `<element><Type>` (e.g.
/// `valueQuantity`, `medicationCodeableConcept`, `occurrenceDateTime`), so we
/// rewrite the three cast forms used in SearchParameter expressions to that
/// concrete name:
///
/// - `(Observation.value as Quantity)` → `Observation.valueQuantity`
/// - `value.as(Quantity)`              → `valueQuantity`
/// - `Observation.value.ofType(Quantity)` → `Observation.valueQuantity`
/// - `Observation.value as Quantity`   → `Observation.valueQuantity`
///
/// (The loader normalizes the `X as Type` form to `X.ofType(Type)`, so that
/// form is what usually reaches the extractor.)
///
/// Stripping the parentheses in the `(... as Type)` form is intentional: it also
/// lets `filter_expression_for_resource` recognize the `ResourceType.` prefix,
/// which it otherwise drops for parenthesized union members.
fn rewrite_choice_types(expression: &str) -> String {
    static AS_FN: OnceLock<Regex> = OnceLock::new();
    static OF_TYPE: OnceLock<Regex> = OnceLock::new();
    static PAREN_AS: OnceLock<Regex> = OnceLock::new();
    static BARE_AS: OnceLock<Regex> = OnceLock::new();

    let path = r"[A-Za-z_][A-Za-z0-9_.]*";
    let ty = r"[A-Za-z][A-Za-z0-9]*";
    let as_fn =
        AS_FN.get_or_init(|| Regex::new(&format!(r"({path})\.as\(\s*({ty})\s*\)")).unwrap());
    let of_type =
        OF_TYPE.get_or_init(|| Regex::new(&format!(r"({path})\.ofType\(\s*({ty})\s*\)")).unwrap());
    let paren_as =
        PAREN_AS.get_or_init(|| Regex::new(&format!(r"\(\s*({path})\s+as\s+({ty})\s*\)")).unwrap());
    let bare_as = BARE_AS.get_or_init(|| Regex::new(&format!(r"({path})\s+as\s+({ty})")).unwrap());

    let concrete = |caps: &regex::Captures| -> String {
        let base = &caps[1];
        let type_name = &caps[2];
        let mut chars = type_name.chars();
        let capitalized = match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => String::new(),
        };
        format!("{}{}", base, capitalized)
    };

    // `.as(Type)` / `.ofType(Type)` and `(path as Type)` first (the latter also
    // drops parens), then any remaining bare `path as Type`.
    let step1 = as_fn.replace_all(expression, &concrete);
    let step2 = of_type.replace_all(&step1, &concrete);
    let step3 = paren_as.replace_all(&step2, &concrete);
    bare_as.replace_all(&step3, &concrete).into_owned()
}

/// Functions that map an Empty input to Empty, so a navigation ending in one
/// of them is still Empty when its root key is absent. Deliberately not
/// `exists()`, `empty()`, `count()`, `not()` or anything else that produces a
/// value from nothing.
const EMPTY_PRESERVING_FUNCTIONS: [&str; 10] = [
    "where",
    "as",
    "ofType",
    "resolve",
    "first",
    "last",
    "extension",
    "select",
    "children",
    "is",
];

/// `s` without its outer parentheses when the first `(` closes at the last
/// character, as in `(Bundle.timestamp)`; `None` otherwise, as for
/// `(start | requestedPeriod.start).first()`, whose first `(` closes earlier.
fn strip_enclosing_parens(s: &str) -> Option<&str> {
    let inner = s.strip_prefix('(')?.strip_suffix(')')?;
    let mut depth = 0usize;
    for c in inner.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.checked_sub(1)?,
            _ => {}
        }
    }
    (depth == 0).then_some(inner)
}

fn is_ident(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The top-level JSON key one union member of `filtered` reads, when the
/// member is `Type.key` followed only by `.ident` steps and
/// [`EMPTY_PRESERVING_FUNCTIONS`] calls. `None` for any other shape — a
/// member not rooted at the type (`id`, `meta.profile`), an operator, or a
/// function that can produce a value from an empty input.
fn skippable_root_key(member: &str, resource_type: &str) -> Option<String> {
    if resource_type.is_empty() {
        return None;
    }
    let mut m = member.trim();
    while m.starts_with('(') && m.ends_with(')') {
        m = m[1..m.len() - 1].trim();
    }
    let rest = m.strip_prefix(resource_type)?.strip_prefix('.')?;
    // Split into `.`-separated steps at parenthesis depth 0.
    let mut steps: Vec<&str> = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    let mut in_str = false;
    for (i, c) in rest.char_indices() {
        match c {
            '\'' => in_str = !in_str,
            '(' if !in_str => depth += 1,
            ')' if !in_str => depth -= 1,
            '.' if !in_str && depth == 0 => {
                steps.push(&rest[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if depth != 0 || in_str {
        return None;
    }
    steps.push(&rest[start..]);
    let first = steps.first()?;
    if !is_ident(first) {
        return None;
    }
    for step in &steps[1..] {
        if is_ident(step) {
            continue;
        }
        let (name, args) = step.split_once('(')?;
        if !args.ends_with(')') || !EMPTY_PRESERVING_FUNCTIONS.contains(&name) {
            return None;
        }
    }
    Some((*first).to_string())
}

/// Whether evaluating a navigation rooted at `key` against `obj` is certainly
/// Empty: the key is absent, and so is anything the evaluator could resolve
/// it to instead — a choice-type variant (`effective` → `effectiveDateTime`,
/// `polymorphic_access::access_polymorphic_element`) or the primitive
/// extension sibling (`birthDate` → `_birthDate`, `evaluator.rs` extension
/// handling).
fn root_key_absent(obj: &serde_json::Map<String, Value>, key: &str) -> bool {
    if obj.contains_key(key) {
        return false;
    }
    !obj.keys().any(|k| {
        (k.len() > key.len()
            && k.starts_with(key)
            && k[key.len()..].starts_with(|c: char| c.is_ascii_uppercase()))
            || (k.len() == key.len() + 1 && k.starts_with('_') && &k[1..] == key)
    })
}

/// [`skippable_root_key`] for every union member, or `None` if any member is
/// not of that shape.
fn skippable_root_keys(filtered: &str, resource_type: &str) -> Option<Vec<String>> {
    if filtered.is_empty() {
        return None;
    }
    split_union_members(filtered)
        .into_iter()
        .map(|m| skippable_root_key(m, resource_type))
        .collect()
}

/// The members of a composite base `filtered` when each one is either the
/// resource type itself (`None`) or `Type.key` (`Some(key)`) — the only two
/// shapes the R4 spec's 46 composite parameters use. `None` for any other
/// shape, which [`SearchParameterExtractor::extract_composite`] evaluates.
fn simple_base_members<'a>(filtered: &'a str, resource_type: &str) -> Option<Vec<Option<&'a str>>> {
    if filtered.is_empty() || resource_type.is_empty() {
        return None;
    }
    split_union_members(filtered)
        .into_iter()
        .map(|m| {
            let mut m = m.trim();
            while m.starts_with('(') && m.ends_with(')') {
                m = m[1..m.len() - 1].trim();
            }
            let rest = m.strip_prefix(resource_type)?;
            if rest.is_empty() {
                return Some(None);
            }
            let key = rest.strip_prefix('.')?;
            is_ident(key).then_some(Some(key))
        })
        .collect()
}

/// [`simple_base_members`], but only when reading each `Type.key` straight
/// off `resource` agrees with the evaluator: the key is present, or it is
/// absent along with every choice-type variant (`value` → `valueQuantity`)
/// and primitive extension sibling the evaluator could resolve it to
/// ([`root_key_absent`]). `None` sends the base to the general path.
fn fast_base_members<'a>(
    filtered: &'a str,
    resource_type: &str,
    resource: &Value,
) -> Option<Vec<Option<&'a str>>> {
    simple_base_members(filtered, resource_type).filter(|members| {
        members.iter().flatten().all(|key| {
            resource.get(*key).is_some()
                || resource
                    .as_object()
                    .is_some_and(|obj| root_key_absent(obj, key))
        })
    })
}

/// Converts a serde_json::Value to an EvaluationResult.
fn json_to_evaluation_result(value: &Value) -> Result<EvaluationResult, ExtractionError> {
    match value {
        Value::Null => Ok(EvaluationResult::Empty),
        Value::Bool(b) => Ok(EvaluationResult::boolean(*b)),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(EvaluationResult::integer(i))
            } else if let Some(f) = n.as_f64() {
                // From the number's text: `Decimal::try_from(f64)` keeps only about 15 digits.
                let text = n.to_string();
                let decimal = text
                    .parse::<Decimal>()
                    .or_else(|_| Decimal::from_scientific(&text))
                    .or_else(|_| Decimal::try_from(f))
                    .map_err(|e| ExtractionError::ConversionError {
                        message: format!("Invalid decimal: {}", e),
                    })?;
                Ok(EvaluationResult::decimal(decimal))
            } else {
                Err(ExtractionError::ConversionError {
                    message: "Invalid number".to_string(),
                })
            }
        }
        Value::String(s) => Ok(EvaluationResult::string(s.clone())),
        Value::Array(arr) => {
            let results: Result<Vec<_>, _> = arr.iter().map(json_to_evaluation_result).collect();
            Ok(EvaluationResult::collection(results?))
        }
        Value::Object(obj) => {
            let mut map = HashMap::new();
            for (key, val) in obj {
                let eval_val = json_to_evaluation_result(val)?;
                map.insert(key.clone(), eval_val);
            }
            Ok(EvaluationResult::Object {
                map,
                type_info: None,
            })
        }
    }
}

/// The `f64` nearest to `d`. Parsing the decimal's text rounds correctly;
/// `Decimal`'s own conversion can land on a neighbouring `f64`.
fn decimal_to_f64(d: &Decimal) -> f64 {
    d.to_string().parse().unwrap_or(0.0)
}

/// Converts an EvaluationResult back to JSON values for the converter.
fn evaluation_result_to_json_values(
    result: &EvaluationResult,
) -> Result<Vec<Value>, ExtractionError> {
    match result {
        EvaluationResult::Empty => Ok(Vec::new()),
        EvaluationResult::Boolean(b, _, _) => Ok(vec![Value::Bool(*b)]),
        EvaluationResult::String(s, _, _) => Ok(vec![Value::String(s.clone())]),
        EvaluationResult::Integer(i, _, _) => Ok(vec![Value::Number((*i).into())]),
        EvaluationResult::Integer64(i, _, _) => Ok(vec![Value::Number((*i).into())]),
        EvaluationResult::Decimal(d, _, _) => {
            let f = decimal_to_f64(d);
            Ok(vec![Value::Number(
                serde_json::Number::from_f64(f).unwrap_or_else(|| serde_json::Number::from(0)),
            )])
        }
        // A decimal beyond rust_decimal's range (`1e999999999`) has no numeric
        // index value; index nothing rather than a wrong number (#2716).
        EvaluationResult::OutOfRangeDecimal(..) => Ok(Vec::new()),
        EvaluationResult::Date(s, _, _) => Ok(vec![Value::String(s.clone())]),
        EvaluationResult::DateTime(s, _, _) => Ok(vec![Value::String(s.clone())]),
        EvaluationResult::Time(s, _, _) => Ok(vec![Value::String(s.clone())]),
        EvaluationResult::Quantity(value, unit, _, _) => {
            let f = decimal_to_f64(value);
            Ok(vec![serde_json::json!({
                "value": f,
                "unit": unit
            })])
        }
        EvaluationResult::Collection { items, .. } => {
            let mut values = Vec::new();
            for item in items {
                values.extend(evaluation_result_to_json_values(item)?);
            }
            Ok(values)
        }
        EvaluationResult::Object { map, .. } => {
            // Convert object back to JSON
            let mut obj = serde_json::Map::new();
            for (key, val) in map {
                let json_vals = evaluation_result_to_json_values(val)?;
                // Check if the original value was a Collection - if so, preserve it as an array
                // even if it has only one element, since FHIR arrays should stay as arrays
                let is_collection = matches!(val, EvaluationResult::Collection { .. });
                if is_collection {
                    // Always preserve arrays as arrays
                    obj.insert(key.clone(), Value::Array(json_vals));
                } else if json_vals.len() == 1 {
                    obj.insert(key.clone(), json_vals.into_iter().next().unwrap());
                } else if !json_vals.is_empty() {
                    obj.insert(key.clone(), Value::Array(json_vals));
                }
            }
            Ok(vec![Value::Object(obj)])
        }
    }
}

impl std::fmt::Debug for SearchParameterExtractor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchParameterExtractor").finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logged_extraction_errors_are_truncated() {
        let short = "FHIRPath error evaluating 'name': boom";
        assert_eq!(truncate_for_log(&short), short);

        // A rejected 2000-term expression is echoed back in the error text.
        let long = format!(
            "FHIRPath error evaluating '1{}': too deep",
            " + 1".repeat(2000)
        );
        let logged = truncate_for_log(&long);
        assert!(logged.chars().count() < MAX_LOGGED_ERROR_CHARS + 40);
        assert!(logged.starts_with("FHIRPath error evaluating '1 + 1"));
        assert!(logged.ends_with(&format!("({} chars total)", long.chars().count())));
    }

    #[test]
    fn composite_keeps_points_and_degenerate_ranges_only() {
        use crate::search::QuantityHigh;
        let q = |value: f64, high: QuantityHigh| IndexValue::Quantity {
            value,
            unit: None,
            system: None,
            code: None,
            high,
        };
        assert!(is_composite_representable(&q(5.0, QuantityHigh::Point)));
        assert!(is_composite_representable(&q(5.0, QuantityHigh::At(5.0))));
        assert!(!is_composite_representable(&q(5.0, QuantityHigh::At(6.0))));
        assert!(!is_composite_representable(&q(5.0, QuantityHigh::Open)));
        assert!(!is_composite_representable(&q(
            crate::search::range::QUANTITY_OPEN_LOW,
            QuantityHigh::At(5.0)
        )));
        assert!(is_composite_representable(&IndexValue::String("x".into())));
    }

    #[test]
    fn incomplete_composite_groups_are_dropped_and_plain_values_kept() {
        let token = |group: u32, slot: u8, arity: u8| {
            ExtractedValue::new(
                "code-value-quantity",
                "http://x/code-value-quantity",
                SearchParamType::Composite,
                IndexValue::Token {
                    system: Some("http://loinc.org".into()),
                    code: "1234".into(),
                    display: None,
                    identifier_type_system: None,
                    identifier_type_code: None,
                },
            )
            .with_composite_group(group)
            .with_composite_slot(slot)
            .with_composite_arity(arity)
        };
        let quantity = |group: u32| {
            ExtractedValue::new(
                "code-value-quantity",
                "http://x/code-value-quantity",
                SearchParamType::Composite,
                IndexValue::Quantity {
                    value: 5.0,
                    unit: Some("kg".into()),
                    system: None,
                    code: None,
                    high: crate::search::QuantityHigh::Point,
                },
            )
            .with_composite_group(group)
            .with_composite_slot(1)
            .with_composite_arity(2)
        };
        let plain = ExtractedValue::new(
            "code",
            "http://x/code",
            SearchParamType::Token,
            IndexValue::Token {
                system: None,
                code: "1234".into(),
                display: None,
                identifier_type_system: None,
                identifier_type_code: None,
            },
        );
        // Group 0 is complete (token + quantity); group 1 has only its code;
        // group 2 has two codings but still only one axis.
        let values = vec![
            plain.clone(),
            token(0, 1, 2),
            quantity(0),
            token(1, 1, 2),
            token(2, 1, 2),
            token(2, 1, 2),
            // No arity: the legacy rule keeps any non-empty group.
            token(3, 1, 2)
                .with_composite_arity(0)
                .with_composite_group(3),
        ];
        let mut legacy = values[6].clone();
        legacy.composite_arity = None;
        let mut values = values;
        values[6] = legacy;

        let kept = drop_incomplete_composites(values);
        let groups: Vec<Option<u32>> = kept.iter().map(|v| v.composite_group).collect();
        assert_eq!(groups, vec![None, Some(0), Some(0), Some(3)]);
        assert_eq!(kept[0].param_name, "code");
    }
    use crate::search::loader::SearchParameterLoader;
    use helios_fhir::FhirVersion;
    use serde_json::json;
    use std::path::PathBuf;

    /// The date index values `param` extracts from `resource`, as
    /// `(value, end)`.
    fn date_ends(
        extractor: &SearchParameterExtractor,
        resource: &Value,
        param: &str,
    ) -> Vec<(String, crate::search::DateEnd)> {
        let resource_type = resource["resourceType"].as_str().unwrap();
        let mut ends: Vec<_> = extractor
            .extract(resource, resource_type)
            .unwrap()
            .into_iter()
            .filter(|v| v.param_name == param)
            .filter_map(|v| match v.value {
                IndexValue::Date { value, end, .. } => Some((value, end)),
                _ => None,
            })
            .collect();
        ends.sort_by(|a, b| a.0.cmp(&b.0));
        ends
    }

    /// #2962: a value of an `instant` element is indexed as a point, a
    /// `dateTime` with the same text as its whole second. The element type
    /// comes from the version's `FIELD_TYPES`: a plain path, and the
    /// `instant` arm of a choice in the same parameter as a `dateTime` arm.
    #[cfg(feature = "R4")]
    #[test]
    fn instant_elements_are_indexed_as_points_r4() {
        use crate::search::DateEnd::{Point, Precision};
        let extractor = create_test_extractor_for(FhirVersion::R4);
        let at = "2020-01-01T10:00:00Z";
        let point = vec![(at.to_string(), Point)];
        let range = vec![(at.to_string(), Precision)];

        let report = json!({
            "resourceType": "DiagnosticReport", "id": "r", "status": "final",
            "code": {"text": "c"}, "issued": at, "effectiveDateTime": at,
        });
        assert_eq!(date_ends(&extractor, &report, "issued"), point);
        assert_eq!(date_ends(&extractor, &report, "date"), range);

        for (field, expected) in [("effectiveInstant", &point), ("effectiveDateTime", &range)] {
            let observation = json!({
                "resourceType": "Observation", "id": "o", "status": "final",
                "code": {"text": "c"}, field: at,
            });
            assert_eq!(
                &date_ends(&extractor, &observation, "date"),
                expected,
                "Observation.{field}"
            );
        }
        // The choice is still read in full: a Period arm is still a range.
        let observation = json!({
            "resourceType": "Observation", "id": "o", "status": "final",
            "code": {"text": "c"},
            "effectivePeriod": {"start": "2020-01-01", "end": "2020-02-01"},
        });
        assert_eq!(
            date_ends(&extractor, &observation, "date"),
            vec![(
                "2020-01-01".to_string(),
                crate::search::DateEnd::At("2020-02-01".to_string())
            )]
        );

        // The other R4 `instant` targets #2962 names.
        for (resource, param) in [
            (
                json!({"resourceType": "DocumentReference", "id": "d", "status": "current",
                    "content": [{"attachment": {"url": "x"}}], "date": at}),
                "date",
            ),
            (
                json!({"resourceType": "Appointment", "id": "a", "status": "booked",
                    "participant": [], "start": at}),
                "date",
            ),
            (
                json!({"resourceType": "Slot", "id": "s", "status": "free",
                    "schedule": {"reference": "Schedule/x"}, "start": at, "end": at}),
                "start",
            ),
            (
                json!({"resourceType": "Bundle", "id": "b", "type": "collection",
                    "timestamp": at}),
                "timestamp",
            ),
            (
                json!({"resourceType": "AuditEvent", "id": "e", "type": {"code": "x"},
                    "recorded": at, "agent": [], "source": {"observer": {}}}),
                "date",
            ),
            (
                json!({"resourceType": "Provenance", "id": "p", "target": [],
                    "recorded": at, "agent": []}),
                "recorded",
            ),
        ] {
            assert_eq!(
                date_ends(&extractor, &resource, param),
                point,
                "{}?{param}",
                resource["resourceType"]
            );
        }

        // An `instant` too coarse to be valid keeps the range it says.
        let report = json!({
            "resourceType": "DiagnosticReport", "id": "r", "status": "final",
            "code": {"text": "c"}, "issued": "2020-01-01",
        });
        assert_eq!(
            date_ends(&extractor, &report, "issued"),
            vec![("2020-01-01".to_string(), Precision)]
        );
    }

    /// R5 writes the choice as `Observation.effective.ofType(instant)`, which
    /// the choice rewrite turns into `Observation.effectiveInstant`.
    #[cfg(feature = "R5")]
    #[test]
    fn instant_elements_are_indexed_as_points_r5() {
        use crate::search::DateEnd::{Point, Precision};
        let extractor = create_test_extractor_for(FhirVersion::R5);
        let at = "2020-01-01T10:00:00Z";
        for (field, end) in [
            ("effectiveInstant", Point),
            ("effectiveDateTime", Precision),
        ] {
            let observation = json!({
                "resourceType": "Observation", "id": "o", "status": "final",
                "code": {"text": "c"}, field: at,
            });
            assert_eq!(
                date_ends(&extractor, &observation, "date"),
                vec![(at.to_string(), end)],
                "Observation.{field}"
            );
        }
        let report = json!({
            "resourceType": "DiagnosticReport", "id": "r", "status": "final",
            "code": {"text": "c"}, "issued": at,
        });
        assert_eq!(
            date_ends(&extractor, &report, "issued"),
            vec![(at.to_string(), Point)]
        );
    }

    /// R6 makes `DiagnosticReport.issued` a `dateTime`, so the same report
    /// keeps its one-second range there: the element type is the version's.
    #[cfg(feature = "R6")]
    #[test]
    fn diagnostic_report_issued_is_a_date_time_in_r6() {
        let extractor = create_test_extractor_for(FhirVersion::R6);
        let at = "2020-01-01T10:00:00Z";
        let report = json!({
            "resourceType": "DiagnosticReport", "id": "r", "status": "final",
            "code": {"text": "c"}, "issued": at,
        });
        assert_eq!(
            date_ends(&extractor, &report, "issued"),
            vec![(at.to_string(), crate::search::DateEnd::Precision)]
        );
    }

    #[test]
    fn member_types_follow_the_field_types() {
        let version = FhirVersion::default_enabled();
        let table = helios_fhir::field_types(version).unwrap();
        let kind = |member: &str, rt: &str| match member_type(member, rt, version, table) {
            MemberType::Instant => "instant".to_string(),
            MemberType::Choice(variants) => variants
                .iter()
                .map(|(v, i)| format!("{v}{}", if *i { "!" } else { "" }))
                .collect::<Vec<_>>()
                .join(","),
            MemberType::Other => "other".to_string(),
        };
        // `meta` is inherited from Resource; `lastUpdated` is an `instant`.
        assert_eq!(kind("meta.lastUpdated", "Patient"), "instant");
        assert_eq!(kind("Patient.meta.lastUpdated", "Patient"), "instant");
        assert_eq!(kind("(Bundle.timestamp)", "Bundle"), "instant");
        assert_eq!(kind("((Bundle.timestamp))", "Bundle"), "instant");
        assert_eq!(strip_enclosing_parens("(a | b).first()"), None);
        assert_eq!(strip_enclosing_parens("(a) | (b)"), None);
        assert_eq!(strip_enclosing_parens("((a) | (b))"), Some("(a) | (b)"));
        // `(X as T)`, the commonest enclosed form in the spec bundles: it is
        // stripped, and what is left is not a plain path.
        assert_eq!(
            strip_enclosing_parens("(Observation.value as dateTime)"),
            Some("Observation.value as dateTime")
        );
        assert_eq!(
            kind("(Observation.value as dateTime)", "Observation"),
            "other"
        );
        // Unbalanced input is left alone.
        assert_eq!(strip_enclosing_parens("((a)"), None);
        assert_eq!(strip_enclosing_parens("(a))"), None);
        assert_eq!(strip_enclosing_parens("(a"), None);
        assert_eq!(kind("Patient.birthDate", "Patient"), "other");
        // A choice without an `instant` type is not expanded.
        assert_eq!(kind("Patient.deceased", "Patient"), "other");
        // Shapes that are not a plain path, or not rooted at the type.
        assert_eq!(kind("Bundle.timestamp.first()", "Bundle"), "other");
        assert_eq!(kind("Slot.start", "Bundle"), "other");
        assert_eq!(kind("BundleX.timestamp", "Bundle"), "other");
        assert_eq!(kind("Bundle", "Bundle"), "other");
        assert_eq!(kind("$this.timestamp", "Bundle"), "other");
        assert_eq!(kind("Bundle.nope.timestamp", "Bundle"), "other");
    }

    #[test]
    fn skippable_root_keys_accepts_pure_navigation_only() {
        let k = |e: &str| skippable_root_keys(e, "Patient");
        assert_eq!(k("Patient.name"), Some(vec!["name".to_string()]));
        assert_eq!(k("Patient.name.given"), Some(vec!["name".to_string()]));
        assert_eq!(
            k("Patient.telecom.where(system='phone')"),
            Some(vec!["telecom".to_string()])
        );
        assert_eq!(
            k("(Patient.deceasedDateTime) | (Patient.deceasedBoolean)"),
            Some(vec![
                "deceasedDateTime".to_string(),
                "deceasedBoolean".to_string()
            ])
        );
        assert_eq!(
            k("Patient.link.other.where(resolve() is Patient)"),
            Some(vec!["link".to_string()])
        );
        // Anything that can produce a value from Empty must not be skipped.
        assert_eq!(
            k("Patient.deceased.exists() and Patient.deceased != false"),
            None
        );
        assert_eq!(k("Patient.name.exists()"), None);
        assert_eq!(k("Patient"), None);
        assert_eq!(k("id"), None);
        assert_eq!(k("meta.profile"), None);
        assert_eq!(k("Patient.name | Encounter.subject"), None);
        assert_eq!(k(""), None);
    }

    #[test]
    fn root_key_absent_respects_choice_variants_and_extension_siblings() {
        let obj = serde_json::json!({
            "resourceType": "Observation",
            "effectiveDateTime": "2020-01-01",
            "_issued": {"extension": []},
            "code": {}
        });
        let obj = obj.as_object().unwrap();
        assert!(!root_key_absent(obj, "code"));
        assert!(!root_key_absent(obj, "effective"), "choice variant present");
        assert!(!root_key_absent(obj, "issued"), "_issued sibling present");
        assert!(root_key_absent(obj, "component"));
        assert!(
            root_key_absent(obj, "eff"),
            "prefix without a type suffix is not a variant"
        );
    }

    #[test]
    fn choice_rooted_date_param_is_still_indexed() {
        // `date` on Observation is `Observation.effective`: the JSON key is
        // `effectiveDateTime`, resolved by the evaluator's polymorphic
        // access. The root-absent skip must not swallow it (it did once:
        // 1,267,037 vs 1,287,037 rows on the 72k bench).
        let extractor = create_test_extractor();
        let obs = serde_json::json!({
            "resourceType": "Observation",
            "id": "o1",
            "status": "final",
            "code": {"coding": [{"system": "http://loinc.org", "code": "8302-2"}]},
            "effectiveDateTime": "2020-01-02T03:04:05Z"
        });
        let values = extractor.extract(&obs, "Observation").unwrap();
        assert!(
            values.iter().any(|v| v.param_name == "date"),
            "date must be extracted from effectiveDateTime: {values:?}"
        );
    }

    #[test]
    fn root_absent_skip_is_sound_for_every_registered_parameter() {
        // The skip in `extract_for_param_in` stands in for the evaluator
        // whenever a parameter's root keys are all absent. For that to lose
        // nothing, every such expression in the registry must evaluate to
        // nothing against a resource carrying none of its root keys — which
        // is the claim `EMPTY_PRESERVING_FUNCTIONS` makes about the functions
        // it lists. Check it for every active parameter of every resource
        // type the spec registry knows, against a bare `{resourceType, id}`.
        let extractor = create_test_extractor();
        let per_type: Vec<(String, Vec<Arc<SearchParameterDefinition>>)> = {
            let registry = extractor.registry.read();
            registry
                .resource_types()
                .into_iter()
                .map(|rt| {
                    let params = registry.get_active_params(&rt);
                    (rt, params)
                })
                .collect()
        };
        let mut skippable = 0usize;
        let mut evaluated = 0usize;
        for (rt, params) in &per_type {
            let resource = json!({"resourceType": rt, "id": "x"});
            let obj = resource.as_object().unwrap();
            let context = SearchParameterExtractor::evaluation_context(&resource).unwrap();
            for p in params {
                if matches!(p.param_type, SearchParamType::Composite) || p.expression.is_empty() {
                    continue;
                }
                let prepared = extractor.prepared(&p.expression, rt);
                let Some(Ok(ast)) = prepared.ast.as_ref() else {
                    continue;
                };
                evaluated += 1;
                let Some(keys) = prepared.root_keys.as_deref() else {
                    continue;
                };
                if !keys.iter().all(|k| root_key_absent(obj, k)) {
                    // `root_key_absent` is conservative: `CompartmentDefinition
                    // .resource` sees `resourceType` as a possible choice-type
                    // variant of `resource`, so its skip never fires. Nothing
                    // to check then — the evaluator runs as before.
                    continue;
                }
                let values =
                    SearchParameterExtractor::evaluate_prepared(&context, ast, &prepared.filtered)
                        .unwrap_or_else(|e| {
                            panic!("{rt}/{}: `{}` failed: {e}", p.code, prepared.filtered)
                        });
                assert!(
                    values.is_empty(),
                    "{rt}/{}: `{}` yields {values:?} although its root keys {keys:?} are absent",
                    p.code,
                    prepared.filtered
                );
                skippable += 1;
            }
        }
        assert!(
            skippable > 500 && skippable < evaluated,
            "spec registry expected: {skippable} skippable of {evaluated} evaluated parameters"
        );
    }

    #[test]
    fn simple_base_members_recognises_type_and_type_key() {
        fn m(e: &str) -> Option<Vec<Option<String>>> {
            simple_base_members(e, "Observation")
                .map(|v| v.into_iter().map(|o| o.map(str::to_string)).collect())
        }
        assert_eq!(m("Observation"), Some(vec![None]));
        assert_eq!(
            m("Observation.component"),
            Some(vec![Some("component".to_string())])
        );
        assert_eq!(
            m("Observation | Observation.component"),
            Some(vec![None, Some("component".to_string())])
        );
        assert_eq!(m("Observation.component.code"), None);
        assert_eq!(m("Observation.component.where(code.exists())"), None);
        assert_eq!(m(""), None);
    }

    #[test]
    fn composite_fast_path_matches_generic_path() {
        // Same resource, same registry: the JSON-side base instances must
        // produce exactly the rows the FHIRPath-evaluated bases produced.
        let extractor = create_test_extractor();
        let obs = serde_json::json!({
            "resourceType": "Observation",
            "id": "o1",
            "status": "final",
            "code": {"coding": [{"system": "http://loinc.org", "code": "85354-9"}]},
            "component": [
                {"code": {"coding": [{"system": "http://loinc.org", "code": "8480-6"}]},
                 "valueQuantity": {"value": 120, "unit": "mmHg", "system": "http://unitsofmeasure.org", "code": "mm[Hg]"}},
                {"code": {"coding": [{"system": "http://loinc.org", "code": "8462-4"}]},
                 "valueQuantity": {"value": 80, "unit": "mmHg", "system": "http://unitsofmeasure.org", "code": "mm[Hg]"}},
                {"code": {"coding": [{"system": "http://loinc.org", "code": "8462-4"}]},
                 "valueQuantity": {"value": 80, "unit": "mmHg", "system": "http://unitsofmeasure.org", "code": "mm[Hg]"}}
            ]
        });
        let fast = extractor.extract(&obs, "Observation").unwrap();
        // General path: evaluate each base through FHIRPath and seed
        // `composite_bases` with the resulting contexts, so `extract_composite`
        // finds them memoized and never consults the JSON-side fast path.
        let context = SearchParameterExtractor::evaluation_context(&obs).unwrap();
        let registry = extractor.registry.read();
        let mut generic = Vec::new();
        for p in registry.get_active_params("Observation") {
            if !matches!(p.param_type, SearchParamType::Composite) {
                continue;
            }
            let prepared = extractor.prepared(&p.expression, "Observation");
            let ast = prepared.ast.as_ref().unwrap().as_ref().unwrap();
            let nodes =
                SearchParameterExtractor::evaluate_prepared(&context, ast, &prepared.filtered)
                    .unwrap();
            let mut bases = HashMap::new();
            let mut ctxs = Vec::new();
            for n in &nodes {
                ctxs.push(BaseContext::Owned(
                    SearchParameterExtractor::evaluation_context(n).unwrap(),
                ));
            }
            bases.insert(prepared.filtered.clone(), ctxs);
            generic.extend(
                extractor
                    .extract_composite(&obs, &context, &mut bases, &p)
                    .unwrap(),
            );
        }
        let fast_comp: Vec<_> = fast
            .iter()
            .filter(|v| v.composite_group.is_some())
            .map(|v| {
                (
                    v.param_name.clone(),
                    v.composite_group,
                    v.composite_slot,
                    format!("{:?}", v.value),
                )
            })
            .collect();
        let generic_comp: Vec<_> = generic
            .iter()
            .map(|v| {
                (
                    v.param_name.clone(),
                    v.composite_group,
                    v.composite_slot,
                    format!("{:?}", v.value),
                )
            })
            .collect();
        assert!(!fast_comp.is_empty());
        assert_eq!(fast_comp, generic_comp);
    }

    #[test]
    fn rewrite_choice_types_handles_all_forms() {
        // `.as(Type)` form.
        assert_eq!(rewrite_choice_types("value.as(Quantity)"), "valueQuantity");
        // `.ofType(Type)` form (what the loader normalizes `as` to).
        assert_eq!(
            rewrite_choice_types("(Observation.value.ofType(Quantity))"),
            "(Observation.valueQuantity)"
        );
        // Parenthesized `as` form drops the parens.
        assert_eq!(
            rewrite_choice_types("(Observation.value as Quantity)"),
            "Observation.valueQuantity"
        );
        // Lower-case primitive type names are capitalized.
        assert_eq!(
            rewrite_choice_types("(RiskAssessment.occurrence as dateTime)"),
            "RiskAssessment.occurrenceDateTime"
        );
        // Unions are rewritten member-by-member; non-cast parts are untouched.
        assert_eq!(
            rewrite_choice_types("value.as(Quantity) | value.as(Range)"),
            "valueQuantity | valueRange"
        );
        assert_eq!(rewrite_choice_types("Observation.code"), "Observation.code");
    }

    /// The composite JSON fast path must not take a choice-element base
    /// (`Observation.value`), which the evaluator resolves polymorphically
    /// (`valueQuantity`) but `resource["value"]` does not: a custom composite
    /// on such a base would lose every row (combined-stack review F3).
    #[test]
    fn composite_fast_path_choice_base_matches_evaluator() {
        let extractor = create_test_extractor();
        let obs = serde_json::json!({
            "resourceType": "Observation", "id": "o1", "status": "final",
            "code": {"text": "x"},
            "valueQuantity": {"value": 120, "unit": "mmHg"}
        });
        let context = SearchParameterExtractor::evaluation_context(&obs).unwrap();
        let prepared = extractor.prepared("Observation.value", "Observation");
        let ast = prepared.ast.as_ref().unwrap().as_ref().unwrap();
        let evaluated =
            SearchParameterExtractor::evaluate_prepared(&context, ast, &prepared.filtered).unwrap();
        let members = fast_base_members(&prepared.filtered, "Observation", &obs);
        let fast_nodes = match &members {
            Some(members) => members
                .iter()
                .filter(|m| m.is_none_or(|k| obs.get(k).is_some_and(|v| !v.is_null())))
                .count(),
            None => evaluated.len(),
        };
        assert_eq!(
            fast_nodes,
            evaluated.len(),
            "fast path members {members:?} vs evaluator {evaluated:?}"
        );
    }

    fn create_test_extractor() -> SearchParameterExtractor {
        create_test_extractor_for(FhirVersion::R4)
    }

    /// A tenant SearchParameter whose expression overflows (a decimal product
    /// past the range, which used to panic in the evaluator) is recorded as a
    /// failure, and the resource's other parameters are still extracted.
    #[test]
    fn an_overflowing_parameter_fails_alone() {
        let extractor = create_test_extractor();
        for (name, expression) in [
            ("overflow-test", "79228162514264337593543950335.0 * 2"),
            ("overflow-test-power", "10.power(40)"),
        ] {
            extractor
                .registry
                .write()
                .register(
                    SearchParameterDefinition::new(
                        format!("http://example.org/{name}"),
                        name,
                        SearchParamType::Number,
                        expression,
                    )
                    .with_base(vec!["Patient"]),
                )
                .unwrap();
        }
        let resource = json!({
            "resourceType": "Patient", "id": "p", "name": [{"family": "Kept"}]
        });
        let extraction = extractor
            .extract_with_missing(&resource, "Patient")
            .unwrap();
        assert!(
            extraction
                .failures
                .iter()
                .any(|failure| failure.code == "overflow-test"),
            "{:?}",
            extraction.failures
        );
        assert!(
            extraction
                .values
                .iter()
                .any(|value| value.param_name == "family"),
            "the other parameters are still extracted"
        );
    }

    /// Once a resource's extraction has used its time budget, the parameters
    /// not yet evaluated are recorded as failures (not as missing), nothing
    /// is extracted for them, and the call still succeeds.
    #[test]
    fn parameters_past_the_time_budget_are_failures_not_values() {
        let extractor = create_test_extractor().with_time_budget(Duration::ZERO);
        let resource = json!({
            "resourceType": "Patient", "id": "p", "name": [{"family": "Late"}]
        });

        let extraction = extractor
            .extract_with_missing(&resource, "Patient")
            .unwrap();
        assert!(extraction.values.is_empty());
        assert!(extraction.missing.is_empty());
        assert!(extraction.present.is_empty());
        let family = extraction
            .failures
            .iter()
            .find(|failure| failure.code == "family")
            .unwrap_or_else(|| panic!("no failure recorded: {:?}", extraction.failures));
        assert!(family.error.contains("limit"), "{}", family.error);
        assert!(
            extraction
                .failures
                .iter()
                .any(|failure| failure.code == "_id"),
            "parameters of the abstract bases are skipped as well: {:?}",
            extraction.failures
        );

        assert!(extractor.extract(&resource, "Patient").unwrap().is_empty());
    }

    /// The default budget leaves an ordinary resource's extraction whole.
    #[test]
    fn the_default_time_budget_does_not_touch_an_ordinary_resource() {
        let extractor = create_test_extractor();
        let resource = json!({
            "resourceType": "Patient", "id": "p", "name": [{"family": "Kept"}]
        });
        let extraction = extractor
            .extract_with_missing(&resource, "Patient")
            .unwrap();
        assert!(
            !extraction
                .failures
                .iter()
                .any(|failure| failure.error.contains("limit")),
            "{:?}",
            extraction.failures
        );
        assert!(
            extraction
                .values
                .iter()
                .any(|value| value.param_name == "family")
        );
    }

    /// An expression `extract_for_param_unguarded` panics on, in tests only.
    pub(super) const PANICKING_EXPRESSION: &str = "'helios-test: panic while extracting'";

    /// A parameter whose extraction panics is recorded as a failure like one
    /// whose evaluation returns an error, and the resource's other parameters
    /// are still extracted. Without the guard the panic unwinds through
    /// `extract_with_missing`, as it would through a write.
    #[test]
    fn a_panicking_parameter_fails_alone() {
        let extractor = create_test_extractor();
        extractor
            .registry
            .write()
            .register(
                SearchParameterDefinition::new(
                    "http://example.org/panic-test",
                    "panic-test",
                    SearchParamType::String,
                    PANICKING_EXPRESSION,
                )
                .with_base(vec!["Patient"]),
            )
            .unwrap();
        let resource = json!({
            "resourceType": "Patient", "id": "p", "name": [{"family": "Kept"}]
        });
        let extraction = extractor
            .extract_with_missing(&resource, "Patient")
            .unwrap();
        let failure = extraction
            .failures
            .iter()
            .find(|failure| failure.code == "panic-test")
            .unwrap_or_else(|| panic!("no failure recorded: {:?}", extraction.failures));
        assert!(failure.error.contains("panicked"), "{}", failure.error);
        assert!(
            extraction
                .values
                .iter()
                .any(|value| value.param_name == "family"),
            "the other parameters are still extracted"
        );
        // The single-parameter entry point goes through the same guard.
        let param = extractor
            .registry
            .read()
            .get_active_params("Patient")
            .into_iter()
            .find(|param| param.code == "panic-test")
            .expect("registered");
        assert!(extractor.extract_for_param(&resource, &param).is_err());
    }

    #[test]
    fn missing_outcomes_require_successful_supported_extraction() {
        let extractor = create_test_extractor();
        for (name, expression, kind) in [
            (
                "missing-test-absent",
                "Patient.birthDate",
                SearchParamType::Date,
            ),
            (
                "missing-test-present",
                "Patient.name.family",
                SearchParamType::String,
            ),
            ("missing-test-invalid", "Patient.[", SearchParamType::Token),
            (
                "missing-test-failed",
                "Patient.name.single()",
                SearchParamType::Token,
            ),
            ("missing-test-empty", "", SearchParamType::Token),
            (
                "missing-test-other",
                "Observation.status",
                SearchParamType::Token,
            ),
            (
                "missing-test-composite",
                "Patient",
                SearchParamType::Composite,
            ),
        ] {
            extractor
                .registry
                .write()
                .register(
                    SearchParameterDefinition::new(
                        format!("http://example.org/{name}"),
                        name,
                        kind,
                        expression,
                    )
                    .with_base(vec!["Patient"]),
                )
                .unwrap();
        }
        let resource = json!({
            "resourceType": "Patient", "id": "p",
            "birthDate": null, "name": [{"family": "One"}, {"family": "Two"}],
        });
        let extraction = extractor
            .extract_with_missing(&resource, "Patient")
            .unwrap();
        let mut names: Vec<_> = extraction
            .missing
            .iter()
            .filter(|parameter| parameter.name.starts_with("missing-test-"))
            .map(|parameter| parameter.name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["missing-test-absent", "missing-test-other"]);
        for name in ["missing-test-invalid", "missing-test-failed"] {
            assert!(
                extraction
                    .failures
                    .iter()
                    .any(|failure| failure.code == name),
                "extraction failure must remain visible: {name}"
            );
        }
        assert_eq!(
            extraction
                .values
                .iter()
                .filter(|value| value.param_name == "missing-test-present")
                .count(),
            2
        );
        let present: Vec<_> = extraction
            .present
            .iter()
            .filter(|parameter| parameter.name.starts_with("missing-test-"))
            .map(|parameter| (parameter.name.as_str(), parameter.param_type))
            .collect();
        assert_eq!(
            present,
            [("missing-test-present", SearchParamType::String)],
            "a parameter with values is reported once, with its declared type"
        );
        assert_eq!(
            extractor.extract(&resource, "Patient").unwrap().len(),
            extraction.values.len(),
            "ordinary extraction must retain its existing values-only contract"
        );
    }

    fn create_test_extractor_for(version: FhirVersion) -> SearchParameterExtractor {
        let loader = SearchParameterLoader::new(version);
        let mut registry = SearchParameterRegistry::new();

        // Load minimal fallback
        if let Ok(params) = loader.load_embedded() {
            for param in params {
                let _ = registry.register(param);
            }
        }

        // Load spec file for full parameter support
        // CARGO_MANIFEST_DIR for this crate is crates/persistence
        // We need to go up two levels to reach the workspace root
        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("data"))
            .unwrap_or_else(|| PathBuf::from("data"));

        if let Ok(params) = loader.load_from_spec_file(&data_dir) {
            for param in params {
                let _ = registry.register(param);
            }
        }

        SearchParameterExtractor::new(Arc::new(RwLock::new(registry)), version)
    }

    /// Same as [`create_test_extractor_for`], but also loads the custom
    /// SearchParameter files from the workspace `data/` directory (e.g.
    /// `sql-on-fhir-search-parameters.json`), the same additive source a
    /// real backend loads on startup.
    fn create_test_extractor_with_custom_for(version: FhirVersion) -> SearchParameterExtractor {
        let loader = SearchParameterLoader::new(version);
        let mut registry = SearchParameterRegistry::new();

        if let Ok(params) = loader.load_embedded() {
            for param in params {
                let _ = registry.register(param);
            }
        }

        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("data"))
            .unwrap_or_else(|| PathBuf::from("data"));

        if let Ok(params) = loader.load_from_spec_file(&data_dir) {
            for param in params {
                let _ = registry.register(param);
            }
        }

        if let Ok(params) = loader.load_custom_from_directory(&data_dir) {
            for param in params {
                let _ = registry.register(param);
            }
        }

        SearchParameterExtractor::new(Arc::new(RwLock::new(registry)), version)
    }

    /// Regression test for the composite `context-type-quantity` and
    /// `context-type-value` ViewDefinition SearchParameters: their
    /// `component.definition` values must resolve to registered parameters
    /// through the real registry (`get_by_url` is an exact-match lookup), or
    /// the extractor silently drops every component of the composite and no
    /// rows get indexed at all. This exercises the real registry (embedded +
    /// spec + custom) and the real extractor end-to-end against a
    /// `ViewDefinition` whose `useContext` matches both composites.
    #[cfg(feature = "R4")]
    #[test]
    fn view_definition_composite_context_params_index_matching_use_context() {
        let extractor = create_test_extractor_with_custom_for(FhirVersion::R4);

        let view_definition = json!({
            "resourceType": "ViewDefinition",
            "id": "test-view",
            "status": "active",
            "resource": "Patient",
            "select": [{"column": [{"path": "id", "name": "id"}]}],
            "useContext": [
                {
                    "code": {
                        "system": "http://terminology.hl7.org/CodeSystem/usage-context-type",
                        "code": "focus"
                    },
                    "valueCodeableConcept": {
                        "coding": [{
                            "system": "http://snomed.info/sct",
                            "code": "263495000",
                            "display": "Gender"
                        }]
                    }
                },
                {
                    "code": {
                        "system": "http://terminology.hl7.org/CodeSystem/usage-context-type",
                        "code": "age"
                    },
                    "valueQuantity": {
                        "value": 42,
                        "unit": "years",
                        "system": "http://unitsofmeasure.org",
                        "code": "a"
                    }
                }
            ]
        });

        let values = extractor
            .extract(&view_definition, "ViewDefinition")
            .expect("extraction should succeed");

        let context_type_quantity: Vec<_> = values
            .iter()
            .filter(|v| v.param_name == "context-type-quantity")
            .collect();
        assert!(
            !context_type_quantity.is_empty(),
            "context-type-quantity should index rows for a useContext with a Quantity value; \
             an empty result means its component.definition failed to resolve in the registry"
        );

        let context_type_value: Vec<_> = values
            .iter()
            .filter(|v| v.param_name == "context-type-value")
            .collect();
        assert!(
            !context_type_value.is_empty(),
            "context-type-value should index rows for a useContext with a CodeableConcept value; \
             an empty result means its component.definition failed to resolve in the registry"
        );

        // Every row from these composites must carry the composite's own
        // core canonical URL (the component `definition` URLs are only used
        // internally to resolve each sub-expression's type).
        for value in context_type_quantity
            .iter()
            .chain(context_type_value.iter())
        {
            assert!(
                value
                    .param_url
                    .starts_with("http://hl7.org/fhir/SearchParameter/ViewDefinition-"),
                "composite row should carry the core canonical URL, got: {}",
                value.param_url
            );
            assert!(value.composite_group.is_some());
        }
    }

    #[test]
    fn test_extract_patient_name() {
        let extractor = create_test_extractor();

        let patient = json!({
            "resourceType": "Patient",
            "id": "123",
            "name": [
                {
                    "family": "Smith",
                    "given": ["John", "James"]
                }
            ]
        });

        let values = extractor.extract(&patient, "Patient").unwrap();

        // Should have extracted name values
        let name_values: Vec<_> = values.iter().filter(|v| v.param_name == "name").collect();
        assert!(!name_values.is_empty(), "Should extract 'name' values");

        // Should have extracted family
        let family_values: Vec<_> = values.iter().filter(|v| v.param_name == "family").collect();
        assert!(!family_values.is_empty(), "Should extract 'family' values");
    }

    #[test]
    fn test_extract_patient_identifier() {
        let extractor = create_test_extractor();

        let patient = json!({
            "resourceType": "Patient",
            "id": "123",
            "identifier": [
                {
                    "system": "http://hospital.org/mrn",
                    "value": "12345"
                }
            ]
        });

        let values = extractor.extract(&patient, "Patient").unwrap();

        let id_values: Vec<_> = values
            .iter()
            .filter(|v| v.param_name == "identifier")
            .collect();
        assert!(!id_values.is_empty(), "Should extract 'identifier' values");

        if let IndexValue::Token { system, code, .. } = &id_values[0].value {
            assert_eq!(system.as_ref().unwrap(), "http://hospital.org/mrn");
            assert_eq!(code, "12345");
        }
    }

    #[test]
    fn test_extract_observation_values() {
        let extractor = create_test_extractor();

        let observation = json!({
            "resourceType": "Observation",
            "id": "obs1",
            "code": {
                "coding": [
                    {
                        "system": "http://loinc.org",
                        "code": "8867-4"
                    }
                ]
            },
            "subject": {
                "reference": "Patient/123"
            },
            "valueQuantity": {
                "value": 120.5,
                "unit": "mmHg"
            }
        });

        let values = extractor.extract(&observation, "Observation").unwrap();

        // Should have code
        let code_values: Vec<_> = values.iter().filter(|v| v.param_name == "code").collect();
        assert!(!code_values.is_empty(), "Should extract 'code' values");

        // Should have subject
        let subject_values: Vec<_> = values
            .iter()
            .filter(|v| v.param_name == "subject")
            .collect();
        assert!(
            !subject_values.is_empty(),
            "Should extract 'subject' values"
        );
    }

    #[test]
    fn test_invalid_resource() {
        let extractor = create_test_extractor();

        let not_object = json!("string");
        let result = extractor.extract(&not_object, "Patient");
        assert!(result.is_err());
    }

    #[test]
    fn test_resource_type_mismatch() {
        let extractor = create_test_extractor();

        let patient = json!({
            "resourceType": "Patient",
            "id": "123"
        });

        let result = extractor.extract(&patient, "Observation");
        assert!(result.is_err());
    }

    #[test]
    fn test_fhirpath_with_where_clause() {
        let extractor = create_test_extractor();

        // Test a patient with multiple names - FHIRPath should be able to filter
        let patient = json!({
            "resourceType": "Patient",
            "id": "123",
            "name": [
                {
                    "use": "official",
                    "family": "Smith",
                    "given": ["John"]
                },
                {
                    "use": "nickname",
                    "given": ["Johnny"]
                }
            ]
        });

        let values = extractor.extract(&patient, "Patient").unwrap();

        // Should extract all names (both official and nickname)
        let name_values: Vec<_> = values.iter().filter(|v| v.param_name == "name").collect();
        assert!(
            name_values.len() >= 2,
            "Should extract multiple name values"
        );
    }

    #[test]
    fn test_extract_observation_code_with_display() {
        let extractor = create_test_extractor();

        let observation = json!({
            "resourceType": "Observation",
            "id": "obs1",
            "status": "final",
            "code": {
                "coding": [
                    {
                        "system": "http://loinc.org",
                        "code": "8867-4",
                        "display": "Heart rate"
                    }
                ]
            }
        });

        // Extract values
        let values = extractor.extract(&observation, "Observation").unwrap();

        // Should have extracted code values
        let code_values: Vec<_> = values.iter().filter(|v| v.param_name == "code").collect();
        assert!(!code_values.is_empty(), "Should extract 'code' values");

        // Check that display is populated
        if let Some(first_code) = code_values.first() {
            if let IndexValue::Token { display, .. } = &first_code.value {
                assert_eq!(
                    display.as_deref(),
                    Some("Heart rate"),
                    "Display should be populated"
                );
            }
        }
    }

    #[test]
    fn test_extract_resource_id() {
        let extractor = create_test_extractor();

        let patient = json!({
            "resourceType": "Patient",
            "id": "p1"
        });

        let values = extractor.extract(&patient, "Patient").unwrap();

        // Should have extracted _id
        let id_values: Vec<_> = values.iter().filter(|v| v.param_name == "_id").collect();
        assert!(!id_values.is_empty(), "Should extract '_id' parameter");

        // Check the value
        if let Some(first_id) = id_values.first() {
            if let IndexValue::Token { code, .. } = &first_id.value {
                assert_eq!(code, "p1", "_id should be 'p1'");
            }
        }
    }

    /// A decimal reaches the index as the same `f64` the resource holds, even
    /// with 16 or 17 significant digits.
    #[test]
    fn decimal_round_trips_to_the_same_f64() {
        for f in [
            63.502931800000006,
            0.30000000000000004,
            117.54621790330661,
            105.09263222938701,
            -5.4,
            1e-7,
            70.5,
        ] {
            let result = json_to_evaluation_result(&json!(f)).unwrap();
            let back = evaluation_result_to_json_values(&result).unwrap();
            assert_eq!(back, vec![json!(f)], "{f:?}");
        }
    }

    #[test]
    fn test_json_to_evaluation_result() {
        // Test basic types
        assert!(matches!(
            json_to_evaluation_result(&json!(null)).unwrap(),
            EvaluationResult::Empty
        ));

        assert!(matches!(
            json_to_evaluation_result(&json!(true)).unwrap(),
            EvaluationResult::Boolean(true, _, _)
        ));

        assert!(matches!(
            json_to_evaluation_result(&json!("test")).unwrap(),
            EvaluationResult::String(s, _, _) if s == "test"
        ));

        assert!(matches!(
            json_to_evaluation_result(&json!(42)).unwrap(),
            EvaluationResult::Integer(42, _, _)
        ));

        // Test array
        if let EvaluationResult::Collection { items, .. } =
            json_to_evaluation_result(&json!([1, 2, 3])).unwrap()
        {
            assert_eq!(items.len(), 3);
        } else {
            panic!("Expected collection");
        }

        // Test object
        if let EvaluationResult::Object { map, .. } =
            json_to_evaluation_result(&json!({"key": "value"})).unwrap()
        {
            assert!(map.contains_key("key"));
        } else {
            panic!("Expected object");
        }
    }

    #[test]
    fn test_filter_expression_for_resource() {
        let extractor = create_test_extractor();

        // Test multi-resource expression (like patient search param)
        let complex_expr =
            "AllergyIntolerance.patient | Immunization.patient | Observation.subject";
        let filtered = extractor.filter_expression_for_resource(complex_expr, "Immunization");
        assert_eq!(filtered, "Immunization.patient");

        // Test with no matching parts - should return original
        let no_match = extractor.filter_expression_for_resource(complex_expr, "Patient");
        assert_eq!(no_match, complex_expr);

        // Test simple expression (single resource type)
        let simple_expr = "Patient.name";
        let simple_filtered = extractor.filter_expression_for_resource(simple_expr, "Patient");
        assert_eq!(simple_filtered, "Patient.name");

        // Test that partial matches don't count (Observation shouldn't match Obs)
        let partial = extractor.filter_expression_for_resource("Observation.code", "Obs");
        assert_eq!(partial, "Observation.code");

        // Test stripping .where(resolve() is X) pattern
        let with_resolve = "Observation.subject.where(resolve() is Patient) | Patient.link.other";
        let stripped = extractor.filter_expression_for_resource(with_resolve, "Observation");
        assert_eq!(stripped, "Observation.subject");

        // Test real-world patient search param pattern
        let patient_expr = "CarePlan.subject.where(resolve() is Patient) | Observation.subject.where(resolve() is Patient)";
        let careplan_filtered = extractor.filter_expression_for_resource(patient_expr, "CarePlan");
        assert_eq!(careplan_filtered, "CarePlan.subject");
        let obs_filtered = extractor.filter_expression_for_resource(patient_expr, "Observation");
        assert_eq!(obs_filtered, "Observation.subject");
    }

    #[test]
    fn resolve_target_types_recovers_what_stripping_discards() {
        let extractor = create_test_extractor();

        // Provenance.patient — the parameter this cost the most on. Stripping
        // the clause is required for evaluation, but the restriction it
        // expressed is recoverable and must be re-applied to the values.
        let prov = "Provenance.target.where(resolve() is Patient)";
        assert_eq!(
            extractor.filter_expression_for_resource(prov, "Provenance"),
            "Provenance.target"
        );
        assert_eq!(
            extractor.resolve_target_types(prov, "Provenance"),
            Some(vec!["Patient".to_string()])
        );

        // A member without a resolve clause leaves the parameter unrestricted:
        // filtering on the other member's type would drop real index rows.
        let mixed = "Observation.subject.where(resolve() is Patient) | Observation.performer";
        assert_eq!(extractor.resolve_target_types(mixed, "Observation"), None);

        // No member names this resource type, so the caller falls back to the
        // whole expression and nothing can be concluded.
        assert_eq!(extractor.resolve_target_types(prov, "Patient"), None);
    }

    #[test]
    fn reference_target_type_reads_only_the_stated_forms() {
        assert_eq!(reference_target_type("Patient/123"), Some("Patient"));
        assert_eq!(
            reference_target_type("Patient/123/_history/2"),
            Some("Patient")
        );
        assert_eq!(
            reference_target_type("http://ex.org/fhir/Encounter/9"),
            Some("Encounter")
        );
        // Untyped forms must stay unfiltered — a false positive costs one index
        // row, a false negative costs a search result.
        assert_eq!(reference_target_type("#contained"), None);
        assert_eq!(reference_target_type("urn:uuid:0f2b"), None);
        assert_eq!(reference_target_type("123"), None);
        assert_eq!(reference_target_type("some/lowercase/123"), None);
    }

    #[test]
    fn restrict_reference_targets_keeps_the_undeterminable() {
        let make = |r: &str| {
            ExtractedValue::new(
                "patient",
                "http://example.org/sp",
                SearchParamType::Reference,
                IndexValue::reference(r),
            )
        };
        let mut vals = vec![
            make("Patient/1"),
            make("Encounter/2"),
            make("urn:uuid:3"),
            make("#c"),
        ];
        SearchParameterExtractor::restrict_reference_targets(&mut vals, &["Patient".to_string()]);
        let refs: Vec<String> = vals
            .iter()
            .map(|v| match &v.value {
                IndexValue::Reference { reference, .. } => reference.clone(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(refs, vec!["Patient/1", "urn:uuid:3", "#c"]);
    }

    #[test]
    fn test_filter_expression_strips_abstract_base_prefix() {
        let extractor = create_test_extractor();

        // `Resource.`-prefixed expressions apply to every resource; the prefix
        // has to go, or FHIRPath resolves nothing against a concrete resource.
        assert_eq!(
            extractor.filter_expression_for_resource("Resource.meta.source", "Patient"),
            "meta.source"
        );
        assert_eq!(
            extractor.filter_expression_for_resource("Resource.id", "Observation"),
            "id"
        );
        assert_eq!(
            extractor.filter_expression_for_resource("DomainResource.meta.tag", "Patient"),
            "meta.tag"
        );

        // Also when the resource type is itself the abstract base.
        assert_eq!(
            extractor.filter_expression_for_resource("Resource.meta.source", "Resource"),
            "meta.source"
        );

        // A bare abstract base selects the resource itself. No shipped parameter
        // uses that form, but a composite base expression could; assert the
        // substitution and that the evaluator actually resolves it.
        assert_eq!(
            extractor.filter_expression_for_resource("Resource", "Patient"),
            "$this"
        );
        let patient = json!({"resourceType": "Patient", "id": "p1"});
        let this = extractor.evaluate_fhirpath(&patient, "$this").unwrap();
        assert_eq!(this.len(), 1);
        assert_eq!(this[0]["id"], "p1");

        // A concrete type that merely starts with the same letters is untouched.
        assert_eq!(
            extractor.filter_expression_for_resource("ResourceThing.name", "ResourceThing"),
            "ResourceThing.name"
        );

        // Union members are handled independently.
        assert_eq!(
            extractor.filter_expression_for_resource(
                "Patient.name | Resource.meta.source | Observation.code",
                "Patient"
            ),
            "Patient.name | meta.source"
        );

        // A parenthesized member keeps its parens and stays balanced. Before
        // this, `(Resource.meta.source)` matched neither branch, the whole
        // expression came back unchanged, and it evaluated to nothing — the
        // #523 symptom, silently.
        assert_eq!(
            extractor.filter_expression_for_resource("(Resource.meta.source)", "Patient"),
            "(meta.source)"
        );
        assert_eq!(
            extractor.filter_expression_for_resource("((Resource.meta.source))", "Patient"),
            "((meta.source))"
        );
        assert_eq!(
            extractor.filter_expression_for_resource("(Resource)", "Patient"),
            "($this)"
        );
        let source_carrier = json!({
            "resourceType": "Patient",
            "id": "p1",
            "meta": {"source": "http://example.org/src"}
        });
        let evaluated = extractor
            .evaluate_fhirpath(&source_carrier, "(meta.source)")
            .expect("the stripped form must parse and evaluate");
        assert_eq!(evaluated.len(), 1);
    }

    /// `|` inside a string literal or parentheses is data, not a union
    /// separator.
    #[test]
    fn union_split_respects_literals_and_parens() {
        assert_eq!(
            split_union_members("Patient.name | Observation.code"),
            vec!["Patient.name", "Observation.code"]
        );
        assert_eq!(
            split_union_members("Patient.telecom.where(system = 'a|b')"),
            vec!["Patient.telecom.where(system = 'a|b')"]
        );
        assert_eq!(
            split_union_members("Patient.a.where(v = 'x|y') | Observation.b"),
            vec!["Patient.a.where(v = 'x|y')", "Observation.b"]
        );
        // An escaped quote does not end the literal.
        assert_eq!(
            split_union_members(r"Patient.a.where(v = 'it\'s|fine')"),
            vec![r"Patient.a.where(v = 'it\'s|fine')"]
        );
        // Backtick-delimited identifiers behave like literals.
        assert_eq!(
            split_union_members("Patient.`odd|name`"),
            vec!["Patient.`odd|name`"]
        );
    }

    /// A `|` inside a `Resource.`-prefixed member used to be split anyway,
    /// handing the evaluator an unbalanced fragment. The parse error aborts
    /// `extract_for_param`, so **every** member of that parameter — the
    /// concrete ones included — stopped being indexed.
    #[test]
    fn literal_pipe_in_abstract_member_does_not_break_extraction() {
        let extractor = create_test_extractor();

        let expr = "Patient.name | Resource.meta.tag.where(code = 'a|b')";
        let filtered = extractor.filter_expression_for_resource(expr, "Patient");
        assert_eq!(filtered, "Patient.name | meta.tag.where(code = 'a|b')");

        let patient = json!({
            "resourceType": "Patient",
            "id": "p1",
            "name": [{"family": "Smith"}],
            "meta": {"tag": [{"code": "a|b"}]}
        });
        // The whole filtered expression must parse; the pre-fix fragment
        // `meta.tag.where(code = 'a` does not.
        let values = extractor
            .evaluate_fhirpath(&patient, &filtered)
            .expect("the filtered expression must parse");
        assert!(!values.is_empty());
    }

    /// When no union member names the resource type, the whole union is
    /// evaluated, so foreign-type heads (`Observation.code`) run against a
    /// Patient. That cross-type silence is load-bearing (#640): it must stay an
    /// `Ok` and the matching member must still extract.
    #[test]
    fn fallback_union_with_foreign_heads_still_extracts() {
        let extractor = create_test_extractor();
        let expr = "Observation.code.text | Condition.code.text | (Patient.name.family)";

        // No member is retained for Encounter, so the full union is the fallback.
        let encounter = json!({
            "resourceType": "Encounter",
            "id": "e1",
            "status": "finished"
        });
        assert_eq!(
            extractor.filter_expression_for_resource(expr, "Encounter"),
            expr
        );
        let values = extractor
            .evaluate_fhirpath(&encounter, expr)
            .expect("foreign-type heads must not fail the evaluation");
        assert!(values.is_empty());

        // A member naming a type other than the context's still contributes
        // when that is the resource at hand.
        let observation = json!({
            "resourceType": "Observation",
            "id": "o1",
            "code": {"text": "BP"}
        });
        let values = extractor
            .evaluate_fhirpath(&observation, expr)
            .expect("the union must evaluate against an Observation");
        assert_eq!(values.len(), 1);
    }

    /// An identifier that is neither a known type nor an element is diagnosed
    /// by the evaluator (warn by default in the extractor's context). It must
    /// not turn into an error that drops the whole parameter, or valid union
    /// members would lose their index rows.
    #[test]
    fn unknown_leading_identifier_does_not_discard_the_parameter() {
        let extractor = create_test_extractor();
        let patient = json!({
            "resourceType": "Patient",
            "id": "p1",
            "name": [{"family": "Smith"}]
        });

        let values = extractor
            .evaluate_fhirpath(&patient, "Bogus.name.family | Patient.name.family")
            .expect("an unknown leading identifier must not fail extraction");
        assert_eq!(values.len(), 1);
    }

    /// The `DomainResource` half of `ABSTRACT_BASE_TYPES` has to be reachable:
    /// the registry buckets a definition under each declared `base`, so
    /// `base: ["DomainResource"]` lands in its own bucket that a lookup of
    /// `"Resource"` alone never sees.
    #[test]
    fn domain_resource_based_parameters_are_extracted() {
        let extractor = create_test_extractor();
        {
            let mut registry = extractor.registry.write();
            registry
                .register(
                    SearchParameterDefinition::new(
                        "http://example.org/SearchParameter/DomainResource-narrative-status",
                        "narrative-status",
                        SearchParamType::Token,
                        "DomainResource.text.status",
                    )
                    .with_base(vec!["DomainResource"]),
                )
                .expect("register DomainResource-based parameter");
        }

        let patient = json!({
            "resourceType": "Patient",
            "id": "p1",
            "text": {"status": "generated", "div": "<div>x</div>"}
        });

        let values = extractor.extract(&patient, "Patient").unwrap();
        let found: Vec<_> = values
            .iter()
            .filter(|v| v.param_name == "narrative-status")
            .collect();
        assert_eq!(
            found.len(),
            1,
            "a DomainResource-based parameter should be indexed, got {values:?}"
        );
    }

    /// `_in` (R5/R6) carries the spec's placeholder `Resource.id` expression.
    /// Indexing it writes one self-referential row per resource, and
    /// `?_in=42` then matches `Patient/42` through the ordinary bare-id
    /// reference branch — a membership question answered with an identity
    /// test. `_language`, whose expression is truthful, must still be indexed.
    #[cfg(feature = "R5")]
    #[test]
    fn r5_membership_parameter_is_not_indexed_but_language_is() {
        let extractor = create_test_extractor_for(FhirVersion::R5);

        // Both are registered on R5; only one of them may reach the index.
        {
            let registry = extractor.registry.read();
            for code in ["_in", "_language"] {
                assert!(
                    registry.get_param("Resource", code).is_some(),
                    "{code} should be a registered R5 Resource-level parameter"
                );
            }
        }

        let patient = json!({
            "resourceType": "Patient",
            "id": "p1",
            "language": "en-US"
        });

        let values = extractor.extract(&patient, "Patient").unwrap();

        assert!(
            !values.iter().any(|v| v.param_name == "_in"),
            "_in must never be indexed, got {:?}",
            values
                .iter()
                .filter(|v| v.param_name == "_in")
                .collect::<Vec<_>>()
        );

        let language: Vec<_> = values
            .iter()
            .filter(|v| v.param_name == "_language")
            .collect();
        assert_eq!(
            language.len(),
            1,
            "_language should be indexed exactly once"
        );
        match &language[0].value {
            IndexValue::Token { code, .. } => assert_eq!(code, "en-US"),
            other => panic!("_language should index as a token, got {other:?}"),
        }
    }

    /// Every `Resource`-level meta parameter must produce a positive index row —
    /// the failure in #523 was silent, because an unindexed parameter simply
    /// matches nothing (or, on backends that drop it, everything).
    #[test]
    fn test_extract_meta_level_parameters() {
        let extractor = create_test_extractor();

        let patient = json!({
            "resourceType": "Patient",
            "id": "p1",
            "meta": {
                "source": "http://example.org/src",
                "profile": ["http://example.org/StructureDefinition/my-patient"],
                "lastUpdated": "2024-01-01T00:00:00Z",
                "tag": [{"system": "http://example.org/tags", "code": "t1"}],
                "security": [{"system": "http://example.org/labels", "code": "R"}]
            }
        });

        let values = extractor.extract(&patient, "Patient").unwrap();
        let find = |name: &str| -> Vec<&ExtractedValue> {
            values.iter().filter(|v| v.param_name == name).collect()
        };

        let source = find("_source");
        assert_eq!(source.len(), 1, "_source should be indexed exactly once");
        match &source[0].value {
            IndexValue::Uri(value) => assert_eq!(value, "http://example.org/src"),
            other => panic!("_source should index as a URI, got {:?}", other),
        }

        match &find("_profile")[..] {
            [v] => match &v.value {
                IndexValue::Uri(value) => {
                    assert_eq!(value, "http://example.org/StructureDefinition/my-patient")
                }
                other => panic!("_profile should index as a URI, got {:?}", other),
            },
            other => panic!("_profile should be indexed exactly once, got {:?}", other),
        }

        match &find("_tag")[..] {
            [v] => match &v.value {
                IndexValue::Token { system, code, .. } => {
                    assert_eq!(system.as_deref(), Some("http://example.org/tags"));
                    assert_eq!(code, "t1");
                }
                other => panic!("_tag should index as a token, got {:?}", other),
            },
            other => panic!("_tag should be indexed exactly once, got {:?}", other),
        }

        match &find("_security")[..] {
            [v] => match &v.value {
                IndexValue::Token { system, code, .. } => {
                    assert_eq!(system.as_deref(), Some("http://example.org/labels"));
                    assert_eq!(code, "R");
                }
                other => panic!("_security should index as a token, got {:?}", other),
            },
            other => panic!("_security should be indexed exactly once, got {:?}", other),
        }

        assert!(
            !find("_lastUpdated").is_empty(),
            "_lastUpdated should be indexed"
        );
        assert!(!find("_id").is_empty(), "_id should be indexed");
    }

    #[test]
    fn test_extract_immunization_patient() {
        let extractor = create_test_extractor();

        let immunization = json!({
            "resourceType": "Immunization",
            "id": "test-imm",
            "status": "completed",
            "vaccineCode": {
                "coding": [{
                    "system": "http://hl7.org/fhir/sid/cvx",
                    "code": "140"
                }]
            },
            "patient": {
                "reference": "Patient/test-patient"
            },
            "occurrenceDateTime": "2021-01-01"
        });

        let values = extractor.extract(&immunization, "Immunization").unwrap();

        // Should have extracted patient reference
        let patient_values: Vec<_> = values
            .iter()
            .filter(|v| v.param_name == "patient")
            .collect();
        assert!(
            !patient_values.is_empty(),
            "Should extract 'patient' values from Immunization"
        );

        // Check the reference value
        if let IndexValue::Reference { reference, .. } = &patient_values[0].value {
            assert!(
                reference.contains("Patient/test-patient") || reference.contains("test-patient"),
                "Should contain patient reference, got: {}",
                reference
            );
        }
    }
}

/// Local-only profiler for the import path. Not compiled into a release build
/// and a no-op unless `HFS_PROFILE_CORPUS` names a directory of Synthea
/// transaction bundles.
#[cfg(test)]
mod import_profile {
    use super::*;
    use helios_fhir::FhirVersion;
    use helios_fhir::search::SearchParameterLoader;
    use std::path::PathBuf;
    use std::time::Instant;

    fn extractor() -> SearchParameterExtractor {
        let loader = SearchParameterLoader::new(FhirVersion::R4);
        let mut registry = SearchParameterRegistry::new();
        if let Ok(params) = loader.load_embedded() {
            for p in params {
                let _ = registry.register(p);
            }
        }
        let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("data"))
            .unwrap_or_else(|| PathBuf::from("data"));
        if let Ok(params) = loader.load_from_spec_file(&data_dir) {
            for p in params {
                let _ = registry.register(p);
            }
        }
        SearchParameterExtractor::new(Arc::new(RwLock::new(registry)), FhirVersion::R4)
    }

    #[test]
    fn profile_extract_over_corpus() {
        let Ok(dir) = std::env::var("HFS_PROFILE_CORPUS") else {
            return;
        };
        let limit: usize = std::env::var("HFS_PROFILE_BUNDLES")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(4);

        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().map(|e| e == "json").unwrap_or(false))
            .collect();
        files.sort();
        files.truncate(limit);

        let ex = extractor();

        // Collect the resources first so file IO is out of the timings.
        let mut resources: Vec<(String, Value)> = Vec::new();
        for f in &files {
            let b: Value = serde_json::from_str(&std::fs::read_to_string(f).unwrap()).unwrap();
            for e in b.get("entry").and_then(|v| v.as_array()).unwrap_or(&vec![]) {
                if let Some(r) = e.get("resource") {
                    if let Some(rt) = r.get("resourceType").and_then(|v| v.as_str()) {
                        resources.push((rt.to_string(), r.clone()));
                    }
                }
            }
        }

        // Warm caches (prepared expressions are memoised per (expr, type)).
        for (rt, r) in resources.iter().take(200) {
            let _ = ex.extract(r, rt);
        }

        let t0 = Instant::now();
        let mut rows = 0usize;
        for (rt, r) in &resources {
            rows += ex.extract(r, rt).map(|v| v.len()).unwrap_or(0);
        }
        let total = t0.elapsed();

        // Split: context construction alone.
        let t1 = Instant::now();
        for (_, r) in &resources {
            let _ = SearchParameterExtractor::evaluation_context(r).unwrap();
        }
        let ctx = t1.elapsed();

        let n = resources.len() as f64;
        println!(
            "PROFILE resources={} extracted_values={} total={:?} per_resource={:.1}us \
             ctx_only={:.1}us ({:.0}%) params_loop={:.1}us",
            resources.len(),
            rows,
            total,
            total.as_secs_f64() * 1e6 / n,
            ctx.as_secs_f64() * 1e6 / n,
            100.0 * ctx.as_secs_f64() / total.as_secs_f64(),
            (total.as_secs_f64() - ctx.as_secs_f64()) * 1e6 / n,
        );

        // Per-resource-type breakdown.
        let mut by_type: HashMap<String, (usize, f64)> = HashMap::new();
        for (rt, r) in &resources {
            let t = Instant::now();
            let _ = ex.extract(r, rt);
            let e = by_type.entry(rt.clone()).or_insert((0, 0.0));
            e.0 += 1;
            e.1 += t.elapsed().as_secs_f64();
        }
        let mut v: Vec<_> = by_type.into_iter().collect();
        v.sort_by(|a, b| b.1.1.partial_cmp(&a.1.1).unwrap());
        println!(
            "PROFILE  {:<28} {:>7} {:>10} {:>10}",
            "resourceType", "n", "total_ms", "us/res"
        );
        for (rt, (n, s)) in v.iter().take(15) {
            println!(
                "PROFILE  {:<28} {:>7} {:>10.1} {:>10.1}",
                rt,
                n,
                s * 1e3,
                s * 1e6 / *n as f64
            );
        }
    }
}

#[cfg(test)]
mod expression_cache_tests {
    use super::*;

    fn cached_weight(cache: &ExpressionCache<u32>) -> usize {
        cache
            .scopes
            .values()
            .flat_map(|by_expr| by_expr.values())
            .map(|cached| cached.weight)
            .sum()
    }

    fn cached_entries(cache: &ExpressionCache<u32>) -> usize {
        cache.scopes.values().map(HashMap::len).sum()
    }

    #[test]
    fn entry_ceiling_holds_and_the_newest_entry_is_admitted() {
        let mut cache: ExpressionCache<u32> = ExpressionCache::new(8, usize::MAX);
        for i in 0..500u32 {
            let scope = format!("Type{}", i % 5);
            let expression = format!("Type{}.field{}", i % 5, i);
            cache.insert(&scope, &expression, Arc::new(i), expression.len());

            assert!(cache.entries <= 8);
            assert_eq!(cache.entries, cached_entries(&cache));
            assert_eq!(cache.bytes, cached_weight(&cache));
            assert_eq!(cache.get(&scope, &expression).map(|v| **v), Some(i));
        }
        assert_eq!(cache.entries, 8);
        assert!(cache.scopes.values().all(|by_expr| !by_expr.is_empty()));
    }

    #[test]
    fn byte_ceiling_holds() {
        let mut cache: ExpressionCache<u32> = ExpressionCache::new(usize::MAX, 1_000);
        for i in 0..200u32 {
            let expression = format!("Patient.field{i}");
            cache.insert("Patient", &expression, Arc::new(i), 300);

            assert!(cache.bytes <= 1_000);
            assert_eq!(cache.bytes, cached_weight(&cache));
            assert!(cache.get("Patient", &expression).is_some());
        }
        assert_eq!(cache.entries, 3);
    }

    #[test]
    fn an_entry_heavier_than_the_byte_ceiling_is_not_cached() {
        let mut cache: ExpressionCache<u32> = ExpressionCache::new(10, 1_000);
        cache.insert("Patient", "Patient.name", Arc::new(1), 100);
        cache.insert("Patient", "Patient.huge", Arc::new(2), 1_001);

        assert!(cache.get("Patient", "Patient.huge").is_none());
        assert_eq!(cache.get("Patient", "Patient.name").map(|v| **v), Some(1));
        assert_eq!(cache.entries, 1);
        assert_eq!(cache.bytes, 100);
    }

    #[test]
    fn reinserting_a_key_replaces_it_without_evicting() {
        let mut cache: ExpressionCache<u32> = ExpressionCache::new(2, 1_000);
        cache.insert("Patient", "Patient.name", Arc::new(1), 100);
        cache.insert("Patient", "Patient.birthDate", Arc::new(2), 100);
        cache.insert("Patient", "Patient.name", Arc::new(3), 250);

        assert_eq!(cache.entries, 2);
        assert_eq!(cache.bytes, 350);
        assert_eq!(cache.get("Patient", "Patient.name").map(|v| **v), Some(3));
        assert_eq!(
            cache.get("Patient", "Patient.birthDate").map(|v| **v),
            Some(2)
        );
    }

    #[test]
    fn a_full_cache_still_admits_and_evicts_across_scopes() {
        let mut cache: ExpressionCache<u32> = ExpressionCache::new(64, usize::MAX);
        for i in 0..64u32 {
            cache.insert("Patient", &format!("Patient.junk{i}"), Arc::new(i), 16);
        }
        for i in 0..2_000u32 {
            let expression = format!("Observation.field{i}");
            cache.insert("Observation", &expression, Arc::new(i), 16);
            assert!(cache.get("Observation", &expression).is_some());
        }

        assert_eq!(cache.entries, 64);
        let junk_left = cache.scopes.get("Patient").map_or(0, HashMap::len);
        assert!(
            junk_left < 64,
            "entries of another scope must be evictable, {junk_left} of 64 remain"
        );
    }

    #[test]
    fn a_zero_entry_ceiling_caches_nothing() {
        let mut cache: ExpressionCache<u32> = ExpressionCache::new(0, usize::MAX);
        cache.insert("Patient", "Patient.name", Arc::new(1), 10);
        assert!(cache.get("Patient", "Patient.name").is_none());
        assert_eq!(cache.entries, 0);
    }

    fn extractor() -> SearchParameterExtractor {
        SearchParameterExtractor::new(
            Arc::new(RwLock::new(SearchParameterRegistry::new())),
            FhirVersion::R4,
        )
    }

    fn oversized(prefix: &str) -> String {
        format!(
            "{prefix}.where(value = '{}')",
            "a".repeat(MAX_CACHED_EXPRESSION_BYTES)
        )
    }

    #[test]
    fn an_oversized_expression_is_prepared_per_use_and_not_cached() {
        let extractor = extractor();
        let long = oversized("Patient.identifier");

        let first = extractor.prepared(&long, "Patient");
        let second = extractor.prepared(&long, "Patient");

        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(first.filtered, second.filtered);
        assert!(
            prepared_cache()
                .read()
                .get(&FhirVersion::R4)
                .and_then(|cache| cache.get("Patient", &long))
                .is_none()
        );
    }

    #[test]
    fn an_ordinary_expression_is_prepared_once() {
        let extractor = extractor();
        let expression = "Patient.identifier.where(system = 'urn:test:expression-cache')";

        let first = extractor.prepared(expression, "Patient");
        let second = extractor.prepared(expression, "Patient");

        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn an_oversized_component_expression_is_not_cached() {
        let extractor = extractor();
        let long = oversized("code");

        let first = extractor.prepared_component(&long);
        let second = extractor.prepared_component(&long);

        assert!(!Arc::ptr_eq(&first, &second));
        assert!(
            component_cache()
                .read()
                .get(COMPONENT_SCOPE, &long)
                .is_none()
        );

        let short = "code.where(system = 'urn:test:expression-cache')";
        let first = extractor.prepared_component(short);
        let second = extractor.prepared_component(short);
        assert!(Arc::ptr_eq(&first, &second));
    }

    #[test]
    fn extract_checked_marks_incomplete_for_non_string_selective_codes_without_failures() {
        use serde_json::json;
        use std::sync::{Arc, Mutex};
        use tracing::Level;

        #[derive(Clone, Default)]
        struct WarnSubscriber(Arc<Mutex<Vec<String>>>);
        impl tracing::Subscriber for WarnSubscriber {
            fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
                *metadata.level() <= Level::WARN
            }
            fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {
            }
            fn event(&self, event: &tracing::Event<'_>) {
                if *event.metadata().level() <= Level::WARN {
                    self.0
                        .lock()
                        .unwrap()
                        .push(format!("{:?}", event.metadata()));
                }
            }
            fn enter(&self, _span: &tracing::span::Id) {}
            fn exit(&self, _span: &tracing::span::Id) {}
        }

        let warns = WarnSubscriber::default();
        let _guard = tracing::subscriber::set_default(warns.clone());

        let extractor = extractor();
        let malformed_cases = [
            json!({"resourceType": "Observation", "id": "o1", "code": {"coding": [{"system": "http://loinc.org", "code": 123}]}}),
            serde_json::from_str::<Value>(r#"{"resourceType":"Observation","id":"o2","code":{"coding":[{"system":"http://loinc.org","code":1.00}]}}"#).unwrap(),
            serde_json::from_str::<Value>(r#"{"resourceType":"Observation","id":"o3","code":{"coding":[{"system":"http://loinc.org","code":1e2}]}}"#).unwrap(),
            json!({"resourceType": "Observation", "id": "o4", "code": {"coding": [{"system": "http://loinc.org", "code": true}]}}),
            json!({"resourceType": "Observation", "id": "o5", "code": {"coding": [{"system": "http://loinc.org", "code": [1]}]}}),
            json!({"resourceType": "Observation", "id": "o6", "code": {"coding": [{"system": "http://loinc.org", "code": {}}]}}),
            json!({"resourceType": "Observation", "id": "o7", "code": {"coding": [{"system": 123, "code": "A"}]}}),
            json!({"resourceType": "Observation", "id": "o8", "code": {"coding": {"code": "A"}}}),
            json!({"resourceType": "Observation", "id": "o9", "code": {"code": 123}}),
            json!({"resourceType": "Observation", "id": "o10", "code": true}),
            json!({"resourceType": "Observation", "id": "o11", "code": {"code": "X", "coding": []}}),
            json!({"resourceType": "Immunization", "id": "i1", "vaccineCode": {"coding": [{"code": 140}]}}),
        ];
        for resource in &malformed_cases {
            let rt = resource["resourceType"].as_str().unwrap();
            let (checked_vals, incomplete) = extractor
                .extract_checked(resource, rt)
                .expect("extract_checked must succeed");
            let plain_vals = extractor.extract(resource, rt).expect("extract");
            assert!(
                incomplete,
                "expected incomplete=true for non-string code in {resource}"
            );
            assert_eq!(
                checked_vals.len(),
                plain_vals.len(),
                "extracted search_index values must be unchanged for {resource}"
            );
            let with_missing = extractor
                .extract_with_missing(resource, rt)
                .expect("extract_with_missing");
            assert!(
                with_missing.failures.is_empty(),
                "non-string code must not record an extraction failure: {:?}",
                with_missing.failures
            );
        }

        let valid_cases = [
            json!({"resourceType": "Observation", "id": "v1", "code": {"coding": [{"system": "http://loinc.org", "code": "123"}]}}),
            json!({"resourceType": "Observation", "id": "v2", "code": {"coding": [{"system": "http://loinc.org", "code": null}]}}),
            json!({"resourceType": "Immunization", "id": "v3", "vaccineCode": {"coding": [{"code": "140"}]}}),
            json!({"resourceType": "SearchParameter", "id": "v4", "code": "patient"}),
        ];
        for resource in &valid_cases {
            let rt = resource["resourceType"].as_str().unwrap();
            let (_, incomplete) = extractor
                .extract_checked(resource, rt)
                .expect("extract_checked");
            assert!(
                !incomplete,
                "valid string/null code must not mark incomplete: {resource}"
            );
        }
        assert!(
            warns.0.lock().unwrap().is_empty(),
            "non-string selective codes must not emit WARN logs: {:?}",
            warns.0.lock().unwrap()
        );
    }
}
