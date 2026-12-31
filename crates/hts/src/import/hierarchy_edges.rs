//! The hierarchy a code system states with concept properties.
//!
//! FHIR gives a code system two ways to say that one concept is above
//! another: nesting (`concept.concept`) and the `parent` / `child` concept
//! properties (<http://hl7.org/fhir/concept-properties>). A code system may
//! use either or both, and a concept may state several parents, which
//! nesting cannot express. Every way states the same thing, a
//! `(parent, child)` edge, and the edges of a code system are the union of
//! all of them.
//!
//! This module is the one place that decides which properties are hierarchy
//! properties ([`HierarchyProperties`]) and which stored code a property
//! value names ([`CodeSpellings`]). The bundle parser uses it for every
//! import and resource write, `$closure` for the code systems a client sends
//! along, and the startup backfill for code systems stored by an earlier
//! release.

use std::collections::HashMap;

use serde_json::Value;

use crate::backends::code_case;

/// The uri of the standard `parent` property.
pub(crate) const PARENT_PROPERTY_URI: &str = "http://hl7.org/fhir/concept-properties#parent";
/// The uri of the standard `child` property.
pub(crate) const CHILD_PROPERTY_URI: &str = "http://hl7.org/fhir/concept-properties#child";

/// The standard code of the `parent` property.
pub(crate) const PARENT_PROPERTY: &str = "parent";
/// The standard code of the `child` property.
pub(crate) const CHILD_PROPERTY: &str = "child";

/// Which end of an edge a hierarchy property value names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeKind {
    /// The value is a parent of the concept that carries the property.
    Parent,
    /// The value is a child of the concept that carries the property.
    Child,
}

/// The local property codes under which one code system states its
/// hierarchy.
///
/// A property is a hierarchy property when
///
/// * its `CodeSystem.property` declaration has the uri
///   `http://hl7.org/fhir/concept-properties#parent` or `…#child`, whatever
///   its local code is (HL7 Terminology declares `subsumedBy` this way), or
/// * its code is `parent` or `child`, the codes FHIR itself defines, and
///   the code system does not declare that code as something else.
///
/// "Something else" is not the same for the two codes. `child` declared
/// with any uri but the standard one is another property that happens to
/// have this code, as `known_properties` reads every built-in property
/// (#4202). `parent` is the hierarchy unless it is declared with the uri of
/// the child property: every earlier release read a `parent` property as
/// the hierarchy whatever its declaration said, code systems in the wild
/// declare it with a uri of their own and mean the hierarchy, and that is
/// kept until one rule is decided for both codes (#4287).
///
/// Only values of type `code` state an edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HierarchyProperties {
    parent: Vec<String>,
    child: Vec<String>,
}

impl Default for HierarchyProperties {
    /// A code system that declares no properties: the standard codes.
    fn default() -> Self {
        Self::from_declarations(None)
    }
}

impl HierarchyProperties {
    /// From a CodeSystem resource.
    pub fn of(code_system: &Value) -> Self {
        Self::from_declarations(code_system.get("property"))
    }

    /// From a `CodeSystem.property` array.
    pub fn from_declarations(declared: Option<&Value>) -> Self {
        let mut parent: Vec<String> = Vec::new();
        let mut child: Vec<String> = Vec::new();
        let mut parent_code_is_child = false;
        // `child` declared as the parent property, or with a uri that is
        // not the child property's: not the standard child property.
        let mut child_code_is_other = false;
        for entry in declared.and_then(Value::as_array).into_iter().flatten() {
            let Some(code) = entry.get("code").and_then(Value::as_str) else {
                continue;
            };
            let (list, other_code, flag) = match entry.get("uri").and_then(Value::as_str) {
                Some(PARENT_PROPERTY_URI) => {
                    (&mut parent, CHILD_PROPERTY, &mut child_code_is_other)
                }
                Some(CHILD_PROPERTY_URI) => {
                    (&mut child, PARENT_PROPERTY, &mut parent_code_is_child)
                }
                Some(_) if code == CHILD_PROPERTY => {
                    child_code_is_other = true;
                    continue;
                }
                _ => continue,
            };
            if code == other_code {
                *flag = true;
            }
            if !list.iter().any(|c| c == code) {
                list.push(code.to_string());
            }
        }
        if !parent_code_is_child && !parent.iter().any(|c| c == PARENT_PROPERTY) {
            parent.insert(0, PARENT_PROPERTY.to_string());
        }
        if !child_code_is_other && !child.iter().any(|c| c == CHILD_PROPERTY) {
            child.insert(0, CHILD_PROPERTY.to_string());
        }
        // A code declared with both uris states nothing usable: it is taken
        // as the parent property, the direction every code system has.
        child.retain(|c| !parent.contains(c));
        Self { parent, child }
    }

