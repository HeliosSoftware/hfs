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

use std::sync::OnceLock;

/// Canonical URL of SNOMED CT.
pub const SNOMED_URL: &str = "http://snomed.info/sct";

/// Module SCTID of the SNOMED CT International Edition (core module).
pub const INTERNATIONAL_EDITION: &str = "900000000000207008";

const URI_PREFIX: &str = "http://snomed.info/sct/";
const VERSION_SEGMENT: &str = "/version/";

static DEFAULT_EDITION: OnceLock<String> = OnceLock::new();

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

    #[test]
    fn default_edition_is_validated() {
        assert!(set_default_edition("not-a-module").is_err());
        assert!(set_default_edition("").is_err());
    }
}
