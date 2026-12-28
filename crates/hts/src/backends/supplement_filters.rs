//! Compose filters on properties that a CodeSystem supplement defines.
//!
//! A supplement can give the concepts of its code system values for
//! properties, including properties the code system does not have. While
//! the supplement is in use, those values take part in
//! `compose.include.filter` (and `exclude.filter`): a filter reads the
//! values of the code system and of the supplements in use together.
//!
//! What this module holds is the part both backends share, and it reads no
//! storage:
//!
//! * [`PropertySupplements`]: the stored supplements that declare
//!   properties (`CodeSystem.property`). Only such a supplement can change
//!   what a filter selects, so a server without one does none of the work
//!   below. Backends load the list once and drop it with their other
//!   caches when terminology content is written.
//! * [`Scope`]: the supplements asked for where a compose is evaluated.
//!   The request's (`useSupplement`) apply everywhere; those a value set
//!   asks for (`valueset-supplement`) apply to that value set and to the
//!   value sets it imports, not to a value set that imports it. Global
//!   supplements apply everywhere.
//! * [`mark`]: notes on each filter of a compose the supplements in scope
//!   that declare its property, under the key [`mark_key`]. The backends
//!   evaluate a marked filter over the code system and those supplements
//!   ([`split_marked`], [`Test`]); every other filter is evaluated as
//!   before, by the same statements.
//!
//! A filter is only marked when its property is one a supplement in scope
//! declares. A supplement that gives values to a property without declaring
//! it is not read for filters.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::Value;

use super::known_properties::KnownProperty;
use crate::traits::SupplementInfo;

/// URL of the extension with which a value set asks for a supplement.
#[cfg(test)]
const VALUESET_SUPPLEMENT: &str = "http://hl7.org/fhir/StructureDefinition/valueset-supplement";

/// Key under which [`mark`] notes, on a filter, the supplements whose
/// values the filter reads. Not a FHIR element, and not a name a client can
/// write: it ends in 128 random bits drawn when the process first marks or
/// reads a filter, it is never stored, and no response carries it. So a
/// compose that arrives from a request, a `tx-resource` or the store cannot
/// hold a mark, whichever way it reaches the filter engines, and only
/// [`mark`] makes one. (A key that only looks like it, such as the bare
/// prefix, is an unknown element like any other and is ignored.)
pub(crate) fn mark_key() -> &'static str {
    static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    KEY.get_or_init(|| format!("{MARK_PREFIX}-{}", uuid::Uuid::new_v4().simple()))
}

/// What every [`mark_key`] starts with.
const MARK_PREFIX: &str = "hts-supplements";

/// Most supplements that declare properties a server keeps track of. The
/// rest are not read for filters; the backends log that once per load.
pub(crate) const MAX_PROPERTY_SUPPLEMENTS: usize = 4_096;

/// Most codes the supplements may select for one filter. A filter that
/// selects more is refused: the codes are held in memory and sent back to
/// the database to be matched with the code system's.
pub(crate) const MAX_SUPPLEMENT_FILTER_CODES: usize = 100_000;

/// A stored supplement that declares at least one property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PropertySupplement {
    /// Storage id of the supplement's `code_systems` row.
    pub(crate) system_id: String,
    pub(crate) info: SupplementInfo,
    /// Marked global, and usable on the server's own initiative.
    pub(crate) global: bool,
    /// The property codes the supplement declares.
    pub(crate) properties: Vec<String>,
}

/// The stored supplements that declare properties, one per supplement URL
/// (the row the server prefers).
#[derive(Debug, Default)]
pub(crate) struct PropertySupplements {
    by_target: HashMap<String, Vec<PropertySupplement>>,
    urls: HashSet<String>,
}

/// Shared, because backends cache the list.
pub(crate) type SharedPropertySupplements = Arc<PropertySupplements>;

impl PropertySupplements {
    /// `rows` in the server's order of preference per URL: the first row of
    /// each URL is kept.
    pub(crate) fn new(rows: impl IntoIterator<Item = PropertySupplement>) -> Self {
        let mut out = Self::default();
        for row in rows {
            if row.properties.is_empty() || !out.urls.insert(row.info.supplement_url().to_string())
            {
                continue;
            }
            out.by_target
                .entry(row.info.target_url.clone())
                .or_default()
                .push(row);
        }
        out
    }

