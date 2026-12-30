//! Concept properties with a built-in meaning: `notSelectable`, `status`,
//! `inactive` and `deprecated`.
//!
//! FHIR defines these at <http://hl7.org/fhir/concept-properties>. A code
//! system uses them under any local code, and often without declaring them
//! at all, so a `ValueSet.compose.include.filter` that names one of them
//! cannot be answered by comparing stored `(property, value)` rows:
//!
//! * the property is found by its **uri**, whatever local code the code
//!   system gave it; by its standard code where the code system declares
//!   nothing for that code; and not at all where the code system declares
//!   that code with another uri (then it is a property of the code system's
//!   own, and a filter on it compares stored values like any other);
//! * `inactive` and `deprecated` always have a value. A concept is inactive
//!   when its `inactive` property is true or its status is `retired` or
//!   `inactive`; deprecated when its `deprecated` property is true or its
//!   status is `deprecated`. Every other concept is `false`;
//! * `status` is the `status` property, or `inactive` / `deprecated` when the
//!   concept has no status but one of those flags;
//! * `notSelectable` has a value only when the concept states one.
//!
//! A concept with no value is selected by `not-in` and by `exists = false`,
//! and by nothing else. Values compare case-sensitively.
//!
//! Both backends build their SQL from [`PropertyPredicate::sql`], so the two
//! cannot disagree on any of this; [`PropertyPredicate::matches`] is the same
//! rule in Rust, used by tests to check the SQL against.

use serde_json::Value;

use crate::error::HtsError;

/// Status values that make a concept inactive.
const INACTIVE_STATUSES: [&str; 2] = ["retired", "inactive"];

/// A concept property with a built-in meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KnownProperty {
    NotSelectable,
    Status,
    Inactive,
    Deprecated,
}

impl KnownProperty {
    /// The property a standard code names, if any.
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            "notSelectable" => Some(Self::NotSelectable),
            "status" => Some(Self::Status),
            "inactive" => Some(Self::Inactive),
            "deprecated" => Some(Self::Deprecated),
            _ => None,
        }
    }

    /// The standard code of the property.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::NotSelectable => "notSelectable",
            Self::Status => "status",
            Self::Inactive => "inactive",
            Self::Deprecated => "deprecated",
        }
    }
}

/// The namespace of the standard concept properties.
const STANDARD_PROPERTIES: &str = "http://hl7.org/fhir/concept-properties#";

/// The uri FHIR itself gives the `inactive` property of SNOMED CT
/// (<https://hl7.org/fhir/snomedct.html#props>): the same property, under
/// the name of the RF2 column it is derived from.
const SNOMED_INACTIVE: &str = "http://snomed.info/field/Concept.active";

/// Whether a `CodeSystem.property.uri` names the standard property
/// `canonical`. The whole uri decides: `…/some-other-properties#status` is a
/// property of that namespace, not the standard `status`.
fn names_standard_property(uri: &str, canonical: &str) -> bool {
    uri.strip_prefix(STANDARD_PROPERTIES) == Some(canonical)
        || (canonical == "inactive" && uri == SNOMED_INACTIVE)
}

/// The local codes under which a code system holds the standard property
/// `canonical`, given its `CodeSystem.property` array.
///
/// A declaration whose `uri` is `http://hl7.org/fhir/concept-properties#<canonical>`
/// names the property, whatever its `code`. The standard code itself counts
/// too, unless the code system declares that code with a uri of another
/// property.
pub(crate) fn local_property_codes(declared: Option<&Value>, canonical: &str) -> Vec<String> {
    let mut codes: Vec<String> = Vec::new();
    let mut standard_code_is_another_property = false;
    for entry in declared.and_then(Value::as_array).into_iter().flatten() {
        let Some(code) = entry.get("code").and_then(Value::as_str) else {
            continue;
        };
        let uri = entry.get("uri").and_then(Value::as_str).unwrap_or("");
        if names_standard_property(uri, canonical) {
            if code != canonical && !codes.iter().any(|c| c == code) {
                codes.push(code.to_string());
            }
        } else if code == canonical && !uri.is_empty() {
            standard_code_is_another_property = true;
        }
    }
    if !standard_code_is_another_property {
        codes.insert(0, canonical.to_string());
    }
    codes
}

