//! The backend of one request that supplies code systems.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use helios_persistence::tenant::TenantContext;
use serde_json::Value;

use super::model::MemoryCodeSystem;
use super::{Supplied, UrlState, supplement_info};
use crate::backends::{request_rows, request_scope};
use crate::error::HtsError;
use crate::traits::{
    CodeSystemOperations, ConceptDesignation, ConceptExpansionFlags, ConceptMapOperations,
    GlobalSupplements, SupplementInfo, TerminologyBackend, TerminologyCaches, TerminologyMetadata,
    ValueSetOperations,
};
use crate::types::{
    ClosureRequest, ClosureResponse, CodesPresent, ExpandRequest, ExpandResponse, LookupRequest,
    LookupResponse, MapGroupQuery, PropertyValue, ResourceIdentity, ResourceSearchQuery, StoredMap,
    StoredMapElement, SubsumesRequest, SubsumesResponse, TranslateRequest, TranslateResponse,
    ValidateCodeRequest, ValidateCodeResponse, ValidationIssue,
};

/// The most stored versions of one url read to tell which supplied versions
/// the store holds already (index rows, not resources).
const STORED_VERSIONS_READ: u32 = 1000;

/// A backend for one request: the code systems the request supplies, over
/// the stored backend `B`. See the [module documentation](super).
pub struct Overlay<B> {
    pub(super) stored: Arc<B>,
    pub(super) supplied: Arc<Supplied>,
}

impl<B> Clone for Overlay<B> {
    fn clone(&self) -> Self {
        Self {
            stored: Arc::clone(&self.stored),
            supplied: Arc::clone(&self.supplied),
        }
    }
}

impl<B: TerminologyBackend> Overlay<B> {
    /// The backend for a request that supplies `supplied`.
    pub fn new(stored: Arc<B>, supplied: Supplied) -> Self {
        Self {
            stored,
            supplied: Arc::new(supplied),
        }
    }

