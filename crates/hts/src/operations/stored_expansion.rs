//! Answering from the expansion a ValueSet carries (`ValueSet.expansion`).
//!
//! The rule is the one of the tx-ecosystem `stored-expansion` tests:
//!
//! * The expansion a ValueSet carries is used only when its compose cannot
//!   be: there is none, a code system it includes is not on this server, or a
//!   value set it imports cannot be found. A compose that can be expanded
//!   always wins, and the stored expansion is ignored.
//! * It is then taken as an expansion made with the parameters it records in
//!   `expansion.parameter`; one that is not recorded had its default.
//! * `count`, `offset`, `filter`, `activeOnly`, `excludeNotForUI` and
//!   `excludeNested` of the request are applied to it. Everything else has to
//!   match what it was made with: the display language, designations,
//!   properties, the code system versions and the supplements.
//! * One that is only part of an expansion (a page, or made with a filter the
//!   request does not repeat) is not the value set.
//! * When it cannot answer the request, the request is refused with
//!   [`HtsError::StoredExpansionRefused`]: an expansion made some other way is
//!   not the answer.
//!
//! The same holds for a value set that is imported
//! (`compose.include[].valueSet`) and for `$validate-code`, where only what
//! decides membership has to match.
//!
//! This module decides whether a ValueSet is answered that way
//! ([`Plan::of`]), checks the request against it and builds the `$expand`
//! response ([`expand`]) or the codes `$validate-code` looks in
//! ([`Plan::codes`]). It reads the store, and never writes to it.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use helios_persistence::tenant::TenantContext;
use serde_json::{Map, Value, json};

use crate::error::HtsError;
use crate::traits::{CodeSystemOperations, TerminologyBackend, ValueSetOperations};
use crate::tx_resources::TxValueSets;
use crate::types::{ExpansionContains, ResourceSearchQuery};

use super::params::{collect_canonical_params, collect_str_params, find_str_param};

/// A request parameter the stored expansion was not made with.
pub(crate) const MSG_PARAMETER: &str = "VALUESET_STORED_EXPANSION_PARAMETER";
/// Something the request asks for that the stored expansion does not have.
pub(crate) const MSG_MISSING: &str = "VALUESET_STORED_EXPANSION_MISSING";
/// A code system version the stored expansion was not made from.
pub(crate) const MSG_VERSION: &str = "VALUESET_STORED_EXPANSION_VERSION";
/// The stored expansion is only part of an expansion.
pub(crate) const MSG_PARTIAL: &str = "VALUESET_STORED_EXPANSION_PARTIAL";
/// A compose that mixes an import answered from a stored expansion with
/// content this module does not combine it with.
pub(crate) const MSG_IMPORT: &str = "VALUESET_STORED_EXPANSION_IMPORT";

/// The display language of an expansion that records none, in a value set
/// that states none.
const DEFAULT_LANGUAGE: &str = "en";

/// Distinct value sets one compose may import for its imports to be looked
/// at here. A compose with more is left to be expanded as before, without a
/// lookup: its stored expansion, and those of its imports, are not used.
const MAX_IMPORTS_INSPECTED: usize = 256;

/// Lookups in the store one request may spend on deciding how its value set
/// is answered: one for each distinct value set named, however often. A
/// request that needs more is refused as too costly.
const MAX_STORE_LOOKUPS: usize = 256;

/// Codes the stored expansions of the imports of one value set may hold
/// together, each import counted once. Above it the request is refused as
/// too costly. It is the default of `HTS_MAX_EXPANSION_SIZE_CEILING`.
const MAX_IMPORTED_CODES: u64 = 100_000;

const SNOMED_URL: &str = "http://snomed.info/sct";

/// The R4 form of `expansion.property`.
const R4_EXPANSION_PROPERTY_EXT: &str =
    "http://hl7.org/fhir/5.0/StructureDefinition/extension-ValueSet.expansion.property";

/// The R4 form of `expansion.contains.property`.
const R4_CONTAINS_PROPERTY_EXT: &str =
    "http://hl7.org/fhir/5.0/StructureDefinition/extension-ValueSet.expansion.contains.property";

fn refuse(message_id: &'static str, message: String) -> HtsError {
    HtsError::StoredExpansionRefused {
        message_id,
        message,
    }
}

// ── What the request asks ────────────────────────────────────────────────────

/// What a request asks of an expansion.
#[derive(Debug, Default, Clone)]
pub(crate) struct Asked {
    count: Option<u32>,
    offset: Option<u32>,
    filter: Option<String>,
    active_only: bool,
    exclude_not_for_ui: bool,
    exclude_nested: bool,
    exclude_post_coordinated: bool,
    display_language: Option<String>,
    include_designations: bool,
    designations: Vec<String>,
    properties: Vec<String>,
    supplements: Vec<String>,
    force_versions: Vec<(String, String)>,
    check_versions: Vec<(String, String)>,
    default_versions: Vec<(String, String)>,
}

fn bool_param(params: &[Value], name: &str) -> bool {
    find_str_param(params, name).is_some_and(|v| v == "true")
}

impl Asked {
    /// Read the request. `count` and `offset` are the ones the caller serves,
    /// after its own clamping.
    pub(crate) fn from_params(params: &[Value], count: Option<u32>, offset: Option<u32>) -> Self {
        Self {
            count,
            offset,
            filter: find_str_param(params, "filter").filter(|f| !f.is_empty()),
            active_only: bool_param(params, "activeOnly"),
            exclude_not_for_ui: bool_param(params, "excludeNotForUI"),
            exclude_nested: bool_param(params, "excludeNested"),
            exclude_post_coordinated: bool_param(params, "excludePostCoordinated"),
            display_language: find_str_param(params, "displayLanguage").filter(|l| !l.is_empty()),
            include_designations: bool_param(params, "includeDesignations"),
            designations: collect_str_params(params, "designation"),
            properties: collect_str_params(params, "property"),
            supplements: collect_str_params(params, "useSupplement"),
            force_versions: collect_canonical_params(params, "force-system-version"),
            check_versions: collect_canonical_params(params, "check-system-version"),
            default_versions: collect_canonical_params(params, "system-version"),
        }
    }
}

/// What of a request is checked against a stored expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Checks {
    /// `$expand`: everything.
    Expansion,
    /// `$validate-code`: only what decides membership.
    Membership,
}

// ── One stored expansion ─────────────────────────────────────────────────────

/// A ValueSet that is answered from the expansion it carries.
#[derive(Debug, Clone)]
pub(crate) struct Stored {
    /// Shared with every other reference to the same value set.
    value_set: Arc<Value>,
}