/// The local codes of each [`KnownProperty`] in one code system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KnownPropertyCodes {
    not_selectable: Vec<String>,
    status: Vec<String>,
    inactive: Vec<String>,
    deprecated: Vec<String>,
}

impl Default for KnownPropertyCodes {
    /// A code system that declares no properties: the standard codes.
    fn default() -> Self {
        Self::from_declarations(None)
    }
}

impl KnownPropertyCodes {
    /// From a `CodeSystem.property` array.
    pub(crate) fn from_declarations(declared: Option<&Value>) -> Self {
        let codes = |known: KnownProperty| local_property_codes(declared, known.name());
        Self {
            not_selectable: codes(KnownProperty::NotSelectable),
            status: codes(KnownProperty::Status),
            inactive: codes(KnownProperty::Inactive),
            deprecated: codes(KnownProperty::Deprecated),
        }
    }

    /// The local codes of `known`; empty when the code system uses the
    /// standard code for a property of its own.
    pub(crate) fn codes(&self, known: KnownProperty) -> &[String] {
        match known {
            KnownProperty::NotSelectable => &self.not_selectable,
            KnownProperty::Status => &self.status,
            KnownProperty::Inactive => &self.inactive,
            KnownProperty::Deprecated => &self.deprecated,
        }
    }

    /// The built-in property a filter on `name` is about, if it is one in
    /// this code system.
    pub(crate) fn filter_property(&self, name: &str) -> Option<KnownProperty> {
        let known = KnownProperty::from_name(name)?;
        (!self.codes(known).is_empty()).then_some(known)
    }

    /// How many local codes the built-in properties have.
    pub(crate) fn names(&self) -> usize {
        self.not_selectable.len() + self.status.len() + self.inactive.len() + self.deprecated.len()
    }

    /// What the built-in properties say about a concept with these
    /// `(property code, value)` pairs.
    pub(crate) fn values<'a>(
        &self,
        properties: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> KnownValues {
        let mut not_selectable: Vec<String> = Vec::new();
        let mut status: Vec<String> = Vec::new();
        let mut inactive_flag = false;
        let mut deprecated_flag = false;
        let holds = |codes: &[String], code: &str| codes.iter().any(|c| c == code);
        for (code, value) in properties {
            if holds(&self.not_selectable, code) {
                not_selectable.push(value.to_string());
            }
            if holds(&self.status, code) {
                status.push(value.to_string());
            }
            if holds(&self.inactive, code) && value == "true" {
                inactive_flag = true;
            }
            if holds(&self.deprecated, code) && value == "true" {
                deprecated_flag = true;
            }
        }
        let stated_status = !status.is_empty();
        let inactive = inactive_flag
            || status
                .iter()
                .any(|s| INACTIVE_STATUSES.contains(&s.as_str()));
        let deprecated = deprecated_flag || status.iter().any(|s| s == "deprecated");
        if !stated_status {
            if inactive_flag {
                status.push("inactive".to_string());
            } else if deprecated_flag {
                status.push("deprecated".to_string());
            }
        }
        KnownValues {
            not_selectable,
            status,
            stated_status,
            inactive,
            deprecated,
        }
    }
}

/// The values of the built-in properties of one concept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KnownValues {
    /// Stated `notSelectable` values (normally none or one).
    pub(crate) not_selectable: Vec<String>,
    /// The status: the stated values, or the one implied by the `inactive`
    /// or `deprecated` flag. Empty when nothing says what the status is.
    pub(crate) status: Vec<String>,
    /// Whether `status` was stated by a status property.
    pub(crate) stated_status: bool,
    pub(crate) inactive: bool,
    pub(crate) deprecated: bool,
}

impl KnownValues {
    #[cfg_attr(not(test), allow(dead_code))]
    fn of(&self, known: KnownProperty) -> Vec<&str> {
        match known {
            KnownProperty::NotSelectable => {
                self.not_selectable.iter().map(String::as_str).collect()
            }
            KnownProperty::Status => self.status.iter().map(String::as_str).collect(),
            KnownProperty::Inactive => vec![if self.inactive { "true" } else { "false" }],
            KnownProperty::Deprecated => vec![if self.deprecated { "true" } else { "false" }],
        }
    }
}

/// What a filter asks of the property's value.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Test {
    /// `=`, `in`: the value is one of these.
    In(Vec<String>),
    /// `not-in`, `!=`: the value is none of these, or there is no value.
    NotIn(Vec<String>),
    /// `exists`: there is (`true`) or is not (`false`) a value.
    Exists(bool),
}

