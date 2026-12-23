//! SNOMED CT edition identity.
//!
//! A SNOMED CT edition is identified by the SCTID of its top module, and a
//! release of it by the edition's version URI
//! `http://snomed.info/sct/{module}/version/{YYYYMMDD}` (the version format the
//! FHIR SNOMED CT guidance defines). The RF2 importer stores that URI as
//! `CodeSystem.version`, so several editions, and several releases of each,
//! coexist under the one canonical URL `http://snomed.info/sct`.
//!
//! This module holds the parsing and selection rules shared by the importer
//! and both storage backends:
//!
//! | Requested `version` | Selects |
//! |---|---|
//! | `http://snomed.info/sct/{module}/version/{date}` | that release |
//! | `http://snomed.info/sct/{module}` | the newest release of that edition |
//! | `{date}` (8 digits) | the release with that date, the default edition's first |
//! | `current` / none | the default edition's newest release (ordering, see [`crate::backends`]) |
//!
//! The default edition is set once at startup from `HTS_SNOMED_DEFAULT_EDITION`
//! (see [`set_default_edition`]) and is the International Edition otherwise.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

/// Canonical URL of SNOMED CT.
pub const SNOMED_URL: &str = "http://snomed.info/sct";

/// Module SCTID of the SNOMED CT International Edition (core module).
pub const INTERNATIONAL_EDITION: &str = "900000000000207008";

const URI_PREFIX: &str = "http://snomed.info/sct/";
const VERSION_SEGMENT: &str = "/version/";

static DEFAULT_EDITION: OnceLock<String> = OnceLock::new();

/// Modules that identify a published edition other than the International one.
///
/// The ids are the default modules in the `codesystem.config.*` entries of
/// SNOMED International's Snowstorm server, plus the module of the Spanish
/// release package. The list settles cases the module dependencies leave open
/// (see [`candidate_editions`]), and names the modules whose short-format id
/// looks like one of the International Edition. Any other edition that is
/// missing here is still detected. Raise [`DETECTION_REVISION`] when the list
/// changes.
const PUBLISHED_EDITIONS: &[&str] = &[
    "11000221109",        // Argentina
    "11000234105",        // Austria
    "32506021000036107",  // Australia
    "11000172109",        // Belgium
    "20621000087109",     // Canada (English)
    "20611000087101",     // Canada (French)
    "2011000195101",      // Switzerland
    "21000325107",        // Chile
    "11000279109",        // Czech Republic
    "11000274103",        // Germany
    "554471000005108",    // Denmark
    "11000181102",        // Estonia
    "449081005",          // Spanish Edition (SNOMED International)
    "450829007",          // Spanish extension package (SNOMED International)
    "900000001000122104", // Spain, national
    "11000229106",        // Finland
    "11000315107",        // France
    "11000220105",        // Ireland
    "1121000189102",      // India
    "11000267109",        // Korea
    "11000318109",        // Jamaica
    "11000146104",        // Netherlands
    "51000202101",        // Norway
    "21000210109",        // New Zealand
    "45991000052106",     // Sweden
    "83821000000107",     // United Kingdom
    "999000021000000109", // United Kingdom, clinical
    "731000124108",       // United States
    "5631000179106",      // Uruguay
    "332351000009108",    // Veterinary
];

/// Revision of the rules that detect the edition of an archive, this list
/// included. The server's bootstrap ledger records it: raising it makes the
/// next startup check whether unchanged archives are stored under the edition
/// the new rules detect. Raise it with every change that can give an archive
/// another edition.
pub const DETECTION_REVISION: u32 = 2;

/// A SNOMED CT edition, and optionally one release of it, parsed from a
/// version URI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditionVersion<'a> {
    /// SCTID of the edition's module.
    pub module: &'a str,
    /// Release date (`YYYYMMDD`); `None` for an edition URI without a release.
    pub date: Option<&'a str>,
}

/// `true` when `s` is syntactically an SCTID: 6 to 18 digits, no leading zero.
pub fn is_sctid(s: &str) -> bool {
    (6..=18).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()) && !s.starts_with('0')
}

/// `true` when `s` is an RF2 release date: exactly 8 digits.
pub fn is_release_date(s: &str) -> bool {
    s.len() == 8 && s.bytes().all(|b| b.is_ascii_digit())
}