    /// True when no stored supplement declares a property: no filter can be
    /// affected by a supplement.
    pub(crate) fn is_empty(&self) -> bool {
        self.urls.is_empty()
    }

    /// True when `scope` asks for a supplement that declares properties.
    pub(crate) fn asked_in(&self, scope: &Scope) -> bool {
        !self.is_empty() && scope.asked.iter().any(|url| self.urls.contains(url))
    }

    /// The supplements of `system` that declare `property` and can be used.
    fn declaring<'a>(
        &'a self,
        system: &str,
        property: &'a str,
    ) -> impl Iterator<Item = &'a PropertySupplement> {
        self.by_target
            .get(system)
            .into_iter()
            .flatten()
            .filter(move |s| s.info.case_conflict.is_none())
            .filter(move |s| s.properties.iter().any(|p| p == property))
    }

    /// True when a filter of `compose` is on a property that a supplement
    /// of its code system declares, whether or not that supplement is in
    /// use.
    pub(crate) fn has_candidates(&self, compose: &Value) -> bool {
        !self.is_empty()
            && clauses(compose).any(|clause| {
                let Some(system) = clause.get("system").and_then(Value::as_str) else {
                    return false;
                };
                filters(clause).any(|filter| {
                    eligible(filter)
                        .is_some_and(|property| self.declaring(system, property).next().is_some())
                })
            })
    }
}

/// The supplements asked for where a compose is evaluated; see the module
/// documentation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Scope {
    /// URLs (no version) of the supplements asked for.
    asked: Vec<String>,
    /// Storage ids of the stored value sets on the way here whose
    /// `valueset-supplement` extensions were not read yet. They are read
    /// only when a filter needs to know.
    unread: Vec<String>,
}

impl Scope {
    /// The scope of a request that asks for `use_supplements` (canonicals).
    pub(crate) fn of_request(use_supplements: &[String]) -> Self {
        let mut scope = Self::default();
        scope.ask(use_supplements.iter().map(String::as_str));
        scope
    }

    /// Add supplements, given as canonicals.
    pub(crate) fn ask<'a>(&mut self, canonicals: impl IntoIterator<Item = &'a str>) {
        for canonical in canonicals {
            let url = canonical.split('|').next().unwrap_or(canonical);
            if !url.is_empty() && !self.asked.iter().any(|asked| asked == url) {
                self.asked.push(url.to_string());
            }
        }
    }

    /// True when a supplement is asked for.
    pub(crate) fn asks_for_any(&self) -> bool {
        !self.asked.is_empty()
    }

    /// The same text for two scopes that ask for the same supplements:
    /// those asked for, and the stored value sets whose asks are not read
    /// yet, each sorted. For telling apart expansions of one value set
    /// reached where different supplements are asked for.
    pub(crate) fn fingerprint(&self) -> String {
        let sorted = |list: &[String]| {
            let mut list: Vec<&str> = list.iter().map(String::as_str).collect();
            list.sort_unstable();
            list.dedup();
            list.join("\u{1}")
        };
        format!("{}\u{2}{}", sorted(&self.asked), sorted(&self.unread))
    }

    /// Enter a value set whose resource is at hand.
    pub(crate) fn enter_resource(&mut self, value_set: &Value) {
        let asked = asked_for(value_set);
        self.ask(asked.iter().map(String::as_str));
    }

    /// Enter a stored value set; what it asks for is read when needed.
    pub(crate) fn enter_stored(&mut self, value_set_id: &str) {
        if !self.unread.iter().any(|id| id == value_set_id) {
            self.unread.push(value_set_id.to_string());
        }
    }

    /// The stored value sets whose extensions still have to be read.
    pub(crate) fn unread(&self) -> &[String] {
        &self.unread
    }

    /// Record what the [`Self::unread`] value sets ask for.
    pub(crate) fn read<'a>(&mut self, asked: impl IntoIterator<Item = &'a str>) {
        self.unread.clear();
        self.ask(asked);
    }

    fn asks(&self, supplement: &PropertySupplement) -> bool {
        let url = supplement.info.supplement_url();
        self.asked.iter().any(|asked| asked == url)
    }
}

/// True when the CodeSystem `resource` is a supplement that declares a
/// property: one whose values compose filters may read.
pub(crate) fn declares_properties(resource: &Value) -> bool {
    resource.get("content").and_then(Value::as_str) == Some("supplement")
        && resource
            .get("property")
            .and_then(Value::as_array)
            .is_some_and(|declared| !declared.is_empty())
}

