//! One CodeSystem a request supplies, read into memory.
//!
//! The concepts are read by the parser the import uses
//! ([`parse_code_system_concepts`]), so a supplied code system has the
//! concepts, properties and hierarchy edges it would have once stored. The
//! answers below are the ones the SQL backends give for a stored code system;
//! where a text or a rule is quoted, it is theirs.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::Value;

use super::Budget;
use crate::backends::RequestedProperties;
use crate::backends::code_case;
use crate::backends::known_properties::{KnownPropertyCodes, PropertyPredicate};
use crate::backends::{regex_filter, request_scope, supplement_filters};
use crate::error::HtsError;
use crate::import::bundle_parser::parse_code_system_concepts;
use crate::traits::{ConceptDesignation, ConceptExpansionFlags};
use crate::types::{
    CodesPresent, DesignationValue, ExpansionContains, LookupRequest, LookupResponse,
    PropertyValue, SubsumesResponse, SubsumptionOutcome, ValidateCodeRequest, ValidateCodeResponse,
    ValidationIssue,
};

/// Status values that `$lookup` reports as `inactive = true`.
const LOOKUP_INACTIVE_STATUSES: [&str; 4] = ["retired", "deprecated", "withdrawn", "inactive"];

struct Concept {
    code: String,
    display: Option<String>,
    definition: Option<String>,
    properties: Vec<PropertyValue>,
    designations: Vec<ConceptDesignation>,
    parents: Vec<u32>,
    children: Vec<u32>,
}

/// Concept visits one filter counts as beyond the concepts it looks at: what
/// it takes to read it, and to compile it when it is a regular expression.
const FILTER_WORK: usize = 100;
/// Bytes a regular expression is matched against for one more concept visit.
const REGEX_BYTES_PER_VISIT: usize = 64;

/// A supplied CodeSystem that is not a supplement.
pub(crate) struct MemoryCodeSystem {
    pub(crate) url: String,
    pub(crate) version: Option<String>,
    pub(crate) content: String,
    pub(crate) language: Option<String>,
    pub(crate) resource: Arc<Value>,
    /// The resource without its concepts: what a search for it returns, as
    /// the answer is copied and only read for what the code system declares.
    pub(crate) header: Value,
    /// Why the resource must not be used, when it carries a modifier
    /// extension or implicit rules this server does not understand.
    pub(crate) refusal: Option<crate::modifiers::Refusal>,
    name: String,
    hierarchy_meaning: Option<String>,
    case_insensitive: bool,
    concepts: Vec<Concept>,
    by_code: HashMap<String, u32>,
    /// Codes by their folded spelling; filled for a code system that is not
    /// case sensitive only. `None` for a spelling several codes fold to: none
    /// of them is then the one a request means.
    by_fold: HashMap<String, Option<u32>>,
    known: KnownPropertyCodes,
    /// Properties of all the concepts together.
    property_count: usize,
    has_edges: bool,
}

