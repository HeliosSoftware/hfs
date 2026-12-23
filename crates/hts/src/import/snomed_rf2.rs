//! SNOMED CT RF2 importer.
//!
//! Reads a SNOMED CT RF2 distribution ZIP and imports active concepts,
//! preferred terms, and `Is-a` hierarchy edges into the HTS normalized schema.
//!
//! All active descriptions — in every language present in the archive,
//! including per-language description files shipped by national editions —
//! are imported as FHIR `concept.designation` entries tagged with the RF2
//! `languageCode` and a `use` Coding carrying the SNOMED description type
//! (FSN / synonym). Language reference sets are consulted to pick the
//! preferred synonym for the concept `display` (US English, then GB English)
//! and to emit `preferredForLanguage` designations for every
//! refset-preferred synonym — tagged with the synonym's bare RF2 language
//! and, for the known national-edition refsets, a BCP-47 dialect tag
//! (`en-US`, `da-DK`, `fr-CA`, …) — so `displayLanguage` /
//! `Accept-Language` requests resolve to the right term in any language.
//!
//! The imported language set can be restricted via [`LanguageFilter`]
//! (`HTS_IMPORT_LANGUAGES` / `--languages`); excluded per-language
//! Description and Language-refset files are skipped without being parsed,
//! and English is always retained.
//!
//! # ⚠️  LICENSE REQUIRED
//!
//! Real SNOMED CT data requires a license from SNOMED International.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::Path;

use helios_persistence::tenant::TenantContext;
use zip::ZipArchive;

use crate::error::HtsError;
use crate::import::BundleImportBackend;
use crate::import::ImportStats;
use crate::import::LanguageFilter;
use crate::import::bundle_builder::{
    BuilderConcept, BuilderDesignation, BuilderProperty, CodeSystemMeta, build_parsed_code_system,
};
use crate::snomed_edition::{self, ModuleDependencies};

// ── SNOMED CT constants ───────────────────────────────────────────────────────

pub(crate) const SNOMED_URL: &str = snomed_edition::SNOMED_URL;
pub(crate) const SNOMED_ID: &str = "snomed-ct";
/// Prefix of the canonical URL of an association-refset ConceptMap; the
/// refset id follows it.
pub(crate) const SNOMED_ASSOC_MAP_URL_PREFIX: &str = "http://snomed.info/sct?fhir_cm=";
/// Prefix of the id of an association-refset ConceptMap; the refset id
/// follows it.
pub(crate) const SNOMED_ASSOC_MAP_ID_PREFIX: &str = "snomed-assoc-";
const SNOMED_NAME: &str = "SNOMED_CT";
const SNOMED_TITLE: &str = "SNOMED CT";

const TYPE_FSN: &str = "900000000000003001";
const TYPE_SYNONYM: &str = "900000000000013009";
const IS_A_TYPE: &str = "116680003";

/// Language refset acceptability: preferred.
const ACCEPTABILITY_PREFERRED: &str = "900000000000548007";
/// US English language refset.
const REFSET_EN_US: &str = "900000000000509007";
/// GB English language refset.
const REFSET_EN_GB: &str = "900000000000508004";
/// Known language refsets with their BCP-47 dialect tags, covering the
/// published national-edition refsets. SCTIDs follow the dialect map shipped
/// by SNOMED International's Snowstorm server (`search.dialect.config.*`).
/// Refsets whose tag would add nothing over the description's own RF2
/// `languageCode` (e.g. the bare-`de` German refset) are intentionally
/// absent — every refset-preferred synonym already receives a
/// `preferredForLanguage` designation in its bare language.
const LANG_REFSET_DIALECTS: &[(&str, &str)] = &[
    (REFSET_EN_US, "en-US"),
    (REFSET_EN_GB, "en-GB"),
    ("554461000005103", "da-DK"),
    ("32570271000036106", "en-AU"),
    ("19491000087109", "en-CA"),
    ("21000220103", "en-IE"),
    ("271000210107", "en-NZ"),
    ("5641000179103", "es-UY"),
    ("71000181105", "et-EE"),
    ("21000172104", "fr-BE"),
    ("20581000087109", "fr-CA"),
    ("10031000315102", "fr-FR"),
    ("61000202103", "nb-NO"),
    ("91000202106", "nn-NO"),
    ("31000172101", "nl-BE"),
    ("31000146106", "nl-NL"),
    ("46011000052107", "sv-SE"),
];

/// FHIR designation-use system for `preferredForLanguage` (matches the
/// coding the `$expand` displayLanguage swap emits).
const HL7_TERM_MAINT_INFRA: &str = "http://terminology.hl7.org/CodeSystem/hl7TermMaintInfra";

/// Map from concept code to a list of `(type_id, destination_code)` pairs.
type RoleProps = HashMap<String, Vec<(String, String)>>;

/// Known SNOMED association refset IDs with their FHIR equivalence codes.
/// Each entry is (refset_id, fhir_equivalence, label_for_logging).
const ASSOC_REFSET_EQUIVALENCES: &[(&str, &str, &str)] = &[
    ("900000000000526001", "replaced-by", "REPLACED_BY"),
    ("900000000000527005", "equal", "SAME_AS"),
    ("900000000000528000", "wider", "WAS_A"),
    ("900000000000523009", "inexact", "POSSIBLY_EQUIVALENT_TO"),
];

// ── Public entry point ────────────────────────────────────────────────────────

/// One active RF2 description row.
#[derive(Debug, Clone)]
struct ParsedDescription {
    desc_id: String,
    concept_id: String,
    language: String,
    type_id: String,
    term: String,
}

/// Owned designation, converted to a borrowed [`BuilderDesignation`] per batch.
#[derive(Debug, Clone)]
struct OwnedDesignation {
    /// BCP-47 tag — RF2 `languageCode` (`en`, `de`, …) or a dialect tag
    /// (`en-US`) for language-refset-preferred synonyms.
    language: String,
    use_system: &'static str,
    /// SNOMED description type id, or `preferredForLanguage`.
    use_code: String,
    value: String,
}

/// Display term plus designations for one concept.
#[derive(Debug, Clone, Default)]
struct ConceptTerms {
    display: String,
    designations: Vec<OwnedDesignation>,
}

#[derive(Debug)]
struct SnomedParseResult {
    /// concept id → display term + designations.
    concept_terms: HashMap<String, ConceptTerms>,
    /// (child, parent) is-a edges.
    is_a_edges: Vec<(String, String)>,
    /// source_concept_id → Vec<(type_id, destination_concept_id)> for non-IS_A relationships.
    role_relationships: RoleProps,
    /// refset_id → Vec<(source_concept_id, target_concept_id)> from association refset files.
    association_refsets: RoleProps,
    release_version: Option<String>,
    /// SCTID of the edition's module (see [`detect_edition_module`]).
    edition_module: String,
    parse_errors: Vec<String>,
}

/// Options for [`import_snomed_rf2_with_options`].
#[derive(Debug, Clone, Default)]
pub struct SnomedImportOptions {
    /// SCTID of the edition's module, overriding the detection from the
    /// archive (see [`detect_edition_module`]). It becomes part of the stored
    /// version, `http://snomed.info/sct/{edition}/version/{date}`.
    pub edition: Option<String>,
}

/// Import a SNOMED CT RF2 distribution ZIP through the given backend.
///
/// `languages` restricts which description languages are ingested as
/// designations (see [`LanguageFilter`]). English descriptions are always
/// retained because concept display selection and the `en-US`/`en-GB`
/// preference chain depend on them.
///
/// The release is stored with the version
/// `http://snomed.info/sct/{edition}/version/{date}`, the edition detected
/// from the archive. [`import_snomed_rf2_with_options`] can name it instead.
pub async fn import_snomed_rf2(
    backend: &dyn BundleImportBackend,
    ctx: &TenantContext,
    path: &Path,
    batch_size: usize,
    dry_run: bool,
    languages: &LanguageFilter,
) -> Result<ImportStats, HtsError> {
    import_snomed_rf2_with_options(
        backend,
        ctx,
        path,
        batch_size,
        dry_run,
        languages,
        &SnomedImportOptions::default(),
    )
    .await
}

