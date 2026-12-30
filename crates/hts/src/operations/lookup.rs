//! Handlers for `CodeSystem/$lookup` — both type-level and instance-level.
//!
//! The lookup operation returns display name, designations, and arbitrary
//! concept properties for a single code in a given code system.  Two
//! addressing styles are supported:
//!
//! * **Type-level** — `GET /CodeSystem/$lookup?system=<url>&code=<code>` /
//!   `POST /CodeSystem/$lookup` with a FHIR `Parameters` body.
//! * **Instance-level** — `GET /CodeSystem/{id}/$lookup?code=<code>` /
//!   `POST /CodeSystem/{id}/$lookup` — selects the exact stored resource
//!   by `id`, then delegates to the same logic as the type-level endpoint.
//!
//! ## Response shape
//!
//! All variants return a FHIR `Parameters` resource.  The mandatory `name`
//! parameter carries the CodeSystem's human name; optional parameters include
//! `version`, `display`, `property` (multi-valued), and `designation`
//! (multi-valued with language/use/value parts).
//!
//! ## FHIR specification
//!
//! <https://hl7.org/fhir/codesystem-operation-lookup.html>

use axum::{
    Json,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, header},
    response::Response,
};
use helios_persistence::tenant::TenantContext;
use serde_json::{Value, json};

use std::sync::Arc;

use super::supplements::{
    applicable_global_supplements, canonical_url, supplement_not_found, supplement_wrong_version,
};
use crate::error::HtsError;
use crate::language::requested_languages;
use crate::state::{AppState, CacheEpoch, LookupHandlerCache, NotFoundCache};
use crate::traits::{SupplementInfo, TerminologyBackend};
use crate::types::{DesignationValue, LookupRequest, PropertyValue, ResourceIdentity};

use super::format::{fhir_respond, negotiate_format};
use super::params::{
    collect_str_params, extract_coding_full, extract_parameter_array, find_str_param,
    parse_query_string, property_value_part, query_params_to_fhir_params,
    split_versioned_canonical,
};
use super::reserved_code_space;

/// Parameters `$lookup` reads. A request carrying any other name is answered
/// without the handler caches, so a parameter the operation ignores cannot
/// mint a cache entry per value.
const LOOKUP_CACHE_PARAMS: &[&str] = &[
    "system",
    "code",
    "version",
    "displayLanguage",
    "expression",
    "property",
    "date",
    "useSupplement",
];

/// Build a canonical cache key for a `$lookup` request from its normalised
/// FHIR Parameters array.  Returns `None` when caching MUST be skipped:
///
/// * Any param carries a `resource` field — `$lookup` doesn't normally accept
///   inline resources, but defensively bail to keep the key compact.
/// * A param is missing its `name` (malformed input — slow path will reject).
/// * A param is not one of [`LOOKUP_CACHE_PARAMS`].
///
/// `_format` is left out of the key: it arrives here from a GET query string,
/// and the response format is applied after the cached value is produced.
///
/// Otherwise produces a string of compact-JSON fragments sorted by `name`,
/// pipe-separated.  Identical canonical inputs always collide on the same
/// key; semantically equivalent inputs that differ only in field order would
/// miss (worst case = a cold miss, never a wrong response).  Mirrors
/// `build_validate_code_cache_key` / `build_expand_cache_key`.
fn build_lookup_cache_key(params: &[Value]) -> Option<String> {
    let mut frags: Vec<(String, String)> = Vec::with_capacity(params.len());
    for p in params {
        let name = match p.get("name").and_then(|v| v.as_str()) {
            Some(n) => n,
            None => return None,
        };
        if p.get("resource").is_some() {
            return None;
        }
        if name == "_format" {
            continue;
        }
        if !LOOKUP_CACHE_PARAMS.contains(&name) {
            return None;
        }
        let frag = match serde_json::to_string(p) {
            Ok(s) => s,
            Err(_) => return None,
        };
        frags.push((name.to_string(), frag));
    }
    frags.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::with_capacity(frags.iter().map(|(_, f)| f.len() + 1).sum());
    for (i, (_, f)) in frags.iter().enumerate() {
        if i > 0 {
            out.push('|');
        }
        out.push_str(f);
    }
    Some(out)
}

/// Fetch a cached `$lookup` response by canonical key.
fn lookup_cache_get(cache: &LookupHandlerCache, key: &str) -> Option<Arc<Value>> {
    cache.read().ok()?.get(key).cloned()
}

/// Insert a successfully-built `$lookup` response into the per-AppState cache.
/// The entry is dropped silently when the cache refuses it (see
/// [`crate::state::BoundedCache::insert`]) or when a terminology write landed
/// since `epoch` was taken.
fn lookup_cache_put(
    cache: &LookupHandlerCache,
    epoch: &CacheEpoch,
    key: String,
    value: Arc<Value>,
) {
    if let Ok(mut guard) = cache.write() {
        if !epoch.is_current() {
            return;
        }
        guard.insert(key, value);
    }
}

/// The NotFound message a previous identical request produced, if that
/// request is in the negative cache.
fn lookup_not_found_get(cache: &NotFoundCache, key: &str) -> Option<String> {
    cache.read().ok()?.get(key).cloned()
}

/// Record that a canonical request key resolved to `NotFound(message)` so
/// subsequent identical requests can short-circuit with the same message
/// until the next terminology write wipes the cache. Bounded to
/// [`crate::state::NOT_FOUND_CACHE_MAX`] entries so an adversary probing many unique
/// codes cannot grow the cache without bound. The key is the caller's whole
/// parameter set, so one above [`crate::state::CACHE_MAX_KEY_BYTES`] is not
/// remembered ([`crate::state::BoundedCache::insert`] refuses it): the entry
/// count alone would let each of those entries be as large as the request
/// body.
fn lookup_not_found_put(cache: &NotFoundCache, epoch: &CacheEpoch, key: String, message: String) {
    if let Ok(mut guard) = cache.write() {
        if epoch.is_current() {
            guard.insert(key, message);
        }
    }
}

/// Core lookup logic shared by all four public handlers.
///
/// Extracts `system`, `code`, and optional parameters (`version`,
/// `displayLanguage`, `expression`, `property`, `date`) from the normalised
/// `params` list, delegates to [`TerminologyBackend::lookup`], and assembles
/// the FHIR `Parameters` response.
///
/// ## Parameters
/// - `state` — application state holding the terminology backend.
/// - `params` — normalised FHIR parameter list (name/value pairs as JSON
///   objects).  Both POST body and GET query string params flow through this
///   function after normalisation by their respective callers.
///
/// ## Returns
/// A `serde_json::Value` representing a FHIR `Parameters` resource, or an
/// [`HtsError`] (400 when `system`/`code` are missing, 404 when the code is
/// not found, 501 when `expression` is supplied).
async fn process_lookup<B: TerminologyBackend>(
    state: &AppState<B>,
    params: Vec<Value>,
) -> Result<Value, HtsError> {
    process_lookup_selected(state, params, None).await
}

/// Replaces the `coding` parameter with the `system`, `code` and `version` it
/// stands for: FHIR lets a caller name the concept either way.
///
/// A request with a `code` keeps it, and a `system` or `version` it gives beside
/// a `coding` (an instance-level request gives its CodeSystem's) must be the
/// coding's.
fn code_from_coding(params: &mut Vec<Value>) -> Result<(), HtsError> {
    if find_str_param(params, "code").is_some() {
        return Ok(());
    }
    let Some((system, code, _, version)) = extract_coding_full(params, "coding") else {
        return Ok(());
    };
    params.retain(|param| {
        !matches!(
            param.get("name").and_then(Value::as_str),
            Some("coding" | "valueCoding")
        )
    });
    for (name, key, value) in [
        ("system", "valueUri", Some(system)),
        ("version", "valueString", version),
        ("code", "valueCode", Some(code)),
    ] {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            continue;
        };
        match find_str_param(params, name) {
            Some(given) if given != value => {
                return Err(HtsError::InvalidRequest(format!(
                    "The '{name}' of the coding ('{value}') is not the one of the request \
                     ('{given}')"
                )));
            }
            Some(_) => {}
            None => params.push(json!({ "name": name, key: value })),
        }
    }
    super::params::ensure_scalar_params_within_limit(params)
}