/// The supplements a value set asks for, as the canonicals it gives: with
/// the `valueset-supplement` extension, and with `useSupplement` expansion
/// parameters on its compose. The same reading as the operations use for
/// displays and designations.
pub(crate) fn asked_for(value_set: &Value) -> Vec<String> {
    crate::operations::supplements::asked_for_by_value_set(value_set)
}

/// [`asked_for`] for a stored value set of which only the two places that
/// can ask were read: `ValueSet.extension` and `ValueSet.compose.extension`.
pub(crate) fn asked_for_in(
    extensions: Option<Value>,
    compose_extensions: Option<Value>,
) -> Vec<String> {
    asked_for(&serde_json::json!({
        "extension": extensions,
        "compose": {"extension": compose_extensions},
    }))
}

fn clauses(compose: &Value) -> impl Iterator<Item = &Value> {
    ["include", "exclude"]
        .into_iter()
        .filter_map(|key| compose.get(key).and_then(Value::as_array))
        .flatten()
}

fn filters(clause: &Value) -> impl Iterator<Item = &Value> {
    clause
        .get("filter")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The property of a filter whose result a supplement's values can change:
/// one of the operators that compare property values, on a property that is
/// neither the concept identifier nor one with a built-in meaning (those
/// are the code system's to state).
fn eligible(filter: &Value) -> Option<&str> {
    let property = filter.get("property").and_then(Value::as_str)?;
    let op = filter.get("op").and_then(Value::as_str)?;
    if property.is_empty()
        || matches!(property, "concept" | "code" | "constraint")
        || KnownProperty::from_name(property).is_some()
    {
        return None;
    }
    matches!(op, "=" | "in" | "not-in" | "!=" | "exists" | "regex").then_some(property)
}

/// Remove every [`mark_key`] from `compose`. True when there was one.
pub(crate) fn unmark(compose: &mut Value) -> bool {
    let mut removed = false;
    for key in ["include", "exclude"] {
        let Some(clauses) = compose.get_mut(key).and_then(Value::as_array_mut) else {
            continue;
        };
        for clause in clauses {
            let Some(filters) = clause.get_mut("filter").and_then(Value::as_array_mut) else {
                continue;
            };
            for filter in filters {
                if let Some(object) = filter.as_object_mut() {
                    removed |= object.remove(mark_key()).is_some();
                }
            }
        }
    }
    removed
}

/// True when a filter of `compose` carries a [`mark_key`].
#[cfg(test)]
fn is_marked(compose: &Value) -> bool {
    clauses(compose).any(|clause| filters(clause).any(|filter| filter.get(mark_key()).is_some()))
}

/// Mark the filters of `compose` that read supplements: those on a property
/// that a supplement of the clause's code system declares, when that
/// supplement is global or `scope` asks for it. Marks that were there are
/// removed first. True when a filter was marked.
///
/// `scope` must have nothing unread when [`PropertySupplements::has_candidates`]
/// is true for the compose; a supplement that only an unread value set asks
/// for is not seen.
pub(crate) fn mark(compose: &mut Value, catalog: &PropertySupplements, scope: &Scope) -> bool {
    unmark(compose);
    if catalog.is_empty() {
        return false;
    }
    let mut marked = false;
    for key in ["include", "exclude"] {
        let Some(clauses) = compose.get_mut(key).and_then(Value::as_array_mut) else {
            continue;
        };
        for clause in clauses {
            let Some(system) = clause
                .get("system")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                continue;
            };
            let Some(filters) = clause.get_mut("filter").and_then(Value::as_array_mut) else {
                continue;
            };
            for filter in filters {
                let Some(property) = eligible(filter) else {
                    continue;
                };
                let in_use: Vec<Value> = catalog
                    .declaring(&system, property)
                    .filter(|s| s.global || scope.asks(s))
                    .map(|s| {
                        serde_json::json!({
                            "id": s.system_id,
                            "version": s.info.target_version,
                        })
                    })
                    .collect();
                if !in_use.is_empty() {
                    filter[mark_key()] = Value::Array(in_use);
                    marked = true;
                }
            }
        }
    }
    marked
}

/// A supplement a marked filter reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MarkedSupplement {
    /// Storage id of the supplement.
    pub(crate) system_id: String,
    /// The version of the code system it supplements, when it names one.
    pub(crate) target_version: Option<String>,
}

