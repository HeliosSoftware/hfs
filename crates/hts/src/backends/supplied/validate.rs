//! `ValueSet/$validate-code` against a value set that needs a supplied code
//! system, or for a code of one.
//!
//! The answer is the one the SQL backends give for a stored value set, step
//! by step (`ValueSetOperations::validate_code` of
//! [`SqliteTerminologyBackend`](crate::backends::SqliteTerminologyBackend)):
//! which of the codes is meant, what the version of the request and those the
//! value set pins say, whether the code is abstract or inactive. Only where
//! the facts come from differs ([`Facts`]), and the wording is shared
//! ([`crate::backends::validate_answer`]). So everything the operation does
//! with a stored value set holds here too: `system-version` and its relatives,
//! `abstract`, `activeOnly`, every coding of a `codeableConcept`.
//!
//! Everything else goes to the store: a value set that names no supplied code
//! system, or only versions of it that the store has.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use helios_persistence::tenant::TenantContext;
use serde_json::{Value, json};

use super::compose::{Code, Evaluation, Scope, in_force};
use super::overlay::Overlay;
use super::{REFERENCE_WORK, UrlState};
use crate::backends::validate_answer::{
    cs_version_mismatch, finish_validate_code_response, include_pins_version, unknown_vs_pins,
    vs_all_pinned_include_versions, vs_pins_to_check,
};
use crate::backends::{code_case, forget_not_active_rule, unknown_code_issue};
use crate::error::HtsError;
use crate::traits::{
    CodeSystemOperations, ConceptExpansionFlags, TerminologyBackend, ValueSetOperations,
};
use crate::types::{
    ExpandRequest, ExpansionContains, LookupRequest, ValidateCodeRequest, ValidateCodeResponse,
    ValidationIssue,
};

/// Clauses of a value set read for one more concept visit.
const CLAUSES_PER_VISIT: usize = 8;

/// The value set a request validates codes against.
pub(super) struct Requested {
    value_set: Arc<Value>,
    /// What the version checks read of its compose: `include[].system` and
    /// `version`.
    compose: String,
    /// How many include and exclude clauses it has.
    clauses: usize,
}

impl Requested {
    pub(super) fn new(value_set: Value) -> Self {
        let includes: Vec<Value> = value_set["compose"]["include"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|clause| {
                let mut kept = serde_json::Map::new();
                for name in ["system", "version"] {
                    if let Some(value) = clause.get(name) {
                        kept.insert(name.into(), value.clone());
                    }
                }
                Value::Object(kept)
            })
            .collect();
        Self {
            clauses: ["include", "exclude"]
                .iter()
                .filter_map(|name| value_set["compose"][name].as_array())
                .map(Vec::len)
                .sum(),
            compose: json!({"include": includes}).to_string(),
            value_set: Arc::new(value_set),
        }
    }

    /// The value set with only the clauses that can hold a code of `system`:
    /// a large stored code system beside them is not expanded.
    fn narrowed(&self, system: Option<&str>) -> Arc<Value> {
        let Some(system) = system else {
            return Arc::clone(&self.value_set);
        };
        let relevant = |clause: &Value| {
            clause["valueSet"].as_array().is_some_and(|a| !a.is_empty())
                || clause["system"].as_str() == Some(system)
        };
        let mut narrowed = serde_json::Map::new();
        for (key, value) in self.value_set.as_object().into_iter().flatten() {
            if key != "compose" {
                narrowed.insert(key.clone(), value.clone());
                continue;
            }
            let mut compose = serde_json::Map::new();
            for (key, value) in value.as_object().into_iter().flatten() {
                let kept = match value {
                    Value::Array(clauses) if key == "include" || key == "exclude" => {
                        Value::Array(clauses.iter().filter(|c| relevant(c)).cloned().collect())
                    }
                    other => other.clone(),
                };
                compose.insert(key.clone(), kept);
            }
            narrowed.insert(key.clone(), Value::Object(compose));
        }
        Arc::new(Value::Object(narrowed))
    }
}