    /// Runs `work`, which computes over what is supplied, on a blocking
    /// thread that stops working when the request is dropped. Work that is
    /// part of an evaluation is on such a thread already.
    async fn compute<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Supplied) -> Result<T, HtsError> + Send + 'static,
    ) -> Result<T, HtsError> {
        if request_scope::on_request_thread() {
            return work(&self.supplied);
        }
        let supplied = Arc::clone(&self.supplied);
        request_scope::request_blocking(move || work(&supplied))
            .await
            .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    /// What the request has spent of its limits so far.
    #[doc(hidden)]
    pub fn usage(&self) -> super::SuppliedUsage {
        self.supplied.usage()
    }

    /// [`Self::compute`] for an evaluation, which also asks the store. The
    /// rows it reads there count towards the total of the request.
    pub(super) async fn on_request_thread<F, Fut, T>(&self, work: F) -> Result<T, HtsError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, HtsError>>,
        T: Send + 'static,
    {
        let total = request_rows::current();
        request_scope::request_blocking_on(move || request_rows::within(total, work())).await
    }

    /// One read of a stored resource made for the supplied code systems.
    pub(super) async fn stored_resources(
        &self,
        ctx: &TenantContext,
        value_set: bool,
        url: &str,
        version: Option<&str>,
        count: u32,
    ) -> Result<Vec<Value>, HtsError> {
        self.supplied.budget.charge_store_read()?;
        let query = ResourceSearchQuery {
            url: Some(url.to_string()),
            version: version.map(str::to_string),
            count: Some(count),
            ..Default::default()
        };
        if value_set {
            ValueSetOperations::search(&*self.stored, ctx, query).await
        } else {
            CodeSystemOperations::search(&*self.stored, ctx, query).await
        }
    }

    /// The versions of the code systems the store holds under `url` (`None`
    /// for one without a version), the one an unversioned reference means
    /// first. Read once for the request, from the store's index, whatever the
    /// number of versions the request supplies.
    pub(super) async fn stored_versions(
        &self,
        ctx: &TenantContext,
        url: &str,
    ) -> Result<Arc<Vec<Option<String>>>, HtsError> {
        if let Some(known) = self.supplied.known_stored_versions(url) {
            return Ok(known);
        }
        self.supplied.budget.charge_store_read()?;
        let query = ResourceSearchQuery {
            url: Some(url.to_string()),
            count: Some(STORED_VERSIONS_READ),
            summary: Some("true".into()),
            ..Default::default()
        };
        let mut versions: Vec<Option<String>> =
            CodeSystemOperations::search(&*self.stored, ctx, query)
                .await?
                .iter()
                .map(|hit| hit["version"].as_str().map(str::to_string))
                .collect();
        versions.sort_by(|a, b| b.cmp(a));
        if versions.len() > 1 {
            let preferred = self.stored.code_system_version_for_url(ctx, url).await?;
            if let Some(at) = versions.iter().position(|version| *version == preferred) {
                versions[..=at].rotate_right(1);
            }
        }
        let versions = Arc::new(versions);
        self.supplied
            .remember_stored_versions(url, Arc::clone(&versions));
        Ok(versions)
    }

    /// What `url` means for this request: `None` when the request supplies
    /// no code system with the url. Found out once for the request, also when
    /// it is that the url cannot be used.
    pub(super) async fn url_state(
        &self,
        ctx: &TenantContext,
        url: &str,
    ) -> Result<Option<Arc<UrlState>>, HtsError> {
        if !self.supplied.names(url) {
            return Ok(None);
        }
        if let Some(state) = self.supplied.known_state(url) {
            return state.map(Some);
        }
        let stored = self.stored.code_system_exists(ctx, url).await?;
        // The store answers for a url and version it holds: what the request
        // supplies under the same two is not used.
        let held = if stored {
            self.stored_versions(ctx, url).await?
        } else {
            Arc::default()
        };
        let state = {
            let url = url.to_string();
            self.compute(move |supplied| {
                let mut memory: Vec<Arc<MemoryCodeSystem>> = Vec::new();
                for candidate in supplied.versions_of(&url)? {
                    if held.contains(&candidate.version) {
                        continue;
                    }
                    request_scope::check()?;
                    memory.push(Arc::new(MemoryCodeSystem::build(Arc::clone(
                        &candidate.resource,
                    ))));
                }
                Ok(Arc::new(UrlState {
                    memory,
                    stored,
                    stored_versions: held.to_vec(),
                }))
            })
            .await
        };
        self.supplied.remember(url, state.clone());
        state.map(Some)
    }

    /// The supplied code system a reference to `url` and `version` means,
    /// when it is one that is used from memory.
    ///
    /// # Errors
    ///
    /// [`HtsError::UnknownModifier`] when that code system carries a
    /// modifier extension or implicit rules the server does not understand.
    pub(super) async fn memory(
        &self,
        ctx: &TenantContext,
        url: &str,
        version: Option<&str>,
    ) -> Result<Option<Arc<MemoryCodeSystem>>, HtsError> {
        let Some(state) = self.url_state(ctx, url).await? else {
            return Ok(None);
        };
        usable(state.pick(version))
    }

    /// The supplied code system that a clause of a value set on `url` (and
    /// `version`) reads; see [`UrlState::pick_for_clause`].
    pub(super) async fn memory_for_clause(
        &self,
        ctx: &TenantContext,
        url: &str,
        version: Option<&str>,
    ) -> Result<Option<Arc<MemoryCodeSystem>>, HtsError> {
        match self.url_state(ctx, url).await? {
            Some(state) => usable(state.pick_for_clause(version)),
            None => Ok(None),
        }
    }

    /// The usable supplied versions of `url` and whether the store has the
    /// url too, for the reads that are not about one version.
    async fn all_versions(
        &self,
        ctx: &TenantContext,
        url: &str,
    ) -> Result<(Vec<Arc<MemoryCodeSystem>>, bool), HtsError> {
        Ok(match self.url_state(ctx, url).await? {
            None => (Vec::new(), true),
            Some(state) => (
                state
                    .memory
                    .iter()
                    .filter(|cs| cs.refusal.is_none())
                    .cloned()
                    .collect(),
                state.stored || state.memory.is_empty(),
            ),
        })
    }

    /// The supplied supplement used from memory for `url`, if any.
    async fn memory_supplement(
        &self,
        ctx: &TenantContext,
        url: &str,
    ) -> Result<Option<Arc<MemoryCodeSystem>>, HtsError> {
        if !self.supplied.has_supplements() {
            return Ok(None);
        }
        if let Some(state) = self.supplied.supplement_state(url) {
            return Ok(state);
        }
        let state = match self.supplied.supplement(url) {
            None => None,
            Some(candidate) => {
                if self
                    .stored_versions(ctx, url)
                    .await?
                    .contains(&candidate.version)
                {
                    None
                } else {
                    let resource = Arc::clone(&candidate.resource);
                    let build = move |_: &Supplied| Ok(MemoryCodeSystem::build(resource));
                    Some(Arc::new(self.compute(build).await?))
                }
            }
        };
        self.supplied.remember_supplement(url, state.clone());
        Ok(state)
    }

    /// `urls` split into the supplied supplements used from memory and the
    /// urls the store answers for.
    async fn split_supplements(
        &self,
        ctx: &TenantContext,
        urls: &[String],
    ) -> Result<(Vec<Arc<MemoryCodeSystem>>, Vec<String>), HtsError> {
        let mut memory = Vec::new();
        let mut stored = Vec::new();
        for url in urls {
            match self.memory_supplement(ctx, url).await? {
                Some(supplement) => memory.push(supplement),
                None => stored.push(url.clone()),
            }
        }
        Ok((memory, stored))
    }

    /// What the supplied supplement `supplement` supplements. Found out once
    /// for the request.
    async fn memory_supplement_info(
        &self,
        ctx: &TenantContext,
        supplement: &MemoryCodeSystem,
    ) -> Result<Option<SupplementInfo>, HtsError> {
        if let Some(known) = self.supplied.supplement_info(&supplement.url) {
            return known;
        }
        let info = self.find_supplement_info(ctx, supplement).await;
        self.supplied
            .remember_supplement_info(&supplement.url, info.clone());
        info
    }

    async fn find_supplement_info(
        &self,
        ctx: &TenantContext,
        supplement: &MemoryCodeSystem,
    ) -> Result<Option<SupplementInfo>, HtsError> {
        if let Some(refusal) = &supplement.refusal {
            return Err(refusal.clone().into());
        }
        let Some(candidate) = self.supplied.supplement(&supplement.url) else {
            return Ok(None);
        };
        let Some(info) = supplement_info(candidate) else {
            return Ok(None);
        };
        // A supplement has the case sensitivity of its code system; one that
        // states another is not usable. Only looked at when it states one.
        let Some(states) = supplement.resource["caseSensitive"].as_bool() else {
            return Ok(Some(info));
        };
        let target = info.target_url.clone();
        let target_states = match self
            .memory(ctx, &target, info.target_version.as_deref())
            .await?
        {
            Some(code_system) => Some(code_system.resource["caseSensitive"].as_bool()),
            None => self
                .stored_resources(ctx, false, &target, info.target_version.as_deref(), 1)
                .await?
                .first()
                .map(|cs| cs["caseSensitive"].as_bool()),
        };
        Ok(Some(match target_states {
            Some(code_system_states) => info.with_case_sensitivity(
                Some(states),
                crate::backends::code_case::stated_or_known(&target, code_system_states),
            ),
            None => info,
        }))
    }

    /// The answer for a code system the request supplies, but not in the
    /// version asked for, and that the store does not have at all.
    fn unknown_version(
        state: &UrlState,
        system: &str,
        version: &str,
        req: &ValidateCodeRequest,
    ) -> ValidateCodeResponse {
        let system_loc = match req.input_form.as_deref() {
            Some("code") => "system",
            Some("codeableConcept") => "CodeableConcept.coding[0].system",
            _ => "Coding.system",
        };
        let mut versions: Vec<&str> = state
            .memory
            .iter()
            .filter_map(|cs| cs.version.as_deref())
            .collect();
        versions.sort_unstable();
        let valid = match versions.as_slice() {
            [] => String::new(),
            [only] => (*only).to_string(),
            [rest @ .., last] => format!("{} or {last}", rest.join(", ")),
        };
        let text = format!(
            "A definition for CodeSystem '{system}' version '{version}' could not be found, \
             so the code cannot be validated. Valid versions: {valid}"
        );
        ValidateCodeResponse {
            result: false,
            message: Some(text.clone()),
            system: Some(system.to_string()),
            cs_version: state.memory.first().and_then(|cs| cs.version.clone()),
            issues: vec![ValidationIssue {
                severity: "error".into(),
                fhir_code: "not-found".into(),
                tx_code: "not-found".into(),
                text,
                expression: Some(system_loc.into()),
                location: Some(system_loc.into()),
                message_id: Some("UNKNOWN_CODESYSTEM_VERSION".into()),
            }],
            caused_by_unknown_system: Some(format!("{system}|{version}")),
            ..Default::default()
        }
    }
}