fn primitive_as_string(param: &Value) -> Option<String> {
    let obj = param.as_object()?;
    obj.iter()
        .find(|(key, _)| key.starts_with("value"))
        .and_then(|(_, value)| match value {
            Value::String(s) => Some(s.clone()),
            Value::Bool(b) => Some(b.to_string()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
}

fn has_primitive_value(param: &Value) -> bool {
    primitive_as_string(param).is_some()
}

fn param_name(param: &Value) -> &str {
    param.get("name").and_then(Value::as_str).unwrap_or("")
}

/// The first language range of a `displayLanguage` value (`de, en;q=0.5`).
fn first_language(raw: &str) -> &str {
    raw.split([',', ';']).next().unwrap_or("").trim()
}

/// Whether `asked` and `made` name the same language: equal, or one a
/// regional variant of the other (`en-US` and `en`).
fn same_language(asked: &str, made: &str) -> bool {
    let asked = asked.to_ascii_lowercase();
    let made = made.to_ascii_lowercase();
    asked == "*"
        || asked == made
        || asked.starts_with(&format!("{made}-"))
        || made.starts_with(&format!("{asked}-"))
}

fn carries_expansion(value_set: &Value) -> bool {
    value_set.get("expansion").is_some_and(Value::is_object)
}

/// Every entry of `entries` and of what is under them, in document order.
fn walk<'v>(entries: &'v [Value], visit: &mut dyn FnMut(&'v Value)) {
    for entry in entries {
        visit(entry);
        if let Some(children) = entry.get("contains").and_then(Value::as_array) {
            walk(children, visit);
        }
    }
}

/// `(system, code)` of an entry that is a code.
fn code_key(entry: &Value) -> Option<(&str, &str)> {
    Some((
        entry.get("system").and_then(Value::as_str).unwrap_or(""),
        entry.get("code").and_then(Value::as_str)?,
    ))
}

/// `entry` without what is under it.
fn without_children(entry: &Value) -> Value {
    match entry.as_object() {
        Some(fields) => Value::Object(
            fields
                .iter()
                .filter(|(name, _)| name.as_str() != "contains")
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        ),
        None => entry.clone(),
    }
}

fn count_codes(entries: &[Value]) -> u64 {
    entries
        .iter()
        .map(|entry| {
            u64::from(entry.get("code").is_some())
                + entry
                    .get("contains")
                    .and_then(Value::as_array)
                    .map_or(0, |children| count_codes(children))
        })
        .sum()
}

fn any_entry(entries: &[Value], test: &dyn Fn(&Value) -> bool) -> bool {
    entries.iter().any(|entry| {
        test(entry)
            || entry
                .get("contains")
                .and_then(Value::as_array)
                .is_some_and(|children| any_entry(children, test))
    })
}

/// Drop the entries `keep` rejects. What is under a dropped entry moves up
/// to where the entry was.
fn prune(entries: Vec<Value>, keep: &dyn Fn(&Value) -> bool) -> Vec<Value> {
    let mut out = Vec::with_capacity(entries.len());
    for mut entry in entries {
        let children = match entry.as_object_mut().and_then(|obj| obj.remove("contains")) {
            Some(Value::Array(children)) => prune(children, keep),
            _ => Vec::new(),
        };
        if keep(&entry) {
            if !children.is_empty() {
                entry["contains"] = Value::Array(children);
            }
            out.push(entry);
        } else {
            out.extend(children);
        }
    }
    out
}

/// The codes in document order, without nesting. An entry without a `code`
/// only groups the codes under it, so a flat list does not have it.
fn flatten(entries: Vec<Value>, out: &mut Vec<Value>) {
    for mut entry in entries {
        let children = entry.as_object_mut().and_then(|obj| obj.remove("contains"));
        if entry.get("code").is_some() {
            out.push(entry);
        }
        if let Some(Value::Array(children)) = children {
            flatten(children, out);
        }
    }
}

/// The entries in document order, the hierarchy between codes kept: an
/// entry without a `code` is left out, and the entries it groups take its
/// place.
fn ungroup(entries: Vec<Value>, out: &mut Vec<Value>) {
    for mut entry in entries {
        let children = entry.as_object_mut().and_then(|obj| obj.remove("contains"));
        let mut kept = Vec::new();
        if let Some(Value::Array(children)) = children {
            ungroup(children, &mut kept);
        }
        if entry.get("code").is_some() {
            if !kept.is_empty() {
                entry["contains"] = Value::Array(kept);
            }
            out.push(entry);
        } else {
            out.extend(kept);
        }
    }
}

/// The `code` of the R4 extension form of a property declaration or value.
fn inner_code(extension: &Value) -> Option<&str> {
    extension
        .get("extension")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|inner| inner.get("url").and_then(Value::as_str) == Some("code"))
        .and_then(|inner| inner.get("valueCode").and_then(Value::as_str))
}

/// The codes of the properties the entries carry, as `property` or as its
/// R4 extension.
fn used_property_codes(entries: &[Value], out: &mut HashSet<String>) {
    for entry in entries {
        let properties = entry.get("property").and_then(Value::as_array);
        for property in properties.into_iter().flatten() {
            if let Some(code) = property.get("code").and_then(Value::as_str) {
                out.insert(code.to_string());
            }
        }
        let extensions = entry.get("extension").and_then(Value::as_array);
        for extension in extensions.into_iter().flatten() {
            let is_property = extension
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(|url| url == R4_CONTAINS_PROPERTY_EXT);
            if let Some(code) = inner_code(extension).filter(|_| is_property) {
                out.insert(code.to_string());
            }
        }
        if let Some(children) = entry.get("contains").and_then(Value::as_array) {
            used_property_codes(children, out);
        }
    }
}

fn is_true(entry: &Value, field: &str) -> bool {
    entry.get(field).and_then(Value::as_bool) == Some(true)
}

/// Whether the text `filter` of a request selects `entry`: its code, display
/// or a designation contains it, whatever the case.
fn matches_filter(entry: &Value, filter_lower: &str) -> bool {
    let has = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .is_some_and(|text| text.to_lowercase().contains(filter_lower))
    };
    has(entry.get("display"))
        || has(entry.get("code"))
        || entry
            .get("designation")
            .and_then(Value::as_array)
            .is_some_and(|designations| designations.iter().any(|d| has(d.get("value"))))
}

/// Whether `recorded`, a version an expansion was made from, is the one a
/// request names with `asked`.
fn version_matches(system: &str, recorded: &str, asked: &str) -> bool {
    if recorded == asked || super::expand::expand_version_satisfies_wildcard(recorded, asked) {
        return true;
    }
    // A SNOMED CT edition (`…/sct/<module>`) names every version of it
    // (`…/sct/<module>/version/<date>`).
    system == SNOMED_URL
        && recorded
            .strip_prefix(asked.trim_end_matches('/'))
            .is_some_and(|rest| rest.starts_with("/version/"))
}

impl Stored {
    /// `value_set` as a stored expansion, when it carries one.
    fn new(value_set: &Arc<Value>) -> Option<Self> {
        carries_expansion(value_set).then(|| Self {
            value_set: Arc::clone(value_set),
        })
    }

    fn expansion(&self) -> &Value {
        &self.value_set["expansion"]
    }

    /// Whether `other` is the same value set, resolved once and shared.
    fn is(&self, other: &Stored) -> bool {
        Arc::ptr_eq(&self.value_set, &other.value_set)
    }

    fn entries(&self) -> &[Value] {
        self.expansion()
            .get("contains")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice)
    }

    fn parameters(&self) -> &[Value] {
        self.expansion()
            .get("parameter")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice)
    }

    /// `url|version` of the value set, for messages and `used-valueset`.
    pub(crate) fn label(&self) -> String {
        value_set_label(&self.value_set)
    }

    /// The values the expansion records for the parameter `name`.
    fn recorded(&self, name: &str) -> Vec<String> {
        self.parameters()
            .iter()
            .filter(|param| param_name(param) == name)
            .filter_map(primitive_as_string)
            .collect()
    }

    fn recorded_true(&self, name: &str) -> bool {
        self.recorded(name).iter().any(|v| v == "true")
    }

    /// The language the displays are in.
    fn language(&self) -> String {
        self.recorded("displayLanguage")
            .first()
            .map(|raw| first_language(raw).to_string())
            .filter(|lang| !lang.is_empty())
            .or_else(|| {
                self.value_set
                    .get("language")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| DEFAULT_LANGUAGE.to_string())
    }

    /// The versions of `system` the expansion says it was made from.
    fn recorded_versions(&self, system: &str) -> Vec<String> {
        let prefix = format!("{system}|");
        let mut versions: Vec<String> = Vec::new();
        for name in ["used-codesystem", "version"] {
            for value in self.recorded(name) {
                if let Some(version) = value.strip_prefix(&prefix) {
                    if !version.is_empty() && !versions.iter().any(|v| v == version) {
                        versions.push(version.to_string());
                    }
                }
            }
        }
        versions
    }

    /// Whether anything in the expansion comes from `system`.
    fn has_content_from(&self, system: &str) -> bool {
        let prefix = format!("{system}|");
        any_entry(self.entries(), &|entry| {
            entry.get("system").and_then(Value::as_str) == Some(system)
        }) || self
            .recorded("used-codesystem")
            .iter()
            .any(|value| value == system || value.starts_with(&prefix))
    }

    /// Whether the compose of the value set fixes the version of `system`.
    fn compose_pins(&self, system: &str) -> bool {
        self.value_set["compose"]["include"]
            .as_array()
            .is_some_and(|includes| {
                includes.iter().any(|include| {
                    include.get("system").and_then(Value::as_str) == Some(system)
                        && include
                            .get("version")
                            .and_then(Value::as_str)
                            .is_some_and(|v| !v.is_empty())
                })
            })
    }

    /// The property codes the expansion declares (`expansion.property`, or
    /// its R4 extension).
    fn declared_properties(&self) -> HashSet<String> {
        let mut out: HashSet<String> = self.recorded("property").into_iter().collect();
        if let Some(declared) = self.expansion().get("property").and_then(Value::as_array) {
            out.extend(
                declared
                    .iter()
                    .filter_map(|p| p.get("code").and_then(Value::as_str))
                    .map(str::to_string),
            );
        }
        if let Some(extensions) = self.expansion().get("extension").and_then(Value::as_array) {
            for extension in extensions {
                if extension.get("url").and_then(Value::as_str) != Some(R4_EXPANSION_PROPERTY_EXT) {
                    continue;
                }
                if let Some(code) = inner_code(extension) {
                    out.insert(code.to_string());
                }
            }
        }
        out
    }

    fn refuse_parameter(&self, name: &str, made: &str, asked: &str) -> HtsError {
        refuse(
            MSG_PARAMETER,
            format!(
                "The expansion stored in the value set '{}' was made with {name} = {made}, and \
                 the request asks for {name} = {asked}: it cannot answer the request",
                self.label()
            ),
        )
    }

    fn refuse_missing(&self, what: &str, value: &str) -> HtsError {
        refuse(
            MSG_MISSING,
            format!(
                "The expansion stored in the value set '{}' was made without the {what} \
                 '{value}': it cannot answer the request",
                self.label()
            ),
        )
    }

    /// Refuse an expansion that is only part of one.
    fn check_complete(&self) -> Result<(), HtsError> {
        let partial = |why: String| {
            refuse(
                MSG_PARTIAL,
                format!(
                    "The expansion stored in the value set '{}' is only part of an expansion \
                     ({why}): it cannot answer the request",
                    self.label()
                ),
            )
        };
        let codes = count_codes(self.entries());
        let expansion = self.expansion();
        let recorded_number = |name: &str| {
            self.recorded(name)
                .first()
                .and_then(|v| v.parse::<u64>().ok())
        };
        let offset = expansion
            .get("offset")
            .and_then(Value::as_u64)
            .or_else(|| recorded_number("offset"))
            .unwrap_or(0);
        if offset > 0 {
            return Err(partial(format!("a page at offset {offset}")));
        }
        match expansion.get("total").and_then(Value::as_u64) {
            Some(total) if total > codes => Err(partial(format!("{codes} of {total} codes"))),
            Some(_) => Ok(()),
            // No total: a page that is as long as the count it was made with
            // may have more behind it.
            None => match recorded_number("count") {
                Some(count) if codes >= count => Err(partial(format!(
                    "no total, and as many codes as the count of {count} it was made with"
                ))),
                _ => Ok(()),
            },
        }
    }

    /// Refuse a request this expansion was not made for.
    fn check(&self, asked: &Asked, checks: Checks) -> Result<(), HtsError> {
        self.check_complete()?;

        // Made with a restriction the request does not repeat: codes the
        // request wants are not in it.
        for (name, wanted) in [
            ("activeOnly", asked.active_only),
            ("excludeNotForUI", asked.exclude_not_for_ui),
            ("excludePostCoordinated", asked.exclude_post_coordinated),
        ] {
            // `$validate-code` has no `excludeNotForUI`: an abstract code is
            // in the value set either way.
            let decides_membership = name != "excludeNotForUI";
            if checks == Checks::Membership && !decides_membership {
                continue;
            }
            if self.recorded_true(name) && !wanted {
                return Err(self.refuse_parameter(name, "true", "false"));
            }
        }
        // The request cannot be given post-coordinated codes taken out: the
        // expansion does not say which of its codes are.
        if checks == Checks::Expansion
            && asked.exclude_post_coordinated
            && !self.recorded_true("excludePostCoordinated")
        {
            return Err(self.refuse_parameter("excludePostCoordinated", "false", "true"));
        }
        if let Some(made) = self.recorded("filter").first().filter(|f| !f.is_empty()) {
            let same = asked
                .filter
                .as_deref()
                .is_some_and(|f| f.eq_ignore_ascii_case(made));
            if !same {
                return Err(self.refuse_parameter(
                    "filter",
                    &format!("'{made}'"),
                    &asked
                        .filter
                        .as_deref()
                        .map_or_else(|| "none".to_string(), |f| format!("'{f}'")),
                ));
            }
        }

        self.check_versions(asked)?;

        if checks == Checks::Membership {
            return Ok(());
        }

        if let Some(raw) = asked.display_language.as_deref() {
            let wanted = first_language(raw);
            let made = self.language();
            if !wanted.is_empty() && !same_language(wanted, &made) {
                return Err(self.refuse_parameter("displayLanguage", &made, wanted));
            }
        }
        if asked.include_designations && !self.recorded_true("includeDesignations") {
            return Err(self.refuse_parameter("includeDesignations", "false", "true"));
        }
        let made_designations = self.recorded("designation");
        for designation in &asked.designations {
            if !made_designations.iter().any(|made| made == designation) {
                return Err(self.refuse_missing("designation", designation));
            }
        }
        let declared = self.declared_properties();
        for property in &asked.properties {
            // `*` asks for every property the code systems have, and the
            // expansion cannot say that it has them all.
            if property == "*" || !declared.contains(property) {
                return Err(self.refuse_missing("property", property));
            }
        }
        let used_supplements = self.recorded("used-supplement");
        for supplement in &asked.supplements {
            let (url, version) = match supplement.split_once('|') {
                Some((url, version)) => (url, Some(version)),
                None => (supplement.as_str(), None),
            };
            let used = used_supplements.iter().any(|made| {
                let (made_url, made_version) = match made.split_once('|') {
                    Some((u, v)) => (u, Some(v)),
                    None => (made.as_str(), None),
                };
                made_url == url && (version.is_none() || version == made_version)
            });
            if !used {
                return Err(self.refuse_missing("supplement", supplement));
            }
        }
        Ok(())
    }

    /// Refuse a version parameter that names another version of a code
    /// system than the one the expansion was made from.
    fn check_versions(&self, asked: &Asked) -> Result<(), HtsError> {
        let pins = asked
            .force_versions
            .iter()
            .map(|pin| (pin, false))
            .chain(asked.check_versions.iter().map(|pin| (pin, false)))
            .chain(asked.default_versions.iter().map(|pin| (pin, true)));
        for ((system, version), is_default) in pins {
            // A version for a code system the expansion has nothing from
            // does not apply, and `system-version` is only a default: it
            // does not apply where the compose fixes the version.
            if !self.has_content_from(system) || (is_default && self.compose_pins(system)) {
                continue;
            }
            let recorded = self.recorded_versions(system);
            if recorded
                .iter()
                .any(|made| version_matches(system, made, version))
            {
                continue;
            }
            let made = if recorded.is_empty() {
                "a version it does not record".to_string()
            } else {
                format!("version '{}'", recorded.join("', '"))
            };
            return Err(refuse(
                MSG_VERSION,
                format!(
                    "The expansion stored in the value set '{}' was made from {made} of the \
                     code system '{system}', and the request asks for version '{version}': it \
                     cannot answer the request",
                    self.label()
                ),
            ));
        }
        Ok(())
    }
}