/// The codes of a value set, indexed: many codes of one request may be
/// validated against it.
pub(super) struct Members {
    codes: Arc<Vec<Code>>,
    /// Positions in `codes` by the folded spelling of the code.
    by_fold: HashMap<String, Vec<u32>>,
    /// The version of each code system, when all its codes are from one.
    versions: HashMap<String, Option<String>>,
    /// `system|version` of the clauses that pin a version nobody has.
    unknown_pins: Vec<String>,
}

impl Members {
    fn new(codes: Arc<Vec<Code>>, unknown_pins: Vec<String>) -> Self {
        let mut by_fold: HashMap<String, Vec<u32>> = HashMap::with_capacity(codes.len());
        let mut versions: HashMap<String, Option<String>> = HashMap::new();
        for (index, code) in (0u32..).zip(codes.iter()) {
            by_fold
                .entry(code_case::fold(code.code()).into_owned())
                .or_default()
                .push(index);
            match versions.get_mut(code.system()) {
                Some(version) => {
                    if version.as_deref() != code.version() {
                        *version = None;
                    }
                }
                None => {
                    versions.insert(
                        code.system().to_string(),
                        code.version().map(str::to_string),
                    );
                }
            }
        }
        Self {
            codes,
            by_fold,
            versions,
            unknown_pins,
        }
    }

    /// The members whose code is `code` in any case, of `system` when one is
    /// given.
    fn like<'m>(
        &'m self,
        system: Option<&'m str>,
        code: &str,
    ) -> impl Iterator<Item = &'m Code> + 'm {
        self.by_fold
            .get(code_case::fold(code).as_ref())
            .into_iter()
            .flatten()
            .map(|&index| &self.codes[index as usize])
            .filter(move |member| system.is_none_or(|system| member.system() == system))
    }
}

fn is_pattern(version: &str) -> bool {
    version.contains(".x") || version == "x"
}

/// What is known about one code system, whoever has it: the request, the
/// store, or both. The supplied versions come first, as for a reference
/// without a version.
struct Facts<'a, B> {
    overlay: &'a Overlay<B>,
    ctx: &'a TenantContext,
    system: &'a str,
    state: Option<Arc<UrlState>>,
}

impl<'a, B: TerminologyBackend> Facts<'a, B> {
    async fn of(
        overlay: &'a Overlay<B>,
        ctx: &'a TenantContext,
        system: &'a str,
    ) -> Result<Self, HtsError> {
        Ok(Self {
            overlay,
            ctx,
            system,
            state: overlay.url_state(ctx, system).await?,
        })
    }

    fn memory(&self) -> &[Arc<super::model::MemoryCodeSystem>] {
        self.state.as_ref().map_or(&[], |state| &state.memory)
    }

    fn memory_at(&self, version: &str) -> Option<&Arc<super::model::MemoryCodeSystem>> {
        self.memory()
            .iter()
            .find(|cs| cs.version.as_deref() == Some(version))
    }

    fn may_be_stored(&self) -> bool {
        self.state.as_ref().is_none_or(|state| state.stored)
    }

    fn charge(&self) -> Result<(), HtsError> {
        self.overlay.supplied.budget.charge(REFERENCE_WORK)
    }

    async fn stored_versions(&self) -> Result<Arc<Vec<Option<String>>>, HtsError> {
        if !self.may_be_stored() {
            return Ok(Arc::default());
        }
        self.overlay.stored_versions(self.ctx, self.system).await
    }

    /// The versions there are, the one an unversioned reference means first,
    /// as `(id, version)` rows.
    async fn versions(&self) -> Result<Vec<(String, Option<String>)>, HtsError> {
        let stored = self.stored_versions().await?;
        Ok(self
            .memory()
            .iter()
            .map(|cs| &cs.version)
            .chain(stored.iter())
            .enumerate()
            .map(|(index, version)| (index.to_string(), version.clone()))
            .collect())
    }