async fn process_lookup_selected<B: TerminologyBackend>(
    state: &AppState<B>,
    mut params: Vec<Value>,
    instance: Option<&ResourceIdentity>,
) -> Result<Value, HtsError> {
    super::params::ensure_scalar_params_within_limit(&params)?;
    crate::modifiers::ensure_request_usable(state, &params).await?;
    code_from_coding(&mut params)?;
    // `system=X|V` is looked up as `system=X` + `version=V` (#2122). Done
    // before the cache key so both spellings share one entry.
    if instance.is_none() {
        split_versioned_canonical(&mut params, "system", "version");
    }
    // ── Handler-level response cache ─────────────────────────────────────────
    // Skips supplement resolution, the backend `lookup` call, the
    // `code_system_language` lookup, and FHIR Parameters assembly when the
    // same canonical params have produced a response earlier in this
    // AppState's lifetime.  Cleared on every bundle import / CRUD write via
    // `clear_expand_cache`. LK01-04 hot path: each of 2 000 distinct codes is
    // hit ~hundreds of times by 50 VUs over a 30 s run, so the warm-hit ratio
    // is overwhelmingly favourable.
    let cache_key = build_lookup_cache_key(&params).map(|key| {
        // Keep exact unversioned instances separate from canonical/latest calls.
        serde_json::to_string(&(instance.map(|selected| &selected.id), key))
            .expect("lookup cache key contains only strings")
    });
    if let Some(ref key) = cache_key {
        // ── Iter 7i: positive cache first, then negative cache ──────────
        // LK05's pool of nonexistent codes hits the same ~200 keys
        // repeatedly across 50 VUs over 30 s. The positive cache always
        // misses on these. Without the negative cache, each request paid
        // for supplement resolution + backend lookup + the synthesized
        // designation assembly. With it, a warm-hit on the negative cache
        // returns NotFound in a few μs.
        if let Some(cached) = lookup_cache_get(&state.lookup_handler_cache, key) {
            return Ok((*cached).clone());
        }
        // The cache keeps the message of the miss it recorded (an unknown
        // code and an unknown CodeSystem read differently), so the cached
        // answer is the one a fresh miss would give.
        if let Some(message) = lookup_not_found_get(&state.lookup_not_found_cache, key) {
            return Err(HtsError::NotFound(message));
        }
    }
    // Taken before the store is read: a write that lands while this request
    // runs must keep its result out of the caches.
    let epoch = state.cache_epoch();
    let result = process_lookup_inner(state, params, instance).await;
    match (&result, cache_key) {
        (Ok(value), Some(key)) => {
            lookup_cache_put(
                &state.lookup_handler_cache,
                &epoch,
                key,
                Arc::new(value.clone()),
            );
        }
        (Err(HtsError::NotFound(message)), Some(key)) => {
            lookup_not_found_put(&state.lookup_not_found_cache, &epoch, key, message.clone());
        }
        _ => {}
    }
    result
}

