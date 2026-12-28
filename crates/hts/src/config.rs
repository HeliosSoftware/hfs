//! Command-line and environment configuration for the HTS binary.
//!
//! Defines the top-level [`Cli`] structure with its two subcommands
//! ([`Command::Run`] for the HTTP server and [`Command::Import`] for bulk
//! ingestion), plus the [`HtsConfig`] and [`ImportArgs`] structs that clap
//! populates from flags and `HTS_*` environment variables.
//!
//! Running `hts` with no subcommand is equivalent to `hts run` for
//! backwards-compatible behaviour.

use std::fmt;
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand, ValueEnum};
use helios_persistence::core::database_url::redact_database_url;

use crate::operations::batch::MAX_BATCH_SLOTS;

// ── Top-level CLI ─────────────────────────────────────────────────────────────

/// Top-level CLI for the Helios Terminology Server.
///
/// When no subcommand is provided the server starts with default settings,
/// preserving backwards-compatible behaviour (`hts` == `hts run`).
#[derive(Parser, Debug)]
#[command(
    name = "hts",
    about = "Helios Terminology Server — FHIR Terminology Operations",
    version
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Run the FHIR Terminology HTTP server (default when no subcommand given)
    Run(HtsConfig),
    /// Bulk-import a terminology package from the filesystem
    Import(ImportArgs),
}

// ── Server config ─────────────────────────────────────────────────────────────

/// Configuration for the Helios Terminology Server HTTP server.
// `Debug` is hand-written below: it redacts `database_url` (#2149).
#[derive(Parser, Clone)]
pub struct HtsConfig {
    /// Server port
    #[arg(long, env = "HTS_SERVER_PORT", default_value = "8090")]
    pub port: u16,

    /// Server host to bind
    #[arg(long, env = "HTS_SERVER_HOST", default_value = "127.0.0.1")]
    pub host: String,

    /// Host names requests may be addressed to (comma-separated, or * for
    /// any).
    ///
    /// A request whose `Host` header names another host is refused with 421,
    /// which is what stops a web page from reaching a loopback-only server
    /// through DNS rebinding. Ports are not compared. Left empty, the check
    /// applies only when `host` is a loopback address, and then allows the
    /// loopback names; any other bind is not checked. The loopback names
    /// stay allowed when names are listed.
    #[arg(long, env = "HTS_ALLOWED_HOSTS", default_value = "")]
    pub allowed_hosts: String,

    /// Log level (error, warn, info, debug, trace)
    #[arg(long, env = "HTS_LOG_LEVEL", default_value = "info")]
    pub log_level: String,

