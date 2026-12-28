//! Terminology package importers and the [`BundleImportBackend`] trait.
//!
//! Each sub-module handles a specific terminology distribution format.
//! The shared [`bundle_parser`] module handles all JSON-walking logic so that
//! both the SQLite and PostgreSQL backends consume the same intermediate types.
//!
//! ## Supported formats
//!
//! | Module | Format | Source |
//! |--------|--------|--------|
//! | [`fhir_bundle`] | FHIR Bundle JSON | Any FHIR server or file |
//! | [`tgz`] | HL7 FHIR NPM package (`.tgz`) | <https://terminology.hl7.org> |
//! | [`snomed_rf2`] | SNOMED CT RF2 (`.zip`) | NRC license required |
//! | [`loinc_csv`] | LOINC CSV (`.zip`) | Free Regenstrief registration |
//! | [`icd10_cm`] | ICD-10-CM tabular XML | Free (CMS / CDC) |
//! | [`icd9_cm`]  | ICD-9-CM pipe-delimited text  | Free (public domain, retired 2015) |
//! | [`rxnorm_rrf`] | RxNorm RRF (folder or `.zip`) | Free NLM Terms of Service |
//! | [`ndc`] | FDA NDC Directory (`product.txt` or `.zip`) | Free (public domain) |
//!
//! All importers are invoked from the CLI (`hts import`) via `main.rs` using
//! the format auto-detection in [`crate::config::detect_format`], or
//! programmatically via [`BundleImportBackend::import_bundle`] for HTTP-based
//! Bundle imports.

pub mod bundle_builder;
pub mod bundle_parser;
pub mod dicom;
pub mod fhir_bundle;
pub mod hierarchy_edges;
pub mod hl7_v2_tables;
pub mod icd10_cm;
pub mod icd9_cm;
pub mod loinc_csv;
pub mod mesh;
pub mod nci_thesaurus;
pub mod ndc;
pub mod nucc;
pub mod rxnorm_rrf;
pub mod snomed_rf2;
pub mod tgz;
pub mod ucum;

/// The CodeSystems the native importers load from their publisher's own
/// distribution, and so own, as `(canonical URL, importer id)`: rows they
/// write are ranked [`bundle_parser::AUTHORITY_OWNER`] (see
/// [`BundleImportBackend::import_native_bundle`]). The id tells an importer's
/// row from another source's row at the same URL (`hl7.fhir.r4.core` ships a
/// copy of DICOM as `dicom-dcim`, for instance). The HL7 v2 tables importer
/// is not listed: its URLs sit under `http://terminology.hl7.org`, which the
/// THO package owns.
pub(crate) const NATIVE_OWNED_SYSTEMS: [(&str, &str); 11] = [
    (snomed_rf2::SNOMED_URL, snomed_rf2::SNOMED_ID),
    (loinc_csv::LOINC_URL, loinc_csv::LOINC_ID),
    (rxnorm_rrf::RXNORM_URL, rxnorm_rrf::RXNORM_ID),
    (ucum::UCUM_URL, ucum::UCUM_ID),
    (icd10_cm::ICD10CM_URL, icd10_cm::ICD10CM_ID),
    (icd9_cm::ICD9CM_URL, icd9_cm::ICD9CM_ID),
    (ndc::NDC_URL, ndc::NDC_ID),
    (mesh::MESH_URL, mesh::MESH_ID),
    (nci_thesaurus::NCI_URL, nci_thesaurus::NCI_ID),
    (nucc::NUCC_URL, nucc::NUCC_ID),
    (dicom::DICOM_URL, dicom::DICOM_ID),
];