fn usable(
    code_system: Option<&Arc<MemoryCodeSystem>>,
) -> Result<Option<Arc<MemoryCodeSystem>>, HtsError> {
    match code_system {
        Some(code_system) => match &code_system.refusal {
            Some(refusal) => Err(refusal.clone().into()),
            None => Ok(Some(Arc::clone(code_system))),
        },
        None => Ok(None),
    }
}

fn merge<V>(into: &mut HashMap<String, Vec<V>>, from: HashMap<String, Vec<V>>) {
    for (code, values) in from {
        into.entry(code).or_default().extend(values);
    }
}

#[async_trait]
impl<B: TerminologyBackend> CodeSystemOperations for Overlay<B> {
    async fn lookup(
        &self,
        ctx: &TenantContext,
        req: LookupRequest,
    ) -> Result<LookupResponse, HtsError> {
        // An instance operation names the stored resource.
        if req.selected_code_system_id.is_none() && req.expression.is_none() {
            if let Some(code_system) = self
                .memory(ctx, &req.system, req.version.as_deref())
                .await?
            {
                let work = move |supplied: &Supplied| code_system.lookup(&req, &supplied.budget);
                return self.compute(work).await;
            }
        }
        self.stored.lookup(ctx, req).await
    }

    async fn validate_code(
        &self,
        ctx: &TenantContext,
        req: ValidateCodeRequest,
    ) -> Result<ValidateCodeResponse, HtsError> {
        if let Some(system) = req.system.as_deref() {
            if let Some(code_system) = self.memory(ctx, system, req.version.as_deref()).await? {
                return Ok(code_system.validate(&req));
            }
            if let Some(state) = self.url_state(ctx, system).await?
                && !state.stored
                && !state.memory.is_empty()
                && let Some(version) = req.version.as_deref()
            {
                return Ok(Self::unknown_version(&state, system, version, &req));
            }
        }
        CodeSystemOperations::validate_code(&*self.stored, ctx, req).await
    }