/// `url|version` of a value set, as messages name it.
pub(crate) fn value_set_label(value_set: &Value) -> String {
    let url = value_set
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("(unidentified)");
    match value_set.get("version").and_then(Value::as_str) {
        Some(version) if !version.is_empty() => format!("{url}|{version}"),
        _ => url.to_string(),
    }
}

// ── Which value sets are answered from a stored expansion ────────────────────

/// How a ValueSet is answered from stored expansions.
#[derive(Debug, Clone)]
pub(crate) enum Plan {
    /// From the expansion it carries itself.
    Own(Stored),
    /// From the expansions of the value sets it imports: the codes that are
    /// in every import of one include, for all includes together.
    Imports(Vec<Vec<Stored>>),
}

/// The ValueSet the store resolves `url` (and `version`) to.
pub(crate) async fn stored_value_set<B: TerminologyBackend>(
    backend: &B,
    url: &str,
    version: Option<&str>,
) -> Result<Option<Value>, HtsError> {
    let ctx = TenantContext::system();
    let mut hits = ValueSetOperations::search(
        backend,
        &ctx,
        ResourceSearchQuery {
            url: Some(url.to_string()),
            version: version.map(str::to_string),
            count: Some(if version.is_some() { 1 } else { 20 }),
            ..Default::default()
        },
    )
    .await?;
    if hits.len() <= 1 {
        return Ok(hits.pop());
    }
    // Several versions and none asked for: the one the backend itself picks,
    // else the one without a version, else the first.
    let picked = ValueSetOperations::value_set_version_for_url(backend, &ctx, url).await?;
    let version_of = |vs: &Value| {
        vs.get("version")
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let index = picked
        .as_ref()
        .and_then(|picked| {
            hits.iter()
                .position(|vs| version_of(vs).as_ref() == Some(picked))
        })
        .or_else(|| hits.iter().position(|vs| version_of(vs).is_none()))
        .unwrap_or(0);
    Ok(Some(hits.swap_remove(index)))
}

/// What a request supplies beside the value set, for resolving references,
/// and what it has resolved so far: every distinct value set is looked up
/// once, and shared by all references to it.
pub(crate) struct Scope<'a> {
    tx_value_sets: TxValueSets<'a>,
    default_value_set_versions: Vec<(String, String)>,
    /// Value sets resolved in this request, by [`Scope::key`].
    resolved: Mutex<HashMap<String, Option<Arc<Value>>>>,
    /// Whether a stored value set exists, where only that was asked.
    exists: Mutex<HashMap<String, bool>>,
    /// Lookups in the store so far.
    store_lookups: AtomicUsize,
}

impl<'a> Scope<'a> {
    pub(crate) fn new(params: &[Value], tx_resources: &'a [Value]) -> Self {
        Self::with_pins(
            collect_canonical_params(params, "default-valueset-version"),
            tx_resources,
        )
    }

    /// A scope from the `default-valueset-version` pins and the
    /// `tx-resource`s of a request.
    pub(crate) fn with_pins(
        default_value_set_versions: Vec<(String, String)>,
        tx_resources: &'a [Value],
    ) -> Self {
        Self {
            tx_value_sets: TxValueSets::new(tx_resources),
            default_value_set_versions,
            resolved: Mutex::new(HashMap::new()),
            exists: Mutex::new(HashMap::new()),
            store_lookups: AtomicUsize::new(0),
        }
    }

    /// What names the value set `reference` of `owner` resolves to: equal
    /// for two references to the same value set. A `#id` is one of `owner`
    /// only; `owner` stays where it is for the whole request.
    fn key(&self, owner: &Value, reference: &str) -> String {
        if reference.starts_with('#') {
            return format!("{owner:p}{reference}");
        }
        let (url, version) = self.url_and_version(reference);
        format!("{url}|{}", version.unwrap_or(""))
    }