/// `CodeSystem.caseSensitive` of the code systems the native importers load,
/// where their publisher or the reference terminology server states one.
///
/// The importers write it into the CodeSystem they create
/// ([`bundle_builder::build_code_system_resource`]). A row an earlier release
/// imported has no `caseSensitive`; for it this is the value read (see
/// `backends::code_case`), so that such a database does not start treating
/// UCUM, DICOM or the HL7 v2 tables as not case sensitive, which is how a
/// code system that says nothing is read.
///
/// * UCUM: the specification's case sensitive (`c/s`) codes are the FHIR
///   codes; `mm` and `Mm` are different units.
/// * DICOM and the HL7 v2 tables: their published CodeSystem resources state
///   `true`.
/// * SNOMED CT, LOINC, ICD-10-CM, ICD-9-CM and the NUCC provider taxonomy:
///   their CodeSystem resources (LOINC's own, and tx.fhir.org's for the
///   others) state `false`.
///
/// RxNorm, NDC, MeSH and the NCI Thesaurus are not listed: no statement was
/// found for them, and they are read as any code system that states nothing.
pub(crate) fn known_case_sensitivity(url: &str) -> Option<bool> {
    const V2_TABLES: &str = "http://terminology.hl7.org/CodeSystem/v2-";
    if url == ucum::UCUM_URL || url == dicom::DICOM_URL || url.starts_with(V2_TABLES) {
        return Some(true);
    }
    [
        snomed_rf2::SNOMED_URL,
        loinc_csv::LOINC_URL,
        icd10_cm::ICD10CM_URL,
        icd9_cm::ICD9CM_URL,
        nucc::NUCC_URL,
    ]
    .contains(&url)
    .then_some(false)
}

use async_trait::async_trait;
use helios_persistence::tenant::TenantContext;

pub use crate::backends::concept_closure::ClosureRebuild;
use crate::error::HtsError;

/// Restricts which translation languages multilingual importers ingest.
///
/// Built from a comma-separated list of BCP-47 tags (`HTS_IMPORT_LANGUAGES`
/// env var / `--languages` CLI flag). An empty list means *no restriction* —
/// every language present in the source archive is imported, which is the
/// historical behavior.
///
/// Matching is BCP-47-aware via [`crate::language::lang_match_rank`], which
/// ranks a stored tag against a configured tag in the preference order
/// "`es-ES`, then `esES`, then `es`/`es*`". Two selection modes are built on it:
///
/// * [`allows`](Self::allows) — a per-tag predicate (any rank matches). Used by
///   importers whose stored designation languages are bare ISO codes (SNOMED
///   RF2 `languageCode`), where there are no regional siblings to disambiguate.
/// * [`resolve_retained`](Self::resolve_retained) — *best-tier* selection over a
///   known set of candidate tags: for each configured tag it keeps only the
///   candidates sharing the best (lowest) rank. So a configured `es-ES` keeps
///   `es-ES` when present (excluding `es-AR`/`es-MX`), but a configured `es`
///   keeps every `es-*`. Used by the LOINC importer, whose linguistic-variant
///   files are region-qualified and enumerable up front.
///
/// The filter only governs *translations* (SNOMED descriptions per language,
/// LOINC linguistic variants); the English content that drives concept
/// displays is never filtered out.
#[derive(Debug, Clone, Default)]
pub struct LanguageFilter {
    /// Normalized (trimmed, lowercased) BCP-47 tags. Empty = allow all.
    tags: Vec<String>,
}

impl LanguageFilter {
    /// Parse a comma-separated tag list. Whitespace around tags is ignored;
    /// empty segments are dropped. An empty or all-whitespace `spec` yields
    /// the allow-all filter.
    pub fn parse(spec: &str) -> Self {
        let mut tags: Vec<String> = spec
            .split(',')
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        tags.sort();
        tags.dedup();
        Self { tags }
    }

    /// `true` when no restriction is configured (every language imported).
    pub fn allows_all(&self) -> bool {
        self.tags.is_empty()
    }

    /// `true` when designations in `language` should be imported.
    pub fn allows(&self, language: &str) -> bool {
        self.allows_all()
            || self
                .tags
                .iter()
                .any(|t| crate::language::lang_matches(t, language))
    }