impl MemoryCodeSystem {
    /// Reads `resource`. The caller has checked the totals of the request
    /// (see [`super::Supplied`]), so the size of what is built here is bounded.
    pub(crate) fn build(resource: Arc<Value>) -> Self {
        let cs: &Value = &resource;
        let (parsed, _) = parse_code_system_concepts(cs);
        let url = cs["url"].as_str().unwrap_or_default().to_string();
        let case_insensitive = code_case::is_case_insensitive(code_case::stated_or_known(
            &url,
            cs["caseSensitive"].as_bool(),
        ));
        let mut by_code: HashMap<String, u32> = HashMap::with_capacity(parsed.len());
        // The first concept with a code is the concept: a repeat adds nothing.
        let mut kept: Vec<bool> = Vec::with_capacity(parsed.len());
        let mut next = 0u32;
        for concept in &parsed {
            let new = !by_code.contains_key(&concept.code);
            if new {
                by_code.insert(concept.code.clone(), next);
                next += 1;
            }
            kept.push(new);
        }
        let mut edges: Vec<(u32, u32)> = Vec::new();
        for concept in &parsed {
            for (parent, child) in concept.edges() {
                if let (Some(&p), Some(&c)) = (by_code.get(parent), by_code.get(child)) {
                    edges.push((p, c));
                }
            }
        }
        let mut concepts: Vec<Concept> = parsed
            .into_iter()
            .zip(kept)
            .filter(|(_, kept)| *kept)
            .map(|(c, _)| Concept {
                code: c.code,
                display: c.display,
                definition: c.definition,
                properties: c
                    .properties
                    .into_iter()
                    .map(|p| PropertyValue {
                        code: p.code,
                        value_type: p.value_type,
                        value: p.value,
                        description: None,
                    })
                    .collect(),
                designations: c
                    .designations
                    .into_iter()
                    .map(|d| ConceptDesignation {
                        language: d.language,
                        use_system: d.use_system,
                        use_code: d.use_code,
                        value: d.value,
                        source: None,
                    })
                    .collect(),
                parents: Vec::new(),
                children: Vec::new(),
            })
            .collect();
        edges.sort_unstable();
        edges.dedup();
        let has_edges = !edges.is_empty();
        for (parent, child) in edges {
            concepts[parent as usize].children.push(child);
            concepts[child as usize].parents.push(parent);
        }
        let mut by_fold: HashMap<String, Option<u32>> = HashMap::new();
        if case_insensitive {
            for (index, concept) in concepts.iter().enumerate() {
                by_fold
                    .entry(code_case::fold(&concept.code).into_owned())
                    .and_modify(|unique| *unique = None)
                    .or_insert(Some(index as u32));
            }
        }
        let header = match &*resource {
            Value::Object(fields) => Value::Object(
                fields
                    .iter()
                    .filter(|(key, _)| key.as_str() != "concept")
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            ),
            other => other.clone(),
        };
        Self {
            header,
            version: cs["version"].as_str().map(str::to_string),
            content: cs["content"].as_str().unwrap_or("complete").to_string(),
            language: cs["language"].as_str().map(str::to_string),
            name: cs["name"].as_str().unwrap_or(&url).to_string(),
            hierarchy_meaning: cs["hierarchyMeaning"].as_str().map(str::to_string),
            known: KnownPropertyCodes::from_declarations(cs.get("property")),
            url,
            case_insensitive,
            property_count: concepts.iter().map(|c| c.properties.len()).sum(),
            concepts,
            by_code,
            by_fold,
            has_edges,
            refusal: crate::modifiers::find_refusal(&resource),
            resource,
        }
    }

    /// `url|version`, or the url of a code system without a version.
    pub(crate) fn canonical(&self) -> String {
        match &self.version {
            Some(version) => format!("{}|{version}", self.url),
            None => self.url.clone(),
        }
    }

    /// True for an is-a hierarchy that has edges: what `$expand` nests by
    /// default.
    pub(crate) fn is_hierarchical(&self) -> bool {
        self.has_edges && self.hierarchy_meaning.as_deref() == Some("is-a")
    }

    /// The concept `code` names, and whether the code system writes it in
    /// another case.
    pub(crate) fn find(&self, code: &str) -> Option<(u32, bool)> {
        if let Some(&index) = self.by_code.get(code) {
            return Some((index, false));
        }
        if !self.case_insensitive || !code_case::can_differ_by_case(code) {
            return None;
        }
        let index = (*self.by_fold.get(code_case::fold(code).as_ref())?)?;
        Some((index, true))
    }

    pub(crate) fn code(&self, index: u32) -> &str {
        &self.concepts[index as usize].code
    }

    pub(crate) fn display(&self, index: u32) -> Option<&str> {
        self.concepts[index as usize].display.as_deref()
    }

    pub(crate) fn flags(&self, index: u32) -> ConceptExpansionFlags {
        self.flags_of(&self.concepts[index as usize])
    }

    /// Charges the reading of the properties of one concept: every property
    /// is compared with the names the code system gives the built-in ones.
    fn charge_properties(&self, concept: &Concept, budget: &Budget) -> Result<(), HtsError> {
        budget.charge(1 + concept.properties.len() * (1 + self.known.names() / 16) / 4)
    }

    fn pairs(concept: &Concept) -> impl Iterator<Item = (&str, &str)> {
        concept
            .properties
            .iter()
            .map(|p| (p.code.as_str(), p.value.as_str()))
    }