async fn process_lookup_inner<B: TerminologyBackend>(
    state: &AppState<B>,
    params: Vec<Value>,
    instance: Option<&ResourceIdentity>,
) -> Result<Value, HtsError> {
    let system = find_str_param(&params, "system")
        .ok_or_else(|| HtsError::InvalidRequest("Missing required parameter: system".into()))?;

    let code = find_str_param(&params, "code")
        .ok_or_else(|| HtsError::InvalidRequest("Missing required parameter: code".into()))?;

    let req = LookupRequest {
        selected_code_system_id: instance.map(|selected| selected.id.clone()),
        system: system.clone(),
        code: code.clone(),
        version: find_str_param(&params, "version"),
        display_language: find_str_param(&params, "displayLanguage"),
        expression: find_str_param(&params, "expression"),
        properties: collect_str_params(&params, "property"),
        date: find_str_param(&params, "date"),
        use_supplements: collect_str_params(&params, "useSupplement"),
    };

    let ctx = TenantContext::system();

    // ── Resolve supplements ──────────────────────────────────────────────────
    // Accept either valueCanonical or valueUri on `useSupplement`. For each,
    // verify it points at a stored CodeSystem with `content=supplement` whose
    // `supplements` URL matches the lookup `system`. Mismatches and unknown
    // supplements both reject with NotFound (issue.code=not-found) per the
    // IG fixtures.
    let supplement_inputs: Vec<String> = collect_supplement_inputs(&params);
    let mut applied_supplements: Vec<SupplementInfo> = Vec::new();
    for raw in &supplement_inputs {
        let bare = canonical_url(raw);
        match state.backend().supplement_target(&ctx, bare).await? {
            Some(info) if info.targets(&system) => {
                info.usable()?;
                applied_supplements.push(info)
            }
            _ => return Err(supplement_not_found(bare)),
        }
    }
    let display_language = req.display_language.clone();
    // What is needed to answer for a code the code system does not define
    // and reserves a code space for. A lookup as of a `date` is about what
    // the code system defined then.
    let reserved_lookup = req.date.is_none().then(|| {
        let version = match instance {
            Some(selected) => selected.version.clone(),
            None => req.version.clone(),
        };
        (version, req.properties.clone())
    });

    let mut resp = match state.backend().lookup(&ctx, req).await {
        Ok(resp) => resp,
        Err(HtsError::NotFound(message)) => {
            let Some((version, properties)) = reserved_lookup else {
                return Err(HtsError::NotFound(message));
            };
            // A code in a reserved code space is a code of the code system,
            // whether or not anything defines it. Only a lookup that found
            // nothing gets here, and it costs no statement when the code
            // system reserves no code space.
            match reserved_code_space::resolve(
                state.backend(),
                &ctx,
                &system,
                version.as_deref(),
                &code,
                &applied_supplements,
            )
            .await?
            {
                Some(reserved) => reserved_code_space::lookup_response(&reserved, &properties),
                None => return Err(HtsError::NotFound(message)),
            }
        }
        Err(other) => return Err(other),
    };

    // A supplement whose `supplements` canonical names a version only applies
    // to that version of the code system. The version in use is only known
    // once the code system has been resolved.
    for info in &applied_supplements {
        if !info.applies_to_version(resp.version.as_deref()) {
            return Err(supplement_wrong_version(
                info,
                &system,
                resp.version.as_deref(),
            ));
        }
    }
    // Global supplements are used whether or not the request refers to them.
    let global_supplements = applicable_global_supplements(
        state.backend(),
        &ctx,
        &system,
        resp.version.as_deref(),
        &applied_supplements,
    )
    .await?;
    // True when the code system itself has a display in the language asked
    // for: one of its designations (the backend has already made that one the
    // display, and kept only the designations in the language).
    let requested = requested_languages(display_language.as_deref());
    let base_designation_in_language = resp
        .designations
        .iter()
        .any(|d| d.language.as_deref().is_some_and(|l| requested.matches(l)));

    // Surface the default display as a synthesised "preferredForLanguage"
    // designation tagged with the CodeSystem's primary language. The IG
    // `parameters/parameters-lookup-supplement-*` fixtures expect this row,
    // and `simple/simple-lookup*` accepts it as optional.
    //
    // This used to call `CodeSystemOperations::search(...)` which selected
    // and parsed the entire `resource_json` blob just to read `.language` —
    // the dominant cost on the LK01-04 hot path under 50-VU load. The
    // dedicated trait method runs ONE `json_extract` query and is memoised
    // in a process-wide cache.
    let cs_language = if let Some(selected) = instance {
        selected.language.clone()
    } else {
        state
            .backend()
            .code_system_language(&ctx, &system)
            .await
            .ok()
            .flatten()
    };
    // The display that is in the code system's language is the concept's
    // own, not a designation that `displayLanguage` made the display.
    // Both backends always set it, so there is no falling back to
    // `resp.display`, which may be a translation.
    let own_display = resp.default_display.clone();
    // A designation that states no language is in the language of the code
    // system, as the display is.
    if let Some(lang) = cs_language.as_deref() {
        for designation in &mut resp.designations {
            if designation.language.is_none() {
                designation.language = Some(lang.to_string());
            }
        }
    }
    if let (Some(lang), Some(disp)) = (cs_language.as_deref(), own_display) {
        let already = resp
            .designations
            .iter()
            .any(|d| d.language.as_deref() == Some(lang) && d.value == disp);
        if !already {
            resp.designations.push(DesignationValue {
                language: Some(lang.to_string()),
                use_system: None,
                use_code: None,
                value: disp,
                source: None,
            });
        }
    }

    let display_in_cs_language = cs_language
        .as_deref()
        .is_some_and(|cs_lang| requested.matches(cs_lang));
    // A display in another language is looked for in the supplements when
    // the code system has none in the language asked for.
    let wants_supplement_display =
        !requested.tags.is_empty() && !base_designation_in_language && !display_in_cs_language;
    let mut display_from_supplement = false;
    // The global supplements that contribute to this response. Only those
    // are reported as `used-supplement`; a referenced one always is.
    let mut used_global_supplements: Vec<&SupplementInfo> = Vec::new();

    // Merge supplement designations and properties (matched on concept code).
    if !applied_supplements.is_empty() || !global_supplements.is_empty() {
        // The lookup keys for the supplement queries are the supplement CS
        // URLs themselves (not their `supplements` targets).
        let bare_supp_urls: Vec<String> = applied_supplements
            .iter()
            .chain(&global_supplements)
            .map(|s| s.supplement_url().to_string())
            .collect();
        // The codes the `parent` and `child` properties name are fetched
        // too: their descriptions are displays of those codes.
        let mut codes = vec![code.clone()];
        if wants_supplement_display {
            for p in &resp.properties {
                if matches!(p.code.as_str(), "parent" | "child") && !codes.contains(&p.value) {
                    codes.push(p.value.clone());
                }
            }
        }

        // Designations: tag with `source = "url|version"` (set by the
        // backend). Append AFTER base designations so the IG fixture order
        // (base first, supplement last) is preserved.
        let supp_desigs = state
            .backend()
            .supplement_designations(&ctx, &bare_supp_urls, &codes)
            .await
            .unwrap_or_default();
        if let Some(list) = supp_desigs.get(&code) {
            for d in list {
                if let Some(global) = global_supplements
                    .iter()
                    .find(|g| d.source.as_deref() == Some(g.supplement_canonical.as_str()))
                {
                    if !used_global_supplements.contains(&global) {
                        used_global_supplements.push(global);
                    }
                }
                resp.designations.push(DesignationValue {
                    language: d.language.clone(),
                    use_system: d.use_system.clone(),
                    use_code: d.use_code.clone(),
                    value: d.value.clone(),
                    source: d.source.clone(),
                });
            }
        }
        if wants_supplement_display {
            // The languages are tried in the order the request lists them.
            let in_language = |for_code: &str| -> Option<String> {
                let list = supp_desigs.get(for_code)?;
                requested.tags.iter().find_map(|lang| {
                    crate::language::best_lang_match_index(
                        lang,
                        list.iter().map(|d| d.language.as_deref()),
                    )
                    .map(|idx| list[idx].value.clone())
                })
            };
            if let Some(display) = in_language(&code) {
                resp.display = Some(display);
                display_from_supplement = true;
            }
            for p in &mut resp.properties {
                if matches!(p.code.as_str(), "parent" | "child") {
                    if let Some(display) = in_language(&p.value) {
                        p.description = Some(display);
                    }
                }
            }
        }

        // Properties: when the caller asks for specific properties, scope
        // the supplement query to those names. Otherwise (no filter or
        // wildcard `*`) pass an empty list to mean "all properties".
        let requested_props_raw = collect_str_params(&params, "property");
        let want_all =
            requested_props_raw.is_empty() || requested_props_raw.iter().any(|p| p == "*");
        let prop_filter: Vec<String> = if want_all {
            Vec::new()
        } else {
            requested_props_raw
        };
        let codes = vec![code.clone()];
        // One query per supplement, so that a global supplement that adds a
        // property can be told from one that adds nothing.
        for info in applied_supplements.iter().chain(&global_supplements) {
            let supp_props = state
                .backend()
                .supplement_property_values(
                    &ctx,
                    &[info.supplement_url().to_string()],
                    &codes,
                    &prop_filter,
                )
                .await
                .unwrap_or_default();
            let Some(list) = supp_props.get(&code) else {
                continue;
            };
            if list.is_empty() {
                continue;
            }
            if global_supplements.contains(info) && !used_global_supplements.contains(&info) {
                used_global_supplements.push(info);
            }
            // The value keeps the type the supplement gives it (a
            // `valueCode` stays a code), as a property of the code system
            // itself does.
            resp.properties.extend(list.iter().cloned());
        }
    }

    // Say so when a display language was asked for and the display is in
    // another one: the code system states its language, it is not the one
    // asked for, and neither it nor a supplement in use has a designation in
    // that language. `displayLanguage` may list several languages: one that
    // is satisfied is enough, and a wildcard (`*`) accepts any language.
    let language_warning = match (display_language.as_deref(), cs_language.as_deref()) {
        (Some(lang), Some(cs_lang))
            if !requested.tags.is_empty()
                && !requested.wildcard
                && !display_in_cs_language
                && !base_designation_in_language
                && !display_from_supplement =>
        {
            let canonical = match resp.version.as_deref() {
                Some(v) => format!("{system}|{v}"),
                None => system.clone(),
            };
            Some(format!(
                "There is no display in the language '{lang}' for the code '{code}' in \
                 {canonical}, so the display is in the default language '{cs_lang}'"
            ))
        }
        _ => None,
    };

    // ── Build FHIR Parameters response ─────────────────────────────────────────
    let mut parameter: Vec<Value> = vec![json!({"name": "name", "valueString": resp.name})];

    if let Some(ver) = resp.version {
        parameter.push(json!({"name": "version", "valueString": ver}));
    }

    if let Some(display) = resp.display {
        parameter.push(json!({"name": "display", "valueString": display}));
    }

    // What `property` asks for beside the properties of the concept. With no
    // `property` the server chooses, and returns the definition and the
    // designations; `*` asks for everything; a list asks for what it names,
    // and a name the server does not know is ignored.
    let requested_properties = collect_str_params(&params, "property");
    let asks_everything = requested_properties.iter().any(|p| p == "*");
    let asks = |name: &str| {
        requested_properties.is_empty()
            || asks_everything
            || requested_properties.iter().any(|p| p == name)
    };

    // Top-level concept definition (free-form text from concepts.definition).
    if let Some(def) = resp.definition.filter(|_| asks("definition")) {
        parameter.push(json!({"name": "definition", "valueString": def}));
    }

    // Echo back the system + code so the IG fixtures can confirm what we
    // looked up.
    parameter.push(json!({"name": "system", "valueUri": system}));
    parameter.push(json!({"name": "code", "valueCode": code}));

    // A concept that is not selectable always says so, with `abstract` and
    // the `notSelectable` property, whatever was asked for. One that is
    // selectable says so when asked: by `*`, or by name.
    let has_not_selectable = resp.properties.iter().any(|p| p.code == "notSelectable");
    let not_selectable = resp.not_selectable
        || resp
            .properties
            .iter()
            .any(|p| p.code == "notSelectable" && p.value == "true");
    let asked_for_selectable = !requested_properties.is_empty()
        && (asks_everything
            || requested_properties
                .iter()
                .any(|p| p == "notSelectable" || p == "abstract"));
    if not_selectable || asked_for_selectable {
        parameter.push(json!({"name": "abstract", "valueBoolean": not_selectable}));
        if !has_not_selectable {
            resp.properties.push(PropertyValue {
                code: "notSelectable".into(),
                value_type: "boolean".into(),
                value: not_selectable.to_string(),
                description: None,
            });
        }
    }

    for prop in resp.properties {
        let value_part = property_value_part(&prop.value_type, &prop.value)?;
        let mut parts = vec![json!({"name": "code", "valueCode": prop.code}), value_part];
        if let Some(desc) = prop.description {
            parts.push(json!({"name": "description", "valueString": desc}));
        }
        parameter.push(json!({"name": "property", "part": parts}));
    }

    if !asks("designation") {
        resp.designations.clear();
    }
    for desig in resp.designations {
        let mut parts: Vec<Value> = vec![];

        if let Some(lang) = desig.language {
            parts.push(json!({"name": "language", "valueCode": lang}));
        }

        if desig.use_system.is_some() || desig.use_code.is_some() {
            parts.push(json!({
                "name": "use",
                "valueCoding": {
                    "system": desig.use_system,
                    "code": desig.use_code
                }
            }));
        }

        // FHIR `designation.source` part — points at the supplement CS
        // (`url|version`) that contributed this designation. Only present
        // for supplement-derived rows; base CS designations carry no source.
        if let Some(src) = desig.source {
            parts.push(json!({"name": "source", "valueCanonical": src}));
        }

        parts.push(json!({"name": "value", "valueString": desig.value}));
        parameter.push(json!({"name": "designation", "part": parts}));
    }

    // ── used-supplement parameters ───────────────────────────────────────────
    // Echo each applied supplement as a `used-supplement` parameter so the
    // caller can see which supplements actually contributed to the response
    // (matches IG fixture `parameters-lookup-supplement-good-response`).
    for info in applied_supplements.iter().chain(used_global_supplements) {
        parameter.push(json!({
            "name": "used-supplement",
            "valueCanonical": info.supplement_canonical,
        }));
    }
    if let Some(text) = language_warning {
        parameter.push(json!({"name": "warning", "valueString": text}));
    }

    Ok(json!({
        "resourceType": "Parameters",
        "parameter": parameter
    }))
}