    /// Best-tier selection over a known set of candidate language tags.
    ///
    /// For each configured tag, finds the best (lowest) match rank achievable
    /// among `available` and keeps every candidate sharing that rank; the
    /// retained set is the union across all configured tags. The allow-all
    /// filter keeps every candidate.
    ///
    /// This is what makes a configured `es-ES` keep only `es-ES` when it is
    /// present (its tier-0 exact match outranks the tier-2 siblings `es-AR` /
    /// `es-MX`), while a configured `es` — which can only ever reach tier 2 —
    /// keeps every `es-*` variant. Returned tags preserve the casing of the
    /// `available` inputs so callers can test membership against the same
    /// strings they passed in.
    pub fn resolve_retained<I, S>(&self, available: I) -> std::collections::HashSet<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let available: Vec<String> = available
            .into_iter()
            .map(|s| s.as_ref().to_string())
            .collect();
        if self.allows_all() {
            return available.into_iter().collect();
        }
        let mut keep = std::collections::HashSet::new();
        for tag in &self.tags {
            let Some(best) = available
                .iter()
                .filter_map(|a| crate::language::lang_match_rank(tag, a))
                .min()
            else {
                continue;
            };
            for a in &available {
                if crate::language::lang_match_rank(tag, a) == Some(best) {
                    keep.insert(a.clone());
                }
            }
        }
        keep
    }

    /// Canonical form of the configured tag list (sorted, lowercased,
    /// comma-joined). Folded into the bootstrap ledger signature so changing
    /// the language set re-triggers imports on the next startup.
    pub fn canonical_spec(&self) -> String {
        self.tags.join(",")
    }
}

/// Parse one CRUD resource strictly. Bulk imports deliberately retain their
/// separate partial-success contract; a resource write must never skip errors.
pub(crate) fn parse_crud_resource(
    resource_type: &str,
    resource: &serde_json::Value,
) -> Result<bundle_parser::ParsedBundle, HtsError> {
    if resource
        .get("resourceType")
        .and_then(serde_json::Value::as_str)
        != Some(resource_type)
    {
        return Err(HtsError::InvalidRequest(format!(
            "Expected resourceType {resource_type}"
        )));
    }
    if let Some(id) = resource.get("id")
        && !id
            .as_str()
            .is_some_and(crate::backends::resource_identity::valid_logical_id)
    {
        return Err(HtsError::InvalidRequest(
            "Resource id must be a valid FHIR id".into(),
        ));
    }
    let bundle = serde_json::json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [{"resource": resource}],
    });
    let bytes =
        serde_json::to_vec(&bundle).map_err(|error| HtsError::InvalidRequest(error.to_string()))?;
    let parsed = bundle_parser::parse_bundle(&bytes)?;
    if !parsed.parse_errors.is_empty() {
        return Err(HtsError::InvalidRequest(parsed.parse_errors.join("; ")));
    }
    if parsed.code_systems.len() + parsed.value_sets.len() + parsed.concept_maps.len() != 1 {
        return Err(HtsError::InvalidRequest(format!(
            "Unsupported resource type: {resource_type}"
        )));
    }
    Ok(parsed)
}

/// Statistics returned from a single import operation.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct ImportStats {
    /// Number of CodeSystem resources successfully imported.
    pub code_systems: u32,
    /// Number of ValueSet resources successfully imported.
    pub value_sets: u32,
    /// Number of ConceptMap resources successfully imported.
    pub concept_maps: u32,
    /// Total number of concept rows inserted.
    pub concepts: u32,
    /// Non-fatal errors (malformed resources, missing fields).
    /// The import continues past these; fatal errors are returned as `Err`.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub errors: Vec<String>,
    /// Resources left out because a REST resource holds their canonical or
    /// id (also listed in `errors`). Unlike a malformed resource, this is a
    /// store condition that can change between imports of the same file.
    ///
    /// A refusal by the authority check is not counted: the stored row comes
    /// from the package that owns the canonical, so importing the same file
    /// again is refused the same way.
    #[serde(skip_serializing_if = "is_zero", default)]
    pub conflicts: u32,
    /// The resources counted in `conflicts`. A chunked import lists a
    /// resource once per chunk that was refused.
    #[serde(skip)]
    pub refused: Vec<RefusedResource>,
    /// Entries of `errors` that describe a server fault, as the position in
    /// `errors` and the text a response carries in its place. `errors` keeps
    /// the full text, which can hold database driver text, for the CLI and
    /// the log. A response is built from [`Self::client_errors`] (#3646).
    #[serde(skip)]
    pub withheld: Vec<(usize, String)>,
}

