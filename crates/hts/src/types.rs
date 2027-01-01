//! Domain types shared across HTS operations and storage backends.
//!
//! These structs model the request/response contracts for all FHIR terminology
//! operations: `$lookup`, `$validate-code`, `$subsumes`, `$expand`,
//! `$translate`, and `$closure`.
#![allow(dead_code)]

use crate::error::HtsError;
use serde::{Deserialize, Serialize};

// ─── Shared helpers ────────────────────────────────────────────────────────────

/// A property value attached to a concept (arbitrary FHIR property).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PropertyValue {
    /// Property code (e.g. "parent", "inactive", "synonym")
    pub code: String,
    /// FHIR property type: code | Coding | string | boolean | integer | decimal | dateTime
    pub value_type: String,
    /// Serialised value (always a string for simplicity; callers cast as needed)
    pub value: String,
    /// Human-readable description of the property (optional)
    pub description: Option<String>,
}

/// An alternate name or translation for a concept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct DesignationValue {
    pub language: Option<String>,
    pub use_system: Option<String>,
    pub use_code: Option<String>,
    pub value: String,
    /// CodeSystem URL (`url|version` when known) that contributed this
    /// designation. `None` for the base CodeSystem; `Some` when the value was
    /// merged in from an applied supplement (FHIR `useSupplement`). Surfaced
    /// in `$lookup` responses as a `designation.source` part.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Scalar metadata for a resource selected by its public logical ID.
///
/// Instance operations use this projection without loading large CodeSystem
/// resources. An absent version identifies an unversioned row, not the latest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceIdentity {
    pub id: String,
    pub url: String,
    pub version: Option<String>,
    pub language: Option<String>,
}

// ─── $lookup ──────────────────────────────────────────────────────────────────

/// Request for `CodeSystem/$lookup`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct LookupRequest {
    /// Exact stored instance selected by the route, never a client parameter.
    #[serde(skip)]
    pub selected_code_system_id: Option<String>,
    /// CodeSystem canonical URL.
    pub system: String,
    /// Concept code to look up.
    pub code: String,
    /// Optional version of the code system.
    pub version: Option<String>,
    /// Preferred language for display.
    pub display_language: Option<String>,
    /// SNOMED post-coordination expression — returns `NotSupported` in SQLite MVP.
    pub expression: Option<String>,
    /// Which properties to include in the response (empty = all).
    pub properties: Vec<String>,
    /// Point-in-time date for evaluation (ISO-8601). Only resources whose
    /// `$.date` field is ≤ this value are considered.
    #[serde(default)]
    pub date: Option<String>,
    /// Canonical URLs of CodeSystem supplements to apply on top of the base
    /// CodeSystem. Each must be the URL of a stored CodeSystem with
    /// `content=supplement` and `supplements=<base url>`. The supplement's
    /// designations and properties for the requested code (matched by code)
    /// are merged into the response. See FHIR R5 §4.7.10 (CodeSystem
    /// supplements) and the IG `useSupplement` parameter.
    #[serde(default)]
    pub use_supplements: Vec<String>,
}

/// Response from `CodeSystem/$lookup`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct LookupResponse {
    /// The canonical name of the code system.
    pub name: String,
    pub version: Option<String>,
    pub display: Option<String>,
    /// The concept's own display, in the language of the code system. It
    /// differs from `display` when a designation in the requested
    /// `displayLanguage` was chosen as the display.
    #[serde(default)]
    pub default_display: Option<String>,
    /// Optional concept definition text — surfaced as a top-level
    /// `definition` parameter in the FHIR Parameters response.
    #[serde(default)]
    pub definition: Option<String>,
    pub properties: Vec<PropertyValue>,
    pub designations: Vec<DesignationValue>,
    /// Whether the concept is not selectable (abstract): it has the
    /// `notSelectable` property with the value true. Known whether or not
    /// `properties` was asked to hold that property.
    #[serde(default)]
    pub not_selectable: bool,
}

// ─── $validate-code ───────────────────────────────────────────────────────────

/// Request for `CodeSystem/$validate-code` and `ValueSet/$validate-code`.
///
/// Either `url` (for a ValueSet) or `system` (for a CodeSystem) should be set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ValidateCodeRequest {
    /// Exact stored ValueSet selected by the route, including unversioned rows.
    #[serde(skip)]
    pub selected_value_set_id: Option<String>,
    /// ValueSet URL (used when validating against a value set).
    pub url: Option<String>,
    /// ValueSet version pin (per FHIR `valueSetVersion` request param). When
    /// set, only the matching `(url, version)` ValueSet is consulted; without
    /// it the highest-versioned ValueSet sharing the URL wins.
    #[serde(default)]
    pub value_set_version: Option<String>,
    /// CodeSystem URL (used when validating directly against a code system).
    pub system: Option<String>,
    /// The code to validate.
    pub code: String,
    /// Optional version.
    pub version: Option<String>,
    /// Expected display; if provided the response includes whether it matches.
    pub display: Option<String>,
    /// FHIR `abstract` parameter — when explicitly false, abstract concepts
    /// (those with `notSelectable=true`) are rejected with a "code is
    /// abstract, and not allowed in this context" message. None / true mean
    /// abstract concepts pass when the VS otherwise contains them.
    #[serde(default)]
    pub include_abstract: Option<bool>,
    /// Point-in-time date for evaluation (ISO-8601).
    #[serde(default)]
    pub date: Option<String>,
    /// Which FHIR parameter form was used to supply the code. One of:
    /// `"code"` (bare code), `"coding"` (valueCoding), `"codeableConcept"`.
    /// Drives the `location[]` field in version-mismatch issues.
    #[serde(default)]
    pub input_form: Option<String>,
    /// When true, display mismatches are reported as `severity: warning`
    /// and do not flip `result` to false. Corresponds to the FHIR
    /// `lenient-display-validation` parameter.
    #[serde(default)]
    pub lenient_display_validation: Option<bool>,
    /// `default-valueset-version` request param: per-canonical-URL version
    /// pins applied when a `compose.include[].valueSet[]` reference (or the
    /// top-level `url`) does not carry an explicit `|version`. The keys are
    /// bare canonical URLs (no `|version` suffix); the values are the
    /// pinned versions. Mirrors `force-system-version` for value sets.
    #[serde(default)]
    pub default_value_set_versions: std::collections::HashMap<String, String>,
    /// The CodeSystem supplements the request asks for (`useSupplement`), as
    /// canonicals. A compose filter on a property that one of them declares
    /// reads the supplement's values with the code system's. The supplements
    /// a value set asks for (`valueset-supplement`) and the global ones are
    /// found by the backend.
    #[serde(default)]
    pub use_supplements: Vec<String>,
}