    async fn stored_has(&self, version: Option<&str>, code: &str) -> Result<bool, HtsError> {
        self.charge()?;
        let asked = [code.to_string()];
        Ok(!self
            .overlay
            .stored
            .concept_codes_present(self.ctx, self.system, version, &asked)
            .await?
            .present
            .is_empty())
    }

    /// Whether exactly `version` exists.
    async fn has_version(&self, version: &str) -> Result<bool, HtsError> {
        Ok(self.memory_at(version).is_some()
            || self
                .stored_versions()
                .await?
                .iter()
                .any(|stored| stored.as_deref() == Some(version)))
    }

    /// Whether exactly `version` has `code`, in whatever case the code system
    /// allows.
    async fn has_at(&self, version: &str, code: &str) -> Result<bool, HtsError> {
        if let Some(code_system) = self.memory_at(version) {
            return Ok(code_system.find(code).is_some());
        }
        Ok(self.has_version(version).await? && self.stored_has(Some(version), code).await?)
    }

    /// Whether any version has `code`.
    async fn has(&self, code: &str) -> Result<bool, HtsError> {
        if self.memory().iter().any(|cs| cs.find(code).is_some()) {
            return Ok(true);
        }
        for version in self.stored_versions().await?.iter() {
            if self.stored_has(version.as_deref(), code).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The display of `code` in `version`; without one, in the version an
    /// unversioned reference means.
    async fn display(&self, version: Option<&str>, code: &str) -> Result<Option<String>, HtsError> {
        let in_memory = match version {
            Some(version) => self.memory_at(version),
            None => self.memory().iter().find(|cs| cs.find(code).is_some()),
        };
        if let Some(code_system) = in_memory {
            return Ok(code_system
                .find(code)
                .and_then(|(index, _)| code_system.display(index))
                .map(str::to_string));
        }
        if !self.may_be_stored() {
            return Ok(None);
        }
        if let Some(version) = version
            && !self.has_version(version).await?
        {
            return Ok(None);
        }
        self.charge()?;
        let request = LookupRequest {
            system: self.system.to_string(),
            code: code.to_string(),
            version: version.map(str::to_string),
            properties: vec!["display".into()],
            ..Default::default()
        };
        match self.overlay.stored.lookup(self.ctx, request).await {
            Ok(found) => Ok(found.display),
            Err(HtsError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// How the code system writes `code`, when it writes it differently.
    async fn respelled(&self, code: &str) -> Result<Option<String>, HtsError> {
        for code_system in self.memory() {
            if let Some((index, respelled)) = code_system.find(code) {
                return Ok(respelled.then(|| code_system.code(index).to_string()));
            }
        }
        if !self.may_be_stored() {
            return Ok(None);
        }
        self.charge()?;
        let request = ValidateCodeRequest {
            system: Some(self.system.to_string()),
            code: code.to_string(),
            ..Default::default()
        };
        let stored = &*self.overlay.stored;
        match CodeSystemOperations::validate_code(stored, self.ctx, request).await {
            Ok(answer) => Ok(answer.normalized_code),
            Err(HtsError::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn flags(&self, code: &str) -> Result<ConceptExpansionFlags, HtsError> {
        self.charge()?;
        let codes = [code.to_string()];
        let flags = self
            .overlay
            .concept_expansion_flags(self.ctx, self.system, &codes)
            .await?;
        Ok(flags.get(code).copied().unwrap_or_default())
    }

    /// Whether `code`, as the code system writes it, is inactive.
    async fn inactive(&self, code: &str) -> Result<bool, HtsError> {
        if self.flags(code).await?.inactive {
            return Ok(true);
        }
        match self.respelled(code).await? {
            Some(stored) => Ok(self.flags(&stored).await?.inactive),
            None => Ok(false),
        }
    }

    /// `CodeSystem.content` of `version`, or of the version an unversioned
    /// reference means.
    async fn content(&self, version: Option<&str>) -> Result<Option<String>, HtsError> {
        let code_system = match version {
            Some(version) => self.memory_at(version),
            None => self.memory().first(),
        };
        if let Some(code_system) = code_system {
            return Ok(Some(code_system.content.clone()));
        }
        if !self.may_be_stored() {
            return Ok(self.memory().first().map(|cs| cs.content.clone()));
        }
        self.charge()?;
        Ok(self
            .overlay
            .stored
            .concept_codes_present(self.ctx, self.system, None, &[])
            .await?
            .content)
    }
}

/// The issue and the answer for a code that several code systems of the value
/// set have, when the request names none.
fn ambiguous(code: &str, value_set: &str, systems: &BTreeSet<&str>) -> ValidateCodeResponse {
    let systems: Vec<&str> = systems.iter().copied().collect();
    let issue = |fhir_code: &str, tx_code: &str, message_id: &str, text: String| ValidationIssue {
        severity: "error".into(),
        fhir_code: fhir_code.into(),
        tx_code: tx_code.into(),
        text,
        expression: Some("code".into()),
        location: Some("code".into()),
        message_id: Some(message_id.into()),
    };
    refused(
        vec![
            issue(
                "code-invalid",
                "not-in-vs",
                "None_of_the_provided_codes_are_in_the_value_set_one",
                format!("The provided code '#{code}' was not found in the value set '{value_set}'"),
            ),
            issue(
                "not-found",
                "cannot-infer",
                "Unable_to_resolve_system__value_set_has_multiple_matches",
                format!(
                    "The System URI could not be determined for the code '{code}' in the \
                     ValueSet '{value_set}': value set expansion has multiple matches: [{}]",
                    systems.join(", ")
                ),
            ),
        ],
        None,
        None,
        None,
    )
}

fn refused(
    issues: Vec<ValidationIssue>,
    display: Option<String>,
    cs_version: Option<String>,
    caused_by_unknown_system: Option<String>,
) -> ValidateCodeResponse {
    let mut texts: Vec<&str> = issues
        .iter()
        .filter(|issue| issue.severity == "error")
        .map(|issue| issue.text.as_str())
        .collect();
    texts.sort_unstable();
    ValidateCodeResponse {
        result: false,
        message: Some(texts.join("; ")),
        display,
        cs_version,
        issues,
        caused_by_unknown_system,
        ..Default::default()
    }
}

impl<B: TerminologyBackend> Overlay<B> {
    /// `ValueSetOperations::validate_code` of the overlay.
    pub(super) async fn validate_with_supplied(
        &self,
        ctx: &TenantContext,
        req: ValidateCodeRequest,
    ) -> Result<ValidateCodeResponse, HtsError> {
        let stored = &*self.stored;
        let Some(url) = req
            .url
            .clone()
            .filter(|_| self.supplied.has_code_systems())
            // Their codes come from no code system.
            .filter(|url| !crate::bcp13::is_mimetypes_valueset_url(url))
        else {
            return ValueSetOperations::validate_code(stored, ctx, req).await;
        };
        let expansion = ExpandRequest {
            default_value_set_versions: req.default_value_set_versions.clone(),
            ..Default::default()
        };
        let scope = Scope::of(&expansion, true);
        let mut memo = self.supplied.memos.of(scope.clone()).lock_owned().await;
        let name = [
            req.selected_value_set_id.as_deref(),
            Some(url.as_str()),
            req.value_set_version.as_deref(),
            req.date.as_deref(),
        ]
        .map(Option::unwrap_or_default)
        .join("\u{1}");
        let requested = match memo.requested.get(&name) {
            Some(known) => known.clone(),
            None => {
                let found = self.value_set_to_validate(ctx, &req, &url).await?;
                let found = found.map(|value_set| Arc::new(Requested::new(value_set)));
                memo.requested.insert(name.clone(), found.clone());
                found
            }
        };
        let Some(requested) = requested else {
            drop(memo);
            return ValueSetOperations::validate_code(stored, ctx, req).await;
        };
        let work = {
            let overlay = self.clone();
            let ctx = ctx.clone();
            let req = req.clone();
            move || async move {
                let mut evaluation = Evaluation::new(&overlay, &ctx, &expansion, scope, &mut memo);
                let members = overlay
                    .members(&ctx, &req, &requested, &name, &mut evaluation)
                    .await?;
                match members {
                    Some(members) => overlay
                        .answer(&ctx, &req, &url, &requested, &members)
                        .await
                        .map(Some),
                    None => Ok(None),
                }
            }
        };
        match self.on_request_thread(work).await? {
            Some(response) => Ok(response),
            None => ValueSetOperations::validate_code(stored, ctx, req).await,
        }
    }

    /// The value set `req` names, when it is a stored one, or the implicit
    /// one of a supplied code system.
    async fn value_set_to_validate(
        &self,
        ctx: &TenantContext,
        req: &ValidateCodeRequest,
        url: &str,
    ) -> Result<Option<Value>, HtsError> {
        if let Some(id) = req.selected_value_set_id.as_deref() {
            self.supplied.budget.charge_store_read()?;
            return self.stored.resource_by_id("ValueSet", id);
        }
        if url.contains("?fhir_vs") {
            return self.implicit_value_set(ctx, url).await;
        }
        let found = self
            .stored_value_set(ctx, url, req.value_set_version.as_deref())
            .await?;
        Ok(found.filter(|value_set| in_force(value_set, req.date.as_deref())))
    }

    /// The codes `req` is validated against, or `None` when the store answers
    /// for it: neither the value set nor the code needs what is supplied.
    async fn members(
        &self,
        ctx: &TenantContext,
        req: &ValidateCodeRequest,
        requested: &Requested,
        name: &str,
        evaluation: &mut Evaluation<'_, B>,
    ) -> Result<Option<Arc<Members>>, HtsError> {
        // Its clauses are read again for every code.
        self.supplied
            .budget
            .charge(requested.clauses / CLAUSES_PER_VISIT)?;
        let system = req.system.as_deref();
        let name = format!("{name}\u{1}{}", system.unwrap_or(""));
        let node = evaluation.memo.root(&name, || requested.narrowed(system));
        evaluation.explore(node).await?;
        if !evaluation.memo.touches(node) {
            // The code may still be one only the request knows about.
            let state = match system {
                Some(system) => self.url_state(ctx, system).await?,
                None => None,
            };
            let needed = state.is_some_and(|state| {
                !state.memory.is_empty()
                    && (!state.stored
                        || req
                            .version
                            .as_deref()
                            .is_some_and(|version| state.pick(Some(version)).is_some()))
            });
            if !needed {
                return Ok(None);
            }
        }
        if let Some(known) = evaluation.memo.members.get(&name) {
            return Ok(Some(Arc::clone(known)));
        }
        let (codes, _) = evaluation.codes(node, 0).await?;
        self.supplied.budget.charge(codes.len())?;
        let members = Arc::new(Members::new(codes, evaluation.memo.unknown_pins(node)));
        evaluation.memo.members.insert(name, Arc::clone(&members));
        Ok(Some(members))
    }

    /// Whether `req` is in the value set `url` with these `members`.
    async fn answer(
        &self,
        ctx: &TenantContext,
        req: &ValidateCodeRequest,
        url: &str,
        requested: &Requested,
        members: &Members,
    ) -> Result<ValidateCodeResponse, HtsError> {
        let code = req.code.as_str();
        let compose = Some(requested.compose.as_str());
        let vs_version = requested.value_set["version"].as_str();
        let exact_version = req.version.as_deref().filter(|v| !is_pattern(v));

        // The members the code can mean: as written, else as the code system
        // writes it, when that is not case sensitive.
        let like: Vec<&Code> = members.like(req.system.as_deref(), code).collect();
        self.supplied.budget.charge(1 + like.len())?;
        let mut candidates: Vec<&Code> =
            like.iter().copied().filter(|m| m.code() == code).collect();
        let mut normalized_code: Option<String> = None;
        if candidates.is_empty() && !like.is_empty() {
            let mut spelling: HashMap<&str, Option<String>> = HashMap::new();
            for member in like {
                if let Code::Supplied(code_system, index) = member {
                    if code_system
                        .find(code)
                        .is_some_and(|(found, _)| found == *index)
                    {
                        candidates.push(member);
                    }
                    continue;
                }
                if !spelling.contains_key(member.system()) {
                    let facts = Facts::of(self, ctx, member.system()).await?;
                    spelling.insert(member.system(), facts.respelled(code).await?);
                }
                if spelling[member.system()].as_deref() == Some(member.code()) {
                    candidates.push(member);
                }
            }
            normalized_code = candidates.first().map(|member| member.code().to_string());
        }

        if req.system.is_none() {
            let systems: BTreeSet<&str> = candidates.iter().map(|m| m.system()).collect();
            if systems.len() > 1 {
                let value_set = match vs_version.filter(|v| !v.is_empty()) {
                    Some(version) => format!("{url}|{version}"),
                    None => url.to_string(),
                };
                return Ok(ambiguous(code, &value_set, &systems));
            }
        }

        // Which of them it is, when the value set has the code in several
        // versions.
        let found: Option<&Code> = match (candidates.as_slice(), exact_version) {
            ([], _) => None,
            (several, Some(version)) => {
                match several.iter().find(|m| m.version() == Some(version)) {
                    Some(member) => Some(member),
                    None if several.len() > 1 => None,
                    None if include_pins_version(compose, several[0].system(), version) => None,
                    None => {
                        let only = several[0];
                        let facts = Facts::of(self, ctx, only.system()).await?;
                        (!facts.has_version(version).await?
                            || facts.has_at(version, only.code()).await?)
                            .then_some(only)
                    }
                }
            }
            ([only], None) => Some(only),
            (several, None) => {
                let named = |display: &str| {
                    several
                        .iter()
                        .find(|m| m.display().is_some_and(|d| d.eq_ignore_ascii_case(display)))
                };
                // The first of the highest version.
                let highest = || {
                    several.iter().reduce(|best, member| {
                        if member.version().unwrap_or("") > best.version().unwrap_or("") {
                            member
                        } else {
                            best
                        }
                    })
                };
                req.display.as_deref().and_then(named).or_else(highest)
            }
            .copied(),
        };

        // The version of the request, and those the value set pins, against
        // the versions there are.
        let effective_system: Option<&str> = req.system.as_deref().or(found.map(|m| m.system()));
        let facts = match effective_system {
            Some(system) => Some(Facts::of(self, ctx, system).await?),
            None => None,
        };
        let (version_loc, system_loc) = match req.input_form.as_deref() {
            Some("code") => ("version", "system"),
            Some("codeableConcept") => (
                "CodeableConcept.coding[0].version",
                "CodeableConcept.coding[0].system",
            ),
            _ => ("Coding.version", "Coding.system"),
        };
        if let Some(facts) = &facts {
            let conflict = match req.version.as_deref() {
                Some(version) => cs_version_mismatch(
                    &facts.versions().await?,
                    facts.system,
                    version,
                    compose,
                    vs_version,
                    version_loc,
                    system_loc,
                ),
                None => {
                    let pins = vs_pins_to_check(
                        facts.system,
                        compose,
                        &members.unknown_pins,
                        found.is_some(),
                    );
                    let conflict = if pins.is_empty() {
                        None
                    } else {
                        unknown_vs_pins(&facts.versions().await?, facts.system, pins, system_loc)
                    };
                    match conflict {
                        Some((mut issues, caused_by, echo)) => {
                            if found.is_none() && !facts.has(code).await? {
                                issues.insert(
                                    0,
                                    unknown_code_issue(
                                        facts.system,
                                        code,
                                        echo.as_deref(),
                                        system_loc,
                                    ),
                                );
                            }
                            Some((issues, caused_by, echo))
                        }
                        None => None,
                    }
                }
            };
            if let Some((issues, caused_by, echo_version)) = conflict {
                let display = found.and_then(Code::display).map(str::to_string);
                return Ok(refused(issues, display, echo_version, caused_by));
            }
        }

        let flags = match (found, &facts) {
            (Some(Code::Supplied(code_system, index)), _) => code_system.flags(*index),
            (Some(member), Some(facts)) => facts.flags(member.code()).await?,
            _ => ConceptExpansionFlags::default(),
        };
        // The value set selects the code and leaves it out only because it is
        // inactive.
        let without_inactive = requested.value_set["compose"]["inactive"].as_bool() == Some(false);
        let left_out_as_inactive = found.is_some() && without_inactive && flags.inactive;
        let found = found.filter(|_| !left_out_as_inactive);
        let mut entry: Option<ExpansionContains> = found.map(Code::entry);
        // The display is that of the version the request names.
        if let (Some(entry), Some(version), Some(facts)) = (&mut entry, exact_version, &facts)
            && let Some(display) = facts.display(Some(version), code).await?
        {
            entry.display = Some(display);
        }

        // Why the code is not in the value set.
        let named = facts.as_ref().filter(|_| req.system.is_some());
        let mut inactive_in_cs = false;
        let mut unknown_anywhere = false;
        let mut unknown_at_version = false;
        let mut implied_version: Option<&str> = None;
        if let (None, Some(facts)) = (&entry, named) {
            inactive_in_cs = facts.inactive(code).await?;
            unknown_anywhere = !facts.has(code).await?;
            // A request that names no version is about the one the value set
            // takes its codes of that code system from, when it is one.
            if req.version.is_none() {
                implied_version = members
                    .versions
                    .get(facts.system)
                    .and_then(|version| version.as_deref());
            }
            if let Some(version) = exact_version.or(implied_version) {
                unknown_at_version = !facts.has_at(version, code).await?;
            }
        }
        let unknown = unknown_anywhere || unknown_at_version;

        // The version the answer names.
        let mut cs_version: Option<String> = None;
        if let Some(facts) = named {
            let pinned = || match vs_all_pinned_include_versions(&requested.compose, facts.system)?
                .as_slice()
            {
                [Some(version)] if !is_pattern(version) => Some(version.clone()),
                _ => None,
            };
            cs_version = exact_version
                .map(str::to_string)
                .or_else(|| entry.as_ref().and_then(|entry| entry.version.clone()))
                .or_else(pinned)
                .or_else(|| implied_version.map(str::to_string));
            if cs_version.is_none() {
                cs_version = facts.versions().await?.into_iter().find_map(|(_, v)| v);
            }
        }
        // A code left out of the value set is not said to be of a code system
        // the request did not name.
        let facts = facts.filter(|_| req.system.is_some() || entry.is_some());
        let content = match &facts {
            Some(facts) => {
                let version = found.and_then(Code::version).or(cs_version.as_deref());
                facts.content(version).await?
            }
            None => None,
        };
        // The display to echo for a code the code system has and the value
        // set does not, or when the request gave none.
        let echo_display = match &facts {
            Some(facts) if !unknown && !(entry.is_some() && req.display.is_some()) => {
                facts.display(cs_version.as_deref(), code).await?
            }
            _ => None,
        };
        let unchecked_display = entry.is_none() && !unknown && req.display.is_some();
        let abstract_ = req.include_abstract == Some(false) && found.is_some() && flags.is_abstract;
        let inactive = found.is_some() && flags.inactive;
        let mut response = finish_validate_code_response(
            entry,
            code,
            url,
            req.display.as_deref(),
            facts.as_ref().map(|facts| facts.system),
            abstract_,
            inactive,
            vs_version,
            inactive_in_cs,
            unknown,
            unknown_at_version && !unknown_anywhere,
            cs_version.as_deref(),
            req.version.as_deref(),
            req.lenient_display_validation.unwrap_or(false),
            content.as_deref(),
            echo_display.as_deref(),
            normalized_code.as_deref(),
        )?;
        if inactive_in_cs && !left_out_as_inactive {
            forget_not_active_rule(&mut response);
        }
        if unchecked_display {
            response.display = echo_display;
        }
        Ok(response)
    }
}