    /// Database URL (SQLite file path or PostgreSQL connection string)
    #[arg(
        long,
        env = "HTS_DATABASE_URL",
        default_value = "./data/hts.db",
        hide_env_values = true
    )]
    pub database_url: String,

    /// Storage backend (sqlite | postgres)
    #[arg(long, env = "HTS_STORAGE_BACKEND", default_value = "sqlite")]
    pub storage_backend: String,

    /// Enable CORS
    #[arg(long, env = "HTS_ENABLE_CORS", default_value = "true")]
    pub enable_cors: bool,

    /// Allowed CORS origins (comma-separated)
    #[arg(long, env = "HTS_CORS_ORIGINS", default_value = "*")]
    pub cors_origins: String,

    /// Maximum request body size in bytes.
    ///
    /// For requests sent with `Content-Encoding`, the limit applies to the
    /// *decompressed* body, so a small highly-compressed payload cannot
    /// bypass it. Mirrors `HFS_MAX_BODY_SIZE` / `SOF_MAX_BODY_SIZE`.
    #[arg(long, env = "HTS_MAX_BODY_SIZE", default_value = "10485760")]
    pub max_body_size: usize,

    /// Maximum size in bytes of the entries on one search page
    /// (`GET /CodeSystem`, `GET /ValueSet`, `GET /ConceptMap`). A page that
    /// would exceed it ends early and carries a `next` link for the rest. A
    /// page always holds at least one entry, so a single resource larger than
    /// the limit is still returned, alone.
    #[arg(long, env = "HTS_MAX_SEARCH_PAGE_BYTES", default_value = "10485760")]
    pub max_search_page_bytes: usize,

    /// How many batches (`POST /`, `ValueSet/$batch-validate-code` and
    /// `CodeSystem/$batch-validate-code` together) may run at once, from 1 to
    /// 256. Another one waits up to 5 s and is then refused with HTTP 503. At
    /// most 4 times this number wait; any beyond that are refused at once.
    /// Each running batch may hold 8 MiB of results. A batch counts until its
    /// answer is computed: an answer being sent, also up to 8 MiB, is held on
    /// top of those, for as long as the client takes to read it.
    #[arg(long, env = "HTS_BATCH_SLOTS", default_value = "16",
          value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_BATCH_SLOTS)))]
    pub batch_slots: u32,

    /// Bytes of computed ValueSet expansions the PostgreSQL backend keeps in
    /// memory, so that another page or filter of the same expansion is not
    /// computed again. A code takes about 75 bytes; one expansion may take
    /// half of the total, and a larger one is not kept. Once it is full, a
    /// new expansion evicts others. The SQLite backend does not use it.
    #[arg(
        long,
        env = "HTS_EXPANSION_CACHE_BYTES",
        default_value_t = DEFAULT_EXPANSION_CACHE_BYTES
    )]
    pub expansion_cache_bytes: usize,

    /// Maximum number of codes allowed in a single ValueSet expansion.
    /// Requests that would exceed this limit receive HTTP 422 with issue
    /// code `too-costly`.
    #[arg(long, env = "HTS_MAX_EXPANSION_SIZE", default_value = "3500")]
    pub max_expansion_size: u32,

    /// Largest expansion size a request may ask for through the
    /// `X-TOO-COSTLY-THRESHOLD` header. The header lowers the limit for its
    /// own request or raises it up to this value, never beyond. A value
    /// below `HTS_MAX_EXPANSION_SIZE` is treated as `HTS_MAX_EXPANSION_SIZE`.
    #[arg(long, env = "HTS_MAX_EXPANSION_SIZE_CEILING", default_value = "100000")]
    pub max_expansion_size_ceiling: u32,

    /// Maximum number of rows one evaluation of a ValueSet `compose` may read
    /// across its include, exclude and `valueSet` clauses. Applies with or
    /// without `count`; past it the request receives HTTP 422 with issue code
    /// `too-costly`.
    #[arg(long, env = "HTS_MAX_COMPOSE_ROWS", default_value = "3000000")]
    pub max_compose_rows: usize,

    /// Directory of terminology distribution files to auto-import on first
    /// run. When set and pointing at an existing directory, the server
    /// checks whether the target database already contains any code
    /// systems; if none, it imports every recognized file in the
    /// directory before starting the HTTP listener. The Docker image ships
    /// with this set to `/app/terminology-data` so first `docker run`
    /// boots a populated server automatically. Leave empty to disable.
    #[arg(long, env = "HTS_BOOTSTRAP_DIR", default_value = "")]
    pub bootstrap_dir: String,

    /// Number of concepts per import batch during bootstrap sync. Each batch
    /// is one database transaction plus fixed per-batch bookkeeping (metadata
    /// upsert, cache invalidation), so larger batches amortize that overhead
    /// for big terminologies (SNOMED CT, LOINC) at the cost of peak memory.
    /// Mirrors the `--batch-size` flag of `hts import` (whose default stays
    /// at 500 for memory-constrained ad-hoc runs).
    #[arg(long, env = "HTS_BOOTSTRAP_BATCH_SIZE", default_value = "5000")]
    pub bootstrap_batch_size: usize,

    /// Comma-separated BCP-47 language tags to import from multilingual
    /// terminology distributions (SNOMED CT RF2 descriptions, LOINC
    /// linguistic variants), e.g. `de,fr-FR`. Matching is BCP-47-aware
    /// (`de` admits `de-DE` and vice versa) and English is always retained.
    /// Empty (the default) imports every language present in the source.
    /// Changing this re-triggers bootstrap imports of affected files.
    #[arg(long, env = "HTS_IMPORT_LANGUAGES", default_value = "")]
    pub import_languages: String,

    /// SNOMED CT edition that answers requests for `http://snomed.info/sct`
    /// without a version (and `version=current`), as the SCTID of the
    /// edition's module: `900000000000207008` is the International Edition,
    /// `11000274103` the German edition, for instance. Requests that name an
    /// edition or a release are not affected. See
    /// [`crate::snomed_edition`].
    #[arg(
        long,
        env = "HTS_SNOMED_DEFAULT_EDITION",
        default_value = "900000000000207008"
    )]
    pub snomed_default_edition: String,

    /// SNOMED CT editions of archives in `HTS_BOOTSTRAP_DIR`, for archives
    /// whose edition is not detected correctly: `<file name>=<module SCTID>`,
    /// separated by commas, e.g.
    /// `uk_sct2mo_40.0.0_20250402.zip=83821000000107`. Changing the entry of a
    /// file re-triggers its bootstrap import. See
    /// [`crate::snomed_edition::ArchiveEditions`].
    #[arg(long, env = "HTS_SNOMED_ARCHIVE_EDITIONS", default_value = "")]
    pub snomed_archive_editions: String,

    /// Mount the optional HTS administrative UI (crates/hts-ui) at `/ui`.
    ///
    /// On by default, matching HFS's always-on UI, so local dev gets the
    /// same experience out of the box. Operators who deploy behind an API
    /// gateway and don't want an HTML surface listening at all can opt out
    /// with `HTS_UI_ENABLED=false`; the HTML surface is an operator
    /// convenience, not part of the FHIR contract.
    #[arg(long, env = "HTS_UI_ENABLED", default_value = "true")]
    pub ui_enabled: bool,

    /// Shared bearer token for the routes that change content (#2878).
    ///
    /// When set, resource create, update and delete, `POST /import` and the
    /// UI's `POST /ui/hts/import` need `Authorization: Bearer <token>` and
    /// answer `401` without it. Reads and read operations stay open. Unset
    /// or empty (the default) leaves every route open.
    #[arg(long, env = "HTS_API_TOKEN", hide_env_values = true)]
    pub api_token: Option<String>,
}