/// One discrete concern detected during `$validate-code`. Multiple issues are
/// joined into a single `OperationOutcome.issue[]` in the response, and their
/// text values are concatenated (sorted, semicolon-separated) into the
/// top-level `message` parameter — that matches the IG tx-ecosystem fixtures
/// in `validation/`, `notSelectable/`, `inactive/`, etc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationIssue {
    /// `error` | `warning` | `information`. The IG drives `result=false` from
    /// any error-severity issue; warnings/info do not.
    pub severity: String,
    /// FHIR `OperationOutcome.issue.code` (e.g. `code-invalid`, `not-found`,
    /// `business-rule`, `invalid`).
    pub fhir_code: String,
    /// FHIR tx-issue-type code emitted in `details.coding` (e.g. `not-in-vs`,
    /// `not-found`, `code-rule`, `code-comment`, `invalid-display`).
    pub tx_code: String,
    /// Human-readable text — also concatenated into the top-level `message`.
    pub text: String,
    /// FHIRPath-style path inside the input (e.g. `Coding.code`).
    /// Emitted as `expression[]`. Stripped to bare form for `BareCode` requests.
    pub expression: Option<String>,
    /// Structural location — emitted as `location[]` only. Set alongside
    /// `expression` for version-mismatch issues (`vs-invalid`, `not-found`
    /// UNKNOWN_CODESYSTEM_VERSION) and `code-comment`; `None` for all others.
    pub location: Option<String>,
    /// IG `operationoutcome-message-id` extension value (e.g.
    /// `None_of_the_provided_codes_are_in_the_value_set_one`). The fixtures
    /// mark the extension `$optional$: "!tx.fhir.org"`, so it's optional —
    /// but supplying it improves diagnostic equivalence.
    pub message_id: Option<String>,
}

/// Response from `$validate-code`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ValidateCodeResponse {
    /// `true` if the code is valid.
    pub result: bool,
    /// Explanation when `result` is `false`, or a confirmation message.
    pub message: Option<String>,
    /// The preferred display for the code (present on success).
    pub display: Option<String>,
    /// CodeSystem URL the matched concept came from. Set when the operations
    /// layer used `inferSystem=true` (or the request omitted `system` and the
    /// backend inferred it from the VS expansion). Surfaces as the top-level
    /// `system` parameter so the IG `inferSystem` fixtures can echo it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// The CodeSystem version that the backend actually resolved and used
    /// during validation. Populated by the storage backend so the operations
    /// layer can echo the correct version regardless of what the caller
    /// requested. `None` when the system is unknown or has no stored version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cs_version: Option<String>,
    /// `Some(true)` when the matched concept is inactive (status in
    /// retired/deprecated/withdrawn/inactive). The IG fixtures expect this
    /// to surface as a top-level `inactive` parameter on the response.
    /// `Some(false)` when the backend looked the flag up and the concept is
    /// active; `None` when it did not look.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inactive: Option<bool>,
    /// Structured per-concern issues. The operations layer renders these as
    /// `OperationOutcome.issue[]` entries inside the `issues` parameter and
    /// joins their `.text` values into the top-level `message` parameter.
    /// When empty, the operations layer falls back to the legacy single-issue
    /// path driven off `message`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<ValidationIssue>,
    /// When set, emitted as `x-caused-by-unknown-system` in the Parameters
    /// response. Carries the `url|version` canonical for version-not-found
    /// cases (e.g. the caller requested version 1.0.0 but only 0.1.0 exists).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caused_by_unknown_system: Option<String>,
    /// When set, emitted as a top-level `status` parameter on the response —
    /// surfaces the concept's `structuredefinition-standards-status` extension
    /// value (e.g. `deprecated`, `withdrawn`). Distinct from the FHIR concept
    /// `status` property — purely a render-time marker so the IG fixtures
    /// `extensions/validate-code-inactive` etc. can echo the deprecated state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concept_status: Option<String>,
    /// When set, emitted as a top-level `normalized-code` parameter on the
    /// response. Populated when the caller's code differs from the canonical
    /// code in a `caseSensitive: false` CodeSystem — the IG `case/` fixtures
    /// expect the canonical (correct-case) code echoed back so consumers can
    /// see what the case-insensitive match resolved to. The accompanying
    /// `CODE_CASE_DIFFERENCE` informational issue (added by the backend)
    /// describes which input differed and what the canonical form is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalized_code: Option<String>,
    /// A code system, as `url|version`, that the answer reports as not known
    /// but that is not why `result` is false: emitted as `x-unknown-system`.
    /// A value set that pins a version nobody has, in includes that list
    /// codes other than this one, says nothing about the code (#4354).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unknown_system: Option<String>,
}

