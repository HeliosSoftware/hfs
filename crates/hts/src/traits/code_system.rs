//! Trait definition for FHIR CodeSystem operations.
//!
//! Backends implement [`CodeSystemOperations`] to provide concept lookup,
//! code validation, and subsumption testing over their stored code systems.
#![allow(dead_code)]

use async_trait::async_trait;
use helios_persistence::tenant::TenantContext;

use crate::error::HtsError;
use crate::types::{
    LookupRequest, LookupResponse, PropertyValue, ResourceSearchQuery, SubsumesRequest,
    SubsumesResponse, ValidateCodeRequest, ValidateCodeResponse,
};

/// Operations on FHIR CodeSystem resources.
///
/// Backends implement this trait to provide `$lookup`, `$validate-code`,
/// and `$subsumes` over their stored code systems.
#[async_trait]
pub trait CodeSystemOperations: Send + Sync {
    /// Look up a concept by code within a named code system.
    ///
    /// Returns the concept display, properties, and designations.
    /// Returns [`HtsError::NotFound`] if the code system or code does not exist.
    async fn lookup(
        &self,
        ctx: &TenantContext,
        req: LookupRequest,
    ) -> Result<LookupResponse, HtsError>;

    /// Check whether a code is valid in a code system.
    ///
    /// Returns `result = true` with display on success, or `result = false`
    /// with a diagnostic message when the code is absent.
    async fn validate_code(
        &self,
        ctx: &TenantContext,
        req: ValidateCodeRequest,
    ) -> Result<ValidateCodeResponse, HtsError>;

    /// Search for CodeSystem resources matching the given query parameters.
    ///
    /// Returns a list of FHIR CodeSystem JSON values (full resource if available,
    /// otherwise a minimal synthetic resource built from the stored columns).
    /// Returns an empty `Vec` when no resources match.
    async fn search(
        &self,
        ctx: &TenantContext,
        query: ResourceSearchQuery,
    ) -> Result<Vec<serde_json::Value>, HtsError>;

    /// Count the CodeSystem resources matching `query`, ignoring `_count` and
    /// `_offset`. Used for `Bundle.total` and `_summary=count`.
    async fn count(&self, ctx: &TenantContext, query: ResourceSearchQuery)
    -> Result<u64, HtsError>;

    /// Test the subsumption relationship between two codes.
    ///
    /// Returns one of: `equivalent`, `subsumes`, `subsumed-by`, `not-subsumed`.
    /// Returns [`HtsError::NotSupported`] if the backend does not implement
    /// hierarchy navigation (e.g., when hierarchy data was not imported).
    async fn subsumes(
        &self,
        ctx: &TenantContext,
        req: SubsumesRequest,
    ) -> Result<SubsumesResponse, HtsError>;

    /// Return the stored `version` value for the CodeSystem with the given URL.
    ///
    /// Used by `$expand` to populate `expansion.parameter[].used-codesystem`
    /// entries with the canonical `<url>|<version>` form. Returns `Ok(None)`
    /// when the system is unknown or carries no version.
    async fn code_system_version_for_url(
        &self,
        ctx: &TenantContext,
        url: &str,
    ) -> Result<Option<String>, HtsError>;

    /// Cheap existence check for a CodeSystem by canonical URL.
    ///
    /// Hot-path helper for `$validate-code`: previously this fact was
    /// derived from a `search(url=Some(url), count=Some(1))` call which
    /// pulls the entire `resource_json` blob (multi-MB for SNOMED/LOINC)
    /// just to read `.is_empty()`. The default implementation preserves
    /// that legacy behaviour so backends that do not override the method
    /// keep working; high-throughput backends should override with a
    /// `SELECT EXISTS(...)` query and a per-instance cache (see the SQLite
    /// implementation).
    async fn code_system_exists(&self, ctx: &TenantContext, url: &str) -> Result<bool, HtsError> {
        let hits = self
            .search(
                ctx,
                ResourceSearchQuery {
                    url: Some(url.to_string()),
                    count: Some(1),
                    ..Default::default()
                },
            )
            .await?;
        Ok(!hits.is_empty())
    }