/// [`import_snomed_rf2`] with [`SnomedImportOptions`].
pub async fn import_snomed_rf2_with_options(
    backend: &dyn BundleImportBackend,
    ctx: &TenantContext,
    path: &Path,
    batch_size: usize,
    dry_run: bool,
    languages: &LanguageFilter,
    options: &SnomedImportOptions,
) -> Result<ImportStats, HtsError> {
    const FORMAT: &str = "snomed-rf2";
    let batch_size = batch_size.max(1);

    let edition_override = match options.edition.as_deref().map(str::trim) {
        Some(edition) if !snomed_edition::is_sctid(edition) => {
            return Err(HtsError::InvalidRequest(format!(
                "SNOMED CT edition must be a module id (6-18 digits), got '{edition}'"
            )));
        }
        edition => edition.map(str::to_owned),
    };

    let path_owned = path.to_path_buf();
    let languages = languages.clone();
    let parsed = tokio::task::spawn_blocking(move || -> Result<SnomedParseResult, HtsError> {
        let Rf2Paths {
            concept: concept_path,
            descriptions: desc_paths,
            relationship: rel_path,
            association_refsets: assoc_refset_paths,
            language_refsets: lang_refset_paths,
            module_dependencies: dependency_paths,
        } = find_rf2_paths(&path_owned, &languages)?;

        let edition_module = match edition_override {
            Some(edition) => edition,
            None => {
                detect_edition_module(&path_owned, &concept_path, &desc_paths, &dependency_paths)?
            }
        };

        tracing::info!(
            concept_file = %concept_path,
            description_files = desc_paths.len(),
            relationship_file = %rel_path,
            assoc_refset_files = assoc_refset_paths.len(),
            lang_refset_files = lang_refset_paths.len(),
            "Located RF2 files in archive"
        );

        let mut parse_errors: Vec<String> = Vec::new();

        let active_concepts = {
            let mut zip = open_zip(&path_owned)?;
            let entry = zip
                .by_name(&concept_path)
                .map_err(|e| HtsError::InvalidRequest(format!("Cannot open concept file: {e}")))?;
            parse_active_concepts(BufReader::new(entry), &mut parse_errors)
        };

        let concept_terms = {
            let mut by_desc_id: HashMap<String, (usize, ParsedDescription)> = HashMap::new();
            let mut next_order = 0usize;
            for desc_path in &desc_paths {
                let mut zip = open_zip(&path_owned)?;
                let entry = zip.by_name(desc_path).map_err(|e| {
                    HtsError::InvalidRequest(format!("Cannot open description file: {e}"))
                })?;
                parse_descriptions(
                    BufReader::new(entry),
                    &active_concepts,
                    &languages,
                    &mut next_order,
                    &mut by_desc_id,
                    &mut parse_errors,
                );
            }

            let mut preferred_in: HashMap<String, HashSet<String>> = HashMap::new();
            for refset_path in &lang_refset_paths {
                let mut zip = open_zip(&path_owned)?;
                let entry = zip.by_name(refset_path).map_err(|e| {
                    HtsError::InvalidRequest(format!("Cannot open language refset file: {e}"))
                })?;
                parse_language_refsets(BufReader::new(entry), &mut preferred_in, &mut parse_errors);
            }

            build_concept_terms(by_desc_id, &preferred_in, &active_concepts)
        };

        let (is_a_edges, role_relationships) = {
            let mut zip = open_zip(&path_owned)?;
            let entry = zip.by_name(&rel_path).map_err(|e| {
                HtsError::InvalidRequest(format!("Cannot open relationship file: {e}"))
            })?;
            parse_relationships(BufReader::new(entry), &active_concepts, &mut parse_errors)
        };

        let association_refsets = {
            let mut merged: RoleProps = HashMap::new();
            for refset_path in &assoc_refset_paths {
                let mut zip = open_zip(&path_owned)?;
                let entry = zip.by_name(refset_path).map_err(|e| {
                    HtsError::InvalidRequest(format!("Cannot open association refset file: {e}"))
                })?;
                let partial = parse_association_refsets(BufReader::new(entry), &mut parse_errors);
                for (refset_id, mappings) in partial {
                    merged.entry(refset_id).or_default().extend(mappings);
                }
            }
            merged
        };

        let release_version = extract_release_date(&concept_path);

        Ok(SnomedParseResult {
            concept_terms,
            is_a_edges,
            role_relationships,
            association_refsets,
            release_version,
            edition_module,
            parse_errors,
        })
    })
    .await
    .map_err(|e| HtsError::Internal(format!("SNOMED parser panicked: {e}")))??;

    let SnomedParseResult {
        concept_terms,
        is_a_edges,
        role_relationships,
        association_refsets,
        release_version,
        edition_module,
        parse_errors,
    } = parsed;

    let meta_version = stored_version(&edition_module, release_version.as_deref());
    tracing::info!(
        edition = %edition_module,
        version = %meta_version,
        "SNOMED CT edition of the archive"
    );

    let concept_count = concept_terms.len() as u32;
    let edge_count = is_a_edges.len();
    let role_count: usize = role_relationships.values().map(|v| v.len()).sum();
    let assoc_count: usize = association_refsets.values().map(|v| v.len()).sum();

    let mut stats = ImportStats {
        code_systems: 1,
        errors: parse_errors,
        ..Default::default()
    };

    if dry_run {
        stats.concepts = concept_count;
        eprintln!(
            "[{FORMAT}] dry-run — would import {concept_count} concepts, {edge_count} Is-a edges, \
             {role_count} role relationships, {assoc_count} association refset mappings \
             as version {meta_version}"
        );
        return Ok(stats);
    }

    // Build child → parents map.
    let mut parents_of: HashMap<String, Vec<String>> = HashMap::new();
    for (child, parent) in &is_a_edges {
        parents_of
            .entry(child.clone())
            .or_default()
            .push(parent.clone());
    }

    let meta = CodeSystemMeta {
        id: SNOMED_ID,
        url: SNOMED_URL,
        version: Some(&meta_version),
        name: Some(SNOMED_NAME),
        title: Some(SNOMED_TITLE),
        status: "active",
        content: "complete",
    };

    // Probe once before loading: a SNOMED edition is overwhelmingly the largest
    // designation source, so skipping the per-concept delete-before-reinsert on
    // a fresh load is the biggest single import win. Probe by canonical URL and
    // version — when this release has no concepts yet every concept is
    // brand-new, even if other editions or releases are loaded. A re-import of
    // the same release keeps the safe replacement path. Probe failure falls
    // back to the safe path.
    let fresh_load = !backend
        .code_system_version_has_concepts(ctx, SNOMED_URL, &meta_version)
        .await
        .unwrap_or(true);

    // Seed empty CodeSystem.
    let mut seed = build_parsed_code_system(&meta, &[]);
    seed.defer_closure = true;
    let seed_stats = backend.import_parsed(ctx, seed).await?;
    stats.code_systems = seed_stats.code_systems;
    stats.take_errors(seed_stats);

    let concept_list: Vec<(String, ConceptTerms)> = concept_terms.into_iter().collect();
    let total = concept_list.len();
    let total_batches = total.div_ceil(batch_size).max(1);

    for (i, chunk) in concept_list.chunks(batch_size).enumerate() {
        let extras_per: Vec<Vec<BuilderProperty<'_>>> = chunk
            .iter()
            .map(|(code, _)| {
                // Additional parent edges (beyond the first, which goes in parent_code).
                let parent_extras = parents_of
                    .get(code)
                    .map(|parents| {
                        parents
                            .iter()
                            .skip(1)
                            .map(|p| BuilderProperty {
                                code: "parent",
                                value_key: "valueCode",
                                value: p.as_str(),
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();

                // Non-IS_A role relationships stored as concept properties.
                let role_extras = role_relationships
                    .get(code)
                    .map(|roles| {
                        roles
                            .iter()
                            .map(|(type_id, dest_id)| BuilderProperty {
                                code: type_id.as_str(),
                                value_key: "valueCode",
                                value: dest_id.as_str(),
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();

                [parent_extras, role_extras].concat()
            })
            .collect();

        let desig_sets: Vec<Vec<BuilderDesignation<'_>>> = chunk
            .iter()
            .map(|(_, terms)| {
                terms
                    .designations
                    .iter()
                    .map(|d| BuilderDesignation {
                        language: Some(d.language.as_str()),
                        use_system: Some(d.use_system),
                        use_code: Some(d.use_code.as_str()),
                        value: d.value.as_str(),
                    })
                    .collect()
            })
            .collect();

        let builder: Vec<BuilderConcept<'_>> = chunk
            .iter()
            .enumerate()
            .map(|(idx, (code, terms))| BuilderConcept {
                code: code.as_str(),
                display: Some(terms.display.as_str()).filter(|s| !s.is_empty()),
                parent_code: parents_of
                    .get(code)
                    .and_then(|p| p.first().map(|s| s.as_str())),
                extra_properties: extras_per[idx].as_slice(),
                designations: desig_sets[idx].as_slice(),
                ..Default::default()
            })
            .collect();

        let mut parsed = build_parsed_code_system(&meta, &builder);
        parsed.fresh_load = fresh_load;
        parsed.defer_closure = true;
        let chunk_stats = backend.import_parsed(ctx, parsed).await?;
        stats.take_errors(chunk_stats);
        stats.concepts += chunk.len() as u32;

        eprintln!(
            "[{FORMAT}] concept batch {}/{total_batches} — +{} concepts (total: {})",
            i + 1,
            chunk.len(),
            stats.concepts
        );
    }

    // Import association refsets as ConceptMap resources.
    if !association_refsets.is_empty() {
        eprintln!(
            "[{FORMAT}] importing {} association refset(s) as ConceptMaps…",
            association_refsets.len()
        );
        for (refset_id, mappings) in &association_refsets {
            let equivalence = ASSOC_REFSET_EQUIVALENCES
                .iter()
                .find(|(id, _, _)| *id == refset_id.as_str())
                .map(|(_, eq, _)| *eq)
                .unwrap_or("related-to");

            let bytes = build_assoc_refset_concept_map_bundle(
                refset_id,
                equivalence,
                mappings,
                &meta_version,
            );
            let cm_stats = backend.import_native_bundle(ctx, &bytes, false).await?;
            stats.concept_maps += cm_stats.concept_maps;
            stats.take_errors(cm_stats);
            eprintln!(
                "[{FORMAT}] imported ConceptMap for refset {refset_id} ({} mappings, equivalence={equivalence})",
                mappings.len()
            );
        }
    }

    Ok(stats)
}

/// The version a release is stored under: the edition's version URI. An archive
/// whose file names carry no release date keeps the old `current` label, since
/// a version URI needs a date.
fn stored_version(edition: &str, date: Option<&str>) -> String {
    match date {
        Some(date) => snomed_edition::version_uri(edition, date),
        None => "current".to_owned(),
    }
}

/// The version [`import_snomed_rf2`] stores the archive under, without
/// importing it.
pub async fn detect_snomed_version(
    path: &Path,
    languages: &LanguageFilter,
) -> Result<String, HtsError> {
    let path = path.to_path_buf();
    let languages = languages.clone();
    tokio::task::spawn_blocking(move || {
        let paths = find_rf2_paths(&path, &languages)?;
        let edition = detect_edition_module(
            &path,
            &paths.concept,
            &paths.descriptions,
            &paths.module_dependencies,
        )?;
        let date = extract_release_date(&paths.concept);
        Ok(stored_version(&edition, date.as_deref()))
    })
    .await
    .map_err(|e| HtsError::Internal(format!("SNOMED edition detection panicked: {e}")))?
}

// ── ZIP helpers ───────────────────────────────────────────────────────────────

fn open_zip(path: &Path) -> Result<ZipArchive<std::fs::File>, HtsError> {
    let file = std::fs::File::open(path)
        .map_err(|e| HtsError::InvalidRequest(format!("Cannot open {}: {e}", path.display())))?;
    ZipArchive::new(file)
        .map_err(|e| HtsError::InvalidRequest(format!("Not a valid ZIP archive: {e}")))
}

/// When an archive carries Full/Snapshot/Delta variants of the same content
/// (the standard RF2 distribution layout), keep only the Snapshot files so a
/// component's state is read exactly once.
fn prefer_snapshot(paths: Vec<String>) -> Vec<String> {
    let snapshots: Vec<String> = paths
        .iter()
        .filter(|p| p.to_lowercase().contains("snapshot"))
        .cloned()
        .collect();
    if snapshots.is_empty() {
        paths
    } else {
        snapshots
    }
}

/// Why a file does not hold the current state of its components, when it is of
/// the Full or the Delta variant: it lies in a `Full` or `Delta` directory, or
/// the content part of its name ends so
/// (`sct2_Concept_SpanishExtensionFull_INT_20250101.txt`).
fn not_current_state(path: &str) -> Option<&'static str> {
    let lower = path.to_lowercase();
    if lower.contains("snapshot") {
        return None;
    }
    lower.split(['/', '_']).find_map(|part| {
        let content = part.split('-').next().unwrap_or(part);
        if content.ends_with("full") {
            Some("holds the full history of its components")
        } else if content.ends_with("delta") {
            Some("holds only the components that changed in the release")
        } else {
            None
        }
    })
}

/// Pick a single file from candidate paths, preferring Snapshot variants and
/// sorting for determinism. Production RF2 ZIPs ship `Full/` and `Snapshot/`
/// side by side; the other variants must not be parsed by the
/// snapshot-oriented single-pass parsers, and [`find_rf2_paths`] refuses an
/// archive that has nothing else.
fn pick_single(paths: Vec<String>) -> Option<String> {
    let mut paths = prefer_snapshot(paths);
    paths.sort();
    paths.into_iter().next()
}

/// `true` when descriptions in RF2 language `tag` should be imported under
/// `filter`. English always passes — display selection and the
/// `en-US`/`en-GB` preference chain depend on the English descriptions and
/// language refsets.
fn language_retained(filter: &LanguageFilter, tag: &str) -> bool {
    crate::language::lang_matches("en", tag) || filter.allows(tag)
}

/// Extract the language tag from an RF2 Description / Language-refset file
/// name, e.g. `sct2_Description_Snapshot-en_INT_20240101.txt` → `en`,
/// `der2_cRefset_LanguageSnapshot-da_DK1000005_20240331.txt` → `da`.
/// Returns `None` when the name carries no recognizable tag (such files are
/// kept and filtered row-by-row instead).
fn rf2_filename_language(path: &str) -> Option<String> {
    let fname = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    for marker in ["snapshot-", "full-", "delta-"] {
        if let Some(pos) = fname.find(marker) {
            let tag: String = fname[pos + marker.len()..]
                .chars()
                .take_while(|c| c.is_ascii_alphabetic() || *c == '-')
                .collect();
            if !tag.is_empty() {
                return Some(tag);
            }
        }
    }
    None
}

/// Drop files whose filename language tag is excluded by `filter`. Files
/// without a recognizable tag are kept (their rows are filtered during
/// parsing instead).
fn retain_languages(paths: Vec<String>, filter: &LanguageFilter) -> Vec<String> {
    if filter.allows_all() {
        return paths;
    }
    paths
        .into_iter()
        .filter(|p| {
            let keep = rf2_filename_language(p)
                .map(|tag| language_retained(filter, &tag))
                .unwrap_or(true);
            if !keep {
                tracing::info!(file = %p, "skipping RF2 file excluded by language filter");
            }
            keep
        })
        .collect()
}

/// The entries of an RF2 archive that the import reads.
struct Rf2Paths {
    concept: String,
    descriptions: Vec<String>,
    relationship: String,
    association_refsets: Vec<String>,
    language_refsets: Vec<String>,
    module_dependencies: Vec<String>,
}

fn find_rf2_paths(path: &Path, languages: &LanguageFilter) -> Result<Rf2Paths, HtsError> {
    let mut zip = open_zip(path)?;

    let mut concept_paths: Vec<String> = Vec::new();
    let mut desc_paths: Vec<String> = Vec::new();
    let mut rel_paths: Vec<String> = Vec::new();
    let mut assoc_refset_paths: Vec<String> = Vec::new();
    let mut lang_refset_paths: Vec<String> = Vec::new();
    let mut dependency_paths: Vec<String> = Vec::new();

    for i in 0..zip.len() {
        let entry = zip
            .by_index(i)
            .map_err(|e| HtsError::InvalidRequest(format!("ZIP entry error: {e}")))?;
        let name = entry
            .name()
            .map_err(|e| HtsError::InvalidRequest(format!("ZIP entry name error: {e}")))?
            .into_owned();

        if !name.ends_with(".txt") {
            continue;
        }
        let lower = name.to_lowercase();
        if lower.contains("refset") {
            if lower.contains("association") {
                assoc_refset_paths.push(name);
            } else if lower.contains("language") {
                lang_refset_paths.push(name);
            } else if lower.contains("moduledependency") {
                dependency_paths.push(name);
            }
            continue;
        }

        if lower.contains("concept_") {
            concept_paths.push(name);
        } else if lower.contains("description_") {
            desc_paths.push(name);
        } else if lower.contains("relationship_") && !lower.contains("statedrelationship") {
            rel_paths.push(name);
        }
    }

    // National editions ship one Description file per language; sort for a
    // deterministic read order across platforms. Files in languages excluded
    // by the import filter are dropped here so they are never parsed.
    let mut desc_paths = retain_languages(prefer_snapshot(desc_paths), languages);
    desc_paths.sort();
    let mut lang_refset_paths = retain_languages(prefer_snapshot(lang_refset_paths), languages);
    lang_refset_paths.sort();
    let mut assoc_refset_paths = prefer_snapshot(assoc_refset_paths);
    assoc_refset_paths.sort();

    if desc_paths.is_empty() {
        return Err(HtsError::InvalidRequest(
            "No Description RF2 file found. Expected a file containing 'Description_' in its path."
                .into(),
        ));
    }

    let paths = Rf2Paths {
        concept: pick_single(concept_paths).ok_or_else(|| {
            HtsError::InvalidRequest(
                "No Concept RF2 file found. Expected a file containing 'Concept_' in its path."
                    .into(),
            )
        })?,
        descriptions: desc_paths,
        relationship: pick_single(rel_paths).ok_or_else(|| {
            HtsError::InvalidRequest(
                "No Relationship RF2 file found. Expected a file containing 'Relationship_' in its path."
                    .into(),
            )
        })?,
        association_refsets: assoc_refset_paths,
        language_refsets: lang_refset_paths,
        module_dependencies: prefer_snapshot(dependency_paths),
    };

    // The parsers take each row as current and the rows as the whole release:
    // the history in a Full file would bring back retired relationships and
    // associations, and a Delta file would store a part of the release as all
    // of it. The module dependencies are read by effective time and only name
    // the edition, so they may come from either.
    let refused = [&paths.concept, &paths.relationship]
        .into_iter()
        .chain(&paths.descriptions)
        .chain(&paths.association_refsets)
        .chain(&paths.language_refsets)
        .find_map(|path| not_current_state(path).map(|reason| (path, reason)));
    if let Some((path, reason)) = refused {
        return Err(HtsError::InvalidRequest(format!(
            "'{path}' {reason} and the archive has no Snapshot file for them. Import an archive \
             with the Snapshot files of the release."
        )));
    }
    Ok(paths)
}

// ── RF2 parsers ───────────────────────────────────────────────────────────────

fn parse_active_concepts(reader: impl BufRead, errors: &mut Vec<String>) -> HashSet<String> {
    let mut active = HashSet::new();

    for (line_num, line_result) in reader.lines().enumerate() {
        let line = match line_result {
            Ok(l) => l,
            Err(_) => continue,
        };
        if line_num == 0 || line.is_empty() {
            continue;
        }

        let parts: Vec<&str> = line.splitn(6, '\t').collect();
        if parts.len() < 3 {
            errors.push(format!(
                "Concept RF2 line {}: expected ≥3 fields, got {} — skipped",
                line_num + 1,
                parts.len()
            ));
            continue;
        }

        let id = parts[0].trim().to_string();
        let is_active = parts[2].trim() == "1";

        if is_active {
            active.insert(id);
        } else {
            active.remove(&id);
        }
    }
    active
}

/// Parse one RF2 Description file into `by_desc_id`, keyed on description id
/// so re-stated rows (Full files, overlapping releases) keep last-state-wins
/// semantics. Inactive rows remove any earlier state. `next_order` preserves
/// first-seen file order for stable designation ordering.
fn parse_descriptions(
    reader: impl BufRead,
    active_concepts: &HashSet<String>,
    languages: &LanguageFilter,
    next_order: &mut usize,
    by_desc_id: &mut HashMap<String, (usize, ParsedDescription)>,
    errors: &mut Vec<String>,
) {
    for (line_num, line_result) in reader.lines().enumerate() {
        let line = match line_result {
            Ok(l) => l,
            Err(_) => continue,
        };
        if line_num == 0 || line.is_empty() {
            continue;
        }

        let parts: Vec<&str> = line.splitn(10, '\t').collect();
        if parts.len() < 9 {
            errors.push(format!(
                "Description RF2 line {}: expected ≥9 fields, got {} — skipped",
                line_num + 1,
                parts.len()
            ));
            continue;
        }

        let desc_id = parts[0].trim();
        let active = parts[2].trim() == "1";
        let concept_id = parts[4].trim();
        let language = parts[5].trim();
        let type_id = parts[6].trim();
        let term = parts[7].trim();

        if !active {
            by_desc_id.remove(desc_id);
            continue;
        }
        if !active_concepts.contains(concept_id) || term.is_empty() {
            continue;
        }
        // Row-level language gate for mixed-language Description files
        // (file-level filtering already dropped per-language files whose
        // name carries an excluded tag).
        if !language_retained(languages, language) {
            continue;
        }

        let desc = ParsedDescription {
            desc_id: desc_id.to_string(),
            concept_id: concept_id.to_string(),
            language: language.to_string(),
            type_id: type_id.to_string(),
            term: term.to_string(),
        };
        match by_desc_id.entry(desc_id.to_string()) {
            std::collections::hash_map::Entry::Occupied(mut e) => {
                e.get_mut().1 = desc;
            }
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert((*next_order, desc));
                *next_order += 1;
            }
        }
    }
}

/// Parse an RF2 Language refset file, recording which descriptions are
/// *preferred* in which language refset.
///
/// Columns: `id effectiveTime active moduleId refsetId referencedComponentId
/// acceptabilityId`.
fn parse_language_refsets(
    reader: impl BufRead,
    preferred_in: &mut HashMap<String, HashSet<String>>,
    errors: &mut Vec<String>,
) {
    for (line_num, line_result) in reader.lines().enumerate() {
        let line = match line_result {
            Ok(l) => l,
            Err(_) => continue,
        };
        if line_num == 0 || line.is_empty() {
            continue;
        }

        let parts: Vec<&str> = line.splitn(8, '\t').collect();
        if parts.len() < 7 {
            errors.push(format!(
                "Language refset line {}: expected ≥7 fields, got {} — skipped",
                line_num + 1,
                parts.len()
            ));
            continue;
        }

        let active = parts[2].trim() == "1";
        let refset_id = parts[4].trim();
        let desc_id = parts[5].trim();
        let acceptability = parts[6].trim();

        if desc_id.is_empty() || refset_id.is_empty() {
            continue;
        }
        let entry = preferred_in.entry(desc_id.to_string()).or_default();
        if active && acceptability == ACCEPTABILITY_PREFERRED {
            entry.insert(refset_id.to_string());
        } else {
            // Inactive or demoted-to-acceptable rows revoke a previously
            // recorded preference (last-state-wins across Full files).
            entry.remove(refset_id);
        }
    }
}

/// Assemble per-concept display + designations from parsed descriptions.
///
/// Display selection: US-preferred English synonym → GB-preferred → any
/// refset-preferred English synonym → first English synonym → English FSN →
/// first synonym in any language → first FSN in any language.
///
/// Designations carry every active description (all languages), synonyms
/// before FSNs and refset-preferred terms first within each group, so
/// language-keyed first-match lookups resolve to the preferred term.
/// Every refset-preferred synonym additionally gets a `preferredForLanguage`
/// designation in its bare RF2 language, plus dialect-tagged copies
/// (`en-US`, `da-DK`, `fr-CA`, …) for refsets in [`LANG_REFSET_DIALECTS`].
fn build_concept_terms(
    by_desc_id: HashMap<String, (usize, ParsedDescription)>,
    preferred_in: &HashMap<String, HashSet<String>>,
    active_concepts: &HashSet<String>,
) -> HashMap<String, ConceptTerms> {
    let is_preferred_in = |desc: &ParsedDescription, refset: &str| {
        preferred_in
            .get(&desc.desc_id)
            .is_some_and(|s| s.contains(refset))
    };
    let is_preferred_any = |desc: &ParsedDescription| {
        preferred_in
            .get(&desc.desc_id)
            .is_some_and(|s| !s.is_empty())
    };

    // Group by concept, preserving file order.
    let mut by_concept: HashMap<String, Vec<(usize, ParsedDescription)>> = HashMap::new();
    for (_, (order, desc)) in by_desc_id {
        by_concept
            .entry(desc.concept_id.clone())
            .or_default()
            .push((order, desc));
    }

    let mut terms: HashMap<String, ConceptTerms> = HashMap::with_capacity(active_concepts.len());
    for (concept_id, mut descs) in by_concept {
        // Synonyms before FSNs before anything else; refset-preferred first
        // within each group; original file order as the tie-breaker.
        descs.sort_by_key(|(order, d)| {
            let type_rank = match d.type_id.as_str() {
                TYPE_SYNONYM => 0u8,
                TYPE_FSN => 1,
                _ => 2,
            };
            (type_rank, u8::from(!is_preferred_any(d)), *order)
        });

        let en_synonym = |pred: &dyn Fn(&ParsedDescription) -> bool| {
            descs
                .iter()
                .find(|(_, d)| d.language == "en" && d.type_id == TYPE_SYNONYM && pred(d))
                .map(|(_, d)| d.term.clone())
        };
        let first_term = |pred: &dyn Fn(&ParsedDescription) -> bool| {
            descs
                .iter()
                .find(|(_, d)| pred(d))
                .map(|(_, d)| d.term.clone())
        };

        let display = en_synonym(&|d| is_preferred_in(d, REFSET_EN_US))
            .or_else(|| en_synonym(&|d| is_preferred_in(d, REFSET_EN_GB)))
            .or_else(|| en_synonym(&|d| is_preferred_any(d)))
            .or_else(|| en_synonym(&|_| true))
            .or_else(|| first_term(&|d| d.language == "en" && d.type_id == TYPE_FSN))
            .or_else(|| first_term(&|d| d.type_id == TYPE_SYNONYM))
            .or_else(|| first_term(&|d| d.type_id == TYPE_FSN))
            .unwrap_or_default();

        let mut designations: Vec<OwnedDesignation> = Vec::with_capacity(descs.len());
        for (_, d) in &descs {
            designations.push(OwnedDesignation {
                language: d.language.clone(),
                use_system: SNOMED_URL,
                use_code: d.type_id.clone(),
                value: d.term.clone(),
            });
            if d.type_id == TYPE_SYNONYM && is_preferred_any(d) {
                // One `preferredForLanguage` per distinct BCP-47 tag: the
                // known-dialect tags of the refsets this synonym is preferred
                // in (sorted for determinism), plus the bare RF2
                // `languageCode` so preference stays queryable for editions
                // whose refset is not in the dialect table (German, Spanish,
                // Swiss, …).
                let mut tags: Vec<&str> = LANG_REFSET_DIALECTS
                    .iter()
                    .filter(|(refset_id, _)| is_preferred_in(d, refset_id))
                    .map(|(_, dialect)| *dialect)
                    .collect();
                tags.push(d.language.as_str());
                tags.sort_unstable();
                tags.dedup();
                for tag in tags {
                    designations.push(OwnedDesignation {
                        language: tag.to_string(),
                        use_system: HL7_TERM_MAINT_INFRA,
                        use_code: "preferredForLanguage".to_string(),
                        value: d.term.clone(),
                    });
                }
            }
        }

        terms.insert(
            concept_id,
            ConceptTerms {
                display,
                designations,
            },
        );
    }

    // Active concepts without any description keep an (empty-display) entry.
    for concept_id in active_concepts {
        terms.entry(concept_id.clone()).or_default();
    }
    terms
}

/// Parse the RF2 Relationship file, returning both IS_A edges and role relationships.
///
/// Returns `(is_a_edges, role_props)` where:
/// - `is_a_edges`: Vec of `(child_code, parent_code)` for active IS_A relationships.
/// - `role_props`: Map of `source_code → Vec<(type_id, destination_code)>` for all
///   other active relationships where both endpoints are active concepts.
fn parse_relationships(
    reader: impl BufRead,
    active_concepts: &HashSet<String>,
    errors: &mut Vec<String>,
) -> (Vec<(String, String)>, RoleProps) {
    let mut is_a_edges: Vec<(String, String)> = Vec::new();
    let mut is_a_seen: HashSet<(String, String)> = HashSet::new();
    let mut role_props: RoleProps = HashMap::new();

    for (line_num, line_result) in reader.lines().enumerate() {
        let line = match line_result {
            Ok(l) => l,
            Err(_) => continue,
        };
        if line_num == 0 || line.is_empty() {
            continue;
        }

        let parts: Vec<&str> = line.splitn(11, '\t').collect();
        if parts.len() < 9 {
            errors.push(format!(
                "Relationship RF2 line {}: expected ≥9 fields, got {} — skipped",
                line_num + 1,
                parts.len()
            ));
            continue;
        }

        let active = parts[2].trim() == "1";
        let source = parts[4].trim();
        let destination = parts[5].trim();
        let type_id = parts[7].trim();

        if !active || !active_concepts.contains(source) || !active_concepts.contains(destination) {
            continue;
        }

        if type_id == IS_A_TYPE {
            let edge = (source.to_string(), destination.to_string());
            if is_a_seen.insert(edge.clone()) {
                is_a_edges.push(edge);
            }
        } else {
            role_props
                .entry(source.to_string())
                .or_default()
                .push((type_id.to_string(), destination.to_string()));
        }
    }

    (is_a_edges, role_props)
}

/// Parse an RF2 association refset file (7-column format).
///
/// Returns a map of `refset_id → Vec<(source_concept_id, target_concept_id)>`
/// for all active entries.
fn parse_association_refsets(reader: impl BufRead, errors: &mut Vec<String>) -> RoleProps {
    let mut result: RoleProps = HashMap::new();

    for (line_num, line_result) in reader.lines().enumerate() {
        let line = match line_result {
            Ok(l) => l,
            Err(_) => continue,
        };
        if line_num == 0 || line.is_empty() {
            continue;
        }

        // Columns: id effectiveTime active moduleId refsetId referencedComponentId targetComponentId
        let parts: Vec<&str> = line.splitn(8, '\t').collect();
        if parts.len() < 7 {
            errors.push(format!(
                "Association refset line {}: expected ≥7 fields, got {} — skipped",
                line_num + 1,
                parts.len()
            ));
            continue;
        }

        let active = parts[2].trim() == "1";
        let refset_id = parts[4].trim();
        let source_id = parts[5].trim();
        let target_id = parts[6].trim();

        if !active || source_id.is_empty() || target_id.is_empty() {
            continue;
        }

        result
            .entry(refset_id.to_string())
            .or_default()
            .push((source_id.to_string(), target_id.to_string()));
    }

    result
}

/// Build a FHIR Bundle containing a ConceptMap for a SNOMED association refset.
///
/// The ConceptMap URL follows the FHIR implicit pattern:
/// `http://snomed.info/sct?fhir_cm=<refset_id>`
fn build_assoc_refset_concept_map_bundle(
    refset_id: &str,
    equivalence: &str,
    mappings: &[(String, String)],
    version: &str,
) -> Vec<u8> {
    use serde_json::json;

    let url = format!("{SNOMED_ASSOC_MAP_URL_PREFIX}{refset_id}");
    let id = format!("{SNOMED_ASSOC_MAP_ID_PREFIX}{refset_id}");

    let elements: Vec<serde_json::Value> = mappings
        .iter()
        .map(|(source, target)| {
            json!({
                "code": source,
                "target": [{"code": target, "equivalence": equivalence}]
            })
        })
        .collect();

    let cm = json!({
        "resourceType": "ConceptMap",
        "id": id,
        "url": url,
        "version": version,
        "status": "active",
        "group": [{
            "source": SNOMED_URL,
            "target": SNOMED_URL,
            "element": elements
        }]
    });

    let bundle = json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [{"resource": cm}]
    });

    serde_json::to_vec(&bundle).expect("serialise ConceptMap bundle")
}

/// The edition an RF2 archive is, as the SCTID of its module.
///
/// The Module Dependency reference set decides: an edition is identified by
/// its most dependent module (see [`snomed_edition::candidate_editions`]). The
/// file names do not decide, because extensions that SNOMED International
/// publishes are named `*_INT_*` too.
///
/// When the reference set is missing, names no extension module, or leaves
/// several, the extension module that owns the most active concepts and
/// descriptions is taken. A release without extension content is the
/// International Edition. The `--edition` import option overrides all of this.
///
/// Raise [`snomed_edition::DETECTION_REVISION`] when a change here can give an
/// archive another edition.
fn detect_edition_module(
    archive: &Path,
    concept_path: &str,
    desc_paths: &[String],
    dependency_paths: &[String],
) -> Result<String, HtsError> {
    fn read(
        archive: &Path,
        path: &str,
        parse: impl FnOnce(&mut dyn BufRead),
    ) -> Result<(), HtsError> {
        let mut zip = open_zip(archive)?;
        let entry = zip
            .by_name(path)
            .map_err(|e| HtsError::InvalidRequest(format!("Cannot open RF2 file {path}: {e}")))?;
        parse(&mut BufReader::new(entry));
        Ok(())
    }

    let mut members = HashMap::new();
    for path in dependency_paths {
        read(archive, path, |reader| {
            parse_module_dependencies(reader, &mut members)
        })?;
    }
    let dependencies = active_dependencies(members);
    let candidates = snomed_edition::candidate_editions(&dependencies);
    if let [edition] = candidates.as_slice() {
        return Ok((*edition).to_owned());
    }

    let mut owned: HashMap<String, u64> = HashMap::new();
    for path in std::iter::once(concept_path).chain(desc_paths.iter().map(String::as_str)) {
        read(archive, path, |reader| {
            tally_extension_modules(reader, &mut owned)
        })?;
    }
    if candidates.is_empty() {
        let chosen = edition_module_from_tally(&owned);
        if !dependencies.is_empty() && chosen != snomed_edition::INTERNATIONAL_EDITION {
            tracing::warn!(
                %chosen,
                "the module dependencies of the SNOMED CT archive name no extension module, but \
                 the archive holds content of one; give the edition at import if this is not the \
                 one"
            );
        }
        return Ok(chosen);
    }
    let owned = candidates
        .iter()
        .map(|module| {
            let rows = owned.get(*module).copied().unwrap_or(0);
            ((*module).to_owned(), rows)
        })
        .collect();
    let chosen = edition_module_from_tally(&owned);
    tracing::warn!(
        ?candidates,
        %chosen,
        "the module dependencies of the SNOMED CT archive leave several editions; \
         give the edition at import if this is not the one"
    );
    Ok(chosen)
}

/// The newest row of a Module Dependency reference set member.
struct DependencyRow {
    effective_time: String,
    active: bool,
    module: String,
    depends_on: String,
}

/// Read a Module Dependency reference set file into `members`, by member id
/// (column 1). A Full file has a row for every past state of a member, in any
/// order; the one with the newest `effectiveTime` (column 2) is kept.
fn parse_module_dependencies(reader: impl BufRead, members: &mut HashMap<String, DependencyRow>) {
    for line in reader.lines().skip(1).map_while(Result::ok) {
        let columns: Vec<&str> = line.split('\t').map(str::trim).collect();
        let [id, effective_time, active, module, _refset, on, ..] = columns.as_slice() else {
            continue;
        };
        if members
            .get(*id)
            .is_some_and(|known| known.effective_time.as_str() > *effective_time)
        {
            continue;
        }
        members.insert(
            (*id).to_owned(),
            DependencyRow {
                effective_time: (*effective_time).to_owned(),
                active: *active == "1",
                module: (*module).to_owned(),
                depends_on: (*on).to_owned(),
            },
        );
    }
}

/// The dependencies the active members state: `moduleId` (column 4) depends on
/// `referencedComponentId` (column 6).
fn active_dependencies(members: HashMap<String, DependencyRow>) -> ModuleDependencies {
    let mut dependencies = ModuleDependencies::new();
    for row in members.into_values().filter(|row| row.active) {
        dependencies
            .entry(row.module)
            .or_default()
            .insert(row.depends_on);
    }
    dependencies
}

/// Count the active rows of one RF2 component file per extension module
/// (column 4, `moduleId`).
fn tally_extension_modules(reader: impl BufRead, owned: &mut HashMap<String, u64>) {
    for line in reader.lines().skip(1).map_while(Result::ok) {
        let mut columns = line.split('\t');
        let (Some(_id), Some(_time), Some(active), Some(module)) = (
            columns.next(),
            columns.next(),
            columns.next(),
            columns.next(),
        ) else {
            continue;
        };
        let module = module.trim();
        if active.trim() == "1" && snomed_edition::is_extension_module(module) {
            *owned.entry(module.to_owned()).or_default() += 1;
        }
    }
}

/// The module owning the most rows, among the modules of published editions
/// when there are any: such a module can be small, as the UK composition
/// module is. Ties go to the smaller SCTID so the choice is deterministic. No
/// extension module means the International Edition.
fn edition_module_from_tally(owned: &HashMap<String, u64>) -> String {
    let published = owned
        .keys()
        .any(|module| snomed_edition::is_published_edition(module));
    owned
        .iter()
        .filter(|(module, _)| !published || snomed_edition::is_published_edition(module))
        .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
        .map(|(module, _)| module.clone())
        .unwrap_or_else(|| snomed_edition::INTERNATIONAL_EDITION.to_owned())
}

fn extract_release_date(path: &str) -> Option<String> {
    let stem = path.rsplit('/').next().unwrap_or(path);
    let without_ext = stem.strip_suffix(".txt")?;
    let date_part = without_ext.rsplit('_').next()?;
    if date_part.len() == 8 && date_part.chars().all(|c| c.is_ascii_digit()) {
        Some(date_part.to_string())
    } else {
        None
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;
    use crate::backends::SqliteTerminologyBackend;
    use std::io::Write;
    use tempfile::NamedTempFile;

    const CONCEPT_TSV: &str = "\
id\teffectiveTime\tactive\tmoduleId\tdefinitionStatusId\r\n\
123456001\t20240101\t1\t900000000000207008\t900000000000074008\r\n\
789012001\t20240101\t1\t900000000000207008\t900000000000074008\r\n\
999999001\t20240101\t0\t900000000000207008\t900000000000074008\r\n";

    const DESCRIPTION_TSV: &str = "\
id\teffectiveTime\tactive\tmoduleId\tconceptId\tlanguageCode\ttypeId\tterm\tcaseSignificanceId\r\n\
111001\t20240101\t1\t900000000000207008\t123456001\ten\t900000000000013009\tFoo disorder\t900000000000448009\r\n\
111002\t20240101\t1\t900000000000207008\t123456001\ten\t900000000000003001\tFoo disorder (disorder)\t900000000000448009\r\n\
111003\t20240101\t1\t900000000000207008\t789012001\ten\t900000000000003001\tBar finding (finding)\t900000000000448009\r\n\
111004\t20240101\t1\t900000000000207008\t999999001\ten\t900000000000013009\tInactive concept\t900000000000448009\r\n\
111005\t20240101\t1\t900000000000207008\t123456001\ten\t900000000000013009\tFoo malady\t900000000000448009\r\n";

    /// Per-language Description file as shipped by national editions.
    const DESCRIPTION_DE_TSV: &str = "\
id\teffectiveTime\tactive\tmoduleId\tconceptId\tlanguageCode\ttypeId\tterm\tcaseSignificanceId\r\n\
211001\t20240101\t1\t900000000000207008\t123456001\tde\t900000000000013009\tFoo Erkrankung\t900000000000448009\r\n\
211002\t20240101\t1\t900000000000207008\t789012001\tde\t900000000000003001\tBar Befund (Befund)\t900000000000448009\r\n";

    /// `Foo malady` (111005) is US-preferred; `Foo disorder` (111001) is
    /// GB-preferred — display selection must pick the US term despite file order.
    const LANGUAGE_REFSET_TSV: &str = "\
id\teffectiveTime\tactive\tmoduleId\trefsetId\treferencedComponentId\tacceptabilityId\r\n\
L1\t20240101\t1\t900000000000207008\t900000000000509007\t111005\t900000000000548007\r\n\
L2\t20240101\t1\t900000000000207008\t900000000000508004\t111001\t900000000000548007\r\n";

    const RELATIONSHIP_TSV: &str = "\
id\teffectiveTime\tactive\tmoduleId\tsourceId\tdestinationId\trelationshipGroup\ttypeId\tcharacteristicTypeId\tmodifierId\r\n\
444001\t20240101\t1\t900000000000207008\t789012001\t123456001\t0\t116680003\t900000000000011006\t900000000000451002\r\n";

    fn make_test_rf2_zip() -> NamedTempFile {
        let tmp = NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();

            zip.start_file(
                "Snapshot/Terminology/sct2_Concept_Snapshot_INT_20240101.txt",
                opts,
            )
            .unwrap();
            zip.write_all(CONCEPT_TSV.as_bytes()).unwrap();

            zip.start_file(
                "Snapshot/Terminology/sct2_Description_Snapshot-en_INT_20240101.txt",
                opts,
            )
            .unwrap();
            zip.write_all(DESCRIPTION_TSV.as_bytes()).unwrap();

            zip.start_file(
                "Snapshot/Terminology/sct2_Description_Snapshot-de_INT_20240101.txt",
                opts,
            )
            .unwrap();
            zip.write_all(DESCRIPTION_DE_TSV.as_bytes()).unwrap();

            zip.start_file(
                "Snapshot/Refset/Language/der2_cRefset_LanguageSnapshot-en_INT_20240101.txt",
                opts,
            )
            .unwrap();
            zip.write_all(LANGUAGE_REFSET_TSV.as_bytes()).unwrap();

            zip.start_file(
                "Snapshot/Terminology/sct2_Relationship_Snapshot_INT_20240101.txt",
                opts,
            )
            .unwrap();
            zip.write_all(RELATIONSHIP_TSV.as_bytes()).unwrap();

            zip.finish().unwrap();
        }
        tmp
    }

    /// Like [`make_test_rf2_zip`], but the archive also carries `Full/`
    /// variants (as production RF2 distributions do) whose extra rows would
    /// corrupt the import if they were parsed alongside the Snapshot files.
    fn make_full_and_snapshot_rf2_zip() -> NamedTempFile {
        // Poison rows: an extra concept, description, and relationship that
        // exist only in the Full files.
        const FULL_CONCEPT_TSV: &str = "\
id\teffectiveTime\tactive\tmoduleId\tdefinitionStatusId\r\n\
123456001\t20240101\t1\t900000000000207008\t900000000000074008\r\n\
789012001\t20240101\t1\t900000000000207008\t900000000000074008\r\n\
555555001\t20230101\t1\t900000000000207008\t900000000000074008\r\n";
        const FULL_DESCRIPTION_TSV: &str = "\
id\teffectiveTime\tactive\tmoduleId\tconceptId\tlanguageCode\ttypeId\tterm\tcaseSignificanceId\r\n\
311001\t20230101\t1\t900000000000207008\t123456001\ten\t900000000000013009\tStale full-file term\t900000000000448009\r\n";
        const FULL_RELATIONSHIP_TSV: &str = "\
id\teffectiveTime\tactive\tmoduleId\tsourceId\tdestinationId\trelationshipGroup\ttypeId\tcharacteristicTypeId\tmodifierId\r\n\
444001\t20230101\t1\t900000000000207008\t123456001\t789012001\t0\t116680003\t900000000000011006\t900000000000451002\r\n";

        let tmp = make_test_rf2_zip();
        {
            let mut zip = zip::ZipWriter::new_append(tmp.reopen().unwrap()).unwrap();
            let opts = zip::write::SimpleFileOptions::default();

            zip.start_file("Full/Terminology/sct2_Concept_Full_INT_20240101.txt", opts)
                .unwrap();
            zip.write_all(FULL_CONCEPT_TSV.as_bytes()).unwrap();

            zip.start_file(
                "Full/Terminology/sct2_Description_Full-en_INT_20240101.txt",
                opts,
            )
            .unwrap();
            zip.write_all(FULL_DESCRIPTION_TSV.as_bytes()).unwrap();

            zip.start_file(
                "Full/Terminology/sct2_Relationship_Full_INT_20240101.txt",
                opts,
            )
            .unwrap();
            zip.write_all(FULL_RELATIONSHIP_TSV.as_bytes()).unwrap();

            zip.finish().unwrap();
        }
        tmp
    }

    /// Run the description/refset parsing pipeline over the test fixtures.
    fn parse_fixture_terms() -> HashMap<String, ConceptTerms> {
        let mut errors = Vec::new();
        let active = parse_active_concepts(CONCEPT_TSV.as_bytes(), &mut errors);

        let mut by_desc_id = HashMap::new();
        let mut next_order = 0;
        parse_descriptions(
            DESCRIPTION_TSV.as_bytes(),
            &active,
            &LanguageFilter::default(),
            &mut next_order,
            &mut by_desc_id,
            &mut errors,
        );
        parse_descriptions(
            DESCRIPTION_DE_TSV.as_bytes(),
            &active,
            &LanguageFilter::default(),
            &mut next_order,
            &mut by_desc_id,
            &mut errors,
        );

        let mut preferred_in = HashMap::new();
        parse_language_refsets(
            LANGUAGE_REFSET_TSV.as_bytes(),
            &mut preferred_in,
            &mut errors,
        );

        assert!(errors.is_empty(), "unexpected parse errors: {errors:?}");
        build_concept_terms(by_desc_id, &preferred_in, &active)
    }

    fn count_rows(backend: &SqliteTerminologyBackend, table: &str) -> i64 {
        let conn = backend.pool().get().unwrap();
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap_or(0)
    }

    // ── Parser unit tests ─────────────────────────────────────────────────────

    #[test]
    fn parse_active_concepts_returns_only_active_ids() {
        let mut errors = Vec::new();
        let active = parse_active_concepts(CONCEPT_TSV.as_bytes(), &mut errors);
        assert!(active.contains("123456001"));
        assert!(active.contains("789012001"));
        assert!(!active.contains("999999001"));
        assert!(errors.is_empty());
    }

    #[test]
    fn display_prefers_us_preferred_synonym_then_gb_then_fsn() {
        let terms = parse_fixture_terms();

        // 111005 "Foo malady" is US-preferred and must win over the
        // GB-preferred "Foo disorder" that appears earlier in the file.
        assert_eq!(terms.get("123456001").unwrap().display, "Foo malady");
        // No synonym at all → FSN fallback.
        assert_eq!(
            terms.get("789012001").unwrap().display,
            "Bar finding (finding)"
        );
        assert!(!terms.contains_key("999999001"));
    }

    #[test]
    fn display_without_language_refsets_keeps_first_synonym() {
        let mut errors = Vec::new();
        let active = parse_active_concepts(CONCEPT_TSV.as_bytes(), &mut errors);
        let mut by_desc_id = HashMap::new();
        let mut next_order = 0;
        parse_descriptions(
            DESCRIPTION_TSV.as_bytes(),
            &active,
            &LanguageFilter::default(),
            &mut next_order,
            &mut by_desc_id,
            &mut errors,
        );
        let terms = build_concept_terms(by_desc_id, &HashMap::new(), &active);

        assert_eq!(terms.get("123456001").unwrap().display, "Foo disorder");
    }

    #[test]
    fn descriptions_in_all_languages_become_designations() {
        let terms = parse_fixture_terms();
        let foo = terms.get("123456001").unwrap();

        // German synonym from the per-language description file.
        let de: Vec<_> = foo
            .designations
            .iter()
            .filter(|d| d.language == "de")
            .collect();
        assert_eq!(de.len(), 1);
        assert_eq!(de[0].value, "Foo Erkrankung");
        assert_eq!(de[0].use_system, SNOMED_URL);
        assert_eq!(de[0].use_code, TYPE_SYNONYM);

        // English FSN retained as a designation with the FSN type code.
        assert!(foo.designations.iter().any(|d| d.language == "en"
            && d.use_code == TYPE_FSN
            && d.value == "Foo disorder (disorder)"));

        // Dialect-preferred synonyms get en-US / en-GB preferredForLanguage rows.
        assert!(foo.designations.iter().any(|d| d.language == "en-US"
            && d.use_code == "preferredForLanguage"
            && d.use_system == HL7_TERM_MAINT_INFRA
            && d.value == "Foo malady"));
        assert!(
            foo.designations
                .iter()
                .any(|d| d.language == "en-GB" && d.value == "Foo disorder")
        );
    }

    #[test]
    fn refset_preferred_synonym_ordered_before_other_designations_per_language() {
        let terms = parse_fixture_terms();
        let foo = terms.get("123456001").unwrap();

        // First "en" designation must be a refset-preferred synonym, and all
        // synonyms must precede the FSN (language-keyed lookups take the
        // first match in stored order).
        let first_en = foo
            .designations
            .iter()
            .find(|d| d.language == "en")
            .unwrap();
        assert_eq!(first_en.use_code, TYPE_SYNONYM);
        assert!(["Foo malady", "Foo disorder"].contains(&first_en.value.as_str()));

        let fsn_pos = foo
            .designations
            .iter()
            .position(|d| d.use_code == TYPE_FSN)
            .unwrap();
        let last_syn_pos = foo
            .designations
            .iter()
            .rposition(|d| d.use_code == TYPE_SYNONYM)
            .unwrap();
        assert!(last_syn_pos < fsn_pos, "synonyms must precede the FSN");
    }

    #[test]
    fn inactive_description_row_revokes_earlier_state() {
        let mut errors = Vec::new();
        let active = parse_active_concepts(CONCEPT_TSV.as_bytes(), &mut errors);

        // Full-file style: the synonym is later inactivated.
        let full_tsv = "\
id\teffectiveTime\tactive\tmoduleId\tconceptId\tlanguageCode\ttypeId\tterm\tcaseSignificanceId\r\n\
111001\t20240101\t1\t900000000000207008\t123456001\ten\t900000000000013009\tFoo disorder\t900000000000448009\r\n\
111001\t20250101\t0\t900000000000207008\t123456001\ten\t900000000000013009\tFoo disorder\t900000000000448009\r\n";
        let mut by_desc_id = HashMap::new();
        let mut next_order = 0;
        parse_descriptions(
            full_tsv.as_bytes(),
            &active,
            &LanguageFilter::default(),
            &mut next_order,
            &mut by_desc_id,
            &mut errors,
        );

        assert!(by_desc_id.is_empty());
    }

    #[test]
    fn parse_relationships_returns_correct_is_a_pairs() {
        let mut errors = Vec::new();
        let active = parse_active_concepts(CONCEPT_TSV.as_bytes(), &mut errors);
        let (edges, roles) = parse_relationships(RELATIONSHIP_TSV.as_bytes(), &active, &mut errors);

        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0], ("789012001".to_string(), "123456001".to_string()));
        assert!(
            roles.is_empty(),
            "no role relationships expected in test data"
        );
    }

    #[test]
    fn parse_concept_malformed_line_recorded_in_errors() {
        let concept_data = "\
id\teffectiveTime\tactive\tmoduleId\tdefinitionStatusId\r\n\
123456001\t20240101\t1\t900000000000207008\t900000000000074008\r\n\
BADLINE\r\n";
        let mut errors = Vec::new();
        let active = parse_active_concepts(concept_data.as_bytes(), &mut errors);
        assert_eq!(active.len(), 1);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("line 3"));
    }

    #[test]
    fn extract_release_date_parses_standard_rf2_filename() {
        assert_eq!(
            extract_release_date("Snapshot/Terminology/sct2_Concept_Snapshot_INT_20240101.txt"),
            Some("20240101".to_string())
        );
    }

    #[test]
    fn extract_release_date_returns_none_for_unknown_format() {
        assert_eq!(extract_release_date("random_file.txt"), None);
    }

    // ── Importer integration tests ────────────────────────────────────────────

    #[tokio::test]
    async fn import_snomed_rf2_dry_run_does_not_write_to_db() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let ctx = TenantContext::system();
        let zip_file = make_test_rf2_zip();

        let stats = import_snomed_rf2(
            &backend,
            &ctx,
            zip_file.path(),
            500,
            true,
            &LanguageFilter::default(),
        )
        .await
        .expect("dry-run should succeed");

        assert_eq!(stats.code_systems, 1);
        assert_eq!(stats.concepts, 2);

        assert_eq!(count_rows(&backend, "code_systems"), 0);
        assert_eq!(count_rows(&backend, "concepts"), 0);
        assert_eq!(count_rows(&backend, "concept_hierarchy"), 0);
    }

    #[tokio::test]
    async fn import_snomed_rf2_live_writes_concepts_and_hierarchy() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let ctx = TenantContext::system();
        let zip_file = make_test_rf2_zip();

        let stats = import_snomed_rf2(
            &backend,
            &ctx,
            zip_file.path(),
            500,
            false,
            &LanguageFilter::default(),
        )
        .await
        .expect("live import should succeed");

        assert_eq!(stats.code_systems, 1);
        assert_eq!(stats.concepts, 2);

        assert_eq!(count_rows(&backend, "code_systems"), 1);
        assert_eq!(count_rows(&backend, "concepts"), 2);
        assert_eq!(count_rows(&backend, "concept_hierarchy"), 1);
    }

    #[tokio::test]
    async fn import_snomed_rf2_ignores_full_files_when_snapshot_present() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let ctx = TenantContext::system();
        let zip_file = make_full_and_snapshot_rf2_zip();

        let stats = import_snomed_rf2(
            &backend,
            &ctx,
            zip_file.path(),
            500,
            false,
            &LanguageFilter::default(),
        )
        .await
        .expect("import should succeed");

        // Identical to the snapshot-only archive: the Full files' poison rows
        // (extra concept 555555001, stale description, duplicate edge) must
        // not be parsed.
        assert_eq!(stats.concepts, 2);
        assert_eq!(count_rows(&backend, "concepts"), 2);
        assert_eq!(count_rows(&backend, "concept_hierarchy"), 1);
        assert_eq!(count_rows(&backend, "concept_designations"), 10);
    }

    #[tokio::test]
    async fn import_snomed_rf2_writes_multilingual_designations() {
        use crate::traits::CodeSystemOperations;
        use crate::types::LookupRequest;

        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let ctx = TenantContext::system();
        let zip_file = make_test_rf2_zip();

        import_snomed_rf2(
            &backend,
            &ctx,
            zip_file.path(),
            500,
            false,
            &LanguageFilter::default(),
        )
        .await
        .unwrap();

        // 123456001: en×2 + FSN + de = 4 descriptions, plus per preferred
        // synonym a bare-`en` and a dialect preferredForLanguage row
        // (111005 → en + en-US, 111001 → en + en-GB) = 8;
        // 789012001: en FSN + de FSN = 2.
        assert_eq!(count_rows(&backend, "concept_designations"), 10);

        // displayLanguage=de resolves the German synonym as the display.
        let resp = backend
            .lookup(
                &ctx,
                LookupRequest {
                    system: SNOMED_URL.into(),
                    code: "123456001".into(),
                    display_language: Some("de".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.display.as_deref(), Some("Foo Erkrankung"));

        // Without displayLanguage the US-preferred English synonym wins.
        let resp = backend
            .lookup(
                &ctx,
                LookupRequest {
                    system: SNOMED_URL.into(),
                    code: "123456001".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.display.as_deref(), Some("Foo malady"));

        // Dialect-tagged lookup resolves the en-GB preferred term.
        let resp = backend
            .lookup(
                &ctx,
                LookupRequest {
                    system: SNOMED_URL.into(),
                    code: "123456001".into(),
                    display_language: Some("en-GB".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.display.as_deref(), Some("Foo disorder"));

        // A region-qualified request falls back to the bare RF2 language
        // tag (RFC 4647 truncation: de-DE → de) — what a browser's
        // Accept-Language header typically produces.
        let resp = backend
            .lookup(
                &ctx,
                LookupRequest {
                    system: SNOMED_URL.into(),
                    code: "123456001".into(),
                    display_language: Some("de-DE".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.display.as_deref(), Some("Foo Erkrankung"));
    }

    /// `--languages en` drops the German per-language Description file while
    /// leaving all English content (including `preferredForLanguage` rows)
    /// intact.
    #[tokio::test]
    async fn import_snomed_rf2_language_filter_drops_excluded_languages() {
        use crate::traits::CodeSystemOperations;
        use crate::types::LookupRequest;

        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let ctx = TenantContext::system();
        let zip_file = make_test_rf2_zip();

        import_snomed_rf2(
            &backend,
            &ctx,
            zip_file.path(),
            500,
            false,
            &LanguageFilter::parse("en"),
        )
        .await
        .unwrap();

        // Full import yields 10 designation rows (see
        // import_snomed_rf2_writes_multilingual_designations); the 2 German
        // synonyms/FSNs from the per-language Description file are dropped.
        assert_eq!(count_rows(&backend, "concept_designations"), 8);

        // English lookups behave exactly as without a filter.
        let resp = backend
            .lookup(
                &ctx,
                LookupRequest {
                    system: SNOMED_URL.into(),
                    code: "123456001".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.display.as_deref(), Some("Foo malady"));
        assert!(
            resp.designations
                .iter()
                .all(|d| d.language.as_deref() != Some("de"))
        );
    }

    /// English is always retained even when the filter names only other
    /// languages — display selection depends on it.
    #[tokio::test]
    async fn import_snomed_rf2_language_filter_always_keeps_english() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let ctx = TenantContext::system();
        let zip_file = make_test_rf2_zip();

        import_snomed_rf2(
            &backend,
            &ctx,
            zip_file.path(),
            500,
            false,
            &LanguageFilter::parse("de"),
        )
        .await
        .unwrap();

        // en is force-retained alongside the requested de, so the result is
        // identical to an unfiltered import.
        assert_eq!(count_rows(&backend, "concept_designations"), 10);
    }

    #[test]
    fn rf2_filename_language_extraction() {
        assert_eq!(
            rf2_filename_language(
                "Snapshot/Terminology/sct2_Description_Snapshot-en_INT_20240101.txt"
            )
            .as_deref(),
            Some("en")
        );
        assert_eq!(
            rf2_filename_language(
                "Snapshot/Refset/Language/der2_cRefset_LanguageSnapshot-da_DK1000005_20240331.txt"
            )
            .as_deref(),
            Some("da")
        );
        assert_eq!(
            rf2_filename_language("Full/Terminology/sct2_Description_Full-en-gb_INT_20240101.txt")
                .as_deref(),
            Some("en-gb")
        );
        // Concept/Relationship files carry no language tag.
        assert_eq!(
            rf2_filename_language("Snapshot/Terminology/sct2_Concept_Snapshot_INT_20240101.txt"),
            None
        );
    }

    /// A national-edition style archive with no English content at all:
    /// Danish synonyms preferred via the Danish language refset (which is in
    /// the dialect table → tagged `da-DK` + `da`) and German synonyms
    /// preferred via the German refset (not in the table → bare `de` only).
    #[tokio::test]
    async fn import_snomed_rf2_national_edition_languages() {
        use crate::traits::CodeSystemOperations;
        use crate::types::LookupRequest;

        const NE_CONCEPT_TSV: &str = "\
id\teffectiveTime\tactive\tmoduleId\tdefinitionStatusId\r\n\
123456001\t20240101\t1\t900000000000207008\t900000000000074008\r\n";
        const NE_DESCRIPTION_DA_TSV: &str = "\
id\teffectiveTime\tactive\tmoduleId\tconceptId\tlanguageCode\ttypeId\tterm\tcaseSignificanceId\r\n\
411001\t20240101\t1\t900000000000207008\t123456001\tda\t900000000000013009\tFoo sygdom\t900000000000448009\r\n";
        const NE_DESCRIPTION_DE_TSV: &str = "\
id\teffectiveTime\tactive\tmoduleId\tconceptId\tlanguageCode\ttypeId\tterm\tcaseSignificanceId\r\n\
411002\t20240101\t1\t900000000000207008\t123456001\tde\t900000000000013009\tFoo Erkrankung\t900000000000448009\r\n";
        // 554461000005103 = Danish language refset (in LANG_REFSET_DIALECTS),
        // 722130004 = German language refset (deliberately not in the table).
        const NE_LANGUAGE_REFSET_TSV: &str = "\
id\teffectiveTime\tactive\tmoduleId\trefsetId\treferencedComponentId\tacceptabilityId\r\n\
N1\t20240101\t1\t900000000000207008\t554461000005103\t411001\t900000000000548007\r\n\
N2\t20240101\t1\t900000000000207008\t722130004\t411002\t900000000000548007\r\n";
        const NE_RELATIONSHIP_TSV: &str = "\
id\teffectiveTime\tactive\tmoduleId\tsourceId\tdestinationId\trelationshipGroup\ttypeId\tcharacteristicTypeId\tmodifierId\r\n";

        let tmp = NamedTempFile::new().unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            for (name, content) in [
                (
                    "Snapshot/Terminology/sct2_Concept_Snapshot_NE_20240101.txt",
                    NE_CONCEPT_TSV,
                ),
                (
                    "Snapshot/Terminology/sct2_Description_Snapshot-da_NE_20240101.txt",
                    NE_DESCRIPTION_DA_TSV,
                ),
                (
                    "Snapshot/Terminology/sct2_Description_Snapshot-de_NE_20240101.txt",
                    NE_DESCRIPTION_DE_TSV,
                ),
                (
                    "Snapshot/Refset/Language/der2_cRefset_LanguageSnapshot-da_NE_20240101.txt",
                    NE_LANGUAGE_REFSET_TSV,
                ),
                (
                    "Snapshot/Terminology/sct2_Relationship_Snapshot_NE_20240101.txt",
                    NE_RELATIONSHIP_TSV,
                ),
            ] {
                zip.start_file(name, opts).unwrap();
                zip.write_all(content.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }

        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let ctx = TenantContext::system();
        import_snomed_rf2(
            &backend,
            &ctx,
            tmp.path(),
            500,
            false,
            &LanguageFilter::default(),
        )
        .await
        .unwrap();

        // Danish refset is in the dialect table: a region-qualified request
        // resolves via the da-DK preferredForLanguage designation.
        let resp = backend
            .lookup(
                &ctx,
                LookupRequest {
                    system: SNOMED_URL.into(),
                    code: "123456001".into(),
                    display_language: Some("da-DK".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.display.as_deref(), Some("Foo sygdom"));
        assert!(resp.designations.iter().any(|d| {
            d.language.as_deref() == Some("da-DK")
                && d.use_code.as_deref() == Some("preferredForLanguage")
        }));
        assert!(
            resp.designations
                .iter()
                .any(|d| d.language.as_deref() == Some("da"))
        );

        // German refset is not in the dialect table: preference is still
        // recorded under the bare RF2 language, and a region-qualified
        // request reaches it via RFC 4647 truncation (de-DE → de).
        let resp = backend
            .lookup(
                &ctx,
                LookupRequest {
                    system: SNOMED_URL.into(),
                    code: "123456001".into(),
                    display_language: Some("de-DE".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.display.as_deref(), Some("Foo Erkrankung"));
        assert!(resp.designations.iter().any(|d| {
            d.language.as_deref() == Some("de")
                && d.use_code.as_deref() == Some("preferredForLanguage")
        }));

        // No English anywhere: the display falls back to a preferred
        // synonym in a non-English language instead of coming up empty.
        let resp = backend
            .lookup(
                &ctx,
                LookupRequest {
                    system: SNOMED_URL.into(),
                    code: "123456001".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(resp.display.is_some());
    }

    #[tokio::test]
    async fn import_snomed_rf2_idempotent_reimport() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let ctx = TenantContext::system();
        let zip_file = make_test_rf2_zip();

        import_snomed_rf2(
            &backend,
            &ctx,
            zip_file.path(),
            500,
            false,
            &LanguageFilter::default(),
        )
        .await
        .unwrap();
        import_snomed_rf2(
            &backend,
            &ctx,
            zip_file.path(),
            500,
            false,
            &LanguageFilter::default(),
        )
        .await
        .unwrap();

        assert_eq!(count_rows(&backend, "code_systems"), 1);
        assert_eq!(count_rows(&backend, "concepts"), 2);
        assert_eq!(count_rows(&backend, "concept_hierarchy"), 1);
    }

    #[tokio::test]
    async fn import_snomed_rf2_batching_preserves_all_concepts() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let ctx = TenantContext::system();
        let zip_file = make_test_rf2_zip();

        let stats = import_snomed_rf2(
            &backend,
            &ctx,
            zip_file.path(),
            1,
            false,
            &LanguageFilter::default(),
        )
        .await
        .unwrap();

        assert_eq!(stats.concepts, 2);
        assert_eq!(count_rows(&backend, "concepts"), 2);
    }

    const ASSOCIATION_REFSET_TSV: &str = "\
id\teffectiveTime\tactive\tmoduleId\trefsetId\treferencedComponentId\ttargetComponentId\r\n\
A1\t20240101\t1\t900000000000207008\t900000000000526001\t999999001\t123456001\r\n";

    #[test]
    fn association_map_prefixes_follow_the_snomed_url() {
        assert_eq!(
            SNOMED_ASSOC_MAP_URL_PREFIX,
            format!("{SNOMED_URL}?fhir_cm=")
        );
    }

    #[tokio::test]
    async fn import_snomed_rf2_ranks_association_concept_maps_as_owner() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let ctx = TenantContext::system();
        let zip_file = NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(zip_file.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            for (name, content) in [
                (
                    "Snapshot/Terminology/sct2_Concept_Snapshot_INT_20240101.txt",
                    CONCEPT_TSV,
                ),
                (
                    "Snapshot/Terminology/sct2_Description_Snapshot-en_INT_20240101.txt",
                    DESCRIPTION_TSV,
                ),
                (
                    "Snapshot/Terminology/sct2_Relationship_Snapshot_INT_20240101.txt",
                    RELATIONSHIP_TSV,
                ),
                (
                    "Snapshot/Refset/Content/der2_cRefset_AssociationSnapshot_INT_20240101.txt",
                    ASSOCIATION_REFSET_TSV,
                ),
            ] {
                zip.start_file(name, opts).unwrap();
                zip.write_all(content.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }

        let stats = import_snomed_rf2(
            &backend,
            &ctx,
            zip_file.path(),
            500,
            false,
            &LanguageFilter::default(),
        )
        .await
        .expect("live import should succeed");
        assert_eq!(stats.concept_maps, 1, "{:?}", stats.errors);

        let map_url = format!("{SNOMED_ASSOC_MAP_URL_PREFIX}900000000000526001");
        let stored = |backend: &SqliteTerminologyBackend| -> (String, Option<i32>, String) {
            let conn = backend.pool().get().unwrap();
            conn.query_row(
                "SELECT m.id, m.authority_rank, e.target_code
                   FROM concept_maps m JOIN concept_map_elements e ON e.map_id = m.id
                  WHERE m.url = ?1",
                [&map_url],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
        };
        assert_eq!(
            stored(&backend),
            (
                format!("{SNOMED_ASSOC_MAP_ID_PREFIX}900000000000526001"),
                Some(crate::import::bundle_parser::AUTHORITY_OWNER),
                "123456001".to_string()
            )
        );

        let replacement = serde_json::json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [{"resource": {
                "resourceType": "ConceptMap",
                "id": "replacement",
                "url": map_url,
                "status": "active",
                "group": [{
                    "source": SNOMED_URL,
                    "target": SNOMED_URL,
                    "element": [{
                        "code": "999999001",
                        "target": [{"code": "789012001", "equivalence": "equivalent"}]
                    }]
                }]
            }}]
        });
        let refused = backend
            .import_bundle(&ctx, &serde_json::to_vec(&replacement).unwrap())
            .await
            .unwrap();
        assert_eq!(refused.concept_maps, 0);
        assert_eq!(refused.errors.len(), 1, "{:?}", refused.errors);
        assert!(
            refused.errors[0].contains("authoritative source"),
            "{:?}",
            refused.errors
        );
        assert_eq!(stored(&backend).2, "123456001");
    }

    // ── Editions (#4049) ─────────────────────────────────────────────────────

    const DE_MODULE: &str = "11000274103";

    fn int_version(date: &str) -> String {
        snomed_edition::version_uri(snomed_edition::INTERNATIONAL_EDITION, date)
    }

    fn de_version(date: &str) -> String {
        snomed_edition::version_uri(DE_MODULE, date)
    }

    /// A two-concept RF2 archive whose file names carry the namespace token
    /// `token` (`INT`, `DE1000274`) and release `date`. The parent concept
    /// belongs to the International core module; the child concept and the
    /// child's description belong to `module`, so an extension archive owns
    /// part of its content, as a real edition does. Both concepts get the
    /// English synonym `display`.
    fn make_edition_zip(token: &str, date: &str, module: &str, display: &str) -> NamedTempFile {
        let core = snomed_edition::INTERNATIONAL_EDITION;
        let concepts = format!(
            "id\teffectiveTime\tactive\tmoduleId\tdefinitionStatusId\r\n\
             123456001\t{date}\t1\t{core}\t900000000000074008\r\n\
             789012001\t{date}\t1\t{module}\t900000000000074008\r\n"
        );
        let descriptions = format!(
            "id\teffectiveTime\tactive\tmoduleId\tconceptId\tlanguageCode\ttypeId\tterm\tcaseSignificanceId\r\n\
             111001\t{date}\t1\t{core}\t123456001\ten\t{TYPE_SYNONYM}\t{display}\t900000000000448009\r\n\
             111002\t{date}\t1\t{module}\t789012001\ten\t{TYPE_SYNONYM}\t{display} child\t900000000000448009\r\n"
        );
        let relationships = format!(
            "id\teffectiveTime\tactive\tmoduleId\tsourceId\tdestinationId\trelationshipGroup\ttypeId\tcharacteristicTypeId\tmodifierId\r\n\
             R1\t{date}\t1\t{module}\t789012001\t123456001\t0\t{IS_A_TYPE}\t900000000000011006\t900000000000451002\r\n"
        );
        let tmp = NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            for (kind, content) in [
                ("Concept", &concepts),
                ("Description", &descriptions),
                ("Relationship", &relationships),
            ] {
                let name = format!("Snapshot/Terminology/sct2_{kind}_Snapshot_{token}_{date}.txt");
                zip.start_file(name, opts).unwrap();
                zip.write_all(content.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        tmp
    }

    async fn import_edition(
        backend: &SqliteTerminologyBackend,
        zip: &NamedTempFile,
        edition: Option<&str>,
    ) -> Result<ImportStats, HtsError> {
        import_snomed_rf2_with_options(
            backend,
            &TenantContext::system(),
            zip.path(),
            500,
            false,
            &LanguageFilter::default(),
            &SnomedImportOptions {
                edition: edition.map(str::to_owned),
            },
        )
        .await
    }

    fn stored_snomed_versions(backend: &SqliteTerminologyBackend) -> Vec<String> {
        let conn = backend.pool().get().unwrap();
        let mut stmt = conn
            .prepare("SELECT version FROM code_systems WHERE url = ?1 ORDER BY version")
            .unwrap();
        stmt.query_map([SNOMED_URL], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// `$lookup` of the parent concept; returns (display, resolved version).
    async fn lookup_parent(
        backend: &SqliteTerminologyBackend,
        version: Option<&str>,
    ) -> Result<(Option<String>, Option<String>), HtsError> {
        use crate::traits::CodeSystemOperations;
        use crate::types::LookupRequest;

        let resp = backend
            .lookup(
                &TenantContext::system(),
                LookupRequest {
                    system: SNOMED_URL.into(),
                    code: "123456001".into(),
                    version: version.map(str::to_owned),
                    ..Default::default()
                },
            )
            .await?;
        Ok((resp.display, resp.version))
    }

    #[test]
    fn edition_module_is_the_largest_extension_module() {
        let mut owned = HashMap::new();
        assert_eq!(
            edition_module_from_tally(&owned),
            snomed_edition::INTERNATIONAL_EDITION
        );
        tally_extension_modules(
            "id\teffectiveTime\tactive\tmoduleId\n\
             1\t20250101\t1\t731000124108\n\
             2\t20250101\t1\t731000124108\n\
             3\t20250101\t1\t5991000124107\n\
             4\t20250101\t0\t5991000124107\n\
             5\t20250101\t0\t5991000124107\n\
             6\t20250101\t1\t900000000000207008\n\
             7\t20250101\t1\t900000000000207008\n\
             8\t20250101\t1\t900000000000207008\n"
                .as_bytes(),
            &mut owned,
        );
        // Inactive rows and International modules are not counted.
        assert_eq!(owned.get("5991000124107"), Some(&1));
        assert!(!owned.contains_key("900000000000207008"));
        assert_eq!(edition_module_from_tally(&owned), "731000124108");
    }

    #[test]
    fn module_dependencies_are_the_active_rows() {
        let mut members = HashMap::new();
        parse_module_dependencies(
            "id\teffectiveTime\tactive\tmoduleId\trefsetId\treferencedComponentId\tsourceEffectiveTime\ttargetEffectiveTime\r\n\
             a\t20250101\t1\t11000274103\t900000000000534007\t900000000000207008\t20250101\t20250101\r\n\
             b\t20250101\t0\t21000274109\t900000000000534007\t11000274103\t20250101\t20250101\r\n\
             short\trow\r\n"
                .as_bytes(),
            &mut members,
        );
        let dependencies = active_dependencies(members);
        assert_eq!(dependencies.len(), 1);
        assert!(dependencies["11000274103"].contains("900000000000207008"));
    }

    /// The history rows of a Full file, in any order, give the dependencies of
    /// the snapshot: the module of member `b` is retired (#4070).
    #[test]
    fn module_dependencies_are_the_newest_rows() {
        const HEADER: &str =
            "id\teffectiveTime\tactive\tmoduleId\trefsetId\treferencedComponentId\n";
        const REFSET: &str = "900000000000534007";
        let mut rows = [
            format!("a\t20200101\t1\t11000999102\t{REFSET}\t900000000000207008\n"),
            format!("b\t20240101\t0\t21000999107\t{REFSET}\t11000999102\n"),
            format!("b\t20200101\t1\t21000999107\t{REFSET}\t11000999102\n"),
        ];
        for _ in 0..2 {
            let mut members = HashMap::new();
            parse_module_dependencies(
                format!("{HEADER}{}", rows.concat()).as_bytes(),
                &mut members,
            );
            let dependencies = active_dependencies(members);
            assert_eq!(
                snomed_edition::candidate_editions(&dependencies),
                ["11000999102"],
                "{rows:?}"
            );
            assert_eq!(dependencies.len(), 1, "{rows:?}");
            rows.reverse();
        }
    }

    #[test]
    fn full_and_delta_files_are_recognised() {
        for (path, reason) in [
            (
                "Full/Terminology/sct2_Concept_Full_INT_20240101.txt",
                "full history",
            ),
            (
                "sct2_Concept_SpanishExtensionFull_INT_20250101.txt",
                "full history",
            ),
            (
                "sct2_Description_Full-en-gb_INT_20240101.txt",
                "full history",
            ),
            (
                "der2_cRefset_LanguageFull-da_DK1000005_20240331.txt",
                "full history",
            ),
            (
                "Delta/Terminology/sct2_Concept_Delta_INT_20240101.txt",
                "changed",
            ),
            (
                "sct2_Concept_SpanishExtensionDelta_INT_20250101.txt",
                "changed",
            ),
            ("sct2_Description_Delta-en_INT_20240101.txt", "changed"),
        ] {
            assert!(
                not_current_state(path).is_some_and(|r| r.contains(reason)),
                "{path}"
            );
        }
        for path in [
            "Snapshot/Terminology/sct2_Concept_Snapshot_INT_20240101.txt",
            "SnomedCT/Snapshot/Terminology/Concept_Full_INT_20240101.txt",
            "sct2_Concept_INT_20240101.txt",
        ] {
            assert_eq!(not_current_state(path), None, "{path}");
        }
    }

    /// The parsers would import the retired rows of a Full file as current,
    /// and the changes in a Delta file as the whole release (#4085). What is
    /// stored for the release stays.
    #[tokio::test]
    async fn archives_without_snapshot_files_are_refused() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let core = snomed_edition::INTERNATIONAL_EDITION;
        let stored = make_edition_zip("INT", "20250101", core, "Foo");
        import_edition(&backend, &stored, None).await.unwrap();

        for variant in ["Full", "Delta"] {
            let zip = make_module_zip(
                &format!("{variant}/Terminology/{{kind}}_{variant}_INT_20250101.txt"),
                &[(core, 2)],
                &[],
            );
            let refused = import_edition(&backend, &zip, None).await;
            assert!(
                matches!(&refused, Err(HtsError::InvalidRequest(m)) if m.contains("Snapshot")),
                "{variant}: {refused:?}"
            );
            assert_eq!(stored_snomed_versions(&backend), [int_version("20250101")]);
            let (display, _) = lookup_parent(&backend, None).await.unwrap();
            assert_eq!(display.as_deref(), Some("Foo"), "{variant}");
        }
    }

    const UK_EDITION: &str = "83821000000107";
    const UK_CLINICAL: &str = "999000011000000103";
    const ES_EDITION: &str = "449081005";

    /// An RF2 archive with `rows` concepts per module, in files named by
    /// `concept_file` and so on (`{kind}` is replaced), and a Module
    /// Dependency reference set when `dependencies` is not empty.
    fn make_module_zip(
        file_pattern: &str,
        rows: &[(&str, usize)],
        dependencies: &[(&str, &str)],
    ) -> NamedTempFile {
        let mut concepts =
            String::from("id\teffectiveTime\tactive\tmoduleId\tdefinitionStatusId\n");
        let mut descriptions = String::from(
            "id\teffectiveTime\tactive\tmoduleId\tconceptId\tlanguageCode\ttypeId\tterm\tcaseSignificanceId\n",
        );
        let modules = rows
            .iter()
            .flat_map(|(module, count)| std::iter::repeat_n(*module, *count));
        for (i, module) in modules.enumerate() {
            let id = 100_000_001 + i;
            concepts.push_str(&format!(
                "{id}\t20250101\t1\t{module}\t900000000000074008\n"
            ));
            descriptions.push_str(&format!(
                "{i}\t20250101\t1\t{module}\t{id}\ten\t{TYPE_SYNONYM}\tTerm {i}\t900000000000448009\n"
            ));
        }
        let mut files = vec![
            (file_pattern.replace("{kind}", "sct2_Concept"), concepts),
            (file_pattern.replace("{kind}", "sct2_Description"), descriptions),
            (
                file_pattern.replace("{kind}", "sct2_Relationship"),
                "id\teffectiveTime\tactive\tmoduleId\tsourceId\tdestinationId\trelationshipGroup\ttypeId\tcharacteristicTypeId\tmodifierId\n"
                    .to_owned(),
            ),
        ];
        if !dependencies.is_empty() {
            let mut refset = String::from(
                "id\teffectiveTime\tactive\tmoduleId\trefsetId\treferencedComponentId\tsourceEffectiveTime\ttargetEffectiveTime\n",
            );
            for (i, (module, on)) in dependencies.iter().enumerate() {
                refset.push_str(&format!(
                    "{i}\t20250101\t1\t{module}\t900000000000534007\t{on}\t20250101\t20250101\n"
                ));
            }
            files.push((
                "Snapshot/Refset/Metadata/der2_ssRefset_ModuleDependencySnapshot_INT_20250101.txt"
                    .to_owned(),
                refset,
            ));
        }
        let tmp = NamedTempFile::with_suffix(".zip").unwrap();
        let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
        for (name, content) in files {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        tmp
    }

    fn detected_edition(zip: &NamedTempFile) -> String {
        let paths = find_rf2_paths(zip.path(), &LanguageFilter::default()).unwrap();
        detect_edition_module(
            zip.path(),
            &paths.concept,
            &paths.descriptions,
            &paths.module_dependencies,
        )
        .unwrap()
    }

    /// The edition each shape of archive gives.
    ///
    /// When an expectation here changes, archives that a server has already
    /// imported can belong to another edition: raise
    /// [`snomed_edition::DETECTION_REVISION`] in the same change (#4086).
    #[test]
    fn detection_gives_these_editions() {
        const GB: &str = "Snapshot/Terminology/{kind}_UKEDSnapshot_GB1000000_20250101.txt";
        const ES: &str = "Snapshot/Terminology/{kind}_SpanishExtensionSnapshot_INT_20250101.txt";
        const INT: &str = "Snapshot/Terminology/{kind}_Snapshot_INT_20250101.txt";
        const XX: &str = "Snapshot/{kind}_Snapshot_XX1000999_20250101.txt";

        const CORE: &str = snomed_edition::INTERNATIONAL_EDITION;
        const MODEL: &str = "900000000000012004";
        const ICD10_MAP: &str = "449080006";
        const ES_EXTENSION: &str = "450829007";
        const US: &str = "731000124108";
        const US_MAP: &str = "5991000124107";
        const LOCAL: &str = "11000999102";
        const OTHER: &str = "21000999107";

        type Shape<'a> = (
            &'a str,
            &'a str,
            &'a [(&'a str, usize)],
            &'a [(&'a str, &'a str)],
            &'a str,
        );
        // Description, file names, concepts per module, dependencies, edition.
        let shapes: &[Shape] = &[
            (
                "International",
                INT,
                &[(CORE, 5), (ICD10_MAP, 1)],
                &[(ICD10_MAP, CORE)],
                CORE,
            ),
            (
                "International without dependencies",
                INT,
                &[(CORE, 5), (ICD10_MAP, 1)],
                &[],
                CORE,
            ),
            (
                "UK: the composition module, which owns almost nothing",
                GB,
                &[(CORE, 2), (UK_CLINICAL, 5), (UK_EDITION, 1)],
                &[
                    (UK_CLINICAL, CORE),
                    (UK_EDITION, UK_CLINICAL),
                    (UK_EDITION, CORE),
                ],
                UK_EDITION,
            ),
            (
                "UK, the composition module without rows",
                GB,
                &[(CORE, 2), (UK_CLINICAL, 5)],
                &[
                    (UK_CLINICAL, CORE),
                    (UK_EDITION, UK_CLINICAL),
                    (UK_EDITION, CORE),
                ],
                UK_EDITION,
            ),
            (
                "UK without dependencies: a published edition before a larger module",
                GB,
                &[(CORE, 2), (UK_CLINICAL, 5), (UK_EDITION, 1)],
                &[],
                UK_EDITION,
            ),
            (
                "Spanish, in files named like the International ones",
                ES,
                &[(CORE, 5), (ES_EDITION, 1)],
                &[(ES_EDITION, CORE)],
                ES_EDITION,
            ),
            (
                "Spanish without dependencies",
                ES,
                &[(CORE, 5), (ES_EDITION, 1)],
                &[],
                ES_EDITION,
            ),
            (
                "Spanish, with dependencies that do not name it (#4069)",
                ES,
                &[(CORE, 5), (ES_EDITION, 1)],
                &[(MODEL, CORE)],
                ES_EDITION,
            ),
            (
                "Spanish release package: the extension without International content",
                ES,
                &[(ES_EXTENSION, 2)],
                &[
                    (ES_EXTENSION, CORE),
                    (ES_EXTENSION, MODEL),
                    (ES_EXTENSION, ICD10_MAP),
                ],
                ES_EXTENSION,
            ),
            (
                "US, with a larger map module on top",
                XX,
                &[(CORE, 2), (US, 1), (US_MAP, 3)],
                &[(US, CORE), (US_MAP, US)],
                US,
            ),
            (
                "local extension of the US Edition",
                XX,
                &[(CORE, 2), (US, 5), (LOCAL, 1)],
                &[(US, CORE), (LOCAL, US)],
                LOCAL,
            ),
            (
                "two independent modules: the larger one",
                XX,
                &[(CORE, 9), (LOCAL, 1), (OTHER, 3)],
                &[(LOCAL, CORE), (OTHER, CORE)],
                OTHER,
            ),
        ];
        for (shape, files, rows, dependencies, edition) in shapes {
            assert_eq!(
                detected_edition(&make_module_zip(files, rows, dependencies)),
                *edition,
                "{shape}: if this change is intended, raise DETECTION_REVISION"
            );
        }
    }

    #[tokio::test]
    async fn import_snomed_rf2_stores_the_edition_version_uri() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let int = make_edition_zip(
            "INT",
            "20250101",
            snomed_edition::INTERNATIONAL_EDITION,
            "Foo",
        );
        import_edition(&backend, &int, None).await.unwrap();

        assert_eq!(stored_snomed_versions(&backend), [int_version("20250101")]);
        // The CodeSystem resource carries the same version.
        let (_, version) = lookup_parent(&backend, None).await.unwrap();
        assert_eq!(version, Some(int_version("20250101")));
    }

    /// The International and German editions of the same release date are two
    /// rows, and every form of version request reaches the right one.
    #[tokio::test]
    async fn import_snomed_rf2_editions_coexist_and_resolve() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let int = make_edition_zip(
            "INT",
            "20250101",
            snomed_edition::INTERNATIONAL_EDITION,
            "Foo",
        );
        let de = make_edition_zip("DE1000274", "20250101", DE_MODULE, "Foo DE");
        let de_newer = make_edition_zip("DE1000274", "20251115", DE_MODULE, "Foo DE newer");
        import_edition(&backend, &int, None).await.unwrap();
        import_edition(&backend, &de, None).await.unwrap();
        import_edition(&backend, &de_newer, None).await.unwrap();

        let mut expected = vec![
            de_version("20250101"),
            de_version("20251115"),
            int_version("20250101"),
        ];
        expected.sort();
        assert_eq!(stored_snomed_versions(&backend), expected);

        // The storage ids, which every concept and closure row repeats, carry
        // the module and the date (the date alone for the International
        // Edition), not the whole version URI. They keep the
        // `snomed-ct|` prefix the migrations select the importer's rows by.
        let mut ids: Vec<String> = {
            let conn = backend.pool().get().unwrap();
            let mut stmt = conn
                .prepare("SELECT id FROM code_systems WHERE url = ?1")
                .unwrap();
            stmt.query_map([SNOMED_URL], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        ids.sort();
        assert_eq!(
            ids,
            [
                format!("{SNOMED_ID}|{DE_MODULE}/20250101"),
                format!("{SNOMED_ID}|{DE_MODULE}/20251115"),
                format!("{SNOMED_ID}|20250101"),
            ]
        );

        let found = |display: &str, version: String| {
            Ok::<_, HtsError>((Some(display.to_owned()), Some(version)))
        };
        // No version, `current`, and the bare date: the default edition, even
        // though a German release is newer.
        assert_eq!(
            lookup_parent(&backend, None).await.unwrap(),
            found("Foo", int_version("20250101")).unwrap()
        );
        assert_eq!(
            lookup_parent(&backend, Some("current")).await.unwrap(),
            found("Foo", int_version("20250101")).unwrap()
        );
        assert_eq!(
            lookup_parent(&backend, Some("20250101")).await.unwrap(),
            found("Foo", int_version("20250101")).unwrap()
        );
        // A bare date only the German edition has.
        assert_eq!(
            lookup_parent(&backend, Some("20251115")).await.unwrap(),
            found("Foo DE newer", de_version("20251115")).unwrap()
        );
        // The full version URI, and the edition URI (newest release).
        assert_eq!(
            lookup_parent(&backend, Some(&de_version("20250101")))
                .await
                .unwrap(),
            found("Foo DE", de_version("20250101")).unwrap()
        );
        assert_eq!(
            lookup_parent(&backend, Some(&snomed_edition::edition_uri(DE_MODULE)))
                .await
                .unwrap(),
            found("Foo DE newer", de_version("20251115")).unwrap()
        );
        // Unknown releases and editions are not found.
        for missing in [
            de_version("20240101"),
            snomed_edition::edition_uri("731000124108"),
            "20240101".to_owned(),
        ] {
            assert!(
                matches!(
                    lookup_parent(&backend, Some(&missing)).await,
                    Err(HtsError::NotFound(_))
                ),
                "{missing}"
            );
        }
    }

    /// The default edition answers an unversioned request even when another
    /// edition's module id sorts above it, which a plain `version DESC` would
    /// prefer (the UK module `999000011000000103` > `900000000000207008`).
    #[tokio::test]
    async fn import_snomed_rf2_default_edition_wins_over_a_higher_module_id() {
        const UK_MODULE: &str = "999000011000000103";
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let int = make_edition_zip(
            "INT",
            "20250101",
            snomed_edition::INTERNATIONAL_EDITION,
            "Foo",
        );
        let uk = make_edition_zip("GB1000000", "20250101", UK_MODULE, "Foo UK");
        import_edition(&backend, &uk, None).await.unwrap();
        import_edition(&backend, &int, None).await.unwrap();

        assert_eq!(
            lookup_parent(&backend, None).await.unwrap(),
            (Some("Foo".to_owned()), Some(int_version("20250101")))
        );
        assert_eq!(
            lookup_parent(&backend, Some(&snomed_edition::edition_uri(UK_MODULE)))
                .await
                .unwrap(),
            (
                Some("Foo UK".to_owned()),
                Some(snomed_edition::version_uri(UK_MODULE, "20250101"))
            )
        );
    }

    #[tokio::test]
    async fn import_snomed_rf2_edition_option_overrides_detection() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let zip = make_edition_zip(
            "INT",
            "20250101",
            snomed_edition::INTERNATIONAL_EDITION,
            "Foo",
        );
        import_edition(&backend, &zip, Some(DE_MODULE))
            .await
            .unwrap();
        assert_eq!(stored_snomed_versions(&backend), [de_version("20250101")]);

        let invalid = import_edition(&backend, &zip, Some("german")).await;
        assert!(matches!(invalid, Err(HtsError::InvalidRequest(_))));
    }

    #[tokio::test]
    async fn code_system_version_has_concepts_checks_one_version() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let ctx = TenantContext::system();
        let zip = make_edition_zip(
            "INT",
            "20250101",
            snomed_edition::INTERNATIONAL_EDITION,
            "Foo",
        );
        import_edition(&backend, &zip, None).await.unwrap();

        assert!(
            backend
                .code_system_version_has_concepts(&ctx, SNOMED_URL, &int_version("20250101"))
                .await
                .unwrap()
        );
        assert!(
            !backend
                .code_system_version_has_concepts(&ctx, SNOMED_URL, &de_version("20250101"))
                .await
                .unwrap()
        );
    }

    /// A ValueSet whose include pins SNOMED CT to a bare release date or an
    /// edition URI expands against the matching edition.
    #[tokio::test]
    async fn value_set_include_version_selects_the_edition() {
        use crate::traits::ValueSetOperations;
        use crate::types::ExpandRequest;

        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let ctx = TenantContext::system();
        let int = make_edition_zip(
            "INT",
            "20250101",
            snomed_edition::INTERNATIONAL_EDITION,
            "Foo",
        );
        let de = make_edition_zip("DE1000274", "20251115", DE_MODULE, "Foo DE");
        import_edition(&backend, &int, None).await.unwrap();
        import_edition(&backend, &de, None).await.unwrap();

        for (pin, display, version) in [
            ("20250101".to_owned(), "Foo", int_version("20250101")),
            (
                snomed_edition::edition_uri(DE_MODULE),
                "Foo DE",
                de_version("20251115"),
            ),
            (de_version("20251115"), "Foo DE", de_version("20251115")),
        ] {
            let value_set = serde_json::json!({
                "resourceType": "ValueSet",
                "url": "http://example.org/vs/snomed-pinned",
                "status": "active",
                "compose": {"include": [{
                    "system": SNOMED_URL,
                    "version": pin,
                    "concept": [{"code": "123456001"}]
                }]}
            });
            let resp = backend
                .expand(
                    &ctx,
                    ExpandRequest {
                        value_set: Some(value_set),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_or_else(|e| panic!("{pin}: {e}"));
            assert_eq!(resp.contains.len(), 1, "{pin}");
            assert_eq!(resp.contains[0].display.as_deref(), Some(display), "{pin}");
            assert_eq!(
                resp.contains[0].version.as_deref(),
                Some(version.as_str()),
                "{pin}"
            );
        }
    }

    #[tokio::test]
    async fn import_snomed_rf2_missing_file_returns_error() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let ctx = TenantContext::system();

        let result = import_snomed_rf2(
            &backend,
            &ctx,
            Path::new("/nonexistent/snomed.zip"),
            500,
            false,
            &LanguageFilter::default(),
        )
        .await;
        assert!(result.is_err());
    }
}