/// A resource an import left out because a REST resource holds its canonical
/// or id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedResource {
    /// `CodeSystem`, `ValueSet` or `ConceptMap`.
    pub resource_type: String,
    /// The id the resource carries in its source file.
    pub id: String,
    /// Canonical URL.
    pub url: String,
    /// Business version, if the source states one.
    pub version: Option<String>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl ImportStats {
    /// Returns `true` if any non-fatal errors were recorded during import.
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty()
    }

    /// Accumulate counts and errors from another import into this one.
    ///
    /// Used when `hts import <dir>` imports multiple files in sequence and
    /// needs to report an aggregate summary.
    pub fn merge(&mut self, other: ImportStats) {
        self.code_systems = self.code_systems.saturating_add(other.code_systems);
        self.value_sets = self.value_sets.saturating_add(other.value_sets);
        self.concept_maps = self.concept_maps.saturating_add(other.concept_maps);
        self.concepts = self.concepts.saturating_add(other.concepts);
        self.extend_errors(other.errors, other.withheld);
        self.conflicts = self.conflicts.saturating_add(other.conflicts);
        self.refused.extend(other.refused);
    }

    /// Append `errors`, keeping `withheld` pointed at the entries it describes.
    fn extend_errors(&mut self, errors: Vec<String>, withheld: Vec<(usize, String)>) {
        let offset = self.errors.len();
        self.withheld.extend(
            withheld
                .into_iter()
                .map(|(index, text)| (offset + index, text)),
        );
        self.errors.extend(errors);
    }

    /// List in `errors` that the write of one resource failed.
    ///
    /// `errors` gets the full text of `error`. When `error` is a server fault
    /// it is also logged, and [`Self::client_errors`] answers
    /// [`SERVER_FAULT_MESSAGE`](crate::error::SERVER_FAULT_MESSAGE) for the
    /// entry instead.
    pub(crate) fn record_failure(&mut self, resource_type: &str, url: &str, error: &HtsError) {
        if error.is_server_fault() {
            let span = tracing::error_span!("import_resource", resource_type, url);
            span.in_scope(|| error.log_server_fault());
            self.withheld.push((
                self.errors.len(),
                format!(
                    "{resource_type} '{url}' import failed: {}",
                    crate::error::SERVER_FAULT_MESSAGE
                ),
            ));
        }
        self.errors
            .push(format!("{resource_type} '{url}' import failed: {error}"));
    }

    /// `errors` as a response may carry it: an entry for a server fault names
    /// the resource and carries
    /// [`SERVER_FAULT_MESSAGE`](crate::error::SERVER_FAULT_MESSAGE) in place
    /// of the fault's own message. The other entries are unchanged.
    pub fn client_errors(&self) -> Vec<String> {
        let mut errors = self.errors.clone();
        for (index, text) in &self.withheld {
            if let Some(entry) = errors.get_mut(*index) {
                entry.clone_from(text);
            }
        }
        errors
    }

    /// Count a refusal by `check_import_owner` as a conflict and remember
    /// which resource it was. Only these are counted; a refusal by the
    /// authority check inside the writers is listed in `errors` only.
    pub(crate) fn count_owner_refusal(
        &mut self,
        error: &crate::error::HtsError,
        resource_type: &str,
        id: &str,
        url: &str,
        version: Option<&str>,
    ) {
        if matches!(error, crate::error::HtsError::Conflict(_)) {
            self.conflicts = self.conflicts.saturating_add(1);
            self.refused.push(RefusedResource {
                resource_type: resource_type.to_owned(),
                id: id.to_owned(),
                url: url.to_owned(),
                version: version.map(str::to_owned),
            });
        }
    }

    /// Carry over the non-fatal errors and the conflict count of one chunk.
    ///
    /// For importers that write a terminology in several chunks and tally the
    /// resource counts themselves.
    pub fn take_errors(&mut self, chunk: ImportStats) {
        self.extend_errors(chunk.errors, chunk.withheld);
        self.conflicts = self.conflicts.saturating_add(chunk.conflicts);
        self.refused.extend(chunk.refused);
    }
}