/// Prints `database_url` without credentials or connection options (#2149).
/// Destructures every field, so a new field fails to compile until it is
/// listed here.
impl fmt::Debug for HtsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            port,
            host,
            allowed_hosts,
            log_level,
            database_url,
            storage_backend,
            enable_cors,
            cors_origins,
            max_body_size,
            max_search_page_bytes,
            batch_slots,
            expansion_cache_bytes,
            max_expansion_size,
            max_expansion_size_ceiling,
            max_compose_rows,
            bootstrap_dir,
            bootstrap_batch_size,
            import_languages,
            snomed_default_edition,
            snomed_archive_editions,
            ui_enabled,
            api_token,
        } = self;
        f.debug_struct("HtsConfig")
            .field("port", port)
            .field("host", host)
            .field("allowed_hosts", allowed_hosts)
            .field("log_level", log_level)
            .field(
                "database_url",
                &redact_database_url(database_url, storage_backend),
            )
            .field("storage_backend", storage_backend)
            .field("enable_cors", enable_cors)
            .field("cors_origins", cors_origins)
            .field("max_body_size", max_body_size)
            .field("max_search_page_bytes", max_search_page_bytes)
            .field("batch_slots", batch_slots)
            .field("expansion_cache_bytes", expansion_cache_bytes)
            .field("max_expansion_size", max_expansion_size)
            .field("max_expansion_size_ceiling", max_expansion_size_ceiling)
            .field("max_compose_rows", max_compose_rows)
            .field("bootstrap_dir", bootstrap_dir)
            .field("bootstrap_batch_size", bootstrap_batch_size)
            .field("import_languages", import_languages)
            .field("snomed_default_edition", snomed_default_edition)
            .field("snomed_archive_editions", snomed_archive_editions)
            .field("ui_enabled", ui_enabled)
            .field("api_token", &api_token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl HtsConfig {
    /// Returns the socket address string for binding.
    pub fn socket_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// Whether `HTS_API_TOKEN` is set to a value that is not blank.
    pub fn api_token_configured(&self) -> bool {
        crate::api_token::ApiToken::from_config(self.api_token.as_deref()).is_some()
    }
}

/// Default for `HTS_MAX_SEARCH_PAGE_BYTES`: 10 MiB.
pub const DEFAULT_MAX_SEARCH_PAGE_BYTES: usize = 10 * 1024 * 1024;

/// Default for `HTS_MAX_COMPOSE_ROWS`. Admits a value set of the whole of
/// SNOMED CT, RxNorm, LOINC and ICD-10-CM, about 1.1 million concepts.
pub const DEFAULT_MAX_COMPOSE_ROWS: usize = 3_000_000;
/// Default for `HTS_EXPANSION_CACHE_BYTES`: 1 GiB.
///
/// About 14 million codes: several whole code systems of the size of
/// SNOMED CT, or the 10,000-code expansions of more than 1,400 different
/// composes. With less than clients keep asking for, their next page is a full
/// computation instead of a memory read.
pub const DEFAULT_EXPANSION_CACHE_BYTES: usize = 1024 * 1024 * 1024;

impl Default for HtsConfig {
    fn default() -> Self {
        Self {
            port: 8090,
            host: "127.0.0.1".into(),
            allowed_hosts: String::new(),
            log_level: "info".into(),
            database_url: "./data/hts.db".into(),
            storage_backend: "sqlite".into(),
            enable_cors: true,
            cors_origins: "*".into(),
            max_body_size: 10 * 1024 * 1024, // 10MB
            max_search_page_bytes: DEFAULT_MAX_SEARCH_PAGE_BYTES,
            batch_slots: crate::operations::batch::BATCH_SLOTS as u32,
            expansion_cache_bytes: DEFAULT_EXPANSION_CACHE_BYTES,
            max_expansion_size: 10_000,
            max_expansion_size_ceiling: 100_000,
            max_compose_rows: DEFAULT_MAX_COMPOSE_ROWS,
            bootstrap_dir: String::new(),
            bootstrap_batch_size: 5000,
            import_languages: String::new(),
            snomed_default_edition: crate::snomed_edition::INTERNATIONAL_EDITION.into(),
            snomed_archive_editions: String::new(),
            ui_enabled: true,
            api_token: None,
        }
    }
}

// ── Import format ─────────────────────────────────────────────────────────────

/// Terminology distribution format for `hts import`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ImportFormat {
    /// HL7 FHIR NPM package (.tgz) from terminology.hl7.org
    #[value(name = "hl7-npm")]
    Hl7Npm,
    /// SNOMED CT RF2 snapshot distribution (.zip)
    #[value(name = "snomed-rf2")]
    SnomedRf2,
    /// LOINC CSV distribution (.zip) from loinc.org
    #[value(name = "loinc")]
    Loinc,
    /// ICD-10-CM tabular XML from CMS
    #[value(name = "icd10-cm")]
    Icd10Cm,
    /// ICD-9-CM pipe-delimited text from CMS (retired 2015, public domain)
    #[value(name = "icd9-cm")]
    Icd9Cm,
    /// RxNorm RRF files from NLM
    #[value(name = "rxnorm")]
    Rxnorm,
    /// UCUM ucum-essence.xml from unitsofmeasure.org (or bundled in HL7 THO)
    #[value(name = "ucum")]
    Ucum,
    /// NCI Thesaurus flat-text (Thesaurus.txt) from NCI EVS
    #[value(name = "nci-thesaurus")]
    NciThesaurus,
    /// MeSH XML (mesh.xml / desc*.xml) from NLM
    #[value(name = "mesh")]
    Mesh,
    /// DICOM Part 16 code table CSV/TSV from NEMA
    #[value(name = "dicom")]
    Dicom,
    /// HL7 v2 tables XML (redistributed with attribution; also bundled in THO)
    #[value(name = "hl7-v2-tables")]
    Hl7V2Tables,
    /// NUCC Provider Taxonomy CSV from nucc.org
    #[value(name = "nucc")]
    Nucc,
    /// FDA National Drug Code Directory (`product.txt` or `ndctext.zip`) — public domain
    #[value(name = "ndc")]
    Ndc,
    /// Plain FHIR Bundle JSON file (.json) containing CodeSystem/ValueSet/ConceptMap resources
    #[value(name = "fhir-bundle")]
    FhirBundle,
}