// ─── $subsumes ────────────────────────────────────────────────────────────────

/// The four possible outcomes of `CodeSystem/$subsumes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SubsumptionOutcome {
    /// code_a and code_b are the same concept.
    Equivalent,
    /// code_a subsumes code_b (code_a is an ancestor of code_b).
    Subsumes,
    /// code_a is subsumed by code_b (code_a is a descendant of code_b).
    SubsumedBy,
    /// Neither code subsumes the other.
    NotSubsumed,
}

impl SubsumptionOutcome {
    /// Returns the FHIR-specified string value for this outcome.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Equivalent => "equivalent",
            Self::Subsumes => "subsumes",
            Self::SubsumedBy => "subsumed-by",
            Self::NotSubsumed => "not-subsumed",
        }
    }
}

/// Request for `CodeSystem/$subsumes`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubsumesRequest {
    /// CodeSystem canonical URL.
    pub system: String,
    /// Optional version.
    pub version: Option<String>,
    /// First code.
    pub code_a: String,
    /// Second code.
    pub code_b: String,
}

/// Response from `CodeSystem/$subsumes`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubsumesResponse {
    pub outcome: SubsumptionOutcome,
}

// ─── $expand ──────────────────────────────────────────────────────────────────

/// A single concept in a ValueSet expansion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpansionContains {
    /// Code system URL.
    pub system: String,
    /// Code system version this concept came from. Set by the backend when the
    /// expansion draws from a specific CS version. The operations layer clears
    /// it when all contains items for a given system share the same version
    /// (FHIR only requires `version` when the expansion mixes versions of the
    /// same system URL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub code: String,
    pub display: Option<String>,
    /// FHIR `abstract` flag — mirrors the concept's `notSelectable` property.
    /// Populated by the operations layer post-expansion via a batch lookup.
    #[serde(default, rename = "abstract")]
    pub is_abstract: Option<bool>,
    pub inactive: Option<bool>,
    /// Designations attached to this concept (translations, alternate
    /// labels). Populated post-expansion when the caller asked for
    /// `includeDesignations=true`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub designations: Vec<ExpansionContainsDesignation>,
    /// Properties attached to this concept (FHIR concept properties).
    /// Populated post-expansion when the caller passed a `property`
    /// parameter naming one or more property codes to surface.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub properties: Vec<ExpansionContainsProperty>,
    /// Concept-level FHIR extensions (e.g. `rendering-style`, `rendering-xhtml`,
    /// `valueset-deprecated`, `valueset-concept-definition`). Populated
    /// post-expansion from the base CodeSystem `concept[].extension[]` and
    /// any applied supplement's matching concept entry. Each value is an
    /// already-rendered FHIR `Extension` JSON object.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<serde_json::Value>,
    /// Nested contains for hierarchical expansions.
    #[serde(default)]
    pub contains: Vec<ExpansionContains>,
}

#[cfg(test)]
impl ExpansionContains {
    /// An entry with a system and a code only.
    pub(crate) fn for_test(system: &str, code: &str) -> Self {
        Self {
            system: system.into(),
            version: None,
            code: code.into(),
            display: None,
            is_abstract: None,
            inactive: None,
            designations: vec![],
            properties: vec![],
            extensions: vec![],
            contains: vec![],
        }
    }
}

/// One property entry on an `ExpansionContains` — mirrors the FHIR
/// `expansion.contains[].property[]` shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpansionContainsProperty {
    pub code: String,
    /// FHIR `value[x]` type label (e.g. "Code", "String", "Boolean").
    pub value_type: String,
    /// Serialised value (always a string; the serializer routes it to the
    /// correct FHIR `value[x]` field based on `value_type`).
    pub value: String,
}

/// One designation entry on an `ExpansionContains`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpansionContainsDesignation {
    pub language: Option<String>,
    /// `{system, code}` of the designation use; both optional.
    pub use_system: Option<String>,
    pub use_code: Option<String>,
    pub value: String,
    /// Designation-level FHIR extensions (e.g. `coding-sctdescid`,
    /// `structuredefinition-standards-status`). Populated post-expansion from
    /// the originating CodeSystem `concept[].designation[].extension[]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<serde_json::Value>,
}