    /// True when the code system `url` is one the request supplies
    /// (`tx-resource`) and this backend answers for from the request, not
    /// from the store. Only the backend of such a request
    /// ([`crate::backends::supplied::Overlay`]) ever says so, and only once
    /// it has been asked about the code system ([`Self::code_system_exists`]).
    ///
    /// For the places that word an answer differently for a code system the
    /// server does not hold itself.
    fn supplied_with_request(&self, _url: &str) -> bool {
        false
    }

    /// Return the stored `language` value for the CodeSystem with the given URL.
    ///
    /// Hot-path helper for `$lookup`: previously this fact was extracted via a
    /// full `search()` call that read and parsed the entire `resource_json`
    /// blob (multi-MB for SNOMED/LOINC). This method runs a single
    /// `json_extract(resource_json, '$.language')` query and the result is
    /// memoised in a process-wide cache that is invalidated whenever the
    /// `code_systems` table is written. Returns `Ok(None)` when the system
    /// is unknown or carries no `language` field.
    async fn code_system_language(
        &self,
        ctx: &TenantContext,
        url: &str,
    ) -> Result<Option<String>, HtsError> {
        let _ = (ctx, url);
        Ok(None)
    }

    /// The code spaces the code system `url` reserves for users to define
    /// their own codes (`codesystem-reservedCodeSpace`), read from the
    /// version `version`, or from the version the server prefers when none
    /// is given.
    ///
    /// `Ok(None)` when no such code system is stored. Called for a code the
    /// code system does not define, and by `$expand` for the code systems a
    /// value set includes, so backends read only the parts of the resource
    /// that are needed and remember the answer until the next write. The
    /// default implementation returns `Ok(None)`: a backend that does not
    /// implement it has no reserved code spaces.
    async fn reserved_code_spaces(
        &self,
        ctx: &TenantContext,
        url: &str,
        version: Option<&str>,
    ) -> Result<Option<std::sync::Arc<super::ReservedCodeSpaces>>, HtsError> {
        let _ = (ctx, url, version);
        Ok(None)
    }

    /// Return `true` when the CodeSystem at `url` (optionally pinned to
    /// `version`) declares `hierarchyMeaning = "is-a"` AND actually carries
    /// parent/child edges.
    ///
    /// Drives `$expand`'s default-nesting decision: when a request omits both
    /// `excludeNested` and `hierarchical`, the FHIR default is a tree-shaped
    /// expansion mirroring the CodeSystem's is-a hierarchy (tx.fhir.org
    /// behaviour, pinned by the IG `version/vs-expand-versionless` fixture).
    /// We only auto-nest for genuine is-a hierarchies; code systems whose
    /// nesting means something else (`grouped-by`, `part-of`, or an absent
    /// `hierarchyMeaning`) stay flat. Returns `Ok(false)` for unknown systems.
    /// The default implementation returns `Ok(false)` so backends that don't
    /// model hierarchy degrade to flat expansions.
    async fn code_system_is_hierarchical(
        &self,
        ctx: &TenantContext,
        url: &str,
        version: Option<&str>,
    ) -> Result<bool, HtsError> {
        let _ = (ctx, url, version);
        Ok(false)
    }