impl fmt::Display for ImportFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImportFormat::Hl7Npm => write!(f, "hl7-npm"),
            ImportFormat::SnomedRf2 => write!(f, "snomed-rf2"),
            ImportFormat::Loinc => write!(f, "loinc"),
            ImportFormat::Icd10Cm => write!(f, "icd10-cm"),
            ImportFormat::Icd9Cm => write!(f, "icd9-cm"),
            ImportFormat::Rxnorm => write!(f, "rxnorm"),
            ImportFormat::Ucum => write!(f, "ucum"),
            ImportFormat::NciThesaurus => write!(f, "nci-thesaurus"),
            ImportFormat::Mesh => write!(f, "mesh"),
            ImportFormat::Dicom => write!(f, "dicom"),
            ImportFormat::Hl7V2Tables => write!(f, "hl7-v2-tables"),
            ImportFormat::Nucc => write!(f, "nucc"),
            ImportFormat::Ndc => write!(f, "ndc"),
            ImportFormat::FhirBundle => write!(f, "fhir-bundle"),
        }
    }
}

/// Auto-detect the import format from the file at `path`.
///
/// Detection rules (in order):
/// - `.tgz` / `.tar.gz` → [`ImportFormat::Hl7Npm`]
/// - `.xml` containing "tabular" in the filename → [`ImportFormat::Icd10Cm`]
/// - `.rrf` (case-insensitive) → [`ImportFormat::Rxnorm`]
/// - directory → [`ImportFormat::Rxnorm`]
/// - `.zip` → peeks into the archive to distinguish formats
/// - `.json` → peeks to check for `"resourceType":"Bundle"` → [`ImportFormat::FhirBundle`]
/// - anything else → `None` (user must pass `--format`)
pub fn detect_format(path: &Path) -> Option<ImportFormat> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase();

    if name.ends_with(".tgz") || name.ends_with(".tar.gz") {
        return Some(ImportFormat::Hl7Npm);
    }
    // Only detect ICD-10-CM for XML files that look like the CMS tabular file
    // (e.g. icd10cm_tabular_2025.xml). Generic .xml files require --format.
    if name.ends_with(".xml") && name.contains("tabular") {
        return Some(ImportFormat::Icd10Cm);
    }
    // UCUM essence XML (e.g. ucum-essence.xml, ucum_2.1.xml).
    if name.ends_with(".xml") && (name.contains("ucum") || name.contains("essence")) {
        return Some(ImportFormat::Ucum);
    }
    // MeSH XML (e.g. mesh2025.xml, desc2025.xml).
    if name.ends_with(".xml") && (name.contains("mesh") || name.starts_with("desc")) {
        return Some(ImportFormat::Mesh);
    }
    // NCI Thesaurus flat text.
    if name.ends_with(".txt") && name.contains("thesaurus") {
        return Some(ImportFormat::NciThesaurus);
    }
    // NUCC taxonomy CSV.
    if name.ends_with(".csv") && (name.contains("nucc") || name.contains("taxonomy")) {
        return Some(ImportFormat::Nucc);
    }
    // NDC flat text file distributed directly (e.g. product.txt or ndctext.txt).
    if name == "product.txt" || name.contains("ndctext") {
        return Some(ImportFormat::Ndc);
    }
    if name.ends_with(".rrf") {
        return Some(ImportFormat::Rxnorm);
    }
    if path.is_dir() {
        return Some(ImportFormat::Rxnorm);
    }
    if name.ends_with(".zip") {
        return detect_zip_format(path);
    }
    if name.ends_with(".json") {
        return detect_json_format(path);
    }
    None
}