    /// What a property with this code and value type states, if anything.
    pub fn kind(&self, code: &str, value_type: &str) -> Option<EdgeKind> {
        if value_type != "code" {
            return None;
        }
        if self.parent.iter().any(|c| c == code) {
            Some(EdgeKind::Parent)
        } else if self.child.iter().any(|c| c == code) {
            Some(EdgeKind::Child)
        } else {
            None
        }
    }

    /// [`Self::kind`] for a code system that declares no properties, without
    /// building one: the importers of whole terminologies ask this once per
    /// property.
    pub fn standard_kind(code: &str, value_type: &str) -> Option<EdgeKind> {
        match (code, value_type) {
            (PARENT_PROPERTY, "code") => Some(EdgeKind::Parent),
            (CHILD_PROPERTY, "code") => Some(EdgeKind::Child),
            _ => None,
        }
    }

    /// The codes of the properties whose value is a parent.
    pub fn parent_codes(&self) -> &[String] {
        &self.parent
    }

    /// The codes of the properties whose value is a child.
    pub fn child_codes(&self) -> &[String] {
        &self.child
    }
}

/// The codes of one code system, to find the stored spelling of a code that
/// a hierarchy property names.
///
/// A property value names the concept whose code it equals. In a code system
/// that is not case sensitive (`caseSensitive` is not `true`) a value that
/// equals no code names the one concept whose code differs from it only in
/// the case of ASCII letters; when several codes do, there is no telling
/// which is meant and the value names none of them — the rule every request
/// follows ([`code_case::stored_spelling`]). Nothing else is folded.
pub(crate) struct CodeSpellings<'a> {
    /// Folded code to the stored spellings it stands for, for the codes of a
    /// code system that is not case sensitive. Empty otherwise.
    folded: HashMap<String, Vec<&'a str>>,
    exact: std::collections::HashSet<&'a str>,
}

impl<'a> CodeSpellings<'a> {
    /// Of the `codes` of a code system with this `CodeSystem.caseSensitive`.
    pub(crate) fn new(
        codes: impl IntoIterator<Item = &'a str>,
        case_sensitive: Option<bool>,
    ) -> Self {
        let mut exact = std::collections::HashSet::new();
        let mut folded: HashMap<String, Vec<&'a str>> = HashMap::new();
        let fold = code_case::is_case_insensitive(case_sensitive);
        for code in codes {
            exact.insert(code);
            if fold {
                folded
                    .entry(code_case::fold(code).into_owned())
                    .or_default()
                    .push(code);
            }
        }
        Self { folded, exact }
    }

    /// The stored spelling of the code `value` names, when it is not `value`
    /// itself: `None` for a value that is a code as written, and for one that
    /// names no code or more than one.
    pub(crate) fn respelled(&self, value: &str) -> Option<&'a str> {
        if self.exact.contains(value) {
            return None;
        }
        let stored = self.folded.get(code_case::fold(value).as_ref())?;
        code_case::stored_spelling(value, stored.iter().copied())
    }
}

/// The ledger row that records that [`PropertyBackfill`] ran on a database.
pub(crate) const PROPERTY_HIERARCHY_MARKER: &str = "#migration:property-hierarchy-4131";

/// What the code systems of a database stored by an earlier release state
/// about their hierarchy in properties that release did not read.
///
/// Earlier releases wrote an edge for a property with the code `parent` and
/// for nothing else. A code system that states its hierarchy under another
/// code (HL7 Terminology's `subsumedBy`) or with `child` properties was
/// stored with its properties and without those edges. The properties are
/// all that is needed to write them, so a database is brought up to date
/// once, at startup, without importing anything again.
///
/// The backends supply the rows; which rows state an edge, and which one, is
/// decided here.
#[derive(Debug, Default)]
pub(crate) struct PropertyBackfill {
    /// By `code_systems.id`: the hierarchy properties and `caseSensitive` of
    /// each code system that declares properties.
    declared: HashMap<String, (HierarchyProperties, Option<bool>)>,
}

impl PropertyBackfill {
    /// Records the `CodeSystem.property` array and `caseSensitive` of one
    /// stored code system.
    pub(crate) fn declare(
        &mut self,
        system_id: String,
        declared: Option<&Value>,
        case_sensitive: Option<bool>,
    ) {
        self.declared.insert(
            system_id,
            (
                HierarchyProperties::from_declarations(declared),
                case_sensitive,
            ),
        );
    }

