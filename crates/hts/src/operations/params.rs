//! Helpers for parsing and building FHIR Parameters resources.
//!
//! All FHIR operation endpoints accept and return `application/fhir+json`
//! bodies whose `resourceType` is `"Parameters"`. These helpers encapsulate
//! the common patterns so each handler stays focused on business logic.
//!
//! ## IG Publisher compatibility
//!
//! [HL7 FHIR IG Publisher](https://github.com/HL7/fhir-ig-publisher) often uses
//! parameter **names** that match the value type (`valueCoding`, `valueCodeableConcept`)
//! rather than the FHIR operation definition names (`coding`, `codeableConcept`).
//! [`extract_coding_full`] and [`extract_codeable_concept`] accept both. See
//! [`coding_entries_from_codeable_concept`] for single-object vs array `coding`
//! payloads. Full notes: `docs/ig-publisher-compatibility.md`.

use serde_json::{Value, json};

use crate::error::HtsError;

// ── Parsing helpers ────────────────────────────────────────────────────────────

/// Validate that `body` is a FHIR Parameters resource and return its
/// `parameter` array (empty vec if the field is absent).
pub fn extract_parameter_array(body: &Value) -> Result<Vec<Value>, HtsError> {
    match body.get("resourceType").and_then(|v| v.as_str()) {
        Some("Parameters") => {}
        _ => {
            return Err(HtsError::InvalidRequest(
                "Request body must be a FHIR Parameters resource \
                 (\"resourceType\": \"Parameters\")"
                    .into(),
            ));
        }
    }

    let arr = body
        .get("parameter")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    Ok(arr)
}

/// Longest scalar an operation parameter may carry, in bytes: a parameter
/// name, a `valueXxx` string, or any string or key inside a `valueCoding`,
/// `valueCodeableConcept` or `part`.
pub const MAX_SCALAR_PARAM_BYTES: usize = 8 * 1024;

/// Longest VCL implicit value set URL a `url` parameter may carry, in bytes.
///
/// The expression inside is bounded by [`crate::vcl::MAX_EXPRESSION_LEN`]
/// once it is percent-decoded; percent-encoding makes the URL at most three
/// times as long, plus the base URL and `?v1=`.
pub const MAX_VCL_URL_BYTES: usize = 3 * crate::vcl::MAX_EXPRESSION_LEN + 64;

/// Most `coding` entries one CodeableConcept parameter may carry. Each of them
/// is validated on its own.
pub const MAX_CODEABLE_CONCEPT_CODINGS: usize = 100;

/// Most `useSupplement` parameters one request may carry. Each one is looked
/// up on its own.
pub const MAX_USE_SUPPLEMENTS: usize = 32;

/// Most `property` parameters one request may carry.
pub const MAX_PROPERTY_PARAMS: usize = 256;

/// Most `include` and `exclude` entries the composes of an inline ValueSet may
/// hold between them, those of its contained ValueSets included. Each one is
/// expanded on its own.
pub const MAX_COMPOSE_ENTRIES: usize = 1000;

/// Most `valueSet[]` references one `include` or `exclude` of an inline
/// ValueSet may hold. Each one is a whole expansion.
pub const MAX_COMPOSE_VALUE_SET_REFS: usize = 64;

/// Refuse a parameter list in which any scalar is longer than
/// [`MAX_SCALAR_PARAM_BYTES`], or which repeats something each occurrence of
/// which costs work: more than [`MAX_CODEABLE_CONCEPT_CODINGS`] codings in a
/// parameter, [`MAX_USE_SUPPLEMENTS`] or [`MAX_PROPERTY_PARAMS`].
///
/// Inline resources (`valueSet`, `tx-resource`, `codeSystem`, a nested
/// `Parameters`) are not inspected; the request body limit bounds them. A
/// `resource` that spells a `Coding` or `CodeableConcept` is a scalar input
/// and is inspected.
///
/// ## Errors
///
/// Returns [`HtsError::InvalidRequest`] naming the first parameter with an
/// oversized scalar, or [`HtsError::TooCostly`] for too many repeats.
pub fn ensure_scalar_params_within_limit(params: &[Value]) -> Result<(), HtsError> {
    check_scalar_params(params, false)
}

/// [`ensure_scalar_params_within_limit`] for the operations that accept a VCL
/// implicit value set URL (`ValueSet/$expand`, `ValueSet/$validate-code`,
/// `ValueSet/$batch-validate-code`): the value of a `url` parameter that is a
/// VCL URL may be up to [`MAX_VCL_URL_BYTES`] long, so that an expression of
/// [`crate::vcl::MAX_EXPRESSION_LEN`] bytes still reaches the VCL parser.
/// Every other scalar keeps the [`MAX_SCALAR_PARAM_BYTES`] limit.
///
/// The composes of inline ValueSets (`valueSet`, `tx-resource`) are checked
/// with [`ensure_compose_within_limits`] too.
///
/// ## Errors
///
/// Those of [`ensure_scalar_params_within_limit`] and
/// [`ensure_compose_within_limits`].
pub fn ensure_value_set_scalar_params_within_limit(params: &[Value]) -> Result<(), HtsError> {
    check_scalar_params(params, true)?;
    params
        .iter()
        .filter_map(|p| p.get("resource"))
        .try_for_each(ensure_compose_within_limits)
}