/// Outcome of a completed CLI import run.
///
/// Wraps [`ImportStats`] with the format label and wall-clock duration so that
/// `main.rs` can print a consistent summary line regardless of which importer
/// produced the result.
#[derive(Debug)]
pub struct ImportResult {
    /// Counts of imported resources and any non-fatal errors.
    pub stats: ImportStats,
    /// Human-readable format label (e.g. `"hl7-npm"`, `"loinc"`).
    pub format: String,
    /// Total wall-clock time for the import.
    pub duration: std::time::Duration,
}

impl ImportResult {
    /// Build an `ImportResult` from its components.
    pub fn new(
        stats: ImportStats,
        format: impl Into<String>,
        duration: std::time::Duration,
    ) -> Self {
        Self {
            stats,
            format: format.into(),
            duration,
        }
    }
}

/// Backend capability for FHIR Bundle import.
///
/// Separate from [`crate::traits::TerminologyBackend`] so that backends can opt
/// into import support independently.  The `POST /import` HTTP handler requires
/// `B: TerminologyBackend + BundleImportBackend`.
#[async_trait]
pub trait BundleImportBackend: Send + Sync {
    /// Parse a FHIR Bundle (raw JSON bytes) and insert all contained
    /// CodeSystem, ValueSet, and ConceptMap resources into the store.
    ///
    /// Resources are processed in dependency order:
    /// `CodeSystem`s first → `ValueSet`s → `ConceptMap`s.
    async fn import_bundle(
        &self,
        ctx: &TenantContext,
        data: &[u8],
    ) -> Result<ImportStats, HtsError>;

    /// Import an already-parsed bundle, skipping the JSON parse step.
    ///
    /// Filesystem importers that batch large code systems (SNOMED RF2, LOINC)
    /// construct [`bundle_parser::ParsedBundle`] values directly via
    /// `bundle_builder::build_parsed_code_system` and feed them here, avoiding
    /// a serialise→reparse round-trip per batch. Semantics are identical to
    /// [`Self::import_bundle`] after parsing.
    async fn import_parsed(
        &self,
        ctx: &TenantContext,
        parsed: bundle_parser::ParsedBundle,
    ) -> Result<ImportStats, HtsError>;

    /// [`Self::import_bundle`] for one batch of a chunked bulk load: sets
    /// [`bundle_parser::ParsedBundle::defer_closure`] so a code system that
    /// already holds concepts does not get its closure rebuilt after every
    /// batch. The caller must arrange a closure rebuild once the load is done
    /// (the CLI and bootstrap paths run `finalize_after_bootstrap`).
    async fn import_bundle_deferred(
        &self,
        ctx: &TenantContext,
        data: &[u8],
    ) -> Result<ImportStats, HtsError> {
        let mut parsed = bundle_parser::parse_bundle(data)?;
        parsed.defer_closure = true;
        self.import_parsed(ctx, parsed).await
    }