/// Peek into a ZIP to identify the terminology distribution format.
///
/// Checks entry names in order:
/// - Contains `concept_full` or `description_full`, or is named
///   `sct2_Concept_*` or `sct2_Description_*` (RF2) → SNOMED RF2
/// - Ends with `loinctable.csv` → LOINC
/// - Ends with `rxnconso.rrf` → RxNorm
/// - Ends with `.xml` and contains `tabular` → ICD-10-CM
/// - Otherwise → `None` (user must pass `--format`)
fn detect_zip_format(path: &Path) -> Option<ImportFormat> {
    let file = std::fs::File::open(path).ok()?;
    let mut zip = zip::ZipArchive::new(file).ok()?;

    for i in 0..zip.len() {
        let Ok(entry) = zip.by_index(i) else {
            continue; // skip unreadable entries (zip64, encoding issues, etc.)
        };
        let entry_name = entry.name().map(|n| n.to_lowercase()).unwrap_or_default();
        // Some extensions put their name before the release type, as in
        // `sct2_Concept_SpanishExtensionFull_INT_20250101.txt`.
        let rf2_name = entry_name.rsplit('/').next().unwrap_or(&entry_name);
        if entry_name.contains("concept_full")
            || entry_name.contains("description_full")
            || rf2_name.starts_with("sct2_concept_")
            || rf2_name.starts_with("sct2_description_")
        {
            return Some(ImportFormat::SnomedRf2);
        }
        // Match the LOINC main table however it is named inside the ZIP.
        // Official LOINC ZIPs use various layouts:
        //   - Flat:  LoincTable.csv  (older releases)
        //   - Flat:  Loinc.csv       (some releases)
        //   - Nested: Loinc_2.77/LoincTable.csv
        //   - Nested: Loinc_2.77/Loinc.csv
        // The importer's find_loinc_paths() accepts any file whose filename
        // starts with "loinc" and does not contain "panel" (to exclude panel
        // supplements). Mirror that logic here so detection and parsing agree.
        {
            let fname = entry_name.rsplit('/').next().unwrap_or(&entry_name);
            if fname.ends_with(".csv") && fname.starts_with("loinc") && !fname.contains("panel") {
                return Some(ImportFormat::Loinc);
            }
        }
        if entry_name.ends_with("rxnconso.rrf") {
            return Some(ImportFormat::Rxnorm);
        }
        if entry_name.ends_with(".xml") && entry_name.contains("tabular") {
            return Some(ImportFormat::Icd10Cm);
        }
        if entry_name.contains("_desc_long_dx") || entry_name.contains("_desc_short_dx") {
            return Some(ImportFormat::Icd9Cm);
        }
        if entry_name.ends_with(".xml")
            && (entry_name.contains("ucum") || entry_name.contains("essence"))
        {
            return Some(ImportFormat::Ucum);
        }
        if entry_name.ends_with(".txt") && entry_name.contains("thesaurus") {
            return Some(ImportFormat::NciThesaurus);
        }
        if entry_name.ends_with(".xml") && {
            let fname = entry_name.split('/').next_back().unwrap_or(&entry_name);
            entry_name.contains("mesh") || fname.starts_with("desc")
        } {
            return Some(ImportFormat::Mesh);
        }
        if (entry_name.ends_with(".csv")
            || entry_name.ends_with(".tsv")
            || entry_name.ends_with(".txt"))
            && (entry_name.contains("dicom") || entry_name.contains("dcm"))
        {
            return Some(ImportFormat::Dicom);
        }
        if entry_name.ends_with(".csv")
            && (entry_name.contains("nucc") || entry_name.contains("taxonomy"))
        {
            return Some(ImportFormat::Nucc);
        }
        // NDC: ZIP containing product.txt (e.g. ndctext.zip from FDA).
        if entry_name == "product.txt" || entry_name.ends_with("/product.txt") {
            return Some(ImportFormat::Ndc);
        }
    }
    None
}

/// Peek into a JSON file to detect whether it is a FHIR Bundle.
///
/// Reads the first 256 bytes and looks for `"resourceType"` + `"Bundle"`.
/// Returns `None` when the file is not a FHIR Bundle or cannot be read.
fn detect_json_format(path: &Path) -> Option<ImportFormat> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = [0u8; 256];
    let n = f.read(&mut buf).unwrap_or(0);
    let preview = std::str::from_utf8(&buf[..n]).unwrap_or("");
    if preview.contains("\"resourceType\"") && preview.contains("\"Bundle\"") {
        return Some(ImportFormat::FhirBundle);
    }
    None
}

// ── Import args ───────────────────────────────────────────────────────────────

/// Arguments for `hts import`.
// `Debug` is hand-written below: it redacts `database_url` (#2149).
#[derive(Parser)]
pub struct ImportArgs {
    /// Path to the terminology package file or directory
    pub path: std::path::PathBuf,

    /// Terminology distribution format. Auto-detected from the file when omitted.
    /// Required for .zip files (cannot distinguish SNOMED from LOINC by extension alone).
    #[arg(long, value_enum)]
    pub format: Option<ImportFormat>,