impl MarkedSupplement {
    /// True when the supplement applies to version `version_in_use` of the
    /// code system, as [`SupplementInfo::applies_to_version`] has it.
    pub(crate) fn applies_to_version(&self, version_in_use: Option<&str>) -> bool {
        match (self.target_version.as_deref(), version_in_use) {
            (Some(pinned), Some(used)) => pinned == used,
            _ => true,
        }
    }
}

/// A filter that reads supplements.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct MarkedFilter {
    /// The filter, without its mark: what the code system is asked.
    pub(crate) filter: Value,
    pub(crate) supplements: Vec<MarkedSupplement>,
}

impl MarkedFilter {
    pub(crate) fn property(&self) -> &str {
        self.filter
            .get("property")
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    /// True when any of the supplements names a version of the code system,
    /// so that the version in use has to be known.
    pub(crate) fn needs_version(&self) -> bool {
        self.supplements.iter().any(|s| s.target_version.is_some())
    }

    /// What the supplements are asked, and whether the filter selects the
    /// concepts that do not pass it. `None` for a filter the code system's
    /// own evaluation refuses (an `exists` value that is not a boolean).
    pub(crate) fn test(&self) -> Option<(Test, bool)> {
        let op = self.filter.get("op").and_then(Value::as_str)?;
        let value = self.filter.get("value").and_then(Value::as_str)?;
        let list = || {
            let mut seen = HashSet::new();
            value
                .split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty() && seen.insert(*v))
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        Some(match op {
            "=" => (Test::Equals(value.to_string()), false),
            "!=" => (Test::Equals(value.to_string()), true),
            "in" => (Test::In(list()), false),
            "not-in" => (Test::In(list()), true),
            "exists" => match value {
                "true" => (Test::Exists, false),
                "false" => (Test::Exists, true),
                _ => return None,
            },
            "regex" => (Test::Regex(value.to_string()), false),
            _ => return None,
        })
    }
}

/// What a supplement's values of one property are tested for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Test {
    /// A value equal to this one.
    Equals(String),
    /// A value among these.
    In(Vec<String>),
    /// Any value.
    Exists,
    /// A value this pattern matches, whole.
    Regex(String),
}

/// Split the filters of `clause` into those that read supplements and the
/// rest. `None` when no filter is marked; otherwise the clause with only
/// the other filters (`None` when there are none) and the marked ones.
pub(crate) fn split_marked(clause: &Value) -> Option<(Option<Value>, Vec<MarkedFilter>)> {
    let all = clause.get("filter").and_then(Value::as_array)?;
    if !all.iter().any(|filter| filter.get(mark_key()).is_some()) {
        return None;
    }
    let mut rest: Vec<Value> = Vec::new();
    let mut marked: Vec<MarkedFilter> = Vec::new();
    for filter in all {
        let supplements: Vec<MarkedSupplement> = filter
            .get(mark_key())
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                Some(MarkedSupplement {
                    system_id: entry.get("id").and_then(Value::as_str)?.to_string(),
                    target_version: entry
                        .get("version")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                })
            })
            .collect();
        let mut plain = filter.clone();
        if let Some(object) = plain.as_object_mut() {
            object.remove(mark_key());
        }
        if supplements.is_empty() {
            rest.push(plain);
        } else {
            marked.push(MarkedFilter {
                filter: plain,
                supplements,
            });
        }
    }
    let with_filters = |filters: Vec<Value>| {
        let mut clause = clause.clone();
        clause["filter"] = Value::Array(filters);
        clause
    };
    let rest = (!rest.is_empty()).then(|| with_filters(rest));
    Some((rest, marked))
}

/// `clause` with `filter` as its only filter.
pub(crate) fn clause_with_filter(clause: &Value, filter: &Value) -> Value {
    let mut clause = clause.clone();
    clause["filter"] = Value::Array(vec![filter.clone()]);
    clause
}

/// The error for a `regex` filter for which the supplements have more
/// values of the property than [`MAX_SUPPLEMENT_FILTER_CODES`]: every value
/// has to be read and matched, so the values bound the work, whatever number
/// of them match.
pub(crate) fn too_many_values(property: &str) -> crate::error::HtsError {
    crate::error::HtsError::ExpansionTooCostly(format!(
        "The regex filter on property '{property}' would read more than \
         {MAX_SUPPLEMENT_FILTER_CODES} values from the supplements in use"
    ))
}