    /// [`Self::import_bundle`] (or [`Self::import_bundle_deferred`] with
    /// `defer_closure`) for a bundle a native importer built from a
    /// publisher's own distribution. Its CodeSystems, ValueSets and
    /// ConceptMaps are ranked [`bundle_parser::AUTHORITY_OWNER`], as
    /// `bundle_builder::build_parsed_code_system` ranks SNOMED CT and LOINC,
    /// so an unattributed import of the same canonical cannot replace them.
    /// A parsed bundle has no package canonical, which would rank them
    /// [`bundle_parser::AUTHORITY_UNKNOWN`], the rank of any other bundle.
    async fn import_native_bundle(
        &self,
        ctx: &TenantContext,
        data: &[u8],
        defer_closure: bool,
    ) -> Result<ImportStats, HtsError> {
        let mut parsed = bundle_parser::parse_bundle(data)?;
        for cs in &mut parsed.code_systems {
            cs.authority_rank = bundle_parser::AUTHORITY_OWNER;
        }
        for vs in &mut parsed.value_sets {
            vs.authority_rank = bundle_parser::AUTHORITY_OWNER;
        }
        for cm in &mut parsed.concept_maps {
            cm.authority_rank = bundle_parser::AUTHORITY_OWNER;
        }
        parsed.defer_closure = defer_closure;
        self.import_parsed(ctx, parsed).await
    }

    /// `true` when the code system at `url` already has at least one concept
    /// stored. Chunked importers call this **once** before a bulk load to decide
    /// whether it is a fresh first-time import (no prior concepts) — in which
    /// case they set [`ParsedBundle::fresh_load`] to skip the pointless
    /// delete-before-reinsert on every concept of every batch.
    ///
    /// The default returns `true` (conservative: assume data may exist, so
    /// deletes are not skipped), keeping any backend that does not override it
    /// correct, if slightly slower.
    async fn code_system_has_concepts(
        &self,
        _ctx: &TenantContext,
        _url: &str,
    ) -> Result<bool, HtsError> {
        Ok(true)
    }

    /// Like [`Self::code_system_has_concepts`], but for the one stored
    /// version `version` of `url`.
    ///
    /// Importers that store several versions under one canonical URL (the
    /// SNOMED CT editions, see [`crate::snomed_edition`]) use this, so a load
    /// of a new version is recognised as fresh even when other versions of the
    /// URL are populated. The default falls back to the URL-wide check, which
    /// is correct but takes the slow path more often.
    async fn code_system_version_has_concepts(
        &self,
        ctx: &TenantContext,
        url: &str,
        _version: &str,
    ) -> Result<bool, HtsError> {
        self.code_system_has_concepts(ctx, url).await
    }

    /// Build `concept_closure` for every system that has hierarchy edges but no
    /// closure rows or a stale one, and return what came of it.
    ///
    /// A deferred batch ([`Self::import_bundle_deferred`], or a parsed bundle
    /// with [`bundle_parser::ParsedBundle::defer_closure`]) keeps the closure
    /// a populated system already has and marks it stale instead of
    /// rebuilding it, because rebuilding after every chunk of a bulk load is
    /// O(n²) — for SNOMED CT that is hours. Readers keep answering from the
    /// kept closure, which does not yet cover the concepts the batch added.
    /// The CLI and bootstrap loads run this once at the end. A *chunked import
    /// into an already-running server* (`POST /import?defer_closure=true`)
    /// has no such end step of its own, so the stale closure stays until a
    /// finalize or the next startup.
    ///
    /// Chunked importers close that gap by calling this once after the final
    /// chunk, which is what `POST /import?finalize=true` does. It is idempotent
    /// and only touches systems whose closure is missing or stale, so a call
    /// on an up-to-date database costs one query.
    ///
    /// A system refused for the size of its closure does not stop the others.
    /// Its content is stored, but requests that need its closure are refused
    /// with [`HtsError::TooCostly`] until it is built or the system is
    /// replaced. The result tells the systems refused in this call from those
    /// refused before and not written since.
    ///
    /// The default does nothing: a backend with no closure table has nothing
    /// to rebuild.
    async fn rebuild_closures(&self) -> Result<ClosureRebuild, HtsError> {
        Ok(ClosureRebuild::default())
    }

    /// [`Self::rebuild_closures`], returning the number of systems rebuilt.
    ///
    /// # Errors
    ///
    /// [`HtsError::TooCostly`], after every other system is done, when one was
    /// refused in this call for the size of its closure.
    async fn rebuild_missing_closures(&self) -> Result<usize, HtsError> {
        self.rebuild_closures().await?.into_result()
    }