    fn flags_of(&self, concept: &Concept) -> ConceptExpansionFlags {
        let values = self.known.values(Self::pairs(concept));
        ConceptExpansionFlags {
            is_abstract: values.not_selectable.iter().any(|v| v == "true"),
            inactive: values.inactive,
        }
    }

    // ── $lookup ─────────────────────────────────────────────────────────────

    pub(crate) fn lookup(
        &self,
        req: &LookupRequest,
        budget: &Budget,
    ) -> Result<LookupResponse, HtsError> {
        let (index, _) = self
            .find(&req.code)
            .ok_or_else(|| HtsError::NotFound(format!("Concept not found: {}", req.code)))?;
        let concept = &self.concepts[index as usize];
        budget.charge(
            concept.properties.len()
                + concept.designations.len()
                + concept.parents.len()
                + concept.children.len(),
        )?;
        let requested = RequestedProperties::new(&req.properties);
        let named: HashSet<&str> = req.properties.iter().map(String::as_str).collect();
        let all_named = named.is_empty() || named.contains("*");
        let stored = &concept.properties;

        let mut synthesised: Vec<PropertyValue> = Vec::new();
        let related = |code: &str, other: &Concept| PropertyValue {
            code: code.into(),
            value_type: "code".into(),
            value: other.code.clone(),
            description: other.display.clone(),
        };
        let stated: HashSet<(&str, &str)> = stored
            .iter()
            .filter(|p| matches!(p.code.as_str(), "parent" | "child"))
            .map(|p| (p.code.as_str(), p.value.as_str()))
            .collect();
        let already = |code: &str, value: &str| stated.contains(&(code, value));
        if requested.wants("parent") {
            let mut parents: Vec<&Concept> = concept
                .parents
                .iter()
                .map(|&i| &self.concepts[i as usize])
                .filter(|p| !already("parent", &p.code))
                .collect();
            parents.sort_by(|a, b| a.code.cmp(&b.code));
            synthesised.extend(parents.into_iter().map(|p| related("parent", p)));
        }
        if requested.wants("child") {
            let mut children: Vec<&Concept> = concept
                .children
                .iter()
                .map(|&i| &self.concepts[i as usize])
                .collect();
            children.sort_by(|a, b| a.code.cmp(&b.code));
            children.truncate(crate::backends::MAX_LOOKUP_CHILDREN + 1);
            let mut children: Vec<PropertyValue> = children
                .into_iter()
                .filter(|c| !already("child", &c.code))
                .map(|c| related("child", c))
                .collect();
            requested.bound_children(&mut children)?;
            synthesised.extend(children);
        }
        if requested.wants("inactive") && !stored.iter().any(|p| p.code == "inactive") {
            let inactive = stored.iter().any(|p| {
                p.code == "status" && LOOKUP_INACTIVE_STATUSES.contains(&p.value.as_str())
            });
            synthesised.push(PropertyValue {
                code: "inactive".into(),
                value_type: "boolean".into(),
                value: inactive.to_string(),
                description: None,
            });
        }
        if let Some(lang) = req.display_language.as_deref()
            && synthesised.iter().any(crate::language::names_related_code)
        {
            let languages = crate::language::requested_languages(Some(lang));
            for property in &mut synthesised {
                let Some(&other) = self.by_code.get(&property.value) else {
                    continue;
                };
                let designations = &self.concepts[other as usize].designations;
                budget.charge(designations.len())?;
                let rows: Vec<(String, Option<String>, String)> = designations
                    .iter()
                    .filter(|d| d.language.is_some())
                    .map(|d| (property.value.clone(), d.language.clone(), d.value.clone()))
                    .collect();
                crate::language::localise_related_descriptions(
                    std::slice::from_mut(property),
                    &languages,
                    &rows,
                );
            }
        }
        let not_selectable = stored
            .iter()
            .any(|p| p.code == "notSelectable" && p.value == "true");
        let mut properties: Vec<PropertyValue> = stored
            .iter()
            .filter(|p| all_named || named.contains(p.code.as_str()))
            .cloned()
            .collect();
        properties.extend(synthesised);

        let all = &concept.designations;
        let default_display = concept.display.clone();
        let (display, designations) = match req.display_language.as_deref() {
            Some(lang) => (
                crate::language::best_lang_match_index(
                    lang,
                    all.iter().map(|d| d.language.as_deref()),
                )
                .map(|i| all[i].value.clone())
                .or_else(|| default_display.clone()),
                all.iter()
                    .filter(|d| {
                        d.language
                            .as_deref()
                            .is_some_and(|l| crate::language::lang_matches(lang, l))
                    })
                    .collect::<Vec<_>>(),
            ),
            None => (default_display.clone(), all.iter().collect()),
        };
        Ok(LookupResponse {
            name: self.name.clone(),
            version: self.version.clone(),
            display,
            default_display,
            definition: concept.definition.clone(),
            properties,
            designations: designations
                .into_iter()
                .map(|d| DesignationValue {
                    language: d.language.clone(),
                    use_system: d.use_system.clone(),
                    use_code: d.use_code.clone(),
                    value: d.value.clone(),
                    source: None,
                })
                .collect(),
            not_selectable,
        })
    }

