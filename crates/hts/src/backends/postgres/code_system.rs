//! PostgreSQL implementation of [`CodeSystemOperations`].

#![cfg(feature = "postgres")]

use async_trait::async_trait;
use helios_persistence::tenant::TenantContext;
use std::sync::Arc;

use crate::backends::RequestedProperties;
use crate::backends::response_cache::{cache_key, lookup_cache_key, recall, remember};
use crate::error::HtsError;
use crate::traits::{
    CodeSystemOperations, ConceptDesignation, ConceptExpansionFlags, SupplementInfo,
};
use crate::types::{
    DesignationValue, LookupRequest, LookupResponse, PropertyValue, ResourceSearchQuery,
    SubsumesRequest, SubsumesResponse, SubsumptionOutcome, ValidateCodeRequest,
    ValidateCodeResponse,
};

use super::value_set::{
    cs_content_for_url, cs_property_local_codes, cs_version_for_msg, detect_cs_version_mismatch,
    is_concept_abstract, is_concept_inactive,
};
use super::{PostgresTerminologyBackend, ResolvedMetaCache, error_chain};

/// Cache wrapper around [`resolve_code_system`]. The free function is
/// preserved for tests and ad-hoc callers; impl blocks on
/// [`PostgresTerminologyBackend`] go through this method so resolved
/// `(system_id, name, version)` triples are memoised across requests.
///
/// Bypassed when `date.is_some()` — a point-in-time filter makes the
/// cacheable result conditional on metadata the cache key doesn't carry.
/// Mirrors backends/sqlite/code_system.rs:1683-1700.
async fn resolve_code_system_cached(
    cache: &ResolvedMetaCache,
    client: &tokio_postgres::Client,
    url: &str,
    version: Option<&str>,
    date: Option<&str>,
) -> Result<(String, String, Option<String>), HtsError> {
    if date.is_none() {
        let key = (url.to_string(), version.map(str::to_string));
        if let Ok(read) = cache.read() {
            if let Some(v) = read.get(&key) {
                return Ok(v.clone());
            }
        }
        let resolved = resolve_code_system(client, url, version, date).await?;
        if crate::backends::cache_key_fits(&key) {
            if let Ok(mut w) = cache.write() {
                w.insert(key, resolved.clone());
            }
        }
        Ok(resolved)
    } else {
        resolve_code_system(client, url, version, date).await
    }
}

impl PostgresTerminologyBackend {
    /// Refuses a `$subsumes` request on a code system whose hierarchy does
    /// not state subsumption
    /// ([`crate::backends::hierarchy::ensure_hierarchy_means_subsumption`]).
    ///
    /// A request on a code system that was asked about before runs no
    /// statement here: the code system and its `hierarchyMeaning` are both
    /// remembered until the next write.
    async fn ensure_subsumption_is_stated(
        &self,
        client: &tokio_postgres::Client,
        req: &SubsumesRequest,
    ) -> Result<(), HtsError> {
        let (system_id, _, _) = resolve_code_system_cached(
            &self.cs_resolved_meta_cache,
            client,
            &req.system,
            req.version.as_deref(),
            None,
        )
        .await?;
        let remembered = self
            .cs_hierarchy_meaning_cache
            .read()
            .ok()
            .and_then(|read| read.get(&system_id).cloned());
        let meaning = match remembered {
            Some(meaning) => meaning,
            None => {
                let meaning: Option<String> = client
                    .query_opt(
                        "SELECT resource_json->>'hierarchyMeaning' FROM code_systems WHERE id = $1",
                        &[&system_id],
                    )
                    .await
                    .map_err(|e| HtsError::StorageError(error_chain(&e)))?
                    .and_then(|row| row.get(0));
                if let Ok(mut write) = self.cs_hierarchy_meaning_cache.write() {
                    write.insert(system_id, meaning.clone());
                }
                meaning
            }
        };
        crate::backends::hierarchy::ensure_hierarchy_means_subsumption(
            &req.system,
            meaning.as_deref(),
        )
    }
}