    async fn search(
        &self,
        ctx: &TenantContext,
        query: ResourceSearchQuery,
    ) -> Result<Vec<Value>, HtsError> {
        let plain = query.name.is_none()
            && query.title.is_none()
            && query.status.is_none()
            && query.summary.as_deref() != Some("true");
        let Some(url) = query.url.as_deref().filter(|_| plain) else {
            return CodeSystemOperations::search(&*self.stored, ctx, query).await;
        };
        let (mut memory, mut stored) = self.all_versions(ctx, url).await?;
        if memory.is_empty() {
            // The url may be that of a supplement the request supplies: its
            // resource says what its properties are.
            match self.memory_supplement(ctx, url).await? {
                Some(supplement) if supplement.refusal.is_none() => {
                    memory.push(supplement);
                    stored = true;
                }
                _ => return CodeSystemOperations::search(&*self.stored, ctx, query).await,
            }
        }
        // The supplied versions first, highest first: the first hit is the
        // code system an unversioned reference means.
        let mut hits: Vec<Value> = memory
            .iter()
            .filter(|cs| {
                query
                    .version
                    .as_deref()
                    .is_none_or(|v| cs.version.as_deref() == Some(v))
            })
            .map(|cs| cs.header.clone())
            .collect();
        let limit = query.count.unwrap_or(20) as usize;
        if stored && hits.len() < limit {
            hits.extend(CodeSystemOperations::search(&*self.stored, ctx, query).await?);
        }
        hits.truncate(limit);
        Ok(hits)
    }