/// The property a predicate reads.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// A built-in property, with the code system's local codes.
    Known(KnownProperty, KnownPropertyCodes),
    /// The stored values of one property code.
    Stored(String),
}

/// One `compose.include.filter` on a concept property that this module
/// answers: any of `=`, `in`, `not-in`, `!=`, `exists` on a built-in
/// property, and `exists` on any other property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PropertyPredicate {
    target: Target,
    test: Test,
}

/// A [`PropertyPredicate`] with its values indexed, so that how many it lists
/// does not count for each concept it is tried on.
pub(crate) struct PropertyMatcher<'p> {
    predicate: &'p PropertyPredicate,
    listed: std::collections::HashSet<&'p str>,
}

impl PropertyMatcher<'_> {
    /// Whether a concept with these `(property code, value)` pairs is
    /// selected.
    pub(crate) fn matches<'a>(
        &self,
        properties: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> bool {
        let known_values;
        let values: Vec<&str> = match &self.predicate.target {
            Target::Known(known, codes) => {
                known_values = codes.values(properties);
                known_values.of(*known)
            }
            Target::Stored(code) => properties
                .into_iter()
                .filter(|(c, _)| c == code)
                .map(|(_, v)| v)
                .collect(),
        };
        match &self.predicate.test {
            Test::In(_) => values.iter().any(|v| self.listed.contains(v)),
            Test::NotIn(_) => !values.iter().any(|v| self.listed.contains(v)),
            Test::Exists(wanted) => values.is_empty() != *wanted,
        }
    }
}

/// True when [`PropertyPredicate::new`] may answer a filter with this
/// property and operator. A check on the filter alone, so a caller can skip
/// reading the code system's property declarations for every other filter.
pub(crate) fn filter_may_apply(property: &str, op: &str) -> bool {
    if matches!(property, "concept" | "code" | "constraint") {
        return false;
    }
    match op {
        "exists" => true,
        "=" | "in" | "not-in" | "!=" => KnownProperty::from_name(property).is_some(),
        _ => false,
    }
}

/// True when the filter names a built-in property by its standard code, so
/// that the code system's declarations decide what it means.
pub(crate) fn filter_needs_declarations(property: &str) -> bool {
    KnownProperty::from_name(property).is_some()
}

/// The most values an `in` / `not-in` filter on a built-in property takes.
/// Each is one bound parameter of the statement, a few times over, and the
/// databases take 32,766 (SQLite) and 65,535 (PostgreSQL) parameters.
pub(crate) const MAX_FILTER_VALUES: usize = 5_000;

/// The distinct values of a comma-separated filter value, in order.
fn comma_separated(value: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    value
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty() && seen.insert(*v))
        .map(str::to_string)
        .collect()
}

impl PropertyPredicate {
    /// The predicate for a filter, or `None` when the filter is not one this
    /// module answers (the caller then evaluates it as before).
    ///
    /// `codes` are the local codes of the built-in properties in the code
    /// system the filter applies to.
    pub(crate) fn new(
        codes: &KnownPropertyCodes,
        property: &str,
        op: &str,
        value: &str,
    ) -> Result<Option<Self>, HtsError> {
        if !filter_may_apply(property, op) {
            return Ok(None);
        }
        let test = match op {
            "=" | "!=" => {
                let values = vec![value.to_string()];
                if op == "=" {
                    Test::In(values)
                } else {
                    Test::NotIn(values)
                }
            }
            "in" | "not-in" => {
                let values = comma_separated(value);
                if values.len() > MAX_FILTER_VALUES {
                    return Err(HtsError::VsInvalid(format!(
                        "The filter with property = {property}, op = {op} lists {} values; \
                         at most {MAX_FILTER_VALUES} are supported",
                        values.len()
                    )));
                }
                if op == "in" {
                    Test::In(values)
                } else {
                    Test::NotIn(values)
                }
            }
            "exists" => match value {
                "true" => Test::Exists(true),
                "false" => Test::Exists(false),
                other => {
                    return Err(HtsError::VsInvalid(format!(
                        "The filter with property = {property}, op = exists has the value \
                         '{other}', but the value of an exists filter is true or false"
                    )));
                }
            },
            _ => return Ok(None),
        };
        let target = match codes.filter_property(property) {
            Some(known) => Target::Known(known, codes.clone()),
            None if op == "exists" => Target::Stored(property.to_string()),
            None => return Ok(None),
        };
        Ok(Some(Self { target, test }))
    }