    /// The canonical URL of a reference and the version it is resolved at:
    /// its own, else the `default-valueset-version` pin of the request.
    fn url_and_version<'r>(&'r self, reference: &'r str) -> (&'r str, Option<&'r str>) {
        let (url, version) = match reference.split_once('|') {
            Some((url, version)) => (url, Some(version)),
            None => (reference, None),
        };
        let version = version.or_else(|| {
            self.default_value_set_versions
                .iter()
                .find(|(pinned, _)| pinned == url)
                .map(|(_, version)| version.as_str())
        });
        (url, version)
    }

    /// Count one lookup in the store, and refuse the one over the limit.
    fn spend_lookup(&self) -> Result<(), HtsError> {
        if self.store_lookups.fetch_add(1, Ordering::Relaxed) >= MAX_STORE_LOOKUPS {
            return Err(HtsError::ExpansionTooCostly(format!(
                "Deciding how the value set is answered needs more than {MAX_STORE_LOOKUPS} \
                 value set lookups: it imports too many different value sets"
            )));
        }
        Ok(())
    }

    fn contained<'v>(owner: &'v Value, id: &str) -> Option<&'v Value> {
        owner
            .get("contained")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|r| {
                r.get("resourceType").and_then(Value::as_str) == Some("ValueSet")
                    && r.get("id").and_then(Value::as_str) == Some(id)
            })
    }

    /// The value set a `compose.include[].valueSet[]` entry of `owner` names:
    /// a contained one, one supplied with the request, or a stored one.
    /// Resolved once, whatever the number of references to it.
    async fn import<B: TerminologyBackend>(
        &self,
        backend: &B,
        owner: &Value,
        reference: &str,
    ) -> Result<Option<Arc<Value>>, HtsError> {
        let key = self.key(owner, reference);
        if let Some(known) = self.resolved.lock().expect("resolved").get(&key) {
            return Ok(known.clone());
        }
        let found = if let Some(id) = reference.strip_prefix('#') {
            Self::contained(owner, id).cloned()
        } else {
            let (url, version) = self.url_and_version(reference);
            match self.tx_value_sets.get(url, version) {
                Some(supplied) => Some(supplied.clone()),
                None => {
                    self.spend_lookup()?;
                    stored_value_set(backend, url, version).await?
                }
            }
        };
        let found = found.map(Arc::new);
        self.resolved
            .lock()
            .expect("resolved")
            .insert(key, found.clone());
        Ok(found)
    }

    /// Whether the value set `reference` of `owner` names can be found.
    /// Nothing is loaded for a stored one.
    async fn import_exists<B: TerminologyBackend>(
        &self,
        backend: &B,
        owner: &Value,
        reference: &str,
    ) -> Result<bool, HtsError> {
        if let Some(id) = reference.strip_prefix('#') {
            return Ok(Self::contained(owner, id).is_some());
        }
        let (url, version) = self.url_and_version(reference);
        if self.tx_value_sets.get(url, version).is_some() {
            return Ok(true);
        }
        let key = self.key(owner, reference);
        if let Some(known) = self.resolved.lock().expect("resolved").get(&key) {
            return Ok(known.is_some());
        }
        if let Some(known) = self.exists.lock().expect("exists").get(&key) {
            return Ok(*known);
        }
        self.spend_lookup()?;
        let found = ValueSetOperations::count(
            backend,
            &TenantContext::system(),
            ResourceSearchQuery {
                url: Some(url.to_string()),
                version: version.map(str::to_string),
                ..Default::default()
            },
        )
        .await?
            > 0;
        self.exists.lock().expect("exists").insert(key, found);
        Ok(found)
    }

    /// Whether the compose of `value_set` can be expanded: it has includes,
    /// every code system they name is on this server and every value set
    /// they import can be found.
    ///
    /// A compose that imports more than [`MAX_IMPORTS_INSPECTED`] different
    /// value sets is not looked into: it counts as one that can be expanded.
    async fn compose_usable<B: TerminologyBackend>(
        &self,
        backend: &B,
        value_set: &Value,
    ) -> Result<bool, HtsError> {
        let includes = match value_set["compose"]["include"].as_array() {
            Some(includes) if !includes.is_empty() => includes,
            _ => return Ok(false),
        };
        let references = distinct_references(includes.iter());
        if references.len() > MAX_IMPORTS_INSPECTED {
            return Ok(true);
        }
        let ctx = TenantContext::system();
        let systems: HashSet<&str> = includes
            .iter()
            .filter_map(|include| include.get("system").and_then(Value::as_str))
            .collect();
        for system in systems {
            if !CodeSystemOperations::code_system_exists(backend, &ctx, system).await? {
                return Ok(false);
            }
        }
        for reference in references {
            if !self.import_exists(backend, value_set, reference).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// `value_set` as answered from the expansion it carries, when it carries
    /// one and its compose cannot be used.
    async fn own<B: TerminologyBackend>(
        &self,
        backend: &B,
        value_set: &Arc<Value>,
    ) -> Result<Option<Stored>, HtsError> {
        if !carries_expansion(value_set) || self.compose_usable(backend, value_set).await? {
            return Ok(None);
        }
        Ok(Stored::new(value_set))
    }
}

/// The different `valueSet` references of `clauses`, in the order they are
/// first named.
fn distinct_references<'v>(clauses: impl Iterator<Item = &'v Value>) -> Vec<&'v str> {
    let mut seen = HashSet::new();
    clauses
        .flat_map(import_references)
        .filter(|reference| seen.insert(*reference))
        .collect()
}