    /// The property codes whose stored rows have to be read: every hierarchy
    /// property of a code system except `parent`, which had its edges
    /// written all along. `child` is one of them whether or not any code
    /// system declares it.
    pub(crate) fn property_codes(&self) -> Vec<String> {
        let mut codes: Vec<String> = vec![CHILD_PROPERTY.to_string()];
        for (properties, _) in self.declared.values() {
            for code in properties.parent.iter().chain(&properties.child) {
                if code != PARENT_PROPERTY && !codes.contains(code) {
                    codes.push(code.clone());
                }
            }
        }
        codes.sort();
        codes
    }

    /// What the property `property` states in the code system `system_id`.
    pub(crate) fn kind(&self, system_id: &str, property: &str) -> Option<EdgeKind> {
        match self.declared.get(system_id) {
            Some((properties, _)) => properties.kind(property, "code"),
            None => HierarchyProperties::standard_kind(property, "code"),
        }
    }

    /// `caseSensitive` of the code system `system_id`, when it states it.
    pub(crate) fn case_sensitive(&self, system_id: &str) -> Option<bool> {
        self.declared.get(system_id).and_then(|(_, cs)| *cs)
    }
}

/// The `(parent, child)` edge that the stored property of `concept` with
/// this `kind` and `value` states, with the value in its stored spelling
/// when `spellings` knows another one. `None` for a concept that names
/// itself.
pub(crate) fn stated_edge(
    kind: EdgeKind,
    concept: &str,
    value: &str,
    spellings: Option<&CodeSpellings<'_>>,
) -> Option<(String, String)> {
    let other = spellings
        .and_then(|spellings| spellings.respelled(value))
        .unwrap_or(value);
    if other == concept {
        return None;
    }
    Some(match kind {
        EdgeKind::Parent => (other.to_owned(), concept.to_owned()),
        EdgeKind::Child => (concept.to_owned(), other.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn of(declared: Value) -> HierarchyProperties {
        HierarchyProperties::from_declarations(Some(&declared))
    }

    #[test]
    fn the_standard_codes_count_without_a_declaration() {
        let properties = HierarchyProperties::default();
        assert_eq!(properties.kind("parent", "code"), Some(EdgeKind::Parent));
        assert_eq!(properties.kind("child", "code"), Some(EdgeKind::Child));
        assert_eq!(properties.kind("subsumedBy", "code"), None);
        for (code, value_type) in [
            ("parent", "code"),
            ("child", "code"),
            ("x", "code"),
            ("parent", "string"),
        ] {
            assert_eq!(
                HierarchyProperties::standard_kind(code, value_type),
                properties.kind(code, value_type)
            );
        }
    }

    #[test]
    fn a_property_is_found_by_its_uri_whatever_its_code() {
        let properties = of(json!([
            {"code": "subsumedBy", "uri": PARENT_PROPERTY_URI, "type": "code"},
            {"code": "subsumes", "uri": CHILD_PROPERTY_URI, "type": "code"},
            {"code": "status", "uri": "http://hl7.org/fhir/concept-properties#status"}
        ]));
        assert_eq!(
            properties.kind("subsumedBy", "code"),
            Some(EdgeKind::Parent)
        );
        assert_eq!(properties.kind("subsumes", "code"), Some(EdgeKind::Child));
        assert_eq!(properties.kind("status", "code"), None);
        // The standard codes still count beside the declared ones.
        assert_eq!(properties.kind("parent", "code"), Some(EdgeKind::Parent));
        assert_eq!(properties.kind("child", "code"), Some(EdgeKind::Child));
        assert_eq!(properties.parent_codes(), ["parent", "subsumedBy"]);
        assert_eq!(properties.child_codes(), ["child", "subsumes"]);
    }

    #[test]
    fn parent_declared_with_another_uri_is_still_the_hierarchy() {
        // What every earlier release did for `parent`; see #4287.
        let properties = of(json!([
            {"code": "parent", "uri": "http://loinc.org/property/parent", "type": "code"}
        ]));
        assert_eq!(properties.kind("parent", "code"), Some(EdgeKind::Parent));
        // `child` is not declared at all: the standard code.
        assert_eq!(properties.kind("child", "code"), Some(EdgeKind::Child));
    }

    #[test]
    fn child_declared_with_another_uri_is_another_property() {
        let properties = of(json!([
            {"code": "child", "uri": "http://loinc.org/property/child", "type": "code"}
        ]));
        assert_eq!(properties.kind("child", "code"), None);
        assert_eq!(properties.kind("parent", "code"), Some(EdgeKind::Parent));
        // Declared without a uri, it is the standard property.
        let properties = of(json!([{"code": "child", "type": "code"}]));
        assert_eq!(properties.kind("child", "code"), Some(EdgeKind::Child));
        // The standard uri under another code does not bring `child` back.
        let properties = of(json!([
            {"code": "child", "uri": "http://example.org/other", "type": "code"},
            {"code": "narrower", "uri": CHILD_PROPERTY_URI, "type": "code"}
        ]));
        assert_eq!(properties.kind("child", "code"), None);
        assert_eq!(properties.kind("narrower", "code"), Some(EdgeKind::Child));
    }

    #[test]
    fn the_uri_decides_when_it_contradicts_the_code() {
        let properties = of(json!([
            {"code": "parent", "uri": CHILD_PROPERTY_URI, "type": "code"},
            {"code": "child", "uri": PARENT_PROPERTY_URI, "type": "code"}
        ]));
        assert_eq!(properties.kind("parent", "code"), Some(EdgeKind::Child));
        assert_eq!(properties.kind("child", "code"), Some(EdgeKind::Parent));
    }

    #[test]
    fn a_code_declared_both_ways_is_a_parent_property() {
        let properties = of(json!([
            {"code": "rel", "uri": CHILD_PROPERTY_URI},
            {"code": "rel", "uri": PARENT_PROPERTY_URI}
        ]));
        assert_eq!(properties.kind("rel", "code"), Some(EdgeKind::Parent));
    }

    #[test]
    fn only_code_values_state_an_edge() {
        let properties = HierarchyProperties::default();
        for value_type in ["string", "Coding", "boolean", "integer"] {
            assert_eq!(properties.kind("parent", value_type), None, "{value_type}");
        }
    }

    #[test]
    fn the_backfill_reads_every_hierarchy_property_but_parent() {
        let mut backfill = PropertyBackfill::default();
        assert_eq!(backfill.property_codes(), ["child"]);
        backfill.declare(
            "utg".into(),
            Some(&json!([{"code": "subsumedBy", "uri": PARENT_PROPERTY_URI}])),
            Some(true),
        );
        backfill.declare(
            "swapped".into(),
            Some(&json!([{"code": "parent", "uri": CHILD_PROPERTY_URI}])),
            None,
        );
        assert_eq!(backfill.property_codes(), ["child", "subsumedBy"]);
        assert_eq!(backfill.kind("utg", "subsumedBy"), Some(EdgeKind::Parent));
        assert_eq!(backfill.kind("utg", "child"), Some(EdgeKind::Child));
        // Another code system that happens to use the code states nothing.
        assert_eq!(backfill.kind("swapped", "subsumedBy"), None);
        assert_eq!(backfill.kind("undeclared", "subsumedBy"), None);
        assert_eq!(backfill.kind("undeclared", "child"), Some(EdgeKind::Child));
        assert_eq!(backfill.case_sensitive("utg"), Some(true));
        assert_eq!(backfill.case_sensitive("undeclared"), None);
    }

    #[test]
    fn a_stored_property_states_one_edge() {
        let spellings = CodeSpellings::new(["Top", "Kid"], Some(false));
        let edge = |kind, concept, value| stated_edge(kind, concept, value, Some(&spellings));
        assert_eq!(
            edge(EdgeKind::Parent, "Kid", "TOP"),
            Some(("Top".into(), "Kid".into()))
        );
        assert_eq!(
            edge(EdgeKind::Child, "Top", "Kid"),
            Some(("Top".into(), "Kid".into()))
        );
        assert_eq!(edge(EdgeKind::Parent, "Kid", "KID"), None);
        assert_eq!(
            stated_edge(EdgeKind::Parent, "Kid", "TOP", None),
            Some(("TOP".into(), "Kid".into()))
        );
    }

    #[test]
    fn a_value_names_the_code_it_equals() {
        for case_sensitive in [Some(true), Some(false), None] {
            let spellings = CodeSpellings::new(["Top", "TOP", "kid"], case_sensitive);
            assert_eq!(spellings.respelled("Top"), None);
            assert_eq!(spellings.respelled("TOP"), None);
            assert_eq!(spellings.respelled("absent"), None);
        }
    }

    #[test]
    fn another_spelling_is_found_only_when_case_does_not_matter() {
        let codes = ["Top", "Kid"];
        assert_eq!(CodeSpellings::new(codes, Some(true)).respelled("TOP"), None);
        for case_sensitive in [Some(false), None] {
            let spellings = CodeSpellings::new(codes, case_sensitive);
            assert_eq!(spellings.respelled("TOP"), Some("Top"));
            assert_eq!(spellings.respelled("kid"), Some("Kid"));
            assert_eq!(spellings.respelled("Tóp"), None);
        }
    }

    #[test]
    fn of_several_spellings_none_is_taken() {
        for codes in [["top", "Top", "tOP"], ["tOP", "top", "Top"]] {
            let spellings = CodeSpellings::new(codes, Some(false));
            assert_eq!(spellings.respelled("TOP"), None);
            assert_eq!(spellings.respelled("top"), None);
        }
    }
}