    /// Database URL (SQLite file path or PostgreSQL connection string)
    #[arg(
        long,
        env = "HTS_DATABASE_URL",
        default_value = "./data/hts.db",
        hide_env_values = true
    )]
    pub database_url: String,

    /// Storage backend to import into (`sqlite` or `postgres`)
    #[arg(long, env = "HTS_STORAGE_BACKEND", default_value = "sqlite")]
    pub storage_backend: String,

    /// Log level (error, warn, info, debug, trace)
    #[arg(long, env = "HTS_LOG_LEVEL", default_value = "info")]
    pub log_level: String,

    /// Number of resources per import batch (controls peak memory usage)
    #[arg(long, default_value = "500")]
    pub batch_size: usize,

    /// Comma-separated BCP-47 language tags to import from multilingual
    /// distributions (SNOMED CT RF2 descriptions, LOINC linguistic
    /// variants), e.g. `de,fr-FR`. Matching is BCP-47-aware (`de` admits
    /// `de-DE` and vice versa) and English is always retained. Empty (the
    /// default) imports every language present in the source.
    #[arg(long, env = "HTS_IMPORT_LANGUAGES", default_value = "")]
    pub languages: String,

    /// SNOMED CT edition of the archive, as the SCTID of the edition's module
    /// (e.g. `11000274103` for the German edition). Detected from the archive
    /// when omitted. Only for `snomed-rf2` archives. For a directory, give
    /// `<file name>=<SCTID>` per archive, separated by commas; archives that
    /// are not listed are detected.
    #[arg(long)]
    pub edition: Option<String>,

    /// RF2 archive of the release that a SNOMED CT extension package is based
    /// on, usually the International Edition. The two are merged and stored as
    /// one edition. Needed for packages that hold only the extension, such as
    /// the Spanish release. Only for a single `snomed-rf2` archive.
    #[arg(long, value_name = "ARCHIVE")]
    pub base: Option<PathBuf>,

    /// Parse and count resources without writing anything to the database
    #[arg(long)]
    pub dry_run: bool,

    /// Emit per-batch progress details to stderr during import
    #[arg(long)]
    pub verbose: bool,
}