    async fn count(
        &self,
        ctx: &TenantContext,
        query: ResourceSearchQuery,
    ) -> Result<u64, HtsError> {
        CodeSystemOperations::count(&*self.stored, ctx, query).await
    }

    async fn subsumes(
        &self,
        ctx: &TenantContext,
        req: SubsumesRequest,
    ) -> Result<SubsumesResponse, HtsError> {
        match self
            .memory(ctx, &req.system, req.version.as_deref())
            .await?
        {
            Some(code_system) => {
                self.compute(move |supplied| {
                    code_system.subsumes(&req.code_a, &req.code_b, &supplied.budget)
                })
                .await
            }
            None => self.stored.subsumes(ctx, req).await,
        }
    }

    async fn code_system_version_for_url(
        &self,
        ctx: &TenantContext,
        url: &str,
    ) -> Result<Option<String>, HtsError> {
        match self.memory(ctx, url, None).await? {
            Some(code_system) => Ok(code_system.version.clone()),
            None => self.stored.code_system_version_for_url(ctx, url).await,
        }
    }

    async fn code_system_exists(&self, ctx: &TenantContext, url: &str) -> Result<bool, HtsError> {
        match self.url_state(ctx, url).await? {
            Some(state) if !state.memory.is_empty() => Ok(true),
            Some(state) => Ok(state.stored),
            None => self.stored.code_system_exists(ctx, url).await,
        }
    }

    /// The reserved code spaces of a stored code system. A code system that
    /// comes with the request reserves nothing here: the expressions of its
    /// `codesystem-reservedCodeSpace` extensions are the caller's, and are
    /// not run.
    async fn reserved_code_spaces(
        &self,
        ctx: &TenantContext,
        url: &str,
        version: Option<&str>,
    ) -> Result<Option<Arc<crate::traits::ReservedCodeSpaces>>, HtsError> {
        match self.memory(ctx, url, version).await? {
            Some(_) => Ok(None),
            None => self.stored.reserved_code_spaces(ctx, url, version).await,
        }
    }

    fn supplied_with_request(&self, url: &str) -> bool {
        self.supplied
            .state(url)
            .is_some_and(|state| !state.memory.is_empty())
            || matches!(self.supplied.supplement_state(url), Some(Some(_)))
    }

    async fn code_system_language(
        &self,
        ctx: &TenantContext,
        url: &str,
    ) -> Result<Option<String>, HtsError> {
        match self.memory(ctx, url, None).await? {
            Some(code_system) => Ok(code_system.language.clone()),
            None => self.stored.code_system_language(ctx, url).await,
        }
    }

    async fn code_system_is_hierarchical(
        &self,
        ctx: &TenantContext,
        url: &str,
        version: Option<&str>,
    ) -> Result<bool, HtsError> {
        if version.is_some() {
            return match self.memory(ctx, url, version).await? {
                Some(code_system) => Ok(code_system.is_hierarchical()),
                None => {
                    self.stored
                        .code_system_is_hierarchical(ctx, url, version)
                        .await
                }
            };
        }
        // Without a version any version of the url qualifies, as in the store.
        let (memory, stored) = self.all_versions(ctx, url).await?;
        if memory.iter().any(|cs| cs.is_hierarchical()) {
            return Ok(true);
        }
        if !stored {
            return Ok(false);
        }
        self.stored
            .code_system_is_hierarchical(ctx, url, None)
            .await
    }

    async fn concept_designations(
        &self,
        ctx: &TenantContext,
        system_url: &str,
        codes: &[String],
    ) -> Result<HashMap<String, Vec<ConceptDesignation>>, HtsError> {
        let (memory, stored) = self.all_versions(ctx, system_url).await?;
        let mut out = {
            let codes = codes.to_vec();
            self.compute(move |supplied| {
                let mut out = HashMap::new();
                for code_system in &memory {
                    code_system.designations(&codes, &supplied.budget, &mut out)?;
                }
                Ok(out)
            })
            .await?
        };
        if stored {
            merge(
                &mut out,
                self.stored
                    .concept_designations(ctx, system_url, codes)
                    .await?,
            );
        }
        Ok(out)
    }