/// Refuse a ValueSet the caller supplied whose compose has more than
/// [`MAX_COMPOSE_ENTRIES`] entries, or an entry with more than
/// [`MAX_COMPOSE_VALUE_SET_REFS`] references. Contained ValueSets count
/// towards the entries. Another kind of resource passes.
///
/// ## Errors
///
/// Returns [`HtsError::TooCostly`].
pub(crate) fn ensure_compose_within_limits(resource: &Value) -> Result<(), HtsError> {
    let contained = resource.get("contained").and_then(Value::as_array);
    let value_sets = std::iter::once(resource)
        .chain(contained.into_iter().flatten())
        .filter(|r| r.get("resourceType").and_then(Value::as_str) == Some("ValueSet"));
    let entries = value_sets
        .filter_map(|vs| vs.get("compose"))
        .flat_map(|compose| ["include", "exclude"].map(|key| compose.get(key)))
        .filter_map(|list| list.and_then(Value::as_array))
        .flatten();
    let mut count = 0usize;
    for entry in entries {
        count += 1;
        let refs = array_len(entry.get("valueSet"));
        if refs > MAX_COMPOSE_VALUE_SET_REFS {
            return Err(HtsError::TooCostly(format!(
                "An include or exclude of an inline ValueSet may refer to at most \
                 {MAX_COMPOSE_VALUE_SET_REFS} value sets, got {refs}"
            )));
        }
    }
    if count > MAX_COMPOSE_ENTRIES {
        return Err(HtsError::TooCostly(format!(
            "An inline ValueSet may have at most {MAX_COMPOSE_ENTRIES} include and exclude \
             entries, got {count}"
        )));
    }
    Ok(())
}

fn array_len(value: Option<&Value>) -> usize {
    value.and_then(Value::as_array).map_or(0, Vec::len)
}

/// How many codings `param` spells as a CodeableConcept, in any of the forms
/// [`codeable_concept_from_parameter`] reads.
fn coding_count(param: &Value) -> usize {
    let parts = param.get("part").and_then(Value::as_array);
    let coding_parts = parts
        .into_iter()
        .flatten()
        .filter(|part| part.get("name").and_then(Value::as_str) == Some("coding"))
        .count();
    let in_concepts = ["valueCodeableConcept", "resource"]
        .iter()
        .filter_map(|key| param.get(*key))
        .map(|concept| array_len(concept.get("coding")))
        .sum::<usize>();
    coding_parts + in_concepts
}

fn check_repeats(params: &[Value]) -> Result<(), HtsError> {
    for (name, limit) in [
        ("useSupplement", MAX_USE_SUPPLEMENTS),
        ("property", MAX_PROPERTY_PARAMS),
    ] {
        let count = params
            .iter()
            .filter(|p| p.get("name").and_then(Value::as_str) == Some(name))
            .count();
        if count > limit {
            return Err(HtsError::TooCostly(format!(
                "A request may carry at most {limit} '{name}' parameters, got {count}"
            )));
        }
    }
    match params.iter().map(coding_count).max() {
        Some(count) if count > MAX_CODEABLE_CONCEPT_CODINGS => Err(HtsError::TooCostly(format!(
            "A CodeableConcept may carry at most {MAX_CODEABLE_CONCEPT_CODINGS} codings, \
             got {count}"
        ))),
        _ => Ok(()),
    }
}

fn check_scalar_params(params: &[Value], allow_vcl_url: bool) -> Result<(), HtsError> {
    for (index, param) in params.iter().enumerate() {
        let name = param.get("name").and_then(|v| v.as_str());
        if name.is_some_and(|n| n.len() > MAX_SCALAR_PARAM_BYTES) {
            return Err(HtsError::InvalidRequest(format!(
                "The name of parameter {index} is longer than {MAX_SCALAR_PARAM_BYTES} bytes"
            )));
        }
        let exceeded = match name {
            Some("url") if allow_vcl_url => vcl_url_param_exceeded_limit(param),
            _ => None,
        }
        .unwrap_or_else(|| has_oversized_scalar(param).then_some(MAX_SCALAR_PARAM_BYTES));
        if let Some(limit) = exceeded {
            return Err(HtsError::InvalidRequest(match name {
                Some(name) => {
                    format!("Parameter '{name}' carries a value longer than {limit} bytes")
                }
                None => format!("Parameter {index} carries a value longer than {limit} bytes"),
            }));
        }
    }
    check_repeats(params)
}

/// For a `url` parameter whose value is a VCL implicit value set URL: the
/// limit it exceeds, if any. The URL itself may be [`MAX_VCL_URL_BYTES`]
/// long; everything else in the parameter keeps [`MAX_SCALAR_PARAM_BYTES`].
/// `None` when the parameter carries no VCL URL, so the ordinary limit
/// applies to all of it.
fn vcl_url_param_exceeded_limit(param: &Value) -> Option<Option<usize>> {
    let map = param.as_object()?;
    let (url_key, url) = map.iter().find_map(|(key, value)| {
        let url = value.as_str()?;
        (key.starts_with("value") && crate::vcl::is_vcl_url(url)).then_some((key, url))
    })?;
    let rest_is_oversized = map.iter().any(|(key, child)| {
        key != url_key && (key.len() > MAX_SCALAR_PARAM_BYTES || has_oversized_scalar(child))
    });
    Some(if rest_is_oversized {
        Some(MAX_SCALAR_PARAM_BYTES)
    } else if url.len() > MAX_VCL_URL_BYTES {
        Some(MAX_VCL_URL_BYTES)
    } else {
        None
    })
}

fn has_oversized_scalar(value: &Value) -> bool {
    match value {
        Value::String(s) => s.len() > MAX_SCALAR_PARAM_BYTES,
        Value::Array(items) => items.iter().any(has_oversized_scalar),
        Value::Object(map) => map.iter().any(|(key, child)| {
            let exempt = key == "resource" && is_inline_resource(child);
            key.len() > MAX_SCALAR_PARAM_BYTES || (!exempt && has_oversized_scalar(child))
        }),
        _ => false,
    }
}