    // ── CodeSystem/$validate-code ───────────────────────────────────────────

    pub(crate) fn validate(&self, req: &ValidateCodeRequest) -> ValidateCodeResponse {
        let system = &self.url;
        let Some((index, respelled)) = self.find(&req.code) else {
            return self.unknown_code(&req.code);
        };
        let concept = &self.concepts[index as usize];
        let display = concept.display.clone();
        let normalized_code = respelled.then(|| concept.code.clone());
        let lenient = req.lenient_display_validation == Some(true);
        let mut issues: Vec<ValidationIssue> = Vec::new();
        let message = req.display.as_ref().and_then(|expected| {
            let actual = display.as_deref().unwrap_or("");
            (actual != expected.as_str()).then(|| {
                let text = format!("Display mismatch: expected '{expected}', found '{actual}'");
                issues.push(ValidationIssue {
                    severity: if lenient { "warning" } else { "error" }.into(),
                    fhir_code: "invalid".into(),
                    tx_code: "invalid-display".into(),
                    text: text.clone(),
                    expression: Some("Coding.display".into()),
                    location: None,
                    message_id: Some("Display_Name_for__should_be_one_of__instead_of".into()),
                });
                text
            })
        });
        if let Some(stored) = normalized_code.as_deref() {
            issues.push(ValidationIssue {
                severity: "information".into(),
                fhir_code: "business-rule".into(),
                tx_code: "code-rule".into(),
                text: code_case::case_difference_text(
                    &req.code,
                    stored,
                    system,
                    self.version.as_deref(),
                ),
                expression: Some("Coding.code".into()),
                location: Some("Coding.code".into()),
                message_id: Some("CODE_CASE_DIFFERENCE".into()),
            });
        }
        ValidateCodeResponse {
            result: message.is_none() || lenient,
            message,
            display,
            cs_version: self.version.clone(),
            issues,
            normalized_code,
            ..Default::default()
        }
    }

    fn unknown_code(&self, code: &str) -> ValidateCodeResponse {
        let system = &self.url;
        let version = self.version.clone();
        let named = match version.as_deref() {
            Some(v) => format!("'{system}' version '{v}'"),
            None => format!("'{system}'"),
        };
        if self.content == "fragment" {
            return ValidateCodeResponse {
                result: true,
                system: Some(system.clone()),
                cs_version: version,
                issues: vec![ValidationIssue {
                    severity: "warning".into(),
                    fhir_code: "code-invalid".into(),
                    tx_code: "invalid-code".into(),
                    text: format!(
                        "Unknown Code '{code}' in the CodeSystem {named} - note that the code \
                         system is labeled as a fragment, so the code may be valid in some \
                         other fragment"
                    ),
                    expression: Some("Coding.code".into()),
                    location: Some("Coding.code".into()),
                    message_id: Some("UNKNOWN_CODE_IN_FRAGMENT".into()),
                }],
                ..Default::default()
            };
        }
        let text = format!("Unknown code '{code}' in the CodeSystem {named}");
        let message_id = match version {
            Some(_) => "Unknown_Code_in_Version",
            None => "Unknown_Code_in",
        };
        ValidateCodeResponse {
            result: false,
            message: Some(text.clone()),
            cs_version: version,
            issues: vec![ValidationIssue {
                severity: "error".into(),
                fhir_code: "code-invalid".into(),
                tx_code: "invalid-code".into(),
                text,
                expression: Some("Coding.code".into()),
                location: None,
                message_id: Some(message_id.into()),
            }],
            ..Default::default()
        }
    }