fn import_references(include: &Value) -> impl Iterator<Item = &str> {
    include
        .get("valueSet")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

fn has_items(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
}

impl Plan {
    /// How `value_set` is answered from stored expansions; `None` when it is
    /// not, and its compose is expanded as usual.
    pub(crate) async fn of<B: TerminologyBackend>(
        backend: &B,
        value_set: &Value,
        scope: &Scope<'_>,
    ) -> Result<Option<Self>, HtsError> {
        if carries_expansion(value_set) && !scope.compose_usable(backend, value_set).await? {
            // The one copy of the value set this request makes.
            let own = Arc::new(value_set.clone());
            return Ok(Stored::new(&own).map(Plan::Own));
        }
        // The compose can be used. It may import value sets that are
        // themselves answered from the expansion they carry.
        let compose = &value_set["compose"];
        let includes = compose["include"].as_array().map_or(&[][..], Vec::as_slice);
        let excludes = compose["exclude"].as_array().map_or(&[][..], Vec::as_slice);
        let references = distinct_references(includes.iter().chain(excludes)).len();
        if references == 0 || references > MAX_IMPORTS_INSPECTED {
            return Ok(None);
        }
        // Each include as the set of stored expansions it imports. A value
        // set named twice is one import, and an include that repeats another
        // adds nothing.
        let mut groups: Vec<Vec<Stored>> = Vec::new();
        let mut from_stored = false;
        let mut other_content = false;
        for include in includes {
            let mut group: Vec<Stored> = Vec::new();
            let mut all_stored = true;
            for reference in distinct_references(std::iter::once(include)) {
                let stored = match scope.import(backend, value_set, reference).await? {
                    Some(imported) => scope.own(backend, &imported).await?,
                    None => None,
                };
                match stored {
                    Some(stored) => {
                        if !group.iter().any(|other| other.is(&stored)) {
                            group.push(stored);
                        }
                    }
                    None => all_stored = false,
                }
            }
            from_stored |= !group.is_empty();
            let import_only = include.get("system").is_none()
                && !has_items(include.get("concept"))
                && !has_items(include.get("filter"));
            if !all_stored || !import_only || group.is_empty() {
                other_content = true;
            }
            let repeats = groups.iter().any(|other| {
                other.len() == group.len() && group.iter().all(|s| other.iter().any(|o| o.is(s)))
            });
            if !repeats {
                groups.push(group);
            }
        }
        if !from_stored {
            return Ok(None);
        }
        if other_content || has_items(compose.get("exclude")) {
            return Err(refuse(
                MSG_IMPORT,
                format!(
                    "The value set '{}' imports a value set that can only be answered from the \
                     expansion stored in it, together with other content (a code system, a value \
                     set that is expanded, or an exclude): that combination is not supported",
                    value_set_label(value_set)
                ),
            ));
        }
        let plan = Plan::Imports(groups);
        let held: u64 = plan
            .sources()
            .into_iter()
            .map(|s| count_codes(s.entries()))
            .sum();
        if held > MAX_IMPORTED_CODES {
            return Err(HtsError::ExpansionTooCostly(format!(
                "The value sets that '{}' imports hold {held} codes in their stored expansions, \
                 which exceeds the limit of {MAX_IMPORTED_CODES} for imports answered from \
                 stored expansions",
                value_set_label(value_set)
            )));
        }
        Ok(Some(plan))
    }

    /// The stored expansions of the plan, each once.
    fn sources(&self) -> Vec<&Stored> {
        match self {
            Plan::Own(stored) => vec![stored],
            Plan::Imports(groups) => {
                let mut out: Vec<&Stored> = Vec::new();
                for stored in groups.iter().flatten() {
                    if !out.iter().any(|other| other.is(stored)) {
                        out.push(stored);
                    }
                }
                out
            }
        }
    }

    fn check(&self, asked: &Asked, checks: Checks) -> Result<(), HtsError> {
        self.sources()
            .into_iter()
            .try_for_each(|s| s.check(asked, checks))
    }

    /// Refuse a `$validate-code` request the stored expansions cannot answer.
    pub(crate) fn check_validation(&self, params: &[Value]) -> Result<(), HtsError> {
        self.check(&Asked::from_params(params, None, None), Checks::Membership)
    }

    /// The entries of the plan, before anything of the request is applied:
    /// the hierarchy of an own expansion, a flat list for imports.
    fn entries(&self) -> Vec<Value> {
        match self {
            Plan::Own(stored) => stored.entries().to_vec(),
            Plan::Imports(groups) => {
                // Nothing is copied but the entries that are in the answer.
                let mut seen: HashSet<(&str, &str)> = HashSet::new();
                let mut out = Vec::new();
                for group in groups {
                    let Some((first, others)) = group.split_first() else {
                        continue;
                    };
                    let others: Vec<HashSet<(&str, &str)>> = others
                        .iter()
                        .map(|stored| {
                            let mut keys = HashSet::new();
                            walk(stored.entries(), &mut |entry| {
                                keys.extend(code_key(entry));
                            });
                            keys
                        })
                        .collect();
                    walk(first.entries(), &mut |entry| {
                        let Some(key) = code_key(entry) else {
                            return;
                        };
                        if others.iter().all(|other| other.contains(&key)) && seen.insert(key) {
                            out.push(without_children(entry));
                        }
                    });
                }
                out
            }
        }
    }

    /// The codes of the value set, for `$validate-code`: every code of the
    /// stored expansions, inactive and abstract ones included.
    pub(crate) fn codes(&self) -> Vec<ExpansionContains> {
        let mut flat = Vec::new();
        flatten(self.entries(), &mut flat);
        flat.iter()
            .filter_map(|entry| {
                let text =
                    |field: &str| entry.get(field).and_then(Value::as_str).map(str::to_string);
                Some(ExpansionContains {
                    system: text("system")?,
                    version: text("version"),
                    code: text("code")?,
                    display: text("display"),
                    is_abstract: entry.get("abstract").and_then(Value::as_bool),
                    inactive: entry.get("inactive").and_then(Value::as_bool),
                    designations: vec![],
                    properties: vec![],
                    extensions: vec![],
                    contains: vec![],
                })
            })
            .collect()
    }

    /// `expansion.parameter` of the answer: what of the request was applied,
    /// and what the stored expansions record about how they were made.
    fn parameters(&self, params: &[Value]) -> Vec<Value> {
        /// Request parameters that are echoed when they are applied.
        const ECHOED: &[&str] = &[
            "activeOnly",
            "count",
            "designation",
            "displayLanguage",
            "excludeNested",
            "excludeNotForUI",
            "excludePostCoordinated",
            "filter",
            "includeDesignations",
            "offset",
        ];
        let mut out: Vec<Value> = params
            .iter()
            .filter(|param| ECHOED.contains(&param_name(param)) && has_primitive_value(param))
            .cloned()
            .collect();
        let echoed: HashSet<String> = out.iter().map(|p| param_name(p).to_string()).collect();
        match self {
            Plan::Own(stored) => {
                for param in stored.parameters() {
                    let name = param_name(param);
                    // Paging is the request's own, and what the request
                    // states replaces what was recorded.
                    if matches!(name, "count" | "offset")
                        || echoed.contains(name)
                        || !has_primitive_value(param)
                    {
                        continue;
                    }
                    out.push(param.clone());
                }
            }
            Plan::Imports(_) => {
                for stored in self.sources() {
                    for param in stored.parameters() {
                        let name = param_name(param);
                        if (name.starts_with("used-") || name.starts_with("warning-"))
                            && has_primitive_value(param)
                        {
                            out.push(param.clone());
                        }
                    }
                    out.push(json!({"name": "used-valueset", "valueUri": stored.label()}));
                }
            }
        }
        out.sort_by(|a, b| param_name(a).cmp(param_name(b)));
        out.dedup();
        out
    }

    /// The `$expand` answer for `value_set`.
    fn expand(
        &self,
        value_set: &Value,
        params: &[Value],
        asked: &Asked,
        expansion_limit: u32,
    ) -> Result<Value, HtsError> {
        self.check(asked, Checks::Expansion)?;

        let mut entries = self.entries();
        if asked.active_only {
            entries = prune(entries, &|entry| !is_true(entry, "inactive"));
        }
        if asked.exclude_not_for_ui {
            entries = prune(entries, &|entry| !is_true(entry, "abstract"));
        }
        if let Some(filter) = asked.filter.as_deref() {
            let filter = filter.to_lowercase();
            entries = prune(entries, &|entry| matches_filter(entry, &filter));
        }
        let total = count_codes(&entries);
        let paged = asked.count.is_some() || asked.offset.is_some();
        // Only `count` bounds what is returned (it is clamped to the limit
        // by the caller); an `offset` alone leaves the rest of the list.
        let returned = total.saturating_sub(u64::from(asked.offset.unwrap_or(0)));
        if asked.count.is_none() && returned > u64::from(expansion_limit) {
            return Err(HtsError::expansion_too_costly(
                "ValueSet expansion",
                total,
                expansion_limit,
            ));
        }
        // A page is a run of codes, so it has no hierarchy.
        if paged || asked.exclude_nested {
            let mut flat = Vec::new();
            flatten(entries, &mut flat);
            entries = flat;
        } else {
            // The hierarchy is that of the codes: an entry with no code only
            // groups the codes under it, and is not in the answer
            // (`stored-expansion/stored-expansion-group-expand`).
            let mut ungrouped = Vec::new();
            ungroup(entries, &mut ungrouped);
            entries = ungrouped;
        }
        if paged {
            let offset = asked.offset.unwrap_or(0) as usize;
            let count = asked.count.map_or(usize::MAX, |c| c as usize);
            entries = entries.into_iter().skip(offset).take(count).collect();
        }

        let mut expansion = Map::new();
        expansion.insert(
            "identifier".into(),
            json!(format!("urn:uuid:{}", uuid::Uuid::new_v4())),
        );
        expansion.insert(
            "timestamp".into(),
            json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        );
        expansion.insert("total".into(), json!(total));
        if let Some(offset) = asked.offset {
            expansion.insert("offset".into(), json!(offset));
        }
        expansion.insert("parameter".into(), Value::Array(self.parameters(params)));
        // Only the properties a code of the answer has are declared.
        if let Plan::Own(stored) = self {
            let mut used = HashSet::new();
            used_property_codes(&entries, &mut used);
            let declared = stored.expansion().get("property").and_then(Value::as_array);
            let kept: Vec<Value> = declared
                .into_iter()
                .flatten()
                .filter(|declaration| {
                    declaration
                        .get("code")
                        .and_then(Value::as_str)
                        .is_some_and(|code| used.contains(code))
                })
                .cloned()
                .collect();
            if !kept.is_empty() {
                expansion.insert("property".into(), Value::Array(kept));
            }
            let extensions = stored
                .expansion()
                .get("extension")
                .and_then(Value::as_array);
            let kept: Vec<Value> = extensions
                .into_iter()
                .flatten()
                .filter(|extension| {
                    extension.get("url").and_then(Value::as_str) != Some(R4_EXPANSION_PROPERTY_EXT)
                        || inner_code(extension).is_some_and(|code| used.contains(code))
                })
                .cloned()
                .collect();
            if !kept.is_empty() {
                expansion.insert("extension".into(), Value::Array(kept));
            }
        }
        expansion.insert("contains".into(), Value::Array(entries));

        let mut response = Map::new();
        response.insert("resourceType".into(), json!("ValueSet"));
        for field in [
            "id",
            "language",
            "url",
            "version",
            "name",
            "title",
            "status",
            "experimental",
            "date",
            "publisher",
        ] {
            if let Some(value) = value_set.get(field) {
                response.insert(field.into(), value.clone());
            }
        }
        response.insert("expansion".into(), Value::Object(expansion));
        Ok(Value::Object(response))
    }
}

// ── $validate-code ───────────────────────────────────────────────────────────

/// The value set a `$validate-code` request names by `url`, with its plan,
/// when it is answered from stored expansions; `None` when it is validated
/// against its compose.
///
/// The value set is the instance, else the stored one, else one supplied as
/// a `tx-resource`: the order `$validate-code` resolves a `url` in.
pub(crate) async fn for_validation<B: TerminologyBackend>(
    backend: &B,
    params: &[Value],
    url: &str,
    instance: Option<&Value>,
) -> Result<Option<(Value, Plan)>, HtsError> {
    let (url, pipe_version) = match url.split_once('|') {
        Some((url, version)) => (url, Some(version.to_string())),
        None => (url, None),
    };
    let version = pipe_version
        .or_else(|| find_str_param(params, "valueSetVersion"))
        .or_else(|| {
            collect_canonical_params(params, "default-valueset-version")
                .into_iter()
                .find(|(pinned, _)| pinned == url)
                .map(|(_, version)| version)
        });
    let tx_resources = super::params::collect_resource_params(params, "tx-resource");
    let scope = Scope::new(params, &tx_resources);
    let value_set = match instance {
        Some(resource) => Some(resource.clone()),
        None => match stored_value_set(backend, url, version.as_deref()).await? {
            Some(found) => Some(found),
            None => scope.tx_value_sets.get(url, version.as_deref()).cloned(),
        },
    };
    let Some(value_set) = value_set else {
        return Ok(None);
    };
    if !may_involve_stored_expansions(&value_set) {
        return Ok(None);
    }
    let plan = Plan::of(backend, &value_set, &scope).await?;
    Ok(plan.map(|plan| (value_set, plan)))
}

/// Whether `value_set` carries an expansion or imports value sets: only then
/// can stored expansions answer for it.
fn may_involve_stored_expansions(value_set: &Value) -> bool {
    value_set.get("expansion").is_some()
        || ["include", "exclude"].iter().any(|clause| {
            value_set["compose"][*clause]
                .as_array()
                .is_some_and(|clauses| clauses.iter().any(|c| has_items(c.get("valueSet"))))
        })
}

/// A code system the request supplies as a `tx-resource`, for a code of a
/// stored expansion whose code system this server does not have.
///
/// It is read for this one request, to know that the code system exists and
/// what it calls a code; nothing of it is kept. A supplement is not a code
/// system of its own.
pub(crate) fn supplied_code_system<'a>(
    tx_resources: &'a [Value],
    system: &str,
    version: Option<&str>,
) -> Option<&'a Value> {
    let mut candidates = tx_resources.iter().filter(|resource| {
        resource.get("resourceType").and_then(Value::as_str) == Some("CodeSystem")
            && resource.get("content").and_then(Value::as_str) != Some("supplement")
            && resource.get("url").and_then(Value::as_str) == Some(system)
    });
    fn version_of(resource: &Value) -> Option<&str> {
        resource.get("version").and_then(Value::as_str)
    }
    match version {
        Some(version) => candidates.find(|resource| version_of(resource) == Some(version)),
        // Without a version, the highest one the request supplies, and the
        // first on a tie, as for a supplied ValueSet
        // (`tx_resources::tx_value_set_in_params`).
        None => candidates.reduce(|best, resource| {
            let higher =
                version_of(resource).is_some_and(|v| v > version_of(best).unwrap_or_default());
            if higher { resource } else { best }
        }),
    }
}

