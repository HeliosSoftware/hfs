//! Storage backend implementations for the Helios Terminology Server.
//!
//! Each sub-module provides a concrete implementation of [`TerminologyBackend`]
//! gated by the corresponding feature flag.
//!
//! | Module     | Feature    | Type                          |
//! |------------|------------|-------------------------------|
//! | `sqlite`   | `sqlite`   | `SqliteTerminologyBackend`    |
//! | `postgres` | `postgres` | `PostgresTerminologyBackend`  |
//!
//! [`TerminologyBackend`]: crate::traits::TerminologyBackend

use std::borrow::Cow;
use std::sync::LazyLock;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) mod closure;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) mod code_case;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod closure_table;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) mod compose_budget;

pub(crate) mod concept_closure;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod duplicates;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) mod expansion_budget;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) mod expansion_restriction;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod hierarchy;

pub(crate) mod known_properties;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub mod supplied;

/// What `$expand` of an inline value set says when nothing it refers to is
/// known (SQLite).
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) const NOTHING_RESOLVED: &str =
    "None of the systems in the inline ValueSet compose could be resolved";

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) mod supplement_filters;

/// Take the "valid but is not active" rule violation out of a
/// `ValueSet/$validate-code` answer.
///
/// That issue says the value set would hold the code if the code were
/// active. A code that is inactive in its code system and that the value set
/// does not select at all is just not in the value set: the answer keeps the
/// `not-in-vs` error and the warning that the concept is inactive.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn forget_not_active_rule(response: &mut crate::types::ValidateCodeResponse) {
    let before = response.issues.len();
    response
        .issues
        .retain(|issue| issue.message_id.as_deref() != Some("STATUS_CODE_WARNING_CODE"));
    if response.issues.len() == before {
        return;
    }
    let mut texts: Vec<&str> = response.issues.iter().map(|i| i.text.as_str()).collect();
    texts.sort_unstable();
    response.message = Some(texts.join("; "));
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) mod compose_parameters;
pub(crate) mod regex_filter;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) mod validate_answer;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) mod request_scope;

pub(crate) mod request_rows;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) mod reserved_code_spaces;

pub(crate) mod resource_identity;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) mod response_cache;

#[cfg(feature = "sqlite")]
pub mod sqlite;

#[cfg(feature = "sqlite")]
pub use sqlite::SqliteTerminologyBackend;

#[cfg(feature = "postgres")]
pub mod postgres;

#[cfg(feature = "postgres")]
pub use postgres::PostgresTerminologyBackend;

/// Stored CodeSystem, ValueSet and ConceptMap rows that no import has ranked.
///
/// A row keeps `authority_rank = NULL` when it was written before the column
/// existed and nothing has imported it since. The import check reads NULL as
/// [`AUTHORITY_UNKNOWN`](crate::import::bundle_parser::AUTHORITY_UNKNOWN), so
/// an unattributed import of the same canonical URL can replace such a row
/// even when the package that supplied it owns that URL. Importing the owning
/// package again ranks the row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnrankedContent {
    /// Unranked `code_systems` rows.
    pub code_systems: i64,
    /// Unranked `value_sets` rows.
    pub value_sets: i64,
    /// Unranked `concept_maps` rows.
    pub concept_maps: i64,
    /// Up to [`UnrankedContent::SAMPLE_LIMIT`] distinct canonical URLs of
    /// unranked rows, in ascending order.
    pub sample_urls: Vec<String>,
}

impl UnrankedContent {
    /// Most canonical URLs reported in [`UnrankedContent::sample_urls`].
    pub const SAMPLE_LIMIT: usize = 20;

    /// Number of unranked rows across the three resource tables.
    pub fn total(&self) -> i64 {
        self.code_systems + self.value_sets + self.concept_maps
    }