/// `true` when the SCTID belongs to an extension namespace.
///
/// The second-to-last two digits of an SCTID are its partition identifier.
/// Partitions `00`-`02` are the short (International) format; `10`-`12`
/// carry a 7-digit namespace, which every national or local extension has.
pub fn has_extension_namespace(sctid: &str) -> bool {
    is_sctid(sctid) && sctid.as_bytes()[sctid.len() - 3] == b'1'
}

/// The 7-digit namespace of an SCTID in the extension format.
fn namespace(sctid: &str) -> Option<&str> {
    // item identifier | namespace (7) | partition (2) | check digit (1)
    let start = sctid.len().checked_sub(10)?;
    has_extension_namespace(sctid).then(|| &sctid[start..start + 7])
}

/// `true` when the module identifies a published edition other than the
/// International Edition.
pub(crate) fn is_published_edition(module: &str) -> bool {
    PUBLISHED_EDITIONS.contains(&module)
}

/// `true` when the module belongs to an extension, not to the International
/// Edition. The Spanish modules have short-format ids, so the namespace alone
/// does not tell.
pub(crate) fn is_extension_module(module: &str) -> bool {
    has_extension_namespace(module) || is_published_edition(module)
}

/// The edition that an extension forms together with its base release: the
/// one of the extension's module. The Spanish package differs: its content is
/// in module 450829007, a child of the module 449081005 under which SNOMED
/// International documents the Spanish Edition.
pub(crate) fn edition_with_base(extension: &str) -> &str {
    match extension {
        "450829007" => "449081005",
        module => module,
    }
}

/// The content of a Module Dependency reference set: each module of a
/// release, and the modules it depends on directly.
pub(crate) type ModuleDependencies = BTreeMap<String, BTreeSet<String>>;

/// The modules `module` depends on, directly or through others.
fn dependencies_of<'d>(deps: &'d ModuleDependencies, module: &str) -> BTreeSet<&'d str> {
    let direct = |m: &str| deps.get(m).into_iter().flatten().map(String::as_str);
    let mut reached = BTreeSet::new();
    let mut pending: Vec<&str> = direct(module).collect();
    while let Some(next) = pending.pop() {
        if reached.insert(next) {
            pending.extend(direct(next));
        }
    }
    reached
}

/// The members of `modules` that no other member depends on. Members that
/// depend on each other are all kept.
fn most_dependent<'d>(
    deps: &'d ModuleDependencies,
    modules: &BTreeSet<&'d str>,
) -> BTreeSet<&'d str> {
    let reach: BTreeMap<&str, BTreeSet<&str>> = modules
        .iter()
        .map(|module| (*module, dependencies_of(deps, module)))
        .collect();
    modules
        .iter()
        .copied()
        .filter(|module| {
            !reach.iter().any(|(other, reached)| {
                other != module && reached.contains(module) && !reach[module].contains(other)
            })
        })
        .collect()
}

/// The modules that can identify the edition of a release, from its module
/// dependencies. Empty for a release without extension modules, which is the
/// International Edition; more than one when the dependencies do not decide.
///
/// An edition is identified by its most dependent module. Some releases carry
/// a module on top of that one, such as the ICD-10-CM map module of the US
/// Edition or the patient-friendly terms module of the Dutch Edition. It
/// shares the namespace of the edition, so a published edition's module is
/// preferred over a module of the same namespace that depends on it. A local
/// extension of a national edition has a namespace of its own and stays the
/// identifier.
pub(crate) fn candidate_editions(deps: &ModuleDependencies) -> Vec<&str> {
    let modules: BTreeSet<&str> = deps
        .keys()
        .map(String::as_str)
        .filter(|module| is_extension_module(module))
        .collect();

    let mut candidates = BTreeSet::new();
    for module in most_dependent(deps, &modules) {
        let reached = dependencies_of(deps, module);
        let companions: BTreeSet<&str> = modules
            .iter()
            .copied()
            .filter(|other| {
                reached.contains(other)
                    && is_published_edition(other)
                    && namespace(other) == namespace(module)
            })
            .collect();
        if is_published_edition(module) || companions.is_empty() {
            candidates.insert(module);
        } else {
            candidates.extend(most_dependent(deps, &companions));
        }
    }

    let mut candidates = most_dependent(deps, &candidates);
    if candidates.iter().any(|module| is_published_edition(module)) {
        candidates.retain(|module| is_published_edition(module));
    }
    candidates.into_iter().collect()
}