/// Request for `ValueSet/$expand`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ExpandRequest {
    /// ValueSet canonical URL.
    pub url: Option<String>,
    /// ValueSet version pin (per FHIR `valueSetVersion` request param). When
    /// set, only the matching `(url, version)` ValueSet is consulted; without
    /// it the highest-versioned ValueSet sharing the URL wins.
    #[serde(default)]
    pub value_set_version: Option<String>,
    /// Exact stored ValueSet selected by an instance operation. This is internal
    /// routing state, not a client-supplied expansion parameter.
    #[serde(skip)]
    pub selected_value_set_id: Option<String>,
    /// Inline ValueSet resource (used when no `url` is provided).
    pub value_set: Option<serde_json::Value>,
    /// Free-text filter applied to code + display.
    pub filter: Option<String>,
    /// Maximum number of codes to return.
    pub count: Option<u32>,
    /// Zero-based offset for pagination.
    pub offset: Option<u32>,
    /// Leave inactive codes out of the expansion (`activeOnly=true`, or a
    /// compose with `inactive = false`). The codes are left out of the
    /// expansion itself, so `total` does not count them and `count` / `offset`
    /// page through what remains.
    #[serde(default)]
    pub active_only: bool,
    /// Leave abstract (`notSelectable`) codes out of the expansion
    /// (`excludeNotForUI=true`), with the same effect on `total` and paging
    /// as [`Self::active_only`].
    #[serde(default)]
    pub exclude_not_for_ui: bool,
    /// Server-side ceiling on the codes that `filter` leaves; see
    /// [`Self::check_expansion_size`]. `None` means no limit.
    #[serde(skip)]
    pub max_expansion_size: Option<u32>,
    /// The server's configured expansion limit, which the per-request
    /// `max_expansion_size` may exceed up to the ceiling. A backend that
    /// persists derived expansions keeps only sets no larger than this, and
    /// PostgreSQL derives from it how many concepts one expansion may load, so
    /// a caller cannot raise what is written to disk or held in memory. `None`
    /// falls back to `max_expansion_size`.
    #[serde(skip)]
    pub persisted_expansion_limit: Option<u32>,
    /// Point-in-time date for evaluation (ISO-8601).
    #[serde(default)]
    pub date: Option<String>,
    /// When `true`, return a tree-structured expansion using the CodeSystem
    /// hierarchy instead of a flat list. Pagination is not applied in tree mode.
    #[serde(default)]
    pub hierarchical: Option<bool>,
    /// When `true`, the caller explicitly set the legacy HL7-tx
    /// `hierarchical=true` parameter (rather than triggering tree mode via
    /// `excludeNested=false`). Backends use this to decide whether to nest
    /// enumerated expansions: `hierarchical=true` always builds a tree;
    /// `excludeNested=false` keeps enumerated VSes flat to match the IG
    /// `parameters/parameters-expand-enum-*` fixtures.
    #[serde(default)]
    pub hierarchical_explicit: bool,
    /// `tx-resource` parameters supplied with the request.
    ///
    /// Each entry is a FHIR resource (typically a `ValueSet`) whose canonical
    /// URL becomes resolvable for this single request only — the resource is
    /// never persisted to the database. Used by the tx-ecosystem IG to provide
    /// ad-hoc terminology that the caller doesn't want to upload separately.
    /// Resolution order during nested `compose.include[].valueSet[]` walks:
    /// `tx-resource` map first, then the local store, then NotFound.
    #[serde(default)]
    pub tx_resources: Vec<serde_json::Value>,
    /// CodeSystem-version overrides forced by the `force-system-version`
    /// $expand parameter (FHIR R5 §4.9.5 / IG `version/parameters-fixed-version`
    /// profile).  Maps a CodeSystem canonical URL → version pin (which may be
    /// a literal `"1.0.0"` or a wildcard like `"1.0.x"` / `"1.x"`).  The
    /// backend treats these as overrides applied to every
    /// `compose.include[].system` matching the URL, regardless of any
    /// explicit `include.version` already on the include.
    #[serde(default)]
    pub force_system_versions: std::collections::HashMap<String, String>,
    /// Default CodeSystem versions from the `system-version` $expand
    /// parameter.  Same shape as [`Self::force_system_versions`] but only
    /// applies when the include itself does NOT pin a version.  Resolution
    /// order: explicit `include.version` > force_system_versions >
    /// system_version_defaults > latest stored version.
    #[serde(default)]
    pub system_version_defaults: std::collections::HashMap<String, String>,
    /// `default-valueset-version` request param: per-canonical-URL version
    /// pins applied when a `compose.include[].valueSet[]` reference (or the
    /// top-level `url`) does not carry an explicit `|version`. The keys are
    /// bare canonical URLs (no `|version` suffix); the values are the
    /// pinned versions.
    #[serde(default)]
    pub default_value_set_versions: std::collections::HashMap<String, String>,
    /// The CodeSystem supplements the request asks for (`useSupplement`), as
    /// canonicals. A compose filter on a property that one of them declares
    /// reads the supplement's values with the code system's. The supplements
    /// a value set asks for (`valueset-supplement`) and the global ones are
    /// found by the backend.
    #[serde(default)]
    pub use_supplements: Vec<String>,
}

impl ExpandRequest {
    /// Refuses, with `HtsError::ExpansionTooCostly`, an answer that would return more
    /// than `max_expansion_size` codes. `total` counts the codes that `filter`
    /// leaves, before `count` and `offset`.
    ///
    /// A flat request with a `count` is not refused, because its answer is one
    /// page. A `tree` ignores `count` and always is.
    ///
    /// Call this on every path that answers, cached results included: a cache
    /// holds what earlier requests left, and those may have asked for a page.
    pub(crate) fn check_expansion_size(&self, total: usize, tree: bool) -> Result<(), HtsError> {
        match self.max_expansion_size {
            Some(limit) if (tree || self.count.is_none()) && total as u64 > u64::from(limit) => {
                Err(HtsError::expansion_too_costly(
                    "ValueSet expansion",
                    total,
                    limit,
                ))
            }
            _ => Ok(()),
        }
    }
}

/// Response from `ValueSet/$expand`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpandResponse {
    pub total: Option<u32>,
    pub offset: Option<u32>,
    pub contains: Vec<ExpansionContains>,
    /// FHIR `expansion.parameter[].name = "warning"` messages emitted when
    /// one or more systems in an inline compose were not loaded and were
    /// silently excluded from the expansion.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

// ─── $translate ───────────────────────────────────────────────────────────────