fn is_inline_resource(value: &Value) -> bool {
    value
        .get("resourceType")
        .and_then(|v| v.as_str())
        .is_some_and(|rt| rt != "Coding" && rt != "CodeableConcept")
}

/// Return the string value of the first parameter named `name`, or `None`.
pub fn find_str_param(params: &[Value], name: &str) -> Option<String> {
    params
        .iter()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some(name))
        .and_then(extract_any_string_value)
}

/// Collect the string values of **all** parameters named `name` (handles
/// repeated parameters such as `property` in `$lookup`).
pub fn collect_str_params(params: &[Value], name: &str) -> Vec<String> {
    params
        .iter()
        .filter(|p| p.get("name").and_then(|v| v.as_str()) == Some(name))
        .filter_map(extract_any_string_value)
        .collect()
}

/// Collect canonical `url|version` parameters by name into `(system_url,
/// version_pattern)` pairs. Used by the IG-style version-pin parameters
/// (`system-version`, `force-system-version`, `check-system-version`) which
/// each carry a `valueCanonical` of the form `"http://...|1.0.x"`.
///
/// Accepts `valueCanonical` / `valueUri` / `valueString` / `valueUrl` so
/// any reasonable encoding from the IG test fixtures is honoured. Entries
/// without a `|` separator (or with empty url/version sides) are skipped.
pub fn collect_canonical_params(params: &[Value], name: &str) -> Vec<(String, String)> {
    params
        .iter()
        .filter(|p| p.get("name").and_then(|v| v.as_str()) == Some(name))
        .filter_map(|p| {
            for key in ["valueCanonical", "valueUri", "valueString", "valueUrl"] {
                if let Some(s) = p.get(key).and_then(|v| v.as_str()) {
                    return Some(s.to_string());
                }
            }
            None
        })
        .filter_map(|c| {
            c.split_once('|').and_then(|(u, v)| {
                if u.is_empty() || v.is_empty() {
                    None
                } else {
                    Some((u.to_string(), v.to_string()))
                }
            })
        })
        .collect()
}

/// Rewrite a versioned canonical `url_name=X|V` to `url_name=X` plus
/// `version_name=V`, the form the operation lookups resolve
/// (`ValueSet/$validate-code`: `url` + `valueSetVersion`;
/// `CodeSystem/$validate-code` and `$lookup`: `url`/`system` + `version`).
/// Profile bindings carry versioned canonicals (`...|4.0.1`). FHIR resolves
/// the `|version` suffix as if the version had been passed separately
/// (R5 §2.1.3.0.6 Canonical URLs). An explicit `version_name` wins: the pipe
/// is still stripped, but no second version is added. The value keeps its
/// `valueXxx` key. Empty url or version sides leave the parameters unchanged.
pub fn split_versioned_canonical(params: &mut Vec<Value>, url_name: &str, version_name: &str) {
    let Some(param) = params
        .iter_mut()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some(url_name))
    else {
        return;
    };
    let Some(Value::String(value)) = param
        .as_object_mut()
        .and_then(|o| {
            o.iter_mut()
                .find(|(k, v)| k.starts_with("value") && v.is_string())
        })
        .map(|(_, v)| v)
    else {
        return;
    };
    let Some((bare, version)) = value.split_once('|') else {
        return;
    };
    if bare.is_empty() || version.is_empty() {
        return;
    }
    let version = version.to_string();
    value.truncate(bare.len());
    if find_str_param(params, version_name).is_none() {
        params.push(json!({ "name": version_name, "valueString": version }));
    }
}

/// Extract a string-typed value from a FHIR parameter object, checking the
/// most common `valueXxx` fields.
fn extract_any_string_value(param: &Value) -> Option<String> {
    const STRING_KEYS: &[&str] = &[
        "valueUri",
        "valueCode",
        "valueString",
        "valueUrl",
        "valueOid",
        "valueId",
        "valueUuid",
        "valueMarkdown",
        "valueCanonical",
        "valueDateTime",
        "valueDate",
    ];

    for key in STRING_KEYS {
        if let Some(s) = param.get(key).and_then(|v| v.as_str()) {
            return Some(s.to_string());
        }
    }

    // For non-string primitives (boolean, integer, decimal) convert to string.
    for key in &["valueBoolean", "valueInteger", "valueDecimal"] {
        if let Some(v) = param.get(key) {
            return Some(v.to_string());
        }
    }

    None
}

/// Extract a `valueCoding` parameter, returning `(system, code, display)`.
///
/// Looks for the first parameter named `name` that carries a `valueCoding`
/// object and returns the `system`, `code`, and optional `display` from it.
/// Returns `None` if the parameter is absent or incomplete.
pub fn extract_coding(params: &[Value], name: &str) -> Option<(String, String, Option<String>)> {
    let (s, c, d, _) = extract_coding_full(params, name)?;
    Some((s, c, d))
}

/// Like [`extract_coding`] but also returns `Coding.version` as the 4th element.
///
/// Accepts parameter name `name` or, when `name` is `"coding"`, the IG
/// Publisher alias `"valueCoding"` (same `valueCoding` payload).
pub fn extract_coding_full(
    params: &[Value],
    name: &str,
) -> Option<(String, String, Option<String>, Option<String>)> {
    extract_coding_full_named(params, name).or_else(|| {
        if name == "coding" {
            extract_coding_full_named(params, "valueCoding")
        } else {
            None
        }
    })
}