    async fn concept_property_values(
        &self,
        ctx: &TenantContext,
        system_url: &str,
        codes: &[String],
        properties: &[String],
    ) -> Result<HashMap<String, Vec<PropertyValue>>, HtsError> {
        let (memory, stored) = self.all_versions(ctx, system_url).await?;
        let mut out = {
            let (codes, properties) = (codes.to_vec(), properties.to_vec());
            self.compute(move |supplied| {
                let mut out = HashMap::new();
                for code_system in &memory {
                    code_system.property_values(&codes, &properties, &supplied.budget, &mut out)?;
                }
                Ok(out)
            })
            .await?
        };
        if stored {
            merge(
                &mut out,
                self.stored
                    .concept_property_values(ctx, system_url, codes, properties)
                    .await?,
            );
        }
        Ok(out)
    }

    async fn supplements_with_properties(
        &self,
        ctx: &TenantContext,
        urls: &[String],
    ) -> Result<Vec<String>, HtsError> {
        self.stored.supplements_with_properties(ctx, urls).await
    }

    async fn codes_filtered_by_supplements(
        &self,
        ctx: &TenantContext,
        system_url: &str,
        version: Option<&str>,
        filter: &serde_json::Value,
        use_supplements: &[String],
    ) -> Result<Option<Vec<String>>, HtsError> {
        self.stored
            .codes_filtered_by_supplements(ctx, system_url, version, filter, use_supplements)
            .await
    }

    async fn concept_codes_present(
        &self,
        ctx: &TenantContext,
        system_url: &str,
        version: Option<&str>,
        codes: &[String],
    ) -> Result<CodesPresent, HtsError> {
        match self.memory(ctx, system_url, version).await? {
            Some(code_system) => {
                let codes = codes.to_vec();
                self.compute(move |supplied| code_system.codes_present(&codes, &supplied.budget))
                    .await
            }
            None => {
                self.stored
                    .concept_codes_present(ctx, system_url, version, codes)
                    .await
            }
        }
    }

    async fn concept_expansion_flags(
        &self,
        ctx: &TenantContext,
        system_url: &str,
        codes: &[String],
    ) -> Result<HashMap<String, ConceptExpansionFlags>, HtsError> {
        let (memory, stored) = self.all_versions(ctx, system_url).await?;
        let mut out = if stored {
            self.stored
                .concept_expansion_flags(ctx, system_url, codes)
                .await?
        } else {
            HashMap::new()
        };
        let codes = codes.to_vec();
        self.compute(move |supplied| {
            for code_system in &memory {
                code_system.expansion_flags(&codes, &supplied.budget, &mut out)?;
            }
            Ok(out)
        })
        .await
    }

    async fn refused_resources(
        &self,
        ctx: &TenantContext,
    ) -> Result<Arc<crate::modifiers::RefusedIndex>, HtsError> {
        self.stored.refused_resources(ctx).await
    }

    async fn value_set_references(
        &self,
        ctx: &TenantContext,
        urls: &[String],
    ) -> Result<HashMap<String, Vec<String>>, HtsError> {
        self.stored.value_set_references(ctx, urls).await
    }

    async fn supplement_target(
        &self,
        ctx: &TenantContext,
        supplement_url: &str,
    ) -> Result<Option<SupplementInfo>, HtsError> {
        match self.memory_supplement(ctx, supplement_url).await? {
            Some(supplement) => self.memory_supplement_info(ctx, &supplement).await,
            None => self.stored.supplement_target(ctx, supplement_url).await,
        }
    }