    /// Whether a concept with these `(property code, value)` pairs is
    /// selected.
    #[cfg(test)]
    pub(crate) fn matches<'a>(
        &self,
        properties: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> bool {
        self.matcher().matches(properties)
    }

    /// The predicate, ready to be tried on many concepts.
    pub(crate) fn matcher(&self) -> PropertyMatcher<'_> {
        PropertyMatcher {
            predicate: self,
            listed: match &self.test {
                Test::In(values) | Test::NotIn(values) => {
                    values.iter().map(String::as_str).collect()
                }
                Test::Exists(_) => Default::default(),
            },
        }
    }

    /// The predicate as an SQL condition on the concept whose
    /// `concepts.id` is the expression `concept_id`.
    ///
    /// Every value goes through `bind`, which records one text parameter and
    /// returns its placeholder (`?7`, `$7`), so nothing from the request is
    /// written into the statement. `probe` says how `concept_properties` is
    /// read; either way only through an index.
    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    pub(crate) fn sql(
        &self,
        concept_id: &str,
        probe: Probe,
        bind: &mut dyn FnMut(&str) -> String,
    ) -> String {
        let (selects, clauses) = match self.selection() {
            Selection::All => return "(1=1)".to_string(),
            Selection::None => return "(1=0)".to_string(),
            Selection::With(clauses) => (true, clauses),
            Selection::Without(clauses) => (false, clauses),
        };
        let correlated = |bind: &mut dyn FnMut(&str) -> String| -> Vec<String> {
            clauses
                .iter()
                .map(|clause| {
                    format!(
                        "EXISTS (SELECT 1 FROM concept_properties kp \
                         WHERE kp.concept_id = {concept_id} AND {})",
                        clause.rows("kp", bind)
                    )
                })
                .collect()
        };
        match (selects, probe) {
            // The concepts that have the property, read once.
            (true, Probe::Sets) => {
                let sets: Vec<String> = clauses
                    .iter()
                    .map(|clause| {
                        format!(
                            "SELECT kp.concept_id FROM concept_properties kp WHERE {}",
                            clause.rows("kp", bind)
                        )
                    })
                    .collect();
                format!("{concept_id} IN ({})", sets.join(" UNION ALL "))
            }
            (true, Probe::PerConcept) => format!("({})", correlated(bind).join(" OR ")),
            // "Has no such property" is asked of each concept, whatever the
            // probe: a `NOT IN (SELECT …)` is only fast while the set fits
            // the database's working memory, a `NOT EXISTS` is an anti-join
            // or an index lookup per concept.
            (false, _) => {
                let none: Vec<String> = correlated(bind)
                    .into_iter()
                    .map(|exists| format!("NOT {exists}"))
                    .collect();
                format!("({})", none.join(" AND "))
            }
        }
    }

    /// The [`Probe`] for a statement that selects from a whole code system.
    /// `small` says whether the system has at most [`SMALL_SYSTEM_CONCEPTS`]
    /// concepts; it is asked only when the answer changes the statement.
    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    pub(crate) fn whole_system_probe(&self, small: impl FnOnce() -> bool) -> Probe {
        match self.selection() {
            Selection::With(_) if small() => Probe::PerConcept,
            _ => Probe::Sets,
        }
    }

    /// The predicate in terms of `concept_properties` rows.
    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    fn selection(&self) -> Selection {
        let (wanted, clauses) = match (&self.target, &self.test) {
            (Target::Stored(code), Test::Exists(wanted)) => {
                (*wanted, vec![Clause::any(std::slice::from_ref(code))])
            }
            // `new` builds `Stored` for `exists` only.
            (Target::Stored(_), _) => return Selection::None,
            (Target::Known(known, codes), Test::Exists(wanted)) => match known {
                // Always `true` or `false`.
                KnownProperty::Inactive | KnownProperty::Deprecated => {
                    return if *wanted {
                        Selection::All
                    } else {
                        Selection::None
                    };
                }
                KnownProperty::NotSelectable => (*wanted, vec![Clause::any(&codes.not_selectable)]),
                KnownProperty::Status => (
                    *wanted,
                    vec![
                        Clause::any(&codes.status),
                        Clause::with(&codes.inactive, &["true"]),
                        Clause::with(&codes.deprecated, &["true"]),
                    ],
                ),
            },
            (Target::Known(known, codes), Test::In(values) | Test::NotIn(values)) => {
                let wanted = matches!(self.test, Test::In(_));
                let wants = |v: &str| values.iter().any(|w| w == v);
                let truth = |clauses: Vec<Clause>| match (wants("true"), wants("false")) {
                    (true, true) => Err(true),
                    (false, false) => Err(false),
                    (true, false) => Ok((wanted, clauses)),
                    (false, true) => Ok((!wanted, clauses)),
                };
                let selection = match known {
                    KnownProperty::NotSelectable => {
                        Ok((wanted, vec![Clause::with(&codes.not_selectable, values)]))
                    }
                    KnownProperty::Inactive => truth(vec![
                        Clause::with(&codes.inactive, &["true"]),
                        Clause::with(&codes.status, &INACTIVE_STATUSES),
                    ]),
                    KnownProperty::Deprecated => truth(vec![
                        Clause::with(&codes.deprecated, &["true"]),
                        Clause::with(&codes.status, &["deprecated"]),
                    ]),
                    KnownProperty::Status => {
                        let mut clauses = vec![Clause::with(&codes.status, values)];
                        // Without a status property, the flags say what it
                        // is: `inactive` first, then `deprecated`.
                        if wants("inactive") {
                            clauses.push(
                                Clause::with(&codes.inactive, &["true"])
                                    .without(Clause::any(&codes.status)),
                            );
                        }
                        if wants("deprecated") {
                            clauses.push(
                                Clause::with(&codes.deprecated, &["true"])
                                    .without(Clause::any(&codes.status))
                                    .without(Clause::with(&codes.inactive, &["true"])),
                            );
                        }
                        Ok((wanted, clauses))
                    }
                };
                match selection {
                    Ok(selection) => selection,
                    // Every concept has one of `true` and `false`.
                    Err(always) => {
                        return if always == wanted {
                            Selection::All
                        } else {
                            Selection::None
                        };
                    }
                }
            }
        };
        // A property the code system does not have selects nothing.
        let clauses: Vec<Clause> = clauses.into_iter().filter(|c| !c.is_empty()).collect();
        match (wanted, clauses.is_empty()) {
            (true, true) => Selection::None,
            (false, true) => Selection::All,
            (true, false) => Selection::With(clauses),
            (false, false) => Selection::Without(clauses),
        }
    }
}