/// Resolve a Coding payload from a single Parameters entry.
///
/// Accepts `valueCoding`, a nested `part` array (IG Publisher / Java HAPI
/// client encoding), or an embedded `resource` with `resourceType: Coding`.
fn coding_value_from_parameter(param: &Value) -> Option<Value> {
    if let Some(v) = param.get("valueCoding") {
        return Some(v.clone());
    }
    if let Some(res) = param.get("resource") {
        if res.get("resourceType").and_then(|v| v.as_str()) == Some("Coding") {
            return Some(res.clone());
        }
    }
    let parts = param.get("part")?.as_array()?;
    assemble_coding_from_parts(parts)
}

/// Build a Coding object from a FHIR Parameters `part` list (`system`, `code`, …).
fn assemble_coding_from_parts(parts: &[Value]) -> Option<Value> {
    let mut obj = serde_json::Map::new();
    for part in parts {
        let name = part.get("name").and_then(|v| v.as_str())?;
        if let Some(nested) = part.get("part").and_then(|p| p.as_array()) {
            if name == "coding" {
                if let Some(inner) = assemble_coding_from_parts(nested) {
                    obj.insert(name.to_string(), inner);
                }
            } else if let Some(inner) = assemble_coding_from_parts(nested) {
                obj.insert(name.to_string(), inner);
            }
            continue;
        }
        if let Some(vc) = part.get("valueCoding") {
            obj.insert(name.to_string(), vc.clone());
            continue;
        }
        if let Some(s) = extract_any_string_value(part) {
            obj.insert(name.to_string(), Value::String(s));
        } else if let Some(v) = part.get("valueBoolean") {
            obj.insert(name.to_string(), v.clone());
        }
    }
    if obj.get("code").is_some() {
        Some(Value::Object(obj))
    } else {
        None
    }
}

/// Resolve a CodeableConcept payload from a single Parameters entry.
fn codeable_concept_from_parameter(param: &Value) -> Option<Value> {
    if let Some(v) = param.get("valueCodeableConcept") {
        return Some(v.clone());
    }
    if let Some(res) = param.get("resource") {
        if res.get("resourceType").and_then(|v| v.as_str()) == Some("CodeableConcept") {
            return Some(res.clone());
        }
    }
    let parts = param.get("part")?.as_array()?;
    let mut codings: Vec<Value> = Vec::new();
    for part in parts {
        if part.get("name").and_then(|v| v.as_str()) == Some("coding") {
            if let Some(c) = coding_value_from_parameter(part) {
                codings.push(c);
            }
        }
    }
    if !codings.is_empty() {
        return Some(json!({"coding": codings}));
    }
    assemble_coding_from_parts(parts).map(|c| json!({"coding": [c]}))
}

fn extract_coding_full_named(
    params: &[Value],
    name: &str,
) -> Option<(String, String, Option<String>, Option<String>)> {
    let param = params
        .iter()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some(name))?;
    let coding = coding_value_from_parameter(param)?;
    // FHIR ValueSet/$validate-code allows a Coding without `system` (validate
    // by code alone, scoped by VS membership). Fall back to an empty string
    // so downstream paths can detect "no system" without rejecting the
    // request as malformed.
    let system = coding
        .get("system")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let code = coding.get("code").and_then(|v| v.as_str())?.to_string();
    let display = coding
        .get("display")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let version = coding
        .get("version")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Some((system, code, display, version))
}

/// Extract a `resource`-typed parameter by name, returning the resource JSON.
///
/// FHIR Parameters can carry a full resource as `{"name": "...", "resource": {...}}`.
/// This is used by operations like `$expand` which accept an inline `ValueSet`.
pub fn find_resource_param(params: &[Value], name: &str) -> Option<Value> {
    params
        .iter()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some(name))?
        .get("resource")
        .cloned()
}

/// Collect every `resource`-typed parameter named `name` (handles repeated
/// `tx-resource` entries that supply ad-hoc terminology only valid for the
/// current request).
pub fn collect_resource_params(params: &[Value], name: &str) -> Vec<Value> {
    params
        .iter()
        .filter(|p| p.get("name").and_then(|v| v.as_str()) == Some(name))
        .filter_map(|p| p.get("resource").cloned())
        .collect()
}

/// Extract a `valueCodeableConcept` parameter, returning all `(system, code)` pairs.
///
/// Accepts parameter name `name` or, when `name` is `"codeableConcept"`, the IG
/// Publisher alias `"valueCodeableConcept"`.
pub fn extract_codeable_concept(params: &[Value], name: &str) -> Option<Vec<(String, String)>> {
    extract_codeable_concept_named(params, name).or_else(|| {
        if name == "codeableConcept" {
            extract_codeable_concept_named(params, "valueCodeableConcept")
        } else {
            None
        }
    })
}

/// Return the `valueCodeableConcept` payload for `codeableConcept` or IG
/// Publisher alias `valueCodeableConcept`.
pub fn find_codeable_concept_param(params: &[Value]) -> Option<Value> {
    for name in ["codeableConcept", "valueCodeableConcept"] {
        if let Some(param) = params
            .iter()
            .find(|p| p.get("name").and_then(|v| v.as_str()) == Some(name))
        {
            if let Some(cc) = codeable_concept_from_parameter(param) {
                return Some(cc);
            }
        }
    }
    None
}

/// Normalize `CodeableConcept.coding` to a vec of Coding objects.
///
/// Accepts a JSON array (FHIR spec) or a single object (IG Publisher / tooling).
pub(crate) fn coding_entries_from_codeable_concept(cc: &Value) -> Option<Vec<Value>> {
    let coding = cc.get("coding")?;
    if let Some(arr) = coding.as_array() {
        Some(arr.clone())
    } else if coding.is_object() {
        Some(vec![coding.clone()])
    } else {
        None
    }
}