/// The display `code_system` gives `code`, wherever in its hierarchy.
pub(crate) fn supplied_display(code_system: &Value, code: &str) -> Option<String> {
    let mut pending: Vec<&Value> = code_system
        .get("concept")
        .and_then(Value::as_array)
        .map(|concepts| concepts.iter().collect())
        .unwrap_or_default();
    while let Some(concept) = pending.pop() {
        if concept.get("code").and_then(Value::as_str) == Some(code) {
            return concept
                .get("display")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
        if let Some(children) = concept.get("concept").and_then(Value::as_array) {
            pending.extend(children);
        }
    }
    None
}

// ── $expand ──────────────────────────────────────────────────────────────────

/// What `$expand` hands over to see whether stored expansions answer it.
pub(crate) struct ExpandInput<'a> {
    /// The request parameters, with `count` as it is served.
    pub(crate) params: &'a [Value],
    /// The value set of the request when it came with it: the `valueSet`
    /// parameter, a matching `tx-resource`, or the instance.
    pub(crate) value_set: Option<&'a Value>,
    /// The canonical URL to resolve otherwise, and the version asked for.
    pub(crate) url: Option<&'a str>,
    pub(crate) version: Option<&'a str>,
    pub(crate) tx_resources: &'a [Value],
    pub(crate) count: Option<u32>,
    pub(crate) offset: Option<u32>,
    pub(crate) expansion_limit: u32,
    /// Most bytes the answer may take, as compact JSON.
    pub(crate) max_bytes: usize,
}