/// `POST /CodeSystem/$lookup`
///
/// Accepts a FHIR `Parameters` body.  The `system` (CodeSystem URL) and `code`
/// parameters are required; `version`, `displayLanguage`, `property`, and
/// `date` are optional.  Content negotiation via `Accept` header or `_format`
/// query parameter selects JSON or XML output.
pub async fn lookup_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let mut params = extract_parameter_array(&body)?;
    let language_from_header = inject_display_language(&headers, &mut params);
    let value = super::on_request_state!(&state, &params, |st| process_lookup(st, params).await)?;
    Ok(fhir_respond(
        without_header_language_warning(value, language_from_header),
        format,
    ))
}

/// `GET /CodeSystem/$lookup?system=<url>&code=<code>`
///
/// URL query parameters are mapped to FHIR `Parameters` name/value pairs and
/// then processed identically to the POST form.  `system`, `version`,
/// `displayLanguage`, `property`, and `date` are all accepted.
pub async fn get_lookup_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let pairs = parse_query_string(raw.as_deref().unwrap_or(""));
    let mut params = query_params_to_fhir_params(pairs);
    let language_from_header = inject_display_language(&headers, &mut params);
    let value = super::on_request_state!(&state, &params, |st| process_lookup(st, params).await)?;
    Ok(fhir_respond(
        without_header_language_warning(value, language_from_header),
        format,
    ))
}

/// Apply the `Accept-Language` header as `displayLanguage` when the request
/// has no such parameter. Returns `true` when the language came from the
/// header.
fn inject_display_language(headers: &HeaderMap, params: &mut Vec<Value>) -> bool {
    let has_parameter = |params: &[Value]| {
        params
            .iter()
            .any(|p| p.get("name").and_then(|v| v.as_str()) == Some("displayLanguage"))
    };
    let asked_by_parameter = has_parameter(params);
    crate::operations::expand::inject_accept_language(headers, params);
    !asked_by_parameter && has_parameter(params)
}

/// Drop the `warning` that there is no display in the language asked for
/// when the language was not asked for with `displayLanguage`, but came from
/// the `Accept-Language` header: clients send that header with every request,
/// so a display in another language is not worth a warning there.
fn without_header_language_warning(mut value: Value, language_from_header: bool) -> Value {
    if language_from_header {
        if let Some(parameters) = value.get_mut("parameter").and_then(Value::as_array_mut) {
            parameters.retain(|p| p.get("name").and_then(Value::as_str) != Some("warning"));
        }
    }
    value
}