    /// Most `concept_closure` rows one code system may take. A write that
    /// needs more, through import or REST, is refused with
    /// [`HtsError::TooCostly`]; a REST write has a lower limit of its own on
    /// top. The default is no limit, for a backend with no closure table.
    fn max_closure_rows(&self) -> usize {
        usize::MAX
    }

    /// Remove all HTS normalized rows for the resource identified by `resource_url`.
    ///
    /// Used when removing an entire canonical terminology, including all its
    /// imported business versions. REST CRUD deletes an exact public ID inside
    /// the resource transaction instead of invoking this bulk-import hook.
    ///
    /// The default implementation is a no-op. Backends that support canonical
    /// removal (e.g. `PostgresTerminologyBackend`) override this.
    async fn delete_normalized(
        &self,
        _resource_type: &str,
        _resource_url: &str,
    ) -> Result<(), HtsError> {
        Ok(())
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::{ImportStats, LanguageFilter};
    use crate::error::HtsError;

    #[test]
    fn owner_refusals_are_listed_and_carried_by_merge_and_take_errors() {
        let mut chunk = ImportStats::default();
        chunk.count_owner_refusal(
            &HtsError::Conflict("held".into()),
            "ValueSet",
            "vs",
            "http://example.org/vs",
            Some("1"),
        );
        chunk.count_owner_refusal(
            &HtsError::StorageError("unrelated".into()),
            "ValueSet",
            "other",
            "http://example.org/other",
            None,
        );
        assert_eq!(chunk.conflicts, 1);
        assert_eq!(chunk.refused.len(), 1);
        assert_eq!(chunk.refused[0].resource_type, "ValueSet");
        assert_eq!(chunk.refused[0].id, "vs");
        assert_eq!(chunk.refused[0].url, "http://example.org/vs");
        assert_eq!(chunk.refused[0].version.as_deref(), Some("1"));

        let mut taken = ImportStats::default();
        taken.take_errors(chunk.clone());
        assert_eq!((taken.conflicts, taken.refused.len()), (1, 1));

        let mut merged = ImportStats::default();
        merged.merge(chunk);
        merged.merge(taken);
        assert_eq!((merged.conflicts, merged.refused.len()), (2, 2));
    }

    #[test]
    fn client_errors_withhold_server_faults_and_keep_the_other_entries() {
        use crate::error::SERVER_FAULT_MESSAGE;

        let mut first = ImportStats::default();
        first.errors.push("ValueSet missing url".into());
        first.record_failure(
            "CodeSystem",
            "http://example.org/cs",
            &HtsError::StorageError("no such table: concepts".into()),
        );
        first.record_failure(
            "ValueSet",
            "http://example.org/vs",
            &HtsError::Conflict("held by a REST resource".into()),
        );

        let mut second = ImportStats::default();
        second.record_failure(
            "ConceptMap",
            "http://example.org/cm",
            &HtsError::Internal("JSON serialization failed".into()),
        );

        let full = [
            "ValueSet missing url",
            "CodeSystem 'http://example.org/cs' import failed: Storage error: no such table: concepts",
            "ValueSet 'http://example.org/vs' import failed: Resource conflict: held by a REST resource",
            "ConceptMap 'http://example.org/cm' import failed: Internal error: JSON serialization failed",
        ];
        let client = [
            full[0].to_string(),
            format!("CodeSystem 'http://example.org/cs' import failed: {SERVER_FAULT_MESSAGE}"),
            full[2].to_string(),
            format!("ConceptMap 'http://example.org/cm' import failed: {SERVER_FAULT_MESSAGE}"),
        ];

        let mut merged = first.clone();
        merged.merge(second.clone());
        assert_eq!(merged.errors, full);
        assert_eq!(merged.client_errors(), client);

        let mut taken = first;
        taken.take_errors(second);
        assert_eq!(taken.errors, full);
        assert_eq!(taken.client_errors(), client);
    }

    #[test]
    fn crud_resource_with_a_key_that_is_not_an_element_name_is_refused() {
        let resource = serde_json::json!({
            "resourceType": "ValueSet",
            "id": "vs",
            "url": "http://example.org/vs",
            "compose": {"include": [{"system": "http://example.org/cs", "not a name": 1}]}
        });
        match super::parse_crud_resource("ValueSet", &resource) {
            Err(crate::error::HtsError::InvalidRequest(message)) => {
                assert!(message.contains("not a name"), "{message}");
            }
            other => panic!("expected InvalidRequest, got ok={}", other.is_ok()),
        }

        let mut valid = resource.clone();
        valid["compose"]["include"][0]
            .as_object_mut()
            .unwrap()
            .remove("not a name");
        assert!(super::parse_crud_resource("ValueSet", &valid).is_ok());
    }

    #[test]
    fn empty_spec_allows_everything() {
        for spec in ["", "  ", ",", " , "] {
            let f = LanguageFilter::parse(spec);
            assert!(f.allows_all(), "spec {spec:?} must be allow-all");
            assert!(f.allows("de"));
            assert!(f.allows("zh-Hans-CN"));
            assert_eq!(f.canonical_spec(), "");
        }
    }

    #[test]
    fn filter_matches_bcp47_in_both_directions() {
        let f = LanguageFilter::parse("de, fr-FR");
        assert!(!f.allows_all());
        // Configured bare tag admits regional variants.
        assert!(f.allows("de"));
        assert!(f.allows("de-DE"));
        // Configured regional tag admits the bare RF2 language code.
        assert!(f.allows("fr"));
        assert!(f.allows("fr-FR"));
        // Unrelated languages are rejected; prefix without a subtag
        // boundary must not match.
        assert!(!f.allows("da"));
        assert!(!f.allows("den"));
    }

    #[test]
    fn canonical_spec_is_sorted_lowercased_deduped() {
        let f = LanguageFilter::parse("FR-fr, de , fr-FR,de");
        assert_eq!(f.canonical_spec(), "de,fr-fr");
    }

    fn sorted(set: std::collections::HashSet<String>) -> Vec<String> {
        let mut v: Vec<String> = set.into_iter().collect();
        v.sort();
        v
    }

    #[test]
    fn resolve_retained_picks_best_tier_per_tag() {
        // The motivating LOINC case: filter `de,es-ES` against the regional
        // linguistic-variant files. `es-ES` is an exact (tier-0) match, so its
        // siblings es-AR/es-MX are excluded; `de` can only reach tier 2, so it
        // keeps every German regional variant.
        let f = LanguageFilter::parse("de,es-ES");
        let available = ["de-AT", "de-DE", "es-AR", "es-ES", "es-MX"];
        assert_eq!(
            sorted(f.resolve_retained(available)),
            vec!["de-AT", "de-DE", "es-ES"]
        );
    }

    #[test]
    fn resolve_retained_bare_tag_keeps_all_regionals() {
        // A bare `es` only ever reaches tier 2, so every es-* sibling ties and
        // is kept — "es or es*".
        let f = LanguageFilter::parse("es");
        let available = ["es-AR", "es-ES", "es-MX"];
        assert_eq!(
            sorted(f.resolve_retained(available)),
            vec!["es-AR", "es-ES", "es-MX"]
        );
    }

    #[test]
    fn resolve_retained_falls_back_to_bare_then_siblings() {
        // No exact es-ES present: the best tier reachable is 2, shared by the
        // bare `es` and the regional siblings, so all of them are kept.
        let f = LanguageFilter::parse("es-ES");
        let available = ["es", "es-AR", "es-MX"];
        assert_eq!(
            sorted(f.resolve_retained(available)),
            vec!["es", "es-AR", "es-MX"]
        );
    }

    #[test]
    fn resolve_retained_allow_all_keeps_everything() {
        let f = LanguageFilter::parse("");
        let available = ["de-DE", "es-MX"];
        assert_eq!(
            sorted(f.resolve_retained(available)),
            vec!["de-DE", "es-MX"]
        );
    }
}