/// A single translation match returned by `ConceptMap/$translate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TranslationMatch {
    /// The relationship the map states, in the vocabulary the map was written
    /// in: an R4 `equivalence` code (`wider`, `relatedto`, …) or an R5
    /// `relationship` code (`source-is-narrower-than-target`, …). Empty when
    /// the map states none (a `noMap` match, an `unmapped` without one). The
    /// response converts it to the vocabulary of the FHIR version served.
    pub equivalence: String,
    /// The target side of the mapping. `concept_code` is empty in a `noMap`
    /// match.
    pub concept_system: String,
    pub concept_code: String,
    pub concept_display: Option<String>,
    /// The version of the target code system the map's group names, if any.
    #[serde(default)]
    pub concept_version: Option<String>,
    /// URL of the ConceptMap the translation entered. With an
    /// `unmapped.mode = other-map` delegation this is the delegating map.
    pub source: Option<String>,
    /// Optional ConceptMap version, used to build the `originMap` canonical
    /// reference (`url|version`) in the response.
    #[serde(default)]
    pub map_version: Option<String>,
    /// The source side of the mapping: the concept that was translated, or
    /// in a reverse translation the concept that maps to the one asked for.
    #[serde(default)]
    pub source_system: Option<String>,
    #[serde(default)]
    pub source_code: Option<String>,
    /// The version of the source code system the map's group names, if any.
    #[serde(default)]
    pub source_version: Option<String>,
    /// The map states that the source concept has no mapping (R5 `noMap`, an
    /// R4 `unmatched` target). Such a match has no concept and is not a
    /// translation.
    #[serde(default)]
    pub no_map: bool,
    /// The map's comment on the source concept.
    #[serde(default)]
    pub source_comment: Option<String>,
    /// The map's comment on this target.
    #[serde(default)]
    pub target_comment: Option<String>,
    /// Set when the target could not be checked against its code system or
    /// against the requested target scope.
    #[serde(default)]
    pub note: Option<String>,
    /// `target.dependsOn` entries, in the stored form (`attribute` and a
    /// `value[x]`).
    #[serde(default)]
    pub depends_on: Vec<serde_json::Value>,
    /// `target.product` entries, in the stored form.
    #[serde(default)]
    pub product: Vec<serde_json::Value>,
    /// The maps (`url|version`) an `unmapped.mode = other-map` delegation
    /// went through to reach this match, in order; empty when the map the
    /// translation entered states it itself.
    #[serde(default)]
    pub via: Vec<String>,
}

impl TranslationMatch {
    /// Whether this match counts towards `result = true`: it has a concept
    /// and the map does not say the two are unrelated.
    pub fn is_translation(&self) -> bool {
        !self.no_map
            && !matches!(
                self.equivalence.as_str(),
                "not-related-to" | "disjoint" | "unmatched"
            )
    }
}

/// Request for `ConceptMap/$translate`: one concept to translate.
///
/// Forward: `system` + `code` name the source concept and `target_system`
/// the code system wanted. Reverse, the R5 way: `target_code` +
/// `target_system` name the target concept and `system` the code system the
/// answers come from. Reverse, the R4 way: `reverse = true`, `system` + `code`
/// name the target concept and `target_system` the code system the answers
/// come from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TranslateRequest {
    /// ConceptMap canonical URL (optional; if absent, the maps that go from
    /// the concept's code system are searched).
    pub url: Option<String>,
    /// The version of the map named by `url` (`conceptMapVersion`).
    #[serde(default)]
    pub concept_map_version: Option<String>,
    /// Source code system URL (R4 `system` / R5 `sourceSystem`).
    pub system: Option<String>,
    /// Source code to translate (R4 `code` / R5 `sourceCode`).
    /// Empty string when reverse mode is driven by `target_code` instead.
    pub code: String,
    /// The version of the code system of the concept that is named.
    #[serde(default)]
    pub version: Option<String>,
    /// Value set the source concept has to be in (R4 `source`, R5
    /// `sourceScope`).
    pub source: Option<String>,
    /// Value set the targets have to be in (R4 `target`, R5 `targetScope`).
    pub target: Option<String>,
    /// Target code system URL.
    pub target_system: Option<String>,
    /// Target code (R5 `targetCode`) — used to drive reverse translations
    /// without an explicit `reverse=true` flag.
    #[serde(default)]
    pub target_code: Option<String>,
    /// If `true`, reverse the mapping direction (look up target → source).
    #[serde(default)]
    pub reverse: bool,
    /// Point-in-time date for evaluation (ISO-8601).
    #[serde(default)]
    pub date: Option<String>,
}

/// Why a ConceptMap gave no translation; one `issues` entry of the response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranslateIssue {
    /// `TRANSLATE_CONCEPTMAP_*`, sent as the `operationoutcome-message-id`
    /// extension.
    pub message_id: String,
    /// The FHIR issue type (`not-found`, `business-rule`).
    pub code: String,
    /// The `tx-issue-type` code (`not-found`, `not-in-vs`, `code-rule`).
    pub tx_issue_type: String,
    pub text: String,
}

/// Response from `ConceptMap/$translate`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TranslateResponse {
    /// `true` if at least one match is a translation
    /// ([`TranslationMatch::is_translation`]).
    pub result: bool,
    pub message: Option<String>,
    pub matches: Vec<TranslationMatch>,
    /// Why the map the request named gave no translation.
    #[serde(default)]
    pub issues: Vec<TranslateIssue>,
    /// One entry for each target code that is not valid in its code system.
    #[serde(default)]
    pub errors: Vec<String>,
    /// The maps (`url|version`) other than the one a match names as its
    /// origin that a returned match came through (`unmapped.mode =
    /// other-map`).
    #[serde(default)]
    pub used_concept_maps: Vec<String>,
}

/// What `$translate` reads from storage to find the maps that apply.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MapGroupQuery {
    /// Only the map with this URL; then every group of it is returned.
    pub url: Option<String>,
    /// Without `url`: the code system of the concept to translate. Groups
    /// with this source (forward) or target (reverse) system are returned.
    pub system: Option<String>,
    /// Without `url`: the code system on the other side, if the request
    /// names one.
    pub other_system: Option<String>,
    /// Match `system` against the target side of the groups.
    pub reverse: bool,
    /// Only maps whose `date` is not after this.
    pub date: Option<String>,
}

