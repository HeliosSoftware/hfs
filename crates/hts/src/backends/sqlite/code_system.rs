//! SQLite implementation of [`CodeSystemOperations`].
//!
//! Implements `$lookup`, `$validate-code`, and `$subsumes` against the
//! `code_systems`, `concepts`, `concept_properties`, `concept_designations`,
//! and `concept_hierarchy` tables.
//!
//! Subsumption is O(1): the `concept_hierarchy` table is pre-materialised at
//! import time, so ancestor/descendant checks become direct closure lookups
//! instead of recursive traversals.  SNOMED post-coordination expressions are
//! deliberately unsupported and return [`HtsError::NotSupported`].

use async_trait::async_trait;
use helios_persistence::tenant::TenantContext;
use rusqlite::OptionalExtension;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};

use crate::backends::RequestedProperties;
use crate::backends::response_cache::{lookup_cache_key, recall, remember};
use crate::error::HtsError;
use crate::traits::{
    CodeSystemOperations, ConceptDesignation, ConceptExpansionFlags, SupplementInfo,
};
use crate::types::{
    DesignationValue, LookupRequest, LookupResponse, PropertyValue, ResourceSearchQuery,
    SubsumesRequest, SubsumesResponse, SubsumptionOutcome, ValidateCodeRequest,
    ValidateCodeResponse,
};

use super::{
    BoolMap, PropCodesMap, ResolvedMetaMap, SqliteTerminologyBackend, StringOptionMap,
    ValidateCodeResponseMap,
};

// ─── Process-wide CodeSystem URL → language cache ──────────────────────────
//
// `$lookup` reports the CS's primary language as the `preferredForLanguage`
// designation tag (see `operations/lookup.rs`). Pre-iter9 the value was
// extracted via a full `search(url=Some(system))` call which selected the
// entire `resource_json` blob (multi-MB for SNOMED/LOINC) and parsed it just
// to read `.language`. Under 50-VU lookup load this allocation/parse cost
// dominated $lookup and dragged steady-state RPS from ~12-14k to ~2-3k.
//
// The cache memoises `Option<language>` per CS URL across requests. Cache
// invalidation is coarse: any write to `code_systems` calls
// `invalidate_cs_language_cache()` (alongside `invalidate_cs_id_cache()` in
// the import path).  Imports happen at startup and the cache is then stable
// for the life of the process.
static CS_LANGUAGE_CACHE: OnceLock<RwLock<HashMap<String, Option<String>>>> = OnceLock::new();

fn cs_language_cache() -> &'static RwLock<HashMap<String, Option<String>>> {
    CS_LANGUAGE_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

// ─── Per-instance CodeSystem property-code caches ──────────────────────────
//
// See [`SqliteTerminologyBackend::cs_abstract_prop_cache`] for the rationale.
// `lookup_property_codes` is a free helper that accepts any of the per-instance
// cache Arcs, so the implementation is shared between the abstract / inactive
// callers.

const CONCEPT_FLAG_CACHE_MAX: usize = 65_536;

pub(super) fn concept_flag_cache_max() -> usize {
    CONCEPT_FLAG_CACHE_MAX
}

pub(super) fn lookup_property_codes(
    cache: &Arc<RwLock<PropCodesMap>>,
    conn: &rusqlite::Connection,
    system_url: &str,
    canonical: &str,
) -> Arc<Vec<String>> {
    if let Ok(read) = cache.read() {
        if let Some(v) = read.get(system_url) {
            return v.clone();
        }
    }
    let codes = Arc::new(cs_property_local_codes(conn, system_url, canonical));
    if let Ok(mut w) = cache.write() {
        super::bounded_cache_insert(
            &mut *w,
            system_url.to_owned(),
            codes.clone(),
            CS_URL_CACHE_MAX,
        );
    }
    codes
}

pub(super) fn cached_abstract_property_codes(
    backend: &SqliteTerminologyBackend,
    conn: &rusqlite::Connection,
    system_url: &str,
) -> Arc<Vec<String>> {
    lookup_property_codes(
        &backend.cs_abstract_prop_cache,
        conn,
        system_url,
        "notSelectable",
    )
}

pub(super) fn cached_inactive_property_codes(
    backend: &SqliteTerminologyBackend,
    conn: &rusqlite::Connection,
    system_url: &str,
) -> Arc<Vec<String>> {
    lookup_property_codes(
        &backend.cs_inactive_prop_cache,
        conn,
        system_url,
        "inactive",
    )
}

/// Clear the process-wide URL→language cache. Called by code paths that
/// write to the `code_systems` table (CRUD + bulk import) — paired with
/// `invalidate_cs_id_cache()`.
///
/// Only the two pre-iter3 caches (`CS_LANGUAGE_CACHE` here and
/// `SYSTEM_ID_CACHE` in `value_set.rs`) remain global statics; the iter3
/// caches were converted to per-instance fields on `SqliteTerminologyBackend`
/// to fix test-isolation regressions when cargo runs tests in parallel.
pub(crate) fn invalidate_cs_language_cache() {
    if let Some(cache) = CS_LANGUAGE_CACHE.get() {
        if let Ok(mut w) = cache.write() {
            w.clear();
        }
    }
}

/// Entry bound of [`SqliteTerminologyBackend::lookup_response_cache`].
pub(super) const LOOKUP_RESPONSE_CACHE_MAX: usize = 4096;

/// Entry bound for the caches keyed by a CodeSystem or ValueSet URL the
/// caller names (version, existence, language, content, property codes). A
/// URL that names nothing is cached too, so without a bound these grow with
/// every distinct URL asked for.
pub(super) const CS_URL_CACHE_MAX: usize = 4096;

// ─── Per-instance ValueSet/$validate-code response cache ────────────────────
//
// See [`SqliteTerminologyBackend::validate_code_response_cache`] for shape /
// eviction policy. VC01-03 repeat the same `(url, system, code)` request
// across 50 VUs against `?fhir_vs` URLs, so memoising the assembled
// `ValidateCodeResponse` skips spawn_blocking, pool acquisition, the implicit
// expansion lookup, and `finish_validate_code_response` entirely on a hit.
const VALIDATE_CODE_RESPONSE_CACHE_MAX: usize = 4096;

pub(super) fn validate_code_response_cache_max() -> usize {
    VALIDATE_CODE_RESPONSE_CACHE_MAX
}

// ─── Per-instance accessors for code_system / value_set caches ─────────────
//
// These give the helpers in `value_set.rs` a single named-method entry point
// without having to reach into the struct fields directly.
impl SqliteTerminologyBackend {
    pub(super) fn cs_concept_abstract_cache(&self) -> &Arc<RwLock<super::ConceptFlagMap>> {
        &self.cs_concept_abstract_cache
    }

    pub(super) fn cs_concept_inactive_cache(&self) -> &Arc<RwLock<super::ConceptFlagMap>> {
        &self.cs_concept_inactive_cache
    }

    pub(super) fn cs_version_for_msg_cache(&self) -> &Arc<RwLock<StringOptionMap>> {
        &self.cs_version_for_msg_cache
    }

    pub(super) fn cs_content_cache(&self) -> &Arc<RwLock<StringOptionMap>> {
        &self.cs_content_cache
    }

    pub(super) fn vs_version_for_msg_cache(&self) -> &Arc<RwLock<StringOptionMap>> {
        &self.vs_version_for_msg_cache
    }

    pub(super) fn cs_resolved_meta_cache(&self) -> &Arc<RwLock<ResolvedMetaMap>> {
        &self.cs_resolved_meta_cache
    }

    pub(super) fn validate_code_response_cache(&self) -> &Arc<RwLock<ValidateCodeResponseMap>> {
        &self.validate_code_response_cache
    }

    pub(super) fn cs_version_for_url_cache(&self) -> &Arc<RwLock<StringOptionMap>> {
        &self.cs_version_for_url_cache
    }

    pub(super) fn cs_exists_cache(&self) -> &Arc<RwLock<BoolMap>> {
        &self.cs_exists_cache
    }
}

impl SqliteTerminologyBackend {
    /// The reserved code spaces of version `version` of the code system
    /// `url` (see [`CodeSystemOperations::reserved_code_spaces`]), read on
    /// `conn`: for callers that already hold a connection. Remembered until
    /// the next write.
    pub(crate) fn reserved_code_spaces_on(
        &self,
        conn: &rusqlite::Connection,
        url: &str,
        version: Option<&str>,
    ) -> Result<Option<std::sync::Arc<crate::traits::ReservedCodeSpaces>>, HtsError> {
        if let Some(remembered) = self.reserved_code_spaces_cache.get(url, version) {
            return Ok(remembered);
        }
        // The version is chosen as `$lookup` chooses it, so the code spaces
        // are those of the code system the code was looked for in.
        let found =
            match resolve_code_system(conn, self.cs_resolved_meta_cache(), url, version, None) {
                Ok((system_id, name, version)) => {
                    // Only the three parts that are needed leave SQLite, not the
                    // resource with its concepts.
                    let parts: Option<(
                        Option<String>,
                        Option<rusqlite::types::Value>,
                        Option<String>,
                    )> = conn
                        .query_row(
                            "SELECT json_extract(resource_json, '$.language'), \
                                json_extract(resource_json, '$.caseSensitive'), \
                                json_extract(resource_json, '$.extension') \
                         FROM code_systems WHERE id = ?1",
                            rusqlite::params![system_id],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                        )
                        .optional()
                        .map_err(|e| HtsError::StorageError(e.to_string()))?;
                    parts.map(|(language, case_sensitive, extensions)| {
                        let case_sensitive = match case_sensitive {
                            Some(rusqlite::types::Value::Integer(flag)) => Some(flag != 0),
                            _ => None,
                        };
                        let extensions: Option<serde_json::Value> =
                            extensions.and_then(|text| serde_json::from_str(&text).ok());
                        std::sync::Arc::new(crate::traits::ReservedCodeSpaces::from_parts(
                            version,
                            Some(name),
                            language,
                            case_sensitive,
                            extensions.as_ref(),
                        ))
                    })
                }
                Err(HtsError::NotFound(_)) => None,
                Err(other) => return Err(other),
            };
        self.reserved_code_spaces_cache.put(url, version, &found);
        Ok(found)
    }
}