/// How a condition reads `concept_properties`.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Probe {
    /// `id IN (SELECT concept_id …)`: the concepts that have the property
    /// are read once from the `(property, value, concept_id)` index. For a
    /// statement over a large code system, where a selective filter then
    /// drives the statement from that index instead of visiting every
    /// concept of the system. That index has no code system in it, so the
    /// rows of every code system with the property are read.
    Sets,
    /// `EXISTS (… WHERE concept_id = id …)`: one lookup per concept in the
    /// `(concept_id, property, value)` index. For a statement over a few
    /// concepts: candidates another filter selected, or a small code system,
    /// which then does not pay for the rows of a large one beside it.
    PerConcept,
}

/// A code system with at most this many concepts is filtered concept by
/// concept ([`Probe::PerConcept`]).
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) const SMALL_SYSTEM_CONCEPTS: usize = 2_000;

/// The concepts a predicate selects.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
enum Selection {
    All,
    None,
    /// Those that meet one of the clauses.
    With(Vec<Clause>),
    /// Those that meet none of the clauses.
    Without(Vec<Clause>),
}

/// A concept meets a clause when it has a `concept_properties` row with one
/// of `codes` (and one of `values`, when given) and no row that meets one of
/// the `unless` clauses.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
struct Clause {
    codes: Vec<String>,
    values: Option<Vec<String>>,
    unless: Vec<Clause>,
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
impl Clause {
    /// One of `codes`, whatever the value.
    fn any(codes: &[String]) -> Self {
        Self {
            codes: codes.to_vec(),
            values: None,
            unless: Vec::new(),
        }
    }

    /// One of `codes` with one of `values`.
    fn with<S: AsRef<str>>(codes: &[String], values: &[S]) -> Self {
        Self {
            codes: codes.to_vec(),
            values: Some(values.iter().map(|v| v.as_ref().to_string()).collect()),
            unless: Vec::new(),
        }
    }