/// A stored ConceptMap as `$translate` sees it: what identifies it, its
/// scopes and its groups, without the elements.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StoredMap {
    /// The storage id (`concept_maps.id`).
    pub id: String,
    pub url: String,
    pub version: Option<String>,
    /// `sourceScope[x]` (R4 `source[x]`).
    pub source_scope: Option<String>,
    /// `targetScope[x]` (R4 `target[x]`).
    pub target_scope: Option<String>,
    pub authority_rank: Option<i32>,
    /// The groups that matched the query.
    pub groups: Vec<StoredMapGroup>,
}

/// One group of a [`StoredMap`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StoredMapGroup {
    pub source_system: String,
    pub target_system: String,
    pub source_version: Option<String>,
    pub target_version: Option<String>,
    /// `group.unmapped` as the importer stored it (JSON text).
    pub unmapped: Option<String>,
}

/// One row of `concept_map_elements`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StoredMapElement {
    /// The row id: elements come back in the order the map lists them.
    pub seq: i64,
    pub map_id: String,
    pub source_system: String,
    pub source_code: String,
    pub target_system: String,
    pub target_code: String,
    pub equivalence: String,
    /// See [`crate::import::bundle_parser::ParsedMapElement::extra`].
    pub extra: Option<String>,
}

/// Which of a list of codes a code system has. See
/// [`crate::traits::CodeSystemOperations::concept_codes_present`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CodesPresent {
    /// Whether the code system (at the version asked for) is stored.
    pub system_known: bool,
    /// `CodeSystem.content` of the row that answered.
    pub content: Option<String>,
    /// The codes, of those asked about, that the code system lists.
    pub present: std::collections::HashSet<String>,
}

// ─── Search ───────────────────────────────────────────────────────────────────

/// Query parameters for searching CodeSystem, ValueSet, or ConceptMap resources.
///
/// All fields are optional — omitting a field means "no filter on that field".
/// Multiple fields are ANDed together.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct ResourceSearchQuery {
    /// Filter by canonical URL (exact match).
    pub url: Option<String>,
    /// Filter by version string (exact match).
    pub version: Option<String>,
    /// Filter by computer-friendly name using FHIR `string` search semantics.
    pub name: Option<String>,
    /// Matching mode for [`Self::name`].
    #[serde(skip)]
    #[doc(hidden)]
    pub name_mode: crate::string_search::FhirStringSearchMode,
    /// Filter by human-friendly title using FHIR `string` search semantics.
    pub title: Option<String>,
    /// Matching mode for [`Self::title`].
    #[serde(skip)]
    #[doc(hidden)]
    pub title_mode: crate::string_search::FhirStringSearchMode,
    /// Filter by status: `draft`, `active`, `retired`, or `unknown`.
    pub status: Option<String>,
    /// Maximum number of results to return (default: 20).
    #[serde(rename = "_count")]
    pub count: Option<u32>,
    /// Zero-based offset for pagination (default: 0).
    #[serde(rename = "_offset")]
    pub offset: Option<u32>,
    /// When `"true"`, return a summary representation without large data arrays.
    /// Avoids reading the `resource_json` blob; returns a synthetic summary instead.
    #[serde(rename = "_summary")]
    pub summary: Option<String>,
}

// ─── $closure ─────────────────────────────────────────────────────────────────

/// A coded concept supplied to `$closure`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodingConcept {
    pub system: String,
    pub code: String,
    pub display: Option<String>,
}

/// Request for `$closure`: one call on a named closure table the server keeps.
///
/// - only `name` (or `reset`): initialise the table, emptying one that exists;
/// - `concept`: add concepts to the table;
/// - `version`: resynchronise, replaying every entry added after that version;
/// - `dispose`: delete the table.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClosureRequest {
    /// Name of the closure table.
    pub name: String,
    /// Concepts to add to the closure table.
    #[serde(default)]
    pub concept: Vec<CodingConcept>,
    /// The table version to resynchronise from.
    pub version: Option<String>,
    /// Initialise the table even when concepts are sent with the request,
    /// which are then added to the emptied table.
    #[serde(default)]
    pub reset: bool,
    /// Delete the table: the client no longer wants it.
    #[serde(default)]
    pub dispose: bool,
    /// `tx-resource` CodeSystems, accepted when the table is initialised and
    /// kept with it: their hierarchy answers for their URL on every later
    /// call, in place of what the server stores for it.
    #[serde(default)]
    pub tx_resources: Vec<serde_json::Value>,
}

/// Response from `$closure`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClosureResponse {
    /// Name of the closure table.
    pub name: String,
    /// The table's version after the call, also the ConceptMap's `version`.
    pub version: u64,
    /// The ConceptMap holding the entries the call returns. It serializes as
    /// the FHIR ConceptMap resource.
    pub concept_map: ClosureConceptMap,
}

impl ClosureResponse {
    /// The answer for table `name` at `version`, holding `group`.
    pub fn new(name: &str, version: u64, group: Vec<ClosureGroup>) -> Self {
        Self {
            name: name.to_string(),
            version,
            concept_map: ClosureConceptMap::new(name, version, group),
        }
    }
}

/// How a `$closure` target relates to its source, as the element the FHIR
/// version of this build names it by and its value: the source code is
/// narrower than the target code. R4 reads `equivalence` from target to
/// source (`subsumes`: the target subsumes the source); R5 renamed the
/// element and reads it from source to target.
#[cfg(any(feature = "R5", feature = "R6"))]
pub const CLOSURE_RELATION: (&str, &str) = ("relationship", "source-is-narrower-than-target");
/// How a `$closure` target relates to its source, as the element the FHIR
/// version of this build names it by and its value: the source code is
/// narrower than the target code. R4 reads `equivalence` from target to
/// source (`subsumes`: the target subsumes the source); R5 renamed the
/// element and reads it from source to target.
#[cfg(not(any(feature = "R5", feature = "R6")))]
pub const CLOSURE_RELATION: (&str, &str) = ("equivalence", "subsumes");