/// Collect every `useSupplement` input from a Parameters body, accepting
/// either `valueCanonical` or `valueUri`. Returns the raw values so callers
/// can later strip an optional `|version` suffix when looking up the CS.
fn collect_supplement_inputs(params: &[Value]) -> Vec<String> {
    params
        .iter()
        .filter(|p| p.get("name").and_then(|v| v.as_str()) == Some("useSupplement"))
        .filter_map(|p| {
            p.get("valueCanonical")
                .or_else(|| p.get("valueUri"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .collect()
}

/// Replace canonical selectors with the exact route-selected identity.
fn inject_instance(mut params: Vec<Value>, instance: &ResourceIdentity) -> Vec<Value> {
    // The route identifies the resource; a caller cannot redirect it by URL or
    // version. In particular, no version on this row must not mean latest.
    params.retain(|p| {
        !matches!(
            p.get("name").and_then(Value::as_str),
            Some("system" | "version")
        )
    });
    params.push(json!({"name": "system", "valueUri": instance.url}));
    if let Some(version) = &instance.version {
        params.push(json!({"name": "version", "valueString": version}));
    }
    params
}

/// `POST /CodeSystem/{id}/$lookup`
///
/// Selects the exact CodeSystem by logical `id`, overrides conflicting
/// canonical selectors, and delegates to the shared lookup pipeline.
///
/// Returns 404 when no CodeSystem with the given `id` is found.
pub async fn lookup_by_id_post<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let instance = state
        .backend()
        .resource_identity_by_id("CodeSystem", &id)?
        .ok_or_else(|| HtsError::NotFound(format!("CodeSystem/{id}")))?;

    let raw_params = super::params::optional_parameter_array(body.as_ref().map(|Json(v)| v))?;
    let mut params = inject_instance(raw_params, &instance);
    let language_from_header = inject_display_language(&headers, &mut params);
    let value = super::on_request_state!(&state, &params, |st| {
        process_lookup_selected(st, params, Some(&instance)).await
    })?;
    Ok(fhir_respond(
        without_header_language_warning(value, language_from_header),
        format,
    ))
}

/// `GET /CodeSystem/{id}/$lookup?code=<code>`
///
/// Instance-level GET variant.  Selects the exact CodeSystem by its FHIR logical `id`
/// and merges its identity with the query-string parameters before
/// dispatching to the shared lookup pipeline.
///
/// Returns 404 when no CodeSystem with the given `id` is found.
pub async fn get_lookup_by_id<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let instance = state
        .backend()
        .resource_identity_by_id("CodeSystem", &id)?
        .ok_or_else(|| HtsError::NotFound(format!("CodeSystem/{id}")))?;

    let pairs = parse_query_string(raw.as_deref().unwrap_or(""));
    let params = query_params_to_fhir_params(pairs);
    let mut params = inject_instance(params, &instance);
    let language_from_header = inject_display_language(&headers, &mut params);
    let value = super::on_request_state!(&state, &params, |st| {
        process_lookup_selected(st, params, Some(&instance)).await
    })?;
    Ok(fhir_respond(
        without_header_language_warning(value, language_from_header),
        format,
    ))
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {

    #[test]
    fn negative_cache_does_not_remember_an_oversized_key() {
        let state = crate::state::AppState::new(
            crate::backends::sqlite::SqliteTerminologyBackend::in_memory().unwrap(),
        );
        let cache = &state.lookup_not_found_cache;
        let epoch = state.cache_epoch();
        let at_limit = "k".repeat(crate::state::CACHE_MAX_KEY_BYTES);
        let over_limit = "k".repeat(crate::state::CACHE_MAX_KEY_BYTES + 1);
        super::lookup_not_found_put(cache, &epoch, at_limit.clone(), "m".into());
        super::lookup_not_found_put(cache, &epoch, over_limit.clone(), "m".into());
        let guard = cache.read().unwrap();
        assert!(
            guard.get(&at_limit).is_some(),
            "a key at the limit is remembered"
        );
        assert!(guard.get(&over_limit).is_none(), "a key above it is not");
        assert_eq!(guard.len(), 1);
    }

    /// A hit or a miss computed before a terminology write is not cached
    /// after it.
    #[test]
    fn a_result_computed_before_a_write_is_not_cached_after_it() {
        let state = crate::state::AppState::new(
            crate::backends::sqlite::SqliteTerminologyBackend::in_memory().unwrap(),
        );
        let before = state.cache_epoch();
        state.clear_expand_cache(); // the write
        let value = Arc::new(json!({}));
        lookup_cache_put(
            &state.lookup_handler_cache,
            &before,
            "k".into(),
            value.clone(),
        );
        lookup_not_found_put(
            &state.lookup_not_found_cache,
            &before,
            "k".into(),
            "m".into(),
        );
        assert!(state.lookup_handler_cache.read().unwrap().is_empty());
        assert!(state.lookup_not_found_cache.read().unwrap().is_empty());

        let now = state.cache_epoch();
        lookup_cache_put(&state.lookup_handler_cache, &now, "k".into(), value);
        lookup_not_found_put(&state.lookup_not_found_cache, &now, "k".into(), "m".into());
        assert_eq!(state.lookup_handler_cache.read().unwrap().len(), 1);
        assert_eq!(
            lookup_not_found_get(&state.lookup_not_found_cache, "k").as_deref(),
            Some("m")
        );
    }
    use super::*;
    use axum::{Router, body::Body, http::Request, routing::post};
    use tower::ServiceExt;

    use crate::backends::sqlite::SqliteTerminologyBackend;
    use crate::import::BundleImportBackend;
    use crate::state::AppState;

    #[test]
    fn cache_key_is_refused_for_a_parameter_lookup_does_not_read() {
        let recognised = vec![
            json!({"name": "system", "valueUri": "http://example.org/cs"}),
            json!({"name": "code", "valueCode": "ABC"}),
            json!({"name": "version", "valueString": "1.0"}),
            json!({"name": "displayLanguage", "valueCode": "fr"}),
            json!({"name": "property", "valueCode": "inactive"}),
            json!({"name": "date", "valueDateTime": "2024-01-01"}),
            json!({"name": "useSupplement", "valueCanonical": "http://example.org/supp"}),
        ];
        assert!(build_lookup_cache_key(&recognised).is_some());

        let mut with_junk = recognised.clone();
        with_junk.push(json!({"name": "junk", "valueString": "1"}));
        assert!(build_lookup_cache_key(&with_junk).is_none());
    }

    #[test]
    fn cache_key_does_not_depend_on_the_format_parameter() {
        let plain = vec![
            json!({"name": "system", "valueString": "http://example.org/cs"}),
            json!({"name": "code", "valueString": "ABC"}),
        ];
        let mut with_format = plain.clone();
        with_format.push(json!({"name": "_format", "valueString": "xml"}));
        assert_eq!(
            build_lookup_cache_key(&plain),
            build_lookup_cache_key(&with_format)
        );
    }

    /// Requests that differ only in a parameter `$lookup` ignores are answered
    /// but occupy no slot in the positive or the negative handler cache.
    #[tokio::test]
    async fn throwaway_parameters_do_not_fill_the_handler_caches() {
        let state = make_state();
        for n in 0..5 {
            let found = vec![
                json!({"name": "system", "valueUri": "http://example.org/cs"}),
                json!({"name": "code", "valueCode": "ABC"}),
                json!({"name": "junk", "valueString": n.to_string()}),
            ];
            assert!(process_lookup(&state, found).await.is_ok());
            let missing = vec![
                json!({"name": "system", "valueUri": "http://example.org/cs"}),
                json!({"name": "code", "valueCode": "NOPE"}),
                json!({"name": "junk", "valueString": n.to_string()}),
            ];
            assert!(matches!(
                process_lookup(&state, missing).await,
                Err(HtsError::NotFound(_))
            ));
        }
        assert!(state.lookup_handler_cache.read().unwrap().is_empty());
        assert!(state.lookup_not_found_cache.read().unwrap().is_empty());

        for format in ["json", "xml"] {
            let found = vec![
                json!({"name": "system", "valueUri": "http://example.org/cs"}),
                json!({"name": "code", "valueCode": "ABC"}),
                json!({"name": "_format", "valueString": format}),
            ];
            assert!(process_lookup(&state, found).await.is_ok());
            let missing = vec![
                json!({"name": "system", "valueUri": "http://example.org/cs"}),
                json!({"name": "code", "valueCode": "NOPE"}),
                json!({"name": "_format", "valueString": format}),
            ];
            assert!(process_lookup(&state, missing).await.is_err());
        }
        assert_eq!(state.lookup_handler_cache.read().unwrap().len(), 1);
        assert_eq!(state.lookup_not_found_cache.read().unwrap().len(), 1);
    }

    fn make_state() -> AppState<SqliteTerminologyBackend> {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs1', 'http://example.org/cs', '1.0', 'Example CS',
                         'active', 'complete', '2024-01-01', '2024-01-01');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'cs1', 'ABC', 'Alpha Beta Charlie');

                 INSERT INTO concept_properties (concept_id, property, value_type, value)
                 VALUES (1, 'inactive', 'boolean', 'false');

                 INSERT INTO concept_designations (concept_id, language, use_system, use_code, value)
                 VALUES (1, 'fr', NULL, NULL, 'Alpha Bêta Charlie');",
            )
            .unwrap();
        }
        AppState::new(backend)
    }

    fn make_app() -> Router {
        Router::new()
            .route(
                "/CodeSystem/$lookup",
                post(lookup_handler::<SqliteTerminologyBackend>)
                    .get(get_lookup_handler::<SqliteTerminologyBackend>),
            )
            .with_state(make_state())
    }

    async fn post_json(app: Router, uri: &str, body: Value) -> axum::response::Response {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
    }

    async fn body_json(response: axum::response::Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn lookup_valid_code_returns_200_and_display() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "ABC"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$lookup", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        assert_eq!(json["resourceType"], "Parameters");

        let params = json["parameter"].as_array().unwrap();
        let display_param = params.iter().find(|p| p["name"] == "display").unwrap();
        assert_eq!(display_param["valueString"], "Alpha Beta Charlie");
    }

    #[tokio::test]
    async fn lookup_accept_language_header_selects_designation_display() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "ABC"}
            ]
        });

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/CodeSystem/$lookup")
                    .header("content-type", "application/json")
                    .header("accept-language", "fr, en;q=0.8")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let display_param = params.iter().find(|p| p["name"] == "display").unwrap();
        assert_eq!(display_param["valueString"], "Alpha Bêta Charlie");
    }

    /// The code system's own display is a designation in the code system's
    /// language. `displayLanguage` changes `display`, not that designation.
    #[tokio::test]
    async fn lookup_display_language_keeps_the_code_system_display_as_a_designation() {
        // A url of its own: the code system language is cached per url for
        // the whole process.
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        backend
            .pool()
            .get()
            .unwrap()
            .execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, resource_json,
                      created_at, updated_at)
                 VALUES ('own', 'http://example.org/cs-own-display', '1.0', 'Own',
                         'active', 'complete', '{\"language\":\"en\"}',
                         '2024-01-01', '2024-01-01');
                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'own', 'ABC', 'Alpha Beta Charlie');
                 INSERT INTO concept_designations (concept_id, language, use_system, use_code, value)
                 VALUES (1, 'fr', NULL, NULL, 'Alpha Bêta Charlie');",
            )
            .unwrap();
        let state = AppState::new(backend);
        let app = Router::new()
            .route(
                "/CodeSystem/$lookup",
                post(lookup_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state);
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/cs-own-display"},
                {"name": "code", "valueCode": "ABC"},
                {"name": "displayLanguage", "valueCode": "fr"}
            ]
        });
        let json = body_json(post_json(app, "/CodeSystem/$lookup", body).await).await;
        let params = json["parameter"].as_array().unwrap();
        let display = params.iter().find(|p| p["name"] == "display").unwrap();
        assert_eq!(display["valueString"], "Alpha Bêta Charlie");

        let part = |p: &Value, name: &str| -> Option<String> {
            p["part"]
                .as_array()?
                .iter()
                .find(|x| x["name"] == name)
                .and_then(|x| {
                    x["valueCode"]
                        .as_str()
                        .or(x["valueString"].as_str())
                        .map(str::to_string)
                })
        };
        let designations: Vec<(Option<String>, Option<String>)> = params
            .iter()
            .filter(|p| p["name"] == "designation")
            .map(|p| (part(p, "language"), part(p, "value")))
            .collect();
        assert_eq!(
            designations,
            [
                (
                    Some("fr".to_string()),
                    Some("Alpha Bêta Charlie".to_string())
                ),
                (
                    Some("en".to_string()),
                    Some("Alpha Beta Charlie".to_string())
                ),
            ]
        );
    }

    /// A code with no display of its own has no designation in the code
    /// system's language: its translation is not labelled as that.
    #[tokio::test]
    async fn lookup_does_not_label_a_translation_as_the_code_system_language() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        backend
            .pool()
            .get()
            .unwrap()
            .execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, resource_json,
                      created_at, updated_at)
                 VALUES ('nod', 'http://example.org/cs-no-own-display', '1.0', 'NoOwn',
                         'active', 'complete', '{\"language\":\"en\"}',
                         '2024-01-01', '2024-01-01');
                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'nod', 'ABC', NULL);
                 INSERT INTO concept_designations (concept_id, language, use_system, use_code, value)
                 VALUES (1, 'de', NULL, NULL, 'Alpha auf Deutsch');",
            )
            .unwrap();
        let app = Router::new()
            .route(
                "/CodeSystem/$lookup",
                post(lookup_handler::<SqliteTerminologyBackend>),
            )
            .with_state(AppState::new(backend));
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/cs-no-own-display"},
                {"name": "code", "valueCode": "ABC"},
                {"name": "displayLanguage", "valueCode": "de"}
            ]
        });
        let json = body_json(post_json(app, "/CodeSystem/$lookup", body).await).await;
        let params = json["parameter"].as_array().unwrap();
        let display = params.iter().find(|p| p["name"] == "display").unwrap();
        assert_eq!(display["valueString"], "Alpha auf Deutsch");
        let languages: Vec<&str> = params
            .iter()
            .filter(|p| p["name"] == "designation")
            .flat_map(|p| p["part"].as_array().unwrap())
            .filter(|part| part["name"] == "language")
            .filter_map(|part| part["valueCode"].as_str())
            .collect();
        assert_eq!(languages, ["de"]);
    }

    /// A realistic browser header carries a region-qualified primary tag
    /// (`fr-FR`); the stored designation is tagged bare `fr`. RFC 4647
    /// truncation must bridge the two.
    #[tokio::test]
    async fn lookup_accept_language_regional_tag_falls_back_to_base_language() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "ABC"}
            ]
        });

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/CodeSystem/$lookup")
                    .header("content-type", "application/json")
                    .header("accept-language", "fr-FR,fr;q=0.9,en;q=0.8")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let display_param = params.iter().find(|p| p["name"] == "display").unwrap();
        assert_eq!(display_param["valueString"], "Alpha Bêta Charlie");
    }

    #[tokio::test]
    async fn lookup_explicit_display_language_wins_over_accept_language_header() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "ABC"},
                {"name": "displayLanguage", "valueCode": "en"}
            ]
        });

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/CodeSystem/$lookup")
                    .header("content-type", "application/json")
                    .header("accept-language", "fr")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let display_param = params.iter().find(|p| p["name"] == "display").unwrap();
        // No `en` designation exists, so the default display is kept — the
        // injected header must NOT have overridden the explicit parameter.
        assert_eq!(display_param["valueString"], "Alpha Beta Charlie");
    }

    #[tokio::test]
    async fn get_lookup_accept_language_header_selects_designation_display() {
        let app = make_app();
        let resp = app
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/CodeSystem/$lookup?system=http%3A%2F%2Fexample.org%2Fcs&code=ABC")
                    .header("accept-language", "fr")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let display_param = params.iter().find(|p| p["name"] == "display").unwrap();
        assert_eq!(display_param["valueString"], "Alpha Bêta Charlie");
    }

    #[tokio::test]
    async fn lookup_returns_cs_name() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "ABC"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$lookup", body).await;
        let json = body_json(resp).await;

        let params = json["parameter"].as_array().unwrap();
        let name_param = params.iter().find(|p| p["name"] == "name").unwrap();
        assert_eq!(name_param["valueString"], "Example CS");
    }

    #[tokio::test]
    async fn lookup_returns_properties() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "ABC"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$lookup", body).await;
        let json = body_json(resp).await;

        let params = json["parameter"].as_array().unwrap();
        let prop_param = params.iter().find(|p| p["name"] == "property").unwrap();
        let parts = prop_param["part"].as_array().unwrap();
        let code_part = parts.iter().find(|p| p["name"] == "code").unwrap();
        assert_eq!(code_part["valueCode"], "inactive");
    }

    #[tokio::test]
    async fn lookup_round_trips_imported_coding_and_scalar_properties() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let coding = json!({
            "system": "http://example.org/target", "version": "2026",
            "code": "TARGET", "display": "Target concept", "userSelected": true,
            "extension": [{"url": "http://example.org/note", "valueString": "detail"}]
        });
        let properties = json!([
            {"code": "maps-to", "valueCoding": coding},
            {"code": "status", "valueCode": "active"},
            {"code": "inactive", "valueBoolean": false},
            {"code": "rank", "valueInteger": 0},
            {"code": "weight", "valueDecimal": 2.5},
            {"code": "note", "valueString": "Example"},
            {"code": "effective", "valueDateTime": "2026-01-01T00:00:00Z"},
            {"code": "null-coding", "valueCoding": null},
            {"code": "scalar-coding", "valueCoding": "TARGET"}
        ]);
        let bundle = json!({
            "resourceType": "Bundle", "type": "collection",
            "entry": [{"resource": {
                "resourceType": "CodeSystem", "id": "property-round-trip",
                "url": "http://example.org/property-round-trip", "version": "1",
                "name": "PropertyRoundTrip", "status": "active", "content": "complete",
                "property": [
                    {"code": "maps-to", "type": "Coding"},
                    {"code": "status", "type": "code"},
                    {"code": "inactive", "type": "boolean"},
                    {"code": "rank", "type": "integer"},
                    {"code": "weight", "type": "decimal"},
                    {"code": "note", "type": "string"},
                    {"code": "effective", "type": "dateTime"},
                    {"code": "null-coding", "type": "Coding"},
                    {"code": "scalar-coding", "type": "Coding"}
                ],
                "concept": [{"code": "SOURCE", "display": "Source", "property": properties}]
            }}]
        });
        let imported = backend
            .import_bundle(&TenantContext::system(), bundle.to_string().as_bytes())
            .await
            .unwrap();
        assert!(imported.errors.is_empty());
        assert_eq!(imported.code_systems, 1);
        assert_eq!(imported.concepts, 1);

        let app = Router::new()
            .route(
                "/CodeSystem/$lookup",
                post(lookup_handler::<SqliteTerminologyBackend>),
            )
            .with_state(AppState::new(backend));
        let expected = [
            ("maps-to", json!({"name": "value", "valueCoding": coding})),
            ("status", json!({"name": "value", "valueCode": "active"})),
            ("inactive", json!({"name": "value", "valueBoolean": false})),
            ("rank", json!({"name": "value", "valueInteger": 0})),
            ("weight", json!({"name": "value", "valueDecimal": 2.5})),
            ("note", json!({"name": "value", "valueString": "Example"})),
            (
                "effective",
                json!({"name": "value", "valueDateTime": "2026-01-01T00:00:00Z"}),
            ),
        ];
        for filtered in [false, true] {
            let mut parameters = vec![
                json!({"name": "system", "valueUri": "http://example.org/property-round-trip"}),
                json!({"name": "code", "valueCode": "SOURCE"}),
            ];
            if filtered {
                parameters.push(json!({"name": "property", "valueCode": "maps-to"}));
            }
            let response = post_json(
                app.clone(),
                "/CodeSystem/$lookup",
                json!({"resourceType": "Parameters", "parameter": parameters}),
            )
            .await;
            assert_eq!(response.status(), 200);
            let response = body_json(response).await;
            let returned: Vec<_> = response["parameter"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|parameter| parameter["name"] == "property")
                .collect();
            assert_eq!(returned.len(), if filtered { 1 } else { expected.len() });
            for (code, value) in &expected {
                if filtered && *code != "maps-to" {
                    continue;
                }
                let parts = returned
                    .iter()
                    .find_map(|property| {
                        let parts = property["part"].as_array().unwrap();
                        parts
                            .iter()
                            .any(|part| part["name"] == "code" && part["valueCode"] == *code)
                            .then_some(parts)
                    })
                    .unwrap();
                assert_eq!(
                    parts.iter().find(|part| part["name"] == "value").unwrap(),
                    value,
                    "property={code}, filtered={filtered}"
                );
            }
        }
    }

    #[tokio::test]
    async fn lookup_returns_designation() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "ABC"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$lookup", body).await;
        let json = body_json(resp).await;

        let params = json["parameter"].as_array().unwrap();
        let desig_param = params.iter().find(|p| p["name"] == "designation").unwrap();
        let parts = desig_param["part"].as_array().unwrap();
        let lang_part = parts.iter().find(|p| p["name"] == "language").unwrap();
        assert_eq!(lang_part["valueCode"], "fr");
    }

    #[tokio::test]
    async fn lookup_unknown_code_returns_404() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "UNKNOWN"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$lookup", body).await;
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn lookup_missing_system_returns_400() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "code", "valueCode": "ABC"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$lookup", body).await;
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn lookup_missing_code_returns_400() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/cs"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$lookup", body).await;
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn lookup_wrong_resource_type_returns_400() {
        let app = make_app();
        let body = json!({
            "resourceType": "Patient",
            "parameter": []
        });

        let resp = post_json(app, "/CodeSystem/$lookup", body).await;
        assert_eq!(resp.status(), 400);
    }

    // ── useSupplement ─────────────────────────────────────────────────────────
    //
    // Mirror the IG `parameters/parameters-lookup-supplement-good` fixture: a
    // supplement defines an alternate display ("ectenoot") for code1 in the
    // base CS; the lookup response must include that designation tagged with
    // `source = supplement_url|version` plus a `used-supplement` parameter
    // echoing the applied supplement.
    fn make_supplement_app() -> Router {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at, resource_json)
                 VALUES ('base', 'http://hl7.org/fhir/test/CodeSystem/extensions', '5.0.0',
                         'ExtensionsTestCodeSystem', 'active', 'complete',
                         '2024-01-01', '2024-01-01',
                         '{\"resourceType\":\"CodeSystem\",\"url\":\"http://hl7.org/fhir/test/CodeSystem/extensions\"}');

                 INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at, resource_json)
                 VALUES ('supp', 'http://hl7.org/fhir/test/CodeSystem/supplement', '0.1.1',
                         'SupplementToExtensionsTestCodeSystem', 'active', 'supplement',
                         '2024-01-01', '2024-01-01',
                         '{\"resourceType\":\"CodeSystem\",\"url\":\"http://hl7.org/fhir/test/CodeSystem/supplement\",\"supplements\":\"http://hl7.org/fhir/test/CodeSystem/extensions\"}');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'base', 'code1', 'Display 1'),
                        (2, 'supp', 'code1', NULL);

                 INSERT INTO concept_designations (concept_id, language, use_system, use_code, value)
                 VALUES (2, 'nl', NULL, NULL, 'ectenoot');",
            )
            .unwrap();
        }
        let state = AppState::new(backend);
        Router::new()
            .route(
                "/CodeSystem/$lookup",
                post(lookup_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state)
    }

    /// Build an app with a small hierarchy so we can exercise the synthesised
    /// `parent` / `child` properties and the top-level `definition` parameter
    /// emitted by `process_lookup` for `property=*` requests (mirroring the
    /// IG simple-lookup fixture shape).
    fn make_hierarchical_app() -> Router {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs-h', 'http://example.org/h', '0.1.0', 'HierCS',
                         'active', 'complete', '2024-01-01', '2024-01-01');

                 INSERT INTO concepts (id, system_id, code, display, definition)
                 VALUES (10, 'cs-h', 'top',  'Top display',  NULL),
                        (11, 'cs-h', 'mid',  'Middle display', 'Middle definition'),
                        (12, 'cs-h', 'leaf', 'Leaf display', NULL);

                 INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
                 VALUES ('cs-h', 'top', 'mid'),
                        ('cs-h', 'mid', 'leaf');",
            )
            .unwrap();
        }
        let state = AppState::new(backend);
        Router::new()
            .route(
                "/CodeSystem/$lookup",
                post(lookup_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state)
    }

    #[tokio::test]
    async fn lookup_with_use_supplement_includes_designation_with_source() {
        let app = make_supplement_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://hl7.org/fhir/test/CodeSystem/extensions"},
                {"name": "code", "valueCode": "code1"},
                {"name": "useSupplement", "valueCanonical": "http://hl7.org/fhir/test/CodeSystem/supplement"}
            ]
        });
        let resp = post_json(app, "/CodeSystem/$lookup", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();

        // Designation with value "ectenoot" and a source pointing back at
        // the supplement canonical (with version).
        let supp_desig = params
            .iter()
            .filter(|p| p["name"] == "designation")
            .find(|p| {
                p["part"]
                    .as_array()
                    .map(|parts| parts.iter().any(|q| q["valueString"] == "ectenoot"))
                    .unwrap_or(false)
            })
            .expect("supplement designation should appear");
        let parts = supp_desig["part"].as_array().unwrap();
        let source = parts
            .iter()
            .find(|p| p["name"] == "source")
            .expect("designation.source part required for supplement-derived rows");
        assert_eq!(
            source["valueCanonical"],
            "http://hl7.org/fhir/test/CodeSystem/supplement|0.1.1",
        );

        // used-supplement parameter at top level.
        let used = params
            .iter()
            .find(|p| p["name"] == "used-supplement")
            .expect("used-supplement parameter expected");
        assert_eq!(
            used["valueCanonical"],
            "http://hl7.org/fhir/test/CodeSystem/supplement|0.1.1",
        );
    }

    async fn lookup_warnings(display_language: &str) -> Vec<Value> {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/english"},
                {"name": "code", "valueCode": "A"},
                {"name": "displayLanguage", "valueCode": display_language}
            ]
        });
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        backend
            .pool()
            .get()
            .unwrap()
            .execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at, resource_json)
                 VALUES ('en', 'http://example.org/english', '1', 'English', 'active', 'complete',
                         '2024-01-01', '2024-01-01',
                         '{\"resourceType\":\"CodeSystem\",\"url\":\"http://example.org/english\",\"language\":\"en\"}');
                 INSERT INTO concepts (id, system_id, code, display) VALUES (1, 'en', 'A', 'Alpha');",
            )
            .unwrap();
        let app = Router::new()
            .route(
                "/CodeSystem/$lookup",
                post(lookup_handler::<SqliteTerminologyBackend>),
            )
            .with_state(AppState::new(backend));
        let resp = post_json(app, "/CodeSystem/$lookup", body).await;
        assert_eq!(resp.status(), 200);
        body_json(resp).await["parameter"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["name"] == "warning")
            .cloned()
            .collect()
    }

    #[tokio::test]
    async fn lookup_warns_only_when_no_listed_language_has_a_display() {
        // The code system is English and has no other designation.
        assert_eq!(lookup_warnings("es").await.len(), 1);
        assert_eq!(lookup_warnings("es,fr").await.len(), 1);
        // One language of the list is the code system's.
        assert!(lookup_warnings("es,en").await.is_empty());
        assert!(lookup_warnings("es, en-US;q=0.5").await.is_empty());
        // A wildcard accepts any language.
        assert!(lookup_warnings("*").await.is_empty());
        assert!(lookup_warnings("es,*").await.is_empty());
        // A refused wildcard does not.
        assert_eq!(lookup_warnings("es, *;q=0").await.len(), 1);
    }

    #[test]
    fn no_display_warning_is_kept_for_the_parameter_and_dropped_for_the_header() {
        let response = || {
            json!({"resourceType": "Parameters", "parameter": [
                {"name": "display", "valueString": "One"},
                {"name": "warning", "valueString": "There is no display in the language 'fr'"}
            ]})
        };
        let names = |value: &Value| -> Vec<String> {
            value["parameter"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["name"].as_str().unwrap().to_string())
                .collect()
        };

        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT_LANGUAGE, "fr".parse().unwrap());

        // Asked for with the parameter: the header changes nothing.
        let mut params = vec![json!({"name": "displayLanguage", "valueCode": "de"})];
        assert!(!inject_display_language(&headers, &mut params));
        assert_eq!(params.len(), 1);
        assert_eq!(
            names(&without_header_language_warning(response(), false)),
            ["display", "warning"]
        );

        // Only the header: it becomes the display language, without the warning.
        let mut params = Vec::new();
        assert!(inject_display_language(&headers, &mut params));
        assert_eq!(params[0]["valueCode"], "fr");
        assert_eq!(
            names(&without_header_language_warning(response(), true)),
            ["display"]
        );

        // Neither.
        let mut params = Vec::new();
        assert!(!inject_display_language(&HeaderMap::new(), &mut params));
        assert!(params.is_empty());
    }

    #[tokio::test]
    async fn lookup_without_use_supplement_omits_supplement_designation() {
        let app = make_supplement_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://hl7.org/fhir/test/CodeSystem/extensions"},
                {"name": "code", "valueCode": "code1"}
            ]
        });
        let resp = post_json(app, "/CodeSystem/$lookup", body).await;
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let has_ectenoot = params.iter().any(|p| {
            p["name"] == "designation"
                && p["part"]
                    .as_array()
                    .map(|parts| parts.iter().any(|q| q["valueString"] == "ectenoot"))
                    .unwrap_or(false)
        });
        assert!(
            !has_ectenoot,
            "supplement designation must NOT appear without useSupplement"
        );
        let has_used_supplement = params.iter().any(|p| p["name"] == "used-supplement");
        assert!(!has_used_supplement);
    }

    #[tokio::test]
    async fn lookup_unknown_supplement_returns_404() {
        let app = make_supplement_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://hl7.org/fhir/test/CodeSystem/extensions"},
                {"name": "code", "valueCode": "code1"},
                {"name": "useSupplement", "valueCanonical": "http://does-not-exist/cs"}
            ]
        });
        let resp = post_json(app, "/CodeSystem/$lookup", body).await;
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn lookup_supplement_targeting_other_cs_returns_404() {
        // The supplement points at .../extensions, but the lookup is against
        // a different CS — the rejection is the same as not-found.
        let app = make_supplement_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://other.org/cs"},
                {"name": "code", "valueCode": "code1"},
                {"name": "useSupplement", "valueCanonical": "http://hl7.org/fhir/test/CodeSystem/supplement"}
            ]
        });
        let resp = post_json(app, "/CodeSystem/$lookup", body).await;
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn lookup_wildcard_emits_definition_parent_child_inactive() {
        let app = make_hierarchical_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/h"},
                {"name": "code",   "valueCode": "mid"},
                {"name": "property", "valueCode": "*"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$lookup", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();

        // Top-level `definition` from concepts.definition.
        let def = params.iter().find(|p| p["name"] == "definition").unwrap();
        assert_eq!(def["valueString"], "Middle definition");

        // Synthesised parent property pointing at "top" with description.
        let parent = params
            .iter()
            .find(|p| {
                p["name"] == "property"
                    && p["part"]
                        .as_array()
                        .map(|parts| parts.iter().any(|x| x["valueCode"] == "parent"))
                        .unwrap_or(false)
            })
            .expect("synthesised parent property should be present");
        let parent_parts = parent["part"].as_array().unwrap();
        let parent_value = parent_parts.iter().find(|x| x["name"] == "value").unwrap();
        assert_eq!(parent_value["valueCode"], "top");
        let parent_desc = parent_parts
            .iter()
            .find(|x| x["name"] == "description")
            .unwrap();
        assert_eq!(parent_desc["valueString"], "Top display");

        // Synthesised child property pointing at "leaf".
        let child = params
            .iter()
            .find(|p| {
                p["name"] == "property"
                    && p["part"]
                        .as_array()
                        .map(|parts| parts.iter().any(|x| x["valueCode"] == "child"))
                        .unwrap_or(false)
            })
            .expect("synthesised child property should be present");
        let child_value = child["part"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["name"] == "value")
            .unwrap();
        assert_eq!(child_value["valueCode"], "leaf");

        // Synthesised inactive=false (no status property on `mid`).
        let inactive = params
            .iter()
            .find(|p| {
                p["name"] == "property"
                    && p["part"]
                        .as_array()
                        .map(|parts| parts.iter().any(|x| x["valueCode"] == "inactive"))
                        .unwrap_or(false)
            })
            .expect("synthesised inactive property should be present");
        let inactive_value = inactive["part"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["name"] == "value")
            .unwrap();
        assert_eq!(inactive_value["valueBoolean"], false);
    }
}