    fn without(mut self, other: Clause) -> Self {
        // A property the code system does not have excludes nothing.
        if !other.is_empty() {
            self.unless.push(other);
        }
        self
    }

    /// No row can meet it.
    fn is_empty(&self) -> bool {
        self.codes.is_empty() || self.values.as_ref().is_some_and(Vec::is_empty)
    }

    /// The condition on the row `alias`.
    fn rows(&self, alias: &str, bind: &mut dyn FnMut(&str) -> String) -> String {
        let mut placeholders =
            |values: &[String]| values.iter().map(|v| bind(v)).collect::<Vec<_>>().join(",");
        let mut sql = format!("{alias}.property IN ({})", placeholders(&self.codes));
        if let Some(values) = &self.values {
            sql.push_str(&format!(" AND {alias}.value IN ({})", placeholders(values)));
        }
        for (n, unless) in self.unless.iter().enumerate() {
            let other = format!("{alias}{n}");
            let rows = unless.rows(&other, bind);
            sql.push_str(&format!(
                " AND NOT EXISTS (SELECT 1 FROM concept_properties {other} \
                 WHERE {other}.concept_id = {alias}.concept_id AND {rows})"
            ));
        }
        sql
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Namespace of the standard concept properties.
    const CONCEPT_PROPERTIES: &str = "http://hl7.org/fhir/concept-properties#";

    fn uri(name: &str) -> String {
        format!("{CONCEPT_PROPERTIES}{name}")
    }

    #[test]
    fn a_property_is_found_by_its_uri_whatever_its_local_code() {
        let declared = json!([{ "code": "abstract", "uri": uri("notSelectable") }]);
        assert_eq!(
            local_property_codes(Some(&declared), "notSelectable"),
            ["notSelectable", "abstract"]
        );
    }

    #[test]
    fn an_undeclared_property_is_found_by_its_standard_code() {
        assert_eq!(local_property_codes(None, "inactive"), ["inactive"]);
        let other = json!([{ "code": "weight", "uri": "http://example.org/weight" }]);
        assert_eq!(local_property_codes(Some(&other), "inactive"), ["inactive"]);
        // Declared without a uri: nothing says it is another property.
        let no_uri = json!([{ "code": "inactive", "type": "boolean" }]);
        assert_eq!(
            local_property_codes(Some(&no_uri), "inactive"),
            ["inactive"]
        );
    }

    #[test]
    fn the_standard_code_with_another_uri_is_another_property() {
        let declared = json!([{ "code": "notSelectable", "uri": uri("notSelectableX") }]);
        assert!(local_property_codes(Some(&declared), "notSelectable").is_empty());
        let codes = KnownPropertyCodes::from_declarations(Some(&declared));
        assert_eq!(codes.filter_property("notSelectable"), None);
        assert_eq!(
            codes.filter_property("inactive"),
            Some(KnownProperty::Inactive)
        );
        // A filter on it is then not one this module answers.
        assert_eq!(
            PropertyPredicate::new(&codes, "notSelectable", "=", "true").unwrap(),
            None
        );
    }

    /// Another namespace's `#status` / `#deprecated` (as the HL7 work group
    /// code systems of THO declare) is that namespace's property.
    #[test]
    fn a_uri_that_only_ends_like_the_standard_one_is_another_property() {
        let declared = json!([
            {"code": "entityStatus",
             "uri": "http://terminology.hl7.org/CodeSystem/hl7-organizational-entity-concept-properties#status"},
            {"code": "jiraDeprecated",
             "uri": "http://terminology.hl7.org/CodeSystem/hl7-jira-spec-work-group-concept-properties#deprecated"},
            {"code": "grouper", "uri": "http://example.org/properties#notSelectable"},
            {"code": "gone", "uri": "inactive"}
        ]);
        let codes = KnownPropertyCodes::from_declarations(Some(&declared));
        assert_eq!(codes.codes(KnownProperty::Status), ["status"]);
        assert_eq!(codes.codes(KnownProperty::Deprecated), ["deprecated"]);
        assert_eq!(codes.codes(KnownProperty::NotSelectable), ["notSelectable"]);
        assert_eq!(codes.codes(KnownProperty::Inactive), ["inactive"]);
        // So a concept whose `entityStatus` is `inactive` is not inactive.
        let values = codes.values([("entityStatus", "inactive"), ("jiraDeprecated", "true")]);
        assert!(!values.inactive && !values.deprecated && values.status.is_empty());
    }

    /// FHIR's own declaration of the SNOMED CT `inactive` property.
    #[test]
    fn the_snomed_inactive_property_is_the_standard_one() {
        let declared = json!([
            {"code": "inactive", "uri": "http://snomed.info/field/Concept.active"}
        ]);
        let codes = KnownPropertyCodes::from_declarations(Some(&declared));
        assert_eq!(codes.codes(KnownProperty::Inactive), ["inactive"]);
        assert!(codes.values([("inactive", "true")]).inactive);
        // The uri means `inactive` only.
        let declared = json!([
            {"code": "status", "uri": "http://snomed.info/field/Concept.active"}
        ]);
        let codes = KnownPropertyCodes::from_declarations(Some(&declared));
        assert!(codes.codes(KnownProperty::Status).is_empty());
    }

    #[test]
    fn a_list_filter_takes_a_bounded_number_of_values() {
        let list = |n: usize| {
            (0..n)
                .map(|i| format!("v{i}"))
                .collect::<Vec<_>>()
                .join(",")
        };
        for op in ["in", "not-in"] {
            assert!(
                PropertyPredicate::new(&codes(), "status", op, &list(MAX_FILTER_VALUES))
                    .unwrap()
                    .is_some()
            );
            assert!(matches!(
                PropertyPredicate::new(&codes(), "status", op, &list(MAX_FILTER_VALUES + 1)),
                Err(HtsError::VsInvalid(_))
            ));
            // The same value again is not another value.
            let repeated = format!("{},{}", list(MAX_FILTER_VALUES), list(MAX_FILTER_VALUES));
            assert!(PropertyPredicate::new(&codes(), "status", op, &repeated).is_ok());
        }
    }

    /// The concepts of the tx-ecosystem `known-properties` code system.
    fn concepts() -> Vec<(&'static str, Vec<(&'static str, &'static str)>)> {
        vec![
            ("active", vec![("abstract", "false"), ("status", "active")]),
            ("abstract", vec![("abstract", "true"), ("status", "active")]),
            ("retired", vec![("status", "retired")]),
            ("deprecated", vec![("status", "deprecated")]),
            ("flagged-inactive", vec![("inactive", "true")]),
            ("flagged-deprecated", vec![("deprecated", "true")]),
            ("plain", vec![]),
        ]
    }

    fn codes() -> KnownPropertyCodes {
        KnownPropertyCodes::from_declarations(Some(&json!([
            { "code": "abstract", "uri": uri("notSelectable") },
            { "code": "status", "uri": uri("status") },
            { "code": "inactive", "uri": uri("inactive") },
            { "code": "deprecated", "uri": uri("deprecated") },
        ])))
    }

    fn selected(property: &str, op: &str, value: &str) -> Vec<&'static str> {
        let predicate = PropertyPredicate::new(&codes(), property, op, value)
            .unwrap()
            .expect("a filter this module answers");
        let mut out: Vec<&str> = concepts()
            .into_iter()
            .filter(|(_, properties)| predicate.matches(properties.iter().copied()))
            .map(|(code, _)| code)
            .collect();
        out.sort_unstable();
        out
    }