/// The `abstract` / `inactive` flags of `codes` in the code system `system_url`.
/// Codes with neither flag are absent from the map. One statement, whatever
/// the number of codes.
pub(super) async fn expansion_flags_for_codes(
    client: &tokio_postgres::Client,
    system_url: &str,
    codes: &[String],
) -> Result<std::collections::HashMap<String, ConceptExpansionFlags>, HtsError> {
    if codes.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    // Per FHIR concept-properties IG, the standard `notSelectable` and
    // `inactive` properties' local CodeSystem.property.code can be ANY
    // local name (e.g. `not-selectable` with a hyphen in the
    // tx-ecosystem `notSelectable/` fixtures). Resolve via property[].uri
    // → local-code mapping when available; always fall back to the
    // canonical name so a CS that never declares property[] still
    // reports correctly. Mirrors sqlite/code_system.rs:980-1012.
    let abstract_codes = cs_property_local_codes(client, system_url, "notSelectable").await;
    let inactive_codes = cs_property_local_codes(client, system_url, "inactive").await;

    let rows = client
        .query(
            "SELECT c.code, cp.property, cp.value
             FROM concept_properties cp
             JOIN concepts c ON c.id = cp.concept_id
             JOIN code_systems s ON s.id = c.system_id
             WHERE s.url = $1
               AND c.code = ANY($2)
               AND (
                   (cp.property = ANY($3) AND cp.value = 'true')
                OR (cp.property = ANY($4) AND cp.value = 'true')
                OR (cp.property = 'status'
                    AND cp.value IN ('retired', 'inactive'))
               )",
            &[&system_url, &codes, &abstract_codes, &inactive_codes],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    let mut out: std::collections::HashMap<String, ConceptExpansionFlags> =
        std::collections::HashMap::new();
    for row in rows {
        let code: String = row.get(0);
        let property: String = row.get(1);
        // `deprecated` is intentionally excluded: per the FHIR
        // concept-properties IG, deprecated codes are discouraged but
        // still active (act-class expansion fixtures rely on this —
        // deprecated codes survive `activeOnly=true` filtering).
        let flags = out.entry(code).or_default();
        if property == "status" || inactive_codes.iter().any(|c| c == &property) {
            flags.inactive = true;
        } else if abstract_codes.iter().any(|c| c == &property) {
            flags.is_abstract = true;
        }
    }
    Ok(out)
}

/// The reserved code spaces of version `version` of the code system `url`
/// (see [`CodeSystemOperations::reserved_code_spaces`]), read on `client`:
/// for callers that already hold a connection. Remembered until the next
/// write.
pub(super) async fn reserved_code_spaces_on(
    client: &tokio_postgres::Client,
    cache: &crate::backends::reserved_code_spaces::ReservedCodeSpaceCache,
    resolved_cache: &ResolvedMetaCache,
    url: &str,
    version: Option<&str>,
) -> Result<Option<std::sync::Arc<crate::traits::ReservedCodeSpaces>>, HtsError> {
    if let Some(remembered) = cache.get(url, version) {
        return Ok(remembered);
    }
    // Mirrors the SQLite implementation: the version is chosen as `$lookup`
    // chooses it, and only the parts that are needed are read.
    let found = match resolve_code_system_cached(resolved_cache, client, url, version, None).await {
        Ok((system_id, name, version)) => client
            .query_opt(
                "SELECT resource_json->>'language', \
                        resource_json->'caseSensitive', \
                        resource_json->'extension' \
                 FROM code_systems WHERE id = $1",
                &[&system_id],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?
            .map(|row| {
                let case_sensitive: Option<serde_json::Value> = row.get(1);
                let extensions: Option<serde_json::Value> = row.get(2);
                std::sync::Arc::new(crate::traits::ReservedCodeSpaces::from_parts(
                    version,
                    Some(name),
                    row.get(0),
                    case_sensitive.as_ref().and_then(serde_json::Value::as_bool),
                    extensions.as_ref(),
                ))
            }),
        Err(HtsError::NotFound(_)) => None,
        Err(other) => return Err(other),
    };
    cache.put(url, version, &found);
    Ok(found)
}

#[async_trait]
impl CodeSystemOperations for PostgresTerminologyBackend {
    async fn lookup(
        &self,
        _ctx: &TenantContext,
        req: LookupRequest,
    ) -> Result<LookupResponse, HtsError> {
        if req.expression.is_some() {
            return Err(HtsError::NotSupported(
                "SNOMED post-coordination expressions are not supported in the PostgreSQL backend"
                    .into(),
            ));
        }

        // Cache check — LK01-04 hot path. The same `(system, code, version,
        // lang)` tuple is replayed across 50 VUs for a 30s run; the warm-hit
        // path skips the connection acquire and 4 DB roundtrips entirely.
        let cache_key = lookup_cache_key(&req);
        if let Some(ref k) = cache_key
            && let Some(answer) = recall(&self.lookup_response_cache, k)
        {
            return Ok((*answer).clone());
        }

        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;

        let (system_id, cs_name, cs_version) =
            if let Some(id) = req.selected_code_system_id.as_deref() {
                let row = client
                    .query_opt(
                        "SELECT id, COALESCE(name, url), version FROM code_systems
                 WHERE COALESCE(resource_json->>'id', id) = $1
                   AND ($2::text IS NULL OR resource_json->>'date' <= $2)",
                        &[&id, &req.date],
                    )
                    .await
                    .map_err(|error| HtsError::StorageError(error_chain(&error)))?;
                let row = row.ok_or_else(|| HtsError::NotFound(format!("CodeSystem/{id}")))?;
                (row.get(0), row.get(1), row.get(2))
            } else {
                resolve_code_system_cached(
                    &self.cs_resolved_meta_cache,
                    &client,
                    &req.system,
                    req.version.as_deref(),
                    req.date.as_deref(),
                )
                .await?
            };

        // The code as the code system stores it: `req.code` unless the code
        // system is not case sensitive and writes it in another case.
        let (concept_id, display, definition, stored_code) =
            find_concept_any_case(&client, &self.code_case_flags, &system_id, &req.code).await?;
        let code: &str = stored_code.as_deref().unwrap_or(&req.code);

        let requested = RequestedProperties::new(&req.properties);
        let mut properties = fetch_properties(&client, concept_id).await?;
        let mut synthesised =
            fetch_synthesised_properties(&client, &system_id, code, &properties, &requested)
                .await?;
        // The description of a parent or child is that code's display, so it
        // follows `displayLanguage` as the display itself does. Only the ones
        // asked for are here, so the rest costs nothing.
        if let Some(lang) = req.display_language.as_deref()
            && synthesised.iter().any(crate::language::names_related_code)
        {
            let languages = crate::language::requested_languages(Some(lang));
            let related = fetch_related_designations(&client, &system_id, code).await?;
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

        let mut all_designations = fetch_designations(&client, concept_id).await?;

        // Cross-version designation fallback: when the caller pinned no
        // version and the resolved (newest) version has no designation in the
        // requested language, pull matching designations from the newest
        // *other* stored version of the same canonical URL. This covers e.g.
        // a national SNOMED edition whose translations would otherwise be
        // shadowed by a newer international release ($expand and
        // $validate-code already match designations URL-wide via
        // `concept_designations`).
        if let Some(lang) = req.display_language.as_deref() {
            if req.selected_code_system_id.is_none()
                && req.version.is_none()
                && !all_designations.iter().any(|d| {
                    d.language
                        .as_deref()
                        .is_some_and(|l| crate::language::lang_matches(lang, l))
                })
            {
                all_designations.extend(
                    fetch_designations_cross_version(&client, &req.system, code, &system_id, lang)
                        .await?,
                );
            }
        }
        let all_designations = all_designations;

        // Matching is BCP-47-aware (RFC 4647 Lookup): an exact tag wins,
        // then a stored dialect of the requested tag (`de` → `de-CH`), then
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
        // Populate the response cache so the warm path can return it directly.
        if let Some(k) = cache_key {
            remember(&self.lookup_response_cache, k, Arc::new(response.clone()));
        }
        Ok(response)
    }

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

        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;

        // Location strings depend on the FHIR input form. Mirrors
        // `postgres/value_set.rs:447-454` and is rewritten by the operations
        // layer for bare-code requests (`Coding.X` → `X`) and CodeableConcept
        // (`Coding.X` → `CodeableConcept.coding[0].X`).
        let (version_loc, system_loc, code_loc, display_loc) = match req.input_form.as_deref() {
            Some("code") => ("version", "system", "code", "display"),
            Some("codeableConcept") => (
                "CodeableConcept.coding[0].version",
                "CodeableConcept.coding[0].system",
                "CodeableConcept.coding[0].code",
                "CodeableConcept.coding[0].display",
            ),
            _ => (
                "Coding.version",
                "Coding.system",
                "Coding.code",
                "Coding.display",
            ),
        };

        // ─── Resolve the CS. NotFound has two flavours:
        //
        // 1. URL not stored at all → UNKNOWN_CODESYSTEM (single issue).
        // 2. URL exists at some version but not the requested one →
        //    delegate to `detect_cs_version_mismatch` for the
        //    UNKNOWN_CODESYSTEM_VERSION shape (+ caused-by canonical).
        //
        // Mirrors `sqlite/code_system.rs:396-419` for path 1; path 2 is the
        // PG-specific enhancement that re-uses the VS-port detector.
        let resolve_result = resolve_code_system_cached(
            &self.cs_resolved_meta_cache,
            &client,
            &system,
            req.version.as_deref(),
            req.date.as_deref(),
        )
        .await;

        // (system_id, version) — both None when the URL exists but the
        // requested version doesn't (the version-mismatch detector below
        // handles that case).
        let (resolved_system_id, resolved_cs_version) = match resolve_result {
            Ok((id, _, version)) => (Some(id), version),
            Err(HtsError::NotFound(_)) => {
                // Probe whether the URL exists at all (any version).
                let url_exists = client
                    .query_one(
                        "SELECT EXISTS(SELECT 1 FROM code_systems WHERE url = $1)",
                        &[&system],
                    )
                    .await
                    .map(|r| r.get::<_, bool>(0))
                    .unwrap_or(false);
                if !url_exists {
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
                            expression: Some(system_loc.into()),
                            location: None,
                            message_id: Some("UNKNOWN_CODESYSTEM".into()),
                        }],
                        caused_by_unknown_system: None,
                        concept_status: None,
                        normalized_code: None,
                        unknown_system: None,
                    });
                }
                // URL exists at some version; fall through to the version-mismatch
                // detector. The detector will produce the proper issues.
                (None, None)
            }
            Err(e) => return Err(e),
        };

        // ─── CS-version-mismatch detection: when the caller pinned a version
        //     that doesn't exist in the DB (or that the CS doesn't actually
        //     define at the requested version), produce the
        //     UNKNOWN_CODESYSTEM_VERSION shape from the version-detector. CS
        //     `$validate-code` has no VS compose context — `compose_json` and
        //     `vs_version` are both `None`.
        if let Some(req_ver) = req
            .version
            .as_deref()
            .filter(|v| !v.is_empty() && !v.contains(".x") && *v != "x")
        {
            if let Some((issues, caused_by, echo_version)) = detect_cs_version_mismatch(
                &client,
                &system,
                req_ver,
                None,
                None,
                version_loc,
                system_loc,
            )
            .await
            {
                // Echo the code's display from any stored version of the CS,
                // so consumers can see the concept exists (only the version is
                // wrong). Matches `postgres/value_set.rs:506-517`.
                let sql = format!(
                    "SELECT c.display FROM concepts c \
                     JOIN code_systems s ON s.id = c.system_id \
                     WHERE s.url = $1 AND c.code = $2 \
                     ORDER BY {} LIMIT 1",
                    crate::backends::cs_precedence_order_by("s")
                );
                let display = client
                    .query_opt(&sql, &[&system, &req.code])
                    .await
                    .ok()
                    .flatten()
                    .and_then(|r| r.get::<_, Option<String>>(0));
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
        }

        // ─── Find the concept. ────────────────────────────────────────────────
        //
        // Try the literal code first. When the code system is not case
        // sensitive and there is no literal hit, look for the spelling it
        // stores the code under (two index probes, see
        // `backends::code_case`) and record it as `normalized_code`.
        //
        // Scope to the resolved CS row's `system_id` when available so a
        // request pinned to version 1.0.0 doesn't accidentally pick up a
        // concept that only exists in version 2.0.0 of the same URL.
        //
        // TODO: parity — wildcard versions ("1.x") whose pattern doesn't
        // match any stored version fall through here unhandled. The exact-
        // version detector above filters them out. SQLite has the same gap.
        let mut normalized_code: Option<String> = None;
        let concept_lookup = if let Some(sid) = resolved_system_id.as_deref() {
            match find_concept_by_system_id(&client, sid, &req.code).await {
                Some(c) => Some(c),
                // Not there as written: under its stored spelling, when the
                // code system is not case sensitive.
                None => {
                    match super::code_case::stored_spelling(
                        &client,
                        Some(&self.code_case_flags),
                        sid,
                        &req.code,
                    )
                    .await?
                    {
                        Some(stored) => {
                            let found = find_concept_by_system_id(&client, sid, &stored).await;
                            if found.is_some() {
                                normalized_code = Some(stored);
                            }
                            found
                        }
                        None => None,
                    }
                }
            }
        } else {
            // CS URL exists but the requested version doesn't — search across
            // all stored versions so the unknown-code branch can still produce
            // accurate "code does/doesn't exist in this CS" messaging.
            match find_concept_by_url(&client, &system, &req.code).await {
                Some(c) => Some(c),
                None => {
                    match super::code_case::stored_spelling_in_url(&client, &system, &req.code)
                        .await
                    {
                        Some(stored) => {
                            let found = find_concept_by_url(&client, &system, &stored).await;
                            if found.is_some() {
                                normalized_code = Some(stored);
                            }
                            found
                        }
                        None => None,
                    }
                }
            }
        };

        let concept = match concept_lookup {
            Some(c) => c,
            None => {
                // Match the IG `validation/cs-code-bad-code` text format exactly.
                //
                // Report the row we ACTUALLY validated against. These used to
                // re-query by URL (`cs_version_for_msg` / `cs_content_for_url`),
                // which picks the best-ranked row for the canonical — NOT
                // necessarily the row `resolve_code_system` chose. With a version
                // pin (now honoured, per issue #200) the two diverge, so the
                // message could cite a version the code was never checked against
                // and, worse, `content` gates the fragment→warning vs
                // complete→error branch below: reading `content` off a different
                // row can silently downgrade a genuine error to a warning.
                // Mirrors the SQLite fix in `sqlite/code_system.rs`.
                let cs_version_str = resolved_cs_version.clone();
                let cs_content = match resolved_system_id.as_deref() {
                    Some(id) => cs_content_for_system_id(&client, id).await,
                    // URL unknown entirely — no resolved row to read from.
                    None => cs_content_for_url(&client, &system).await,
                };

                // Fragment CodeSystems: unknown code is a *warning*, not an error.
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
                            expression: Some(code_loc.into()),
                            location: Some(code_loc.into()),
                            message_id: Some("UNKNOWN_CODE_IN_FRAGMENT".into()),
                        }],
                        caused_by_unknown_system: None,
                        concept_status: None,
                        normalized_code: None,
                        unknown_system: None,
                    });
                }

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
                    None => format!("Unknown code '{}' in the CodeSystem '{}'", req.code, system),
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
                    system: Some(system.clone()),
                    cs_version: cs_version_str,
                    inactive: None,
                    issues: vec![crate::types::ValidationIssue {
                        severity: "error".into(),
                        fhir_code: "code-invalid".into(),
                        tx_code: "invalid-code".into(),
                        text,
                        expression: Some(code_loc.into()),
                        location: None,
                        message_id: Some(unknown_code_id.into()),
                    }],
                    caused_by_unknown_system: None,
                    concept_status: None,
                    normalized_code: None,
                    unknown_system: None,
                });
            }
        };

        // ─── Concept found. Compute flag attributes. ─────────────────────────
        let canonical_code = concept.code.clone();
        let display = concept.display.clone();
        let is_inactive = is_concept_inactive(&client, &system, &canonical_code).await;
        let is_abstract = is_concept_abstract(&client, &system, &canonical_code).await;

        let mut issues: Vec<crate::types::ValidationIssue> = Vec::new();
        let qualified = format!("{system}#{canonical_code}");

        // Abstract concept with `abstract=false` request: reject with the IG
        // "Code 'X' is abstract, and not allowed in this context" message.
        // TODO: parity — SQLite CS validate_code doesn't currently emit this
        // (only the VS path does); included here for IG conformance.
        if is_abstract && req.include_abstract == Some(false) {
            let abstract_text =
                format!("Code '{qualified}' is abstract, and not allowed in this context");
            issues.push(crate::types::ValidationIssue {
                severity: "error".into(),
                fhir_code: "business-rule".into(),
                tx_code: "code-rule".into(),
                text: abstract_text.clone(),
                expression: Some(code_loc.into()),
                location: None,
                message_id: Some("ABSTRACT_CODE_NOT_ALLOWED".into()),
            });
        }

        // Case-insensitive normalisation note. The IG `case/case-coding-
        // insensitive-*` fixtures expect a CODE_CASE_DIFFERENCE informational
        // issue identifying the canonical code.
        if let Some(canonical) = normalized_code.as_deref() {
            let text = crate::backends::code_case::case_difference_text(
                &req.code,
                canonical,
                &system,
                // The version that was validated, as SQLite names it.
                resolved_cs_version.as_deref(),
            );
            issues.push(crate::types::ValidationIssue {
                severity: "information".into(),
                fhir_code: "business-rule".into(),
                tx_code: "code-rule".into(),
                text,
                expression: Some(code_loc.into()),
                location: Some(code_loc.into()),
                message_id: Some("CODE_CASE_DIFFERENCE".into()),
            });
        }

        // Inactive concept: emit the canonical INACTIVE_CONCEPT_FOUND warning.
        // The operations layer also appends a specific-status companion (e.g.
        // "...status of retired...") via `lookup_concept_status`.
        //
        // No `location` field — the IG `validation/validate-contained-good`
        // fixture (inline-VS path) pins this warning WITHOUT a location.
        // The operations layer then clones the template for the
        // specific-status companion, so the location-less template flows
        // through both issues. URL-based VS-validate-code paths (e.g.
        // `inactive-2a-validate`) emit their own INACTIVE_CONCEPT_FOUND
        // WITH location via finish_validate_code_response, separately.
        // Mirrors SQLite's CS-side behaviour (which doesn't emit at all).
        if is_inactive {
            issues.push(crate::types::ValidationIssue {
                severity: "warning".into(),
                fhir_code: "business-rule".into(),
                tx_code: "code-comment".into(),
                text: format!(
                    "The concept '{}' has a status of inactive and its use should be reviewed",
                    canonical_code
                ),
                expression: Some("Coding".into()),
                location: None,
                message_id: Some("INACTIVE_CONCEPT_FOUND".into()),
            });
        }

        // Display mismatch. The IG `validation/simple-*-bad-display` fixtures
        // expect the "Wrong Display Name 'X' for Y. Valid display is 'Z'..."
        // wording. With `lenient-display-validation=true`, the issue is a
        // warning and result stays true; otherwise it's an error.
        let mut display_message: Option<String> = None;
        if let Some(expected) = req.display.as_deref() {
            if let Some(actual) = display.as_deref() {
                if actual != expected {
                    let text = format!(
                        "Wrong Display Name '{expected}' for {qualified}. Valid display is '{actual}' (en) (for the language(s) '--')"
                    );
                    display_message = Some(text.clone());
                    let lenient = req.lenient_display_validation == Some(true);
                    issues.push(crate::types::ValidationIssue {
                        severity: if lenient { "warning" } else { "error" }.into(),
                        fhir_code: "invalid".into(),
                        tx_code: "invalid-display".into(),
                        text,
                        expression: Some(display_loc.into()),
                        location: None,
                        message_id: Some("Display_Name_for__should_be_one_of__instead_of".into()),
                    });
                }
            }
        }

        let has_error = issues.iter().any(|i| i.severity == "error");
        let message = if !issues.is_empty() {
            let mut sorted: Vec<&str> = issues.iter().map(|i| i.text.as_str()).collect();
            sorted.sort();
            Some(sorted.join("; "))
        } else {
            display_message
        };

        Ok(ValidateCodeResponse {
            result: !has_error,
            message,
            display,
            system: Some(system.clone()),
            cs_version: resolved_cs_version.or(cs_version_for_msg(&client, &system).await),
            // `Some(false)` tells the operations layer the flag was looked up.
            inactive: Some(is_inactive),
            issues,
            caused_by_unknown_system: None,
            concept_status: None,
            normalized_code,
            unknown_system: None,
        })
    }

    async fn subsumes(
        &self,
        _ctx: &TenantContext,
        req: SubsumesRequest,
    ) -> Result<SubsumesResponse, HtsError> {
        // SS01 hot-path memo. Both ancestor-check directions are folded into
        // the cached outcome; the key includes version so different versions
        // of the same system don't collide.
        let cache_key = cache_key(&(&req.system, &req.version, &req.code_a, &req.code_b));
        if let Some(answer) = recall(&self.subsumes_response_cache, &cache_key) {
            return Ok((*answer).clone());
        }

        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;

        // Whatever the two codes are, and before they are looked at.
        self.ensure_subsumption_is_stated(&client, &req).await?;

        let (system_id, _, _) = resolve_code_system_cached(
            &self.cs_resolved_meta_cache,
            &client,
            &req.system,
            req.version.as_deref(),
            None,
        )
        .await?;

        // Both codes must exist in this system. From here on they are
        // compared the way the code system writes them, so that a code
        // system that is not case sensitive takes them in any case.
        let flags = &self.code_case_flags;
        let (_, _, _, stored_a) =
            find_concept_any_case(&client, flags, &system_id, &req.code_a).await?;
        let (_, _, _, stored_b) =
            find_concept_any_case(&client, flags, &system_id, &req.code_b).await?;
        let code_a: &str = stored_a.as_deref().unwrap_or(&req.code_a);
        let code_b: &str = stored_b.as_deref().unwrap_or(&req.code_b);

        let outcome = if code_a == code_b {
            SubsumptionOutcome::Equivalent
        } else if check_ancestor(&client, &system_id, code_a, code_b).await? {
            SubsumptionOutcome::Subsumes
        } else if check_ancestor(&client, &system_id, code_b, code_a).await? {
            SubsumptionOutcome::SubsumedBy
        } else {
            SubsumptionOutcome::NotSubsumed
        };

        let response = SubsumesResponse { outcome };
        remember(
            &self.subsumes_response_cache,
            cache_key,
            Arc::new(response.clone()),
        );
        Ok(response)
    }

    async fn code_system_version_for_url(
        &self,
        _ctx: &TenantContext,
        url: &str,
    ) -> Result<Option<String>, HtsError> {
        // Highest-stored version wins. Without ORDER BY, PostgreSQL returned
        // an arbitrary row (typically insertion order — for multi-version
        // CSes like overload, that's 1.0.0 instead of 2.0.0). The IG
        // `overload/validate-bad-unknown` fixture pins the latest version
        // in the response — sort DESC and LIMIT 1. Mirrors
        // sqlite/code_system.rs:651-655.
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        let sql = format!(
            "SELECT version FROM code_systems WHERE url = $1 ORDER BY {} LIMIT 1",
            crate::backends::cs_precedence_order_by("code_systems")
        );
        let row = client
            .query_opt(&sql, &[&url])
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        Ok(row.and_then(|r| r.get::<_, Option<String>>(0)))
    }

    /// Existence-only check that skips reading the row's `resource_json`
    /// blob — the trait default falls back to `search(url=…, count=1)`
    /// which pulls multi-MB CodeSystem bodies just to drop them. Mirrors
    /// the SQLite override at `sqlite/code_system.rs:679`; the SQLite
    /// version also memoises across calls via `cs_exists_cache()` and
    /// the PG impl will gain the same cache once the PG backend grows a
    /// per-instance cache map (tracked under the Phase 2 work).
    async fn code_system_exists(&self, _ctx: &TenantContext, url: &str) -> Result<bool, HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        let row = client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM code_systems WHERE url = $1)",
                &[&url],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        Ok(row.get::<_, bool>(0))
    }

    async fn code_system_language(
        &self,
        _ctx: &TenantContext,
        url: &str,
    ) -> Result<Option<String>, HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        let sql = format!(
            "SELECT resource_json->>'language' FROM code_systems \
             WHERE url = $1 ORDER BY {} LIMIT 1",
            crate::backends::cs_precedence_order_by("code_systems")
        );
        let row = client
            .query_opt(&sql, &[&url])
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        Ok(row.and_then(|r| r.get::<_, Option<String>>(0)))
    }

    async fn code_system_is_hierarchical(
        &self,
        _ctx: &TenantContext,
        url: &str,
        version: Option<&str>,
    ) -> Result<bool, HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        // Mirror the SQLite implementation: hierarchyMeaning='is-a' AND at least
        // one materialised parent/child edge. `$2 IS NULL` lets an unpinned
        // request match any version of the URL.
        let row = client
            .query_opt(
                "SELECT 1 FROM code_systems s \
                 JOIN concept_hierarchy h ON h.system_id = s.id \
                 WHERE s.url = $1 \
                   AND ($2::text IS NULL OR s.version = $2) \
                   AND s.resource_json->>'hierarchyMeaning' = 'is-a' \
                 LIMIT 1",
                &[&url, &version],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        Ok(row.is_some())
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
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        let rows = client
            .query(
                "SELECT c.code, cd.language, cd.use_system, cd.use_code, cd.value
                 FROM concept_designations cd
                 JOIN concepts c ON c.id = cd.concept_id
                 JOIN code_systems s ON s.id = c.system_id
                 WHERE s.url = $1
                   AND c.code = ANY($2)",
                &[&system_url, &codes],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        let mut out: std::collections::HashMap<String, Vec<ConceptDesignation>> =
            std::collections::HashMap::new();
        for row in rows {
            let code: String = row.get(0);
            out.entry(code).or_default().push(ConceptDesignation {
                language: row.get(1),
                use_system: row.get(2),
                use_code: row.get(3),
                value: row.get(4),
                source: None,
            });
        }
        Ok(out)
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
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        // `*` asks for every property the concepts have.
        let every_property = properties.iter().any(|p| p == "*");
        let rows = client
            .query(
                "SELECT c.code, cp.property, cp.value, cp.value_type
                 FROM concept_properties cp
                 JOIN concepts c ON c.id = cp.concept_id
                 JOIN code_systems s ON s.id = c.system_id
                 WHERE s.url = $1
                   AND c.code = ANY($2)
                   AND ($4 OR cp.property = ANY($3))",
                &[&system_url, &codes, &properties, &every_property],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        let mut out: std::collections::HashMap<String, Vec<PropertyValue>> =
            std::collections::HashMap::new();
        for row in rows {
            let code: String = row.get(0);
            out.entry(code).or_default().push(PropertyValue {
                code: row.get(1),
                value: row.get(2),
                value_type: row.get(3),
                description: None,
            });
        }

        // FHIR `definition` is stored as a column on `concepts` rather than
        // in concept_properties (it ships in a dedicated CodeSystem field).
        // When the caller asks for `property=definition`, surface the column
        // value so $expand emits it as a synthesised property — matches the
        // IG `parameters/parameters-expand-*-definitions*` fixtures. Mirrors
        // sqlite/code_system.rs:899-942.
        if properties.iter().any(|p| p == "definition") {
            let def_rows = client
                .query(
                    "SELECT c.code, c.definition
                       FROM concepts c
                       JOIN code_systems s ON s.id = c.system_id
                      WHERE s.url = $1
                        AND c.code = ANY($2)
                        AND c.definition IS NOT NULL",
                    &[&system_url, &codes],
                )
                .await
                .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
            for row in def_rows {
                let code: String = row.get(0);
                let definition: String = row.get(1);
                let entry = out.entry(code).or_default();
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
    }

    async fn supplements_with_properties(
        &self,
        _ctx: &TenantContext,
        urls: &[String],
    ) -> Result<Vec<String>, HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        Ok(self.property_supplements(&client).await?.among(urls))
    }

    async fn codes_filtered_by_supplements(
        &self,
        _ctx: &TenantContext,
        system_url: &str,
        version: Option<&str>,
        filter: &serde_json::Value,
        use_supplements: &[String],
    ) -> Result<Option<Vec<String>>, HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        let supplements = self.property_supplements(&client).await?;
        let Some((marked, test)) =
            supplements.asked_by_filter(system_url, version, filter, use_supplements)
        else {
            return Ok(None);
        };
        // No stored code system is meant: the codes come as the supplements
        // write them.
        super::supplement_filters::supplement_codes(&client, "", &marked, &test)
            .await
            .map(|codes| Some(codes.into_iter().collect()))
    }

    async fn concept_codes_present(
        &self,
        _ctx: &TenantContext,
        system_url: &str,
        version: Option<&str>,
        codes: &[String],
    ) -> Result<crate::types::CodesPresent, HtsError> {
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        let system_id = match resolve_code_system_cached(
            &self.cs_resolved_meta_cache,
            &client,
            system_url,
            version,
            None,
        )
        .await
        {
            Ok((id, _, _)) => id,
            Err(HtsError::NotFound(_)) => return Ok(crate::types::CodesPresent::default()),
            Err(e) => return Err(e),
        };
        let content: Option<String> = client
            .query_opt(
                "SELECT content FROM code_systems WHERE id = $1",
                &[&system_id],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?
            .and_then(|row| row.get(0));
        let present = client
            .query(
                "SELECT code FROM concepts WHERE system_id = $1 AND code = ANY($2)",
                &[&system_id, &codes],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?
            .into_iter()
            .map(|row| row.get(0))
            .collect();
        let mut present: std::collections::HashSet<String> = present;
        // A code system that is not case sensitive has a code in whatever
        // case it is written.
        let missing: Vec<&str> = codes
            .iter()
            .map(String::as_str)
            .filter(|code| !present.contains(*code))
            .collect();
        present.extend(
            super::code_case::written_in_another_case(
                &client,
                &self.code_case_flags,
                &system_id,
                &missing,
            )
            .await?,
        );
        Ok(crate::types::CodesPresent {
            system_known: true,
            content,
            present,
        })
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
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        expansion_flags_for_codes(&client, system_url, codes).await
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
        let mut client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;

        if !string_search.is_empty() {
            return super::search_resources(
                &mut client,
                "code_systems",
                "CodeSystem",
                query,
                string_search,
            )
            .await;
        }

        let limit = i64::from(query.count.unwrap_or(20));
        let offset = i64::from(query.offset.unwrap_or(0));

        let rows = client
            .query(
                "SELECT COALESCE(resource_json->>'id', id), url, version, name, title, status, \
                 resource_json
                 FROM code_systems
                 WHERE ($1::text IS NULL OR url = $1)
                   AND ($2::text IS NULL OR version = $2)
                   AND ($3::text IS NULL OR name = $3)
                   AND ($4::text IS NULL OR title = $4)
                   AND ($5::text IS NULL OR status = $5)
                 ORDER BY created_at
                 LIMIT $6 OFFSET $7",
                &[
                    &query.url,
                    &query.version,
                    &query.name,
                    &query.title,
                    &query.status,
                    &limit,
                    &offset,
                ],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

        let mut results = Vec::new();
        for row in rows {
            let id: String = row.get(0);
            let url: String = row.get(1);
            let version: Option<String> = row.get(2);
            let name: Option<String> = row.get(3);
            let title: Option<String> = row.get(4);
            let status: String = row.get(5);
            let resource_json: Option<serde_json::Value> = row.get(6);

            let mut resource = resource_json.unwrap_or_else(|| {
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
            // The public identity is independent of the normalized storage key.
            if let Some(obj) = resource.as_object_mut() {
                obj.insert("id".to_string(), serde_json::Value::String(id));
            }
            results.push(resource);
        }
        Ok(results)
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
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;

        // Read the base CodeSystem's resource_json (highest version), then
        // walk concept[] picking entries whose code is in the requested set.
        // Mirrors sqlite/code_system.rs:1436-1475.
        let sql = format!(
            "SELECT resource_json FROM code_systems \
             WHERE url = $1 AND content != 'supplement' \
             ORDER BY {} LIMIT 1",
            crate::backends::cs_precedence_order_by("code_systems")
        );
        let row = client
            .query_opt(&sql, &[&system_url])
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

        let mut out: std::collections::HashMap<String, serde_json::Value> =
            std::collections::HashMap::new();
        if let Some(r) = row
            && let Some(v) = r.get::<_, Option<serde_json::Value>>(0)
        {
            let wanted = codes.iter().map(String::as_str).collect();
            walk_concepts(&v, &wanted, &mut out);
        }
        Ok(out)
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
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;

        // Mirrors sqlite/code_system.rs:1477-1532.
        // A supplement of a code system that is not case sensitive may
        // write a code in another case than the caller does: such spellings
        // are queried too, and what they bring is returned under the code
        // the caller asked about.
        let spellings = super::code_case::supplement_spellings(
            &client,
            &self.code_case_flags,
            supplement_urls,
            codes,
        )
        .await?;
        let asked = codes;
        let codes = &spellings.with_stored(asked);
        let rows = client
            .query(
                "SELECT resource_json FROM code_systems
                 WHERE url = ANY($1) AND content = 'supplement'",
                &[&supplement_urls],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

        let mut out: std::collections::HashMap<String, Vec<serde_json::Value>> =
            std::collections::HashMap::new();
        let wanted = codes.iter().map(String::as_str).collect();
        for row in rows {
            let Some(v) = row.get::<_, Option<serde_json::Value>>(0) else {
                continue;
            };
            let mut local: std::collections::HashMap<String, serde_json::Value> =
                std::collections::HashMap::new();
            walk_concepts(&v, &wanted, &mut local);
            for (code, entry) in local {
                out.entry(code).or_default().push(entry);
            }
        }
        Ok(spellings.under_asked(out, asked))
    }

    async fn refused_resources(
        &self,
        _ctx: &TenantContext,
    ) -> Result<Arc<crate::modifiers::RefusedIndex>, HtsError> {
        let pool = self.pool.clone();
        self.refused_index
            .get_or_load(move || async move {
                let client = pool.get().await.map_err(|e| {
                    HtsError::StorageError(format!("Pool error: {}", error_chain(&e)))
                })?;
                super::use_refusal::load(&client).await
            })
            .await
    }

    async fn value_set_references(
        &self,
        _ctx: &TenantContext,
        urls: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<String>>, HtsError> {
        self.refused_index.count_reference_statement();
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        super::use_refusal::value_set_references(&client, urls).await
    }

    async fn supplement_target(
        &self,
        _ctx: &TenantContext,
        supplement_url: &str,
    ) -> Result<Option<SupplementInfo>, HtsError> {
        // Supplements live in the same code_systems table as any other CS;
        // distinguishing field is `content='supplement'` and a `supplements`
        // pointer in resource_json. Mirrors sqlite/code_system.rs:1208-1259.
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;

        let sql = format!(
            "SELECT content, version, resource_json->>'supplements', \
                    resource_json->>'caseSensitive' \
             FROM code_systems \
             WHERE url = $1 \
             ORDER BY {} LIMIT 1",
            crate::backends::cs_precedence_order_by("code_systems")
        );
        let row = client
            .query_opt(&sql, &[&supplement_url])
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        let Some(r) = row else { return Ok(None) };
        let content: String = r.get(0);
        if content != "supplement" {
            return Ok(None);
        }
        let version: Option<String> = r.get(1);
        let target: Option<String> = r.get(2);
        let Some(target) = target else {
            return Ok(None);
        };
        Ok(Some(
            supplement_info(
                &client,
                &target,
                supplement_url,
                version.as_deref(),
                r.get::<_, Option<String>>(3).as_deref(),
            )
            .await,
        ))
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
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        reserved_code_spaces_on(
            &client,
            &self.reserved_code_spaces_cache,
            &self.cs_resolved_meta_cache,
            url,
            version,
        )
        .await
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
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;
        // Mirrors the SQLite query: the supplements that carry the
        // `codesystem-supplement-global` extension with the value `true`,
        // rows of one URL in the server's order of preference.
        let sql = format!(
            "SELECT url, version, resource_json->>'supplements', \
                    resource_json->>'caseSensitive' \
             FROM code_systems \
             WHERE content = 'supplement' \
               AND (use_refusal IS NULL OR use_refusal = '') \
               AND resource_json @> jsonb_build_object('extension', jsonb_build_array( \
                       jsonb_build_object('url', $1::text, 'valueBoolean', true))) \
             ORDER BY url, {}",
            crate::backends::cs_precedence_order_by("code_systems")
        );
        let rows = client
            .query(&sql, &[&crate::traits::SUPPLEMENT_GLOBAL_EXTENSION_URL])
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        let mut out: Vec<SupplementInfo> = Vec::new();
        for row in rows {
            let url: String = row.get(0);
            let version: Option<String> = row.get(1);
            let target: Option<String> = row.get(2);
            let Some(target) = target else { continue };
            if out.last().is_some_and(|prev| prev.supplement_url() == url) {
                continue;
            }
            out.push(
                supplement_info(
                    &client,
                    &target,
                    &url,
                    version.as_deref(),
                    row.get::<_, Option<String>>(3).as_deref(),
                )
                .await,
            );
        }
        let found = std::sync::Arc::new(out);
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
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;

        // Mirrors sqlite/code_system.rs:1261-1345.
        // A supplement of a code system that is not case sensitive may
        // write a code in another case than the caller does: such spellings
        // are queried too, and what they bring is returned under the code
        // the caller asked about.
        let spellings = super::code_case::supplement_spellings(
            &client,
            &self.code_case_flags,
            supplement_urls,
            codes,
        )
        .await?;
        let asked = codes;
        let codes = &spellings.with_stored(asked);
        let rows = client
            .query(
                "SELECT c.code, cd.language, cd.use_system, cd.use_code, cd.value,
                        s.url, s.version
                   FROM concept_designations cd
                   JOIN concepts c ON c.id = cd.concept_id
                   JOIN code_systems s ON s.id = c.system_id
                  WHERE s.url = ANY($1)
                    AND s.content = 'supplement'
                    AND c.code = ANY($2)",
                &[&supplement_urls, &codes],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

        let mut out: std::collections::HashMap<String, Vec<ConceptDesignation>> =
            std::collections::HashMap::new();
        for row in rows {
            let code: String = row.get(0);
            let language: Option<String> = row.get(1);
            let use_system: Option<String> = row.get(2);
            let use_code: Option<String> = row.get(3);
            let value: String = row.get(4);
            let supp_url: String = row.get(5);
            let supp_ver: Option<String> = row.get(6);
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

        // A display the supplement gives a concept is a designation too: a
        // display of the code in the language of the supplement
        // (`CodeSystem.language`, which a supplement may leave out). It goes
        // before the supplement's designations for the code.
        let rows = client
            .query(
                "SELECT c.code, c.display, s.resource_json->>'language', s.url, s.version
                   FROM concepts c
                   JOIN code_systems s ON s.id = c.system_id
                  WHERE s.url = ANY($1)
                    AND s.content = 'supplement'
                    AND c.code = ANY($2)
                    AND c.display IS NOT NULL AND c.display <> ''",
                &[&supplement_urls, &codes],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        for row in rows {
            let code: String = row.get(0);
            let display: String = row.get(1);
            let language: Option<String> = row.get(2);
            let supp_url: String = row.get(3);
            let supp_ver: Option<String> = row.get(4);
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
        Ok(spellings.under_asked(out, asked))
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
        let client = self
            .pool
            .get()
            .await
            .map_err(|e| HtsError::StorageError(format!("Pool error: {}", error_chain(&e))))?;

        // Empty `properties` slice = "every property" (lookup wildcard mode).
        // Mirrors sqlite/code_system.rs:1347-1434.
        // A supplement of a code system that is not case sensitive may
        // write a code in another case than the caller does: such spellings
        // are queried too, and what they bring is returned under the code
        // the caller asked about.
        let spellings = super::code_case::supplement_spellings(
            &client,
            &self.code_case_flags,
            supplement_urls,
            codes,
        )
        .await?;
        let asked = codes;
        let codes = &spellings.with_stored(asked);
        let want_all_props = properties.is_empty();
        let rows = if want_all_props {
            client
                .query(
                    "SELECT c.code, cp.property, cp.value, cp.value_type
                       FROM concept_properties cp
                       JOIN concepts c ON c.id = cp.concept_id
                       JOIN code_systems s ON s.id = c.system_id
                      WHERE s.url = ANY($1)
                        AND s.content = 'supplement'
                        AND c.code = ANY($2)",
                    &[&supplement_urls, &codes],
                )
                .await
                .map_err(|e| HtsError::StorageError(error_chain(&e)))?
        } else {
            client
                .query(
                    "SELECT c.code, cp.property, cp.value, cp.value_type
                       FROM concept_properties cp
                       JOIN concepts c ON c.id = cp.concept_id
                       JOIN code_systems s ON s.id = c.system_id
                      WHERE s.url = ANY($1)
                        AND s.content = 'supplement'
                        AND c.code = ANY($2)
                        AND cp.property = ANY($3)",
                    &[&supplement_urls, &codes, &properties],
                )
                .await
                .map_err(|e| HtsError::StorageError(error_chain(&e)))?
        };

        let mut out: std::collections::HashMap<String, Vec<PropertyValue>> =
            std::collections::HashMap::new();
        for row in rows {
            let code: String = row.get(0);
            out.entry(code).or_default().push(PropertyValue {
                code: row.get(1),
                value: row.get(2),
                value_type: row.get(3),
                description: None,
            });
        }
        Ok(spellings.under_asked(out, asked))
    }
}

/// The [`SupplementInfo`] of a stored supplement. `case_sensitive` is what
/// the supplement states (`resource_json->>'caseSensitive'`). Only when it
/// states something is the code system it supplements read, to tell whether
/// the two agree ([`SupplementInfo::with_case_sensitivity`]); a supplement
/// whose code system is not stored has nothing to disagree with.
async fn supplement_info(
    client: &tokio_postgres::Client,
    supplements: &str,
    supplement_url: &str,
    supplement_version: Option<&str>,
    case_sensitive: Option<&str>,
) -> SupplementInfo {
    let info = SupplementInfo::from_canonical(supplements, supplement_url, supplement_version);
    let case_sensitive = match case_sensitive {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => return info,
    };
    match super::code_case::supplemented_case_sensitive(client, supplements).await {
        Some(code_system_states) => info.with_case_sensitivity(case_sensitive, code_system_states),
        None => info,
    }
}

/// Recursively walk `concept[]` arrays in a CodeSystem JSON value, accumulating
/// each concept whose `code` matches one of `codes` into `out`. Used to pull
/// the original concept JSON (with extensions, designations, properties) from
/// `resource_json` when that data isn't broken out into the SQL schema.
///
/// Mirrors `sqlite/code_system.rs:walk_concepts`.
fn walk_concepts(
    resource: &serde_json::Value,
    codes: &std::collections::HashSet<&str>,
    out: &mut std::collections::HashMap<String, serde_json::Value>,
) {
    let Some(concepts) = resource.get("concept").and_then(|c| c.as_array()) else {
        return;
    };
    for c in concepts {
        if let Some(code) = c.get("code").and_then(|v| v.as_str())
            && codes.contains(code)
            && !out.contains_key(code)
        {
            out.insert(code.to_string(), c.clone());
        }
        walk_concepts(c, codes, out);
    }
}

// ── Private DB helpers ─────────────────────────────────────────────────────────

/// Resolve a code system by URL, optional version, and optional date.
///
/// Returns `(id, name_or_url, version)`.
///
/// Mirrors the SQLite implementation: an unspecified version defaults to the
/// most recent (textual COALESCE-DESC), an explicit version with `.x` segments
/// (or a bare numeric prefix like `"1"`) matches the highest version that
/// shares the literal segments, and an exact version requires an exact match.
/// Read `content` for the row we actually resolved, keyed on its storage id.
///
/// Keyed on `id`, never on `url`: a canonical URL can have several rows, and the
/// caller has already chosen one. Re-deriving it from the URL is how the two
/// backends drifted apart.
async fn cs_content_for_system_id(
    client: &tokio_postgres::Client,
    system_id: &str,
) -> Option<String> {
    client
        .query_opt(
            "SELECT content FROM code_systems WHERE id = $1",
            &[&system_id],
        )
        .await
        .ok()
        .flatten()
        .and_then(|r| r.get::<_, Option<String>>(0))
}

async fn resolve_code_system(
    client: &tokio_postgres::Client,
    url: &str,
    version: Option<&str>,
    date: Option<&str>,
) -> Result<(String, String, Option<String>), HtsError> {
    // Ordering is the shared `cs_precedence_order_by` — identical text to the
    // SQLite resolver, so the two backends cannot disagree about which row wins.
    let sql = format!(
        "SELECT id, COALESCE(name, url), version
         FROM code_systems
         WHERE url = $1
           AND ($2::text IS NULL OR (resource_json->>'date') <= $2)
         ORDER BY {}",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    let rows = client
        .query(&sql, &[&url, &date])
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    if rows.is_empty() {
        return Err(HtsError::NotFound(format!("CodeSystem not found: {url}")));
    }
    let candidates: Vec<(String, String, Option<String>)> = rows
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();

    // SNOMED CT edition URIs, edition-only URIs and bare release dates.
    if let Some(ver) = version
        && let Some(chosen) =
            crate::snomed_edition::select(&candidates, |(_, _, v)| v.as_deref(), ver)
    {
        return chosen.cloned().ok_or_else(|| {
            HtsError::NotFound(format!("CodeSystem not found: {url} (version {ver})"))
        });
    }

    match version {
        Some(ver) if ver.contains(".x") || ver == "x" || is_short_version(ver) => {
            select_best_version_match(&candidates, ver).ok_or_else(|| {
                HtsError::NotFound(format!("CodeSystem not found: {url} (version {ver})"))
            })
        }
        Some(ver) if crate::backends::code_system_version_is_current(ver) => {
            Ok(candidates.into_iter().next().expect("non-empty checked"))
        }
        Some(ver) => candidates
            .into_iter()
            .find(|(_, _, v)| v.as_deref() == Some(ver))
            .ok_or_else(|| {
                HtsError::NotFound(format!("CodeSystem not found: {url} (version {ver})"))
            }),
        None => Ok(candidates.into_iter().next().expect("non-empty checked")),
    }
}

fn is_short_version(ver: &str) -> bool {
    !ver.contains('.') && ver.chars().all(|c| c.is_ascii_digit())
}

fn select_best_version_match(
    candidates: &[(String, String, Option<String>)],
    pattern: &str,
) -> Option<(String, String, Option<String>)> {
    let pattern_segments: Vec<&str> = pattern.split('.').collect();
    candidates
        .iter()
        .filter(|(_, _, v)| match v {
            Some(actual) => version_matches(actual, &pattern_segments),
            None => false,
        })
        .max_by(|a, b| a.2.cmp(&b.2))
        .cloned()
}

fn version_matches(actual: &str, pattern_segments: &[&str]) -> bool {
    let actual_segments: Vec<&str> = actual.split('.').collect();
    if pattern_segments.len() > actual_segments.len() {
        return false;
    }
    pattern_segments
        .iter()
        .zip(actual_segments.iter())
        .all(|(p, a)| *p == "x" || *p == *a)
}

/// A concept row resolved for `$validate-code` purposes — carries the literal
/// stored code so case-insensitive matches can echo the canonical form back to
/// the caller via `normalized_code`.
struct ValidateConcept {
    code: String,
    display: Option<String>,
}

/// Look up a concept scoped to a specific CS row (`system_id`) by literal
/// code. Use this when the caller has pinned a CS version and we need to
/// confirm the code exists in *that* row, not just somewhere under the URL.
async fn find_concept_by_system_id(
    client: &tokio_postgres::Client,
    system_id: &str,
    code: &str,
) -> Option<ValidateConcept> {
    let row = client
        .query_opt(
            "SELECT code, display FROM concepts
             WHERE system_id = $1 AND code = $2 LIMIT 1",
            &[&system_id, &code],
        )
        .await
        .ok()
        .flatten()?;
    Some(ValidateConcept {
        code: row.get(0),
        display: row.get(1),
    })
}

/// Look up a concept by CodeSystem URL + literal code. Walks all CS rows that
/// share `system_url` (handles URLs with multiple stored versions), preferring
/// the row whose `version` sorts highest.
async fn find_concept_by_url(
    client: &tokio_postgres::Client,
    system_url: &str,
    code: &str,
) -> Option<ValidateConcept> {
    let sql = format!(
        "SELECT c.code, c.display FROM concepts c \
         JOIN code_systems s ON s.id = c.system_id \
         WHERE s.url = $1 AND c.code = $2 \
         ORDER BY {} LIMIT 1",
        crate::backends::cs_precedence_order_by("s")
    );
    let row = client
        .query_opt(&sql, &[&system_url, &code])
        .await
        .ok()
        .flatten()?;
    Some(ValidateConcept {
        code: row.get(0),
        display: row.get(1),
    })
}

/// Look up a concept row by `(system_id, code)`.
///
/// Returns `(concept_id, display, definition)`.
async fn find_concept(
    client: &tokio_postgres::Client,
    system_id: &str,
    code: &str,
) -> Result<(i64, Option<String>, Option<String>), HtsError> {
    let rows = client
        .query(
            "SELECT id, display, definition FROM concepts
             WHERE system_id = $1 AND code = $2",
            &[&system_id, &code],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    let row = rows
        .into_iter()
        .next()
        .ok_or_else(|| HtsError::NotFound(format!("Concept not found: {code}")))?;

    Ok((row.get(0), row.get(1), row.get(2)))
}

/// [`find_concept`] for a code that may be written in another case than the
/// code system stores it in.
///
/// The code is looked for as written first. Only when that finds nothing and
/// the code system is not case sensitive is its stored spelling looked up
/// ([`super::code_case::stored_spelling`]). The last field is that spelling,
/// `None` when the code is stored as written.
#[allow(clippy::type_complexity)]
async fn find_concept_any_case(
    client: &tokio_postgres::Client,
    flags: &super::code_case::CaseFlags,
    system_id: &str,
    code: &str,
) -> Result<(i64, Option<String>, Option<String>, Option<String>), HtsError> {
    match find_concept(client, system_id, code).await {
        Ok((id, display, definition)) => Ok((id, display, definition, None)),
        Err(HtsError::NotFound(not_found)) => {
            match super::code_case::stored_spelling(client, Some(flags), system_id, code).await? {
                Some(stored) => {
                    let (id, display, definition) =
                        find_concept(client, system_id, &stored).await?;
                    Ok((id, display, definition, Some(stored)))
                }
                None => Err(HtsError::NotFound(not_found)),
            }
        }
        Err(other) => Err(other),
    }
}

/// Fetch all properties for a concept.
async fn fetch_properties(
    client: &tokio_postgres::Client,
    concept_id: i64,
) -> Result<Vec<PropertyValue>, HtsError> {
    let rows = client
        .query(
            "SELECT property, value_type, value
             FROM concept_properties WHERE concept_id = $1 ORDER BY property",
            &[&concept_id],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    Ok(rows
        .into_iter()
        .map(|row| PropertyValue {
            code: row.get(0),
            value_type: row.get(1),
            value: row.get(2),
            description: None,
        })
        .collect())
}

/// Synthesise hierarchy- and status-derived properties for `$lookup`.
///
/// Mirrors the SQLite backend implementation — see
/// [`super::super::sqlite::code_system::fetch_synthesised_properties`] for
/// rationale.
async fn fetch_synthesised_properties(
    client: &tokio_postgres::Client,
    system_id: &str,
    code: &str,
    stored: &[PropertyValue],
    requested: &RequestedProperties<'_>,
) -> Result<Vec<PropertyValue>, HtsError> {
    let mut out = Vec::new();

    // Parents — synthesised from concept_hierarchy. Skip when the concept
    // already carries explicit `parent` properties (the bundle importer
    // mirrors `parent` properties into concept_hierarchy, so synthesising
    // here would duplicate every stored parent edge).
    let stored_parent_codes: std::collections::HashSet<&str> = stored
        .iter()
        .filter(|p| p.code == "parent")
        .map(|p| p.value.as_str())
        .collect();
    let parent_rows = if !requested.wants("parent") {
        Vec::new()
    } else {
        client
            .query(
                "SELECT h.parent_code, c.display
             FROM concept_hierarchy h
             LEFT JOIN concepts c
                    ON c.system_id = h.system_id AND c.code = h.parent_code
             WHERE h.system_id = $1 AND h.child_code = $2
             ORDER BY h.parent_code",
                &[&system_id, &code],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?
    };
    for row in parent_rows {
        let parent_code: String = row.get(0);
        if stored_parent_codes.contains(parent_code.as_str()) {
            continue;
        }
        out.push(PropertyValue {
            code: "parent".into(),
            value_type: "code".into(),
            value: parent_code,
            description: row.get(1),
        });
    }

    // Children, the first ones by code; see
    // `RequestedProperties::bound_children`. Not those the concept states in
    // stored `child` properties, as for the parents above.
    if requested.wants("child") {
        let stored_child_codes: std::collections::HashSet<&str> = stored
            .iter()
            .filter(|p| p.code == "child")
            .map(|p| p.value.as_str())
            .collect();
        let mut children: Vec<PropertyValue> = client
            .query(
                "SELECT h.child_code, c.display
                 FROM concept_hierarchy h
                 LEFT JOIN concepts c
                        ON c.system_id = h.system_id AND c.code = h.child_code
                 WHERE h.system_id = $1 AND h.parent_code = $2
                 ORDER BY h.child_code
                 LIMIT $3",
                &[
                    &system_id,
                    &code,
                    &(crate::backends::MAX_LOOKUP_CHILDREN as i64 + 1),
                ],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?
            .into_iter()
            .map(|row| PropertyValue {
                code: "child".into(),
                value_type: "code".into(),
                value: row.get(0),
                description: row.get(1),
            })
            .filter(|child| !stored_child_codes.contains(child.value.as_str()))
            .collect();
        requested.bound_children(&mut children)?;
        out.extend(children);
    }

    // Inactive flag (only when not already stored explicitly).
    if requested.wants("inactive") && !stored.iter().any(|p| p.code == "inactive") {
        let row = client
            .query_one(
                "SELECT EXISTS (
                     SELECT 1 FROM concept_properties cp
                     JOIN concepts c ON c.id = cp.concept_id
                     WHERE c.system_id = $1
                       AND c.code = $2
                       AND cp.property = 'status'
                       AND cp.value IN ('retired', 'deprecated', 'withdrawn', 'inactive')
                 )",
                &[&system_id, &code],
            )
            .await
            .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
        let inactive: bool = row.get(0);
        out.push(PropertyValue {
            code: "inactive".into(),
            value_type: "boolean".into(),
            value: inactive.to_string(),
            description: None,
        });
    }

    Ok(out)
}

/// `(code, language, value)` rows of the parents and children of a concept, by
/// code.
type RelatedDesignations = std::collections::HashMap<String, Vec<(String, Option<String>, String)>>;

/// The language-tagged designations of the parents and children of `code`, as
/// `(code, language, value)` in stored order. Of the children, only the ones a
/// `$lookup` lists; see `RequestedProperties::bound_children`.
async fn fetch_related_designations(
    client: &tokio_postgres::Client,
    system_id: &str,
    code: &str,
) -> Result<RelatedDesignations, HtsError> {
    let rows = client
        .query(
            "SELECT c.code, d.language, d.value
             FROM concepts c
             JOIN concept_designations d ON d.concept_id = c.id
             WHERE c.system_id = $1
               AND d.language IS NOT NULL
               AND c.code IN (
                   SELECT parent_code FROM concept_hierarchy
                   WHERE system_id = $1 AND child_code = $2
                   UNION
                   SELECT child_code FROM (
                       SELECT child_code FROM concept_hierarchy
                       WHERE system_id = $1 AND parent_code = $2
                       ORDER BY child_code
                       LIMIT $3) AS listed)
             ORDER BY d.id",
            &[
                &system_id,
                &code,
                &(crate::backends::MAX_LOOKUP_CHILDREN as i64),
            ],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;
    let mut by_code = RelatedDesignations::new();
    for row in rows {
        let code: String = row.get(0);
        by_code
            .entry(code.clone())
            .or_default()
            .push((code, row.get(1), row.get(2)));
    }
    Ok(by_code)
}

/// Fetch all designations for a concept.
async fn fetch_designations(
    client: &tokio_postgres::Client,
    concept_id: i64,
) -> Result<Vec<DesignationValue>, HtsError> {
    let rows = client
        .query(
            "SELECT language, use_system, use_code, value
             FROM concept_designations WHERE concept_id = $1",
            &[&concept_id],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    Ok(rows
        .into_iter()
        .map(|row| DesignationValue {
            language: row.get(0),
            use_system: row.get(1),
            use_code: row.get(2),
            value: row.get(3),
            source: None,
        })
        .collect())
}

/// Designations for `code` matching `lang` (BCP-47-aware, see
/// [`crate::language::lang_matches`]) from stored versions of the canonical
/// `url` *other than* `exclude_system_id`, taken from the newest such version
/// that has any (insertion order within that version is preserved so
/// preferred terms stay first).
async fn fetch_designations_cross_version(
    client: &tokio_postgres::Client,
    url: &str,
    code: &str,
    exclude_system_id: &str,
    lang: &str,
) -> Result<Vec<DesignationValue>, HtsError> {
    let sql = format!(
        "SELECT cd.language, cd.use_system, cd.use_code, cd.value, COALESCE(s.version, '') \
         FROM concept_designations cd \
         JOIN concepts c ON c.id = cd.concept_id \
         JOIN code_systems s ON s.id = c.system_id \
         WHERE s.url = $1 AND c.code = $2 AND s.id <> $3 \
         ORDER BY {}, cd.id",
        crate::backends::cs_precedence_order_by("s")
    );
    let rows = client
        .query(&sql, &[&url, &code, &exclude_system_id])
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    // Language matching happens here rather than in SQL so the RFC 4647
    // fallback rules (`de-DE` → `de`, `de` → `de-CH`) apply.
    let lang_ok = |row: &tokio_postgres::Row| {
        row.get::<_, Option<String>>(0)
            .is_some_and(|l| crate::language::lang_matches(lang, &l))
    };
    let newest: String = match rows.iter().find(|r| lang_ok(r)) {
        Some(row) => row.get(4),
        None => return Ok(Vec::new()),
    };
    Ok(rows
        .into_iter()
        .filter(|row| row.get::<_, String>(4) == newest && lang_ok(row))
        .map(|row| DesignationValue {
            language: row.get(0),
            use_system: row.get(1),
            use_code: row.get(2),
            value: row.get(3),
            source: None,
        })
        .collect())
}

/// Return `true` if `ancestor_code` is a (possibly indirect) ancestor of
/// `descendant_code` within the given code system.
///
/// Uses a recursive CTE to walk up the parent chain.
pub(super) async fn check_ancestor(
    client: &tokio_postgres::Client,
    system_id: &str,
    ancestor_code: &str,
    descendant_code: &str,
) -> Result<bool, HtsError> {
    let rows = client
        .query(
            "WITH RECURSIVE ancestors(code) AS (
                 SELECT parent_code
                 FROM   concept_hierarchy
                 WHERE  system_id = $1 AND child_code = $3
                 UNION
                 SELECT h.parent_code
                 FROM   concept_hierarchy h
                 INNER JOIN ancestors a ON a.code = h.child_code
                 WHERE  h.system_id = $1
             )
             SELECT 1 FROM ancestors WHERE code = $2 LIMIT 1",
            &[&system_id, &ancestor_code, &descendant_code],
        )
        .await
        .map_err(|e| HtsError::StorageError(error_chain(&e)))?;

    Ok(!rows.is_empty())
}

/// Build a minimal synthetic FHIR resource JSON when `resource_json` is absent.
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