    /// Batch-fetch designations for a list of concept codes in the given
    /// CodeSystem URL. Returns a map from code → list of designations. Codes
    /// with no designations may be omitted from the result. Used by `$expand`
    /// to populate `expansion.contains[].designation` when the caller asks
    /// for `includeDesignations=true`.
    async fn concept_designations(
        &self,
        ctx: &TenantContext,
        system_url: &str,
        codes: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<ConceptDesignation>>, HtsError>;

    /// Batch-fetch values of named properties for a list of concept codes.
    /// Used by `$expand` to populate `expansion.contains[].property[]` when
    /// the caller passed a `property` parameter naming which properties to
    /// surface. Returns typed properties grouped by concept code.
    async fn concept_property_values(
        &self,
        ctx: &TenantContext,
        system_url: &str,
        codes: &[String],
        properties: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<PropertyValue>>, HtsError>;

    /// Which of `codes` the CodeSystem at `system_url` lists, in a fixed
    /// number of statements whatever the number of codes: one resolves the
    /// code system (the version asked for, or the one an unversioned
    /// reference means), one reads the codes, and, when a code is not there
    /// as written and the code system is not case sensitive, one more looks
    /// for the missing codes in another case. A code that is listed in
    /// another case is returned as it was asked.
    ///
    /// `$translate` checks the targets of its matches with this. It says
    /// what the stored concepts are and nothing about codes a code system
    /// accepts without listing them (a grammar), so a caller confirms a code
    /// that is not listed with [`Self::validate_code`] before it calls the
    /// code invalid.
    async fn concept_codes_present(
        &self,
        ctx: &TenantContext,
        system_url: &str,
        version: Option<&str>,
        codes: &[String],
    ) -> Result<crate::types::CodesPresent, HtsError>;

    /// Those of the supplements `urls` whose properties compose filters read
    /// when a request or a value set asks for them: the stored ones that
    /// declare properties.
    async fn supplements_with_properties(
        &self,
        _ctx: &TenantContext,
        _urls: &[String],
    ) -> Result<Vec<String>, HtsError> {
        Ok(Vec::new())
    }

    /// The codes for which a stored supplement of the code system
    /// `system_url`, in `version`, has a value of its own that passes the
    /// compose `filter` (for `!=`, `not-in` and `exists` = `false`: one that
    /// a concept it selects may not have). The supplements are the global
    /// ones and those of `use_supplements` that declare the property; `None`
    /// when there are none. The code system need not be stored.
    async fn codes_filtered_by_supplements(
        &self,
        _ctx: &TenantContext,
        _system_url: &str,
        _version: Option<&str>,
        _filter: &serde_json::Value,
        _use_supplements: &[String],
    ) -> Result<Option<Vec<String>>, HtsError> {
        Ok(None)
    }

    /// Look up the `(is_abstract, inactive)` flags for a batch of concept codes
    /// in the given CodeSystem URL.
    ///
    /// Used by `$expand` to populate `expansion.contains[].abstract` (driven
    /// by the FHIR `notSelectable` concept-property) and
    /// `expansion.contains[].inactive` (driven by the `status` property having
    /// the value `retired` or `inactive`). Note that `deprecated` codes are
    /// NOT inactive — per the FHIR concept-properties IG they're discouraged
    /// but still selectable.
    ///
    /// Returns a map from code → flags. Codes with neither flag set may be
    /// omitted from the result.
    async fn concept_expansion_flags(
        &self,
        ctx: &TenantContext,
        system_url: &str,
        codes: &[String],
    ) -> Result<std::collections::HashMap<String, ConceptExpansionFlags>, HtsError>;

    /// The stored CodeSystems, ValueSets and ConceptMaps that operations
    /// refuse to use because they carry a modifier extension or implicit
    /// rules this server does not understand. See [`crate::modifiers`].
    ///
    /// Asked for by every operation, so implementations keep the index in a
    /// [`crate::modifiers::RefusedIndexCache`], load it through
    /// [`get_or_load`](crate::modifiers::RefusedIndexCache::get_or_load) with
    /// one indexed statement, and drop it in
    /// [`invalidate_caches`](crate::traits::TerminologyCaches::invalidate_caches).
    /// There is no default: a backend that answered "none" without looking
    /// would use resources it must refuse.
    async fn refused_resources(
        &self,
        ctx: &TenantContext,
    ) -> Result<std::sync::Arc<crate::modifiers::RefusedIndex>, HtsError>;

    /// What the stored ValueSets at each of `urls` reference
    /// ([`crate::modifiers::value_set_references`]), over all their versions,
    /// in one statement. A URL that is no stored ValueSet is left out.
    ///
    /// Only called while the store holds a refused resource.
    async fn value_set_references(
        &self,
        ctx: &TenantContext,
        urls: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<String>>, HtsError>;

    /// Resolve a supplement CodeSystem URL to what it supplements.
    ///
    /// Returns `Ok(Some(info))` when a `content=supplement` CodeSystem with
    /// that URL is stored: `info` has the URL and, when its
    /// `CodeSystem.supplements` canonical carries one, the version of the
    /// code system it supplements, and the supplement's own canonical.
    /// Returns `Ok(None)` when no such supplement exists. The default
    /// implementation returns `Ok(None)` so backends without supplement
    /// support degrade silently.
    async fn supplement_target(
        &self,
        _ctx: &TenantContext,
        _supplement_url: &str,
    ) -> Result<Option<SupplementInfo>, HtsError> {
        Ok(None)
    }

    /// Every stored CodeSystem supplement that is marked global: a
    /// `content=supplement` CodeSystem that carries the
    /// `codesystem-supplement-global` extension with the value `true`.
    ///
    /// A global supplement is used with the code system it supplements
    /// whether or not the request or the value set refers to it. The list is
    /// for all code systems; callers pick the entries that apply with
    /// [`SupplementInfo::applies_to`]. When more than one version of a
    /// supplement is stored, only the one the server prefers is returned.
    /// The default implementation returns an empty list.
    async fn global_supplements(
        &self,
        _ctx: &TenantContext,
    ) -> Result<GlobalSupplements, HtsError> {
        Ok(GlobalSupplements::default())
    }

    /// Batch-fetch designations contributed by named CodeSystem supplements.
    ///
    /// Mirrors [`Self::concept_designations`] but reads from CSes whose URLs
    /// are listed in `supplement_urls`. Each returned designation is tagged
    /// with `source = "url|version"` so callers can emit the FHIR
    /// `designation.source` part on `$lookup` responses (per IG fixture
    /// `parameters-lookup-supplement-good`).
    ///
    /// Default implementation returns an empty map so backends without
    /// supplement support behave as if no supplement data exists.
    async fn supplement_designations(
        &self,
        _ctx: &TenantContext,
        _supplement_urls: &[String],
        _codes: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<ConceptDesignation>>, HtsError> {
        Ok(std::collections::HashMap::new())
    }

    /// Batch-fetch concept-property values contributed by named CodeSystem
    /// supplements. Mirrors [`Self::concept_property_values`] but for
    /// supplement CodeSystems. Returns typed properties grouped by concept
    /// code, preserving each supplement's stored value type.
    async fn supplement_property_values(
        &self,
        _ctx: &TenantContext,
        _supplement_urls: &[String],
        _codes: &[String],
        _properties: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<PropertyValue>>, HtsError> {
        Ok(std::collections::HashMap::new())
    }

    /// Fetch the raw `concept[]` JSON entries for a list of codes from the
    /// base CodeSystem identified by `system_url`. Returns the entries as
    /// stored in the CodeSystem's `resource_json` so callers can read
    /// `extension[]`, `designation[].extension[]`, and `property[]` arrays
    /// that aren't otherwise broken out into the schema.
    ///
    /// Default implementation returns an empty map so backends without
    /// resource_json access degrade silently.
    async fn concept_resource_entries(
        &self,
        _ctx: &TenantContext,
        _system_url: &str,
        _codes: &[String],
    ) -> Result<std::collections::HashMap<String, serde_json::Value>, HtsError> {
        Ok(std::collections::HashMap::new())
    }

    /// Same as [`Self::concept_resource_entries`] but for supplement
    /// CodeSystems. `supplement_urls` are the canonical URLs of stored
    /// `content=supplement` CodeSystems whose concept entries should be
    /// surfaced.
    ///
    /// Default implementation returns an empty map.
    async fn supplement_concept_entries(
        &self,
        _ctx: &TenantContext,
        _supplement_urls: &[String],
        _codes: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<serde_json::Value>>, HtsError> {
        Ok(std::collections::HashMap::new())
    }
}

/// Resolved supplement metadata returned by
/// [`CodeSystemOperations::supplement_target`].
///
/// `CodeSystem.supplements` is a canonical, so it may carry a version
/// (`http://example.org/cs|1.0.0`). `target_url` is its URL part: the URL of
/// the base CodeSystem the supplement modifies. `target_version` is its
/// version part, when it has one: the supplement then only applies to that
/// version of the base CodeSystem.
/// `supplement_canonical` is the supplement's own canonical, ready to drop
/// into a `used-supplement` parameter (`"url|version"` when version is
/// available).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupplementInfo {
    pub target_url: String,
    pub target_version: Option<String>,
    pub supplement_canonical: String,
    /// Why the supplement cannot be used, when it states a `caseSensitive`
    /// other than that of the code system it supplements: a supplement has
    /// the case sensitivity of its code system. `None` for a supplement that
    /// does not state it, states the same, or whose code system is not
    /// stored. Set by the backend; see [`Self::usable`].
    pub case_conflict: Option<String>,
}

impl SupplementInfo {
    /// Build the info from the raw `CodeSystem.supplements` canonical of a
    /// supplement and the supplement's own URL and version.
    pub fn from_canonical(
        supplements: &str,
        supplement_url: &str,
        supplement_version: Option<&str>,
    ) -> Self {
        let (target_url, target_version) = match supplements.split_once('|') {
            Some((url, version)) if !version.is_empty() => (url, Some(version.to_string())),
            Some((url, _)) => (url, None),
            None => (supplements, None),
        };
        Self {
            target_url: target_url.to_string(),
            target_version,
            supplement_canonical: match supplement_version {
                Some(v) => format!("{supplement_url}|{v}"),
                None => supplement_url.to_string(),
            },
            case_conflict: None,
        }
    }

    /// Record what the supplement and the code system it supplements state
    /// for `caseSensitive` (`None` = not stated). The supplement becomes
    /// unusable when the two disagree.
    pub fn with_case_sensitivity(
        mut self,
        supplement_states: Option<bool>,
        code_system_states: Option<bool>,
    ) -> Self {
        self.case_conflict = crate::backends::code_case::supplement_case_conflict(
            &self.supplement_canonical,
            supplement_states,
            &self.target_url,
            code_system_states,
        );
        self
    }

    /// Fails for a supplement that must not be used: one that states a
    /// `caseSensitive` other than that of the code system it supplements
    /// (`CODESYSTEM_CS_SUPP_CASE_SENSITIVE`, `invalid` / `invalid-data`).
    pub fn usable(&self) -> Result<(), HtsError> {
        match &self.case_conflict {
            Some(text) => Err(HtsError::InvalidData(text.clone())),
            None => Ok(()),
        }
    }

    /// The supplement's own URL, without its version.
    pub fn supplement_url(&self) -> &str {
        self.supplement_canonical
            .split('|')
            .next()
            .unwrap_or(&self.supplement_canonical)
    }

    /// True when the supplement supplements the code system `system`.
    pub fn targets(&self, system: &str) -> bool {
        self.target_url == system
    }

    /// True when the supplement applies to version `version_in_use` of the
    /// code system it supplements.
    ///
    /// A supplement whose `supplements` canonical has no version applies to
    /// every version. One that names a version applies to that version only.
    /// When the version in use is not known (the code system has none) the
    /// supplement is taken to apply, because nothing contradicts it.
    pub fn applies_to_version(&self, version_in_use: Option<&str>) -> bool {
        match (self.target_version.as_deref(), version_in_use) {
            (Some(pinned), Some(used)) => pinned == used,
            _ => true,
        }
    }

    /// [`Self::targets`] and [`Self::applies_to_version`] together.
    pub fn applies_to(&self, system: &str, version_in_use: Option<&str>) -> bool {
        self.targets(system) && self.applies_to_version(version_in_use)
    }
}

/// The stored global supplements, as [`CodeSystemOperations::global_supplements`]
/// returns them. Shared, because backends cache the list.
pub type GlobalSupplements = std::sync::Arc<Vec<SupplementInfo>>;

/// URL of the extension that marks a CodeSystem supplement as global.
pub const SUPPLEMENT_GLOBAL_EXTENSION_URL: &str =
    "http://hl7.org/fhir/StructureDefinition/codesystem-supplement-global";

/// Per-concept flags surfaced in `expansion.contains[]`.
///
/// Both fields default to `false`; `Some(true)` means the flag should appear.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ConceptExpansionFlags {
    pub is_abstract: bool,
    pub inactive: bool,
}

/// A single designation row for a concept (translation or alternate label).
///
/// `source` is the CodeSystem URL (with optional `|version`) that contributed
/// this designation. For designations defined in the base CodeSystem itself
/// `source` is left as `None`; for designations supplied by an applied
/// CodeSystem supplement (`useSupplement`) `source` is set so the operations
/// layer can emit a `designation.source` part on `$lookup` responses (per IG
/// fixture `parameters-lookup-supplement-good`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConceptDesignation {
    pub language: Option<String>,
    pub use_system: Option<String>,
    pub use_code: Option<String>,
    pub value: String,
    /// CodeSystem URL (`url|version` when known) of the CS row that produced
    /// this designation. `None` for the base CodeSystem; populated when the
    /// designation comes from an applied supplement.
    pub source: Option<String>,
}