    #[test]
    fn not_selectable_has_a_value_only_where_one_is_stated() {
        assert_eq!(selected("notSelectable", "=", "true"), ["abstract"]);
        assert_eq!(
            selected("notSelectable", "in", "false,true"),
            ["abstract", "active"]
        );
        assert_eq!(
            selected("notSelectable", "exists", "true"),
            ["abstract", "active"]
        );
        assert_eq!(selected("notSelectable", "not-in", "true").len(), 6);
        assert_eq!(
            selected("notSelectable", "exists", "false"),
            [
                "deprecated",
                "flagged-deprecated",
                "flagged-inactive",
                "plain",
                "retired"
            ]
        );
    }

    #[test]
    fn status_falls_back_to_the_inactive_and_deprecated_flags() {
        assert_eq!(selected("status", "=", "retired"), ["retired"]);
        assert_eq!(
            selected("status", "in", "active,deprecated"),
            ["abstract", "active", "deprecated", "flagged-deprecated"]
        );
        assert_eq!(selected("status", "=", "inactive"), ["flagged-inactive"]);
        assert_eq!(
            selected("status", "not-in", "active"),
            [
                "deprecated",
                "flagged-deprecated",
                "flagged-inactive",
                "plain",
                "retired"
            ]
        );
        assert_eq!(selected("status", "exists", "true").len(), 6);
        assert_eq!(selected("status", "exists", "false"), ["plain"]);
    }