    async fn global_supplements(&self, ctx: &TenantContext) -> Result<GlobalSupplements, HtsError> {
        let stored = self.stored.global_supplements(ctx).await?;
        let supplied = self.supplied.global_supplements();
        if supplied.is_empty() {
            return Ok(stored);
        }
        let mut all: Vec<SupplementInfo> = Vec::new();
        let mut replaced: Vec<String> = Vec::new();
        for url in supplied {
            if let Some(supplement) = self.memory_supplement(ctx, url).await?
                && let Some(info) = self.memory_supplement_info(ctx, &supplement).await?
            {
                replaced.push(url.clone());
                all.push(info);
            }
        }
        if all.is_empty() {
            return Ok(stored);
        }
        all.extend(
            stored
                .iter()
                .filter(|info| !replaced.iter().any(|url| url == info.supplement_url()))
                .cloned(),
        );
        Ok(Arc::new(all))
    }

    async fn supplement_designations(
        &self,
        ctx: &TenantContext,
        supplement_urls: &[String],
        codes: &[String],
    ) -> Result<HashMap<String, Vec<ConceptDesignation>>, HtsError> {
        let (memory, stored) = self.split_supplements(ctx, supplement_urls).await?;
        let mut out = if stored.is_empty() {
            HashMap::new()
        } else {
            self.stored
                .supplement_designations(ctx, &stored, codes)
                .await?
        };
        let codes = codes.to_vec();
        self.compute(move |supplied| {
            for supplement in &memory {
                supplement.supplement_designations(&codes, &supplied.budget, &mut out)?;
            }
            Ok(out)
        })
        .await
    }

    async fn supplement_property_values(
        &self,
        ctx: &TenantContext,
        supplement_urls: &[String],
        codes: &[String],
        properties: &[String],
    ) -> Result<HashMap<String, Vec<PropertyValue>>, HtsError> {
        let (memory, stored) = self.split_supplements(ctx, supplement_urls).await?;
        let mut out = if stored.is_empty() {
            HashMap::new()
        } else {
            self.stored
                .supplement_property_values(ctx, &stored, codes, properties)
                .await?
        };
        // An empty list asks for every property, as in the store.
        let properties = if properties.is_empty() {
            vec![String::from("*")]
        } else {
            properties.to_vec()
        };
        let codes = codes.to_vec();
        self.compute(move |supplied| {
            for supplement in &memory {
                supplement.property_values(&codes, &properties, &supplied.budget, &mut out)?;
            }
            Ok(out)
        })
        .await
    }

    async fn concept_resource_entries(
        &self,
        ctx: &TenantContext,
        system_url: &str,
        codes: &[String],
    ) -> Result<HashMap<String, Value>, HtsError> {
        match self.memory(ctx, system_url, None).await? {
            Some(code_system) => {
                let codes = codes.to_vec();
                self.compute(move |supplied| {
                    let mut out = HashMap::new();
                    code_system.resource_entries(&codes, &supplied.budget, &mut out)?;
                    Ok(out)
                })
                .await
            }
            None => {
                self.stored
                    .concept_resource_entries(ctx, system_url, codes)
                    .await
            }
        }
    }

    async fn supplement_concept_entries(
        &self,
        ctx: &TenantContext,
        supplement_urls: &[String],
        codes: &[String],
    ) -> Result<HashMap<String, Vec<Value>>, HtsError> {
        let (memory, stored) = self.split_supplements(ctx, supplement_urls).await?;
        let mut out = if stored.is_empty() {
            HashMap::new()
        } else {
            self.stored
                .supplement_concept_entries(ctx, &stored, codes)
                .await?
        };
        let codes = codes.to_vec();
        self.compute(move |supplied| {
            for supplement in &memory {
                let mut local = HashMap::new();
                supplement.resource_entries(&codes, &supplied.budget, &mut local)?;
                for (code, entry) in local {
                    out.entry(code).or_default().push(entry);
                }
            }
            Ok(out)
        })
        .await
    }
}

#[async_trait]
impl<B: TerminologyBackend> ValueSetOperations for Overlay<B> {
    async fn search(
        &self,
        ctx: &TenantContext,
        query: ResourceSearchQuery,
    ) -> Result<Vec<Value>, HtsError> {
        ValueSetOperations::search(&*self.stored, ctx, query).await
    }