/// The `$expand` response when the value set is answered from stored
/// expansions, `None` when its compose is to be expanded.
pub(crate) async fn expand<B: TerminologyBackend>(
    backend: &B,
    input: ExpandInput<'_>,
) -> Result<Option<Bytes>, HtsError> {
    let resolved;
    let value_set = match (input.value_set, input.url) {
        (Some(value_set), _) => value_set,
        // An implicit value set (`…?fhir_vs…`) is never a stored resource.
        (None, Some(url)) if !url.contains("fhir_vs") => {
            match stored_value_set(backend, url, input.version).await? {
                Some(found) => {
                    resolved = found;
                    &resolved
                }
                None => return Ok(None),
            }
        }
        _ => return Ok(None),
    };
    if !may_involve_stored_expansions(value_set) {
        return Ok(None);
    }
    let scope = Scope::new(input.params, input.tx_resources);
    let Some(plan) = Plan::of(backend, value_set, &scope).await? else {
        return Ok(None);
    };
    let asked = Asked::from_params(input.params, input.count, input.offset);
    #[allow(unused_mut)]
    let mut response = plan.expand(value_set, input.params, &asked, input.expansion_limit)?;
    // R4 has no `expansion.property`; see the same step in `expand.rs`.
    if (cfg!(feature = "R4") || cfg!(feature = "R4B"))
        && !cfg!(feature = "R5")
        && !cfg!(feature = "R6")
    {
        super::expand::downconvert_property_to_r4_extension(&mut response);
    }
    super::expand::expansion_bytes(&response, input.max_bytes).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CS: &str = "http://example.org/cs";

    fn value_set(expansion: Value) -> Value {
        json!({
            "resourceType": "ValueSet",
            "url": "http://example.org/vs",
            "version": "1.0.0",
            "status": "active",
            "expansion": expansion,
        })
    }

    fn expansion(parameters: Value) -> Value {
        json!({
            "total": 4,
            "parameter": parameters,
            "contains": [
                {"system": CS, "version": "1.0.0", "code": "a", "display": "Alpha"},
                {"system": CS, "version": "1.0.0", "code": "b", "display": "Beta", "inactive": true},
                {"system": CS, "version": "1.0.0", "code": "c", "display": "Gamma", "abstract": true,
                 "contains": [
                    {"system": CS, "version": "1.0.0", "code": "c1", "display": "Gamma one"}
                 ]},
            ],
        })
    }

    fn used() -> Value {
        json!([{"name": "used-codesystem", "valueUri": format!("{CS}|1.0.0")}])
    }

    fn own(vs: &Value) -> Plan {
        Plan::Own(Stored::new(&Arc::new(vs.clone())).expect("carries an expansion"))
    }

    fn run(vs: &Value, params: Value) -> Result<Value, HtsError> {
        let params = params.as_array().cloned().unwrap_or_default();
        let number = |name: &str| find_str_param(&params, name).and_then(|v| v.parse::<u32>().ok());
        let asked = Asked::from_params(&params, number("count"), number("offset"));
        own(vs).expand(vs, &params, &asked, 1000)
    }

    fn codes(entries: &Value) -> Vec<String> {
        fn walk(entries: &Value, depth: usize, out: &mut Vec<String>) {
            for entry in entries.as_array().into_iter().flatten() {
                out.push(format!(
                    "{}{}",
                    ">".repeat(depth),
                    entry["code"].as_str().unwrap_or("?")
                ));
                walk(&entry["contains"], depth + 1, out);
            }
        }
        let mut out = Vec::new();
        walk(entries, 0, &mut out);
        out
    }

    fn message_id(result: Result<Value, HtsError>) -> &'static str {
        match result {
            Err(HtsError::StoredExpansionRefused { message_id, .. }) => message_id,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn nothing_asked_returns_the_stored_expansion_with_its_hierarchy() {
        let vs = value_set(expansion(used()));
        let out = run(&vs, json!([])).unwrap();
        assert_eq!(codes(&out["expansion"]["contains"]), ["a", "b", "c", ">c1"]);
        assert_eq!(out["expansion"]["total"], 4);
        assert_eq!(out["expansion"]["parameter"], used());
        assert_eq!(out["url"], "http://example.org/vs");
        assert!(out.get("compose").is_none());
    }

    #[test]
    fn an_entry_without_a_code_is_left_out_and_its_codes_take_its_place() {
        let vs = value_set(json!({
            "total": 3,
            "parameter": used(),
            "contains": [
                {"display": "Group", "contains": [
                    {"system": CS, "version": "1.0.0", "code": "a", "display": "Alpha"},
                    {"system": CS, "version": "1.0.0", "code": "b", "display": "Beta",
                     "contains": [
                        {"display": "Inner group", "contains": [
                            {"system": CS, "version": "1.0.0", "code": "b1", "display": "Beta one"}
                        ]}
                     ]}
                ]},
            ],
        }));
        let out = run(&vs, json!([])).unwrap();
        assert_eq!(codes(&out["expansion"]["contains"]), ["a", "b", ">b1"]);
        assert_eq!(out["expansion"]["total"], 3);
    }

    #[test]
    fn paging_counts_every_code_and_returns_a_flat_page() {
        let vs = value_set(expansion(used()));
        let out = run(
            &vs,
            json!([{"name": "offset", "valueInteger": 1}, {"name": "count", "valueInteger": 2}]),
        )
        .unwrap();
        assert_eq!(codes(&out["expansion"]["contains"]), ["b", "c"]);
        assert_eq!(out["expansion"]["total"], 4);
        assert_eq!(out["expansion"]["offset"], 1);
        let names: Vec<&str> = out["expansion"]["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .map(param_name)
            .collect();
        assert_eq!(names, ["count", "offset", "used-codesystem"]);

        let none = run(&vs, json!([{"name": "count", "valueInteger": 0}])).unwrap();
        assert_eq!(none["expansion"]["contains"], json!([]));
        assert_eq!(none["expansion"]["total"], 4);
    }

    #[test]
    fn filters_of_the_request_are_applied() {
        let vs = value_set(expansion(used()));
        let active = run(&vs, json!([{"name": "activeOnly", "valueBoolean": true}])).unwrap();
        assert_eq!(codes(&active["expansion"]["contains"]), ["a", "c", ">c1"]);
        assert_eq!(active["expansion"]["total"], 3);

        // The code under an abstract one moves up to where it was.
        let ui = run(
            &vs,
            json!([{"name": "excludeNotForUI", "valueBoolean": true}]),
        )
        .unwrap();
        assert_eq!(codes(&ui["expansion"]["contains"]), ["a", "b", "c1"]);

        let text = run(&vs, json!([{"name": "filter", "valueString": "GAMMA"}])).unwrap();
        assert_eq!(codes(&text["expansion"]["contains"]), ["c", ">c1"]);
        assert_eq!(text["expansion"]["total"], 2);

        let flat = run(
            &vs,
            json!([{"name": "excludeNested", "valueBoolean": true}]),
        )
        .unwrap();
        assert_eq!(codes(&flat["expansion"]["contains"]), ["a", "b", "c", "c1"]);
    }

    #[test]
    fn a_restriction_it_was_made_with_must_be_asked_for() {
        let mut params = used().as_array().unwrap().clone();
        params.push(json!({"name": "activeOnly", "valueBoolean": true}));
        let vs = value_set(expansion(Value::Array(params)));
        assert_eq!(message_id(run(&vs, json!([]))), MSG_PARAMETER);
        let out = run(&vs, json!([{"name": "activeOnly", "valueBoolean": true}])).unwrap();
        // Recorded once, not twice.
        let recorded = out["expansion"]["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| param_name(p) == "activeOnly")
            .count();
        assert_eq!(recorded, 1);
    }

    #[test]
    fn the_display_language_must_be_the_one_it_was_made_in() {
        let vs = value_set(expansion(used()));
        let lang = |l: &str| json!([{"name": "displayLanguage", "valueCode": l}]);
        assert!(run(&vs, lang("en")).is_ok());
        assert!(run(&vs, lang("en-US")).is_ok());
        assert_eq!(message_id(run(&vs, lang("de"))), MSG_PARAMETER);

        let mut german = vs.clone();
        german["language"] = json!("de");
        assert!(run(&german, lang("de")).is_ok());
        assert_eq!(message_id(run(&german, lang("en"))), MSG_PARAMETER);

        let mut params = used().as_array().unwrap().clone();
        params.push(json!({"name": "displayLanguage", "valueCode": "fr"}));
        let french = value_set(expansion(Value::Array(params)));
        assert!(run(&french, lang("fr")).is_ok());
        assert_eq!(message_id(run(&french, lang("en"))), MSG_PARAMETER);
    }

    #[test]
    fn what_it_does_not_have_is_refused() {
        let vs = value_set(expansion(used()));
        for params in [
            json!([{"name": "property", "valueString": "inactive"}]),
            json!([{"name": "property", "valueString": "*"}]),
            json!([{"name": "designation", "valueString": "urn:ietf:bcp:47|de"}]),
            json!([{"name": "useSupplement", "valueCanonical": "http://example.org/supp"}]),
        ] {
            assert_eq!(message_id(run(&vs, params)), MSG_MISSING);
        }
        assert_eq!(
            message_id(run(
                &vs,
                json!([{"name": "includeDesignations", "valueBoolean": true}])
            )),
            MSG_PARAMETER
        );

        let mut with = expansion(json!([
            {"name": "used-codesystem", "valueUri": format!("{CS}|1.0.0")},
            {"name": "used-supplement", "valueUri": "http://example.org/supp|2.0"},
        ]));
        with["property"] = json!([{"code": "inactive"}]);
        let vs = value_set(with);
        let out = run(
            &vs,
            json!([
                {"name": "property", "valueString": "inactive"},
                {"name": "useSupplement", "valueCanonical": "http://example.org/supp"},
            ]),
        )
        .unwrap();
        // No code has the property, so it is not declared in the answer.
        assert!(out["expansion"].get("property").is_none());
        assert_eq!(
            message_id(run(
                &vs,
                json!([{"name": "useSupplement", "valueCanonical": "http://example.org/supp|1.0"}])
            )),
            MSG_MISSING
        );
    }

    #[test]
    fn version_parameters_must_name_the_version_it_was_made_from() {
        let vs = value_set(expansion(used()));
        let pin = |name: &str, version: &str| json!([{"name": name, "valueCanonical": format!("{CS}|{version}")}]);
        for name in [
            "force-system-version",
            "check-system-version",
            "system-version",
        ] {
            assert!(run(&vs, pin(name, "1.0.0")).is_ok(), "{name}");
            assert_eq!(
                message_id(run(&vs, pin(name, "2.0.0"))),
                MSG_VERSION,
                "{name}"
            );
        }
        // A code system it has nothing from does not apply.
        let other = json!([{"name": "force-system-version",
            "valueCanonical": "http://example.org/other|9"}]);
        assert!(run(&vs, other).is_ok());

        // No version recorded: any version asked for is another one.
        let mut unrecorded = expansion(json!([]));
        for entry in unrecorded["contains"].as_array_mut().unwrap() {
            entry.as_object_mut().unwrap().remove("version");
        }
        let unrecorded = value_set(unrecorded);
        assert_eq!(
            message_id(run(&unrecorded, pin("force-system-version", "1.0.0"))),
            MSG_VERSION
        );

        // `system-version` is a default: not where the compose fixes one.
        let mut pinned = vs.clone();
        pinned["compose"] = json!({"include": [{"system": CS, "version": "1.0.0"}]});
        assert!(run(&pinned, pin("system-version", "2.0.0")).is_ok());
        assert_eq!(
            message_id(run(&pinned, pin("force-system-version", "2.0.0"))),
            MSG_VERSION
        );
    }

    #[test]
    fn a_snomed_edition_names_every_version_of_it() {
        let edition = "http://snomed.info/sct/32506021000036107";
        assert!(version_matches(
            SNOMED_URL,
            &format!("{edition}/version/20261130"),
            edition
        ));
        assert!(!version_matches(
            SNOMED_URL,
            &format!("{edition}/version/20261130"),
            "http://snomed.info/sct/900000000000207008"
        ));
        assert!(!version_matches(CS, "1.0.0/version/2", "1.0.0"));
    }

    #[test]
    fn part_of_an_expansion_is_refused() {
        let mut more = expansion(used());
        more["total"] = json!(10);
        assert_eq!(message_id(run(&value_set(more), json!([]))), MSG_PARTIAL);

        let mut page = expansion(used());
        page["offset"] = json!(2);
        assert_eq!(message_id(run(&value_set(page), json!([]))), MSG_PARTIAL);

        let mut counted = expansion(json!([{"name": "count", "valueInteger": 4}]));
        counted.as_object_mut().unwrap().remove("total");
        assert_eq!(message_id(run(&value_set(counted), json!([]))), MSG_PARTIAL);

        // Fewer codes than the count it was made with: that was all of it.
        let mut whole = expansion(json!([{"name": "count", "valueInteger": 50}]));
        whole.as_object_mut().unwrap().remove("total");
        assert!(run(&value_set(whole), json!([])).is_ok());

        let made_with_filter = value_set(expansion(json!([
            {"name": "filter", "valueString": "gamma"}
        ])));
        assert_eq!(message_id(run(&made_with_filter, json!([]))), MSG_PARAMETER);
        assert_eq!(
            message_id(run(
                &made_with_filter,
                json!([{"name": "filter", "valueString": "alpha"}])
            )),
            MSG_PARAMETER
        );
        assert!(
            run(
                &made_with_filter,
                json!([{"name": "filter", "valueString": "gamma"}])
            )
            .is_ok()
        );
    }

    #[test]
    fn an_unpaged_answer_over_the_limit_is_too_costly() {
        let vs = value_set(expansion(used()));
        let asked = Asked::from_params(&[], None, None);
        let err = own(&vs).expand(&vs, &[], &asked, 3).unwrap_err();
        assert!(matches!(err, HtsError::ExpansionTooCostly(_)), "{err:?}");
        let paged = Asked::from_params(&[], Some(2), None);
        assert!(own(&vs).expand(&vs, &[], &paged, 3).is_ok());
    }

    /// `offset` alone does not bound what is returned, so the limit holds.
    #[test]
    fn an_offset_without_a_count_does_not_switch_the_limit_off() {
        let vs = value_set(expansion(used()));
        let from = |offset| Asked::from_params(&[], None, Some(offset));
        let err = own(&vs).expand(&vs, &[], &from(0), 3).unwrap_err();
        assert!(matches!(err, HtsError::ExpansionTooCostly(_)), "{err:?}");
        // Four codes: from the second on there are three, which is the limit.
        let out = own(&vs).expand(&vs, &[], &from(1), 3).unwrap();
        assert_eq!(out["expansion"]["contains"].as_array().unwrap().len(), 3);
        // A count is clamped to the limit by the handler and bounds the page.
        let both = Asked::from_params(&[], Some(3), Some(0));
        assert!(own(&vs).expand(&vs, &[], &both, 3).is_ok());
    }

    /// `total` and a page count the same thing: codes. An entry without a
    /// code only groups the codes under it.
    #[test]
    fn a_page_and_the_total_both_count_codes() {
        let vs = value_set(json!({
            "parameter": used(),
            "contains": [
                {"display": "Group", "contains": [
                    {"system": CS, "code": "a", "display": "Alpha"},
                    {"system": CS, "code": "b", "display": "Beta"},
                ]},
                {"system": CS, "code": "c", "display": "Gamma"},
            ],
        }));
        let page = |count, offset| {
            let asked = Asked::from_params(&[], Some(count), Some(offset));
            let out = own(&vs).expand(&vs, &[], &asked, 1000).unwrap();
            let codes: Vec<String> = out["expansion"]["contains"]
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["code"].as_str().expect("a page holds codes").to_string())
                .collect();
            (out["expansion"]["total"].as_u64().unwrap(), codes)
        };
        assert_eq!(page(2, 0), (3, vec!["a".to_string(), "b".to_string()]));
        assert_eq!(page(2, 2), (3, vec!["c".to_string()]));
        // The pages together are the total.
        assert_eq!(page(10, 0).1.len(), 3);
    }

    const STORED: &str = "http://example.org/stored";

    /// A backend that holds one value set, [`STORED`], which carries an
    /// expansion and has no compose.
    async fn backend() -> crate::backends::sqlite::SqliteTerminologyBackend {
        use crate::import::BundleImportBackend as _;
        let backend = crate::backends::sqlite::SqliteTerminologyBackend::in_memory().unwrap();
        let mut stored = value_set(expansion(used()));
        stored["url"] = json!(STORED);
        stored["id"] = json!("stored");
        let bundle = json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [{"resource": stored}],
        });
        backend
            .import_bundle(&TenantContext::system(), bundle.to_string().as_bytes())
            .await
            .unwrap();
        backend
    }

    fn lookups(scope: &Scope<'_>) -> usize {
        scope.store_lookups.load(Ordering::Relaxed)
    }

    /// A value set that imports `references`, an include for each list.
    fn importing(includes: &[Vec<String>]) -> Value {
        json!({
            "resourceType": "ValueSet",
            "url": "http://example.org/outer",
            "compose": {"include": includes.iter().map(|refs| json!({"valueSet": refs})).collect::<Vec<_>>()},
        })
    }

    #[tokio::test]
    async fn a_value_set_referenced_many_times_is_read_and_held_once() {
        let backend = backend().await;
        // 256 references in each of four includes, all to one value set.
        let outer = importing(&vec![vec![STORED.to_string(); 256]; 4]);
        let scope = Scope::new(&[], &[]);
        let plan = Plan::of(&backend, &outer, &scope).await.unwrap().unwrap();
        assert_eq!(lookups(&scope), 1, "one lookup for one value set");
        let Plan::Imports(groups) = &plan else {
            panic!("answered from the import");
        };
        assert_eq!(
            groups.len(),
            1,
            "an include that repeats another adds nothing"
        );
        assert_eq!(groups[0].len(), 1, "a value set named twice is one import");
        // The memo of the request and the plan: nothing else holds a copy.
        assert_eq!(Arc::strong_count(&groups[0][0].value_set), 2);
        assert_eq!(plan.sources().len(), 1);
        let codes: Vec<String> = plan.codes().into_iter().map(|c| c.code).collect();
        assert_eq!(codes, ["a", "b", "c", "c1"]);
    }

    #[tokio::test]
    async fn a_contained_value_set_referenced_many_times_is_copied_once() {
        let backend = backend().await;
        let mut contained = value_set(expansion(used()));
        contained["id"] = json!("inner");
        let mut outer = importing(&[vec!["#inner".to_string(); 256]]);
        outer["contained"] = json!([contained]);
        let scope = Scope::new(&[], &[]);
        let plan = Plan::of(&backend, &outer, &scope).await.unwrap().unwrap();
        assert_eq!(lookups(&scope), 0);
        let sources = plan.sources();
        assert_eq!(sources.len(), 1);
        assert_eq!(Arc::strong_count(&sources[0].value_set), 2);
    }

    #[tokio::test]
    async fn deciding_whether_a_compose_can_be_used_looks_each_import_up_once() {
        let backend = backend().await;
        let missing = "http://example.org/missing".to_string();
        let mut vs = value_set(expansion(used()));
        vs["compose"] =
            importing(&[vec![STORED.to_string(); 300], vec![missing; 300]])["compose"].clone();
        let scope = Scope::new(&[], &[]);
        assert!(!scope.compose_usable(&backend, &vs).await.unwrap());
        assert_eq!(lookups(&scope), 2, "600 references to two value sets");
        // Asked again in the same request, nothing is looked up.
        assert!(!scope.compose_usable(&backend, &vs).await.unwrap());
        assert_eq!(lookups(&scope), 2);
    }

    #[tokio::test]
    async fn a_compose_with_too_many_different_imports_is_not_looked_into() {
        let backend = backend().await;
        let many: Vec<String> = (0..=MAX_IMPORTS_INSPECTED)
            .map(|n| format!("http://example.org/vs-{n}"))
            .collect();
        let mut vs = value_set(expansion(used()));
        vs["compose"] = importing(std::slice::from_ref(&many))["compose"].clone();
        let scope = Scope::new(&[], &[]);
        // The bound holds before the first lookup: the compose is left to be
        // expanded as before, and the expansion the value set carries is not
        // used.
        assert!(scope.compose_usable(&backend, &vs).await.unwrap());
        assert!(Plan::of(&backend, &vs, &scope).await.unwrap().is_none());
        assert_eq!(lookups(&scope), 0);
        // Without an expansion of its own, the same.
        let outer = importing(&[many]);
        assert!(Plan::of(&backend, &outer, &scope).await.unwrap().is_none());
        assert_eq!(lookups(&scope), 0);
    }

    #[tokio::test]
    async fn a_request_has_a_budget_of_store_lookups() {
        let backend = backend().await;
        let owner = json!({});
        let scope = Scope::new(&[], &[]);
        for n in 0..MAX_STORE_LOOKUPS {
            let url = format!("http://example.org/vs-{n}");
            assert!(!scope.import_exists(&backend, &owner, &url).await.unwrap());
        }
        let err = scope
            .import_exists(&backend, &owner, "http://example.org/one-more")
            .await
            .unwrap_err();
        assert!(matches!(err, HtsError::ExpansionTooCostly(_)), "{err:?}");
        // One already asked about costs nothing.
        assert!(
            !scope
                .import_exists(&backend, &owner, "http://example.org/vs-0")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn imports_that_hold_too_many_codes_are_too_costly() {
        let backend = backend().await;
        let supplied: Vec<Value> = (0..2)
            .map(|n| {
                let codes: Vec<Value> = (0..=MAX_IMPORTED_CODES / 2)
                    .map(|c| json!({"system": CS, "code": format!("c{n}-{c}")}))
                    .collect();
                let mut vs = value_set(json!({"parameter": used(), "contains": codes}));
                vs["url"] = json!(format!("http://example.org/big-{n}"));
                vs
            })
            .collect();
        let reference = |n: usize| format!("http://example.org/big-{n}");
        let scope = Scope::new(&[], &supplied);
        // One of them, named many times, is under the limit: it counts once.
        let one = importing(&[vec![reference(0); 64]]);
        assert!(Plan::of(&backend, &one, &scope).await.unwrap().is_some());
        let both = importing(&[vec![reference(0)], vec![reference(1)]]);
        let err = match Plan::of(&backend, &both, &scope).await {
            Err(err) => err,
            Ok(_) => panic!("over the limit"),
        };
        assert!(matches!(err, HtsError::ExpansionTooCostly(_)), "{err:?}");
    }

    /// The byte limit holds for a value set found by URL, one that came with
    /// the request, and one that imports the stored expansion.
    #[tokio::test]
    async fn an_answer_past_the_byte_limit_is_too_costly_and_a_page_of_it_is_served() {
        use axum::response::IntoResponse as _;

        let backend = backend().await;
        let inline = value_set(expansion(used()));
        let importing = importing(&[vec![STORED.to_string()]]);
        for (name, value_set, url) in [
            ("by url", None, Some(STORED)),
            ("inline", Some(&inline), None),
            ("importing", Some(&importing), None),
        ] {
            let answer = |count, max_bytes| {
                let input = ExpandInput {
                    params: &[],
                    value_set,
                    url,
                    version: None,
                    tx_resources: &[],
                    count,
                    offset: None,
                    expansion_limit: 1000,
                    max_bytes,
                };
                expand(&backend, input)
            };
            // The identifier and the timestamp have a fixed length, so every
            // answer to one request takes the same number of bytes.
            let whole = answer(None, usize::MAX).await.unwrap().unwrap().len();
            assert!(answer(None, whole).await.is_ok(), "{name}: at the limit");

            let err = answer(None, whole - 1).await.unwrap_err();
            assert!(
                matches!(&err, HtsError::ExpansionTooCostly(m) if m.contains("in pages")),
                "{name}: {err:?}"
            );
            assert_eq!(err.into_response().status(), 422, "{name}");

            let page = answer(Some(1), whole - 1).await.unwrap().unwrap();
            let page: Value = serde_json::from_slice(&page).unwrap();
            assert_eq!(codes(&page["expansion"]["contains"]), ["a"], "{name}");
            assert_eq!(page["expansion"]["total"], 4, "{name}");
        }
    }

    #[test]
    fn imports_are_a_flat_list_of_the_codes_in_every_import_of_an_include() {
        let first = Stored::new(&Arc::new(value_set(expansion(used())))).unwrap();
        let mut second = value_set(json!({
            "total": 2,
            "parameter": used(),
            "contains": [
                {"system": CS, "code": "c1", "display": "Gamma one"},
                {"system": CS, "code": "z", "display": "Zeta"},
            ],
        }));
        second["url"] = json!("http://example.org/vs2");
        let second = Stored::new(&Arc::new(second)).unwrap();

        let union = Plan::Imports(vec![vec![first.clone()], vec![second.clone()]]);
        let codes_of =
            |plan: &Plan| -> Vec<String> { plan.codes().into_iter().map(|c| c.code).collect() };
        assert_eq!(codes_of(&union), ["a", "b", "c", "c1", "z"]);
        let both = Plan::Imports(vec![vec![first, second]]);
        assert_eq!(codes_of(&both), ["c1"]);

        let outer = json!({"resourceType": "ValueSet", "url": "http://example.org/outer"});
        let out = union
            .expand(&outer, &[], &Asked::from_params(&[], None, None), 1000)
            .unwrap();
        let names: Vec<String> = out["expansion"]["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| format!("{}={}", param_name(p), primitive_as_string(p).unwrap()))
            .collect();
        assert_eq!(
            names,
            [
                format!("used-codesystem={CS}|1.0.0"),
                "used-valueset=http://example.org/vs|1.0.0".to_string(),
                "used-valueset=http://example.org/vs2|1.0.0".to_string(),
            ]
        );
        assert_eq!(out["expansion"]["total"], 5);
    }

    #[test]
    fn validation_checks_only_what_decides_membership() {
        let vs = value_set(expansion(used()));
        let plan = own(&vs);
        // Language, designations and properties do not decide membership.
        assert!(
            plan.check_validation(&[
                json!({"name": "displayLanguage", "valueCode": "de"}),
                json!({"name": "property", "valueString": "*"}),
            ])
            .is_ok()
        );
        assert!(
            plan.check_validation(&[json!({"name": "force-system-version",
                "valueCanonical": format!("{CS}|2.0.0")})])
                .is_err()
        );
        let inactive: Vec<bool> = plan
            .codes()
            .iter()
            .map(|c| c.inactive == Some(true))
            .collect();
        assert_eq!(inactive, [false, true, false, false]);
    }
}