/// The error for a filter whose supplements select more codes than
/// [`MAX_SUPPLEMENT_FILTER_CODES`].
pub(crate) fn too_many_codes(property: &str) -> crate::error::HtsError {
    crate::error::HtsError::ExpansionTooCostly(format!(
        "The filter on property '{property}' selects more than \
         {MAX_SUPPLEMENT_FILTER_CODES} codes from the supplements in use"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SYSTEM: &str = "http://example.org/cs";
    const SUPPLEMENT: &str = "http://example.org/supplement";

    fn supplement(url: &str, id: &str, global: bool, properties: &[&str]) -> PropertySupplement {
        PropertySupplement {
            system_id: id.to_string(),
            info: SupplementInfo::from_canonical(SYSTEM, url, Some("1")),
            global,
            properties: properties.iter().map(|p| p.to_string()).collect(),
        }
    }

    fn compose(filters: Value) -> Value {
        json!({"include": [{"system": SYSTEM, "filter": filters}]})
    }

    fn marks(compose: &Value) -> Vec<Value> {
        compose["include"][0]["filter"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.get(mark_key()).cloned().unwrap_or(Value::Null))
            .collect()
    }

    #[test]
    fn a_filter_is_marked_only_for_a_supplement_in_scope_that_declares_its_property() {
        let catalog = PropertySupplements::new([supplement(SUPPLEMENT, "s1", false, &["band"])]);
        let filters = json!([
            {"property": "band", "op": "=", "value": "urgent"},
            {"property": "other", "op": "=", "value": "x"},
            {"property": "concept", "op": "is-a", "value": "c1"}
        ]);

        // Nobody asks for the supplement.
        let mut unasked = compose(filters.clone());
        assert!(catalog.has_candidates(&unasked));
        assert!(!mark(&mut unasked, &catalog, &Scope::default()));
        assert!(!is_marked(&unasked));

        // The request asks for it, with a version.
        let mut asked = compose(filters);
        let scope = Scope::of_request(&[format!("{SUPPLEMENT}|1")]);
        assert!(catalog.asked_in(&scope));
        assert!(mark(&mut asked, &catalog, &scope));
        assert_eq!(
            marks(&asked),
            [
                json!([{"id": "s1", "version": null}]),
                Value::Null,
                Value::Null
            ]
        );
    }

    #[test]
    fn a_global_supplement_needs_no_asking_and_a_mark_that_arrives_is_dropped() {
        let catalog = PropertySupplements::new([supplement(SUPPLEMENT, "s1", true, &["band"])]);
        let mut value = compose(json!([
            {"property": "band", "op": "exists", "value": "true"},
            {"property": "other", "op": "=", "value": "x", (mark_key()): [{"id": "forged"}]}
        ]));
        assert!(mark(&mut value, &catalog, &Scope::default()));
        assert_eq!(
            marks(&value),
            [json!([{"id": "s1", "version": null}]), Value::Null]
        );

        // With no supplement that declares properties, marking only removes.
        let mut forged = compose(json!([
            {"property": "band", "op": "=", "value": "x", (mark_key()): [{"id": "forged"}]}
        ]));
        assert!(!mark(
            &mut forged,
            &PropertySupplements::default(),
            &Scope::default()
        ));
        assert!(!is_marked(&forged));
    }

    #[test]
    fn filters_on_the_concept_or_a_built_in_property_and_other_operators_are_left_alone() {
        let catalog = PropertySupplements::new([supplement(
            SUPPLEMENT,
            "s1",
            true,
            &["band", "status", "concept", "parent"],
        )]);
        let mut value = compose(json!([
            {"property": "status", "op": "=", "value": "retired"},
            {"property": "concept", "op": "in", "value": "a,b"},
            {"property": "band", "op": "is-a", "value": "x"},
            {"property": "parent", "op": "=", "value": "x"}
        ]));
        assert!(mark(&mut value, &catalog, &Scope::default()));
        let marked = marks(&value);
        assert_eq!(&marked[..3], [Value::Null, Value::Null, Value::Null]);
        assert!(marked[3].is_array());
    }

    #[test]
    fn a_supplement_of_another_code_system_or_with_a_case_conflict_is_not_read() {
        let mut conflicting = supplement(SUPPLEMENT, "s1", true, &["band"]);
        conflicting.info.case_conflict = Some("conflict".into());
        let mut elsewhere =
            supplement("http://example.org/other-supplement", "s2", true, &["band"]);
        elsewhere.info.target_url = "http://example.org/other".into();
        let catalog = PropertySupplements::new([conflicting, elsewhere]);
        let mut value = compose(json!([{"property": "band", "op": "=", "value": "x"}]));
        assert!(!catalog.has_candidates(&value));
        assert!(!mark(&mut value, &catalog, &Scope::default()));
    }

    #[test]
    fn only_the_preferred_row_of_a_supplement_url_is_kept() {
        let catalog = PropertySupplements::new([
            supplement(SUPPLEMENT, "preferred", true, &["band"]),
            supplement(SUPPLEMENT, "older", true, &["band", "other"]),
        ]);
        let mut value = compose(json!([
            {"property": "band", "op": "=", "value": "x"},
            {"property": "other", "op": "=", "value": "x"}
        ]));
        assert!(mark(&mut value, &catalog, &Scope::default()));
        assert_eq!(
            marks(&value),
            [json!([{"id": "preferred", "version": null}]), Value::Null]
        );
    }

    #[test]
    fn a_scope_collects_what_value_sets_ask_for() {
        let mut scope = Scope::of_request(&[]);
        scope.enter_resource(&json!({
            "extension": [
                {"url": VALUESET_SUPPLEMENT, "valueCanonical": format!("{SUPPLEMENT}|2")},
                {"url": "http://example.org/other", "valueCanonical": "http://example.org/x"}
            ]
        }));
        scope.enter_stored("vs-1");
        scope.enter_stored("vs-1");
        assert_eq!(scope.unread(), ["vs-1"]);
        scope.read(["http://example.org/second"]);
        assert!(scope.unread().is_empty());
        assert_eq!(scope.asked, [SUPPLEMENT, "http://example.org/second"]);
    }

    #[test]
    fn marked_filters_are_split_from_the_rest() {
        let clause = json!({
            "system": SYSTEM,
            "version": "1.0",
            "filter": [
                {"property": "concept", "op": "is-a", "value": "c1"},
                {"property": "band", "op": "not-in", "value": "a, b,a",
                 (mark_key()): [{"id": "s1", "version": "1.0"}]}
            ]
        });
        let (rest, marked) = split_marked(&clause).expect("a marked filter");
        let rest = rest.expect("another filter");
        assert_eq!(rest["version"], "1.0");
        assert_eq!(rest["filter"].as_array().unwrap().len(), 1);
        assert_eq!(marked.len(), 1);
        assert_eq!(marked[0].property(), "band");
        assert!(marked[0].filter.get(mark_key()).is_none());
        assert!(marked[0].needs_version());
        assert!(marked[0].supplements[0].applies_to_version(Some("1.0")));
        assert!(!marked[0].supplements[0].applies_to_version(Some("2.0")));
        assert!(marked[0].supplements[0].applies_to_version(None));
        assert_eq!(
            marked[0].test(),
            Some((Test::In(vec!["a".into(), "b".into()]), true))
        );

        let only = json!({"system": SYSTEM, "filter": [
            {"property": "band", "op": "exists", "value": "false", (mark_key()): [{"id": "s1"}]}
        ]});
        let (rest, marked) = split_marked(&only).expect("a marked filter");
        assert!(rest.is_none());
        assert_eq!(marked[0].test(), Some((Test::Exists, true)));

        assert!(
            split_marked(&json!({"system": SYSTEM, "filter": [
                {"property": "band", "op": "=", "value": "x"}
            ]}))
            .is_none()
        );
    }

    #[test]
    fn a_key_a_client_can_write_is_not_a_mark() {
        // The prefix, and the key of an earlier design, are unknown
        // elements: no engine splits such a filter off as one that reads
        // supplements, whether or not the compose went through `mark`.
        for key in [MARK_PREFIX, "hts-supplements-", "hts-supplements-0"] {
            let clause = json!({"system": SYSTEM, "filter": [
                {"property": "band", "op": "=", "value": "x", (key): [{"id": "s1"}]}
            ]});
            assert!(split_marked(&clause).is_none(), "{key}");
        }
        assert!(mark_key().len() > MARK_PREFIX.len() + 32);
        assert_eq!(mark_key(), mark_key());
    }
}