    async fn count(
        &self,
        ctx: &TenantContext,
        query: ResourceSearchQuery,
    ) -> Result<u64, HtsError> {
        ValueSetOperations::count(&*self.stored, ctx, query).await
    }

    async fn expand(
        &self,
        ctx: &TenantContext,
        req: ExpandRequest,
    ) -> Result<ExpandResponse, HtsError> {
        self.expand_with_supplied(ctx, req).await
    }

    async fn value_set_version_for_url(
        &self,
        ctx: &TenantContext,
        url: &str,
    ) -> Result<Option<String>, HtsError> {
        self.stored.value_set_version_for_url(ctx, url).await
    }

    async fn validate_code(
        &self,
        ctx: &TenantContext,
        req: ValidateCodeRequest,
    ) -> Result<ValidateCodeResponse, HtsError> {
        self.validate_with_supplied(ctx, req).await
    }
}

#[async_trait]
impl<B: TerminologyBackend> ConceptMapOperations for Overlay<B> {
    async fn search(
        &self,
        ctx: &TenantContext,
        query: ResourceSearchQuery,
    ) -> Result<Vec<Value>, HtsError> {
        ConceptMapOperations::search(&*self.stored, ctx, query).await
    }

    async fn count(
        &self,
        ctx: &TenantContext,
        query: ResourceSearchQuery,
    ) -> Result<u64, HtsError> {
        ConceptMapOperations::count(&*self.stored, ctx, query).await
    }

    async fn translate(
        &self,
        ctx: &TenantContext,
        req: TranslateRequest,
    ) -> Result<TranslateResponse, HtsError> {
        self.stored.translate(ctx, req).await
    }

    async fn translate_all(
        &self,
        ctx: &TenantContext,
        requests: Vec<TranslateRequest>,
    ) -> Result<Vec<TranslateResponse>, HtsError> {
        self.stored.translate_all(ctx, requests).await
    }

    async fn value_sets_resolvable(
        &self,
        ctx: &TenantContext,
        urls: &[String],
    ) -> Result<Vec<String>, HtsError> {
        self.stored.value_sets_resolvable(ctx, urls).await
    }

    async fn translate_maps(
        &self,
        ctx: &TenantContext,
        query: MapGroupQuery,
    ) -> Result<Vec<StoredMap>, HtsError> {
        self.stored.translate_maps(ctx, query).await
    }

    async fn translate_elements(
        &self,
        ctx: &TenantContext,
        system: &str,
        code: &str,
        reverse: bool,
        map_id: Option<&str>,
    ) -> Result<Vec<StoredMapElement>, HtsError> {
        self.stored
            .translate_elements(ctx, system, code, reverse, map_id)
            .await
    }

    async fn closure(
        &self,
        ctx: &TenantContext,
        req: ClosureRequest,
    ) -> Result<ClosureResponse, HtsError> {
        self.stored.closure(ctx, req).await
    }
}

impl<B: TerminologyBackend> TerminologyMetadata for Overlay<B> {
    fn backend_name(&self) -> &'static str {
        self.stored.backend_name()
    }

    fn supported_systems(&self) -> Vec<String> {
        self.stored.supported_systems()
    }

    fn supports_subsumption(&self) -> bool {
        self.stored.supports_subsumption()
    }

    fn resource_url_by_id(&self, resource_type: &str, id: &str) -> Option<String> {
        self.stored.resource_url_by_id(resource_type, id)
    }

    fn resource_by_id(&self, resource_type: &str, id: &str) -> Result<Option<Value>, HtsError> {
        self.stored.resource_by_id(resource_type, id)
    }

    fn resource_identity_by_id(
        &self,
        resource_type: &str,
        id: &str,
    ) -> Result<Option<ResourceIdentity>, HtsError> {
        self.stored.resource_identity_by_id(resource_type, id)
    }
}

impl<B: TerminologyBackend> TerminologyCaches for Overlay<B> {
    /// The overlay keeps nothing beyond its request; the stored backend's
    /// caches are its own.
    fn invalidate_caches(&self) {
        self.stored.invalidate_caches();
    }
}