    /// Whether every stored row has a rank.
    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }

    /// Log a warning that names the unranked content and how to rank it.
    /// Returns whether a warning was logged; nothing is logged when every row
    /// is ranked.
    pub fn warn_if_any(&self) -> bool {
        if self.is_empty() {
            return false;
        }
        tracing::warn!(
            code_systems = self.code_systems,
            value_sets = self.value_sets,
            concept_maps = self.concept_maps,
            sample_urls = ?self.sample_urls,
            "Terminology content stored before import ownership was recorded has no \
             authority rank, so an unattributed import of the same canonical URL can \
             replace it. Import the package or bundle that supplied it again \
             (`hts import <file>`) to rank it"
        );
        true
    }
}

/// Counts the unranked rows of each resource table, in the column order
/// `code_systems`, `value_sets`, `concept_maps`. Valid on both backends.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) const UNRANKED_COUNTS_SQL: &str = "SELECT \
     (SELECT COUNT(*) FROM code_systems WHERE authority_rank IS NULL), \
     (SELECT COUNT(*) FROM value_sets WHERE authority_rank IS NULL), \
     (SELECT COUNT(*) FROM concept_maps WHERE authority_rank IS NULL)";

/// Selects the distinct canonical URLs of unranked rows in ascending order,
/// at most [`UnrankedContent::SAMPLE_LIMIT`]. Valid on both backends.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) const UNRANKED_SAMPLE_SQL: &str = "SELECT url FROM ( \
     SELECT url FROM code_systems WHERE authority_rank IS NULL \
     UNION SELECT url FROM value_sets WHERE authority_rank IS NULL \
     UNION SELECT url FROM concept_maps WHERE authority_rank IS NULL \
     ) AS unranked ORDER BY url LIMIT 20";

/// Largest key, in bytes, a backend response cache stores.
///
/// The keys are built from request parameters whose length the caller
/// chooses, and the caches bound their entries by count only. With this cap a
/// cache of `n` entries holds at most `n` times this many key bytes. Real
/// keys (canonical URLs, codes, versions, a property list) are far shorter.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) const BACKEND_CACHE_MAX_KEY_BYTES: usize = 4 * 1024;