/// Editions given by the operator for archives of a directory, by file name.
///
/// Written `file=module`, separated by commas:
/// `uk.zip=83821000000107,es.zip=449081005`. An archive that is not listed
/// keeps the edition detected from its content.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArchiveEditions(BTreeMap<String, String>);

impl ArchiveEditions {
    /// Parse a `file=module` list. An empty string is an empty list.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let mut editions = BTreeMap::new();
        for entry in spec.split(',').map(str::trim).filter(|e| !e.is_empty()) {
            let (file, module) = entry
                .rsplit_once('=')
                .map(|(file, module)| (file.trim(), module.trim()))
                .filter(|(file, module)| !file.is_empty() && is_sctid(module))
                .ok_or_else(|| {
                    format!(
                        "expected <file name>=<SNOMED CT module id>, separated by commas, \
                         got '{entry}'"
                    )
                })?;
            if let Some(earlier) = editions.insert(file.to_owned(), module.to_owned())
                && earlier != module
            {
                return Err(format!(
                    "two SNOMED CT editions given for '{file}': {earlier} and {module}"
                ));
            }
        }
        Ok(Self(editions))
    }

    /// The edition given for the archive `file`, if any.
    pub fn get(&self, file: &str) -> Option<&str> {
        self.0.get(file).map(String::as_str)
    }

    /// The listed files that `dir` does not hold.
    pub fn missing_from(&self, dir: &std::path::Path) -> Vec<&str> {
        self.0
            .keys()
            .map(String::as_str)
            .filter(|file| !dir.join(file).is_file())
            .collect()
    }
}

/// Parse a SNOMED CT edition or edition-version URI.
///
/// Accepts `http://snomed.info/sct/{module}` and
/// `http://snomed.info/sct/{module}/version/{YYYYMMDD}`; anything else
/// (a bare date, `current`, another code system's version) is `None`.
pub fn parse(version: &str) -> Option<EditionVersion<'_>> {
    let rest = version.strip_prefix(URI_PREFIX)?;
    let (module, date) = match rest.split_once(VERSION_SEGMENT) {
        Some((module, date)) => (module, Some(date)),
        None => (rest, None),
    };
    if !is_sctid(module) || date.is_some_and(|d| !is_release_date(d)) {
        return None;
    }
    Some(EditionVersion { module, date })
}

/// The version URI of one release of an edition.
pub fn version_uri(module: &str, date: &str) -> String {
    format!("{URI_PREFIX}{module}{VERSION_SEGMENT}{date}")
}

/// The URI of an edition, without a release.
pub fn edition_uri(module: &str) -> String {
    format!("{URI_PREFIX}{module}")
}

/// Set the edition that answers SNOMED CT requests without a version.
///
/// Call it once at startup, before the first terminology request: the
/// precedence ordering that uses it is built on first use and kept for the
/// life of the process. Setting the same value again is a no-op; setting a
/// different one after the first call is an error, as is an invalid SCTID.
pub fn set_default_edition(module: &str) -> Result<(), String> {
    let module = module.trim();
    if !is_sctid(module) {
        return Err(format!(
            "HTS_SNOMED_DEFAULT_EDITION must be a SNOMED CT module id (6-18 digits), got '{module}'"
        ));
    }
    match DEFAULT_EDITION.set(module.to_owned()) {
        Ok(()) => Ok(()),
        Err(_) if default_edition() == module => Ok(()),
        Err(_) => Err(format!(
            "the default SNOMED CT edition is already set to {}",
            default_edition()
        )),
    }
}

/// The edition that answers SNOMED CT requests without a version.
pub fn default_edition() -> &'static str {
    DEFAULT_EDITION
        .get()
        .map(String::as_str)
        .unwrap_or(INTERNATIONAL_EDITION)
}