    // ── $subsumes ───────────────────────────────────────────────────────────

    pub(crate) fn subsumes(
        &self,
        code_a: &str,
        code_b: &str,
        budget: &Budget,
    ) -> Result<SubsumesResponse, HtsError> {
        crate::backends::hierarchy::ensure_hierarchy_means_subsumption(
            &self.url,
            self.hierarchy_meaning.as_deref(),
        )?;
        let find = |code: &str| {
            self.find(code)
                .map(|(index, _)| index)
                .ok_or_else(|| HtsError::NotFound(format!("Concept not found: {code}")))
        };
        let (a, b) = (find(code_a)?, find(code_b)?);
        let outcome = if a == b {
            SubsumptionOutcome::Equivalent
        } else if self.reaches(a, b, budget)? {
            SubsumptionOutcome::Subsumes
        } else if self.reaches(b, a, budget)? {
            SubsumptionOutcome::SubsumedBy
        } else {
            SubsumptionOutcome::NotSubsumed
        };
        Ok(SubsumesResponse { outcome })
    }

    /// Whether `descendant` is below `ancestor`.
    fn reaches(&self, ancestor: u32, descendant: u32, budget: &Budget) -> Result<bool, HtsError> {
        Ok(self.walk(descendant, false, budget)?.contains(&ancestor))
    }

    /// The concepts above (`down = false`) or below (`down = true`) `from`,
    /// without `from` itself unless a cycle leads back to it. Every concept
    /// is visited once, so a cycle ends the walk, and each visit is charged.
    fn walk(&self, from: u32, down: bool, budget: &Budget) -> Result<HashSet<u32>, HtsError> {
        let mut seen: HashSet<u32> = HashSet::new();
        let mut pending = vec![from];
        while let Some(index) = pending.pop() {
            let concept = &self.concepts[index as usize];
            let next = if down {
                &concept.children
            } else {
                &concept.parents
            };
            budget.charge(1 + next.len())?;
            for &other in next {
                if seen.insert(other) {
                    pending.push(other);
                }
            }
        }
        Ok(seen)
    }

    // ── What `$expand` and `$validate-code` read about a list of codes ──────

    pub(crate) fn designations(
        &self,
        codes: &[String],
        budget: &Budget,
        out: &mut HashMap<String, Vec<ConceptDesignation>>,
    ) -> Result<(), HtsError> {
        for code in codes {
            budget.charge(1)?;
            if let Some(&index) = self.by_code.get(code) {
                let designations = &self.concepts[index as usize].designations;
                budget.charge(designations.len())?;
                if !designations.is_empty() {
                    out.entry(code.clone())
                        .or_default()
                        .extend(designations.iter().cloned());
                }
            }
        }
        Ok(())
    }

    /// What this code system, as a supplement, adds to the designations of
    /// `codes`: its designations, and in front of them the display it gives
    /// a code, in its language. Each names the supplement as its source.
    pub(crate) fn supplement_designations(
        &self,
        codes: &[String],
        budget: &Budget,
        out: &mut HashMap<String, Vec<ConceptDesignation>>,
    ) -> Result<(), HtsError> {
        let source = Some(self.canonical());
        for code in codes {
            budget.charge(1)?;
            let Some((index, _)) = self.find(code) else {
                continue;
            };
            let concept = &self.concepts[index as usize];
            budget.charge(concept.designations.len())?;
            let entry = out.entry(code.clone()).or_default();
            entry.extend(concept.designations.iter().map(|d| ConceptDesignation {
                source: source.clone(),
                ..d.clone()
            }));
            if let Some(display) = concept.display.as_deref().filter(|d| !d.is_empty()) {
                entry.insert(
                    0,
                    ConceptDesignation {
                        language: self.language.clone(),
                        use_system: None,
                        use_code: None,
                        value: display.to_string(),
                        source: source.clone(),
                    },
                );
            }
            if entry.is_empty() {
                out.remove(code);
            }
        }
        Ok(())
    }