/// The ConceptMap answering a `$closure` request.
///
/// Serializes as the FHIR resource: `resourceType`, `version` (the closure
/// table's version), `name`, `status` (`active`) and one `group` per code
/// system with entries; `group` is left out when there are none.
#[derive(Debug, Clone, PartialEq)]
pub struct ClosureConceptMap {
    /// The closure table's name, as sent in the request.
    pub name: String,
    /// The closure table's version after the call.
    pub version: u64,
    pub group: Vec<ClosureGroup>,
}

impl ClosureConceptMap {
    /// A ConceptMap for table `name` at `version` with the given groups.
    pub fn new(name: impl Into<String>, version: u64, group: Vec<ClosureGroup>) -> Self {
        Self {
            name: name.into(),
            version,
            group,
        }
    }

    /// How many `target` entries the ConceptMap holds.
    pub fn target_count(&self) -> usize {
        self.group.iter().map(ClosureGroup::target_count).sum()
    }

    /// An estimate of the serialized size in bytes, for sizing the buffer the
    /// ConceptMap is written to. `per_group`, `per_element` and `per_target`
    /// are the bytes of markup the format spends on each, not counting the
    /// codes and system URLs themselves.
    pub fn encoded_len_hint(
        &self,
        per_group: usize,
        per_element: usize,
        per_target: usize,
    ) -> usize {
        self.group.iter().fold(self.name.len(), |total, group| {
            let mut bytes = per_group + 2 * group.system.len();
            for element in group.elements() {
                bytes += per_element + element.code().len();
                for target in element.targets() {
                    bytes += per_target + target.len();
                }
            }
            total.saturating_add(bytes)
        })
    }
}

impl Serialize for ClosureConceptMap {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Resource<'a> {
            #[serde(rename = "resourceType")]
            resource_type: &'static str,
            version: String,
            name: &'a str,
            status: &'static str,
            #[serde(skip_serializing_if = "no_groups")]
            group: &'a [ClosureGroup],
        }
        // An empty array is not valid FHIR JSON.
        fn no_groups(group: &&[ClosureGroup]) -> bool {
            group.is_empty()
        }
        Resource {
            resource_type: "ConceptMap",
            version: self.version.to_string(),
            name: &self.name,
            status: "active",
            group: &self.group,
        }
        .serialize(serializer)
    }
}

/// One `group` of a `$closure` ConceptMap: entries between codes of one code
/// system.
///
/// Each entry is held as two positions into the group's codes rather than as
/// a copy of both codes. Serializes as the FHIR `ConceptMap.group`, with the
/// system as both `source` and `target` and one `element` per code that is
/// narrower than another, whose `target`s are the codes that subsume it.
#[derive(Debug, Clone, PartialEq)]
pub struct ClosureGroup {
    system: String,
    codes: Vec<String>,
    broader: Vec<Vec<u32>>,
}

impl ClosureGroup {
    /// A group over `codes` of code system `system`, in which `codes[i]` is
    /// subsumed by the codes at the positions listed in `broader[i]`.
    ///
    /// Positions outside `codes` are dropped, and codes past the end of
    /// `broader` are subsumed by nothing.
    pub fn new(system: String, codes: Vec<String>, mut broader: Vec<Vec<u32>>) -> Self {
        broader.truncate(codes.len());
        for above in &mut broader {
            above.retain(|position| (*position as usize) < codes.len());
        }
        Self {
            system,
            codes,
            broader,
        }
    }

    /// The code system URL, both `source` and `target` of the group.
    pub fn system(&self) -> &str {
        &self.system
    }

    /// The codes that another code subsumes, in the order of the group's
    /// codes.
    pub fn elements(&self) -> impl Iterator<Item = ClosureElement<'_>> {
        self.codes
            .iter()
            .zip(&self.broader)
            .filter(|(_, above)| !above.is_empty())
            .map(move |(code, above)| ClosureElement {
                group: self,
                code,
                above,
            })
    }

    /// How many `target` entries the group holds.
    pub fn target_count(&self) -> usize {
        self.broader.iter().map(Vec::len).sum()
    }
}

impl Serialize for ClosureGroup {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct Elements<'a>(&'a ClosureGroup);

        impl Serialize for Elements<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_seq(self.0.elements())
            }
        }

        #[derive(Serialize)]
        struct Group<'a> {
            source: &'a str,
            target: &'a str,
            element: Elements<'a>,
        }
        Group {
            source: &self.system,
            target: &self.system,
            element: Elements(self),
        }
        .serialize(serializer)
    }
}

/// One `element` of a [`ClosureGroup`]: a code and the codes that subsume it.
#[derive(Debug, Clone, Copy)]
pub struct ClosureElement<'a> {
    group: &'a ClosureGroup,
    code: &'a str,
    above: &'a [u32],
}

impl<'a> ClosureElement<'a> {
    /// The subsumed (narrower) code.
    pub fn code(&self) -> &'a str {
        self.code
    }

    /// The codes that subsume it.
    pub fn targets(&self) -> impl Iterator<Item = &'a str> + use<'a> {
        let codes = &self.group.codes;
        self.above
            .iter()
            .filter_map(move |position| codes.get(*position as usize).map(String::as_str))
    }
}