/// The heap bytes a cache key holds, for [`cache_key_fits`].
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) trait CacheKeyBytes {
    fn key_bytes(&self) -> usize;
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
impl CacheKeyBytes for String {
    fn key_bytes(&self) -> usize {
        self.len()
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
impl CacheKeyBytes for &str {
    fn key_bytes(&self) -> usize {
        self.len()
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
impl<T: CacheKeyBytes> CacheKeyBytes for Option<T> {
    fn key_bytes(&self) -> usize {
        self.as_ref().map_or(0, CacheKeyBytes::key_bytes)
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
impl<A: CacheKeyBytes, B: CacheKeyBytes> CacheKeyBytes for (A, B) {
    fn key_bytes(&self) -> usize {
        self.0.key_bytes() + self.1.key_bytes()
    }
}

#[cfg(test)]
impl CacheKeyBytes for i32 {
    fn key_bytes(&self) -> usize {
        std::mem::size_of::<i32>()
    }
}

/// Whether a backend response cache may store `key`: it is no larger than
/// [`BACKEND_CACHE_MAX_KEY_BYTES`].
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn cache_key_fits<K: CacheKeyBytes>(key: &K) -> bool {
    key.key_bytes() <= BACKEND_CACHE_MAX_KEY_BYTES
}

/// Whether `codes` lists one code of a code system more than once, which it
/// only does when the entries differ in code system version.
///
/// `compose_has_multi_version_pins` sees the versions a compose names itself;
/// the versions can also come from the value sets it imports, and then only
/// the result shows them. The caches keyed on `(system, code)` cannot hold
/// such a result, so it is not written to them.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn holds_a_code_in_two_versions(codes: &[crate::types::ExpansionContains]) -> bool {
    let mut seen: std::collections::HashSet<(&str, &str)> =
        std::collections::HashSet::with_capacity(codes.len());
    codes
        .iter()
        .any(|c| !seen.insert((c.system.as_str(), c.code.as_str())))
}

/// Hex SHA-256 of `data`, for a cache key that stands for a request body or a
/// set of parameters. The key is all that identifies the cached answer, so
/// the hash must not let a caller craft a second input with the same key.
pub(crate) fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Truncate a URL to at most 80 characters for `hts::probe` log labels,
/// appending an ellipsis when it was shortened. Operates on `char` boundaries,
/// so a URL with a multibyte character straddling byte 80 is truncated safely
/// rather than panicking as a raw `&u[..80]` byte slice would.
pub(crate) fn truncate_url_for_probe(u: &str) -> String {
    let mut chars = u.chars();
    let head: String = chars.by_ref().take(80).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// Precedence among `code_systems` rows sharing one canonical URL.
///
/// This is the single definition of "which row wins when the caller did not pin
/// a version". Both backends embed it verbatim, so SQLite and Postgres cannot
/// drift apart. It assumes the candidate table is named/aliased `code_systems`.
///
/// Tiers, in order:
///
/// 1. **`content`** — a usable definition beats a `fragment`/`example`, which
///    beats a `not-present` stub. Load-bearing: VSAC and the FHIR core packages
///    ship empty `not-present` stubs for SNOMED/LOINC whose `version` string
///    (`"current"`) text-sorts *above* a real edition (`"20260501"`), so this
///    tier is the only thing keeping `version=current` resolving to the real
///    import. See `docs/ig-publisher-compatibility.md`.
/// 2. **has concepts** — a populated row beats an empty one, for the same reason.
/// 3. **`authority_rank`** — the original beats a re-published copy. This is the
///    tier that fixes the `terminology.hl7.org` collisions: `hl7.fhir.r4.core`
///    re-ships 746 THO CodeSystems stamped with the *FHIR release* version
///    (`4.0.1`), which outsorts the code system's own version (`1.0.0`) under any
///    ordering — lexicographic or semver — even though the copy is truncated.
///    Provenance is the only thing that separates those rows; nothing intrinsic
///    to them does. `NULL` (a row imported before the column existed) coalesces
///    to 0, so an un-re-imported database keeps its previous behaviour.
/// 4. **SNOMED CT edition** — a release of the default edition
///    ([`crate::snomed_edition::default_edition`], `HTS_SNOMED_DEFAULT_EDITION`)
///    beats a release of another edition. Without this tier the version tier
///    would compare edition URIs (`http://snomed.info/sct/{module}/version/{date}`)
///    by module id first, so an unpinned request would land on whichever
///    edition has the largest module id. Every other row is in the first group.
/// 5. **`version`** — highest version string wins, as before. Within one
///    SNOMED CT edition the URIs share their prefix, so this is the newest
///    release date.
/// 6. **`id`** — a stable, deterministic final tiebreak.
///
/// Tier 3 sits *below* 1 and 2 deliberately: if a package that owns a canonical
/// ships only an empty stub of it while some other package ships a populated
/// copy, the populated row should still win — being authoritative is worthless
/// if the row has no concepts to validate against.
///
/// `alias` is how the `code_systems` table is named in the enclosing query
/// (`"code_systems"` when unaliased, or e.g. `"s"` / `"cs"`).
///
/// Every query that has to choose one row for a canonical URL must order by
/// this. When they disagree, the server becomes internally incoherent — e.g.
/// `$validate-code` resolving against the authoritative row while `$lookup`
/// reads `resource_json` from the truncated copy. That incoherence is what
/// let this bug class persist.
pub(crate) fn cs_precedence_order_by(alias: &str) -> Cow<'static, str> {
    // This clause is spliced into a `format!`-built SQL string at ~40 hot-path
    // resolver call sites, once (or more) per request. Only three aliases are
    // ever passed (`"code_systems"`, `"s"`, `"value_sets"` is vs-only), so cache
    // their rendered form and rebuild only for an unexpected alias. The cached
    // value is produced by the same `build_cs_precedence_order_by` as the
    // fallback, so the SQL text is identical whichever branch is taken.
    match alias {
        "code_systems" => Cow::Borrowed(CS_ORDER_BY_CODE_SYSTEMS.as_str()),
        "s" => Cow::Borrowed(CS_ORDER_BY_S.as_str()),
        other => Cow::Owned(build_cs_precedence_order_by(other)),
    }
}

fn build_cs_precedence_order_by(alias: &str) -> String {
    cs_precedence_order_by_where(
        alias,
        &format!("EXISTS (SELECT 1 FROM concepts hc WHERE hc.system_id = {alias}.id)"),
    )
}

/// [`cs_precedence_order_by`] with `has_concepts` as the SQL condition for
/// tier 2, for a statement that can answer it in a better way for the rows it
/// orders. It must hold for the same rows, or be the same for all rows of a
/// URL that has only one.
pub(crate) fn cs_precedence_order_by_where(alias: &str, has_concepts: &str) -> String {
    use crate::snomed_edition::{SNOMED_URL, default_edition, edition_uri};
    // `default_edition()` is a validated SCTID (digits only), so splicing it
    // into the SQL text is safe.
    let other_edition = format!(
        "(CASE WHEN {alias}.url = '{SNOMED_URL}' \
              AND {alias}.version LIKE '{SNOMED_URL}/%' \
              AND {alias}.version NOT LIKE '{default}/%' \
              THEN 1 ELSE 0 END)",
        default = edition_uri(default_edition()),
    );
    format!(
        "(CASE COALESCE({alias}.content, 'complete') \
              WHEN 'complete'    THEN 0 \
              WHEN 'supplement'  THEN 0 \
              WHEN 'fragment'    THEN 1 \
              WHEN 'example'     THEN 1 \
              WHEN 'not-present' THEN 2 \
              ELSE 1 END), \
         (CASE WHEN {has_concepts} THEN 0 ELSE 1 END), \
         COALESCE({alias}.authority_rank, 0), \
         {other_edition}, \
         COALESCE({alias}.version, '') DESC, \
         {alias}.id",
    )
}

static CS_ORDER_BY_CODE_SYSTEMS: LazyLock<String> =
    LazyLock::new(|| build_cs_precedence_order_by("code_systems"));
static CS_ORDER_BY_S: LazyLock<String> = LazyLock::new(|| build_cs_precedence_order_by("s"));

/// Precedence among `value_sets` rows sharing one canonical URL.
///
/// The ValueSet analogue of [`cs_precedence_order_by`]. `value_sets` has no
/// `content` column and no concept rows, so only the provenance and version
/// tiers apply: original beats re-published copy, then highest version, then a
/// stable `id`.
///
/// This matters for the same reason: `hl7.fhir.r4.core` re-ships 603 THO
/// ValueSets under canonical URLs it does not own.
pub(crate) fn vs_precedence_order_by(alias: &str) -> Cow<'static, str> {
    // Only `"value_sets"` is ever passed; cache it and rebuild for any other.
    // Same builder feeds cache and fallback, so the SQL text is identical.
    match alias {
        "value_sets" => Cow::Borrowed(VS_ORDER_BY_VALUE_SETS.as_str()),
        other => Cow::Owned(build_vs_precedence_order_by(other)),
    }
}

fn build_vs_precedence_order_by(alias: &str) -> String {
    format!(
        "COALESCE({alias}.authority_rank, 0), \
         COALESCE({alias}.version, '') DESC, \
         {alias}.id",
    )
}

static VS_ORDER_BY_VALUE_SETS: LazyLock<String> =
    LazyLock::new(|| build_vs_precedence_order_by("value_sets"));

/// Keep only the `$translate` rows that come from the ConceptMaps of the
/// strongest authority rank among them (#3225).
///
/// Applied when the request names no `url`: when an owner-ranked map matches,
/// the rows of weaker maps are dropped, so an unattributed import cannot add
/// targets beside the owner's mapping. When every matching map has the same
/// rank, all rows are kept. A map stored before `concept_maps.authority_rank`
/// existed (NULL) reads as
/// [`AUTHORITY_UNKNOWN`](crate::import::bundle_parser::AUTHORITY_UNKNOWN), as
/// in [`claims_id`](crate::import::bundle_parser::claims_id).
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn retain_strongest_rank<T>(rows: &mut Vec<T>, rank_of: impl Fn(&T) -> Option<i32>) {
    use crate::import::bundle_parser::AUTHORITY_UNKNOWN;

    let rank = |row: &T| rank_of(row).unwrap_or(AUTHORITY_UNKNOWN);
    if let Some(best) = rows.iter().map(rank).min() {
        rows.retain(|row| rank(row) == best);
    }
}

/// Most matches one `$translate` answer may hold.
pub(crate) const MAX_TRANSLATE_MATCHES: usize = 1000;

/// Most bytes of content (texts, `dependsOn` and `product`) the matches of
/// one `$translate` request may hold. Each match has its own copy of what its
/// element says, so a large attribute is multiplied by the matches.
pub(crate) const MAX_TRANSLATE_CONTENT_BYTES: usize = 8 * 1024 * 1024;

/// Most ConceptMap groups `$translate` reads to find the maps that apply. The
/// query asks for one more, as for [`MAX_TRANSLATE_ROWS`].
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) const MAX_TRANSLATE_GROUPS: usize = 10_000;

/// Most ConceptMap elements `$translate` reads for one code. The query asks
/// for one more, so that a full answer can be told from a cut one.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) const MAX_TRANSLATE_ROWS: usize = closure::MAX_CLOSURE_TARGETS;

/// Refuses a `$translate` that found more than `limit` `what`. It is refused
/// rather than cut: an answer missing some targets would read as a complete
/// mapping.
///
/// # Errors
///
/// [`HtsError::TooCostly`](crate::error::HtsError::TooCostly).
pub(crate) fn ensure_translate_within(
    count: usize,
    limit: usize,
    what: &str,
) -> Result<(), crate::error::HtsError> {
    if count > limit {
        return Err(crate::error::HtsError::TooCostly(format!(
            "$translate found more than {limit} {what}, the most one request may ask for. \
             Name the ConceptMap (url), the source and target systems and a single coding to \
             narrow the request; one that already does asks for more than this server returns \
             at once, and the ConceptMap itself has to be read instead"
        )));
    }
    Ok(())
}

/// Most `child` properties one `$lookup` answer lists.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) const MAX_LOOKUP_CHILDREN: usize = 10_000;

/// The properties a `$lookup` request asked for. None named, or `*`, means
/// every property the concept has.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) struct RequestedProperties<'a> {
    named: &'a [String],
    all: bool,
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
impl<'a> RequestedProperties<'a> {
    pub(crate) fn new(named: &'a [String]) -> Self {
        Self {
            named,
            all: named.is_empty() || named.iter().any(|p| p == "*"),
        }
    }

    fn names(&self, property: &str) -> bool {
        self.named.iter().any(|p| p == property)
    }

    pub(crate) fn wants(&self, property: &str) -> bool {
        self.all || self.names(property)
    }

    /// Holds `children`, read with a limit of [`MAX_LOOKUP_CHILDREN`] plus
    /// one, to that many. A request that names `child` is refused when there
    /// are more, because it asked for the list; one that only asked for every
    /// property gets the first ones, so that the root of a large flat code
    /// system can still be looked up.
    ///
    /// # Errors
    ///
    /// [`HtsError::TooCostly`](crate::error::HtsError::TooCostly).
    pub(crate) fn bound_children<T>(
        &self,
        children: &mut Vec<T>,
    ) -> Result<(), crate::error::HtsError> {
        if children.len() > MAX_LOOKUP_CHILDREN {
            if self.names("child") {
                return Err(crate::error::HtsError::TooCostly(format!(
                    "The concept has more than {MAX_LOOKUP_CHILDREN} children; use \
                     ValueSet/$expand with a child-of filter to page through them"
                )));
            }
            children.truncate(MAX_LOOKUP_CHILDREN);
        }
        Ok(())
    }
}

/// True when `ver` is the sentinel `current` (case-insensitive).
///
/// IG Publisher, VSAC stubs, and CQL-generated Library `dataRequirement` entries
/// validate SNOMED with `version=current`. HTS resolves that to the best loaded
/// edition (complete row with concepts), not a literal version string match.
/// See `docs/ig-publisher-compatibility.md` and `fetch_versions` ordering in
/// `sqlite/code_system.rs` / `postgres/code_system.rs`.
pub(super) fn code_system_version_is_current(ver: &str) -> bool {
    ver.eq_ignore_ascii_case("current")
}

#[cfg(test)]
mod probe_label_tests {
    use super::*;

    #[test]
    fn truncate_url_for_probe_is_char_safe() {
        // Short and exactly-80-char inputs pass through unchanged.
        assert_eq!(truncate_url_for_probe("http://x/vs"), "http://x/vs");
        let exactly_80 = "a".repeat(80);
        assert_eq!(truncate_url_for_probe(&exactly_80), exactly_80);

        // Longer input is truncated to 80 chars with an ellipsis.
        let long = "a".repeat(81);
        assert_eq!(
            truncate_url_for_probe(&long),
            format!("{}…", "a".repeat(80))
        );

        // A multibyte character straddling byte 80: the old `&u[..80]` byte slice
        // panicked here; the char-based truncation keeps 80 chars safely.
        let multibyte = "€".repeat(100); // 3 bytes each → byte 80 falls mid-char
        assert_eq!(
            truncate_url_for_probe(&multibyte),
            format!("{}…", "€".repeat(80))
        );
    }
}

/// The version of `system_url` a value set takes its codes from, when it
/// takes them all from one version: the version a code of that system is
/// looked up in when the caller names none. `None` when the value set has
/// codes of several versions of the system, or none with a version.
pub(crate) fn single_version_in_value_set(
    codes: &[crate::types::ExpansionContains],
    system_url: &str,
) -> Option<String> {
    let mut versions = codes
        .iter()
        .filter(|c| c.system == system_url)
        .map(|c| c.version.as_deref());
    let first = versions.next()??;
    versions
        .all(|version| version == Some(first))
        .then(|| first.to_string())
}

/// The `Unknown_Code_in_Version` issue of a `$validate-code` answer: the code
/// system (at `version`, when it has one) does not have the code.
///
/// `system_location` is where the answer points for the system of the code
/// (`system`, `Coding.system`, `CodeableConcept.coding[0].system`); the issue
/// points at the code next to it.
pub(crate) fn unknown_code_issue(
    system_url: &str,
    code: &str,
    version: Option<&str>,
    system_location: &str,
) -> crate::types::ValidationIssue {
    let text = match version {
        Some(version) => {
            format!("Unknown code '{code}' in the CodeSystem '{system_url}' version '{version}'")
        }
        None => format!("Unknown code '{code}' in the CodeSystem '{system_url}'"),
    };
    let code_location = match system_location.strip_suffix("system") {
        Some(prefix) => format!("{prefix}code"),
        None => "code".to_string(),
    };
    crate::types::ValidationIssue {
        severity: "error".into(),
        fhir_code: "code-invalid".into(),
        tx_code: "invalid-code".into(),
        text,
        expression: Some(code_location),
        location: None,
        message_id: Some("Unknown_Code_in_Version".into()),
    }
}

#[cfg(test)]
mod precedence_tests {
    use super::*;

    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    #[test]
    fn retain_strongest_rank_keeps_the_strongest_rank_present() {
        let ranked = |rows: &[(&'static str, Option<i32>)]| {
            let mut rows = rows.to_vec();
            retain_strongest_rank(&mut rows, |(_, rank)| *rank);
            rows.into_iter().map(|(code, _)| code).collect::<Vec<_>>()
        };
        assert_eq!(
            ranked(&[("x", Some(0)), ("evil", Some(1)), ("y", Some(0))]),
            ["x", "y"]
        );
        assert_eq!(ranked(&[("a", Some(1)), ("b", Some(1))]), ["a", "b"]);
        assert_eq!(ranked(&[("legacy", None), ("x", Some(0))]), ["x"]);
        assert_eq!(ranked(&[("legacy", None), ("b", Some(1))]), ["legacy", "b"]);
        assert!(ranked(&[]).is_empty());
    }

    #[test]
    fn translate_is_refused_only_past_the_limit() {
        let limit = MAX_TRANSLATE_MATCHES;
        assert!(ensure_translate_within(limit, limit, "matches").is_ok());
        assert!(matches!(
            ensure_translate_within(limit + 1, limit, "matches"),
            Err(crate::error::HtsError::TooCostly(_))
        ));
    }

    // Locks the exact ORDER BY text. The precedence order is the single arbiter
    // of which same-canonical-URL row wins (content > has-concepts > authority >
    // version > id); a silent change to this string would re-open the
    // resolution-incoherence bug class #200 closed. These literals are the
    // clause as it shipped, so both the cached fast path and the owned fallback
    // are asserted byte-for-byte.
    const CS_EXPECTED_CODE_SYSTEMS: &str = "(CASE COALESCE(code_systems.content, 'complete') \
              WHEN 'complete'    THEN 0 \
              WHEN 'supplement'  THEN 0 \
              WHEN 'fragment'    THEN 1 \
              WHEN 'example'     THEN 1 \
              WHEN 'not-present' THEN 2 \
              ELSE 1 END), \
         (CASE WHEN EXISTS \
             (SELECT 1 FROM concepts hc WHERE hc.system_id = code_systems.id) \
             THEN 0 ELSE 1 END), \
         COALESCE(code_systems.authority_rank, 0), \
         (CASE WHEN code_systems.url = 'http://snomed.info/sct' \
              AND code_systems.version LIKE 'http://snomed.info/sct/%' \
              AND code_systems.version NOT LIKE 'http://snomed.info/sct/900000000000207008/%' \
              THEN 1 ELSE 0 END), \
         COALESCE(code_systems.version, '') DESC, \
         code_systems.id";

    #[test]
    fn cs_precedence_cached_and_fallback_match_shipped_sql() {
        // Cached fast paths (the only aliases used in the codebase).
        assert_eq!(
            &*cs_precedence_order_by("code_systems"),
            CS_EXPECTED_CODE_SYSTEMS
        );
        assert_eq!(
            &*cs_precedence_order_by("s"),
            CS_EXPECTED_CODE_SYSTEMS
                .replace("code_systems", "s")
                .as_str()
        );
        // Fallback (unexpected alias) renders through the same builder, so it is
        // byte-identical to the cached form with the alias substituted.
        assert_eq!(
            &*cs_precedence_order_by("cs"),
            CS_EXPECTED_CODE_SYSTEMS
                .replace("code_systems", "cs")
                .as_str()
        );
        // The cached value equals a fresh build — no drift between the two paths.
        assert_eq!(
            &*cs_precedence_order_by("code_systems"),
            build_cs_precedence_order_by("code_systems").as_str()
        );
    }

    #[test]
    fn vs_precedence_cached_and_fallback_match_shipped_sql() {
        const VS_EXPECTED: &str = "COALESCE(value_sets.authority_rank, 0), \
         COALESCE(value_sets.version, '') DESC, \
         value_sets.id";
        assert_eq!(&*vs_precedence_order_by("value_sets"), VS_EXPECTED);
        assert_eq!(
            &*vs_precedence_order_by("s"),
            VS_EXPECTED.replace("value_sets", "s").as_str()
        );
        assert_eq!(
            &*vs_precedence_order_by("value_sets"),
            build_vs_precedence_order_by("value_sets").as_str()
        );
    }
}