fn extract_codeable_concept_named(params: &[Value], name: &str) -> Option<Vec<(String, String)>> {
    let param = params
        .iter()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some(name))?;
    let cc = codeable_concept_from_parameter(param)?;
    let codings = coding_entries_from_codeable_concept(&cc)?;
    let pairs = codings
        .iter()
        .filter_map(|c| {
            let system = c.get("system").and_then(|v| v.as_str())?.to_string();
            let code = c.get("code").and_then(|v| v.as_str())?.to_string();
            Some((system, code))
        })
        .collect();
    Some(pairs)
}

// ── GET / query-string helpers ─────────────────────────────────────────────────

/// Parse a raw URL query string (e.g. `"system=http%3A...&code=ABC"`) into a
/// list of `(name, value)` pairs, with percent-decoding applied.
///
/// Repeated parameters (`?property=parent&property=child`) each produce a
/// separate entry, so `collect_str_params` works correctly for GET requests.
pub fn parse_query_string(raw: &str) -> Vec<(String, String)> {
    form_urlencoded::parse(raw.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

/// Convert `(name, value)` pairs (from a GET query string) into a FHIR
/// `parameter` array compatible with `find_str_param` / `collect_str_params`.
///
/// Each pair becomes `{"name": name, "valueString": value}`.
pub fn query_params_to_fhir_params(pairs: Vec<(String, String)>) -> Vec<Value> {
    pairs
        .into_iter()
        .map(|(name, value)| json!({"name": name, "valueString": value}))
        .collect()
}

// ── Building helpers ───────────────────────────────────────────────────────────

/// Map a FHIR property `value_type` string to the correct `valueXxx` key
/// used in a FHIR Parameters `part` entry.
/// Malformed stored Coding JSON is a storage error, never a string property.
pub fn property_value_part(value_type: &str, raw_value: &str) -> Result<Value, HtsError> {
    Ok(match value_type {
        "code" => serde_json::json!({"name": "value", "valueCode": raw_value}),
        "Coding" => {
            let coding = parse_stored_coding(raw_value)?;
            serde_json::json!({"name": "value", "valueCoding": coding})
        }
        "boolean" => {
            let b = raw_value.parse::<bool>().unwrap_or(false);
            serde_json::json!({"name": "value", "valueBoolean": b})
        }
        "integer" => {
            let n = raw_value.parse::<i64>().unwrap_or(0);
            serde_json::json!({"name": "value", "valueInteger": n})
        }
        "decimal" => {
            let f = raw_value.parse::<f64>().unwrap_or(0.0);
            serde_json::json!({"name": "value", "valueDecimal": f})
        }
        "dateTime" => serde_json::json!({"name": "value", "valueDateTime": raw_value}),
        _ => serde_json::json!({"name": "value", "valueString": raw_value}),
    })
}

pub(super) fn parse_stored_coding(raw_value: &str) -> Result<Value, HtsError> {
    let coding: Value = serde_json::from_str(raw_value).map_err(|error| {
        HtsError::StorageError(format!("Invalid stored Coding property: {error}"))
    })?;
    if !coding.is_object() {
        return Err(HtsError::StorageError(
            "Stored Coding property must be a JSON object".into(),
        ));
    }
    Ok(coding)
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn too_costly(result: Result<(), HtsError>) -> bool {
        matches!(result, Err(HtsError::TooCostly(_)))
    }

    #[test]
    fn a_codeable_concept_is_bounded_in_every_form() {
        let coding = json!({"system": "http://s", "code": "a"});
        for (n, refused) in [
            (MAX_CODEABLE_CONCEPT_CODINGS, false),
            (MAX_CODEABLE_CONCEPT_CODINGS + 1, true),
        ] {
            let codings = vec![coding.clone(); n];
            let part = json!({"name": "coding", "valueCoding": coding});
            for param in [
                json!({"name": "codeableConcept", "valueCodeableConcept": {"coding": codings}}),
                json!({"name": "codeableConcept",
                       "resource": {"resourceType": "CodeableConcept", "coding": codings}}),
                json!({"name": "codeableConcept", "part": vec![part; n]}),
            ] {
                let params = [param];
                let read = extract_codeable_concept(&params, "codeableConcept").unwrap();
                assert_eq!(read.len(), n, "the form is one the operations read");
                for check in [
                    ensure_scalar_params_within_limit,
                    ensure_value_set_scalar_params_within_limit,
                ] {
                    assert_eq!(too_costly(check(&params)), refused, "{n}");
                }
            }
        }
    }

    #[test]
    fn repeated_parameters_are_bounded() {
        for (name, limit) in [
            ("useSupplement", MAX_USE_SUPPLEMENTS),
            ("property", MAX_PROPERTY_PARAMS),
        ] {
            let param = json!({"name": name, "valueString": "x"});
            let mut params = vec![param.clone(); limit];
            assert!(ensure_scalar_params_within_limit(&params).is_ok(), "{name}");
            params.push(param);
            assert!(
                too_costly(ensure_scalar_params_within_limit(&params)),
                "{name}"
            );
        }
    }

    #[test]
    fn an_inline_compose_is_bounded() {
        let value_set = |include: usize, exclude: usize, contained: usize, refs: usize| {
            let compose = |include: usize, exclude: usize| {
                json!({
                    "include": vec![json!({"system": "http://s"}); include],
                    "exclude": vec![json!({"valueSet": vec!["http://v"; refs]}); exclude]
                })
            };
            json!([{"name": "valueSet", "resource": {
                "resourceType": "ValueSet",
                "compose": compose(include, exclude),
                "contained": [{"resourceType": "ValueSet", "compose": compose(contained, 0)}]
            }}])
        };
        let refused = |params: Value| {
            too_costly(ensure_value_set_scalar_params_within_limit(
                params.as_array().unwrap(),
            ))
        };
        let refs = MAX_COMPOSE_VALUE_SET_REFS;
        assert!(!refused(value_set(MAX_COMPOSE_ENTRIES - 2, 1, 1, refs)));
        assert!(refused(value_set(MAX_COMPOSE_ENTRIES - 1, 1, 1, refs)));
        assert!(refused(value_set(1, 1, 0, refs + 1)));
    }

    #[test]
    fn split_versioned_canonical_moves_the_version_out() {
        let mut params = vec![
            json!({"name": "url", "valueCanonical": "http://x|1.0"}),
            json!({"name": "code", "valueCode": "a"}),
        ];
        split_versioned_canonical(&mut params, "url", "version");
        assert_eq!(
            params[0],
            json!({"name": "url", "valueCanonical": "http://x"})
        );
        assert_eq!(find_str_param(&params, "version").as_deref(), Some("1.0"));
    }

    #[test]
    fn split_versioned_canonical_explicit_version_wins() {
        let mut params = vec![
            json!({"name": "version", "valueString": "2.0"}),
            json!({"name": "url", "valueUri": "http://x|1.0"}),
        ];
        split_versioned_canonical(&mut params, "url", "version");
        assert_eq!(find_str_param(&params, "url").as_deref(), Some("http://x"));
        assert_eq!(collect_str_params(&params, "version"), vec!["2.0"]);
    }

    #[test]
    fn split_versioned_canonical_leaves_other_shapes_alone() {
        for url in ["http://x", "http://x|", "|1.0"] {
            let mut params = vec![json!({"name": "url", "valueUri": url})];
            let before = params.clone();
            split_versioned_canonical(&mut params, "url", "version");
            assert_eq!(params, before, "{url}");
        }
        let mut params: Vec<Value> = vec![];
        split_versioned_canonical(&mut params, "url", "version");
        assert!(params.is_empty());
    }

    #[test]
    fn extract_parameter_array_ok() {
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [{"name": "code", "valueCode": "ABC"}]
        });
        let params = extract_parameter_array(&body).unwrap();
        assert_eq!(params.len(), 1);
    }

    #[test]
    fn extract_parameter_array_empty_when_no_parameter_key() {
        let body = json!({"resourceType": "Parameters"});
        let params = extract_parameter_array(&body).unwrap();
        assert!(params.is_empty());
    }

    #[test]
    fn extract_parameter_array_rejects_non_parameters() {
        let body = json!({"resourceType": "Patient"});
        let err = extract_parameter_array(&body).unwrap_err();
        assert!(matches!(err, crate::error::HtsError::InvalidRequest(_)));
    }

    fn too_long() -> String {
        "x".repeat(MAX_SCALAR_PARAM_BYTES + 1)
    }

    fn rejection(params: &[Value]) -> String {
        match ensure_scalar_params_within_limit(params) {
            Err(HtsError::InvalidRequest(message)) => message,
            other => panic!("expected InvalidRequest, got {other:?}"),
        }
    }

    #[test]
    fn scalar_limit_accepts_a_value_at_the_limit() {
        let params = vec![
            json!({"name": "url", "valueUri": "x".repeat(MAX_SCALAR_PARAM_BYTES)}),
            json!({"name": "activeOnly", "valueBoolean": true}),
            json!({"name": "count", "valueInteger": 10}),
        ];
        assert!(ensure_scalar_params_within_limit(&params).is_ok());
    }

    #[test]
    fn scalar_limit_rejects_a_long_string_value_and_names_the_parameter() {
        let params = vec![
            json!({"name": "system", "valueUri": "http://example.org"}),
            json!({"name": "code", "valueCode": too_long()}),
        ];
        let message = rejection(&params);
        assert!(message.contains("'code'"), "{message}");
        assert!(message.len() < 200, "the value must not be echoed");
    }

    #[test]
    fn scalar_limit_rejects_long_strings_inside_coding_concept_and_part() {
        let coding = vec![json!({
            "name": "coding",
            "valueCoding": {"system": "http://example.org", "code": "a", "display": too_long()}
        })];
        assert!(rejection(&coding).contains("'coding'"));

        let concept = vec![json!({
            "name": "codeableConcept",
            "valueCodeableConcept": {"coding": [{"system": too_long(), "code": "a"}]}
        })];
        assert!(rejection(&concept).contains("'codeableConcept'"));

        let part = vec![json!({
            "name": "property",
            "part": [{"name": "code", "valueCode": too_long()}]
        })];
        assert!(rejection(&part).contains("'property'"));
    }

    #[test]
    fn scalar_limit_rejects_a_long_name_and_a_long_key() {
        let named = vec![json!({"name": too_long(), "valueString": "a"})];
        assert!(rejection(&named).contains("name of parameter 0"));

        let mut entry = serde_json::Map::new();
        entry.insert("name".into(), json!("code"));
        entry.insert(too_long(), json!("a"));
        assert!(rejection(&[Value::Object(entry)]).contains("'code'"));

        let unnamed = vec![json!({"valueString": too_long()})];
        assert!(rejection(&unnamed).contains("Parameter 0"));
    }

    #[test]
    fn scalar_limit_leaves_inline_resources_alone() {
        let params = vec![
            json!({
                "name": "valueSet",
                "resource": {"resourceType": "ValueSet", "description": too_long()}
            }),
            json!({
                "name": "tx-resource",
                "resource": {"resourceType": "CodeSystem", "url": too_long()}
            }),
            json!({
                "name": "validation",
                "resource": {
                    "resourceType": "Parameters",
                    "parameter": [{"name": "code", "valueCode": too_long()}]
                }
            }),
        ];
        assert!(ensure_scalar_params_within_limit(&params).is_ok());
    }

    #[test]
    fn scalar_limit_inspects_a_coding_spelled_as_a_resource() {
        let params = vec![json!({
            "name": "coding",
            "resource": {"resourceType": "Coding", "system": "http://example.org", "code": too_long()}
        })];
        assert!(rejection(&params).contains("'coding'"));
    }

    fn vcl_url(len: usize) -> String {
        let prefix = format!("{}?v1=", crate::vcl::VCL_URL_PREFIX);
        format!("{prefix}{}", "a".repeat(len - prefix.len()))
    }

    #[test]
    fn value_set_limit_lets_a_vcl_url_up_to_its_own_limit_through() {
        let at_limit = vec![json!({"name": "url", "valueUri": vcl_url(MAX_VCL_URL_BYTES)})];
        assert!(ensure_value_set_scalar_params_within_limit(&at_limit).is_ok());
        // The other operations keep the ordinary limit for the same value.
        assert!(rejection(&at_limit).contains("'url'"));

        let over = vec![json!({"name": "url", "valueUri": vcl_url(MAX_VCL_URL_BYTES + 1)})];
        let message = match ensure_value_set_scalar_params_within_limit(&over) {
            Err(HtsError::InvalidRequest(message)) => message,
            other => panic!("expected InvalidRequest, got {other:?}"),
        };
        assert!(
            message.contains(&MAX_VCL_URL_BYTES.to_string()),
            "{message}"
        );
    }

    #[test]
    fn value_set_limit_exempts_only_the_vcl_url_itself() {
        let refused = |params: Vec<Value>| {
            assert!(
                ensure_value_set_scalar_params_within_limit(&params).is_err(),
                "{}",
                params[0]["name"]
            );
        };
        // A `url` that is not a VCL URL.
        refused(vec![json!({"name": "url", "valueUri": too_long()})]);
        // A VCL URL in a parameter that is not `url`.
        refused(vec![json!({"name": "system", "valueUri": vcl_url(9000)})]);
        // Another long string beside the VCL URL.
        refused(vec![json!({
            "name": "url",
            "valueUri": vcl_url(9000),
            "extension": [{"url": "http://example.org", "valueString": too_long()}]
        })]);
        // Other parameters of the same request.
        refused(vec![
            json!({"name": "url", "valueUri": vcl_url(9000)}),
            json!({"name": "filter", "valueString": too_long()}),
        ]);
    }

    #[test]
    fn find_str_param_value_uri() {
        let params = vec![json!({"name": "system", "valueUri": "http://example.org"})];
        assert_eq!(
            find_str_param(&params, "system"),
            Some("http://example.org".into())
        );
    }

    #[test]
    fn find_str_param_value_code() {
        let params = vec![json!({"name": "code", "valueCode": "ABC"})];
        assert_eq!(find_str_param(&params, "code"), Some("ABC".into()));
    }

    #[test]
    fn find_str_param_missing_returns_none() {
        let params: Vec<Value> = vec![];
        assert!(find_str_param(&params, "system").is_none());
    }

    #[test]
    fn collect_str_params_repeated() {
        let params = vec![
            json!({"name": "property", "valueCode": "parent"}),
            json!({"name": "property", "valueCode": "inactive"}),
        ];
        let vals = collect_str_params(&params, "property");
        assert_eq!(vals, vec!["parent", "inactive"]);
    }

    #[test]
    fn property_value_part_code() {
        let part = property_value_part("code", "ROOT").unwrap();
        assert_eq!(part["valueCode"], "ROOT");
    }

    #[test]
    fn property_value_part_boolean() {
        let part = property_value_part("boolean", "true").unwrap();
        assert_eq!(part["valueBoolean"], true);
    }

    #[test]
    fn property_value_part_integer() {
        let part = property_value_part("integer", "42").unwrap();
        assert_eq!(part["valueInteger"], 42);
    }

    #[test]
    fn property_value_part_decimal() {
        let part = property_value_part("decimal", "2.5").unwrap();
        let v = part["valueDecimal"].as_f64().unwrap();
        assert!((v - 2.5_f64).abs() < 1e-9);
    }

    #[test]
    fn property_value_part_unknown_type_falls_back_to_string() {
        let part = property_value_part("custom", "hello").unwrap();
        assert_eq!(part["valueString"], "hello");
    }

    #[test]
    fn property_value_part_coding_preserves_the_complete_object() {
        let coding = json!({
            "system": "http://example.org/target", "version": "2026",
            "code": "A", "display": "Alpha", "userSelected": true,
            "extension": [{"url": "http://example.org/note", "valueString": "detail"}]
        });
        assert_eq!(
            property_value_part("Coding", &coding.to_string()).unwrap(),
            json!({"name": "value", "valueCoding": coding})
        );
    }

    #[test]
    fn property_value_part_rejects_invalid_stored_coding() {
        for value in ["not json", "null", "[]", "42", "true", "\"A\""] {
            assert!(matches!(
                property_value_part("Coding", value),
                Err(HtsError::StorageError(_))
            ));
        }
    }

    // ── extract_coding ─────────────────────────────────────────────────────────

    #[test]
    fn extract_coding_full_fields() {
        let params = vec![json!({
            "name": "coding",
            "valueCoding": {"system": "http://cs.org", "code": "A", "display": "Alpha"}
        })];
        let result = extract_coding(&params, "coding").unwrap();
        assert_eq!(result.0, "http://cs.org");
        assert_eq!(result.1, "A");
        assert_eq!(result.2, Some("Alpha".into()));
    }

    #[test]
    fn extract_coding_without_display() {
        let params = vec![json!({
            "name": "coding",
            "valueCoding": {"system": "http://cs.org", "code": "B"}
        })];
        let result = extract_coding(&params, "coding").unwrap();
        assert_eq!(result.1, "B");
        assert!(result.2.is_none());
    }

    #[test]
    fn extract_coding_missing_param_returns_none() {
        let params: Vec<Value> = vec![];
        assert!(extract_coding(&params, "coding").is_none());
    }

    #[test]
    fn extract_coding_wrong_name_returns_none() {
        let params = vec![json!({
            "name": "other",
            "valueCoding": {"system": "http://cs.org", "code": "A"}
        })];
        assert!(extract_coding(&params, "coding").is_none());
    }

    #[test]
    fn extract_coding_accepts_parameters_part_encoding() {
        let params = vec![json!({
            "name": "coding",
            "part": [
                {"name": "system", "valueUri": "http://snomed.info/sct"},
                {"name": "code", "valueCode": "371530004"},
                {"name": "display", "valueString": "Clinical consultation report"}
            ]
        })];
        let result = extract_coding_full(&params, "coding").unwrap();
        assert_eq!(result.0, "http://snomed.info/sct");
        assert_eq!(result.1, "371530004");
        assert_eq!(result.2.as_deref(), Some("Clinical consultation report"));
    }

    #[test]
    fn extract_coding_accepts_embedded_coding_resource() {
        let params = vec![json!({
            "name": "coding",
            "resource": {
                "resourceType": "Coding",
                "system": "http://loinc.org",
                "code": "98181-1"
            }
        })];
        let result = extract_coding(&params, "coding").unwrap();
        assert_eq!(result.0, "http://loinc.org");
        assert_eq!(result.1, "98181-1");
    }

    #[test]
    fn extract_coding_accepts_value_coding_alias() {
        let params = vec![json!({
            "name": "valueCoding",
            "valueCoding": {"system": "http://cs.org", "code": "A", "version": "current"}
        })];
        let result = extract_coding_full(&params, "coding").unwrap();
        assert_eq!(result.0, "http://cs.org");
        assert_eq!(result.1, "A");
        assert_eq!(result.3.as_deref(), Some("current"));
    }

    // ── extract_codeable_concept ───────────────────────────────────────────────

    #[test]
    fn extract_codeable_concept_multiple_codings() {
        let params = vec![json!({
            "name": "codeableConcept",
            "valueCodeableConcept": {
                "coding": [
                    {"system": "http://cs1.org", "code": "A"},
                    {"system": "http://cs2.org", "code": "B"}
                ]
            }
        })];
        let codings = extract_codeable_concept(&params, "codeableConcept").unwrap();
        assert_eq!(codings.len(), 2);
        assert_eq!(codings[0], ("http://cs1.org".into(), "A".into()));
        assert_eq!(codings[1], ("http://cs2.org".into(), "B".into()));
    }

    #[test]
    fn extract_codeable_concept_skips_incomplete_entries() {
        let params = vec![json!({
            "name": "codeableConcept",
            "valueCodeableConcept": {
                "coding": [
                    {"system": "http://cs.org"},         // missing code
                    {"code": "B"},                       // missing system
                    {"system": "http://cs.org", "code": "C"}
                ]
            }
        })];
        let codings = extract_codeable_concept(&params, "codeableConcept").unwrap();
        assert_eq!(codings.len(), 1);
        assert_eq!(codings[0].1, "C");
    }

    #[test]
    fn extract_codeable_concept_missing_param_returns_none() {
        let params: Vec<Value> = vec![];
        assert!(extract_codeable_concept(&params, "codeableConcept").is_none());
    }

    #[test]
    fn extract_codeable_concept_accepts_parameters_part_encoding() {
        let params = vec![json!({
            "name": "codeableConcept",
            "part": [{
                "name": "coding",
                "part": [
                    {"name": "system", "valueUri": "http://snomed.info/sct"},
                    {"name": "code", "valueCode": "371530004"},
                    {"name": "display", "valueString": "Clinical consultation report"}
                ]
            }]
        })];
        let codings = extract_codeable_concept(&params, "codeableConcept").unwrap();
        assert_eq!(codings.len(), 1);
        assert_eq!(
            codings[0],
            ("http://snomed.info/sct".into(), "371530004".into())
        );
        let cc = find_codeable_concept_param(&params).unwrap();
        assert!(coding_entries_from_codeable_concept(&cc).is_some());
    }

    #[test]
    fn extract_codeable_concept_accepts_value_codeable_concept_alias() {
        let params = vec![json!({
            "name": "valueCodeableConcept",
            "valueCodeableConcept": {
                "coding": [{"system": "http://cs.org", "code": "C"}]
            }
        })];
        let codings = extract_codeable_concept(&params, "codeableConcept").unwrap();
        assert_eq!(codings, vec![("http://cs.org".into(), "C".into())]);
    }

    #[test]
    fn extract_codeable_concept_accepts_single_coding_object() {
        let params = vec![json!({
            "name": "codeableConcept",
            "valueCodeableConcept": {
                "coding": {"system": "http://cs.org", "code": "C"}
            }
        })];
        let codings = extract_codeable_concept(&params, "codeableConcept").unwrap();
        assert_eq!(codings, vec![("http://cs.org".into(), "C".into())]);
    }
}