    pub(crate) fn property_values(
        &self,
        codes: &[String],
        properties: &[String],
        budget: &Budget,
        out: &mut HashMap<String, Vec<PropertyValue>>,
    ) -> Result<(), HtsError> {
        budget.charge(properties.len())?;
        let named: HashSet<&str> = properties.iter().map(String::as_str).collect();
        let every = named.contains("*");
        let definition = named.contains("definition");
        for code in codes {
            budget.charge(1)?;
            let Some(&index) = self.by_code.get(code) else {
                continue;
            };
            let concept = &self.concepts[index as usize];
            budget.charge(concept.properties.len())?;
            let mut values: Vec<PropertyValue> = concept
                .properties
                .iter()
                .filter(|p| every || named.contains(p.code.as_str()))
                .cloned()
                .collect();
            if definition
                && !values.iter().any(|p| p.code == "definition")
                && let Some(text) = &concept.definition
            {
                values.push(PropertyValue {
                    code: "definition".into(),
                    value_type: "string".into(),
                    value: text.clone(),
                    description: None,
                });
            }
            if !values.is_empty() {
                out.entry(code.clone()).or_default().extend(values);
            }
        }
        Ok(())
    }

    pub(crate) fn expansion_flags(
        &self,
        codes: &[String],
        budget: &Budget,
        out: &mut HashMap<String, ConceptExpansionFlags>,
    ) -> Result<(), HtsError> {
        for code in codes {
            budget.charge(1)?;
            if let Some(&index) = self.by_code.get(code) {
                let concept = &self.concepts[index as usize];
                self.charge_properties(concept, budget)?;
                let flags = self.flags_of(concept);
                if flags.is_abstract || flags.inactive {
                    let entry = out.entry(code.clone()).or_default();
                    entry.is_abstract |= flags.is_abstract;
                    entry.inactive |= flags.inactive;
                }
            }
        }
        Ok(())
    }

    /// Which of `codes` the code system lists; one written in another case is
    /// returned as it was asked.
    pub(crate) fn codes_present(
        &self,
        codes: &[String],
        budget: &Budget,
    ) -> Result<CodesPresent, HtsError> {
        budget.charge(codes.len())?;
        Ok(CodesPresent {
            system_known: true,
            content: Some(self.content.clone()),
            present: codes
                .iter()
                .filter(|code| self.find(code).is_some())
                .cloned()
                .collect(),
        })
    }

    /// The `concept` entries of the resource for `codes`, as written. The
    /// resource is walked once, whatever the number of codes.
    pub(crate) fn resource_entries(
        &self,
        codes: &[String],
        budget: &Budget,
        out: &mut HashMap<String, Value>,
    ) -> Result<(), HtsError> {
        let wanted: HashSet<&str> = codes
            .iter()
            .map(String::as_str)
            .filter(|code| self.by_code.contains_key(*code))
            .collect();
        if wanted.is_empty() {
            return Ok(());
        }
        budget.charge(self.concepts.len())?;
        let mut pending: Vec<&Value> = vec![&self.resource];
        while let Some(node) = pending.pop() {
            let Some(children) = node.get("concept").and_then(Value::as_array) else {
                continue;
            };
            for child in children {
                if let Some(code) = child.get("code").and_then(Value::as_str)
                    && wanted.contains(code)
                    && !out.contains_key(code)
                {
                    // Without the concepts nested in it: they are entries of
                    // their own.
                    let mut entry = child.clone();
                    if let Some(object) = entry.as_object_mut() {
                        object.remove("concept");
                    }
                    out.insert(code.to_string(), entry);
                }
                pending.push(child);
            }
        }
        Ok(())
    }

    // ── compose ─────────────────────────────────────────────────────────────

    pub(crate) fn entry(&self, index: u32) -> ExpansionContains {
        let concept = &self.concepts[index as usize];
        ExpansionContains {
            system: self.url.clone(),
            version: self.version.clone(),
            code: concept.code.clone(),
            display: concept.display.clone(),
            is_abstract: None,
            inactive: None,
            designations: vec![],
            properties: vec![],
            extensions: vec![],
            contains: vec![],
        }
    }