/// Prints `database_url` without credentials or connection options (#2149).
/// Destructures every field, so a new field fails to compile until it is
/// listed here.
impl fmt::Debug for ImportArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            path,
            format,
            database_url,
            storage_backend,
            log_level,
            batch_size,
            languages,
            edition,
            base,
            dry_run,
            verbose,
        } = self;
        f.debug_struct("ImportArgs")
            .field("path", path)
            .field("format", format)
            .field(
                "database_url",
                &redact_database_url(database_url, storage_backend),
            )
            .field("storage_backend", storage_backend)
            .field("log_level", log_level)
            .field("batch_size", batch_size)
            .field("languages", languages)
            .field("edition", edition)
            .field("base", base)
            .field("dry_run", dry_run)
            .field("verbose", verbose)
            .finish()
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_compose_rows_can_be_set_and_defaults_to_three_million() {
        let parse = |args: &[&str]| HtsConfig::try_parse_from(args).map(|c| c.max_compose_rows);
        assert_eq!(
            parse(&["hts", "--max-compose-rows", "5000000"]).unwrap(),
            5_000_000
        );
        assert_eq!(HtsConfig::default().max_compose_rows, 3_000_000);
        // clap's default is a literal of its own.
        if std::env::var_os("HTS_MAX_COMPOSE_ROWS").is_none() {
            assert_eq!(parse(&["hts"]).unwrap(), DEFAULT_MAX_COMPOSE_ROWS);
        }
    }

    #[test]
    fn the_batch_slots_go_from_1_to_256() {
        let parse = |slots: &str| HtsConfig::try_parse_from(["hts", "--batch-slots", slots]);
        assert_eq!(parse("9").unwrap().batch_slots, 9);
        assert_eq!(parse("1").unwrap().batch_slots, 1);
        assert_eq!(parse("256").unwrap().batch_slots, 256);
        for refused in ["0", "257"] {
            let error = parse(refused).expect_err(refused).to_string();
            assert!(error.contains("1..=256"), "{error}");
        }
        let unset = HtsConfig::try_parse_from(["hts"]).unwrap().batch_slots;
        assert_eq!((unset, HtsConfig::default().batch_slots), (16, 16));
    }

    #[test]
    fn the_expansion_cache_takes_one_gibibyte_unless_set() {
        let gib = 1024 * 1024 * 1024;
        let bytes = |args: &[&str]| {
            HtsConfig::try_parse_from([&["hts"], args].concat())
                .unwrap()
                .expansion_cache_bytes
        };
        assert_eq!(
            (bytes(&[]), HtsConfig::default().expansion_cache_bytes),
            (gib, gib)
        );
        assert_eq!(bytes(&["--expansion-cache-bytes", "5"]), 5);
    }

    #[test]
    fn detect_tgz_extension() {
        assert_eq!(
            detect_format(Path::new("hl7.terminology.r4-6.0.0.tgz")),
            Some(ImportFormat::Hl7Npm)
        );
    }

    #[test]
    fn detect_tar_gz_extension() {
        assert_eq!(
            detect_format(Path::new("package.tar.gz")),
            Some(ImportFormat::Hl7Npm)
        );
    }

    #[test]
    fn detect_xml_tabular_returns_icd10() {
        assert_eq!(
            detect_format(Path::new("icd10cm_tabular_2025.xml")),
            Some(ImportFormat::Icd10Cm)
        );
    }

    #[test]
    fn detect_xml_generic_returns_none() {
        // A non-tabular XML (FHIR resource, CDA, etc.) must not auto-detect as ICD-10-CM
        assert_eq!(detect_format(Path::new("patient.xml")), None);
        assert_eq!(detect_format(Path::new("bundle.xml")), None);
    }

    #[test]
    fn detect_rrf_extension() {
        assert_eq!(
            detect_format(Path::new("RXNCONSO.RRF")),
            Some(ImportFormat::Rxnorm)
        );
    }

    #[test]
    fn detect_rrf_lowercase() {
        assert_eq!(
            detect_format(Path::new("rxnconso.rrf")),
            Some(ImportFormat::Rxnorm)
        );
    }

    #[test]
    fn detect_unknown_returns_none() {
        assert_eq!(detect_format(Path::new("terms.csv")), None);
        assert_eq!(detect_format(Path::new("data.json")), None);
        assert_eq!(detect_format(Path::new("archive.7z")), None);
    }

    #[test]
    fn detect_directory_returns_rxnorm() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(detect_format(dir.path()), Some(ImportFormat::Rxnorm));
    }

    #[test]
    fn detect_zip_snomed() {
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file(
                "SnomedCT/Snapshot/Terminology/Concept_Full_INT_20240101.txt",
                opts,
            )
            .unwrap();
            zip.write_all(b"dummy").unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(detect_format(tmp.path()), Some(ImportFormat::SnomedRf2));
    }

    #[test]
    fn detect_zip_snomed_extension_name_before_release_type() {
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file(
                "Full/Terminology/sct2_Concept_SpanishExtensionFull_INT_20250101.txt",
                opts,
            )
            .unwrap();
            zip.write_all(b"dummy").unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(detect_format(tmp.path()), Some(ImportFormat::SnomedRf2));
    }

    #[test]
    fn detect_zip_loinc() {
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("LoincTable.csv", opts).unwrap();
            zip.write_all(b"dummy").unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(detect_format(tmp.path()), Some(ImportFormat::Loinc));
    }

    #[test]
    fn detect_zip_loinc_plain_name() {
        // Some LOINC releases ship as Loinc.csv (without "Table").
        // detect_zip_format must still detect these as LOINC.
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("Loinc_2.80/Loinc.csv", opts).unwrap();
            zip.write_all(b"dummy").unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(detect_format(tmp.path()), Some(ImportFormat::Loinc));
    }

    #[test]
    fn detect_zip_loinc_nested_table() {
        // LOINC ≥ 2.77 ships as Loinc_<ver>/LoincTable.csv (nested layout).
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("Loinc_2.77/LoincTable.csv", opts).unwrap();
            zip.write_all(b"dummy").unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(detect_format(tmp.path()), Some(ImportFormat::Loinc));
    }

    #[test]
    fn detect_zip_unknown_returns_none() {
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("readme.txt", opts).unwrap();
            zip.write_all(b"dummy").unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(detect_format(tmp.path()), None);
    }

    #[test]
    fn detect_zip_rxnorm() {
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("rrf/RXNCONSO.RRF", opts).unwrap();
            zip.write_all(b"dummy").unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(detect_format(tmp.path()), Some(ImportFormat::Rxnorm));
    }

    #[test]
    fn detect_zip_icd10_tabular_xml() {
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("icd10cm_tabular_2025.xml", opts).unwrap();
            zip.write_all(b"<ICD10CM.tabular/>").unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(detect_format(tmp.path()), Some(ImportFormat::Icd10Cm));
    }

    #[test]
    fn import_format_display() {
        assert_eq!(ImportFormat::Hl7Npm.to_string(), "hl7-npm");
        assert_eq!(ImportFormat::SnomedRf2.to_string(), "snomed-rf2");
        assert_eq!(ImportFormat::Loinc.to_string(), "loinc");
        assert_eq!(ImportFormat::Icd10Cm.to_string(), "icd10-cm");
        assert_eq!(ImportFormat::Icd9Cm.to_string(), "icd9-cm");
        assert_eq!(ImportFormat::Rxnorm.to_string(), "rxnorm");
        assert_eq!(ImportFormat::Ucum.to_string(), "ucum");
        assert_eq!(ImportFormat::NciThesaurus.to_string(), "nci-thesaurus");
        assert_eq!(ImportFormat::Mesh.to_string(), "mesh");
        assert_eq!(ImportFormat::Dicom.to_string(), "dicom");
        assert_eq!(ImportFormat::Hl7V2Tables.to_string(), "hl7-v2-tables");
        assert_eq!(ImportFormat::Nucc.to_string(), "nucc");
    }

    // ── New format auto-detection (direct file) ───────────────────────────────

    #[test]
    fn detect_ucum_xml() {
        assert_eq!(
            detect_format(Path::new("ucum-essence.xml")),
            Some(ImportFormat::Ucum)
        );
        assert_eq!(
            detect_format(Path::new("ucum_2.2.xml")),
            Some(ImportFormat::Ucum)
        );
    }

    #[test]
    fn detect_mesh_xml() {
        assert_eq!(
            detect_format(Path::new("desc2026.xml")),
            Some(ImportFormat::Mesh)
        );
        assert_eq!(
            detect_format(Path::new("mesh2025.xml")),
            Some(ImportFormat::Mesh)
        );
    }

    #[test]
    fn detect_nci_thesaurus_txt() {
        assert_eq!(
            detect_format(Path::new("Thesaurus.txt")),
            Some(ImportFormat::NciThesaurus)
        );
        assert_eq!(
            detect_format(Path::new("nci_thesaurus_2024.txt")),
            Some(ImportFormat::NciThesaurus)
        );
    }

    #[test]
    fn detect_nucc_csv() {
        assert_eq!(
            detect_format(Path::new("nucc_taxonomy_250.csv")),
            Some(ImportFormat::Nucc)
        );
        assert_eq!(
            detect_format(Path::new("provider_taxonomy.csv")),
            Some(ImportFormat::Nucc)
        );
    }

    // ── New format ZIP detection ──────────────────────────────────────────────

    #[test]
    fn detect_zip_ucum() {
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("ucum-essence.xml", opts).unwrap();
            zip.write_all(b"<root/>").unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(detect_format(tmp.path()), Some(ImportFormat::Ucum));
    }

    #[test]
    fn detect_zip_nci_thesaurus() {
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("Thesaurus.txt", opts).unwrap();
            zip.write_all(b"dummy").unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(detect_format(tmp.path()), Some(ImportFormat::NciThesaurus));
    }

    #[test]
    fn detect_zip_mesh_via_desc_prefix() {
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            // File is nested inside a subdirectory — tests the starts_with fix
            zip.start_file("mesh2026/desc2026.xml", opts).unwrap();
            zip.write_all(b"<MeshHeadingList/>").unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(detect_format(tmp.path()), Some(ImportFormat::Mesh));
    }

    #[test]
    fn detect_zip_dicom() {
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("dicom_codes.csv", opts).unwrap();
            zip.write_all(b"dummy").unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(detect_format(tmp.path()), Some(ImportFormat::Dicom));
    }

    #[test]
    fn detect_zip_nucc() {
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("nucc_taxonomy_250.csv", opts).unwrap();
            zip.write_all(b"dummy").unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(detect_format(tmp.path()), Some(ImportFormat::Nucc));
    }

    #[test]
    fn detect_zip_icd9_desc_long_dx() {
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("CMS32_DESC_LONG_DX.txt", opts).unwrap();
            zip.write_all(b"001|Cholera\n").unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(detect_format(tmp.path()), Some(ImportFormat::Icd9Cm));
    }

    #[test]
    fn detect_zip_icd9_desc_short_dx() {
        use std::io::Write;
        let tmp = tempfile::NamedTempFile::with_suffix(".zip").unwrap();
        {
            let mut zip = zip::ZipWriter::new(tmp.reopen().unwrap());
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("CMS32_DESC_SHORT_DX.txt", opts).unwrap();
            zip.write_all(b"001|Cholera\n").unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(detect_format(tmp.path()), Some(ImportFormat::Icd9Cm));
    }

    // ── Secrets stay out of `--help` and `Debug` (#2149) ─────────────

    #[test]
    fn help_hides_the_database_url_value() {
        use clap::CommandFactory;
        let cli = Cli::command();
        for subcommand in ["run", "import"] {
            let arg = cli
                .find_subcommand(subcommand)
                .unwrap_or_else(|| panic!("no `{subcommand}` subcommand"))
                .get_arguments()
                .find(|arg| arg.get_env().is_some_and(|env| env == "HTS_DATABASE_URL"))
                .unwrap_or_else(|| panic!("`{subcommand}` does not read HTS_DATABASE_URL"));
            assert!(
                arg.is_hide_env_values_set(),
                "`hts {subcommand} --help` would print HTS_DATABASE_URL"
            );
        }
    }

    const PG_URL: &str = "postgres://hts:DB-SECRET@db.internal:5432/hts?sslpassword=OPT-SECRET";

    #[test]
    fn debug_redacts_the_database_url() {
        let config = HtsConfig {
            database_url: PG_URL.to_string(),
            storage_backend: "postgres".to_string(),
            ..Default::default()
        };
        let args = ImportArgs {
            path: "snomed.zip".into(),
            format: None,
            database_url: PG_URL.to_string(),
            storage_backend: "postgres".to_string(),
            log_level: "info".to_string(),
            batch_size: 500,
            languages: String::new(),
            edition: None,
            base: None,
            dry_run: false,
            verbose: false,
        };
        for debug in [
            format!("{config:?}"),
            format!("{config:#?}"),
            format!("{args:?}"),
            format!("{:?}", Command::Run(config.clone())),
        ] {
            assert!(!debug.contains("SECRET"), "secret in Debug output: {debug}");
            assert!(debug.contains("database_url"), "{debug}");
        }
    }

    #[test]
    fn the_api_token_stays_out_of_help_and_debug() {
        use clap::CommandFactory;
        let arg = Cli::command()
            .find_subcommand("run")
            .expect("no `run` subcommand")
            .get_arguments()
            .find(|arg| arg.get_env().is_some_and(|env| env == "HTS_API_TOKEN"))
            .expect("`run` does not read HTS_API_TOKEN")
            .clone();
        assert!(arg.is_hide_env_values_set());

        let config = HtsConfig {
            api_token: Some("TOKEN-SECRET".to_string()),
            ..Default::default()
        };
        assert!(config.api_token_configured());
        for debug in [format!("{config:?}"), format!("{config:#?}")] {
            assert!(!debug.contains("SECRET"), "token in Debug output: {debug}");
            assert!(debug.contains("api_token"), "{debug}");
        }
    }

    #[test]
    fn a_blank_api_token_is_not_configured() {
        for api_token in [None, Some(String::new()), Some("  ".to_string())] {
            let config = HtsConfig {
                api_token,
                ..Default::default()
            };
            assert!(!config.api_token_configured());
        }
    }

    #[test]
    fn debug_shows_a_sqlite_database_path() {
        let config = HtsConfig::default();
        assert!(format!("{config:?}").contains("./data/hts.db"));
    }
}