/// Choose the stored version a SNOMED CT edition request refers to.
///
/// `candidates` are the stored rows of one canonical URL and `version_of`
/// reads a row's `version`. Returns `None` when `requested` is not a SNOMED
/// CT edition request against these rows, so the caller applies its usual
/// version rules; `Some(None)` when it is one and nothing matches; and
/// `Some(Some(row))` for the row it names:
///
/// - a version URI matches that exact row;
/// - an edition URI matches the newest release of that edition;
/// - a bare `YYYYMMDD` applies only when some row is a versioned edition URI.
///   A row stored with exactly that string still wins (data imported before
///   edition URIs). Otherwise the release with that date is chosen, the
///   default edition's first; when several other editions share the date the
///   first in `candidates` order is taken and a warning is logged.
pub(crate) fn select<'c, T>(
    candidates: &'c [T],
    version_of: impl Fn(&'c T) -> Option<&'c str>,
    requested: &str,
) -> Option<Option<&'c T>> {
    let edition_of = |row: &'c T| version_of(row).and_then(parse);

    if let Some(wanted) = parse(requested) {
        return Some(match wanted.date {
            Some(_) => candidates
                .iter()
                .find(|row| version_of(row) == Some(requested)),
            None => candidates
                .iter()
                .filter_map(|row| {
                    let edition = edition_of(row)?;
                    if edition.module != wanted.module {
                        return None;
                    }
                    Some((edition.date?, row))
                })
                .max_by(|a, b| a.0.cmp(b.0))
                .map(|(_, row)| row),
        });
    }

    if !is_release_date(requested)
        || !candidates
            .iter()
            .any(|row| edition_of(row).is_some_and(|e| e.date.is_some()))
    {
        return None;
    }
    if let Some(row) = candidates
        .iter()
        .find(|row| version_of(row) == Some(requested))
    {
        return Some(Some(row));
    }
    let dated: Vec<(&str, &T)> = candidates
        .iter()
        .filter_map(|row| {
            let edition = edition_of(row)?;
            (edition.date == Some(requested)).then_some((edition.module, row))
        })
        .collect();
    let default = default_edition();
    if let Some((_, row)) = dated.iter().find(|(module, _)| *module == default) {
        return Some(Some(*row));
    }
    if dated.len() > 1 {
        tracing::warn!(
            version = requested,
            editions = ?dated.iter().map(|(module, _)| *module).collect::<Vec<_>>(),
            chosen = dated[0].0,
            "SNOMED CT release date matches several editions and none is the default; \
             request the edition version URI to choose one"
        );
    }
    Some(dated.first().map(|(_, row)| *row))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INT: &str = "http://snomed.info/sct/900000000000207008/version/20250101";
    const INT_OLD: &str = "http://snomed.info/sct/900000000000207008/version/20240101";
    const DE: &str = "http://snomed.info/sct/11000274103/version/20250101";
    const DE_NEW: &str = "http://snomed.info/sct/11000274103/version/20251115";

    fn pick<'a>(rows: &'a [Option<&'a str>], requested: &str) -> Option<Option<&'a str>> {
        select(rows, |r| *r, requested).map(|row| row.and_then(|r| *r))
    }

    #[test]
    fn parses_edition_and_version_uris() {
        assert_eq!(
            parse(DE),
            Some(EditionVersion {
                module: "11000274103",
                date: Some("20250101")
            })
        );
        assert_eq!(
            parse("http://snomed.info/sct/11000274103"),
            Some(EditionVersion {
                module: "11000274103",
                date: None
            })
        );
        for not_edition in [
            "20250101",
            "current",
            "http://snomed.info/sct",
            "http://snomed.info/sct/",
            "http://snomed.info/sct/abc/version/20250101",
            "http://snomed.info/sct/11000274103/version/2025",
            "http://snomed.info/sct/11000274103/version/",
            "http://snomed.info/sct/011000274103",
        ] {
            assert_eq!(parse(not_edition), None, "{not_edition}");
        }
        assert_eq!(version_uri("11000274103", "20251115"), DE_NEW);
        assert_eq!(
            edition_uri("11000274103"),
            "http://snomed.info/sct/11000274103"
        );
    }

    #[test]
    fn extension_namespace_follows_the_partition_digit() {
        assert!(!has_extension_namespace(INTERNATIONAL_EDITION));
        assert!(!has_extension_namespace("449080006"));
        assert!(has_extension_namespace("11000274103"));
        assert!(has_extension_namespace("731000124108"));
        assert!(has_extension_namespace("554471000005108"));
        assert!(!has_extension_namespace("12"));
    }

    #[test]
    fn version_uri_selects_exactly() {
        let rows = [Some(INT), Some(DE)];
        assert_eq!(pick(&rows, DE), Some(Some(DE)));
        assert_eq!(pick(&rows, DE_NEW), Some(None));
    }

    #[test]
    fn edition_uri_selects_its_newest_release() {
        let rows = [Some(DE), Some(INT_OLD), Some(DE_NEW), Some(INT)];
        assert_eq!(
            pick(&rows, "http://snomed.info/sct/11000274103"),
            Some(Some(DE_NEW))
        );
        assert_eq!(
            pick(&rows, "http://snomed.info/sct/900000000000207008"),
            Some(Some(INT))
        );
        assert_eq!(
            pick(&rows, "http://snomed.info/sct/731000124108"),
            Some(None)
        );
    }

    #[test]
    fn bare_date_prefers_the_default_edition() {
        // DE first in candidate order: the default (International) still wins.
        let rows = [Some(DE), Some(INT)];
        assert_eq!(pick(&rows, "20250101"), Some(Some(INT)));
        // Only one edition has the date.
        let rows = [Some(DE_NEW), Some(INT)];
        assert_eq!(pick(&rows, "20251115"), Some(Some(DE_NEW)));
        assert_eq!(pick(&rows, "20230101"), Some(None));
    }

    #[test]
    fn bare_date_keeps_a_legacy_row_stored_with_that_string() {
        let rows = [Some(INT), Some("20250101")];
        assert_eq!(pick(&rows, "20250101"), Some(Some("20250101")));
    }

    #[test]
    fn non_edition_requests_are_left_to_the_caller() {
        // Another code system's versions, or SNOMED rows without edition URIs.
        assert_eq!(pick(&[Some("20250101"), Some("1.0.0")], "20250101"), None);
        assert_eq!(pick(&[Some(INT)], "current"), None);
        assert_eq!(pick(&[Some(INT)], "1.0"), None);
        assert_eq!(pick(&[None], "20250101"), None);
    }

    const CORE: &str = INTERNATIONAL_EDITION;
    const MODEL: &str = "900000000000012004";

    fn candidates(deps: &[(&str, &[&str])]) -> Vec<String> {
        let deps: ModuleDependencies = deps
            .iter()
            .map(|(module, on)| {
                let on = on.iter().map(|m| (*m).to_owned()).collect();
                ((*module).to_owned(), on)
            })
            .collect();
        candidate_editions(&deps)
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn published_editions_are_distinct_extension_modules() {
        let distinct: BTreeSet<_> = PUBLISHED_EDITIONS.iter().collect();
        assert_eq!(distinct.len(), PUBLISHED_EDITIONS.len());
        for module in PUBLISHED_EDITIONS {
            assert!(is_sctid(module), "{module}");
            assert!(is_extension_module(module), "{module}");
        }
        assert!(!is_extension_module(INTERNATIONAL_EDITION));
        assert_eq!(namespace("731000124108"), Some("1000124"));
        assert_eq!(namespace("449081005"), None);
    }

    /// Ties the list of published editions to the detection revision (#4086):
    /// the bootstrap ledger checks imported archives again only when the
    /// revision changes.
    #[test]
    fn a_changed_edition_list_raises_the_detection_revision() {
        use sha2::{Digest, Sha256};

        // DETECTION_REVISION, and the SHA-256 of the sorted list it stands for.
        const PINNED: (u32, &str) = (
            2,
            "e9407e93f5ae300970bb30b66e67041086c05cfe2f9e945e834643bddf048c17",
        );

        let sorted: BTreeSet<&str> = PUBLISHED_EDITIONS.iter().copied().collect();
        let list = sorted.into_iter().collect::<Vec<_>>().join(",");
        let digest = format!("{:x}", Sha256::digest(list));
        assert_eq!(
            (DETECTION_REVISION, digest.as_str()),
            PINNED,
            "PUBLISHED_EDITIONS or DETECTION_REVISION changed. When the list changed, raise \
             DETECTION_REVISION too, then pin both new values here"
        );
    }

    #[test]
    fn international_modules_are_no_candidate() {
        // The ICD-10 map module (449080006) depends on the core module.
        assert!(candidates(&[]).is_empty());
        assert!(candidates(&[(CORE, &[MODEL]), ("449080006", &[CORE, MODEL])]).is_empty());
    }

    #[test]
    fn the_most_dependent_module_is_the_edition() {
        // UK: the composition module on top of the clinical modules.
        assert_eq!(
            candidates(&[
                (CORE, &[MODEL]),
                ("999000011000000103", &[CORE, MODEL]),
                ("999000021000000109", &["999000011000000103", CORE]),
                ("83821000000107", &["999000021000000109", CORE]),
            ]),
            ["83821000000107"]
        );
        // The UK clinical edition alone.
        assert_eq!(
            candidates(&[
                (CORE, &[MODEL]),
                ("999000011000000103", &[CORE, MODEL]),
                ("999000021000000109", &["999000011000000103", CORE]),
            ]),
            ["999000021000000109"]
        );
        // Australia, with the medicines module below the edition's.
        assert_eq!(
            candidates(&[
                (CORE, &[MODEL]),
                ("900062011000036103", &[CORE]),
                ("32506021000036107", &["900062011000036103", CORE]),
            ]),
            ["32506021000036107"]
        );
        // Spain: a module without a namespace.
        assert_eq!(
            candidates(&[(CORE, &[MODEL]), ("449081005", &[CORE, MODEL])]),
            ["449081005"]
        );
    }

    #[test]
    fn a_companion_module_is_not_the_edition() {
        const US: &str = "731000124108";
        const US_MAP: &str = "5991000124107";
        // On top of the edition's module, beside it, and below it.
        for deps in [
            [(US, &[CORE][..]), (US_MAP, &[US, CORE][..])],
            [(US, &[CORE][..]), (US_MAP, &[CORE][..])],
            [(US, &[US_MAP, CORE][..]), (US_MAP, &[CORE][..])],
        ] {
            assert_eq!(candidates(&deps), [US], "{deps:?}");
        }
    }

    #[test]
    fn a_local_extension_of_a_national_edition_is_the_edition() {
        const US: &str = "731000124108";
        const US_MAP: &str = "5991000124107";
        const LOCAL: &str = "11000999102";
        assert_eq!(
            candidates(&[
                (CORE, &[MODEL]),
                (US, &[CORE]),
                (US_MAP, &[US]),
                (LOCAL, &[US]),
            ]),
            [LOCAL]
        );
    }

    #[test]
    fn undecided_dependencies_give_every_candidate() {
        // Independent modules, and modules that depend on each other.
        for deps in [
            [("11000999102", &[CORE][..]), ("21000999107", &[CORE][..])],
            [
                ("11000999102", &["21000999107"][..]),
                ("21000999107", &["11000999102"][..]),
            ],
        ] {
            assert_eq!(candidates(&deps), ["11000999102", "21000999107"]);
        }
    }

    #[test]
    fn archive_editions_are_parsed_by_file_name() {
        let editions =
            ArchiveEditions::parse(" uk.zip=83821000000107, a=b.zip = 449081005 ,").unwrap();
        assert_eq!(editions.get("uk.zip"), Some("83821000000107"));
        assert_eq!(editions.get("a=b.zip"), Some("449081005"));
        assert_eq!(editions.get("other.zip"), None);
        assert_eq!(
            ArchiveEditions::parse("").unwrap(),
            ArchiveEditions::default()
        );
        for invalid in [
            "83821000000107",
            "uk.zip=",
            "=83821000000107",
            "uk.zip=british",
            "uk.zip=83821000000107,uk.zip=449081005",
        ] {
            assert!(ArchiveEditions::parse(invalid).is_err(), "{invalid}");
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("uk.zip"), b"").unwrap();
        assert_eq!(editions.missing_from(dir.path()), ["a=b.zip"]);
    }

    #[test]
    fn default_edition_is_validated() {
        assert!(set_default_edition("not-a-module").is_err());
        assert!(set_default_edition("").is_err());
    }
}
