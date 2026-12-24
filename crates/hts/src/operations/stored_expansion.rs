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

use std::collections::HashSet;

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

/// Imports of one compose that are looked up to see whether they are answered
/// from a stored expansion. A compose with more is expanded as before.
const MAX_IMPORTS_INSPECTED: usize = 256;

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
    value_set: Value,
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

/// The entries in document order, without nesting.
fn flatten(entries: Vec<Value>, out: &mut Vec<Value>) {
    for mut entry in entries {
        let children = entry.as_object_mut().and_then(|obj| obj.remove("contains"));
        out.push(entry);
        if let Some(Value::Array(children)) = children {
            flatten(children, out);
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
    fn new(value_set: &Value) -> Option<Self> {
        value_set
            .get("expansion")
            .is_some_and(Value::is_object)
            .then(|| Self {
                value_set: value_set.clone(),
            })
    }

    fn expansion(&self) -> &Value {
        &self.value_set["expansion"]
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
    let version = match version {
        Some(version) => Some(version.to_string()),
        // The row the backend itself picks among the versions of `url`.
        None => ValueSetOperations::value_set_version_for_url(backend, &ctx, url).await?,
    };
    let pinned = version.is_some();
    let mut hits = ValueSetOperations::search(
        backend,
        &ctx,
        ResourceSearchQuery {
            url: Some(url.to_string()),
            version,
            count: Some(if pinned { 1 } else { 20 }),
            ..Default::default()
        },
    )
    .await?;
    if hits.is_empty() {
        return Ok(None);
    }
    // No version to go by: the row without one, else the first.
    let index = hits
        .iter()
        .position(|vs| vs.get("version").and_then(Value::as_str).is_none())
        .unwrap_or(0);
    Ok(Some(hits.swap_remove(index)))
}

/// What a request supplies beside the value set, for resolving references.
pub(crate) struct Scope<'a> {
    tx_value_sets: TxValueSets<'a>,
    default_value_set_versions: Vec<(String, String)>,
}

impl<'a> Scope<'a> {
    pub(crate) fn new(params: &[Value], tx_resources: &'a [Value]) -> Self {
        Self {
            tx_value_sets: TxValueSets::new(tx_resources),
            default_value_set_versions: collect_canonical_params(
                params,
                "default-valueset-version",
            ),
        }
    }

    /// The value set a `compose.include[].valueSet[]` entry of `owner` names:
    /// a contained one, one supplied with the request, or a stored one.
    async fn import<B: TerminologyBackend>(
        &self,
        backend: &B,
        owner: &Value,
        reference: &str,
    ) -> Result<Option<Value>, HtsError> {
        if let Some(id) = reference.strip_prefix('#') {
            return Ok(owner
                .get("contained")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find(|r| {
                    r.get("resourceType").and_then(Value::as_str) == Some("ValueSet")
                        && r.get("id").and_then(Value::as_str) == Some(id)
                })
                .cloned());
        }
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
        if let Some(supplied) = self.tx_value_sets.get(url, version) {
            return Ok(Some(supplied.clone()));
        }
        stored_value_set(backend, url, version).await
    }

    /// Whether the compose of `value_set` can be expanded: it has includes,
    /// every code system they name is on this server and every value set
    /// they import can be found.
    async fn compose_usable<B: TerminologyBackend>(
        &self,
        backend: &B,
        value_set: &Value,
    ) -> Result<bool, HtsError> {
        let includes = match value_set["compose"]["include"].as_array() {
            Some(includes) if !includes.is_empty() => includes,
            _ => return Ok(false),
        };
        let ctx = TenantContext::system();
        for include in includes {
            if let Some(system) = include.get("system").and_then(Value::as_str) {
                if !CodeSystemOperations::code_system_exists(backend, &ctx, system).await? {
                    return Ok(false);
                }
            }
            for reference in import_references(include) {
                if self.import(backend, value_set, reference).await?.is_none() {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// `value_set` as answered from the expansion it carries, when it carries
    /// one and its compose cannot be used.
    async fn own<B: TerminologyBackend>(
        &self,
        backend: &B,
        value_set: &Value,
    ) -> Result<Option<Stored>, HtsError> {
        let Some(stored) = Stored::new(value_set) else {
            return Ok(None);
        };
        if self.compose_usable(backend, value_set).await? {
            return Ok(None);
        }
        Ok(Some(stored))
    }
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
        if let Some(stored) = scope.own(backend, value_set).await? {
            return Ok(Some(Plan::Own(stored)));
        }
        // The compose can be used. It may import value sets that are
        // themselves answered from the expansion they carry.
        let compose = &value_set["compose"];
        let includes = compose["include"].as_array().map_or(&[][..], Vec::as_slice);
        let references: usize = includes
            .iter()
            .chain(compose["exclude"].as_array().into_iter().flatten())
            .map(|clause| import_references(clause).count())
            .sum();
        if references == 0 || references > MAX_IMPORTS_INSPECTED {
            return Ok(None);
        }
        let mut groups: Vec<Vec<Stored>> = Vec::new();
        let mut from_stored = 0usize;
        let mut other_content = false;
        for include in includes {
            let mut group: Vec<Stored> = Vec::new();
            let mut all_stored = true;
            for reference in import_references(include) {
                let stored = match scope.import(backend, value_set, reference).await? {
                    Some(imported) => scope.own(backend, &imported).await?,
                    None => None,
                };
                match stored {
                    Some(stored) => group.push(stored),
                    None => all_stored = false,
                }
            }
            from_stored += group.len();
            let import_only = include.get("system").is_none()
                && !has_items(include.get("concept"))
                && !has_items(include.get("filter"));
            if !all_stored || !import_only || group.is_empty() {
                other_content = true;
            }
            groups.push(group);
        }
        if from_stored == 0 {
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
        Ok(Some(Plan::Imports(groups)))
    }

    fn sources(&self) -> impl Iterator<Item = &Stored> {
        let (own, imports) = match self {
            Plan::Own(stored) => (Some(stored), None),
            Plan::Imports(groups) => (None, Some(groups.iter().flatten())),
        };
        own.into_iter().chain(imports.into_iter().flatten())
    }

    fn check(&self, asked: &Asked, checks: Checks) -> Result<(), HtsError> {
        self.sources().try_for_each(|s| s.check(asked, checks))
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
                let key = |entry: &Value| {
                    (
                        entry
                            .get("system")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        entry
                            .get("code")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    )
                };
                let mut seen = HashSet::new();
                let mut out = Vec::new();
                for group in groups {
                    let mut flats: Vec<Vec<Value>> = group
                        .iter()
                        .map(|stored| {
                            let mut flat = Vec::new();
                            flatten(stored.entries().to_vec(), &mut flat);
                            flat
                        })
                        .collect();
                    if flats.is_empty() {
                        continue;
                    }
                    let first = flats.remove(0);
                    let others: Vec<HashSet<_>> = flats
                        .iter()
                        .map(|flat| flat.iter().map(key).collect())
                        .collect();
                    for entry in first {
                        let k = key(&entry);
                        if others.iter().all(|other| other.contains(&k)) && seen.insert(k) {
                            out.push(entry);
                        }
                    }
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
        if !paged && total > u64::from(expansion_limit) {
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
    tx_resources.iter().find(|resource| {
        resource.get("resourceType").and_then(Value::as_str) == Some("CodeSystem")
            && resource.get("content").and_then(Value::as_str) != Some("supplement")
            && resource.get("url").and_then(Value::as_str) == Some(system)
            && version.is_none_or(|version| {
                resource.get("version").and_then(Value::as_str) == Some(version)
            })
    })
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
    serde_json::to_vec(&response)
        .map(|bytes| Some(Bytes::from(bytes)))
        .map_err(|e| HtsError::Internal(format!("JSON serialization failed: {e}")))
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
        Plan::Own(Stored::new(vs).expect("carries an expansion"))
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
        assert!(matches!(err, HtsError::TooCostly(_)), "{err:?}");
        let paged = Asked::from_params(&[], Some(2), None);
        assert!(own(&vs).expand(&vs, &[], &paged, 3).is_ok());
    }

    #[test]
    fn imports_are_a_flat_list_of_the_codes_in_every_import_of_an_include() {
        let first = Stored::new(&value_set(expansion(used()))).unwrap();
        let mut second = value_set(json!({
            "total": 2,
            "parameter": used(),
            "contains": [
                {"system": CS, "code": "c1", "display": "Gamma one"},
                {"system": CS, "code": "z", "display": "Zeta"},
            ],
        }));
        second["url"] = json!("http://example.org/vs2");
        let second = Stored::new(&second).unwrap();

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