    #[test]
    fn inactive_and_deprecated_always_have_a_value() {
        assert_eq!(
            selected("inactive", "=", "true"),
            ["flagged-inactive", "retired"]
        );
        assert_eq!(selected("inactive", "in", "true,false").len(), 7);
        assert_eq!(selected("inactive", "not-in", "true").len(), 5);
        assert_eq!(selected("inactive", "exists", "true").len(), 7);
        assert!(selected("inactive", "exists", "false").is_empty());
        // A retired concept is inactive, not deprecated.
        assert_eq!(
            selected("deprecated", "=", "true"),
            ["deprecated", "flagged-deprecated"]
        );
        assert_eq!(selected("deprecated", "=", "false").len(), 5);
        assert_eq!(selected("deprecated", "not-in", "true").len(), 5);
        assert!(selected("deprecated", "exists", "false").is_empty());
    }

    #[test]
    fn values_are_case_sensitive() {
        assert!(selected("inactive", "=", "TRUE").is_empty());
        assert!(selected("notSelectable", "=", "TRUE").is_empty());
        assert_eq!(selected("inactive", "not-in", "TRUE").len(), 7);
    }

    #[test]
    fn exists_is_answered_for_any_property_and_other_operators_are_not() {
        let codes = KnownPropertyCodes::default();
        let weight = PropertyPredicate::new(&codes, "weight", "exists", "true")
            .unwrap()
            .unwrap();
        assert!(weight.matches([("weight", "3")]));
        assert!(!weight.matches([("height", "3")]));
        for op in ["=", "in", "not-in", "regex"] {
            assert_eq!(
                PropertyPredicate::new(&codes, "weight", op, "3").unwrap(),
                None
            );
        }
        assert_eq!(
            PropertyPredicate::new(&codes, "status", "regex", "a.*").unwrap(),
            None
        );
        assert_eq!(
            PropertyPredicate::new(&codes, "concept", "exists", "true").unwrap(),
            None
        );
    }

    #[test]
    fn an_exists_filter_takes_true_or_false() {
        let error = PropertyPredicate::new(&KnownPropertyCodes::default(), "status", "exists", "x")
            .unwrap_err();
        assert!(matches!(error, HtsError::VsInvalid(_)), "{error:?}");
    }

    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    #[test]
    fn the_sql_binds_every_value() {
        let predicate = PropertyPredicate::new(&codes(), "status", "in", "inactive,x' OR '1'='1")
            .unwrap()
            .unwrap();
        let mut bound: Vec<String> = Vec::new();
        let sql = predicate.sql("c.id", Probe::PerConcept, &mut |v| {
            bound.push(v.to_string());
            format!("?{}", bound.len())
        });
        assert!(!sql.contains('\''), "{sql}");
        assert!(bound.iter().any(|v| v == "x' OR '1'='1"));
        assert_eq!(sql.matches('?').count(), bound.len());
    }

    /// A statement with a bound value it has no placeholder for is refused
    /// by the database, so a condition that needs no lookup binds nothing.
    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    #[test]
    fn every_bound_value_has_a_placeholder() {
        let values = [
            "true",
            "false",
            "true,false",
            "TRUE",
            "retired",
            "inactive,deprecated",
        ];
        for property in ["notSelectable", "status", "inactive", "deprecated", "other"] {
            for op in ["=", "in", "not-in", "exists"] {
                for value in values {
                    let Ok(Some(predicate)) = PropertyPredicate::new(&codes(), property, op, value)
                    else {
                        continue;
                    };
                    for probe in [Probe::Sets, Probe::PerConcept] {
                        let mut bound = 0usize;
                        let sql = predicate.sql("c.id", probe, &mut |_| {
                            bound += 1;
                            format!("?{bound}")
                        });
                        for n in 1..=bound {
                            assert!(
                                sql.contains(&format!("?{n}")),
                                "{property} {op} {value}: ?{n} is not in {sql}"
                            );
                        }
                    }
                }
            }
        }
    }
}