    /// The codes one `compose.include` (or `exclude`) clause selects from
    /// this code system, in the order the SQL backends give them: the
    /// filters when the clause has any, else the codes it lists, else every
    /// code, in definition order. The answer is the positions of the concepts.
    /// `by_supplements` has, for a filter by its position, the codes for which
    /// a stored supplement in use has a value that passes its test.
    pub(crate) fn select(
        &self,
        clause: &Value,
        by_supplements: &HashMap<usize, Vec<String>>,
        budget: &Budget,
    ) -> Result<Vec<u32>, HtsError> {
        let filters = clause["filter"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if !filters.is_empty() {
            let mut selected: Vec<bool> = vec![true; self.concepts.len()];
            for (at, filter) in filters.iter().enumerate() {
                let mut matched = self.filter(filter, budget)?;
                if let Some(codes) = by_supplements.get(&at) {
                    budget.charge(codes.len())?;
                    let selected = !supplement_filters::selects_the_others(filter);
                    for (index, _) in codes.iter().filter_map(|code| self.find(code)) {
                        matched[index as usize] = selected;
                    }
                }
                for (keep, matches) in selected.iter_mut().zip(matched) {
                    *keep &= matches;
                }
            }
            return Ok((0u32..)
                .zip(selected)
                .filter(|(_, keep)| *keep)
                .map(|(index, _)| index)
                .collect());
        }
        if let Some(listed) = clause["concept"].as_array() {
            budget.charge(listed.len())?;
            return Ok(listed
                .iter()
                .filter_map(|c| c["code"].as_str())
                .filter_map(|code| self.find(code))
                .map(|(index, _)| index)
                .collect());
        }
        budget.charge(self.concepts.len())?;
        Ok((0..self.concepts.len() as u32).collect())
    }

    /// For each concept, whether one filter selects it.
    fn filter(&self, filter: &Value, budget: &Budget) -> Result<Vec<bool>, HtsError> {
        let property = filter["property"].as_str().unwrap_or("");
        let op = filter["op"].as_str().unwrap_or("");
        let Some(value) = filter["value"].as_str() else {
            return Err(HtsError::VsInvalid(format!(
                "The system {} filter with property = {property}, op = {op} has no value",
                self.url
            )));
        };
        let total = self.concepts.len();
        // What the filter reads, before it is read: a visit for each concept,
        // and for its properties when the filter is on those.
        budget.charge(FILTER_WORK + total + value.len() / 16)?;
        // An ECL expression is evaluated by the store only.
        if property == "constraint" {
            return Err(self.unsupported(property, op));
        }
        let on_code = matches!(property, "concept" | "code");
        if !on_code {
            budget.charge(self.property_count * (1 + self.known.names() / 16) / 4)?;
        }
        let listed = || -> HashSet<&str> {
            value
                .split(',')
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .collect()
        };
        let by = |test: &dyn Fn(&Concept) -> bool| -> Vec<bool> {
            self.concepts.iter().map(test).collect()
        };
        if let Some(predicate) = PropertyPredicate::new(&self.known, property, op, value)? {
            let matcher = predicate.matcher();
            let mut out = Vec::with_capacity(total);
            for concept in &self.concepts {
                request_scope::check()?;
                out.push(matcher.matches(Self::pairs(concept)));
            }
            return Ok(out);
        }
        let from_set = |set: HashSet<u32>, wanted: bool| -> Vec<bool> {
            (0..total as u32)
                .map(|i| set.contains(&i) == wanted)
                .collect()
        };
        let root = || self.find(value).map(|(index, _)| index);
        if on_code {
            match op {
                // As the stored backends select: `=` and `!=` by the code as
                // written, the codes of a list as the concepts they mean (in
                // any case when the code system is not case sensitive).
                "=" => return Ok(by(&|c| c.code == value)),
                "!=" => return Ok(by(&|c| c.code != value)),
                "in" | "not-in" => {
                    let named: HashSet<u32> = listed()
                        .into_iter()
                        .filter_map(|code| self.find(code).map(|(index, _)| index))
                        .collect();
                    return Ok(from_set(named, op == "in"));
                }
                "regex" => {
                    let regex = regex_filter::compile(value)?;
                    let mut out = Vec::with_capacity(total);
                    for concept in &self.concepts {
                        budget.charge(concept.code.len() / REGEX_BYTES_PER_VISIT)?;
                        out.push(regex_filter::is_match(&regex, &concept.code)?);
                    }
                    return Ok(out);
                }
                "is-a" | "descendent-of" | "is-not-a" | "generalizes" | "descendent-leaf" => {
                    // A code the code system does not have selects nothing,
                    // for `is-not-a` too: the value set is not valid, and the
                    // operations layer says so (`invalid_content`).
                    let Some(root) = root() else {
                        return Ok(vec![false; total]);
                    };
                    let mut set = self.walk(root, op != "generalizes", budget)?;
                    match op {
                        "is-a" | "is-not-a" | "generalizes" => {
                            set.insert(root);
                        }
                        "descendent-of" => {
                            set.remove(&root);
                        }
                        _ => {
                            set.remove(&root);
                            set.retain(|&i| self.concepts[i as usize].children.is_empty());
                        }
                    }
                    return Ok(from_set(set, op != "is-not-a"));
                }
                "child-of" => {
                    let set: HashSet<u32> = root()
                        .map(|root| self.concepts[root as usize].children.iter().copied())
                        .into_iter()
                        .flatten()
                        .collect();
                    return Ok(from_set(set, true));
                }
                _ => {}
            }
        } else {
            let has = |c: &Concept, test: &dyn Fn(&str) -> bool| {
                c.properties
                    .iter()
                    .any(|p| p.code == property && test(&p.value))
            };
            match op {
                "=" => return Ok(by(&|c| has(c, &|v| v == value))),
                "in" => {
                    let set = listed();
                    return Ok(by(&|c| has(c, &|v| set.contains(v))));
                }
                "not-in" | "!=" => {
                    let set = if op == "!=" {
                        HashSet::from([value])
                    } else {
                        listed()
                    };
                    return Ok(by(&|c| !has(c, &|v| set.contains(v))));
                }
                "regex" => {
                    let regex = regex_filter::compile(value)?;
                    let mut out = Vec::with_capacity(total);
                    for concept in &self.concepts {
                        let mut matched = false;
                        for p in concept.properties.iter().filter(|p| p.code == property) {
                            budget.charge(p.value.len() / REGEX_BYTES_PER_VISIT)?;
                            matched |= regex_filter::is_match(&regex, &p.value)?;
                        }
                        out.push(matched);
                    }
                    return Ok(out);
                }
                _ => {}
            }
        }
        Err(self.unsupported(property, op))
    }

    fn unsupported(&self, property: &str, op: &str) -> HtsError {
        HtsError::VsInvalid(format!(
            "The system {} filter with property = {property}, op = {op} is not supported for a \
             code system that is supplied with the request",
            self.url
        ))
    }

    /// The parent → children edges among `codes`, for
    /// [`nest_expansion`](crate::backends::hierarchy::nest_expansion): both
    /// ends of every edge are in `codes`.
    pub(crate) fn edges_among(
        &self,
        codes: &HashSet<&str>,
        budget: &Budget,
        out: &mut HashMap<
            crate::backends::hierarchy::ConceptKey,
            Vec<crate::backends::hierarchy::ConceptKey>,
        >,
    ) -> Result<(), HtsError> {
        budget.charge(self.concepts.len())?;
        let key = |c: &Concept| (self.url.clone(), c.code.clone(), self.version.clone());
        for concept in &self.concepts {
            if concept.children.is_empty() || !codes.contains(concept.code.as_str()) {
                continue;
            }
            budget.charge(concept.children.len())?;
            let children: Vec<_> = concept
                .children
                .iter()
                .map(|&i| &self.concepts[i as usize])
                .filter(|c| codes.contains(c.code.as_str()))
                .map(key)
                .collect();
            if !children.is_empty() {
                out.insert(key(concept), children);
            }
        }
        Ok(())
    }
}