impl Serialize for ClosureElement<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;

        struct Target<'a>(&'a str);

        impl Serialize for Target<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("code", self.0)?;
                map.serialize_entry(CLOSURE_RELATION.0, CLOSURE_RELATION.1)?;
                map.end()
            }
        }

        struct Targets<'a>(ClosureElement<'a>);

        impl Serialize for Targets<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_seq(self.0.targets().map(Target))
            }
        }

        #[derive(Serialize)]
        struct Element<'a> {
            code: &'a str,
            target: Targets<'a>,
        }
        Element {
            code: self.code,
            target: Targets(*self),
        }
        .serialize(serializer)
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subsumption_outcome_as_str() {
        assert_eq!(SubsumptionOutcome::Equivalent.as_str(), "equivalent");
        assert_eq!(SubsumptionOutcome::Subsumes.as_str(), "subsumes");
        assert_eq!(SubsumptionOutcome::SubsumedBy.as_str(), "subsumed-by");
        assert_eq!(SubsumptionOutcome::NotSubsumed.as_str(), "not-subsumed");
    }

    #[test]
    fn subsumption_outcome_roundtrip() {
        let outcomes = [
            SubsumptionOutcome::Equivalent,
            SubsumptionOutcome::Subsumes,
            SubsumptionOutcome::SubsumedBy,
            SubsumptionOutcome::NotSubsumed,
        ];
        for outcome in &outcomes {
            let json = serde_json::to_string(outcome).unwrap();
            let decoded: SubsumptionOutcome = serde_json::from_str(&json).unwrap();
            assert_eq!(outcome, &decoded);
        }
    }

    #[test]
    fn lookup_request_roundtrip() {
        let req = LookupRequest {
            system: "http://example.org/cs".into(),
            code: "ABC".into(),
            version: Some("1.0".into()),
            display_language: None,
            expression: None,
            properties: vec!["display".into()],
            ..Default::default()
        };
        let json = serde_json::to_string(&req).unwrap();
        let decoded: LookupRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(req, decoded);
    }

    #[test]
    fn validate_code_request_roundtrip() {
        let req = ValidateCodeRequest {
            url: None,
            system: Some("http://example.org/cs".into()),
            code: "ABC".into(),
            version: None,
            display: Some("Alpha Beta Charlie".into()),
            ..Default::default()
        };
        let json = serde_json::to_string(&req).unwrap();
        let decoded: ValidateCodeRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(req, decoded);
    }

    #[test]
    fn expand_request_roundtrip() {
        let req = ExpandRequest {
            url: Some("http://example.org/vs".into()),
            count: Some(100),
            offset: Some(0),
            ..Default::default()
        };
        let json = serde_json::to_string(&req).unwrap();
        let decoded: ExpandRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(req, decoded);
    }

    #[test]
    fn lookup_and_validation_instance_selection_is_internal_only() {
        let mut lookup_json = serde_json::to_value(LookupRequest::default()).unwrap();
        lookup_json["selected_code_system_id"] = serde_json::json!("spoofed");
        let mut lookup: LookupRequest = serde_json::from_value(lookup_json).unwrap();
        assert!(lookup.selected_code_system_id.is_none());
        lookup.selected_code_system_id = Some("selected".into());
        assert!(
            serde_json::to_value(lookup)
                .unwrap()
                .get("selected_code_system_id")
                .is_none()
        );

        let mut validate_json = serde_json::to_value(ValidateCodeRequest::default()).unwrap();
        validate_json["selected_value_set_id"] = serde_json::json!("spoofed");
        let mut validate: ValidateCodeRequest = serde_json::from_value(validate_json).unwrap();
        assert!(validate.selected_value_set_id.is_none());
        validate.selected_value_set_id = Some("selected".into());
        assert!(
            serde_json::to_value(validate)
                .unwrap()
                .get("selected_value_set_id")
                .is_none()
        );
    }

    #[test]
    fn expand_instance_selection_is_internal_only() {
        let request: ExpandRequest = serde_json::from_value(serde_json::json!({
            "url": "http://example.org/vs",
            "selected_value_set_id": "another-instance"
        }))
        .unwrap();
        assert!(request.selected_value_set_id.is_none());

        let internal = ExpandRequest {
            selected_value_set_id: Some("selected-instance".into()),
            ..request
        };
        let encoded = serde_json::to_value(internal).unwrap();
        assert!(encoded.get("selected_value_set_id").is_none());
    }

    #[test]
    fn translate_request_default_reverse() {
        // `reverse` defaults to false when absent from JSON
        let json = r#"{"code":"A","system":"http://cs.org"}"#;
        let req: TranslateRequest = serde_json::from_str(json).unwrap();
        assert!(!req.reverse);
    }

    #[test]
    fn closure_request_default_concepts() {
        // `concept` defaults to empty vec when absent from JSON
        let json = r#"{"name":"my-closure"}"#;
        let req: ClosureRequest = serde_json::from_str(json).unwrap();
        assert!(req.concept.is_empty());
    }

    #[test]
    fn expansion_contains_nested() {
        let child = ExpansionContains {
            system: "http://example.org/cs".into(),
            version: None,
            code: "CHILD".into(),
            display: Some("Child Concept".into()),
            is_abstract: None,
            inactive: None,
            designations: vec![],
            properties: vec![],
            extensions: vec![],
            contains: vec![],
        };
        let parent = ExpansionContains {
            system: "http://example.org/cs".into(),
            version: None,
            code: "PARENT".into(),
            display: Some("Parent Concept".into()),
            is_abstract: None,
            inactive: None,
            designations: vec![],
            properties: vec![],
            extensions: vec![],
            contains: vec![child.clone()],
        };
        let json = serde_json::to_string(&parent).unwrap();
        let decoded: ExpansionContains = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.contains.len(), 1);
        assert_eq!(decoded.contains[0].code, "CHILD");
    }
}