#[async_trait]
impl CodeSystemOperations for SqliteTerminologyBackend {
    /// Look up a concept by system URL + code.
    ///
    /// Returns the concept display, all (or filtered) properties, and all
    /// designations. Returns [`HtsError::NotFound`] when either the code
    /// system or the concept does not exist.
    async fn lookup(
        &self,
        _ctx: &TenantContext,
        req: LookupRequest,
    ) -> Result<LookupResponse, HtsError> {
        // SNOMED post-coordination is out of scope for the SQLite MVP.
        if req.expression.is_some() {
            return Err(HtsError::NotSupported(
                "SNOMED post-coordination expressions are not supported in the SQLite backend"
                    .into(),
            ));
        }

        // ── Process-wide $lookup response cache ──────────────────────────────
        // LK01-04 repeat the same (system, code) request across 50 VUs; serving
        // the cached LookupResponse skips spawn_blocking, pool acquisition, and
        // four SQLite round-trips entirely. Bounded to LOOKUP_RESPONSE_CACHE_MAX
        // entries; cleared on bundle import. The key folds in every input that
        // affects output so distinct callers do not alias.
        let cache_key = lookup_cache_key(&req);
        if let Some(ref k) = cache_key
            && let Some(answer) = recall(&self.lookup_response_cache, k)
        {
            return Ok((*answer).clone());
        }

        let pool = self.pool().clone();
        let lookup_cache = self.lookup_response_cache.clone();
        let resolved_cache = self.cs_resolved_meta_cache().clone();

        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;

            let (system_id, cs_name, cs_version) =
                if let Some(id) = req.selected_code_system_id.as_deref() {
                    conn.query_row(
                        "SELECT id, COALESCE(name, url), version FROM code_systems
                     WHERE COALESCE(json_extract(resource_json, '$.id'), id) = ?1
                       AND (?2 IS NULL OR json_extract(resource_json, '$.date') <= ?2)",
                        rusqlite::params![id, req.date],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()
                    .map_err(|error| HtsError::StorageError(error.to_string()))?
                    .ok_or_else(|| HtsError::NotFound(format!("CodeSystem/{id}")))?
                } else {
                    resolve_code_system(
                        &conn,
                        &resolved_cache,
                        &req.system,
                        req.version.as_deref(),
                        req.date.as_deref(),
                    )?
                };

            // The code as the code system stores it: `req.code` unless the code
            // system is not case sensitive and writes it in another case.
            let (concept_id, display, definition, stored_code) =
                find_concept_any_case(&conn, &system_id, &req.code)?;
            let code: &str = stored_code.as_deref().unwrap_or(&req.code);

            let requested = RequestedProperties::new(&req.properties);
            let mut properties = fetch_properties(&conn, concept_id)?;
            // Synthesised properties (parent/child/inactive) are derived from
            // the hierarchy and status tables rather than concept_properties.
            // Callers (and the tx-ecosystem IG fixtures) expect these to
            // appear alongside the stored properties when property=* or any
            // explicit filter names them, and only then are they read.
            let mut synthesised =
                fetch_synthesised_properties(&conn, &system_id, code, &properties, &requested)?;
            // The description of a parent or child is that code's display, so it
            // follows `displayLanguage` as the display itself does. Only the ones
            // asked for are here, so the rest costs nothing.
            if let Some(lang) = req.display_language.as_deref()
                && synthesised.iter().any(crate::language::names_related_code)
            {
                let languages = crate::language::requested_languages(Some(lang));
                let related = fetch_related_designations(&conn, &system_id, code)?;
                for property in &mut synthesised {
                    if let Some(rows) = related.get(&property.value) {
                        crate::language::localise_related_descriptions(
                            std::slice::from_mut(property),
                            &languages,
                            rows,
                        );
                    }
                }
            }
            // Read before `property` narrows what is returned: a concept that
            // is not selectable is always reported as such.
            let not_selectable = properties
                .iter()
                .any(|p| p.code == "notSelectable" && p.value == "true");
            properties.retain(|p| requested.wants(&p.code));
            properties.extend(synthesised);

            let mut all_designations = fetch_designations(&conn, concept_id)?;

            // Cross-version designation fallback: when the caller pinned no
            // version and the resolved (newest) version has no designation in
            // the requested language, pull matching designations from the
            // newest *other* stored version of the same canonical URL. This
            // covers e.g. a national SNOMED edition whose translations would
            // otherwise be shadowed by a newer international release
            // ($expand and $validate-code already match designations
            // URL-wide via `concept_designations`).
            if let Some(lang) = req.display_language.as_deref() {
                if req.selected_code_system_id.is_none()
                    && req.version.is_none()
                    && !all_designations.iter().any(|d| {
                        d.language
                            .as_deref()
                            .is_some_and(|l| crate::language::lang_matches(lang, l))
                    })
                {
                    all_designations.extend(fetch_designations_cross_version(
                        &conn,
                        &req.system,
                        code,
                        &system_id,
                        lang,
                    )?);
                }
            }
            let all_designations = all_designations;

            // 10.2: When displayLanguage is set and a matching designation
            // exists, prefer its value as the concept display. Matching is
            // BCP-47-aware (RFC 4647 Lookup): an exact tag wins, then a
            // stored dialect of the requested tag (`de` → `de-CH`), then
            // truncations of the requested tag (`de-DE` → `de`).
            let default_display = display.clone();
            let display = if let Some(lang) = req.display_language.as_deref() {
                crate::language::best_lang_match_index(
                    lang,
                    all_designations.iter().map(|d| d.language.as_deref()),
                )
                .map(|idx| all_designations[idx].value.clone())
                .or(display)
            } else {
                display
            };

            // 10.1: Filter designations to the requested language (if set).
            let designations = if let Some(lang) = req.display_language.as_deref() {
                all_designations
                    .into_iter()
                    .filter(|d| {
                        d.language
                            .as_deref()
                            .is_some_and(|l| crate::language::lang_matches(lang, l))
                    })
                    .collect()
            } else {
                all_designations
            };

            let response = LookupResponse {
                name: cs_name,
                version: cs_version,
                display,
                default_display,
                definition,
                properties,
                designations,
                not_selectable,
            };
            // Populate the response cache. Bounded to avoid unbounded growth
            // when a fuzzed client probes many distinct codes. We clone once
            // here (cheap relative to the SQLite work we just did) and the
            // cached `Arc<LookupResponse>` is then cloned on every subsequent
            // hit; callers receive an owned `LookupResponse` so the trait
            // contract stays untouched.
            if let Some(k) = cache_key {
                remember(&lookup_cache, k, Arc::new(response.clone()));
            }
            Ok(response)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    /// Check whether a code exists in a code system.
    ///
    /// Returns `result=true` and the preferred display when found.
    /// Returns `result=false` (not an error) when the system or code is unknown.
    /// Returns a message when the optional `display` parameter does not match.
    async fn validate_code(
        &self,
        _ctx: &TenantContext,
        req: ValidateCodeRequest,
    ) -> Result<ValidateCodeResponse, HtsError> {
        let system = req.system.clone().ok_or_else(|| {
            HtsError::InvalidRequest(
                "CodeSystem/$validate-code requires 'system' (or 'url') parameter".into(),
            )
        })?;

        let pool = self.pool().clone();
        let resolved_cache = self.cs_resolved_meta_cache().clone();

        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;

            // Unknown code system is not an error — just a "false" result.
            let (system_id, resolved_cs_version) = match resolve_code_system(
                &conn,
                &resolved_cache,
                &system,
                req.version.as_deref(),
                req.date.as_deref(),
            ) {
                Ok((id, _, version)) => (id, version),
                Err(HtsError::NotFound(_)) => {
                    // The code system is stored, but not in the version asked
                    // for: `UNKNOWN_CODESYSTEM_VERSION` and the canonical that
                    // could not be used, as on PostgreSQL. A code system that
                    // is not stored at all falls through.
                    let (version_loc, system_loc) = match req.input_form.as_deref() {
                        Some("code") => ("version", "system"),
                        Some("codeableConcept") => (
                            "CodeableConcept.coding[0].version",
                            "CodeableConcept.coding[0].system",
                        ),
                        _ => ("Coding.version", "Coding.system"),
                    };
                    let exact_version = req
                        .version
                        .as_deref()
                        .filter(|v| !v.is_empty() && !v.contains(".x") && *v != "x");
                    if let Some((issues, caused_by, echo_version)) =
                        exact_version.and_then(|version| {
                            super::value_set::detect_cs_version_mismatch(
                                &conn,
                                &system,
                                version,
                                None,
                                None,
                                version_loc,
                                system_loc,
                            )
                        })
                    {
                        // The display the code has in the version the server
                        // would use: only the version is wrong.
                        let sql = format!(
                            "SELECT c.display FROM concepts c \
                             JOIN code_systems s ON s.id = c.system_id \
                             WHERE s.url = ?1 AND c.code = ?2 \
                             ORDER BY {} LIMIT 1",
                            crate::backends::cs_precedence_order_by("s")
                        );
                        let display = conn
                            .query_row(&sql, rusqlite::params![system, req.code], |row| {
                                row.get::<_, Option<String>>(0)
                            })
                            .optional()
                            .ok()
                            .flatten()
                            .flatten();
                        let mut texts: Vec<&str> = issues
                            .iter()
                            .filter(|i| i.severity == "error")
                            .map(|i| i.text.as_str())
                            .collect();
                        texts.sort_unstable();
                        let message = texts.join("; ");
                        return Ok(ValidateCodeResponse {
                            result: false,
                            message: Some(message),
                            display,
                            system: Some(system.clone()),
                            cs_version: echo_version,
                            inactive: None,
                            issues,
                            caused_by_unknown_system: caused_by,
                            concept_status: None,
                            normalized_code: None,
                            unknown_system: None,
                        });
                    }
                    let text = format!(
                        "A definition for CodeSystem {system} could not be found, so the code cannot be validated"
                    );
                    return Ok(ValidateCodeResponse {
                        result: false,
                        message: Some(text.clone()),
                        display: None,
                        system: None,
                        cs_version: None,
                        inactive: None,
                        issues: vec![crate::types::ValidationIssue {
                            severity: "error".into(),
                            fhir_code: "not-found".into(),
                            tx_code: "not-found".into(),
                            text,
                            expression: Some("Coding.system".into()),
                            location: None,
                            message_id: Some("UNKNOWN_CODESYSTEM".into()),
                        }],
                        caused_by_unknown_system: None,
                        concept_status: None,
                        normalized_code: None,
                        unknown_system: None,
                    });
                }
                Err(e) => return Err(e),
            };

            // Unknown code is also a "false" result, not an error.
            let (display, normalized_code) = match find_concept_any_case(
                &conn,
                &system_id,
                &req.code,
            ) {
                Ok((_, display, _, stored_code)) => (display, stored_code),
                Err(HtsError::NotFound(_)) => {
                    // Match the IG `validation/cs-code-bad-code` text format
                    // exactly: "Unknown code 'X' in the CodeSystem 'url'
                    // version 'Y'" (with version when known).
                    //
                    // Report the row we ACTUALLY validated against. This used to
                    // re-query by URL with its own `ORDER BY version DESC`, which
                    // could name a different row than the one `resolve_code_system`
                    // chose a few lines above — so a miss could cite a version the
                    // code was never checked in (and, once provenance ranking is in
                    // play, routinely would). Both facts are already in hand:
                    // `resolved_cs_version` from the resolver, and `content` keyed
                    // on the resolved `system_id` rather than the URL.
                    let cs_version_str = resolved_cs_version.clone();
                    let cs_content: Option<String> = conn
                        .query_row(
                            "SELECT content FROM code_systems WHERE id = ?1",
                            rusqlite::params![&system_id],
                            |row| row.get::<_, Option<String>>(0),
                        )
                        .ok()
                        .flatten();
                    // Fragment CodeSystems carry only a subset of the real
                    // corpus, so an unknown code is not necessarily invalid —
                    // it may live in a different fragment of the same system.
                    // The IG `fragment/validation-fragment-*-bad-code`
                    // fixtures expect ONE warning issue, result=true, and the
                    // `UNKNOWN_CODE_IN_FRAGMENT` message-id with the
                    // "...labeled as a fragment..." text.
                    if cs_content.as_deref() == Some("fragment") {
                        let text = match cs_version_str.as_deref() {
                            Some(v) => format!(
                                "Unknown Code '{}' in the CodeSystem '{}' version '{}' - note that the code system is labeled as a fragment, so the code may be valid in some other fragment",
                                req.code, system, v
                            ),
                            None => format!(
                                "Unknown Code '{}' in the CodeSystem '{}' - note that the code system is labeled as a fragment, so the code may be valid in some other fragment",
                                req.code, system
                            ),
                        };
                        return Ok(ValidateCodeResponse {
                            result: true,
                            message: None,
                            display: None,
                            system: Some(system.clone()),
                            cs_version: cs_version_str,
                            inactive: None,
                            issues: vec![crate::types::ValidationIssue {
                                severity: "warning".into(),
                                fhir_code: "code-invalid".into(),
                                tx_code: "invalid-code".into(),
                                text,
                                expression: Some("Coding.code".into()),
                                location: Some("Coding.code".into()),
                                message_id: Some("UNKNOWN_CODE_IN_FRAGMENT".into()),
                            }],
                            caused_by_unknown_system: None,
                            concept_status: None,
                            normalized_code: None,
                            unknown_system: None,
                        });
                    }
                    // UCUM essence stores atomic codes only; composed units like `mg`
                    // validate structurally (matches tx.fhir.org).
                    if crate::ucum_validate::is_ucum_url(&system)
                        && crate::ucum_validate::is_valid_ucum_code(&req.code)
                    {
                        return Ok(crate::ucum_validate::composed_code_success(
                            &req.code,
                            cs_version_str,
                        ));
                    }
                    let text = match cs_version_str.as_deref() {
                        Some(v) => format!(
                            "Unknown code '{}' in the CodeSystem '{}' version '{}'",
                            req.code, system, v
                        ),
                        None => format!(
                            "Unknown code '{}' in the CodeSystem '{}'",
                            req.code, system
                        ),
                    };
                    // The message id says whether the text names a version.
                    let unknown_code_id = match cs_version_str {
                        Some(_) => "Unknown_Code_in_Version",
                        None => "Unknown_Code_in",
                    };
                    return Ok(ValidateCodeResponse {
                        result: false,
                        message: Some(text.clone()),
                        display: None,
                        system: None,
                        cs_version: cs_version_str,
                        inactive: None,
                        issues: vec![crate::types::ValidationIssue {
                            severity: "error".into(),
                            fhir_code: "code-invalid".into(),
                            tx_code: "invalid-code".into(),
                            text,
                            expression: Some("Coding.code".into()),
                            location: None,
                            message_id: Some(unknown_code_id.into()),
                        }],
                        caused_by_unknown_system: None,
                        concept_status: None,
                        normalized_code: None,
                        unknown_system: None,
                    });
                }
                Err(e) => return Err(e),
            };

            // Optionally validate the caller's expected display.
            // Per FHIR spec, a display mismatch causes result=false (with a
            // message). When the caller passes `lenient-display-validation=true`
            // the mismatch is downgraded to a `warning` and `result` stays true,
            // matching the Postgres CodeSystem and SQLite ValueSet paths.
            let lenient = req.lenient_display_validation == Some(true);
            let mut issues: Vec<crate::types::ValidationIssue> = Vec::new();
            let message = req.display.as_ref().and_then(|expected| {
                let actual = display.as_deref().unwrap_or("");
                if actual != expected.as_str() {
                    let text = format!(
                        "Display mismatch: expected '{}', found '{}'",
                        expected, actual
                    );
                    issues.push(crate::types::ValidationIssue {
                        severity: if lenient { "warning" } else { "error" }.into(),
                        fhir_code: "invalid".into(),
                        tx_code: "invalid-display".into(),
                        text: text.clone(),
                        expression: Some("Coding.display".into()),
                        location: None,
                        message_id: Some(
                            "Display_Name_for__should_be_one_of__instead_of".into(),
                        ),
                    });
                    Some(text)
                } else {
                    None
                }
            });

            // A code written in another case than the code system has it is
            // valid in a code system that is not case sensitive; the answer
            // says how the code system writes it.
            if let Some(stored) = normalized_code.as_deref() {
                issues.push(crate::types::ValidationIssue {
                    severity: "information".into(),
                    fhir_code: "business-rule".into(),
                    tx_code: "code-rule".into(),
                    text: crate::backends::code_case::case_difference_text(
                        &req.code,
                        stored,
                        &system,
                        resolved_cs_version.as_deref(),
                    ),
                    expression: Some("Coding.code".into()),
                    location: Some("Coding.code".into()),
                    message_id: Some("CODE_CASE_DIFFERENCE".into()),
                });
            }

            Ok(ValidateCodeResponse {
                result: message.is_none() || lenient,
                message,
                display,
                system: None,
                cs_version: resolved_cs_version,
                inactive: None,
                issues,
                caused_by_unknown_system: None,
                concept_status: None,
                normalized_code,
                unknown_system: None,
            })
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    /// Test whether code A subsumes code B within a code system.
    ///
    /// Uses a recursive CTE over the `concept_hierarchy` table so it works
    /// correctly regardless of whether the table stores only direct edges or a
    /// pre-computed transitive closure.
    ///
    /// Returns one of four outcomes:
    /// - `equivalent`   — code_a == code_b
    /// - `subsumes`     — code_a is an ancestor of code_b
    /// - `subsumed-by`  — code_a is a descendant of code_b
    /// - `not-subsumed` — no hierarchical relationship
    async fn subsumes(
        &self,
        _ctx: &TenantContext,
        req: SubsumesRequest,
    ) -> Result<SubsumesResponse, HtsError> {
        let pool = self.pool().clone();
        let resolved_cache = self.cs_resolved_meta_cache().clone();
        let meaning_cache = self.cs_hierarchy_meaning_cache.clone();

        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;

            // Whatever the two codes are, and before they are looked at.
            ensure_subsumption_is_stated(&conn, &resolved_cache, &meaning_cache, &req)?;

            let (system_id, _, _) = resolve_code_system(
                &conn,
                &resolved_cache,
                &req.system,
                req.version.as_deref(),
                None,
            )?;

            // One read transaction for all the lookups: the closure read is the
            // one the refusal check was about, also while an import commits,
            // and the shared read lock is taken once instead of per statement,
            // which pays for the check (#3994).
            let conn = conn
                .unchecked_transaction()
                .map_err(|e| HtsError::StorageError(e.to_string()))?;

            // Both codes must exist in this system. From here on they are
            // compared the way the code system writes them, so that a code
            // system that is not case sensitive takes them in any case.
            let (_, _, _, stored_a) = find_concept_any_case(&conn, &system_id, &req.code_a)?;
            let (_, _, _, stored_b) = find_concept_any_case(&conn, &system_id, &req.code_b)?;
            let code_a: &str = stored_a.as_deref().unwrap_or(&req.code_a);
            let code_b: &str = stored_b.as_deref().unwrap_or(&req.code_b);

            // Same code → equivalent.
            if code_a == code_b {
                return Ok(SubsumesResponse {
                    outcome: SubsumptionOutcome::Equivalent,
                });
            }

            super::schema::ensure_closure_usable(&conn, &system_id)?;

            // Does A subsume B?  (A is an ancestor of B)
            if check_ancestor(&conn, &system_id, code_a, code_b)? {
                return Ok(SubsumesResponse {
                    outcome: SubsumptionOutcome::Subsumes,
                });
            }

            // Is A subsumed by B?  (B is an ancestor of A)
            if check_ancestor(&conn, &system_id, code_b, code_a)? {
                return Ok(SubsumesResponse {
                    outcome: SubsumptionOutcome::SubsumedBy,
                });
            }

            Ok(SubsumesResponse {
                outcome: SubsumptionOutcome::NotSubsumed,
            })
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn code_system_version_for_url(
        &self,
        _ctx: &TenantContext,
        url: &str,
    ) -> Result<Option<String>, HtsError> {
        // Fast path: serve the highest-stored-version answer from the
        // per-instance cache without entering spawn_blocking or the r2d2 pool.
        // The cache is invalidated alongside the in-memory expansion indexes
        // when `import_bundle` succeeds (see `mod.rs::import_bundle`).
        if let Ok(read) = self.cs_version_for_url_cache().read() {
            if let Some(cached) = read.get(url) {
                return Ok(cached.clone());
            }
        }

        let pool = self.pool().clone();
        let url_owned = url.to_string();

        let version = super::request_blocking(move || -> Result<Option<String>, HtsError> {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            let sql = format!(
                "SELECT version FROM code_systems WHERE url = ?1 ORDER BY {} LIMIT 1",
                crate::backends::cs_precedence_order_by("code_systems")
            );
            let version: Option<String> = conn
                .query_row(&sql, rusqlite::params![url_owned], |row| row.get(0))
                .optional()
                .map_err(|e| HtsError::StorageError(e.to_string()))?
                .flatten();
            Ok(version)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))??;

        if let Ok(mut w) = self.cs_version_for_url_cache().write() {
            super::bounded_cache_insert(
                &mut *w,
                url.to_string(),
                version.clone(),
                CS_URL_CACHE_MAX,
            );
        }
        Ok(version)
    }

    /// Cached existence check: `SELECT EXISTS(SELECT 1 FROM code_systems
    /// WHERE url = ?)`. Replaces the `search(url=…, count=1).is_empty()`
    /// pattern in `process_vs_validate_code_inner` (VC03 hot path) — the
    /// stored row's `resource_json` is no longer pulled and parsed just to
    /// drop everything except the boolean. Cache is per-instance and
    /// flushed by `import_bundle` (see `mod.rs::import_bundle`).
    async fn code_system_exists(&self, _ctx: &TenantContext, url: &str) -> Result<bool, HtsError> {
        if let Ok(read) = self.cs_exists_cache().read() {
            if let Some(&cached) = read.get(url) {
                return Ok(cached);
            }
        }

        let pool = self.pool().clone();
        let url_owned = url.to_string();

        let exists = super::request_blocking(move || -> Result<bool, HtsError> {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            let exists: i64 = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM code_systems WHERE url = ?1)",
                    rusqlite::params![url_owned],
                    |row| row.get(0),
                )
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            Ok(exists != 0)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))??;

        if let Ok(mut w) = self.cs_exists_cache().write() {
            super::bounded_cache_insert(&mut *w, url.to_string(), exists, CS_URL_CACHE_MAX);
        }
        Ok(exists)
    }

    async fn code_system_language(
        &self,
        _ctx: &TenantContext,
        url: &str,
    ) -> Result<Option<String>, HtsError> {
        // Fast path: serve from the process-wide cache without touching the
        // pool or spawn_blocking. CS language is effectively immutable per row;
        // the cache is invalidated whenever code_systems is written (see
        // `invalidate_cs_language_cache`).
        if let Ok(read) = cs_language_cache().read() {
            if let Some(cached) = read.get(url) {
                return Ok(cached.clone());
            }
        }

        let pool = self.pool().clone();
        let url_owned = url.to_string();
        let lang = super::request_blocking(move || -> Result<Option<String>, HtsError> {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            // Mirror the row-preference semantics of `resolve_system_id_cached`:
            // prefer rows that actually have concepts (skip empty stubs imported
            // by terminology packages), then highest version, then lowest id.
            // `json_extract` returns NULL when the column or path is absent,
            // which becomes Option::None in Rust.
            let sql = format!(
                "SELECT json_extract(resource_json, '$.language') \
                 FROM code_systems \
                 WHERE url = ?1 \
                 ORDER BY {} LIMIT 1",
                crate::backends::cs_precedence_order_by("code_systems")
            );
            let lang: Option<String> = conn
                .query_row(&sql, rusqlite::params![url_owned], |row| {
                    row.get::<_, Option<String>>(0)
                })
                .optional()
                .map_err(|e| HtsError::StorageError(e.to_string()))?
                .flatten();
            Ok(lang)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))??;

        if let Ok(mut w) = cs_language_cache().write() {
            super::bounded_cache_insert(&mut *w, url.to_string(), lang.clone(), CS_URL_CACHE_MAX);
        }
        Ok(lang)
    }

    async fn code_system_is_hierarchical(
        &self,
        _ctx: &TenantContext,
        url: &str,
        version: Option<&str>,
    ) -> Result<bool, HtsError> {
        let pool = self.pool().clone();
        let url_owned = url.to_string();
        let version_owned = version.map(str::to_string);
        super::request_blocking(move || -> Result<bool, HtsError> {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            // A genuine is-a hierarchy: hierarchyMeaning='is-a' AND at least one
            // materialised parent/child edge. `concept_hierarchy.system_id`
            // joins to the synthetic `code_systems.id`. When a version is pinned
            // we match it; otherwise any version of the URL qualifies.
            let found: Option<i64> = conn
                .query_row(
                    "SELECT 1 FROM code_systems s \
                     JOIN concept_hierarchy h ON h.system_id = s.id \
                     WHERE s.url = ?1 \
                       AND (?2 IS NULL OR s.version = ?2) \
                       AND json_extract(s.resource_json, '$.hierarchyMeaning') = 'is-a' \
                     LIMIT 1",
                    rusqlite::params![url_owned, version_owned],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            Ok(found.is_some())
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn concept_designations(
        &self,
        _ctx: &TenantContext,
        system_url: &str,
        codes: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<ConceptDesignation>>, HtsError> {
        if codes.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let pool = self.pool().clone();
        let system_url = system_url.to_string();
        let codes = codes.to_vec();

        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;

            let placeholders = (2..=codes.len() + 1)
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT c.code, cd.language, cd.use_system, cd.use_code, cd.value
                 FROM concept_designations cd
                 JOIN concepts c ON c.id = cd.concept_id
                 JOIN code_systems s ON s.id = c.system_id
                 WHERE s.url = ?1
                   AND c.code IN ({placeholders})",
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| HtsError::StorageError(e.to_string()))?;

            let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(codes.len() + 1);
            params.push(&system_url);
            for c in &codes {
                params.push(c as &dyn rusqlite::ToSql);
            }

            let mut out: std::collections::HashMap<String, Vec<ConceptDesignation>> =
                std::collections::HashMap::new();
            let rows = stmt
                .query_map(params.as_slice(), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })
                .map_err(|e| HtsError::StorageError(e.to_string()))?;

            for r in rows {
                let (code, language, use_system, use_code, value) =
                    r.map_err(|e| HtsError::StorageError(e.to_string()))?;
                out.entry(code).or_default().push(ConceptDesignation {
                    language,
                    use_system,
                    use_code,
                    value,
                    source: None,
                });
            }
            Ok(out)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn concept_property_values(
        &self,
        _ctx: &TenantContext,
        system_url: &str,
        codes: &[String],
        properties: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<PropertyValue>>, HtsError> {
        if codes.is_empty() || properties.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let pool = self.pool().clone();
        let system_url = system_url.to_string();
        let codes = codes.to_vec();
        let properties = properties.to_vec();

        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            let code_ph = (2..=codes.len() + 1)
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let prop_ph = (codes.len() + 2..=codes.len() + properties.len() + 1)
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            // `*` asks for every property the concepts have: the statement
            // then has no property condition (and binds no property names).
            let every_property = properties.iter().any(|p| p == "*");
            let property_condition = if every_property {
                String::new()
            } else {
                format!("AND cp.property IN ({prop_ph})")
            };
            let sql = format!(
                "SELECT c.code, cp.property, cp.value, cp.value_type
                 FROM concept_properties cp
                 JOIN concepts c ON c.id = cp.concept_id
                 JOIN code_systems s ON s.id = c.system_id
                 WHERE s.url = ?1
                   AND c.code IN ({code_ph})
                   {property_condition}",
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            let mut params: Vec<&dyn rusqlite::ToSql> =
                Vec::with_capacity(1 + codes.len() + properties.len());
            params.push(&system_url);
            for c in &codes {
                params.push(c as &dyn rusqlite::ToSql);
            }
            if !every_property {
                for p in &properties {
                    params.push(p as &dyn rusqlite::ToSql);
                }
            }
            let mut out: std::collections::HashMap<String, Vec<PropertyValue>> =
                std::collections::HashMap::new();
            let rows = stmt
                .query_map(params.as_slice(), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        PropertyValue {
                            code: row.get(1)?,
                            value: row.get(2)?,
                            value_type: row.get(3)?,
                            description: None,
                        },
                    ))
                })
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            for r in rows {
                let (code, property) = r.map_err(|e| HtsError::StorageError(e.to_string()))?;
                out.entry(code).or_default().push(property);
            }

            // FHIR `definition` is stored as a column on `concepts` rather
            // than in concept_properties (it ships in a dedicated CodeSystem
            // field). When the caller asks for `property=definition`, surface
            // the column value so $expand emits it as a synthesised property —
            // matches the IG `parameters/parameters-expand-*-definitions*`
            // fixtures.
            if properties.iter().any(|p| p == "definition") {
                let def_code_ph = (2..=codes.len() + 1)
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let def_sql = format!(
                    "SELECT c.code, c.definition
                     FROM concepts c
                     JOIN code_systems s ON s.id = c.system_id
                     WHERE s.url = ?1
                       AND c.code IN ({def_code_ph})
                       AND c.definition IS NOT NULL"
                );
                let mut def_stmt = conn
                    .prepare(&def_sql)
                    .map_err(|e| HtsError::StorageError(e.to_string()))?;
                let mut def_params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(1 + codes.len());
                def_params.push(&system_url);
                for c in &codes {
                    def_params.push(c as &dyn rusqlite::ToSql);
                }
                let def_rows = def_stmt
                    .query_map(def_params.as_slice(), |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .map_err(|e| HtsError::StorageError(e.to_string()))?;
                for r in def_rows {
                    let (code, definition) =
                        r.map_err(|e| HtsError::StorageError(e.to_string()))?;
                    let entry = out.entry(code).or_default();
                    // Don't double-emit if a `definition` already came from
                    // concept_properties (unusual but possible for hand-rolled
                    // CSes that mirror the field as a property).
                    if !entry.iter().any(|property| property.code == "definition") {
                        entry.push(PropertyValue {
                            code: "definition".into(),
                            value_type: "string".into(),
                            value: definition,
                            description: None,
                        });
                    }
                }
            }

            Ok(out)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn supplements_with_properties(
        &self,
        _ctx: &TenantContext,
        urls: &[String],
    ) -> Result<Vec<String>, HtsError> {
        if let Some(known) = self.known_property_supplements() {
            return Ok(known.among(urls));
        }
        let backend = self.clone();
        let urls = urls.to_vec();
        super::request_blocking(move || {
            let conn = backend
                .pool()
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            Ok(backend.property_supplements(&conn)?.among(&urls))
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn codes_filtered_by_supplements(
        &self,
        _ctx: &TenantContext,
        system_url: &str,
        version: Option<&str>,
        filter: &serde_json::Value,
        use_supplements: &[String],
    ) -> Result<Option<Vec<String>>, HtsError> {
        let backend = self.clone();
        let system_url = system_url.to_string();
        let version = version.map(str::to_string);
        let filter = filter.clone();
        let use_supplements = use_supplements.to_vec();
        super::request_blocking(move || {
            let conn = backend
                .pool()
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            let supplements = backend.property_supplements(&conn)?;
            let asked = supplements.asked_by_filter(
                &system_url,
                version.as_deref(),
                &filter,
                &use_supplements,
            );
            let Some((marked, test)) = asked else {
                return Ok(None);
            };
            // No stored code system is meant: the codes come as the
            // supplements write them.
            super::supplement_filters::supplement_codes(&conn, "", &marked, &test)
                .map(|codes| Some(codes.into_iter().collect()))
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn concept_codes_present(
        &self,
        _ctx: &TenantContext,
        system_url: &str,
        version: Option<&str>,
        codes: &[String],
    ) -> Result<crate::types::CodesPresent, HtsError> {
        let pool = self.pool().clone();
        let resolved_cache = self.cs_resolved_meta_cache().clone();
        let system_url = system_url.to_string();
        let version = version.map(str::to_owned);
        let asked: Vec<String> = codes.to_vec();
        let codes = serde_json::to_string(codes).map_err(|e| HtsError::Internal(e.to_string()))?;

        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            let system_id = match resolve_code_system(
                &conn,
                &resolved_cache,
                &system_url,
                version.as_deref(),
                None,
            ) {
                Ok((id, _, _)) => id,
                Err(HtsError::NotFound(_)) => return Ok(crate::types::CodesPresent::default()),
                Err(e) => return Err(e),
            };
            let content: Option<String> = conn
                .prepare_cached("SELECT content FROM code_systems WHERE id = ?1")
                .and_then(|mut stmt| stmt.query_row([&system_id], |row| row.get(0)))
                .optional()
                .map_err(|e| HtsError::StorageError(e.to_string()))?
                .flatten();
            // The codes travel as one bound JSON array, so the statement is
            // the same text for any number of them.
            let mut present = conn
                .prepare_cached(
                    "SELECT code FROM concepts
                      WHERE system_id = ?1
                        AND code IN (SELECT value FROM json_each(?2))",
                )
                .and_then(|mut stmt| {
                    stmt.query_map(rusqlite::params![system_id, codes], |row| row.get(0))?
                        .collect::<rusqlite::Result<std::collections::HashSet<String>>>()
                })
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            // A code system that is not case sensitive has a code in
            // whatever case it is written.
            let missing: Vec<&str> = asked
                .iter()
                .map(String::as_str)
                .filter(|code| !present.contains(*code))
                .collect();
            present.extend(super::code_case::written_in_another_case(
                &conn, &system_id, &missing,
            )?);
            Ok(crate::types::CodesPresent {
                system_known: true,
                content,
                present,
            })
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn concept_expansion_flags(
        &self,
        _ctx: &TenantContext,
        system_url: &str,
        codes: &[String],
    ) -> Result<std::collections::HashMap<String, ConceptExpansionFlags>, HtsError> {
        if codes.is_empty() {
            return Ok(std::collections::HashMap::new());
        }

        let pool = self.pool().clone();
        let system_url = system_url.to_string();
        let codes = codes.to_vec();
        let backend = self.clone();

        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            expansion_flags_for_codes(&backend, &conn, &system_url, &codes)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn count(
        &self,
        _ctx: &TenantContext,
        query: ResourceSearchQuery,
    ) -> Result<u64, HtsError> {
        self.count_search_matches("code_systems", query).await
    }

    /// Search CodeSystem resources by query parameters.
    ///
    /// `url`, `version`, and `status` use exact matching. `name` and `title`
    /// use normalized FHIR prefix matching by default and support `:contains`
    /// and `:exact`. Multiple populated fields are ANDed.
    async fn search(
        &self,
        _ctx: &TenantContext,
        mut query: ResourceSearchQuery,
    ) -> Result<Vec<serde_json::Value>, HtsError> {
        let string_search = crate::string_search::ResourceStringSearch::new(&query);
        if string_search.is_empty() {
            query.name = None;
            query.title = None;
        }
        let pool = self.pool().clone();

        super::request_blocking(move || {
            let mut conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;

            if !string_search.is_empty() {
                return super::search_resources(
                    &mut conn,
                    "code_systems",
                    "CodeSystem",
                    query,
                    string_search,
                    true,
                );
            }

            let limit = i64::from(query.count.unwrap_or(20));
            let offset = i64::from(query.offset.unwrap_or(0));
            let want_summary = query.summary.as_deref() == Some("true");

            // Summary path: avoid reading resource_json blob; the covering index
            // idx_code_systems_meta serves this query without touching the main table.
            if want_summary
                || query.url.is_none()
                    && query.version.is_none()
                    && query.name.is_none()
                    && query.title.is_none()
                    && query.status.is_none()
            {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT COALESCE(json_extract(resource_json, '$.id'), id), url, version, \
                         name, title, status
                         FROM code_systems
                         WHERE (?1 IS NULL OR url = ?1)
                           AND (?2 IS NULL OR version = ?2)
                           AND (?3 IS NULL OR name = ?3)
                           AND (?4 IS NULL OR title = ?4)
                           AND (?5 IS NULL OR status = ?5)
                         ORDER BY created_at
                         LIMIT ?6 OFFSET ?7",
                    )
                    .map_err(|e| HtsError::StorageError(e.to_string()))?;
                let rows = stmt
                    .query_map(
                        rusqlite::params![
                            query.url,
                            query.version,
                            query.name,
                            query.title,
                            query.status,
                            limit,
                            offset
                        ],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, Option<String>>(2)?,
                                row.get::<_, Option<String>>(3)?,
                                row.get::<_, Option<String>>(4)?,
                                row.get::<_, String>(5)?,
                            ))
                        },
                    )
                    .map_err(|e| HtsError::StorageError(e.to_string()))?;
                let mut results = Vec::new();
                for row in rows {
                    let (id, url, version, name, title, status) =
                        row.map_err(|e| HtsError::StorageError(e.to_string()))?;
                    results.push(build_synthetic_resource(
                        "CodeSystem",
                        &id,
                        &url,
                        version.as_deref(),
                        name.as_deref(),
                        title.as_deref(),
                        &status,
                    ));
                }
                return Ok(results);
            }

            let mut stmt = conn
                .prepare_cached(
                    "SELECT COALESCE(json_extract(resource_json, '$.id'), id), url, version, name, \
                     title, status, resource_json
                     FROM code_systems
                     WHERE (?1 IS NULL OR url = ?1)
                       AND (?2 IS NULL OR version = ?2)
                       AND (?3 IS NULL OR name = ?3)
                       AND (?4 IS NULL OR title = ?4)
                       AND (?5 IS NULL OR status = ?5)
                     ORDER BY created_at
                     LIMIT ?6 OFFSET ?7",
                )
                .map_err(|e| HtsError::StorageError(e.to_string()))?;

            let rows = stmt
                .query_map(
                    rusqlite::params![
                        query.url,
                        query.version,
                        query.name,
                        query.title,
                        query.status,
                        limit,
                        offset
                    ],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, String>(5)?,
                            row.get::<_, Option<String>>(6)?,
                        ))
                    },
                )
                .map_err(|e| HtsError::StorageError(e.to_string()))?;

            let mut results = Vec::new();
            for row in rows {
                let (id, url, version, name, title, status, resource_json) =
                    row.map_err(|e| HtsError::StorageError(e.to_string()))?;

                let mut resource = resource_json
                    .and_then(|j| serde_json::from_str(&j).ok())
                    .unwrap_or_else(|| {
                        build_synthetic_resource(
                            "CodeSystem",
                            &id,
                            &url,
                            version.as_deref(),
                            name.as_deref(),
                            title.as_deref(),
                            &status,
                        )
                    });
                resource["id"] = serde_json::Value::String(id);
                results.push(resource);
            }
            Ok(results)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    // ── Supplements ──────────────────────────────────────────────────────────
    //
    // Supplements are stored in the same `code_systems` table as any other
    // CodeSystem; the only distinguishing fields are `content='supplement'`
    // and a `supplements` field on the resource_json pointing at the URL of
    // the base CS being modified. We deliberately do NOT add a column to the
    // schema for the supplement target — the value lives in `resource_json`
    // and is read on demand. This keeps the schema migration-free.
    async fn refused_resources(
        &self,
        _ctx: &TenantContext,
    ) -> Result<Arc<crate::modifiers::RefusedIndex>, HtsError> {
        let pool = self.pool().clone();
        // Not `request_blocking`: the load serves every waiting request and
        // must not be interrupted when the one that started it goes away.
        self.refused_index
            .get_or_load(move || async move {
                tokio::task::spawn_blocking(move || {
                    let conn = pool
                        .get()
                        .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
                    super::use_refusal::load(&conn)
                })
                .await
                .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
            })
            .await
    }

    async fn value_set_references(
        &self,
        _ctx: &TenantContext,
        urls: &[String],
    ) -> Result<HashMap<String, Vec<String>>, HtsError> {
        self.refused_index.count_reference_statement();
        let pool = self.pool().clone();
        let urls = urls.to_vec();
        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            super::use_refusal::value_set_references(&conn, &urls)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn supplement_target(
        &self,
        _ctx: &TenantContext,
        supplement_url: &str,
    ) -> Result<Option<SupplementInfo>, HtsError> {
        let pool = self.pool().clone();
        let supplement_url = supplement_url.to_string();
        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            // Read content + resource_json + version in one query so we can
            // confirm the row really is a supplement before returning.
            let sql = format!(
                "SELECT content, version, json_extract(resource_json, '$.supplements'), \
                        json_extract(resource_json, '$.caseSensitive') \
                 FROM code_systems \
                 WHERE url = ?1 \
                 ORDER BY {} LIMIT 1",
                crate::backends::cs_precedence_order_by("code_systems")
            );
            let row: Option<(String, Option<String>, Option<String>, Option<bool>)> = conn
                .query_row(&sql, rusqlite::params![supplement_url], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<bool>>(3).unwrap_or(None),
                    ))
                })
                .optional()
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            let Some((content, version, target, case_sensitive)) = row else {
                return Ok(None);
            };
            if content != "supplement" {
                return Ok(None);
            }
            let Some(target) = target else {
                return Ok(None);
            };
            Ok(Some(supplement_info(
                &conn,
                &target,
                &supplement_url,
                version.as_deref(),
                case_sensitive,
            )))
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn reserved_code_spaces(
        &self,
        _ctx: &TenantContext,
        url: &str,
        version: Option<&str>,
    ) -> Result<Option<std::sync::Arc<crate::traits::ReservedCodeSpaces>>, HtsError> {
        if let Some(remembered) = self.reserved_code_spaces_cache.get(url, version) {
            return Ok(remembered);
        }
        let pool = self.pool().clone();
        let backend = self.clone();
        let (url_owned, version_owned) = (url.to_string(), version.map(str::to_string));
        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            backend.reserved_code_spaces_on(&conn, &url_owned, version_owned.as_deref())
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn global_supplements(
        &self,
        _ctx: &TenantContext,
    ) -> Result<crate::traits::GlobalSupplements, HtsError> {
        if let Ok(read) = self.global_supplements_cache.read() {
            if let Some(cached) = read.as_ref() {
                return Ok(cached.clone());
            }
        }
        let pool = self.pool().clone();
        let found = super::request_blocking(move || -> Result<Vec<SupplementInfo>, HtsError> {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            // `content = 'supplement'` is tested first, so `resource_json` is
            // only parsed for the supplements. Rows of one URL come in the
            // server's order of preference, and only the first is kept. A
            // supplement the server must not use (`crate::modifiers`) is not
            // applied on the server's own initiative.
            let sql = format!(
                "SELECT url, version, json_extract(resource_json, '$.supplements'), \
                        json_extract(resource_json, '$.caseSensitive') \
                 FROM code_systems \
                 WHERE content = 'supplement' \
                   AND (use_refusal IS NULL OR use_refusal = '') \
                   AND EXISTS ( \
                       SELECT 1 FROM json_each(code_systems.resource_json, '$.extension') e \
                       WHERE json_extract(e.value, '$.url') = ?1 \
                         AND json_extract(e.value, '$.valueBoolean') = 1) \
                 ORDER BY url, {}",
                crate::backends::cs_precedence_order_by("code_systems")
            );
            let mut stmt = conn
                .prepare_cached(&sql)
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            let rows = stmt
                .query_map(
                    rusqlite::params![crate::traits::SUPPLEMENT_GLOBAL_EXTENSION_URL],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, Option<bool>>(3).unwrap_or(None),
                        ))
                    },
                )
                .map_err(|e| HtsError::StorageError(e.to_string()))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            drop(stmt);
            let mut out: Vec<SupplementInfo> = Vec::new();
            for (url, version, target, case_sensitive) in rows {
                let Some(target) = target else { continue };
                if out.last().is_some_and(|prev| prev.supplement_url() == url) {
                    continue;
                }
                out.push(supplement_info(
                    &conn,
                    &target,
                    &url,
                    version.as_deref(),
                    case_sensitive,
                ));
            }
            Ok(out)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))??;
        let found = std::sync::Arc::new(found);
        if let Ok(mut w) = self.global_supplements_cache.write() {
            *w = Some(found.clone());
        }
        Ok(found)
    }

    async fn supplement_designations(
        &self,
        _ctx: &TenantContext,
        supplement_urls: &[String],
        codes: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<ConceptDesignation>>, HtsError> {
        if supplement_urls.is_empty() || codes.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let pool = self.pool().clone();
        let supplement_urls = supplement_urls.to_vec();
        let codes = codes.to_vec();

        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            // A supplement of a code system that is not case sensitive may
            // write a code in another case than the caller does: such
            // spellings are queried too, and what they bring is returned
            // under the code the caller asked about.
            let spellings =
                super::code_case::supplement_spellings(&conn, &supplement_urls, &codes)?;
            let asked = codes;
            let codes = spellings.with_stored(&asked);

            // Two IN-clauses: one for the supplement URL set, one for the
            // code set. We also pull s.url and s.version so the response can
            // report `source = "url|version"`.
            let url_ph = (1..=supplement_urls.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let code_ph = (supplement_urls.len() + 1..=supplement_urls.len() + codes.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT c.code, cd.language, cd.use_system, cd.use_code, cd.value,
                        s.url, s.version
                 FROM concept_designations cd
                 JOIN concepts c ON c.id = cd.concept_id
                 JOIN code_systems s ON s.id = c.system_id
                 WHERE s.url IN ({url_ph})
                   AND s.content = 'supplement'
                   AND c.code IN ({code_ph})",
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            let mut params: Vec<&dyn rusqlite::ToSql> =
                Vec::with_capacity(supplement_urls.len() + codes.len());
            for u in &supplement_urls {
                params.push(u as &dyn rusqlite::ToSql);
            }
            for c in &codes {
                params.push(c as &dyn rusqlite::ToSql);
            }
            let mut out: std::collections::HashMap<String, Vec<ConceptDesignation>> =
                std::collections::HashMap::new();
            let rows = stmt
                .query_map(params.as_slice(), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, Option<String>>(6)?,
                    ))
                })
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            for r in rows {
                let (code, language, use_system, use_code, value, supp_url, supp_ver) =
                    r.map_err(|e| HtsError::StorageError(e.to_string()))?;
                let source = match supp_ver {
                    Some(v) => format!("{supp_url}|{v}"),
                    None => supp_url,
                };
                out.entry(code).or_default().push(ConceptDesignation {
                    language,
                    use_system,
                    use_code,
                    value,
                    source: Some(source),
                });
            }
            drop(stmt);

            // A display the supplement gives a concept is a designation too:
            // a display of the code in the language of the supplement
            // (`CodeSystem.language`, which a supplement may leave out). It
            // goes before the supplement's designations for the code.
            let sql = format!(
                "SELECT c.code, c.display, s.id, s.url, s.version
                 FROM concepts c
                 JOIN code_systems s ON s.id = c.system_id
                 WHERE s.url IN ({url_ph})
                   AND s.content = 'supplement'
                   AND c.code IN ({code_ph})
                   AND c.display IS NOT NULL AND c.display <> ''",
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            let rows = stmt
                .query_map(params.as_slice(), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                })
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            // The language is read from `resource_json` once per supplement,
            // and only for supplements that do give one of the codes a display.
            let mut languages: std::collections::HashMap<String, Option<String>> =
                std::collections::HashMap::new();
            for r in rows {
                let (code, display, supp_id, supp_url, supp_ver) =
                    r.map_err(|e| HtsError::StorageError(e.to_string()))?;
                let language = match languages.get(&supp_id) {
                    Some(l) => l.clone(),
                    None => {
                        let l: Option<String> = conn
                            .query_row(
                                "SELECT json_extract(resource_json, '$.language') \
                                 FROM code_systems WHERE id = ?1",
                                rusqlite::params![supp_id],
                                |row| row.get::<_, Option<String>>(0),
                            )
                            .optional()
                            .map_err(|e| HtsError::StorageError(e.to_string()))?
                            .flatten();
                        languages.insert(supp_id, l.clone());
                        l
                    }
                };
                let source = match supp_ver {
                    Some(v) => format!("{supp_url}|{v}"),
                    None => supp_url,
                };
                out.entry(code).or_default().insert(
                    0,
                    ConceptDesignation {
                        language,
                        use_system: None,
                        use_code: None,
                        value: display,
                        source: Some(source),
                    },
                );
            }
            Ok(spellings.under_asked(out, &asked))
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn supplement_property_values(
        &self,
        _ctx: &TenantContext,
        supplement_urls: &[String],
        codes: &[String],
        properties: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<PropertyValue>>, HtsError> {
        if supplement_urls.is_empty() || codes.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        // Empty `properties` slice = "every property defined on the
        // matching supplement concepts". Used by lookup wildcard mode.
        let want_all_props = properties.is_empty();
        let pool = self.pool().clone();
        let supplement_urls = supplement_urls.to_vec();
        let codes = codes.to_vec();
        let properties = properties.to_vec();

        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            // A supplement of a code system that is not case sensitive may
            // write a code in another case than the caller does: such
            // spellings are queried too, and what they bring is returned
            // under the code the caller asked about.
            let spellings =
                super::code_case::supplement_spellings(&conn, &supplement_urls, &codes)?;
            let asked = codes;
            let codes = spellings.with_stored(&asked);
            let mut idx = 1usize;
            let url_ph = (idx..idx + supplement_urls.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            idx += supplement_urls.len();
            let code_ph = (idx..idx + codes.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            idx += codes.len();
            let prop_clause = if want_all_props {
                String::new()
            } else {
                let prop_ph = (idx..idx + properties.len())
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(",");
                format!(" AND cp.property IN ({prop_ph})")
            };
            let sql = format!(
                "SELECT c.code, cp.property, cp.value, cp.value_type
                 FROM concept_properties cp
                 JOIN concepts c ON c.id = cp.concept_id
                 JOIN code_systems s ON s.id = c.system_id
                 WHERE s.url IN ({url_ph})
                   AND s.content = 'supplement'
                   AND c.code IN ({code_ph})
                   {prop_clause}",
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            let mut params: Vec<&dyn rusqlite::ToSql> =
                Vec::with_capacity(supplement_urls.len() + codes.len() + properties.len());
            for u in &supplement_urls {
                params.push(u as &dyn rusqlite::ToSql);
            }
            for c in &codes {
                params.push(c as &dyn rusqlite::ToSql);
            }
            if !want_all_props {
                for p in &properties {
                    params.push(p as &dyn rusqlite::ToSql);
                }
            }
            let mut out: std::collections::HashMap<String, Vec<PropertyValue>> =
                std::collections::HashMap::new();
            let rows = stmt
                .query_map(params.as_slice(), |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        PropertyValue {
                            code: row.get(1)?,
                            value: row.get(2)?,
                            value_type: row.get(3)?,
                            description: None,
                        },
                    ))
                })
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            for r in rows {
                let (code, property) = r.map_err(|e| HtsError::StorageError(e.to_string()))?;
                out.entry(code).or_default().push(property);
            }
            Ok(spellings.under_asked(out, &asked))
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn concept_resource_entries(
        &self,
        _ctx: &TenantContext,
        system_url: &str,
        codes: &[String],
    ) -> Result<std::collections::HashMap<String, serde_json::Value>, HtsError> {
        if codes.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let pool = self.pool().clone();
        let system_url = system_url.to_string();
        let codes = codes.to_vec();
        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            // Read the base CodeSystem's resource_json (highest version), then
            // walk concept[] picking entries whose code is in the requested set.
            let sql = format!(
                "SELECT resource_json FROM code_systems \
                 WHERE url = ?1 AND content != 'supplement' \
                 ORDER BY {} LIMIT 1",
                crate::backends::cs_precedence_order_by("code_systems")
            );
            let resource_json: Option<String> = conn
                .query_row(&sql, rusqlite::params![system_url], |row| {
                    row.get::<_, Option<String>>(0)
                })
                .ok()
                .flatten();
            let mut out: std::collections::HashMap<String, serde_json::Value> =
                std::collections::HashMap::new();
            if let Some(json_str) = resource_json {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&json_str) {
                    let wanted = codes.iter().map(String::as_str).collect();
                    walk_concepts(&v, &wanted, &mut out);
                }
            }
            Ok(out)
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }

    async fn supplement_concept_entries(
        &self,
        _ctx: &TenantContext,
        supplement_urls: &[String],
        codes: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<serde_json::Value>>, HtsError> {
        if supplement_urls.is_empty() || codes.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let pool = self.pool().clone();
        let supplement_urls = supplement_urls.to_vec();
        let codes = codes.to_vec();
        super::request_blocking(move || {
            let conn = pool
                .get()
                .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
            // A supplement of a code system that is not case sensitive may
            // write a code in another case than the caller does: such
            // spellings are queried too, and what they bring is returned
            // under the code the caller asked about.
            let spellings =
                super::code_case::supplement_spellings(&conn, &supplement_urls, &codes)?;
            let asked = codes;
            let codes = spellings.with_stored(&asked);
            let placeholders = (1..=supplement_urls.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "SELECT resource_json FROM code_systems
                 WHERE url IN ({placeholders}) AND content = 'supplement'",
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            let mut params: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(supplement_urls.len());
            for u in &supplement_urls {
                params.push(u as &dyn rusqlite::ToSql);
            }
            let rows = stmt
                .query_map(params.as_slice(), |row| row.get::<_, Option<String>>(0))
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
            let mut out: std::collections::HashMap<String, Vec<serde_json::Value>> =
                std::collections::HashMap::new();
            let wanted = codes.iter().map(String::as_str).collect();
            for r in rows {
                let json_str_opt = r.map_err(|e| HtsError::StorageError(e.to_string()))?;
                let Some(json_str) = json_str_opt else {
                    continue;
                };
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&json_str) else {
                    continue;
                };
                let mut local: std::collections::HashMap<String, serde_json::Value> =
                    std::collections::HashMap::new();
                walk_concepts(&v, &wanted, &mut local);
                for (code, entry) in local {
                    out.entry(code).or_default().push(entry);
                }
            }
            Ok(spellings.under_asked(out, &asked))
        })
        .await
        .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }
}

/// The [`SupplementInfo`] of a stored supplement. `case_sensitive` is what
/// the supplement states. Only when it states something is the code system it
/// supplements read, to tell whether the two agree
/// ([`SupplementInfo::with_case_sensitivity`]); a supplement whose code
/// system is not stored has nothing to disagree with.
fn supplement_info(
    conn: &rusqlite::Connection,
    supplements: &str,
    supplement_url: &str,
    supplement_version: Option<&str>,
    case_sensitive: Option<bool>,
) -> SupplementInfo {
    let info = SupplementInfo::from_canonical(supplements, supplement_url, supplement_version);
    if case_sensitive.is_none() {
        return info;
    }
    match super::code_case::supplemented_case_sensitive(conn, supplements) {
        Some(code_system_states) => info.with_case_sensitivity(case_sensitive, code_system_states),
        None => info,
    }
}

/// Recursively walk `concept[]` arrays in a CodeSystem JSON value, accumulating
/// each concept whose `code` matches one of `codes` into `out`. Used to pull
/// the original concept JSON (with extensions, designations, properties) from
/// `resource_json` when that data isn't broken out into the SQL schema.
fn walk_concepts(
    resource: &serde_json::Value,
    codes: &std::collections::HashSet<&str>,
    out: &mut std::collections::HashMap<String, serde_json::Value>,
) {
    let Some(concepts) = resource.get("concept").and_then(|c| c.as_array()) else {
        return;
    };
    for c in concepts {
        if let Some(code) = c.get("code").and_then(|v| v.as_str()) {
            if codes.contains(code) && !out.contains_key(code) {
                out.insert(code.to_string(), c.clone());
            }
        }
        walk_concepts(c, codes, out);
    }
}

// ── Private DB helpers ─────────────────────────────────────────────────────────

/// The `abstract` / `inactive` flags of `codes` in the code system `system_url`.
/// Codes with neither flag are absent from the map.
///
/// The codes are passed as one JSON array and joined through `json_each`, so
/// the statement has two parameters however many codes there are: a whole
/// expansion can be looked up at once (an `IN (?, ?, …)` list stops at
/// SQLite's bound-parameter limit).
pub(super) fn expansion_flags_for_codes(
    backend: &SqliteTerminologyBackend,
    conn: &rusqlite::Connection,
    system_url: &str,
    codes: &[String],
) -> Result<std::collections::HashMap<String, ConceptExpansionFlags>, HtsError> {
    let mut out: std::collections::HashMap<String, ConceptExpansionFlags> =
        std::collections::HashMap::new();
    if codes.is_empty() {
        return Ok(out);
    }
    // Per FHIR concept-properties IG, the standard `notSelectable`
    // and `inactive` properties' local CodeSystem.property.code can
    // be ANY local name (e.g. `not-selectable` with a hyphen in the
    // tx-ecosystem `notSelectable/` fixtures). Resolve via uri →
    // local-code mapping when available; always fall back to the
    // canonical names so a CS that never declares property[] still
    // reports correctly.
    let abstract_codes = abstract_property_codes(backend, conn, system_url);
    let inactive_codes = inactive_property_codes(backend, conn, system_url);
    let quoted = |names: &[String]| {
        names
            .iter()
            .map(|c| format!("'{}'", c.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",")
    };
    let abstract_in = quoted(&abstract_codes);
    let inactive_in = quoted(&inactive_codes);
    // The legacy `status` property convention treats `retired` /
    // `inactive` as inactive. `deprecated` is intentionally excluded:
    // per the FHIR concept-properties IG, deprecated codes are
    // discouraged but still active (the tho `expand-vs-act-class`
    // fixtures and `deprecated/` group rely on this distinction —
    // deprecated codes survive `activeOnly=true` and do NOT carry
    // `inactive: true` in the expansion).
    //
    // CROSS JOIN fixes the join order: the code systems of the URL, then one
    // index probe per requested code, then that concept's properties.
    let sql = format!(
        "SELECT c.code, cp.property
         FROM code_systems s
         CROSS JOIN json_each(?2) je
         CROSS JOIN concepts c ON c.system_id = s.id AND c.code = je.value
         CROSS JOIN concept_properties cp ON cp.concept_id = c.id
         WHERE s.url = ?1
           AND (
               (cp.property IN ({abstract_in}) AND cp.value = 'true')
            OR (cp.property IN ({inactive_in}) AND cp.value = 'true')
            OR (cp.property = 'status'
                AND cp.value IN ('retired', 'inactive'))
           )"
    );
    let codes_json = serde_json::to_string(codes)
        .map_err(|e| HtsError::Internal(format!("Failed to encode codes: {e}")))?;
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| HtsError::StorageError(e.to_string()))?;
    let rows = stmt
        .query_map(rusqlite::params![system_url, codes_json], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|e| HtsError::StorageError(e.to_string()))?;
    for r in rows {
        let (code, property) = r.map_err(|e| HtsError::StorageError(e.to_string()))?;
        let flags = out.entry(code).or_default();
        if property == "status" || inactive_codes.iter().any(|c| c == &property) {
            flags.inactive = true;
        } else if abstract_codes.iter().any(|c| c == &property) {
            flags.is_abstract = true;
        }
    }
    Ok(out)
}

/// Return `true` if `ancestor_code` is a (possibly indirect) ancestor of
/// `descendant_code` within the given code system.
///
/// O(1) PRIMARY KEY lookup against the precomputed `concept_closure` table.
/// Self-links are stored in the closure, so `ancestor_code == descendant_code`
/// returns `true`.
/// Resolve the local property code(s) that map to the FHIR `notSelectable`
/// concept-property URI in `system_url`'s CodeSystem definition. Tx-ecosystem
/// fixtures may rename it locally (e.g. `not-selectable` with a hyphen) so the
/// concept_expansion_flags lookup needs to know which property name(s) on this
/// CS encode the abstract flag. Always includes the canonical names as a safety
/// net for systems that didn't declare property[].
pub(super) fn abstract_property_codes(
    backend: &SqliteTerminologyBackend,
    conn: &rusqlite::Connection,
    system_url: &str,
) -> Vec<String> {
    cached_abstract_property_codes(backend, conn, system_url)
        .as_ref()
        .clone()
}

/// Same idea as [`abstract_property_codes`] but for the FHIR
/// `http://hl7.org/fhir/concept-properties#inactive` property — used by
/// $expand to populate `contains[].inactive` and by $validate-code to
/// flag inactive codes. Always includes the canonical `inactive` name.
pub(super) fn inactive_property_codes(
    backend: &SqliteTerminologyBackend,
    conn: &rusqlite::Connection,
    system_url: &str,
) -> Vec<String> {
    cached_inactive_property_codes(backend, conn, system_url)
        .as_ref()
        .clone()
}

/// The local property code(s) under which `system_url`'s CodeSystem holds the
/// standard concept property `canonical`: every declaration whose `uri` ends
/// in `#<canonical>`, and the standard code itself unless the CodeSystem
/// declares that code with the uri of another property (see
/// [`crate::backends::known_properties::local_property_codes`]).
fn cs_property_local_codes(
    conn: &rusqlite::Connection,
    system_url: &str,
    canonical: &str,
) -> Vec<String> {
    let sql = format!(
        "SELECT json_extract(resource_json, '$.property') FROM code_systems \
         WHERE url = ?1 ORDER BY {} LIMIT 1",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    let declared: Option<serde_json::Value> = conn
        .query_row(&sql, rusqlite::params![system_url], |row| {
            row.get::<_, Option<String>>(0)
        })
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok());
    crate::backends::known_properties::local_property_codes(declared.as_ref(), canonical)
}

fn check_ancestor(
    conn: &rusqlite::Connection,
    system_id: &str,
    ancestor_code: &str,
    descendant_code: &str,
) -> Result<bool, HtsError> {
    use rusqlite::OptionalExtension as _;

    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM concept_closure
             WHERE system_id = ?1 AND ancestor_code = ?2 AND descendant_code = ?3
             LIMIT 1",
            rusqlite::params![system_id, ancestor_code, descendant_code],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| HtsError::StorageError(e.to_string()))?;

    Ok(found.is_some())
}

/// Resolve a code system by URL, optional version, and optional point-in-time date.
///
/// Returns `(id, name_or_url, version)`.
///
/// Version-matching rules (mirroring tx.fhir.org behaviour exercised by the
/// tx-ecosystem `version/` test suite):
///
/// * `Some("1.x.x")` / `Some("1.x")` / `Some("1")` — partial match.  Each `x`
///   segment acts as a wildcard, so `1.x.x` matches `1.0.0`, `1.2.0`, etc.
///   The highest matching version wins.
/// * `Some("1.0.0")` — exact match required.
/// * `None` — no version pinning; the row with the highest `version` (sorted
///   descending as text) wins so callers default to the most recent revision.
///
/// When `date` is provided, only code systems whose `$.date` (from
/// `resource_json`) is ≤ the requested date are considered.
fn resolve_code_system(
    conn: &rusqlite::Connection,
    cache: &Arc<RwLock<ResolvedMetaMap>>,
    url: &str,
    version: Option<&str>,
    date: Option<&str>,
) -> Result<(String, String, Option<String>), HtsError> {
    // Fast path: when no `date` filter is active, the result depends only on
    // (url, version) and the result of fetch_versions is stable until a
    // re-import. Caching here saves a SELECT + json_extract scan on every
    // $lookup call (LK01-04 hot path).
    if date.is_none() {
        let key = (url.to_string(), version.map(|s| s.to_string()));
        if let Ok(read) = cache.read() {
            if let Some(v) = read.get(&key) {
                return Ok(v.clone());
            }
        }
        // Compute then cache.
        let resolved = resolve_code_system_uncached(conn, url, version, date)?;
        if !super::request_scope::cancelled() {
            if let Ok(mut w) = cache.write() {
                w.insert(key, resolved.clone());
            }
        }
        return Ok(resolved);
    }
    resolve_code_system_uncached(conn, url, version, date)
}

fn resolve_code_system_uncached(
    conn: &rusqlite::Connection,
    url: &str,
    version: Option<&str>,
    date: Option<&str>,
) -> Result<(String, String, Option<String>), HtsError> {
    let candidates = fetch_versions(conn, url, date)?;
    if candidates.is_empty() {
        return Err(HtsError::NotFound(format!("CodeSystem not found: {url}")));
    }

    // SNOMED CT edition URIs, edition-only URIs and bare release dates.
    if let Some(ver) = version
        && let Some(chosen) =
            crate::snomed_edition::select(&candidates, |(_, _, v)| v.as_deref(), ver)
    {
        return chosen.cloned().ok_or_else(|| {
            HtsError::NotFound(format!("CodeSystem not found: {url} (version {ver})"))
        });
    }

    let chosen = match version {
        Some(ver)
            if ver.contains(".x") || ver == "x" || super::code_system_version_is_short(ver) =>
        {
            // Project to (id, version) for the shared matcher then re-attach name.
            let id_ver: Vec<(String, Option<String>)> = candidates
                .iter()
                .map(|(id, _, v)| (id.clone(), v.clone()))
                .collect();
            let (matched_id, _) =
                crate::backends::validate_answer::select_version_match(&id_ver, ver).ok_or_else(
                    || HtsError::NotFound(format!("CodeSystem not found: {url} (version {ver})")),
                )?;
            candidates
                .into_iter()
                .find(|(id, _, _)| id == &matched_id)
                .expect("matched id was sourced from candidates")
        }
        Some(ver) if crate::backends::code_system_version_is_current(ver) => {
            candidates.into_iter().next().expect("non-empty checked")
        }
        Some(ver) => candidates
            .iter()
            .find(|(_, _, v)| v.as_deref() == Some(ver))
            .cloned()
            .ok_or_else(|| {
                HtsError::NotFound(format!("CodeSystem not found: {url} (version {ver})"))
            })?,
        None => candidates.into_iter().next().expect("non-empty checked"),
    };
    Ok(chosen)
}

/// Fetch every (id, name, version) row for `url`, best candidate first.
///
/// Ordering comes from [`crate::backends::cs_precedence_order_by`] — the single shared
/// definition of same-URL precedence, embedded verbatim so this cannot drift
/// from the Postgres resolver. See `docs/ig-publisher-compatibility.md`.
fn fetch_versions(
    conn: &rusqlite::Connection,
    url: &str,
    date: Option<&str>,
) -> Result<Vec<(String, String, Option<String>)>, HtsError> {
    let sql = format!(
        "SELECT id, COALESCE(name, url), version \
         FROM code_systems \
         WHERE url = ?1 \
           AND (?2 IS NULL OR json_extract(resource_json, '$.date') <= ?2) \
         ORDER BY {}",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| HtsError::StorageError(e.to_string()))?;

    let rows = stmt
        .query_map(rusqlite::params![url, date], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|e| HtsError::StorageError(e.to_string()))?;

    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| HtsError::StorageError(e.to_string()))
}

/// Refuses a `$subsumes` request on a code system whose hierarchy does not
/// state subsumption
/// ([`crate::backends::hierarchy::ensure_hierarchy_means_subsumption`]).
///
/// A request on a code system that was asked about before runs no statement
/// here: the code system and its `hierarchyMeaning` are both remembered.
fn ensure_subsumption_is_stated(
    conn: &rusqlite::Connection,
    resolved_cache: &Arc<RwLock<ResolvedMetaMap>>,
    meaning_cache: &Arc<RwLock<super::StringOptionMap>>,
    req: &SubsumesRequest,
) -> Result<(), HtsError> {
    let (system_id, _, _) = resolve_code_system(
        conn,
        resolved_cache,
        &req.system,
        req.version.as_deref(),
        None,
    )?;
    crate::backends::hierarchy::ensure_hierarchy_means_subsumption(
        &req.system,
        hierarchy_meaning(conn, meaning_cache, &system_id)?.as_deref(),
    )
}

/// `CodeSystem.hierarchyMeaning` of the stored code system `system_id`.
///
/// Remembered per code system until the next write: `$subsumes` asks on
/// every request, and reading it means parsing the stored resource.
fn hierarchy_meaning(
    conn: &rusqlite::Connection,
    cache: &Arc<RwLock<super::StringOptionMap>>,
    system_id: &str,
) -> Result<Option<String>, HtsError> {
    if let Ok(read) = cache.read() {
        if let Some(meaning) = read.get(system_id) {
            return Ok(meaning.clone());
        }
    }
    let meaning: Option<String> = conn
        .prepare_cached(
            "SELECT json_extract(resource_json, '$.hierarchyMeaning') FROM code_systems \
             WHERE id = ?1 AND json_valid(resource_json)",
        )
        .and_then(|mut stmt| {
            stmt.query_row([system_id], |row| row.get::<_, Option<String>>(0))
                .optional()
        })
        .map_err(|e| HtsError::StorageError(e.to_string()))?
        .flatten();
    if !super::request_scope::cancelled() {
        if let Ok(mut write) = cache.write() {
            super::bounded_cache_insert(
                &mut *write,
                system_id.to_string(),
                meaning.clone(),
                CS_URL_CACHE_MAX,
            );
        }
    }
    Ok(meaning)
}

/// Look up a concept row by `(system_id, code)`.
///
/// Returns `(concept_id, display, definition)`.
fn find_concept(
    conn: &rusqlite::Connection,
    system_id: &str,
    code: &str,
) -> Result<(i64, Option<String>, Option<String>), HtsError> {
    conn.query_row(
        "SELECT id, display, definition FROM concepts \
         WHERE system_id = ?1 AND code = ?2",
        rusqlite::params![system_id, code],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        },
    )
    .map_err(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => {
            HtsError::NotFound(format!("Concept not found: {code}"))
        }
        other => HtsError::StorageError(other.to_string()),
    })
}

/// [`find_concept`] for a code that may be written in another case than the
/// code system stores it in.
///
/// The code is looked for as written first. Only when that finds nothing and
/// the code system is not case sensitive is its stored spelling looked up
/// ([`super::code_case::stored_spelling`]). The last field is that spelling,
/// `None` when the code is stored as written.
#[allow(clippy::type_complexity)]
fn find_concept_any_case(
    conn: &rusqlite::Connection,
    system_id: &str,
    code: &str,
) -> Result<(i64, Option<String>, Option<String>, Option<String>), HtsError> {
    match find_concept(conn, system_id, code) {
        Ok((id, display, definition)) => Ok((id, display, definition, None)),
        Err(HtsError::NotFound(not_found)) => {
            match super::code_case::stored_spelling(conn, system_id, code)? {
                Some(stored) => {
                    let (id, display, definition) = find_concept(conn, system_id, &stored)?;
                    Ok((id, display, definition, Some(stored)))
                }
                None => Err(HtsError::NotFound(not_found)),
            }
        }
        Err(other) => Err(other),
    }
}

/// Fetch all properties for a concept.
fn fetch_properties(
    conn: &rusqlite::Connection,
    concept_id: i64,
) -> Result<Vec<PropertyValue>, HtsError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT property, value_type, value \
             FROM concept_properties WHERE concept_id = ?1 ORDER BY property",
        )
        .map_err(|e| HtsError::StorageError(e.to_string()))?;

    stmt.query_map(rusqlite::params![concept_id], |row| {
        Ok(PropertyValue {
            code: row.get(0)?,
            value_type: row.get(1)?,
            value: row.get(2)?,
            description: None,
        })
    })
    .map_err(|e| HtsError::StorageError(e.to_string()))?
    .map(|r| r.map_err(|e| HtsError::StorageError(e.to_string())))
    .collect()
}

/// Synthesise hierarchy- and status-derived properties for `$lookup`.
///
/// FHIR defines several "well-known" concept properties whose values are not
/// stored in `concept_properties` directly but are inferred from other tables:
///
/// - `parent` / `child` — derived from `concept_hierarchy`. Each row carries
///   the parent/child code in `value` and the parent/child display in
///   `description`.
/// - `inactive` — boolean derived from a `status` property in the inactive
///   set (retired/deprecated/withdrawn/inactive). Skipped when the concept
///   already has an explicitly-stored `inactive` property to avoid duplicates.
///
/// Returned properties carry `description` populated from the related
/// concept's display so the response includes human-readable context.
fn fetch_synthesised_properties(
    conn: &rusqlite::Connection,
    system_id: &str,
    code: &str,
    stored: &[PropertyValue],
    requested: &RequestedProperties<'_>,
) -> Result<Vec<PropertyValue>, HtsError> {
    let parents = requested.wants("parent");
    let children = requested.wants("child");
    let inactive = requested.wants("inactive") && !stored.iter().any(|p| p.code == "inactive");
    if !(parents || children || inactive) {
        return Ok(Vec::new());
    }

    // Folded into a single round-trip via UNION ALL so the caller pays for
    // ONE prepared statement instead of three (plus the spawn_blocking we
    // already amortise for the whole `lookup`). Each branch tags its rows
    // with a discriminator (`kind`) so the Rust side can route them into
    // the right PropertyValue shape.
    //
    // Branches:
    //   'parent'   — every (parent_code, display) edge above `code`
    //   'child'    — the first (child_code, display) edges below `code`, by
    //                code; see `RequestedProperties::bound_children`
    //   'inactive' — single row with value '1' when the status property is in
    //                the FHIR inactive set, '0' otherwise. Not read when the
    //                concept already carries an explicit `inactive` property.
    // A branch nobody asked for is switched off by its flag parameter.
    let stored_parent_codes: std::collections::HashSet<&str> = stored
        .iter()
        .filter(|p| p.code == "parent")
        .map(|p| p.value.as_str())
        .collect();
    // A code system that states its hierarchy in `child` properties has
    // those stored too.
    let stored_child_codes: std::collections::HashSet<&str> = stored
        .iter()
        .filter(|p| p.code == "child")
        .map(|p| p.value.as_str())
        .collect();

    // Encode kind as an integer sort key (1=parent, 2=child, 3=inactive) so a
    // single outer ORDER BY produces parent → child → inactive without needing
    // per-branch ORDER BY (SQLite forbids those inside UNION ALL). Within each
    // group the secondary `code` sort matches the pre-fold response order
    // (`ORDER BY h.parent_code` / `ORDER BY h.child_code`) so any
    // tx-ecosystem fixture that compares response shape stays stable.
    const COMBINED_SQL: &str = "
        SELECT 1 AS kind_ord, 'parent' AS kind, h.parent_code AS code, c.display AS display, NULL AS bool_val
        FROM concept_hierarchy h
        LEFT JOIN concepts c
               ON c.system_id = h.system_id AND c.code = h.parent_code
        WHERE ?3 AND h.system_id = ?1 AND h.child_code = ?2
        UNION ALL
        SELECT * FROM (
            SELECT 2 AS kind_ord, 'child' AS kind, h.child_code AS code, c.display AS display, NULL AS bool_val
            FROM concept_hierarchy h
            LEFT JOIN concepts c
                   ON c.system_id = h.system_id AND c.code = h.child_code
            WHERE ?4 AND h.system_id = ?1 AND h.parent_code = ?2
            ORDER BY h.child_code
            LIMIT ?6
        )
        UNION ALL
        SELECT 3 AS kind_ord, 'inactive' AS kind, NULL AS code, NULL AS display,
               CASE WHEN EXISTS (
                   SELECT 1 FROM concept_properties cp
                   JOIN concepts c2 ON c2.id = cp.concept_id
                   WHERE c2.system_id = ?1
                     AND c2.code = ?2
                     AND cp.property = 'status'
                     AND cp.value IN ('retired', 'deprecated', 'withdrawn', 'inactive')
               ) THEN 1 ELSE 0 END AS bool_val
        WHERE ?5
        ORDER BY kind_ord, code";

    let child_limit = crate::backends::MAX_LOOKUP_CHILDREN + 1;
    let params = rusqlite::params![system_id, code, parents, children, inactive, child_limit];
    let mut stmt = conn
        .prepare_cached(COMBINED_SQL)
        .map_err(|e| HtsError::StorageError(e.to_string()))?;
    let rows = stmt
        .query_map(params, |row| {
            // Column 0 is `kind_ord` (sort key); skip it. Columns 1..4 are
            // (kind, code, display, bool_val).
            Ok((
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ))
        })
        .map_err(|e| HtsError::StorageError(e.to_string()))?;

    let mut out: Vec<PropertyValue> = Vec::new();
    let mut child_props: Vec<PropertyValue> = Vec::new();
    let mut status = None;
    for r in rows {
        let (kind, value_code, display, bool_val) =
            r.map_err(|e| HtsError::StorageError(e.to_string()))?;
        match kind.as_str() {
            "parent" => {
                if let Some(parent_code) = value_code {
                    if stored_parent_codes.contains(parent_code.as_str()) {
                        continue;
                    }
                    out.push(PropertyValue {
                        code: "parent".into(),
                        value_type: "code".into(),
                        value: parent_code,
                        description: display,
                    });
                }
            }
            "child" => {
                if let Some(child_code) = value_code {
                    if stored_child_codes.contains(child_code.as_str()) {
                        continue;
                    }
                    child_props.push(PropertyValue {
                        code: "child".into(),
                        value_type: "code".into(),
                        value: child_code,
                        description: display,
                    });
                }
            }
            "inactive" => {
                let inactive = bool_val.unwrap_or(0) != 0;
                status = Some(PropertyValue {
                    code: "inactive".into(),
                    value_type: "boolean".into(),
                    value: inactive.to_string(),
                    description: None,
                });
            }
            _ => {}
        }
    }

    requested.bound_children(&mut child_props)?;
    out.extend(child_props);
    out.extend(status);
    Ok(out)
}

/// `(code, language, value)` rows of the parents and children of a concept, by
/// code.
type RelatedDesignations = std::collections::HashMap<String, Vec<(String, Option<String>, String)>>;

/// The language-tagged designations of the parents and children of `code`, as
/// `(code, language, value)` in stored order. Of the children, only the ones a
/// `$lookup` lists; see `RequestedProperties::bound_children`.
fn fetch_related_designations(
    conn: &rusqlite::Connection,
    system_id: &str,
    code: &str,
) -> Result<RelatedDesignations, HtsError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT c.code, d.language, d.value
             FROM concepts c
             JOIN concept_designations d ON d.concept_id = c.id
             WHERE c.system_id = ?1
               AND d.language IS NOT NULL
               AND c.code IN (
                   SELECT parent_code FROM concept_hierarchy
                   WHERE system_id = ?1 AND child_code = ?2
                   UNION
                   SELECT child_code FROM (
                       SELECT child_code FROM concept_hierarchy
                       WHERE system_id = ?1 AND parent_code = ?2
                       ORDER BY child_code
                       LIMIT ?3) AS listed)
             ORDER BY d.id",
        )
        .map_err(|e| HtsError::StorageError(e.to_string()))?;
    let rows = stmt
        .query_map(
            rusqlite::params![system_id, code, crate::backends::MAX_LOOKUP_CHILDREN],
            |row| Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|e| HtsError::StorageError(e.to_string()))?;
    let mut by_code = RelatedDesignations::new();
    for row in rows {
        let row = row.map_err(|e| HtsError::StorageError(e.to_string()))?;
        by_code.entry(row.0.clone()).or_default().push(row);
    }
    Ok(by_code)
}

/// Fetch all designations for a concept.
fn fetch_designations(
    conn: &rusqlite::Connection,
    concept_id: i64,
) -> Result<Vec<DesignationValue>, HtsError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT language, use_system, use_code, value \
             FROM concept_designations WHERE concept_id = ?1",
        )
        .map_err(|e| HtsError::StorageError(e.to_string()))?;

    stmt.query_map(rusqlite::params![concept_id], |row| {
        Ok(DesignationValue {
            language: row.get(0)?,
            use_system: row.get(1)?,
            use_code: row.get(2)?,
            value: row.get(3)?,
            source: None,
        })
    })
    .map_err(|e| HtsError::StorageError(e.to_string()))?
    .map(|r| r.map_err(|e| HtsError::StorageError(e.to_string())))
    .collect()
}

/// Designations for `code` matching `lang` (BCP-47-aware, see
/// [`crate::language::lang_matches`]) from stored versions of the canonical
/// `url` *other than* `exclude_system_id`, taken from the newest such version
/// that has any (insertion order within that version is preserved so
/// preferred terms stay first).
fn fetch_designations_cross_version(
    conn: &rusqlite::Connection,
    url: &str,
    code: &str,
    exclude_system_id: &str,
    lang: &str,
) -> Result<Vec<DesignationValue>, HtsError> {
    // Ranked by the same precedence as the primary resolver, so the "next best
    // other row" we fall back to is the one the server would have picked had the
    // resolved row not existed — not merely the highest version string.
    let sql = format!(
        "SELECT cd.language, cd.use_system, cd.use_code, cd.value, COALESCE(s.version, '') \
         FROM concept_designations cd \
         JOIN concepts c ON c.id = cd.concept_id \
         JOIN code_systems s ON s.id = c.system_id \
         WHERE s.url = ?1 AND c.code = ?2 AND s.id <> ?3 \
         ORDER BY {}, cd.id",
        crate::backends::cs_precedence_order_by("s")
    );
    let mut stmt = conn
        .prepare_cached(&sql)
        .map_err(|e| HtsError::StorageError(e.to_string()))?;

    let rows: Vec<(DesignationValue, String)> = stmt
        .query_map(rusqlite::params![url, code, exclude_system_id], |row| {
            Ok((
                DesignationValue {
                    language: row.get(0)?,
                    use_system: row.get(1)?,
                    use_code: row.get(2)?,
                    value: row.get(3)?,
                    source: None,
                },
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(|e| HtsError::StorageError(e.to_string()))?
        .collect::<Result<_, _>>()
        .map_err(|e| HtsError::StorageError(e.to_string()))?;

    // Language matching happens here rather than in SQL so the RFC 4647
    // fallback rules (`de-DE` → `de`, `de` → `de-CH`) apply.
    let lang_ok = |d: &DesignationValue| {
        d.language
            .as_deref()
            .is_some_and(|l| crate::language::lang_matches(lang, l))
    };
    let newest = match rows.iter().find(|(d, _)| lang_ok(d)) {
        Some((_, v)) => v.clone(),
        None => return Ok(Vec::new()),
    };
    Ok(rows
        .into_iter()
        .filter(|(d, v)| *v == newest && lang_ok(d))
        .map(|(d, _)| d)
        .collect())
}

/// Build a minimal synthetic FHIR resource JSON when `resource_json` is absent.
///
/// Used as a fallback for resources that pre-date the `resource_json` column.
pub(super) fn build_synthetic_resource(
    resource_type: &str,
    id: &str,
    url: &str,
    version: Option<&str>,
    name: Option<&str>,
    title: Option<&str>,
    status: &str,
) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "resourceType": resource_type,
        "id": id,
        "url": url,
        "status": status,
    });
    if let Some(v) = version {
        obj["version"] = v.into();
    }
    if let Some(n) = name {
        obj["name"] = n.into();
    }
    if let Some(t) = title {
        obj["title"] = t.into();
    }
    obj
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::sqlite::SqliteTerminologyBackend;
    use crate::traits::CodeSystemOperations;

    fn backend() -> SqliteTerminologyBackend {
        SqliteTerminologyBackend::in_memory().expect("in-memory DB should initialise")
    }

    fn ctx() -> TenantContext {
        TenantContext::system()
    }

    /// Insert a code system plus one concept with two properties and one designation.
    fn seed(b: &SqliteTerminologyBackend) {
        let conn = b.pool().get().unwrap();
        conn.execute_batch(
            "INSERT INTO code_systems (id, url, version, name, status, content, created_at, updated_at)
             VALUES ('cs1', 'http://example.org/cs', '1.0', 'Example CS', 'active', 'complete',
                     '2024-01-01', '2024-01-01');

             INSERT INTO concepts (id, system_id, code, display, definition)
             VALUES (1, 'cs1', 'ABC', 'Alpha Beta Charlie', 'The definition');

             INSERT INTO concept_properties (concept_id, property, value_type, value)
             VALUES (1, 'parent', 'code', 'ROOT'),
                    (1, 'inactive', 'boolean', 'false');

             INSERT INTO concept_designations (concept_id, language, use_system, use_code, value)
             VALUES (1, 'fr', NULL, NULL, 'Alpha Bêta Charlie');",
        )
        .unwrap();
    }

    // ── $lookup ────────────────────────────────────────────────────────────────

    /// `$lookup` lists the first children of a concept with too many of them,
    /// unless the request names `child`, and reads none for other properties.
    #[tokio::test]
    async fn lookup_reads_children_only_when_asked_and_only_so_many() {
        use crate::backends::MAX_LOOKUP_CHILDREN;
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        backend
            .pool()
            .get()
            .unwrap()
            .execute_batch(&format!(
                "INSERT INTO code_systems (id, url, status, content, created_at, updated_at)
                 VALUES ('wide', 'http://x/wide', 'active', 'complete', '', '');
                 INSERT INTO concepts (system_id, code)
                 VALUES ('wide', 'top'), ('wide', 'full'), ('wide', 'over');
                 WITH RECURSIVE n(i) AS
                     (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < {MAX_LOOKUP_CHILDREN})
                 INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
                 SELECT 'wide', 'over', 'c' || i FROM n
                 UNION ALL SELECT 'wide', 'full', 'c' || i FROM n WHERE i > 0
                 UNION ALL SELECT 'wide', 'top', 'over';"
            ))
            .unwrap();
        let lookup = async |code: &str, properties: &[&str]| {
            let req = LookupRequest {
                system: "http://x/wide".into(),
                code: code.into(),
                properties: properties.iter().map(|p| p.to_string()).collect(),
                ..Default::default()
            };
            backend.lookup(&TenantContext::system(), req).await
        };
        let children = |answer: &LookupResponse| {
            let children = answer.properties.iter().filter(|p| p.code == "child");
            children.count()
        };

        let named = lookup("full", &["child"]).await.unwrap();
        assert_eq!(children(&named), MAX_LOOKUP_CHILDREN);
        let named = lookup("over", &["child"]).await;
        assert!(matches!(named, Err(HtsError::TooCostly(_))), "{named:?}");
        let every = lookup("over", &[]).await.unwrap();
        assert_eq!(children(&every), MAX_LOOKUP_CHILDREN);
        let first_and_last = (&every.properties[0], every.properties.last().unwrap());
        assert_eq!(first_and_last.0.code, "parent");
        assert_eq!(first_and_last.1.code, "inactive");

        let parents = lookup("over", &["parent"]).await.unwrap();
        let codes: Vec<_> = parents.properties.iter().map(|p| p.code.as_str()).collect();
        assert_eq!(codes, ["parent"]);
    }

    #[tokio::test]
    async fn lookup_returns_display_and_properties() {
        let b = backend();
        seed(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/cs".into(),
                    code: "ABC".into(),
                    properties: vec![],
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.name, "Example CS");
        assert_eq!(resp.version, Some("1.0".into()));
        assert_eq!(resp.display, Some("Alpha Beta Charlie".into()));
        assert_eq!(resp.properties.len(), 2);
        assert_eq!(resp.designations.len(), 1);
        assert_eq!(resp.designations[0].language, Some("fr".into()));
    }

    #[tokio::test]
    async fn lookup_property_filter() {
        let b = backend();
        seed(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/cs".into(),
                    code: "ABC".into(),
                    properties: vec!["parent".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.properties.len(), 1);
        assert_eq!(resp.properties[0].code, "parent");
        assert_eq!(resp.properties[0].value, "ROOT");
    }

    #[tokio::test]
    async fn lookup_unknown_code_returns_not_found() {
        let b = backend();
        seed(&b);

        let err = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/cs".into(),
                    code: "NOPE".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();

        assert!(matches!(err, HtsError::NotFound(_)));
    }

    #[tokio::test]
    async fn lookup_unknown_system_returns_not_found() {
        let b = backend();
        seed(&b);

        let err = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://other.org/cs".into(),
                    code: "ABC".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();

        assert!(matches!(err, HtsError::NotFound(_)));
    }

    #[tokio::test]
    async fn lookup_expression_returns_not_supported() {
        let b = backend();

        let err = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/cs".into(),
                    code: "ABC".into(),
                    expression: Some("128045006:{363698007=56459004}".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();

        assert!(matches!(err, HtsError::NotSupported(_)));
    }

    // ── $validate-code ─────────────────────────────────────────────────────────

    #[tokio::test]
    async fn validate_code_valid_code() {
        let b = backend();
        seed(&b);

        let resp = b
            .validate_code(
                &ctx(),
                ValidateCodeRequest {
                    system: Some("http://example.org/cs".into()),
                    code: "ABC".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert!(resp.result);
        assert_eq!(resp.display, Some("Alpha Beta Charlie".into()));
        assert!(resp.message.is_none());
    }

    fn seed_snomed_current_stub(b: &SqliteTerminologyBackend) {
        let conn = b.pool().get().unwrap();
        conn.execute_batch(
            "INSERT INTO code_systems
                 (id, url, version, name, status, content, created_at, updated_at)
             VALUES ('snomed-current-stub', 'http://snomed.info/sct', 'current',
                     'SNOMED CT', 'active', 'not-present', '2024-01-01', '2024-01-01'),
                    ('snomed-ed', 'http://snomed.info/sct', '20260501', 'SNOMED CT',
                     'active', 'complete', '2024-01-01', '2024-01-01');

             INSERT INTO concepts (id, system_id, code, display)
             VALUES (300, 'snomed-ed', '394659003', 'Acute coronary syndrome');",
        )
        .unwrap();
    }

    #[tokio::test]
    async fn validate_code_version_current_resolves_loaded_edition() {
        let b = backend();
        seed_snomed_current_stub(&b);

        let resp = b
            .validate_code(
                &ctx(),
                ValidateCodeRequest {
                    system: Some("http://snomed.info/sct".into()),
                    code: "394659003".into(),
                    version: Some("current".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert!(
            resp.result,
            "expected ACS code to validate with version=current"
        );
        assert_eq!(resp.display.as_deref(), Some("Acute coronary syndrome"));
        assert_eq!(resp.cs_version.as_deref(), Some("20260501"));
    }

    #[tokio::test]
    async fn validate_code_unknown_code_returns_false() {
        let b = backend();
        seed(&b);

        let resp = b
            .validate_code(
                &ctx(),
                ValidateCodeRequest {
                    system: Some("http://example.org/cs".into()),
                    code: "NOPE".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert!(!resp.result);
        assert!(resp.message.is_some());
    }

    #[tokio::test]
    async fn validate_code_unknown_system_returns_false() {
        let b = backend();
        seed(&b);

        let resp = b
            .validate_code(
                &ctx(),
                ValidateCodeRequest {
                    system: Some("http://unknown.org/cs".into()),
                    code: "ABC".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert!(!resp.result);
    }

    #[tokio::test]
    async fn validate_code_display_match() {
        let b = backend();
        seed(&b);

        let resp = b
            .validate_code(
                &ctx(),
                ValidateCodeRequest {
                    system: Some("http://example.org/cs".into()),
                    code: "ABC".into(),
                    display: Some("Alpha Beta Charlie".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert!(resp.result);
        assert!(resp.message.is_none(), "no mismatch expected");
    }

    #[tokio::test]
    async fn validate_code_display_mismatch_returns_false_with_message() {
        let b = backend();
        seed(&b);

        let resp = b
            .validate_code(
                &ctx(),
                ValidateCodeRequest {
                    system: Some("http://example.org/cs".into()),
                    code: "ABC".into(),
                    display: Some("Wrong Display".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert!(
            !resp.result,
            "display mismatch makes result=false per FHIR spec"
        );
        assert!(
            resp.message.is_some(),
            "display mismatch should produce a message"
        );
    }

    #[tokio::test]
    async fn validate_code_missing_system_returns_error() {
        let b = backend();

        let err = b
            .validate_code(
                &ctx(),
                ValidateCodeRequest {
                    code: "ABC".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();

        assert!(matches!(err, HtsError::InvalidRequest(_)));
    }

    // ── $subsumes ──────────────────────────────────────────────────────────────

    /// Seed a three-level hierarchy:  A → B → C
    ///
    /// Direct edges only — the recursive CTE in `check_ancestor` must
    /// infer the transitive link A → C at query time.
    fn seed_hierarchy(b: &SqliteTerminologyBackend) {
        let conn = b.pool().get().unwrap();
        conn.execute_batch(
            "INSERT INTO code_systems (id, url, version, name, status, content, created_at, updated_at)
             VALUES ('cs2', 'http://example.org/hier', '1.0', 'Hierarchy CS', 'active', 'complete',
                     '2024-01-01', '2024-01-01');

             INSERT INTO concepts (id, system_id, code, display)
             VALUES (10, 'cs2', 'A', 'Concept A'),
                    (11, 'cs2', 'B', 'Concept B'),
                    (12, 'cs2', 'C', 'Concept C'),
                    (13, 'cs2', 'D', 'Concept D');

             -- Direct edges: A is parent of B; B is parent of C.
             -- D is a sibling with no relationship to A/B/C.
             INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
             VALUES ('cs2', 'A', 'B'),
                    ('cs2', 'B', 'C');",
        )
        .unwrap();
        crate::backends::sqlite::schema::build_concept_closure(&conn, "cs2").unwrap();
    }

    fn req(code_a: &str, code_b: &str) -> SubsumesRequest {
        SubsumesRequest {
            system: "http://example.org/hier".into(),
            version: None,
            code_a: code_a.into(),
            code_b: code_b.into(),
        }
    }

    #[tokio::test]
    async fn subsumes_equivalent_same_code() {
        let b = backend();
        seed_hierarchy(&b);

        let resp = b.subsumes(&ctx(), req("A", "A")).await.unwrap();
        assert_eq!(resp.outcome, SubsumptionOutcome::Equivalent);
    }

    #[tokio::test]
    async fn subsumes_direct_parent_child() {
        let b = backend();
        seed_hierarchy(&b);

        // A is the direct parent of B → A subsumes B.
        let resp = b.subsumes(&ctx(), req("A", "B")).await.unwrap();
        assert_eq!(resp.outcome, SubsumptionOutcome::Subsumes);
    }

    #[tokio::test]
    async fn subsumes_transitive_ancestor() {
        let b = backend();
        seed_hierarchy(&b);

        // A → B → C: A is an indirect ancestor of C.
        let resp = b.subsumes(&ctx(), req("A", "C")).await.unwrap();
        assert_eq!(resp.outcome, SubsumptionOutcome::Subsumes);
    }

    #[tokio::test]
    async fn subsumes_subsumed_by_direct() {
        let b = backend();
        seed_hierarchy(&b);

        // B is a direct child of A → B is subsumed-by A.
        let resp = b.subsumes(&ctx(), req("B", "A")).await.unwrap();
        assert_eq!(resp.outcome, SubsumptionOutcome::SubsumedBy);
    }

    #[tokio::test]
    async fn subsumes_subsumed_by_transitive() {
        let b = backend();
        seed_hierarchy(&b);

        // C → B → A: C is a transitive descendant of A.
        let resp = b.subsumes(&ctx(), req("C", "A")).await.unwrap();
        assert_eq!(resp.outcome, SubsumptionOutcome::SubsumedBy);
    }

    #[tokio::test]
    async fn subsumes_not_subsumed_unrelated() {
        let b = backend();
        seed_hierarchy(&b);

        // D has no relationship to A.
        let resp = b.subsumes(&ctx(), req("A", "D")).await.unwrap();
        assert_eq!(resp.outcome, SubsumptionOutcome::NotSubsumed);
    }

    #[tokio::test]
    async fn subsumes_not_subsumed_siblings() {
        let b = backend();
        seed_hierarchy(&b);

        // B and D share no hierarchy.
        let resp = b.subsumes(&ctx(), req("B", "D")).await.unwrap();
        assert_eq!(resp.outcome, SubsumptionOutcome::NotSubsumed);
    }

    #[tokio::test]
    async fn subsumes_unknown_system_returns_not_found() {
        let b = backend();

        let err = b
            .subsumes(
                &ctx(),
                SubsumesRequest {
                    system: "http://unknown.org/cs".into(),
                    version: None,
                    code_a: "A".into(),
                    code_b: "B".into(),
                },
            )
            .await
            .unwrap_err();

        assert!(matches!(err, HtsError::NotFound(_)));
    }

    #[tokio::test]
    async fn subsumes_unknown_code_a_returns_not_found() {
        let b = backend();
        seed_hierarchy(&b);

        let err = b
            .subsumes(
                &ctx(),
                SubsumesRequest {
                    system: "http://example.org/hier".into(),
                    version: None,
                    code_a: "NOPE".into(),
                    code_b: "A".into(),
                },
            )
            .await
            .unwrap_err();

        assert!(matches!(err, HtsError::NotFound(_)));
    }

    #[tokio::test]
    async fn subsumes_unknown_code_b_returns_not_found() {
        let b = backend();
        seed_hierarchy(&b);

        let err = b
            .subsumes(
                &ctx(),
                SubsumesRequest {
                    system: "http://example.org/hier".into(),
                    version: None,
                    code_a: "A".into(),
                    code_b: "NOPE".into(),
                },
            )
            .await
            .unwrap_err();

        assert!(matches!(err, HtsError::NotFound(_)));
    }

    // ── date parameter (point-in-time filtering) ───────────────────────────────

    /// Seed a code system whose `resource_json` contains a `date` field.
    fn seed_with_date(b: &SqliteTerminologyBackend, cs_date: &str) {
        let conn = b.pool().get().unwrap();
        let resource_json = serde_json::json!({
            "resourceType": "CodeSystem",
            "id": "cs-dated",
            "url": "http://example.org/cs-dated",
            "name": "DatedCS",
            "status": "active",
            "date": cs_date
        })
        .to_string();
        conn.execute_batch(&format!(
            "INSERT INTO code_systems
                 (id, url, version, name, status, content, resource_json, created_at, updated_at)
             VALUES ('cs-dated', 'http://example.org/cs-dated', NULL, 'DatedCS',
                     'active', 'complete', '{resource_json}', '2024-01-01', '2024-01-01');
             INSERT INTO concepts (id, system_id, code, display)
             VALUES (99, 'cs-dated', 'TEST', 'Test Concept');",
        ))
        .unwrap();
    }

    #[tokio::test]
    async fn lookup_date_after_cs_date_succeeds() {
        let b = backend();
        seed_with_date(&b, "2024-06-01");

        // Request date is after the CS date → code system is in scope.
        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/cs-dated".into(),
                    code: "TEST".into(),
                    date: Some("2024-12-31".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.display, Some("Test Concept".into()));
    }

    #[tokio::test]
    async fn lookup_date_before_cs_date_returns_not_found() {
        let b = backend();
        seed_with_date(&b, "2024-06-01");

        // Request date is before the CS date → code system excluded.
        let err = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/cs-dated".into(),
                    code: "TEST".into(),
                    date: Some("2024-01-01".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();

        assert!(matches!(err, HtsError::NotFound(_)));
    }

    #[tokio::test]
    async fn lookup_without_date_ignores_cs_date_field() {
        let b = backend();
        seed_with_date(&b, "2024-06-01");

        // No date param → date filter is NULL → all code systems match.
        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/cs-dated".into(),
                    code: "TEST".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.display, Some("Test Concept".into()));
    }

    // ── Phase 10: displayLanguage filtering ───────────────────────────────────

    fn seed_multilang(b: &SqliteTerminologyBackend) {
        let conn = b.pool().get().unwrap();
        conn.execute_batch(
            "INSERT INTO code_systems
                 (id, url, version, name, status, content, created_at, updated_at)
             VALUES ('cs-ml', 'http://example.org/cs-ml', '1.0', 'Multilang CS',
                     'active', 'complete', '2024-01-01', '2024-01-01');

             INSERT INTO concepts (id, system_id, code, display)
             VALUES (100, 'cs-ml', 'TERM', 'Term (English default)');

             INSERT INTO concept_designations (concept_id, language, use_system, use_code, value)
             VALUES (100, 'en', NULL, NULL, 'Term in English'),
                    (100, 'fr', NULL, NULL, 'Terme en français'),
                    (100, 'de', NULL, NULL, 'Begriff auf Deutsch');",
        )
        .unwrap();
    }

    /// Three coexisting versions of one canonical URL: the newest (20260601)
    /// has only English content; the two older ones carry German designations.
    fn seed_multiversion(b: &SqliteTerminologyBackend) {
        let conn = b.pool().get().unwrap();
        conn.execute_batch(
            "INSERT INTO code_systems
                 (id, url, version, name, status, content, created_at, updated_at)
             VALUES ('cs-v2', 'http://example.org/cs-mv', '20260601', 'MV CS',
                     'active', 'complete', '2024-01-01', '2024-01-01'),
                    ('cs-v1', 'http://example.org/cs-mv', '20260515', 'MV CS',
                     'active', 'complete', '2024-01-01', '2024-01-01'),
                    ('cs-v0', 'http://example.org/cs-mv', '20240101', 'MV CS',
                     'active', 'complete', '2024-01-01', '2024-01-01');

             INSERT INTO concepts (id, system_id, code, display)
             VALUES (200, 'cs-v2', 'C1', 'Color (newest)'),
                    (201, 'cs-v1', 'C1', 'Color (edition)'),
                    (202, 'cs-v0', 'C1', 'Color (oldest)');

             INSERT INTO concept_designations (concept_id, language, use_system, use_code, value)
             VALUES (200, 'en', NULL, NULL, 'Hue'),
                    (201, 'de', NULL, NULL, 'Farbe'),
                    (201, 'de', NULL, NULL, 'Färbung'),
                    (202, 'de', NULL, NULL, 'Alte Farbe');",
        )
        .unwrap();
    }

    #[tokio::test]
    async fn lookup_display_language_falls_back_to_newest_other_version() {
        let b = backend();
        seed_multiversion(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/cs-mv".into(),
                    code: "C1".into(),
                    display_language: Some("de".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // German comes from 20260515 (the newest version that has it) —
        // both its designations in insertion order, nothing from 20240101.
        assert_eq!(resp.display.as_deref(), Some("Farbe"));
        assert_eq!(resp.version.as_deref(), Some("20260601"));
        assert_eq!(resp.designations.len(), 2);
        assert_eq!(resp.designations[0].value, "Farbe");
        assert_eq!(resp.designations[1].value, "Färbung");
    }

    #[tokio::test]
    async fn lookup_pinned_version_does_not_fall_back() {
        let b = backend();
        seed_multiversion(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/cs-mv".into(),
                    code: "C1".into(),
                    version: Some("20260601".into()),
                    display_language: Some("de".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Explicit version pin is respected strictly: no German available.
        assert_eq!(resp.display.as_deref(), Some("Color (newest)"));
        assert!(resp.designations.is_empty());
    }

    #[tokio::test]
    async fn lookup_no_fallback_when_resolved_version_has_language() {
        let b = backend();
        seed_multiversion(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/cs-mv".into(),
                    code: "C1".into(),
                    display_language: Some("en".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // English exists in the resolved newest version — served from there.
        assert_eq!(resp.display.as_deref(), Some("Hue"));
        assert_eq!(resp.designations.len(), 1);
    }

    #[tokio::test]
    async fn lookup_display_language_filters_designations() {
        let b = backend();
        seed_multilang(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/cs-ml".into(),
                    code: "TERM".into(),
                    display_language: Some("fr".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Only the French designation should be returned.
        assert_eq!(resp.designations.len(), 1);
        assert_eq!(resp.designations[0].language.as_deref(), Some("fr"));
        assert_eq!(resp.designations[0].value, "Terme en français");
    }

    #[tokio::test]
    async fn lookup_display_language_overrides_default_display() {
        let b = backend();
        seed_multilang(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/cs-ml".into(),
                    code: "TERM".into(),
                    display_language: Some("fr".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Display should be the French designation value, not the default English display.
        assert_eq!(resp.display, Some("Terme en français".into()));
    }

    #[tokio::test]
    async fn lookup_display_language_no_match_returns_empty_designations() {
        let b = backend();
        seed_multilang(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/cs-ml".into(),
                    code: "TERM".into(),
                    display_language: Some("zh".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // No Chinese designations — filtered list is empty.
        assert!(resp.designations.is_empty());
        // Display falls back to concept default.
        assert_eq!(resp.display, Some("Term (English default)".into()));
    }

    // ── Multi-version resolution ──────────────────────────────────────────────

    /// Insert two versions of the same canonical URL with different concept
    /// displays so we can assert which version got picked.
    fn seed_two_versions(b: &SqliteTerminologyBackend) {
        let conn = b.pool().get().unwrap();
        conn.execute_batch(
            "INSERT INTO code_systems
                 (id, url, version, name, status, content, created_at, updated_at)
             VALUES ('mv|1.0.0', 'http://example.org/mv', '1.0.0', 'MV',
                     'active', 'complete', '2024-01-01', '2024-01-01'),
                    ('mv|1.2.0', 'http://example.org/mv', '1.2.0', 'MV',
                     'active', 'complete', '2024-01-02', '2024-01-02');

             INSERT INTO concepts (id, system_id, code, display)
             VALUES (300, 'mv|1.0.0', 'code1', 'Display 1 (1.0)'),
                    (301, 'mv|1.2.0', 'code1', 'Display 1 (1.2)');",
        )
        .unwrap();
    }

    #[tokio::test]
    async fn lookup_without_version_picks_latest() {
        let b = backend();
        seed_two_versions(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/mv".into(),
                    code: "code1".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.version.as_deref(), Some("1.2.0"));
        assert_eq!(resp.display.as_deref(), Some("Display 1 (1.2)"));
    }

    #[tokio::test]
    async fn lookup_with_exact_version_targets_that_row() {
        let b = backend();
        seed_two_versions(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/mv".into(),
                    code: "code1".into(),
                    version: Some("1.0.0".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.version.as_deref(), Some("1.0.0"));
        assert_eq!(resp.display.as_deref(), Some("Display 1 (1.0)"));
    }

    #[tokio::test]
    async fn lookup_with_partial_wildcard_picks_highest_match() {
        let b = backend();
        seed_two_versions(&b);

        // `1.x.x` matches both 1.0.0 and 1.2.0; the higher one wins.
        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/mv".into(),
                    code: "code1".into(),
                    version: Some("1.x.x".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.version.as_deref(), Some("1.2.0"));
    }

    #[tokio::test]
    async fn lookup_with_short_version_prefix_matches_any_in_family() {
        let b = backend();
        seed_two_versions(&b);

        // Bare numeric prefix `1` should match any 1.x.x version.
        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/mv".into(),
                    code: "code1".into(),
                    version: Some("1".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(resp.version.as_deref(), Some("1.2.0"));
    }

    #[tokio::test]
    async fn lookup_with_unknown_version_returns_not_found() {
        let b = backend();
        seed_two_versions(&b);

        let err = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/mv".into(),
                    code: "code1".into(),
                    version: Some("9.9.9".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, HtsError::NotFound(_)));
    }

    #[tokio::test]
    async fn lookup_without_display_language_returns_all_designations() {
        let b = backend();
        seed_multilang(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/cs-ml".into(),
                    code: "TERM".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // All three designations returned when no filter is applied.
        assert_eq!(resp.designations.len(), 3);
        // Default display is unchanged.
        assert_eq!(resp.display, Some("Term (English default)".into()));
    }

    // ── Synthesised properties (parent / child / inactive / definition) ───────

    /// Seed a three-concept hierarchy used by the synthesis tests below.
    ///
    ///     PARENT
    ///       └── MIDDLE  (status=retired → inactive)
    ///             ├── CHILD_A
    ///             └── CHILD_B
    fn seed_synth(b: &SqliteTerminologyBackend) {
        let conn = b.pool().get().unwrap();
        conn.execute_batch(
            "INSERT INTO code_systems
                 (id, url, version, name, status, content, created_at, updated_at)
             VALUES ('cs-syn', 'http://example.org/syn', '1.0', 'Synth CS',
                     'active', 'complete', '2024-01-01', '2024-01-01');

             INSERT INTO concepts (id, system_id, code, display, definition)
             VALUES (200, 'cs-syn', 'PARENT',  'Parent display', NULL),
                    (201, 'cs-syn', 'MIDDLE',  'Middle display', 'Middle defn'),
                    (202, 'cs-syn', 'CHILD_A', 'Child A display', NULL),
                    (203, 'cs-syn', 'CHILD_B', 'Child B display', NULL);

             INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
             VALUES ('cs-syn', 'PARENT', 'MIDDLE'),
                    ('cs-syn', 'MIDDLE', 'CHILD_A'),
                    ('cs-syn', 'MIDDLE', 'CHILD_B');

             INSERT INTO concept_properties (concept_id, property, value_type, value)
             VALUES (201, 'status', 'code', 'retired');",
        )
        .unwrap();
    }

    #[tokio::test]
    async fn lookup_synthesises_parent_and_child_properties() {
        let b = backend();
        seed_synth(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/syn".into(),
                    code: "MIDDLE".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let parents: Vec<_> = resp
            .properties
            .iter()
            .filter(|p| p.code == "parent")
            .collect();
        assert_eq!(parents.len(), 1);
        assert_eq!(parents[0].value, "PARENT");
        assert_eq!(parents[0].description.as_deref(), Some("Parent display"));

        let children: Vec<_> = resp
            .properties
            .iter()
            .filter(|p| p.code == "child")
            .collect();
        assert_eq!(children.len(), 2);
        // Children are ORDER BY child_code → CHILD_A then CHILD_B.
        assert_eq!(children[0].value, "CHILD_A");
        assert_eq!(children[0].description.as_deref(), Some("Child A display"));
        assert_eq!(children[1].value, "CHILD_B");
    }

    #[tokio::test]
    async fn lookup_display_language_applies_to_parent_and_child_descriptions() {
        let b = backend();
        seed_synth(&b);
        b.pool()
            .get()
            .unwrap()
            .execute_batch(
                "INSERT INTO concept_designations (concept_id, language, use_system, use_code, value)
                 VALUES (200, 'es', NULL, NULL, 'Padre'),
                        (200, 'de', NULL, NULL, 'Eltern'),
                        (201, 'de', NULL, NULL, 'Mitte'),
                        (202, 'de-CH', NULL, NULL, 'Kind A'),
                        (203, 'es', NULL, NULL, 'Hijo B');",
            )
            .unwrap();

        let tenant = ctx();
        let lookup = |language: Option<&str>| {
            b.lookup(
                &tenant,
                LookupRequest {
                    system: "http://example.org/syn".into(),
                    code: "MIDDLE".into(),
                    display_language: language.map(str::to_string),
                    ..Default::default()
                },
            )
        };
        let descriptions = |resp: &LookupResponse| -> Vec<(String, Option<String>)> {
            resp.properties
                .iter()
                .filter(|p| p.code == "parent" || p.code == "child")
                .map(|p| (p.value.clone(), p.description.clone()))
                .collect()
        };

        let german = lookup(Some("de")).await.unwrap();
        assert_eq!(german.display.as_deref(), Some("Mitte"));
        assert_eq!(german.default_display.as_deref(), Some("Middle display"));
        assert_eq!(
            descriptions(&german),
            [
                ("PARENT".to_string(), Some("Eltern".to_string())),
                // A stored dialect of the language asked for.
                ("CHILD_A".to_string(), Some("Kind A".to_string())),
                // No German designation: the code system's display.
                ("CHILD_B".to_string(), Some("Child B display".to_string())),
            ]
        );

        let plain = lookup(None).await.unwrap();
        assert_eq!(plain.display, plain.default_display);
        assert_eq!(
            descriptions(&plain),
            [
                ("PARENT".to_string(), Some("Parent display".to_string())),
                ("CHILD_A".to_string(), Some("Child A display".to_string())),
                ("CHILD_B".to_string(), Some("Child B display".to_string())),
            ]
        );
    }

    /// A related code with no display of its own is still described, when
    /// it has a designation in the language asked for; and the designations
    /// of related codes are not read when `property` leaves both out.
    #[tokio::test]
    async fn lookup_display_language_describes_related_codes_without_a_display() {
        let b = backend();
        b.pool()
            .get()
            .unwrap()
            .execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs-nd', 'http://example.org/no-display', '1.0', 'No display',
                         'active', 'complete', '2024-01-01', '2024-01-01');
                 INSERT INTO concepts (id, system_id, code, display, definition)
                 VALUES (300, 'cs-nd', 'TOP', NULL, NULL),
                        (301, 'cs-nd', 'KID', NULL, NULL);
                 INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
                 VALUES ('cs-nd', 'TOP', 'KID');
                 INSERT INTO concept_designations (concept_id, language, use_system, use_code, value)
                 VALUES (301, 'de', NULL, NULL, 'Kind');",
            )
            .unwrap();

        let tenant = ctx();
        let lookup = |language: &str, properties: &[&str]| {
            b.lookup(
                &tenant,
                LookupRequest {
                    system: "http://example.org/no-display".into(),
                    code: "TOP".into(),
                    display_language: Some(language.into()),
                    properties: properties.iter().map(|p| p.to_string()).collect(),
                    ..Default::default()
                },
            )
        };
        let child = |resp: &LookupResponse| {
            resp.properties
                .iter()
                .find(|p| p.code == "child")
                .map(|p| p.description.clone())
        };

        let german = lookup("de", &[]).await.unwrap();
        assert_eq!(german.display, None);
        assert_eq!(german.default_display, None);
        assert_eq!(child(&german), Some(Some("Kind".to_string())));
        // A list: the first language the child has a designation in.
        let listed = lookup("fr, de;q=0.5", &["child"]).await.unwrap();
        assert_eq!(child(&listed), Some(Some("Kind".to_string())));
        assert_eq!(child(&lookup("fr", &[]).await.unwrap()), Some(None));
        // `inactive` is synthesised with the related codes, which are then
        // filtered out.
        assert_eq!(child(&lookup("de", &["inactive"]).await.unwrap()), None);
    }

    #[tokio::test]
    async fn lookup_synthesises_inactive_from_status_property() {
        let b = backend();
        seed_synth(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/syn".into(),
                    code: "MIDDLE".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // status=retired → inactive=true, surfaced even though concept_properties
        // has no explicit `inactive` row.
        let inactive: Vec<_> = resp
            .properties
            .iter()
            .filter(|p| p.code == "inactive")
            .collect();
        assert_eq!(inactive.len(), 1);
        assert_eq!(inactive[0].value, "true");
        assert_eq!(inactive[0].value_type, "boolean");
    }

    #[tokio::test]
    async fn lookup_synthesises_inactive_false_when_no_status() {
        let b = backend();
        seed_synth(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/syn".into(),
                    code: "PARENT".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let inactive = resp
            .properties
            .iter()
            .find(|p| p.code == "inactive")
            .unwrap();
        assert_eq!(inactive.value, "false");
    }

    #[tokio::test]
    async fn lookup_does_not_duplicate_explicit_inactive() {
        let b = backend();
        let conn = b.pool().get().unwrap();
        conn.execute_batch(
            "INSERT INTO code_systems
                 (id, url, version, name, status, content, created_at, updated_at)
             VALUES ('cs-i', 'http://example.org/i', '1.0', 'I CS',
                     'active', 'complete', '2024-01-01', '2024-01-01');
             INSERT INTO concepts (id, system_id, code, display)
             VALUES (300, 'cs-i', 'X', 'X display');
             INSERT INTO concept_properties (concept_id, property, value_type, value)
             VALUES (300, 'inactive', 'boolean', 'false');",
        )
        .unwrap();
        drop(conn);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/i".into(),
                    code: "X".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Exactly one inactive property — synthesis is skipped because the
        // concept already has an explicit `inactive` row.
        let inactive: Vec<_> = resp
            .properties
            .iter()
            .filter(|p| p.code == "inactive")
            .collect();
        assert_eq!(inactive.len(), 1);
        assert_eq!(inactive[0].value, "false");
    }

    #[tokio::test]
    async fn lookup_returns_definition_field() {
        let b = backend();
        seed_synth(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/syn".into(),
                    code: "MIDDLE".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.definition.as_deref(), Some("Middle defn"));
    }

    #[tokio::test]
    async fn lookup_property_filter_includes_synthesised_codes() {
        let b = backend();
        seed_synth(&b);

        // Asking only for `parent` should return just the synthesised parent —
        // no children, no inactive, even though those would surface under `*`.
        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/syn".into(),
                    code: "MIDDLE".into(),
                    properties: vec!["parent".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.properties.len(), 1);
        assert_eq!(resp.properties[0].code, "parent");
        assert_eq!(resp.properties[0].value, "PARENT");
    }

    #[tokio::test]
    async fn lookup_wildcard_includes_synthesised_and_stored() {
        let b = backend();
        seed_synth(&b);

        let resp = b
            .lookup(
                &ctx(),
                LookupRequest {
                    system: "http://example.org/syn".into(),
                    code: "MIDDLE".into(),
                    properties: vec!["*".into()],
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        // Stored: status. Synthesised: parent, child x2, inactive.
        let codes: Vec<_> = resp.properties.iter().map(|p| p.code.as_str()).collect();
        assert!(codes.contains(&"status"));
        assert!(codes.contains(&"parent"));
        assert!(codes.contains(&"child"));
        assert!(codes.contains(&"inactive"));
    }
}
