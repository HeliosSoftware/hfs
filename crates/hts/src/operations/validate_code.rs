//! Handlers for `POST /CodeSystem/$validate-code` and
//! `POST /ValueSet/$validate-code`.
//!
//! Both operations accept a FHIR Parameters resource and return a FHIR
//! Parameters resource with a boolean `result`, optional `message`, and
//! optional `display`.
//!
//! **CodeSystem/$validate-code** requires the CodeSystem canonical URL as `url`,
//! or IG Publisher alias `system` on the bare-`code` input path. See
//! `docs/ig-publisher-compatibility.md`.
//!
//! **ValueSet/$validate-code** requires the `url` parameter (ValueSet
//! canonical URL) and optionally accepts `system` (to scope the lookup to a
//! specific code system within the expanded value set).
//!
//! # FHIR specifications
//! - CodeSystem: <https://hl7.org/fhir/codesystem-operation-validate-code.html>
//! - ValueSet:   <https://hl7.org/fhir/valueset-operation-validate-code.html>
use axum::{
    Json,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, header},
    response::Response,
};
use helios_persistence::tenant::TenantContext;
use serde_json::{Value, json};

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::error::HtsError;
use crate::state::{AppState, CacheEpoch, ValidateCodeHandlerCache};
use crate::traits::{CodeSystemOperations, SupplementInfo, TerminologyBackend, ValueSetOperations};
use crate::tx_resources::TxValueSets;

use super::stored_expansion::Plan as StoredPlan;
use crate::types::{ExpansionContains, ValidateCodeRequest, ValidateCodeResponse, ValidationIssue};

use super::format::{fhir_respond, negotiate_format};
use super::params::{
    coding_entries_from_codeable_concept, collect_canonical_params, collect_resource_params,
    ensure_fan_out_within_limit, extract_codeable_concept, extract_coding_full,
    find_codeable_concept_param, find_coding_param, find_resource_param, find_str_param,
    parse_query_string, query_params_to_fhir_params, shared_param_bytes, split_versioned_canonical,
};
use super::reserved_code_space;
use super::validate_input::{
    CodingInput, CodingProblem, cc_coding_path, codeable_concept_codings,
    ensure_version_params_agree, is_problem_issue, problem_issue,
};

/// Identifies which FHIR `$validate-code` input form the operations layer is
/// rendering a response for. Used to keep `OperationOutcome.issue.location`
/// on each emitted issue aligned with the FHIRPath the IG fixtures expect:
/// the bare-code path uses `code` / `system`, while the Coding and
/// CodeableConcept paths use `Coding.code` / `Coding.system`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestPath {
    /// `code` (+ optional `system`/`version`/`display`) parameter.
    BareCode,
    /// `coding` (`valueCoding`) parameter.
    Coding,
    /// `codeableConcept` (`valueCodeableConcept`) parameter.
    CodeableConcept,
}

/// Render a single [`ValidationIssue`] as a FHIR `OperationOutcome.issue`.
fn render_issue(issue: &ValidationIssue) -> Value {
    let mut json_issue = json!({
        "severity": issue.severity,
        "code": issue.fhir_code,
        "details": {
            "coding": [{
                "system": "http://hl7.org/fhir/tools/CodeSystem/tx-issue-type",
                "code": issue.tx_code,
            }],
            "text": issue.text,
        }
    });
    if let Some(msg_id) = issue.message_id.as_deref() {
        json_issue.as_object_mut().unwrap().insert(
            "extension".into(),
            json!([{
                "url": "http://hl7.org/fhir/StructureDefinition/operationoutcome-message-id",
                "valueString": msg_id
            }]),
        );
    }
    if let Some(loc) = issue.location.as_deref() {
        json_issue
            .as_object_mut()
            .unwrap()
            .insert("location".into(), json!([loc]));
    }
    if let Some(expr) = issue.expression.as_deref() {
        json_issue
            .as_object_mut()
            .unwrap()
            .insert("expression".into(), json!([expr]));
    }
    json_issue
}

/// Serialize a [`ValidateCodeResponse`] into a FHIR Parameters JSON value.
///
/// Always includes `result` (boolean). When `resp.issues` is non-empty (or
/// `unknown_system` is supplied), wraps every concern in a multi-entry
/// `OperationOutcome` under the `issues` parameter and joins the issue
/// texts (alphabetically, semicolon-separated) into the top-level `message`
/// parameter — matching the IG tx-ecosystem fixture convention. Falls back
/// to the legacy single-issue path when only `resp.message` is set.
///
/// Echoes `code`, `system`, and `version` (when known) so the IG fixtures
/// can confirm what we validated.
fn build_validate_response(
    resp: ValidateCodeResponse,
    code: Option<&str>,
    system: Option<&str>,
    version: Option<&str>,
    codeable_concept: Option<&Value>,
    unknown_system: Option<&str>,
    request_path: RequestPath,
) -> Value {
    build_validate_response_inner(
        resp,
        code,
        system,
        version,
        codeable_concept,
        unknown_system,
        request_path,
        false,
    )
}

/// Like `build_validate_response`, but with a flag indicating whether the
/// synthesized `UNKNOWN_CODESYSTEM` issue should omit its `location` field.
/// Used by `build_validate_response_async` for the IG `regex-bad/validate-
/// regex-bad` and similar fixtures where the caller's `system` URL is not in
/// the resolved VS's `compose.include[].system` list — those expect only
/// `expression` on the UNKNOWN_CODESYSTEM issue, not `location`.
#[allow(clippy::too_many_arguments)]
fn build_validate_response_inner(
    resp: ValidateCodeResponse,
    code: Option<&str>,
    system: Option<&str>,
    version: Option<&str>,
    codeable_concept: Option<&Value>,
    unknown_system: Option<&str>,
    request_path: RequestPath,
    suppress_unknown_system_location: bool,
) -> Value {
    let mut parameter: Vec<Value> = Vec::new();
    // For the CodeableConcept request path: when the validation produced an
    // `UNKNOWN_CODESYSTEM_VERSION` issue whose caused-by canonical names a
    // version that doesn't appear in any of the input codings, the unknown
    // version came from the VS include's bad pin (not the caller's data).
    // The IG fixtures (`codeableconcept-v10-vs1wb-*`, `codeableconcept-vnn-vs1wb-*`)
    // drop `code` / `system` / `version` echoes in this case because those
    // values describe the VS structure, not the caller's input. When the
    // unknown version IS the caller's coding version (e.g. `vbb-vs10` with
    // coding.version=2.4.0), the echoes ARE expected — the IG `vbb-vs10-*`
    // fixtures show the coding's bad version + the VS's resolved version.
    let suppress_cc_echoes = matches!(request_path, RequestPath::CodeableConcept)
        && resp
            .issues
            .iter()
            .any(|i| i.message_id.as_deref() == Some("UNKNOWN_CODESYSTEM_VERSION"))
        && {
            let coding_versions: Vec<String> = codeable_concept
                .and_then(|cc| cc.get("coding"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| {
                            c.get("version")
                                .and_then(|v| v.as_str())
                                .map(str::to_string)
                        })
                        .collect()
                })
                .unwrap_or_default();
            // Extract the version part of `caused_by_unknown_system` (after
            // the `|`). When it doesn't match any coding's version, the
            // failure is from the VS include's bad pin.
            let caused_version: Option<String> = resp
                .caused_by_unknown_system
                .as_deref()
                .and_then(|c| c.split_once('|').map(|(_, v)| v.to_string()));
            match caused_version {
                Some(v) => !coding_versions.iter().any(|cv| cv == &v),
                None => true,
            }
        };
    if let Some(c) = code {
        if !suppress_cc_echoes {
            parameter.push(json!({"name": "code", "valueCode": c}));
        }
    }
    if let Some(cc) = codeable_concept {
        parameter.push(json!({"name": "codeableConcept", "valueCodeableConcept": cc}));
    }
    if let Some(display) = resp.display {
        parameter.push(json!({"name": "display", "valueString": display}));
    }
    // The IG fixtures expect a top-level `inactive` parameter when the
    // validated concept is inactive (status retired/deprecated/withdrawn/
    // inactive); kept alphabetical between display and issues.
    if resp.inactive == Some(true) {
        parameter.push(json!({"name": "inactive", "valueBoolean": true}));
    }
    // Compose the issue list: backend-provided issues first, then synthesise
    // an `unknown CodeSystem` issue from the operations layer when the input
    // system isn't stored. The IG fixtures (e.g.
    // validation/simple-coding-bad-system) expect both a `code-invalid` /
    // `not-in-vs` issue (from the backend) AND a `not-found` / `not-found`
    // issue pointing at the unknown CodeSystem URL.
    let mut issues: Vec<ValidationIssue> = resp.issues.clone();
    // Rewrite Coding.X locations to bare X for the bare-code request path
    // (per IG `validation-simple-code-bad-code`: location is `code` not
    // `Coding.code` when there is no Coding wrapper in the request).
    if matches!(request_path, RequestPath::BareCode) {
        for issue in &mut issues {
            // Rewrite FHIRPath expression paths for bare-code requests:
            // `Coding.code` → `code`, `Coding.system` → `system`, `Coding` → drop.
            for field in [&mut issue.expression, &mut issue.location] {
                if let Some(path) = field.as_deref() {
                    if let Some(stripped) = path.strip_prefix("Coding.") {
                        *field = Some(stripped.to_string());
                    } else if path == "Coding" {
                        *field = None;
                    }
                }
            }
            // An inactive code is reported on the `code` parameter that
            // carried it.
            if issue.message_id.as_deref() == Some("INACTIVE_CONCEPT_FOUND")
                && issue.expression.is_none()
            {
                issue.expression = Some("code".to_string());
            }
        }
    }
    // For the CodeableConcept request path, rewrite `Coding.X` → `CodeableConcept.coding[0].X`
    // for issues that don't already use a `CodeableConcept.*` path. The IG
    // `validation/simple-codeableconcept-bad-display*` fixtures expect the
    // CodeableConcept-rooted path on display-mismatch issues.
    if matches!(request_path, RequestPath::CodeableConcept) {
        for issue in &mut issues {
            for field in [&mut issue.expression, &mut issue.location] {
                if let Some(path) = field.as_deref() {
                    if let Some(stripped) = path.strip_prefix("Coding.") {
                        *field = Some(format!("CodeableConcept.coding[0].{stripped}"));
                    }
                }
            }
        }
    }
    if let Some(unknown) = unknown_system {
        // The IG fixtures (regex-bad, errors/unknown-system1) consistently
        // wrap the unknown CodeSystem URL in single quotes regardless of
        // whether it's absolute (http://, urn:) or relative.  Relative
        // references additionally trigger the Terminology_TX_System_Relative
        // companion issue below.
        let is_absolute = unknown.starts_with("http://")
            || unknown.starts_with("https://")
            || unknown.starts_with("urn:");
        let text = format!(
            "A definition for CodeSystem '{unknown}' could not be found, so the code cannot be validated"
        );
        let expression = match request_path {
            RequestPath::BareCode => "system".to_string(),
            _ => "Coding.system".to_string(),
        };
        issues.push(ValidationIssue {
            severity: "error".into(),
            fhir_code: "not-found".into(),
            tx_code: "not-found".into(),
            text,
            expression: Some(expression.clone()),
            location: if suppress_unknown_system_location {
                None
            } else {
                Some(expression)
            },
            message_id: Some("UNKNOWN_CODESYSTEM".into()),
        });
        // Local/relative reference: also emit Terminology_TX_System_Relative.
        if !is_absolute {
            let rel_expr = match request_path {
                RequestPath::BareCode => "system".to_string(),
                _ => "Coding.system".to_string(),
            };
            issues.push(ValidationIssue {
                severity: "error".into(),
                fhir_code: "invalid".into(),
                tx_code: "invalid-data".into(),
                text: "Coding.system must be an absolute reference, not a local reference"
                    .to_string(),
                expression: Some(rel_expr.clone()),
                location: Some(rel_expr),
                message_id: Some("Terminology_TX_System_Relative".into()),
            });
        }
    }

    // Determine the message string: when we have structured issues, sort
    // their texts alphabetically and join with `; ` (matches the IG fixture
    // convention). When we don't, fall back to the response's own `message`
    // (legacy single-message path used by older code in $translate, etc.).
    // Error-severity issues always contribute to the top-level `message`.
    // Inactive/status warnings (`INACTIVE_CONCEPT_FOUND`) also contribute —
    // the IG `inactive/validate-inactive-*` fixtures expect their text in
    // the top-level `message` parameter even though they are warnings.
    // Lenient-display-validation warnings also contribute — the IG
    // `validation/simple-coding-bad-displayW` fixture echoes the warning
    // text in `message` even though severity=warning.
    // Info-severity language warnings (NO_VALID_DISPLAY_FOUND_NONE_FOR_LANG_*)
    // also contribute — IG `display/validation-right-de-en` etc. expect them.
    let message_str: Option<String> = if !issues.is_empty() {
        let mut texts: Vec<&str> = issues
            .iter()
            .filter(|i| {
                i.severity == "error"
                    || (i.severity == "warning"
                        && (i.message_id.as_deref() == Some("INACTIVE_CONCEPT_FOUND")
                            || i.message_id.as_deref() == Some("DEPRECATED_CONCEPT_FOUND")
                            || i.message_id.as_deref() == Some("CODESYSTEM_VERSION_NEEDED")
                            || i.message_id.as_deref() == Some("UNKNOWN_CODESYSTEM")
                            || i.message_id.as_deref()
                                == Some("UNKNOWN_CODESYSTEM_CODING_NOT_CHECKED")
                            || is_problem_issue(i)
                            || i.tx_code == "invalid-display"))
                    || (i.severity == "information"
                        && i.message_id
                            .as_deref()
                            .is_some_and(|m| m == "NO_VALID_DISPLAY_FOUND_NONE_FOR_LANG_OK"))
            })
            .map(|i| i.text.as_str())
            .collect();
        if texts.is_empty() {
            None
        } else {
            texts.sort();
            Some(texts.join("; "))
        }
    } else {
        resp.message.clone()
    };

    if !issues.is_empty() {
        let oo_issues: Vec<Value> = issues.iter().map(render_issue).collect();
        parameter.push(json!({
            "name": "issues",
            "resource": {
                "resourceType": "OperationOutcome",
                "issue": oo_issues,
            }
        }));
    } else if let Some(msg) = message_str.as_deref() {
        // Legacy fallback: no structured issues but we still have a message
        // (e.g. an unknown ValueSet path in postgres backend). Emit a single
        // catch-all OperationOutcome so the response shape stays compatible
        // with older fixture matchers.
        let (issue_code, tx_code) = if resp.result {
            ("invalid", "invalid-display")
        } else {
            ("code-invalid", "not-in-vs")
        };
        let severity = if resp.result { "warning" } else { "error" };
        parameter.push(json!({
            "name": "issues",
            "resource": {
                "resourceType": "OperationOutcome",
                "issue": [{
                    "severity": severity,
                    "code": issue_code,
                    "details": {
                        "coding": [{
                            "system": "http://hl7.org/fhir/tools/CodeSystem/tx-issue-type",
                            "code": tx_code,
                        }],
                        "text": msg,
                    },
                    "expression": ["Coding.code"],
                }]
            }
        }));
    }
    if let Some(msg) = message_str.as_deref() {
        parameter.push(json!({"name": "message", "valueString": msg}));
    }
    // `normalized-code` parameter — surfaces the canonical-case code when the
    // backend matched via the `caseSensitive: false` fallback. The IG
    // `case/case-coding-insensitive-code1-{2,3}` fixtures place this between
    // `issues` and `result` in the response Parameters.
    if let Some(ref nc) = resp.normalized_code {
        parameter.push(json!({"name": "normalized-code", "valueCode": nc}));
    }
    // result is driven by error-severity issues when we have any; otherwise
    // honour the backend's `resp.result`.
    let final_result = if issues.is_empty() {
        resp.result
    } else {
        !issues.iter().any(|i| i.severity == "error")
    };
    parameter.push(json!({"name": "result", "valueBoolean": final_result}));
    // `status` parameter — surfaces the concept's standards-status extension
    // (e.g. "deprecated", "withdrawn"). The IG `extensions/validate-code-inactive`
    // fixture echoes this between `result` and `system`.
    if let Some(ref status) = resp.concept_status {
        parameter.push(json!({"name": "status", "valueCode": status}));
    }
    if let Some(s) = system {
        // Suppress for CC path with UNKNOWN_CODESYSTEM_VERSION
        // (see `suppress_cc_echoes` above for rationale).
        if !suppress_cc_echoes {
            parameter.push(json!({"name": "system", "valueUri": s}));
        }
    }
    if let Some(v) = version {
        if !suppress_cc_echoes {
            parameter.push(json!({"name": "version", "valueString": v}));
        }
    }
    if let Some(u) = unknown_system {
        parameter.push(json!({"name": "x-unknown-system", "valueCanonical": u}));
    } else if let Some(ref canonical) = resp.unknown_system {
        parameter.push(json!({"name": "x-unknown-system", "valueCanonical": canonical}));
    }
    if let Some(ref canonical) = resp.caused_by_unknown_system {
        parameter.push(json!({"name": "x-caused-by-unknown-system", "valueCanonical": canonical}));
    }
    json!({
        "resourceType": "Parameters",
        "parameter": parameter
    })
}

/// Look up the `status` property of a concept (e.g. `retired`, `deprecated`,
/// `withdrawn`, `inactive`). Returns `None` when the concept has no status
/// Extract a VS-implied `displayLanguage` from a stored ValueSet resource.
///
/// The IG `validation/simple-coding-bad-language-vs(lang)` fixtures attach a
/// language constraint to the VS itself rather than supplying `displayLanguage`
/// in the request. Two sources are checked, in priority order:
///
/// 1. `compose.extension[valueset-expansion-parameter]` whose nested `name=displayLanguage`
///    extension carries the language code (`valueCode`).
/// 2. Top-level `ValueSet.language` — used when no expansion-parameter override exists.
///
/// Returns `None` when the VS is absent or carries no language hint.
fn vs_implied_display_language(vs: &Value) -> Option<String> {
    // 1. compose.extension[valueset-expansion-parameter] -> displayLanguage
    if let Some(exts) = vs
        .get("compose")
        .and_then(|c| c.get("extension"))
        .and_then(|e| e.as_array())
    {
        for ext in exts {
            let url_match = ext.get("url").and_then(|u| u.as_str())
                == Some("http://hl7.org/fhir/StructureDefinition/valueset-expansion-parameter");
            if !url_match {
                continue;
            }
            // Nested extension array: { name: "displayLanguage" } + { value: "<code>" }.
            let inner = match ext.get("extension").and_then(|e| e.as_array()) {
                Some(a) => a,
                None => continue,
            };
            let mut is_display_language = false;
            let mut lang_value: Option<String> = None;
            for sub in inner {
                let sub_url = sub.get("url").and_then(|u| u.as_str()).unwrap_or("");
                match sub_url {
                    "name" => {
                        if sub.get("valueCode").and_then(|v| v.as_str()) == Some("displayLanguage")
                        {
                            is_display_language = true;
                        }
                    }
                    "value" => {
                        if let Some(s) = sub
                            .get("valueCode")
                            .and_then(|v| v.as_str())
                            .or_else(|| sub.get("valueString").and_then(|v| v.as_str()))
                        {
                            lang_value = Some(s.to_string());
                        }
                    }
                    _ => {}
                }
            }
            if is_display_language {
                if let Some(v) = lang_value {
                    if !v.is_empty() {
                        return Some(v);
                    }
                }
            }
        }
    }
    // 2. Top-level ValueSet.language.
    if let Some(s) = vs.get("language").and_then(|v| v.as_str()) {
        if !s.is_empty() {
            return Some(s.to_string());
        }
    }
    None
}

/// property, when the property value is `active` or `inactive` (the generic
/// status), or when the lookup fails. Used to drive the second
/// "has a status of <X>" warning for non-`inactive` inactive concepts.
async fn lookup_concept_status<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    system: &str,
    code: &str,
) -> Option<String> {
    let req = crate::types::LookupRequest {
        selected_code_system_id: None,
        system: system.to_string(),
        code: code.to_string(),
        version: None,
        display_language: None,
        expression: None,
        properties: vec!["status".to_string()],
        date: None,
        use_supplements: vec![],
    };
    let resp = CodeSystemOperations::lookup(backend, ctx, req).await.ok()?;
    for prop in resp.properties {
        if prop.code == "status" {
            let status = prop.value;
            if status != "active" && status != "inactive" && !status.is_empty() {
                return Some(status);
            }
        }
    }
    None
}

/// Apply IG-style language-aware display validation to a `validate-code`
/// response.
///
/// Rewrites or inserts the `invalid-display` issue using the canonical
/// wording the IG fixtures expect (`display/`, `language2/`, `validation/`):
///
///   "Wrong Display Name 'X' for <system>#<code>. Valid display is 'Y' (lang)
///    (for the language(s) 'L')"
///
/// or, when `displayLanguage` was requested but the CodeSystem has no
/// designation in that language and the supplied display does match the
/// default-language display:
///
///   "There are no valid display names found for the code <system>#<code>
///    for language(s) 'L'. The display is 'Y' which is a valid display for the
///    default language"  (info severity, `NO_VALID_DISPLAY_FOUND_NONE_FOR_LANG_OK`,
///    where 'Y' is the supplied display)
///
/// or, when no display in the requested language exists AND the supplied
/// display doesn't match either:
///
///   "Wrong Display Name 'X' for <system>#<code>. There are no valid display
///    names found for language(s) 'L'. Default display is 'Y'"
///   (error severity, `NO_VALID_DISPLAY_FOUND_NONE_FOR_LANG_ERR`)
///
/// Also updates `resp.display` to the language-preferred designation value
/// when one matches `displayLanguage`.
#[allow(clippy::too_many_arguments)]
async fn apply_language_display_validation<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    system_url: &str,
    code: &str,
    cs_resource: &Value,
    display_language: Option<&str>,
    expected_display: Option<&str>,
    supplements: &[SupplementInfo],
    lenient_display_validation: bool,
    version_in_use: Option<&str>,
    resp: &mut ValidateCodeResponse,
) {
    // CodeSystem.language is the language of the primary `display` field.
    // None when the CS doesn't declare a language.
    let cs_language: Option<String> = cs_resource
        .get("language")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    // Fetch all designations for this concept. Failures (e.g. unknown system)
    // are non-fatal — fall back to an empty list so the default-display logic
    // still runs.
    let designations = backend
        .concept_designations(ctx, system_url, &[code.to_string()])
        .await
        .ok()
        .and_then(|mut m| m.remove(code))
        .unwrap_or_default();

    // Pull in designations contributed by any applied supplements so the
    // valid-display universe matches what `rescue_via_supplements` accepts.
    // This is what lets `display="ectenoot"` validate against a base CS with
    // no Dutch designation when a supplement provides one (IG
    // `extensions/validate-coding-good-supplement` fixtures).
    let supplements = super::supplements::supplements_in_use(
        backend,
        ctx,
        supplements,
        system_url,
        version_in_use,
    )
    .await;
    let supplement_designations: Vec<crate::traits::ConceptDesignation> = if supplements.is_empty()
    {
        Vec::new()
    } else {
        let supp_urls: Vec<String> = supplements
            .iter()
            .map(|s| s.supplement_url().to_string())
            .collect();
        backend
            .supplement_designations(ctx, &supp_urls, &[code.to_string()])
            .await
            .ok()
            .and_then(|mut m| m.remove(code))
            .unwrap_or_default()
    };

    let default_display: Option<String> = resp.display.clone();

    // Collect (display_value, language_tag_opt) pairs for every valid display:
    // the default display tagged with the CS language, plus every designation
    // that has a language attached.
    // A designation only counts as a "valid display" alternative when it is
    // genuinely a display term rather than an alternative-purpose label:
    //   - no `use.code` (default = display), or the FHIR-standard `display` use;
    //   - a terminology-native description type, identified by its `use.system`
    //     (e.g. SNOMED CT synonyms/FSNs carry `use.system = http://snomed.info/sct`
    //     with a description-type concept id like `900000000000013009` as the
    //     code — these ARE the display terms, and `$lookup` surfaces them, so
    //     `$validate-code` must too, otherwise a German SNOMED display can never
    //     be resolved or accepted).
    // Designations whose use comes from the FHIR designation-usage code system
    // with a non-`display` code (e.g. `olde-english`, `consumer-name`) are
    // alternative-purpose terms, not displays — including them in the
    // "Valid display is …" message misrepresents what counts as a correct
    // display, and the IG `batch/batch-validate-bad` fixture expects them
    // excluded.
    const SNOMED_SYSTEM: &str = "http://snomed.info/sct";
    fn is_display_alternative(use_system: Option<&str>, use_code: Option<&str>) -> bool {
        match use_code {
            None => true,
            Some(c) if c.eq_ignore_ascii_case("display") => true,
            // Terminology-native description types (e.g. all SNOMED CT
            // description types) are legitimate display terms.
            Some(_) => use_system.is_some_and(|s| s.eq_ignore_ascii_case(SNOMED_SYSTEM)),
        }
    }

    // Whether the code has a display at all: its own, or a designation that
    // is one (no use, or designation-usage#display). A code that has only
    // other designations (synonyms) has no known display; they are still
    // accepted, but a display that is none of them is told so.
    fn is_display_designation(d: &crate::traits::ConceptDesignation) -> bool {
        !d.value.is_empty()
            && d.use_code
                .as_deref()
                .is_none_or(|c| c.eq_ignore_ascii_case("display"))
    }
    let has_known_display = default_display.is_some()
        || designations.iter().any(is_display_designation)
        || supplement_designations.iter().any(is_display_designation);

    let mut displays_for_lang: Vec<(String, Option<String>)> = Vec::new();
    if let Some(d) = default_display.as_deref() {
        displays_for_lang.push((d.to_string(), cs_language.clone()));
    }
    for desig in &designations {
        if !desig.value.is_empty()
            && is_display_alternative(desig.use_system.as_deref(), desig.use_code.as_deref())
        {
            displays_for_lang.push((desig.value.clone(), desig.language.clone()));
        }
    }
    for desig in &supplement_designations {
        if !desig.value.is_empty()
            && is_display_alternative(desig.use_system.as_deref(), desig.use_code.as_deref())
            && !displays_for_lang
                .iter()
                .any(|(v, _)| v.eq_ignore_ascii_case(&desig.value))
        {
            // A supplement display or designation that has no language is a
            // correct display in any language, so in the one asked for.
            let language = desig
                .language
                .clone()
                .or_else(|| first_requested_language(display_language));
            displays_for_lang.push((desig.value.clone(), language));
        }
    }

    // The "language(s) 'L'" tail of the IG message. `--` means "no language
    // requested" (the request omitted `displayLanguage` entirely).
    let lang_tail: String = match display_language {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => "--".to_string(),
    };

    // The displayLanguage parameter may carry a comma-separated list (e.g.
    // `de,it,zh` per the IG `validation/simple-code-good-language` fixture).
    // Split on `,` (trim each) so we can match any of the requested languages.
    let requested_langs: Vec<String> = display_language
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect()
        })
        .unwrap_or_default();

    // Find the "preferred" display in any of the requested languages, if any.
    // Matching is BCP-47-aware (RFC 4647 Lookup, see [`crate::language`]):
    // an exact tag wins, then a stored dialect of a requested tag
    // (`de` → `de-CH`), then truncations of a requested tag (`de-DE` → `de`);
    // ties keep the earliest designation.
    let preferred_for_lang: Option<&(String, Option<String>)> = if requested_langs.is_empty() {
        None
    } else {
        displays_for_lang
            .iter()
            .filter_map(|entry| {
                let stored = entry.1.as_deref()?;
                requested_langs
                    .iter()
                    .filter_map(|req| crate::language::lang_match_rank(req, stored))
                    .min()
                    .map(|rank| (rank, entry))
            })
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, entry)| entry)
    };

    // Surface the language-preferred display on the response (overriding the
    // CS default). The IG `display/validation-right-de-ende-response` fixture
    // expects `display=Anzeige1` even though the request supplied
    // `displayLanguage=de` alongside the (matching) German designation.
    if let Some((value, _)) = preferred_for_lang {
        resp.display = Some(value.clone());
    }

    // Without a caller-supplied expected_display there's nothing to
    // language-validate — return now. resp.display has already been updated.
    let Some(expected) = expected_display else {
        return;
    };
    if expected.is_empty() {
        return;
    }

    // Skip language-aware validation when:
    //   1. No `displayLanguage` was requested, AND
    //   2. The backend already accepted the supplied display (no
    //      `invalid-display` issue is present),
    // because in that case the display has been validated against a broader
    // set than just our concept designations (e.g. a supplement designation
    // rescued the response in `rescue_via_supplements`).  Re-running our
    // narrower check here would spuriously turn an accepted display into a
    // mismatch error.
    //
    // A code with no display of its own was not checked by the backend at
    // all (there is nothing to compare with), so it is checked here against
    // its designations, whether or not it is in the value set.
    // Nothing defines a code in a reserved code space that only has the
    // default display of the space: no display is wrong for it, which the
    // answer already says.
    if resp
        .issues
        .iter()
        .any(|i| i.message_id.as_deref() == Some(reserved_code_space::DISPLAY_NOT_FIXED))
    {
        return;
    }
    let has_existing_invalid_display = resp.issues.iter().any(|i| i.tx_code == "invalid-display");
    let only_designations = default_display.is_none() && !displays_for_lang.is_empty();
    if display_language.is_none() && !has_existing_invalid_display && !only_designations {
        return;
    }
    // Errors that are not about the display stay, with their outcome.
    let other_failure: Option<String> = (only_designations && !resp.result)
        .then(|| {
            resp.issues
                .iter()
                .filter(|i| i.severity == "error" && i.tx_code != "invalid-display")
                .map(|i| i.text.clone())
                .collect::<Vec<_>>()
        })
        .filter(|texts| !texts.is_empty())
        .map(|texts| texts.join("; "));

    // Decide whether the supplied display is valid. The accepted set mirrors
    // exactly the choices advertised by `format_valid_displays`:
    //   - If a requested displayLanguage is set AND the code has designation(s)
    //     in that language, the display is valid when it matches ANY of those
    //     language designations — not only the single language-preferred term.
    //     A concept routinely has several valid synonyms per language (e.g.
    //     SNOMED `22298006` accepts both "Myokardinfarkt" and "Herzinfarkt"
    //     for `de`), and every one of them is listed as a valid choice in the
    //     mismatch message, so every one of them must validate.
    //   - Otherwise (no displayLanguage, or the requested language has no
    //     designation), any (default | designation) value is accepted.
    // A designation language is one asked for under BCP-47 matching: `fi`
    // serves a request for `fi-FI` (`language/language-prefix-validate-region`),
    // and `fi` does not serve `fil`.
    let matches_requested_language = |stored: &str| {
        requested_langs
            .iter()
            .any(|req| crate::language::lang_matches(req, stored))
    };
    let display_matches: bool = {
        let in_lang: Vec<&(String, Option<String>)> = if requested_langs.is_empty() {
            Vec::new()
        } else {
            displays_for_lang
                .iter()
                .filter(|(_, l)| l.as_deref().is_some_and(matches_requested_language))
                .collect()
        };
        if in_lang.is_empty() {
            // No display in a language asked for: a display of the default
            // language is valid, one of another language is not (`fil` is
            // asked for, and `fi` is not a form of it:
            // `language/language-prefix-validate-fil-fi`).
            displays_for_lang
                .iter()
                .filter(|(_, l)| {
                    requested_langs.is_empty()
                        || match (l.as_deref(), cs_language.as_deref()) {
                            (None, _) => true,
                            (Some(stored), Some(default)) => {
                                crate::language::lang_matches(default, stored)
                            }
                            (Some(_), None) => false,
                        }
                })
                .any(|(v, _)| v.eq_ignore_ascii_case(expected))
        } else {
            in_lang
                .iter()
                .any(|(v, _)| v.eq_ignore_ascii_case(expected))
        }
    };

    // Determine whether the CS has any display in any of the requested
    // languages. `displayLanguage` may be a comma-separated list.
    let has_display_in_lang: bool = if requested_langs.is_empty() {
        true
    } else {
        displays_for_lang
            .iter()
            .any(|(_, lang_opt)| lang_opt.as_deref().is_some_and(matches_requested_language))
    };

    // Capture the severity of the existing `invalid-display` issue so the
    // lenient-display-validation case (backend-emitted "warning" severity)
    // can be preserved when we rebuild the issue with the language-aware
    // text. Only honoured when the new issue is itself a mismatch error.
    let prior_invalid_display_severity: Option<String> = resp
        .issues
        .iter()
        .find(|i| i.tx_code == "invalid-display")
        .map(|i| i.severity.clone());

    // Strip any pre-existing `invalid-display` issue the backend emitted —
    // we will rebuild it (or skip it) using the language-aware wording.
    resp.issues.retain(|i| i.tx_code != "invalid-display");

    // Always emit `Coding.display` here; the downstream BareCode rewriter
    // in `build_validate_response` strips the `Coding.` prefix when the
    // request used the bare-code form, so we don't branch on the request
    // path here. Many IG `parameters/` and `validation/` fixtures omit
    // `location` from the issue body and don't mark it `$optional-properties$`,
    // so we only emit `expression` to stay strict-comparator-safe.
    let expression: Option<String> = Some("Coding.display".to_string());
    let location: Option<String> = None;

    if display_matches && other_failure.is_some() {
        // Nothing to say about the display, and the outcome is not its.
    } else if display_matches {
        // The supplied display is valid. If the request asked for a language
        // that the CS doesn't have a designation in, emit the
        // `NO_VALID_DISPLAY_FOUND_NONE_FOR_LANG_OK` info-level notice.
        if !has_display_in_lang && cs_language.is_some() {
            // Echo the *supplied* display (it validated as a valid display in
            // the default language — either the primary `display` or an
            // alternate designation), not our chosen default. The IG
            // `validation/simple-code-good-language-none` fixture supplies the
            // alternate designation "Alternate Display 2aII" and expects it
            // quoted back, and uses the wording "a valid display for the
            // default language" regardless of primary-vs-alternate.
            let text = format!(
                "There are no valid display names found for the code {system_url}#{code} for language(s) '{lang_tail}'. The display is '{expected}' which is a valid display for the default language"
            );
            resp.issues.push(ValidationIssue {
                severity: "information".into(),
                fhir_code: "invalid".into(),
                tx_code: "invalid-display".into(),
                text: text.clone(),
                expression,
                location,
                message_id: Some("NO_VALID_DISPLAY_FOUND_NONE_FOR_LANG_OK".into()),
            });
            resp.result = true;
            // Replace any backend-set message that is now stale.
            resp.message = Some(text);
        } else {
            // Display matches AND the requested language is satisfied (or no
            // language was requested). Drop any stale message.
            resp.message = None;
            resp.result = true;
        }
    } else {
        // Supplied display is wrong. Pick the wording variant.

        // Whitespace-only mismatch detection: if the supplied display equals
        // some valid display after collapsing whitespace, the IG uses the
        // `Display_Name_WS_*` message-id variant (text wording is identical).
        fn collapse_ws(s: &str) -> String {
            s.split_whitespace().collect::<Vec<_>>().join(" ")
        }
        let expected_collapsed = collapse_ws(expected);
        let is_whitespace_only_mismatch = displays_for_lang
            .iter()
            .any(|(v, _)| collapse_ws(v).eq_ignore_ascii_case(&expected_collapsed))
            && displays_for_lang
                .iter()
                .all(|(v, _)| !v.eq_ignore_ascii_case(expected));

        let (text, message_id) = if !has_known_display {
            // Only designations that are not displays: name them.
            let names = displays_for_lang
                .iter()
                .map(|(value, language)| match language.as_deref() {
                    Some(language) if !language.is_empty() => format!("'{value}' ({language})"),
                    _ => format!("'{value}'"),
                })
                .collect::<Vec<_>>();
            if names.is_empty() {
                // A concept with no display and no designation has nothing
                // to name (`membership/no-display-at-all`).
                let txt = format!(
                    "Wrong Display Name '{expected}' for {system_url}#{code}. There is no known display for this code, and it has no designations"
                );
                (txt, "NO_KNOWN_DISPLAY_NONE".to_string())
            } else {
                let only = match names.as_slice() {
                    [one] => format!(", only the designation {one}"),
                    many => format!(", only {} designations: {}", many.len(), many.join(" or ")),
                };
                let txt = format!(
                    "Wrong Display Name '{expected}' for {system_url}#{code}. There is no known display for this code{only} (for the language(s) '{lang_tail}')"
                );
                (txt, "NO_KNOWN_DISPLAY".to_string())
            }
        } else if !has_display_in_lang && cs_language.is_some() && display_language.is_some() {
            // No designation in the requested language — fall back to default.
            let default = default_display.as_deref().unwrap_or("");
            let txt = format!(
                "Wrong Display Name '{expected}' for {system_url}#{code}. There are no valid display names found for language(s) '{lang_tail}'. Default display is '{default}'"
            );
            (txt, "NO_VALID_DISPLAY_FOUND_NONE_FOR_LANG_ERR".to_string())
        } else if is_whitespace_only_mismatch {
            let valid_str = format_valid_displays(&displays_for_lang, display_language);
            let txt = format!(
                "Wrong Display Name '{expected}' for {system_url}#{code}. {valid_str} (for the language(s) '{lang_tail}')"
            );
            (
                txt,
                "Display_Name_WS_for__should_be_one_of__instead_of".to_string(),
            )
        } else {
            // CS has a display in the requested language (or no language
            // requested): list the valid display(s).
            let valid_str = format_valid_displays(&displays_for_lang, display_language);
            let txt = format!(
                "Wrong Display Name '{expected}' for {system_url}#{code}. {valid_str} (for the language(s) '{lang_tail}')"
            );
            (
                txt,
                "Display_Name_for__should_be_one_of__instead_of".to_string(),
            )
        };

        // Honour `lenient-display-validation`: the mismatch is a warning (and
        // `result` stays true) when the caller passed the flag, OR when the
        // backend already softened its own issue to a warning. The flag must
        // be consulted directly here because this language-aware pass can
        // surface a mismatch the backend never saw — e.g. the caller's display
        // matches the concept's default display but not the requested
        // `displayLanguage` designation, so the backend accepted it and emitted
        // no issue for us to inherit a severity from.
        let lenient = lenient_display_validation
            || prior_invalid_display_severity.as_deref() == Some("warning");
        let severity = if lenient { "warning" } else { "error" }.to_string();
        resp.issues.push(ValidationIssue {
            severity,
            fhir_code: "invalid".into(),
            tx_code: "invalid-display".into(),
            text: text.clone(),
            expression,
            location,
            message_id: Some(message_id),
        });
        if default_display.is_none() {
            // Not the display that was found wrong: what the code does have.
            resp.display = displays_for_lang.first().map(|(value, _)| value.clone());
        }
        match other_failure {
            Some(other) if !lenient => resp.message = Some(format!("{other}; {text}")),
            Some(_) => {}
            None => {
                resp.message = Some(text);
                resp.result = lenient;
            }
        }
    }
}

/// The codings of a CodeableConcept, other than the validated one, whose
/// code is inactive in its code system: `(index in the concept, code)`.
/// One lookup per code system the other codings name; a coding that repeats
/// the validated one is not reported twice.
async fn inactive_other_codings<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    codings: &[(String, String)],
    validated_idx: usize,
    validated: (&str, &str),
) -> Vec<(usize, String)> {
    let mut by_system: indexmap::IndexMap<&str, Vec<(usize, &str)>> = indexmap::IndexMap::new();
    for (idx, (system, code)) in codings.iter().enumerate() {
        if idx == validated_idx || (system.as_str(), code.as_str()) == validated {
            continue;
        }
        by_system
            .entry(system.as_str())
            .or_default()
            .push((idx, code.as_str()));
    }
    let mut inactive = Vec::new();
    for (system, entries) in by_system {
        let codes: Vec<String> = entries.iter().map(|(_, code)| code.to_string()).collect();
        let Ok(flags) = backend.concept_expansion_flags(ctx, system, &codes).await else {
            continue;
        };
        for (idx, code) in entries {
            if flags.get(code).is_some_and(|f| f.inactive) {
                inactive.push((idx, code.to_string()));
            }
        }
    }
    inactive.sort();
    inactive
}

/// What the built-in properties say about a stored `CodeSystem.concept`
/// entry, under the codes `declared` (the `CodeSystem.property` array) gives
/// those properties. The same reading as `$expand` and the filters use.
fn concept_known_values(
    entry: &Value,
    declared: Option<&Value>,
) -> Option<crate::backends::known_properties::KnownValues> {
    let properties = entry.get("property").and_then(Value::as_array)?;
    let pairs: Vec<(&str, String)> = properties
        .iter()
        .filter_map(|p| {
            let code = p.get("code").and_then(Value::as_str)?;
            let value = p.as_object()?.iter().find_map(|(key, value)| {
                key.strip_prefix("value")
                    .filter(|rest| !rest.is_empty())
                    .and(match value {
                        Value::String(s) => Some(s.clone()),
                        Value::Bool(b) => Some(b.to_string()),
                        _ => None,
                    })
            })?;
            Some((code, value))
        })
        .collect();
    Some(
        crate::backends::known_properties::KnownPropertyCodes::from_declarations(declared)
            .values(pairs.iter().map(|(code, value)| (*code, value.as_str()))),
    )
}

/// Inspect the concept's stored `extension[]` and `designation[].extension[]`
/// arrays for `structuredefinition-standards-status` markers. When the concept
/// itself is marked `deprecated`/`withdrawn`, emit a `DEPRECATED_CONCEPT_FOUND`
/// warning and surface the status as `resp.concept_status` (rendered as the
/// top-level `status` parameter).  When a designation matching the supplied
/// `expected_display` is marked deprecated/withdrawn, emit an
/// `INACTIVE_DISPLAY_FOUND` issue that names the designation's status - an
/// error, or a warning with `lenient-display-validation` - and replace
/// `resp.display` with the concept's primary display so the response
/// advertises the still-valid name.
///
/// Drives the IG `extensions/validate-code-inactive` and
/// `extensions/validate-code-inactive-display` fixtures.
#[allow(clippy::too_many_arguments)]
async fn apply_concept_extension_status<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    system_url: &str,
    code: &str,
    request_path: RequestPath,
    expected_display: Option<&str>,
    lenient_display_validation: bool,
    declared_properties: Option<&Value>,
    resp: &mut ValidateCodeResponse,
) {
    let entry_map = match backend
        .concept_resource_entries(ctx, system_url, &[code.to_string()])
        .await
    {
        Ok(m) => m,
        Err(_) => return,
    };
    let Some(entry) = entry_map.get(code) else {
        return;
    };

    // (a) Concept-level standards-status extension.
    if let Some(exts) = entry.get("extension").and_then(|e| e.as_array()) {
        for ext in exts {
            if ext.get("url").and_then(|u| u.as_str())
                != Some(
                    "http://hl7.org/fhir/StructureDefinition/structuredefinition-standards-status",
                )
            {
                continue;
            }
            let status_code = match ext.get("valueCode").and_then(|v| v.as_str()) {
                Some(s) => s,
                None => continue,
            };
            if !matches!(status_code, "deprecated" | "withdrawn") {
                continue;
            }
            // Surface as top-level `status` parameter.
            if resp.concept_status.is_none() {
                resp.concept_status = Some(status_code.to_string());
            }
            // Emit DEPRECATED_CONCEPT_FOUND warning. Skip if already present
            // (e.g. multiple paths might call this).
            let already = resp
                .issues
                .iter()
                .any(|i| i.message_id.as_deref() == Some("DEPRECATED_CONCEPT_FOUND"));
            if !already {
                let text =
                    format!("The concept '{code}' is {status_code} and its use should be reviewed");
                let (loc_path, expr_path) = match request_path {
                    RequestPath::BareCode => ("code".to_string(), "code".to_string()),
                    RequestPath::CodeableConcept => (
                        "CodeableConcept.coding[0].code".to_string(),
                        "CodeableConcept.coding[0].code".to_string(),
                    ),
                    // About the coding, as the warning for an inactive code
                    // is (IG `extensions/validate-supplement-prop-base-code5`).
                    _ => ("Coding".to_string(), "Coding".to_string()),
                };
                resp.issues.push(ValidationIssue {
                    severity: "warning".into(),
                    fhir_code: "business-rule".into(),
                    tx_code: "code-comment".into(),
                    text,
                    expression: Some(expr_path),
                    location: Some(loc_path),
                    message_id: Some("DEPRECATED_CONCEPT_FOUND".into()),
                });
            }
            break;
        }
    }

    // (a2) The `deprecated` built-in property: a `deprecated` flag, or a
    // `status` of `deprecated`, stated under whatever code the code system
    // gives those properties. A deprecated code stays valid (it is not
    // inactive), so this is a warning whatever the outcome of the
    // validation. The `status` parameter says `deprecated` when that is the
    // concept's status as `$expand` reports it: not for a concept that states
    // another status, nor for one that the `inactive` flag makes inactive.
    let already_deprecated = resp
        .issues
        .iter()
        .any(|i| i.message_id.as_deref() == Some("DEPRECATED_CONCEPT_FOUND"));
    let known = concept_known_values(entry, declared_properties);
    if let Some(known) = known.filter(|known| known.deprecated && !already_deprecated) {
        if resp.concept_status.is_none() && known.status.iter().any(|s| s == "deprecated") {
            resp.concept_status = Some("deprecated".to_string());
        }
        resp.issues.push(ValidationIssue {
            severity: "warning".into(),
            fhir_code: "business-rule".into(),
            tx_code: "code-comment".into(),
            text: format!("The concept '{code}' is deprecated and its use should be reviewed"),
            expression: None,
            location: None,
            message_id: Some("DEPRECATED_CONCEPT_FOUND".into()),
        });
    }

    // (b) Designation-level standards-status: only fires when the caller
    // supplied a `display` that matches one of the concept's designations,
    // AND that designation carries a deprecated/withdrawn status. The IG
    // `validate-code-inactive-display` fixture expects:
    //   - resp.display = the concept's primary display (rescuing it)
    //   - INACTIVE_DISPLAY_FOUND warning naming the supplied (now-inactive)
    //     display and the still-valid display(s).
    let Some(expected) = expected_display else {
        return;
    };
    if expected.is_empty() {
        return;
    }
    let Some(designations) = entry.get("designation").and_then(|d| d.as_array()) else {
        return;
    };
    let primary_display: Option<String> = entry
        .get("display")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    for desig in designations {
        let value = match desig.get("value").and_then(|v| v.as_str()) {
            Some(s) => s,
            None => continue,
        };
        if !value.eq_ignore_ascii_case(expected) {
            continue;
        }
        let Some(d_exts) = desig.get("extension").and_then(|e| e.as_array()) else {
            continue;
        };
        let mut desig_status: Option<&str> = None;
        for d_ext in d_exts {
            if d_ext.get("url").and_then(|u| u.as_str())
                != Some(
                    "http://hl7.org/fhir/StructureDefinition/structuredefinition-standards-status",
                )
            {
                continue;
            }
            if let Some(c) = d_ext.get("valueCode").and_then(|v| v.as_str()) {
                if matches!(c, "deprecated" | "withdrawn") {
                    desig_status = Some(c);
                    break;
                }
            }
        }
        let Some(status_code) = desig_status else {
            continue;
        };
        // Replace the response display with the concept's primary display so
        // the response advertises the canonical (active) name.
        if let Some(pd) = primary_display.as_deref() {
            resp.display = Some(pd.to_string());
        }
        // Drop any pre-existing display-mismatch issue — the supplied display
        // matched a known designation, just an inactive one.
        resp.issues.retain(|i| i.tx_code != "invalid-display");
        let valid_str = match primary_display.as_deref() {
            Some(d) => format!("'{d}'"),
            None => "(none)".to_string(),
        };
        let text = format!(
            "'{expected}' is no longer considered a correct display for code '{code}' (status = {status_code}). The correct display is {valid_str}"
        );
        let already = resp
            .issues
            .iter()
            .any(|i| i.message_id.as_deref() == Some("INACTIVE_DISPLAY_FOUND"));
        if !already {
            let (loc_path, expr_path) = match request_path {
                RequestPath::BareCode => ("display".to_string(), "display".to_string()),
                RequestPath::CodeableConcept => (
                    "CodeableConcept.coding[0].display".to_string(),
                    "CodeableConcept.coding[0].display".to_string(),
                ),
                _ => ("Coding.display".to_string(), "Coding.display".to_string()),
            };
            // A display that is no longer correct is a wrong display: an
            // error, unless the caller asked for lenient display validation,
            // which makes it a warning.
            let severity = if lenient_display_validation {
                "warning"
            } else {
                "error"
            };
            resp.issues.push(ValidationIssue {
                severity: severity.into(),
                fhir_code: "invalid".into(),
                tx_code: "display-comment".into(),
                text: text.clone(),
                expression: Some(expr_path),
                location: Some(loc_path),
                message_id: Some("INACTIVE_DISPLAY_FOUND".into()),
            });
        }
        resp.result = lenient_display_validation;
        resp.message = Some(text);
        break;
    }
}

/// Format the "Valid display is ..." segment of an IG `invalid-display`
/// message.
///
/// When `display_language` is set, candidates are restricted to designations
/// that match that language; otherwise every (display, language) pair is
/// considered. With one candidate the wording is `"Valid display is 'Y' (lang)"`;
/// with multiple it becomes
/// `"Valid display is one of N choices: 'A' (en) or 'B' (de)"`. When a
/// candidate has no language tag the `(lang)` suffix is dropped.
fn format_valid_displays(
    displays_for_lang: &[(String, Option<String>)],
    display_language: Option<&str>,
) -> String {
    // When a language is requested, restrict to displays whose tag matches
    // (case-insensitive). If nothing matches, fall back to the full set so
    // the message still names the default — the IG `display/validation-wrong-de-none`
    // fixture (CS has no language, request has displayLanguage=de) expects
    // the response to point at the default display rather than an empty list.
    let candidates: Vec<&(String, Option<String>)> =
        if let Some(req) = display_language.filter(|s| !s.is_empty()) {
            let filtered: Vec<&(String, Option<String>)> = displays_for_lang
                .iter()
                .filter(|(_, l)| l.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(req)))
                .collect();
            if filtered.is_empty() {
                displays_for_lang.iter().collect()
            } else {
                filtered
            }
        } else {
            displays_for_lang.iter().collect()
        };

    let render_one = |entry: &(String, Option<String>)| -> String {
        match entry.1.as_deref() {
            Some(lang) if !lang.is_empty() => format!("'{}' ({})", entry.0, lang),
            _ => format!("'{}'", entry.0),
        }
    };

    match candidates.len() {
        0 => "Valid display is unknown".to_string(),
        1 => format!("Valid display is {}", render_one(candidates[0])),
        n => {
            let parts: Vec<String> = candidates.iter().map(|e| render_one(e)).collect();
            format!(
                "Valid display is one of {} choices: {}",
                n,
                parts.join(" or ")
            )
        }
    }
}

/// Build a validate-code response and resolve the system's version via a
/// backend lookup (so the response can echo `version` per the IG fixtures).
///
/// The version echoed in the response is taken from `resp.cs_version` — the
/// version the backend **actually resolved and used** during validation.  This
/// is set by the storage layer to the CS version it picked (latest stored
/// when no version was pinned, or the exact version it fell back to when the
/// requested version didn't exist).  A separate DB lookup is still done for
/// `x-unknown-system` detection and status-check issue generation.
#[allow(clippy::too_many_arguments)]
async fn build_validate_response_async<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    resp: ValidateCodeResponse,
    code: Option<&str>,
    system: Option<&str>,
    codeable_concept: Option<&Value>,
    request_path: RequestPath,
    value_set_url: Option<&str>,
    display_language: Option<&str>,
    expected_display: Option<&str>,
    supplements: &[SupplementInfo],
    lenient_display_validation: bool,
) -> Value {
    build_validate_response_versioned(
        backend,
        ctx,
        resp,
        code,
        system,
        codeable_concept,
        request_path,
        value_set_url,
        display_language,
        expected_display,
        supplements,
        lenient_display_validation,
        None,
    )
    .await
}

/// What a value set says by itself about `code` of a code system the server
/// does not have, when every include of `system` lists its codes.
#[derive(Debug, PartialEq, Eq)]
enum Enumerated {
    /// The code is not listed: it is not in the value set, whatever the code
    /// system says.
    NotListed,
    /// A listed code is the code in another case, and only the code system
    /// says whether it is case sensitive.
    OtherCase(String),
}

/// [`Enumerated`] for `code` of `system` in `value_set`. `None` when the
/// value set lists the code, or when an include of `system` takes codes by a
/// filter, by a value set, or all of them: then the code system decides.
fn enumerated_membership(value_set: &Value, system: &str, code: &str) -> Option<Enumerated> {
    let includes: Vec<&Value> = value_set["compose"]["include"]
        .as_array()?
        .iter()
        .filter(|include| include["system"].as_str() == Some(system))
        .collect();
    if includes.is_empty() {
        return None;
    }
    let mut listed: Vec<&str> = Vec::new();
    for include in includes {
        let has_items = |key: &str| include[key].as_array().is_some_and(|a| !a.is_empty());
        if has_items("filter") || has_items("valueSet") || !has_items("concept") {
            return None;
        }
        listed.extend(
            include["concept"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|concept| concept["code"].as_str()),
        );
    }
    if listed.contains(&code) {
        return None;
    }
    Some(
        match listed
            .into_iter()
            .find(|other| other.eq_ignore_ascii_case(code))
        {
            Some(other) => Enumerated::OtherCase(other.to_string()),
            None => Enumerated::NotListed,
        },
    )
}

/// [`build_validate_response_async`] for a code that came with or without a
/// version of its own.
///
/// `no_version_path` is the element that would have carried the version of
/// the code (`version`, `Coding.version`, `CodeableConcept.coding[1].version`)
/// when the client gave none, and `None` when it gave one. A code system that
/// declares `versionNeeded = true` asks for a version wherever it is
/// referenced, so a code of such a system with no version of its own gets the
/// `CODESYSTEM_VERSION_NEEDED` warning on that element. A version that only
/// this call names (`system-version`, `force-system-version`, the version of
/// the value set's include, the `version` parameter next to a Coding) does
/// not travel with the code, and does not count.
#[allow(clippy::too_many_arguments)]
async fn build_validate_response_versioned<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    mut resp: ValidateCodeResponse,
    code: Option<&str>,
    system: Option<&str>,
    codeable_concept: Option<&Value>,
    request_path: RequestPath,
    value_set_url: Option<&str>,
    display_language: Option<&str>,
    expected_display: Option<&str>,
    supplements: &[SupplementInfo],
    lenient_display_validation: bool,
    no_version_path: Option<&str>,
) -> Value {
    // For inactive concepts whose underlying status is more specific than
    // "inactive" (e.g. `retired`, `deprecated`, `withdrawn`), merge the two
    // facts into the single canonical warning IN PLACE: rewrite the generic
    // "...has a status of inactive..." issue the backend emitted to
    // "...has a status of {specific_status} and inactive..." (e.g. "retired and
    // inactive"). The reference server (tx.fhir.org) emits ONE combined
    // `INACTIVE_CONCEPT_FOUND` warning whose status token is the join of the
    // property status and the literal `inactive`, not two separate issues. We
    // also surface the specific status as the top-level `concept_status`
    // parameter. Idempotent: once merged, `already_has_specific` matches and
    // re-entry is a no-op.
    if resp.inactive == Some(true) {
        let inferred_system = resp.system.clone();
        let lookup_system: Option<&str> = system.or(inferred_system.as_deref());
        // The code as the code system stores it, when the request wrote it
        // in another case (#4130).
        let stored_code = resp.normalized_code.clone();
        if let (Some(sys), Some(cd)) = (lookup_system, stored_code.as_deref().or(code)) {
            if let Some(specific_status) = lookup_concept_status(backend, ctx, sys, cd).await {
                // Surface as top-level `status` parameter (e.g. "retired",
                // "deprecated", "withdrawn"). The IG `batch/batch-validate`
                // fixture expects this when the underlying CS concept has a
                // `status` property set to a non-active value.
                if resp.concept_status.is_none() {
                    resp.concept_status = Some(specific_status.clone());
                }
                let already_has_specific = resp.issues.iter().any(|i| {
                    i.message_id.as_deref() == Some("INACTIVE_CONCEPT_FOUND")
                        && i.text
                            .contains(&format!("has a status of {specific_status} and"))
                });
                if !already_has_specific {
                    // Rewrite the generic issue's text in place — preserving its
                    // severity / fhir_code / tx_code / expression / location /
                    // message_id — so a single merged warning names both the
                    // specific status and `inactive`. Push nothing.
                    if let Some(issue) = resp.issues.iter_mut().find(|i| {
                        i.message_id.as_deref() == Some("INACTIVE_CONCEPT_FOUND")
                            && i.text.contains("has a status of inactive")
                    }) {
                        issue.text = format!(
                            "The concept '{cd}' has a status of {specific_status} and inactive and its use should be reviewed"
                        );
                    }
                }
            }
        }
    }
    // Prefer the system the caller passed; otherwise fall back to whatever
    // the backend inferred from the VS expansion (e.g. inferSystem=true).
    let inferred_system = resp.system.clone();
    let effective_system: Option<&str> = system.or(inferred_system.as_deref());

    // Look up the stored CS version for `x-unknown-system` detection and
    // status-check issue generation.
    let stored_version = if let Some(s) = effective_system {
        backend
            .code_system_version_for_url(ctx, s)
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    // Use the version the backend actually resolved and used.  The backend
    // populates `resp.cs_version` with the CS version it picked; fall back
    // to the stored_version (latest) when the backend didn't set it (e.g.
    // older backends or paths that bypass finish_validate_code_response).
    // An answer that reports a version nobody has beside a miss
    // (`unknown_system`) names no version: none was used for that version.
    let version: Option<String> = resp.cs_version.take().or_else(|| {
        stored_version
            .clone()
            .filter(|_| resp.unknown_system.is_none())
    });

    // Search to determine if the system URL exists as a CodeSystem. This is a
    // more reliable existence check than `stored_version.is_some()` — a CS
    // that has no `version` field yields `stored_version = None` despite
    // existing. We need this distinction to avoid spurious `x-unknown-system`
    // / `UNKNOWN_CODESYSTEM` emissions for stored-but-versionless CSes.
    let cs_resource: Option<Value> = if let Some(sys) = effective_system {
        crate::traits::CodeSystemOperations::search(
            backend,
            ctx,
            crate::types::ResourceSearchQuery {
                url: Some(sys.to_string()),
                count: Some(1),
                ..Default::default()
            },
        )
        .await
        .ok()
        .and_then(|mut hits| hits.pop())
    } else {
        None
    };
    let cs_exists = cs_resource.is_some();

    // Detect when the system URL is actually a stored ValueSet (not a
    // CodeSystem). In that case the IG expects a `Terminology_TX_System_ValueSet2`
    // issue rather than `UNKNOWN_CODESYSTEM`, and no `x-unknown-system` param
    // (see `validation/simple-coding-bad-system2`).
    let system_is_value_set = if !cs_exists {
        if let Some(sys) = effective_system {
            crate::traits::ValueSetOperations::search(
                backend,
                ctx,
                crate::types::ResourceSearchQuery {
                    url: Some(sys.to_string()),
                    count: Some(1),
                    ..Default::default()
                },
            )
            .await
            .ok()
            .map(|hits| !hits.is_empty())
            .unwrap_or(false)
        } else {
            false
        }
    } else {
        false
    };

    // If the input system isn't stored as a CS (and isn't a known VS), the IG
    // expects an `x-unknown-system` parameter pointing at the unknown URL
    // (only when validate-code reported result=false).
    //
    // VS-context wrinkle: the IG fixture `errors/errors-unknown-system1` —
    // where the caller's `system` matches a VS-include's system AND the
    // system is unknown — expects ONLY the `UNKNOWN_CODESYSTEM` issue
    // (no `not-in-vs` companion) AND `x-caused-by-unknown-system` (not
    // `x-unknown-system`). The companion fixture `errors-unknown-system2`
    // — where the caller's `system` is unknown but DIFFERENT from any VS
    // include — keeps both issues and `x-unknown-system`. Differentiate by
    // checking whether the caller's `effective_system` literally appears in
    // the resolved VS's compose.include[].system list.
    let system_unknown = !resp.result && !cs_exists && !system_is_value_set;
    let mut suppress_not_in_vs_for_unknown = false;
    // Set when the standard `unknown_system` UNKNOWN_CODESYSTEM emission
    // should drop its `location` field — IG fixtures (e.g. `regex-bad/
    // validate-regex-bad`) where the caller's `system` is unknown AND not
    // referenced by any VS include expect only `expression` on that issue.
    let mut suppress_unknown_system_location = false;
    let unknown_system = if system_unknown {
        // The VS, to see if its compose.include[] mentions `sys`.
        let vs_hit = match (value_set_url, effective_system) {
            (Some(vs_url), Some(_)) => {
                let bare_url = vs_url.split('|').next().unwrap_or(vs_url).to_string();
                crate::traits::ValueSetOperations::search(
                    backend,
                    ctx,
                    crate::types::ResourceSearchQuery {
                        url: Some(bare_url),
                        count: Some(1),
                        ..Default::default()
                    },
                )
                .await
                .ok()
                .and_then(|mut h| h.pop())
            }
            _ => None,
        };
        // A value set that lists the codes it takes of the system answers by
        // itself (`validation/validation-enumerated-not-available-*`).
        let enumerated = match (vs_hit.as_ref(), effective_system, code) {
            (Some(vs), Some(sys), Some(code)) => enumerated_membership(vs, sys, code),
            _ => None,
        };
        let sys_matches_vs_include = !matches!(enumerated, Some(Enumerated::NotListed))
            && vs_hit
                .as_ref()
                .and_then(|v| v.get("compose"))
                .and_then(|c| c.get("include"))
                .and_then(|i| i.as_array())
                .zip(effective_system)
                .map(|(incs, sys)| {
                    incs.iter()
                        .any(|inc| inc.get("system").and_then(|s| s.as_str()) == Some(sys))
                })
                .unwrap_or(false);
        // `CodeSystem/$validate-code` has already reported the unknown system
        // (`finish_code_system_answer`).
        let reported = value_set_url.is_none()
            && resp.caused_by_unknown_system.as_deref() == effective_system
            && resp
                .issues
                .iter()
                .any(|i| i.message_id.as_deref() == Some("UNKNOWN_CODESYSTEM"));
        if sys_matches_vs_include || reported {
            // Only set caused_by when nothing else has claimed it — version
            // mismatch detection (`detect_cs_version_mismatch`) sets this on
            // CSes that exist at *some* version but not the requested one,
            // and we don't want to clobber that diagnostic with the simpler
            // unknown-system canonical.
            if resp.caused_by_unknown_system.is_none() {
                if let Some(sys) = effective_system {
                    resp.caused_by_unknown_system = Some(sys.to_string());
                }
            }
            suppress_not_in_vs_for_unknown = true;
            // Nor can the code be said to be unknown in a code system that
            // is not known itself.
            if value_set_url.is_some()
                && resp.caused_by_unknown_system.as_deref() == effective_system
            {
                resp.issues
                    .retain(|i| i.message_id.as_deref() != Some("Unknown_Code_in_Version"));
            }
            // Synthesise the UNKNOWN_CODESYSTEM issue inline (since we're
            // returning `None` for `unknown_system`, `build_validate_response`
            // won't add it in its standard path). The IG fixture expects a
            // single UNKNOWN_CODESYSTEM issue with location/expression `system`
            // (or `Coding.system` for non-bare paths).
            if let Some(sys) = effective_system {
                let already = resp
                    .issues
                    .iter()
                    .any(|i| i.message_id.as_deref() == Some("UNKNOWN_CODESYSTEM"));
                if !already {
                    let expression = match request_path {
                        RequestPath::BareCode => "system".to_string(),
                        _ => "Coding.system".to_string(),
                    };
                    let (text, message_id) = match (&enumerated, code) {
                        // The value set lists the code in another case: only
                        // the code system can say whether the two are one.
                        (Some(Enumerated::OtherCase(listed)), Some(code)) => {
                            let vs_label = vs_hit
                                .as_ref()
                                .map(super::stored_expansion::value_set_label)
                                .unwrap_or_default();
                            (
                                format!(
                                    "A definition for CodeSystem '{sys}' could not be found, so it \
                                     is not known whether the code '{code}' is the code \
                                     '{listed}' that the value set '{vs_label}' lists"
                                ),
                                "UNKNOWN_CODESYSTEM_CASE",
                            )
                        }
                        _ => (
                            format!(
                                "A definition for CodeSystem '{sys}' could not be found, so the code cannot be validated"
                            ),
                            "UNKNOWN_CODESYSTEM",
                        ),
                    };
                    resp.issues.push(ValidationIssue {
                        severity: "error".into(),
                        fhir_code: "not-found".into(),
                        tx_code: "not-found".into(),
                        text,
                        expression: Some(expression.clone()),
                        location: Some(expression),
                        message_id: Some(message_id.into()),
                    });
                }
            }
            None
        } else {
            // System is unknown AND does not match any VS include — set the
            // flag to drop `location` from the synthesized UNKNOWN_CODESYSTEM
            // issue when a VS context is in play. The errors-unknown-system2
            // fixture marks `location` `$optional-properties$` so omitting it
            // is conformant there too. The CodeSystem-only path
            // (value_set_url is None) keeps location for backward compat.
            if value_set_url.is_some() {
                suppress_unknown_system_location = true;
            }
            effective_system
        }
    } else {
        None
    };
    if suppress_not_in_vs_for_unknown {
        resp.issues.retain(|i| {
            i.message_id.as_deref() != Some("None_of_the_provided_codes_are_in_the_value_set_one")
                && i.tx_code != "not-in-vs"
        });
    }

    // When the input system URL is a stored ValueSet rather than a
    // CodeSystem, synthesize the IG-expected `Terminology_TX_System_ValueSet2`
    // issue instead of the unknown-system issue.
    if system_is_value_set {
        if let Some(sys) = effective_system {
            let already_has = resp
                .issues
                .iter()
                .any(|i| i.message_id.as_deref() == Some("Terminology_TX_System_ValueSet2"));
            if !already_has {
                let expression = match request_path {
                    RequestPath::BareCode => "system".to_string(),
                    _ => "Coding.system".to_string(),
                };
                resp.issues.push(ValidationIssue {
                    severity: "error".into(),
                    fhir_code: "invalid".into(),
                    tx_code: "invalid-data".into(),
                    text: format!("The Coding references a value set, not a code system ('{sys}')"),
                    expression: Some(expression),
                    location: None,
                    message_id: Some("Terminology_TX_System_ValueSet2".into()),
                });
            }
        }
    }

    // The code system asks for a version wherever it is referenced, and the
    // code came with none. The code system resource is the one read above, so
    // this costs no statement.
    if let (Some(path), Some(sys), Some(cs)) = (no_version_path, effective_system, &cs_resource) {
        if cs.get("versionNeeded").and_then(Value::as_bool) == Some(true) {
            resp.issues.push(ValidationIssue {
                severity: "warning".into(),
                fhir_code: "business-rule".into(),
                tx_code: "invalid-data".into(),
                text: format!(
                    "The code system '{sys}' requires a version wherever it is referenced \
                     (versionNeeded = true), but the code was given without a version"
                ),
                expression: Some(path.to_string()),
                location: Some(path.to_string()),
                message_id: Some("CODESYSTEM_VERSION_NEEDED".into()),
            });
        }
    }

    // "Reference to <status> CodeSystem url|version" issues for a code system
    // whose status asks for review. `deprecated`, `withdrawn` and `retired`
    // are reported whoever refers to the code system. `draft` and
    // `experimental` are reported only when the value set that refers to it
    // is not draft or experimental itself, so they wait until that value set
    // has been read below; a code validated against the code system alone
    // has no such source, and gets them here.
    let cs_status_at = resp.issues.len();
    let cs_statuses: Vec<String> = match (effective_system, cs_resource.as_ref()) {
        (Some(_), Some(cs)) => collect_status_check_codes(cs),
        _ => Vec::new(),
    };
    let cs_uri: Option<String> = effective_system.map(|sys| match version.as_deref() {
        Some(v) => format!("{sys}|{v}"),
        None => sys.to_string(),
    });
    if value_set_url.is_none() {
        if let Some(cs_uri) = cs_uri.as_deref() {
            for status in &cs_statuses {
                resp.issues
                    .push(status_check_issue(status, "CodeSystem", cs_uri, None));
            }
        }
    }

    // Apply IG-style language-aware display validation: rewrite (or insert) the
    // `invalid-display` issue using the canonical "Wrong Display Name 'X' for
    // url#code. ..." text the IG fixtures (display/, language2/, validation/)
    // expect, and surface a language-appropriate response `display`.
    //
    // This runs only when we have a stored CodeSystem (so we can read
    // `CodeSystem.language` and `concept.designation[].language`) and an
    // `expected_display` was supplied (otherwise there is nothing to validate).
    // Designations and concept extensions are read under the code as the
    // code system stores it, which is not the request's spelling when the
    // code system is not case sensitive (#4130).
    let stored_code = resp.normalized_code.clone();
    let stored_code = stored_code.as_deref().or(code);
    if let (Some(sys), Some(cs), Some(cd)) = (effective_system, cs_resource.as_ref(), stored_code) {
        apply_language_display_validation(
            backend,
            ctx,
            sys,
            cd,
            cs,
            display_language,
            expected_display,
            supplements,
            lenient_display_validation,
            version.as_deref(),
            &mut resp,
        )
        .await;
    }

    // Concept-level standards-status extension scan: detect
    // `structuredefinition-standards-status: deprecated/withdrawn` on the
    // concept itself or on any of its designations, and emit the IG
    // `extensions/validate-code-inactive` warnings.
    if let (Some(sys), Some(cd)) = (effective_system, stored_code) {
        apply_concept_extension_status(
            backend,
            ctx,
            sys,
            cd,
            request_path,
            expected_display,
            lenient_display_validation,
            cs_resource.as_ref().and_then(|cs| cs.get("property")),
            &mut resp,
        )
        .await;
    }

    // Mirror the same status-check emission for the validated ValueSet on
    // the VS-validate-code path. The IG `deprecated/validate-withdrawn`
    // fixture expects BOTH a deprecated-CS issue AND a withdrawn-VS issue.
    //
    // The IG `deprecated/not-withdrawn-validate` fixture additionally
    // requires walking `compose.include[].valueSet[]` chains: validating a
    // code via a VS whose compose imports a withdrawn VS yields TWO
    // status-check issues (one for the validated CS + one for each chained
    // VS that carries a non-active standards-status).
    if let Some(vs_url) = value_set_url {
        let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut to_visit: Vec<String> = vec![vs_url.to_string()];
        // The value set the code is validated against: the first one read.
        let mut source: Option<StatusSource> = None;
        let mut source_read = false;
        // The source, kept when the code is not in it: its definition is
        // then checked for codes its code system does not have.
        let mut invalid_source: Option<(String, serde_json::Value)> = None;
        while let Some(current_url) = to_visit.pop() {
            // Strip any `|version` suffix for the visited-set so a
            // versionless and a pinned reference to the same VS aren't
            // walked twice.
            let bare = current_url
                .split('|')
                .next()
                .unwrap_or(&current_url)
                .to_string();
            if !visited.insert(bare.clone()) {
                continue;
            }
            let (lookup_url, lookup_ver): (String, Option<String>) =
                match current_url.split_once('|') {
                    Some((u, v)) => (u.to_string(), Some(v.to_string())),
                    None => (current_url.clone(), None),
                };
            let mut hits = match crate::traits::ValueSetOperations::search(
                backend,
                ctx,
                crate::types::ResourceSearchQuery {
                    url: Some(lookup_url.clone()),
                    version: lookup_ver.clone(),
                    count: Some(1),
                    ..Default::default()
                },
            )
            .await
            {
                Ok(h) => h,
                Err(_) => continue,
            };
            let is_source = !source_read;
            source_read = true;
            let Some(vs) = hits.pop() else { continue };
            let vs_version = vs.get("version").and_then(|v| v.as_str());
            let vs_uri = match vs_version {
                Some(v) => format!("{lookup_url}|{v}"),
                None => lookup_url.clone(),
            };
            if is_source {
                source = Some(StatusSource::of(&vs, vs_uri.clone()));
                if !resp.result {
                    invalid_source = Some((lookup_url.clone(), vs.clone()));
                }
                // The code system's statuses, now that the source is known.
                if let Some(cs_uri) = cs_uri.as_deref() {
                    let mut at = cs_status_at;
                    for status in &cs_statuses {
                        if source.as_ref().is_some_and(|s| s.shares(status)) {
                            continue;
                        }
                        resp.issues.insert(
                            at,
                            status_check_issue(status, "CodeSystem", cs_uri, source.as_ref()),
                        );
                        at += 1;
                    }
                }
            }
            for status in collect_status_check_codes(&vs) {
                // A value set is not draft or experimental relative to
                // itself, nor to a source that is so too.
                if source.as_ref().is_some_and(|s| s.shares(&status)) {
                    continue;
                }
                let issue = status_check_issue(
                    &status,
                    "ValueSet",
                    &vs_uri,
                    source.as_ref().filter(|_| !is_source),
                );
                let text = issue.text.clone();
                // De-dupe across the chain: skip if we already emitted the
                // exact same status-check text via a different reachable URL.
                let already = resp
                    .issues
                    .iter()
                    .any(|i| i.text == text && i.tx_code == "status-check");
                if already {
                    continue;
                }
                resp.issues.push(issue);
            }
            // Enqueue any nested compose.include[].valueSet[] refs.
            if let Some(includes) = vs
                .get("compose")
                .and_then(|c| c.get("include"))
                .and_then(|v| v.as_array())
            {
                for inc in includes {
                    if let Some(refs) = inc.get("valueSet").and_then(|v| v.as_array()) {
                        for r in refs {
                            if let Some(s) = r.as_str() {
                                to_visit.push(s.to_string());
                            }
                        }
                    }
                }
            }
        }
        if let (Some((source_url, source_vs)), Some(sys)) = (invalid_source, effective_system) {
            report_invalid_value_set(
                backend,
                ctx,
                &source_url,
                &source_vs,
                sys,
                version.as_deref(),
                &mut resp,
            )
            .await;
        }
        // The value set is not a stored one (an inline `valueSet`, a
        // `tx-resource`), so there is no source to compare with.
        if source.is_none() {
            if let Some(cs_uri) = cs_uri.as_deref() {
                for (at, status) in (cs_status_at..).zip(&cs_statuses) {
                    resp.issues
                        .insert(at, status_check_issue(status, "CodeSystem", cs_uri, None));
                }
            }
        }
    }

    // CONCEPT_DEPRECATED_IN_VALUESET: when a code is validated against a VS
    // whose `compose.include[].concept[]` entry for that code carries a
    // `valueset-deprecated` extension OR a `structuredefinition-standards-status`
    // extension valued `deprecated/withdrawn`, emit a warning. Drives the IG
    // `deprecated/deprecating-validate*` fixtures.
    if let (Some(vs_url), Some(cd), Some(sys)) = (value_set_url, code, effective_system) {
        if resp.result {
            if let Ok(mut hits) = crate::traits::ValueSetOperations::search(
                backend,
                ctx,
                crate::types::ResourceSearchQuery {
                    url: Some(vs_url.to_string()),
                    count: Some(1),
                    ..Default::default()
                },
            )
            .await
            {
                if let Some(vs) = hits.pop() {
                    let vs_version = vs.get("version").and_then(|v| v.as_str());
                    let vs_uri = match vs_version {
                        Some(v) => format!("{vs_url}|{v}"),
                        None => vs_url.to_string(),
                    };
                    if let Some(includes) = vs
                        .get("compose")
                        .and_then(|c| c.get("include"))
                        .and_then(|v| v.as_array())
                    {
                        'find_marker: for inc in includes {
                            let inc_sys = inc.get("system").and_then(|s| s.as_str());
                            if inc_sys != Some(sys) {
                                continue;
                            }
                            let Some(concepts) = inc.get("concept").and_then(|c| c.as_array())
                            else {
                                continue;
                            };
                            for c in concepts {
                                if c.get("code").and_then(|v| v.as_str()) != Some(cd) {
                                    continue;
                                }
                                if !concept_marked_deprecated(c) {
                                    continue;
                                }
                                let already = resp.issues.iter().any(|i| {
                                    i.message_id.as_deref()
                                        == Some("CONCEPT_DEPRECATED_IN_VALUESET")
                                });
                                if already {
                                    break 'find_marker;
                                }
                                let text = format!(
                                    "The presence of the concept '{cd}' in the system '{sys}' in the value set {vs_uri} is marked with a status of deprecated and its use should be reviewed"
                                );
                                let (loc_path, expr_path) = match request_path {
                                    RequestPath::BareCode => {
                                        ("code".to_string(), "code".to_string())
                                    }
                                    RequestPath::CodeableConcept => (
                                        "CodeableConcept.coding[0].code".to_string(),
                                        "CodeableConcept.coding[0].code".to_string(),
                                    ),
                                    _ => ("Coding.code".to_string(), "Coding.code".to_string()),
                                };
                                resp.issues.push(ValidationIssue {
                                    severity: "warning".into(),
                                    fhir_code: "business-rule".into(),
                                    tx_code: "code-comment".into(),
                                    text,
                                    expression: Some(expr_path),
                                    location: Some(loc_path),
                                    message_id: Some("CONCEPT_DEPRECATED_IN_VALUESET".into()),
                                });
                                break 'find_marker;
                            }
                        }
                    }
                }
            }
        }
    }

    build_validate_response_inner(
        resp,
        code,
        effective_system,
        version.as_deref(),
        codeable_concept,
        unknown_system,
        request_path,
        suppress_unknown_system_location,
    )
}

/// Detect whether a `compose.include[].concept[]` JSON object is marked as
/// deprecated via either the `valueset-deprecated` extension (valueCode "true")
/// or a `structuredefinition-standards-status` extension valued
/// `deprecated`/`withdrawn`. Drives the IG `deprecated/deprecating-validate*`
/// fixtures' `CONCEPT_DEPRECATED_IN_VALUESET` warning emission.
fn concept_marked_deprecated(concept: &Value) -> bool {
    let Some(exts) = concept.get("extension").and_then(|e| e.as_array()) else {
        return false;
    };
    for ext in exts {
        let Some(url) = ext.get("url").and_then(|u| u.as_str()) else {
            continue;
        };
        match url {
            "http://hl7.org/fhir/StructureDefinition/valueset-deprecated" => {
                let v = ext
                    .get("valueCode")
                    .and_then(|v| v.as_str())
                    .or_else(|| ext.get("valueBoolean").and_then(|v| v.as_str()));
                let truthy = v.map(|s| s.eq_ignore_ascii_case("true")).unwrap_or(false)
                    || ext.get("valueBoolean").and_then(|v| v.as_bool()) == Some(true);
                if truthy {
                    return true;
                }
            }
            "http://hl7.org/fhir/StructureDefinition/structuredefinition-standards-status" => {
                if let Some(code) = ext.get("valueCode").and_then(|v| v.as_str()) {
                    if matches!(code, "deprecated" | "withdrawn") {
                        return true;
                    }
                }
            }
            _ => {}
        }
    }
    false
}

/// Collect the standards-status codes (deprecated, withdrawn, draft, etc.)
/// declared on a CodeSystem or ValueSet resource_json. Used by the
/// validate-code response builder to emit IG `MSG_DEPRECATED`-style
/// info-level issues. Returns at most one of each status, in the order:
/// extension first, then `experimental`, then `status`.
fn collect_status_check_codes(resource: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |code: &str| {
        if !code.is_empty() && !out.iter().any(|c| c == code) {
            out.push(code.to_string());
        }
    };
    if let Some(exts) = resource.get("extension").and_then(|e| e.as_array()) {
        for ext in exts {
            if ext.get("url").and_then(|u| u.as_str())
                == Some(
                    "http://hl7.org/fhir/StructureDefinition/structuredefinition-standards-status",
                )
            {
                // Only a status that asks for review is reported: `normative`,
                // `trial-use`, `informative` and `draft` content is in normal
                // use.
                if let Some(code @ ("deprecated" | "withdrawn")) =
                    ext.get("valueCode").and_then(|v| v.as_str())
                {
                    push_unique(code);
                }
            }
        }
    }
    if resource.get("experimental").and_then(|v| v.as_bool()) == Some(true) {
        push_unique("experimental");
    }
    let status = resource
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if matches!(status, "draft" | "retired") {
        push_unique(status);
    }
    out
}

fn status_message_id(status: &str) -> &'static str {
    match status {
        "deprecated" => "MSG_DEPRECATED",
        "withdrawn" => "MSG_WITHDRAWN",
        "experimental" => "MSG_EXPERIMENTAL",
        "draft" => "MSG_DRAFT",
        "retired" => "MSG_RETIRED",
        _ => "MSG_DEPRECATED",
    }
}

/// The value set a code is validated against, as the resource that refers to
/// the code systems and value sets it uses: `draft` and `experimental`
/// content is worth a note only when the resource that refers to it is not
/// draft or experimental itself.
struct StatusSource {
    /// `url|version` of the value set.
    uri: String,
    /// `ValueSet.status`.
    status: String,
    experimental: bool,
}

impl StatusSource {
    fn of(value_set: &Value, uri: String) -> Self {
        Self {
            uri,
            status: value_set
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
            experimental: value_set.get("experimental").and_then(Value::as_bool) == Some(true),
        }
    }

    /// Whether the source has the `draft` or `experimental` status `status`
    /// itself, so that content with that status is not reported.
    fn shares(&self, status: &str) -> bool {
        match status {
            "draft" => self.status == "draft",
            "experimental" => self.experimental,
            _ => false,
        }
    }
}

/// The `status-check` note for a `kind` (`CodeSystem`, `ValueSet`) named
/// `uri` with the status `status`, referred to by `source` when there is one.
fn status_check_issue(
    status: &str,
    kind: &str,
    uri: &str,
    source: Option<&StatusSource>,
) -> ValidationIssue {
    let (text, message_id) = match (status, source) {
        ("draft", Some(source)) => (
            format!(
                "Reference to draft {kind} {uri} from {} ValueSet {}",
                source.status, source.uri
            ),
            "MSG_DRAFT_SRC_STATUS",
        ),
        _ => (
            format!("Reference to {status} {kind} {uri}"),
            status_message_id(status),
        ),
    };
    ValidationIssue {
        severity: "information".into(),
        fhir_code: "business-rule".into(),
        tx_code: "status-check".into(),
        text,
        expression: None,
        location: None,
        message_id: Some(message_id.into()),
    }
}

/// The first language of a `displayLanguage` value, which may be a
/// comma-separated list.
fn first_requested_language(display_language: Option<&str>) -> Option<String> {
    display_language?
        .split(',')
        .map(str::trim)
        .find(|part| !part.is_empty())
        .map(str::to_string)
}

/// Resolve every `useSupplement` request param against the backend.
///
/// For each supplement URL provided by the caller:
/// - Verify a stored CodeSystem exists with that URL **and** `content =
///   supplement` (via `supplement_target`).
/// - When `expected_target` is `Some`, also enforce that the supplement's
///   `supplements` URL matches it (so a supplement targeting CS-A cannot
///   silently apply to CS-B).
///
/// Returns the resolved [`SupplementInfo`] list on success — operations
/// layer code merges supplement-derived data into the response. Returns
/// `HtsError::NotFound` when any supplement is unknown / mistargeted, so
/// the IG fixtures' `bad-supplement` cases produce a 4xx OperationOutcome.
async fn resolve_supplements<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    params: &[Value],
    expected_target: Option<&str>,
) -> Result<Vec<SupplementInfo>, HtsError> {
    let mut out = Vec::new();
    for s in params
        .iter()
        .filter(|p| p.get("name").and_then(|v| v.as_str()) == Some("useSupplement"))
        .filter_map(|p| {
            p.get("valueCanonical")
                .or_else(|| p.get("valueUri"))
                .and_then(|v| v.as_str())
        })
    {
        let bare = s.split('|').next().unwrap_or(s);
        let info = backend.supplement_target(ctx, bare).await?;
        let info = match info {
            Some(i) => i,
            None => {
                return Err(HtsError::NotFound(format!(
                    "Required supplement not found: {bare}"
                )));
            }
        };
        if let Some(target) = expected_target {
            if !info.targets(target) {
                return Err(HtsError::NotFound(format!(
                    "Required supplement not found: {bare}"
                )));
            }
        }
        info.usable()?;
        out.push(info);
    }
    Ok(out)
}

/// True when `expected` matches the concept's stored display OR any
/// supplement designation value (case-insensitive ASCII compare, the same
/// rule used inside the backend's display check). Used to "rescue" a
/// validate-code response whose only failure was a display mismatch that
/// is in fact resolved by an applied supplement.
async fn display_matches_supplement<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    supplements: &[SupplementInfo],
    system_url: &str,
    code: &str,
    expected: &str,
) -> bool {
    if supplements.is_empty() {
        return false;
    }
    let supp_urls: Vec<String> = supplements
        .iter()
        .map(|s| s.supplement_url().to_string())
        .collect();
    let codes = vec![code.to_string()];
    let designs = match backend
        .supplement_designations(ctx, &supp_urls, &codes)
        .await
    {
        Ok(d) => d,
        Err(_) => return false,
    };
    let _ = system_url; // the caller passes the supplements in use for this system
    if let Some(list) = designs.get(code) {
        for d in list {
            if d.value.eq_ignore_ascii_case(expected) {
                return true;
            }
        }
    }
    false
}

/// Append a `used-supplement` parameter to a built validate-code response,
/// once per applied supplement. The value is the supplement's canonical
/// (`url|version` when available). Mutates `value` in place.
///
/// Note: the IG `parameters/parameters-validate-supplement-*` fixtures do
/// NOT echo `used-supplement` on validate-code responses (only on $expand
/// and $lookup). Currently a no-op so we don't pollute validate-code output
/// with the parameter — kept callable so the call sites compile unchanged.
fn append_used_supplements(_value: &mut Value, _supplements: &[SupplementInfo]) {
    // intentionally empty — see doc comment
}

/// If `resp` reports `result=false` solely because of a display mismatch,
/// and the supplied display in fact matches one of the supplement-derived
/// alt-display designations, mutate `resp` in place to clear the message
/// and set `result=true`. No-op when no supplements are applied or when
/// the response wasn't a display-mismatch failure.
async fn rescue_via_supplements<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    supplements: &[SupplementInfo],
    system_url: &str,
    code: &str,
    expected_display: Option<&str>,
    resp: &mut ValidateCodeResponse,
) {
    if resp.result {
        return;
    }
    let Some(expected) = expected_display else {
        return;
    };
    // The referenced supplements that apply to this code system, and the
    // global ones, which apply without being referenced.
    let supplements = &super::supplements::supplements_in_use(
        backend,
        ctx,
        supplements,
        system_url,
        resp.cs_version.as_deref(),
    )
    .await;
    if supplements.is_empty() {
        return;
    }
    // Heuristic: only "rescue" display-mismatch failures, not
    // code-not-in-VS or unknown-code rejections. The backend's display
    // mismatch message starts with one of:
    //   - "Display mismatch:" (CodeSystem path, see code_system.rs)
    //   - "Provided display ... does not match" (legacy ValueSet path)
    //   - "Wrong Display Name ..." (IG-canonical ValueSet path, see
    //     finish_validate_code_response in value_set.rs)
    let msg = resp.message.as_deref().unwrap_or("");
    let looks_like_display_mismatch = msg.starts_with("Display mismatch:")
        || msg.contains("does not match stored display")
        || msg.starts_with("Wrong Display Name ")
        || msg.contains("Wrong whitespace in Display Name ");
    if !looks_like_display_mismatch {
        return;
    }
    if display_matches_supplement(backend, ctx, supplements, system_url, code, expected).await {
        resp.result = true;
        resp.message = None;
        // Drop the backend's `invalid-display` error too: it no longer
        // applies now that the supplement has supplied a matching
        // designation, and build_validate_response would still see an
        // error-severity issue and force result=false. What else the
        // backend said about the code (that it was written in another case,
        // #4130) stays.
        resp.issues.retain(|i| i.tx_code != "invalid-display");
    }
}

/// Apply the `activeOnly=true` request-parameter semantics to the response of
/// a VS-bound validation. The IG `validation/simple-coding-bad-code-inactive`
/// fixture validates an inactive code against a VS that includes it, but with
/// `activeOnly=true` — the IG expects the code to be treated as
/// "not in VS" because the activeOnly filter would have excluded it from the
/// expansion. Specifically:
///   - `result` flips to `false`,
///   - a `code-rule` business-rule error ("…is valid but is not active") is
///     added,
///   - a `not-in-vs` `code-invalid` error is added.
///
/// The pre-existing `code-comment` warning ("…has a status of inactive…") is
/// kept. No-op when `active_only` isn't true, the response isn't currently a
/// pass, or the concept isn't inactive. Mutates `resp` in place.
fn apply_active_only_inactive(
    active_only: bool,
    resp: &mut ValidateCodeResponse,
    code: &str,
    system_url: &str,
    vs_url: &str,
    vs_version: Option<&str>,
) {
    if !active_only || !resp.result || resp.inactive != Some(true) {
        return;
    }
    let url_with_version = match vs_version {
        Some(v) => format!("{vs_url}|{v}"),
        None => vs_url.to_string(),
    };
    // Build the two new issues. The IG fixture orders them as:
    //   [code-rule (error), not-in-vs (error), <pre-existing code-comment warning>]
    // — i.e. errors first, warnings retained at the end. Insert at index 0
    // so the existing inactive-warning slides to the back.
    let code_rule_text = format!("The concept '{code}' is valid but is not active");
    let not_in_vs_text = format!(
        "The provided code '{system_url}#{code}' was not found in the value set '{url_with_version}'"
    );
    let mut prefix: Vec<ValidationIssue> = Vec::new();
    if !resp.issues.iter().any(|i| i.text == code_rule_text) {
        prefix.push(ValidationIssue {
            severity: "error".into(),
            fhir_code: "business-rule".into(),
            tx_code: "code-rule".into(),
            text: code_rule_text,
            expression: Some("Coding.code".into()),
            location: Some("Coding.code".into()),
            message_id: Some("STATUS_CODE_WARNING_CODE".into()),
        });
    }
    if !resp.issues.iter().any(|i| i.text == not_in_vs_text) {
        prefix.push(ValidationIssue {
            severity: "error".into(),
            fhir_code: "code-invalid".into(),
            tx_code: "not-in-vs".into(),
            text: not_in_vs_text,
            expression: Some("Coding.code".into()),
            location: Some("Coding.code".into()),
            message_id: Some("None_of_the_provided_codes_are_in_the_value_set_one".into()),
        });
    }
    if !prefix.is_empty() {
        prefix.append(&mut resp.issues);
        resp.issues = prefix;
    }
    resp.result = false;
    // Recompute message from sorted error texts (matches the convention used
    // elsewhere in this file).
    let mut texts: Vec<&str> = resp
        .issues
        .iter()
        .filter(|i| i.severity != "information")
        .map(|i| i.text.as_str())
        .collect();
    texts.sort_unstable();
    if !texts.is_empty() {
        resp.message = Some(texts.join("; "));
    }
}

/// Says that a code is not in a value set whose definition is not valid.
///
/// Called when `resp` is a failure. A definition that lists a code of
/// `system`, or filters on the hierarchy of one, that the code system does
/// not have (see [`super::invalid_content`]) gets a
/// `VALUESET_INVALID_FOR_VALIDATION` error next to the reason the code is not
/// in it, and `message` is rebuilt to carry it.
async fn report_invalid_value_set<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    value_set_url: &str,
    value_set: &serde_json::Value,
    system: &str,
    version: Option<&str>,
    resp: &mut ValidateCodeResponse,
) {
    let versions: HashMap<String, String> = version
        .map(|version| (system.to_string(), version.to_string()))
        .into_iter()
        .collect();
    let unknown = super::invalid_content::unknown_codes(
        backend,
        ctx,
        value_set,
        &versions,
        Some(system),
        |_, _| false,
    )
    .await;
    if unknown.is_empty() {
        return;
    }
    let reasons: Vec<String> = unknown.iter().map(|code| code.describe()).collect();
    resp.issues.push(ValidationIssue {
        severity: "error".into(),
        fhir_code: "invalid".into(),
        tx_code: "vs-invalid".into(),
        text: format!(
            "The ValueSet '{value_set_url}' is not valid, so a code cannot be validated \
             against it: {}",
            reasons.join("; ")
        ),
        expression: None,
        location: None,
        message_id: Some("VALUESET_INVALID_FOR_VALIDATION".into()),
    });
    let mut texts: Vec<&str> = resp
        .issues
        .iter()
        .filter(|issue| issue.severity == "error")
        .map(|issue| issue.text.as_str())
        .collect();
    texts.sort_unstable();
    texts.dedup();
    resp.message = Some(texts.join("; "));
}

/// Build a CODESYSTEM_CS_NO_SUPPLEMENT failure response: when the caller's
/// `system` URL points at a stored CodeSystem whose `content = supplement`,
/// CodeSystem/$validate-code must reject the call (a supplement is not a
/// valid Coding.system per FHIR R5 §4.7.10). Returns `Some(value)` when the
/// system is a supplement and the response should be returned immediately.
async fn supplement_url_in_coding_error<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    system_url: &str,
    code: Option<&str>,
    request_path: RequestPath,
) -> Option<Value> {
    let info = match backend.supplement_target(ctx, system_url).await {
        Ok(Some(i)) => i,
        _ => return None,
    };
    let canonical = &info.supplement_canonical;
    let text = format!(
        "CodeSystem {canonical} is a supplement, so can't be used as a value in Coding.system"
    );
    let expression = match request_path {
        RequestPath::BareCode => "system".to_string(),
        _ => "Coding.system".to_string(),
    };
    let issue = ValidationIssue {
        severity: "error".into(),
        fhir_code: "invalid".into(),
        tx_code: "invalid-data".into(),
        text: text.clone(),
        expression: Some(expression),
        location: None,
        message_id: Some("CODESYSTEM_CS_NO_SUPPLEMENT".into()),
    };
    Some(build_validate_response(
        ValidateCodeResponse {
            result: false,
            message: Some(text),
            display: None,
            system: None,
            cs_version: None,
            inactive: None,
            issues: vec![issue],
            caused_by_unknown_system: None,
            concept_status: None,
            normalized_code: None,
            unknown_system: None,
        },
        code,
        Some(system_url),
        None,
        None,
        None,
        request_path,
    ))
}

/// True when `url` is a synthesized `?fhir_vs` implicit ValueSet URL (e.g.
/// `http://snomed.info/sct?fhir_vs` or `http://snomed.info/sct?fhir_vs=isa/X`).
///
/// These URLs are computed dynamically from the underlying CodeSystem and
/// never appear as rows in the `value_sets` table, so the per-request
/// helpers that look them up via `ValueSetOperations::search`
/// (`vs_for_lang`, `enforce_vs_supplement_extensions`, `detect_bad_vs_import`,
/// `effective_vs_version_for_msg`) ALWAYS return empty for them. Skipping
/// those helpers entirely on the cold path takes ~5 unnecessary
/// `spawn_blocking` + pool-acquire + SQL prepare round-trips off the
/// VC03 / VC01-02 hot path. iter6 fix — VC01/02 already benefit from the
/// iter5 handler cache; VC03's broader (url, code) key space wasn't
/// warming fast enough within the 30 s bench window because the cold
/// path's overhead dominated.
fn is_implicit_fhir_vs_url(url: &str) -> bool {
    match url.split_once('?') {
        Some((_, query)) => query == "fhir_vs" || query.starts_with("fhir_vs="),
        None => false,
    }
}

/// Parameters `$validate-code` defines or reads (both the CodeSystem and the
/// ValueSet form) whose values may enter a handler cache key. A request
/// carrying any other name is answered without the handler cache, so a
/// parameter the operation ignores cannot mint a cache entry per value.
const VALIDATE_CODE_CACHE_PARAMS: &[&str] = &[
    "url",
    "system",
    "code",
    "display",
    "version",
    "systemVersion",
    "valueSetVersion",
    "date",
    "displayLanguage",
    "coding",
    "valueCoding",
    "codeableConcept",
    "valueCodeableConcept",
    "abstract",
    "activeOnly",
    "inferSystem",
    "lenient-display-validation",
    "valueset-membership-only",
];

/// Build a canonical cache key for the `$validate-code` handler-response cache.
///
/// Returns `None` when caching MUST be skipped because the response is
/// effectively unique-per-request:
///
/// * any parameter is not one of [`VALIDATE_CODE_CACHE_PARAMS`];
/// * any parameter carries an inline `resource` body (`valueSet`, `tx-resource`,
///   `system`, …) — those vary on every distinct compose / supplement payload
///   and would pollute the cache;
/// * the request includes `default-valueset-version`, `force-system-version`,
///   `system-version`, `check-system-version`, or `useSupplement` — these
///   force slow paths whose outcome depends on global terminology state in
///   ways that the simple per-params key cannot fully capture safely.
///
/// Otherwise every `(name, valueXxx)` pair is serialised as a compact JSON
/// fragment and the fragments are sorted by name (stable for repeated
/// parameter names: their relative order is preserved as a secondary key
/// because we rely on `sort_by_key` for the primary axis).  The resulting
/// string is the cache key.
fn build_validate_code_cache_key(params: &[Value]) -> Option<String> {
    // Reject params that depend on inline FHIR resources or on session-scoped
    // version pins / supplements — caching those would be either wasteful or
    // outright unsafe (the response can vary even for the same params if the
    // backend's supplement state shifts mid-run).
    const SKIP_NAMES: &[&str] = &[
        "useSupplement",
        "default-valueset-version",
        "force-system-version",
        "system-version",
        "check-system-version",
    ];
    let mut frags: Vec<(String, String)> = Vec::with_capacity(params.len());
    for p in params {
        // FHIR Parameters entry MUST have a `name` — defensively skip any that
        // don't (caching of malformed input is irrelevant; the slow path will
        // produce the same error response either way).
        let name = match p.get("name").and_then(|v| v.as_str()) {
            Some(n) => n,
            None => return None,
        };
        // Inline resources: bail.  Even a single `resource` field on any param
        // means we can't cheaply build a stable, compact key.
        if p.get("resource").is_some() {
            return None;
        }
        if SKIP_NAMES.contains(&name) {
            return None;
        }
        // `_format` arrives here from a GET query string; the response format
        // is applied after the cached value is produced.
        if name == "_format" {
            continue;
        }
        if !VALIDATE_CODE_CACHE_PARAMS.contains(&name) {
            return None;
        }
        // Compact JSON of the whole entry — captures every `valueXxx`,
        // `valueCoding{system,code,version,display}`, `valueCodeableConcept`,
        // including booleans like `lenient-display-validation`.  The
        // serialiser preserves field order from the input map — this is fine
        // here because the k6 driver and tx-ecosystem fixtures send identical
        // bytes per request.  In the unlikely event of a key collision the
        // worst case is a cache miss, never an incorrect response: identical
        // canonical params => identical handler output by construction.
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

/// Fetch a cached `$validate-code` response by canonical key.
fn validate_code_cache_get(cache: &ValidateCodeHandlerCache, key: &str) -> Option<Arc<Value>> {
    cache.read().ok()?.get(key).cloned()
}

/// Insert a successfully-built `$validate-code` response into the per-AppState
/// cache. Only `result=true` responses are cached so transient false negatives
/// (e.g. during HTS bootstrap or a prior buggy request shape) are not pinned
/// for the process lifetime. The entry is dropped silently when the cache
/// refuses it (see [`crate::state::BoundedCache::insert`]) or when a
/// terminology write landed since `epoch` was taken.
fn validate_code_cache_put(
    cache: &ValidateCodeHandlerCache,
    epoch: &CacheEpoch,
    key: String,
    value: Arc<Value>,
) {
    let result_true = value
        .get("parameter")
        .and_then(|p| p.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("result"))
        })
        .and_then(|p| p.get("valueBoolean"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if !result_true {
        return;
    }
    if let Ok(mut guard) = cache.write() {
        if !epoch.is_current() {
            return;
        }
        guard.insert(key, value);
    }
}

/// Core validate-code logic for `CodeSystem/$validate-code`.
///
/// Accepts three input forms (checked in priority order):
///
/// 1. **`code`** parameter — requires `url` or IG Publisher alias `system`
///    (CodeSystem canonical URL).
/// 2. **`coding`** (`valueCoding`) — system and code bundled in a single object.
/// 3. **`codeableConcept`** (`valueCodeableConcept`) — returns `true` if *any*
///    coding in the concept is valid.
///
/// ## Returns
///
/// A FHIR `Parameters` resource with `result` (boolean), optional `display`
/// (on success), and optional `message` (on display mismatch or failure).
///
/// ## Errors
///
/// Returns [`HtsError::InvalidRequest`] when none of the three input forms are
/// present, or when `url` is absent for the bare-code form.
pub(crate) async fn process_validate_code<B: TerminologyBackend>(
    state: &AppState<B>,
    mut params: Vec<Value>,
) -> Result<Value, HtsError> {
    // First: nothing has looked at the codings yet.
    super::params::ensure_codeable_concept_within_limit(&params)?;
    super::params::ensure_scalar_params_within_limit(&params)?;
    crate::modifiers::ensure_request_usable(state, &params).await?;
    // `url=X|V` (or the `system` alias) is validated as `X` + `version=V`
    // (#2122). Done before the cache key so both spellings share one entry.
    split_versioned_canonical(&mut params, "url", "version");
    split_versioned_canonical(&mut params, "system", "version");
    // ── Handler-level response cache (CS path) ───────────────────────────────
    // Skips ALL pre-call helpers (resolve_supplements, supplement_url_in_coding_error,
    // CodeSystemOperations::validate_code) when the same canonical params have
    // produced a response earlier in this AppState's lifetime.  Cleared on
    // every bundle import / CRUD write via `clear_expand_cache`.
    let cache_key = build_validate_code_cache_key(&params);
    if let Some(ref key) = cache_key {
        if let Some(cached) = validate_code_cache_get(&state.cs_validate_code_handler_cache, key) {
            // Field exprs are evaluated only when the probe target is enabled,
            // so the truncating alloc costs nothing at the default level.
            tracing::debug!(
                target: "hts::probe",
                "VC_CACHE: path=cs hit=true cache_key={}",
                key.chars().take(100).collect::<String>(),
            );
            return Ok((*cached).clone());
        }
    }
    tracing::debug!(
        target: "hts::probe",
        "VC_CACHE: path=cs hit=false skip={} key_len={} cache_key={}",
        cache_key.is_none(),
        cache_key.as_ref().map_or(0, |k| k.len()),
        cache_key
            .as_ref()
            .map_or(String::new(), |k| k.chars().take(100).collect::<String>()),
    );
    // Taken before the store is read; see `CacheEpoch`.
    let epoch = state.cache_epoch();
    let result = process_validate_code_inner(state, params).await;
    if let (Ok(value), Some(key)) = (&result, cache_key) {
        validate_code_cache_put(
            &state.cs_validate_code_handler_cache,
            &epoch,
            key,
            Arc::new(value.clone()),
        );
    }
    result
}

async fn process_validate_code_inner<B: TerminologyBackend>(
    state: &AppState<B>,
    params: Vec<Value>,
) -> Result<Value, HtsError> {
    let ctx = TenantContext::system();
    ensure_version_params_agree(&params)?;
    // The IG `display/`, `language2/`, and parts of `validation/` test groups
    // pin the response display + invalid-display issue text against the
    // requested `displayLanguage` parameter. Pulled here so all three input
    // forms (code / coding / codeableConcept) can pass it to the post-build
    // language-aware display validator.
    let display_language: Option<String> = find_str_param(&params, "displayLanguage");
    // `lenient-display-validation` (R6): downgrade a display mismatch to a
    // warning with result=true. Captured once so all three input forms pass it
    // to the language-aware validator, which can surface a mismatch the backend
    // never saw (display matches the default but not the `displayLanguage`
    // designation).
    let lenient_display_validation: bool = params
        .iter()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("lenient-display-validation"))
        .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool()))
        .unwrap_or(false);
    // Reject malformed BCP-47 `displayLanguage` early — IG
    // `display/validation-wrong-de-en-bad` and the language2 group expect a
    // 4xx OperationOutcome with `code=processing` and the
    // INVALID_DISPLAY_NAME message-id.
    if let Some(ref lang) = display_language {
        if !is_well_formed_display_language(lang) {
            return Err(HtsError::invalid_display_language(lang));
        }
    }
    // ── Path 1: bare `code` parameter (requires CodeSystem URL as `url` or IG
    // Publisher alias `system`) ──
    if let Some(code) = find_str_param(&params, "code") {
        let system = find_str_param(&params, "url")
            .or_else(|| find_str_param(&params, "system"))
            .ok_or_else(|| HtsError::InvalidData(NO_CODE_SYSTEM_FOR_CODE.into()))?;
        // Reject when the `url` resolves to a supplement (FHIR R5 §4.7.10):
        // supplements aren't a valid Coding.system value. Matches the IG
        // `extensions/validate-coding-bad-supplement-url` fixture.
        if let Some(value) = supplement_url_in_coding_error(
            state.backend(),
            &ctx,
            &system,
            Some(&code),
            RequestPath::BareCode,
        )
        .await
        {
            return Ok(value);
        }
        let supplements =
            resolve_supplements(state.backend(), &ctx, &params, Some(&system)).await?;
        let display = find_str_param(&params, "display");
        let req_version = resolve_cs_effective_version(
            state.backend(),
            &ctx,
            &params,
            &system,
            find_str_param(&params, "version"),
        )
        .await;
        let req = ValidateCodeRequest {
            selected_value_set_id: None,
            url: None,
            value_set_version: None,
            system: Some(system.clone()),
            code: code.clone(),
            version: req_version.clone(),
            display: display.clone(),
            date: find_str_param(&params, "date"),
            include_abstract: params
                .iter()
                .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("abstract"))
                .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool())),
            input_form: Some("code".into()),
            lenient_display_validation: params
                .iter()
                .find(|p| {
                    p.get("name").and_then(|v| v.as_str()) == Some("lenient-display-validation")
                })
                .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool())),
            default_value_set_versions: std::collections::HashMap::new(),
            use_supplements: Vec::new(),
        };
        let mut resp = CodeSystemOperations::validate_code(state.backend(), &ctx, req).await?;
        super::supplements::check_supplement_versions(
            &supplements,
            &system,
            resp.cs_version.as_deref(),
        )?;
        // A code the code system does not define may be in a code space it
        // reserves, and is then a valid code.
        reserved_code_space::rescue_code_system_answer(
            state.backend(),
            &ctx,
            &supplements,
            &system,
            &code,
            display.as_deref(),
            &mut resp,
        )
        .await?;
        rescue_via_supplements(
            state.backend(),
            &ctx,
            &supplements,
            &system,
            &code,
            display.as_deref(),
            &mut resp,
        )
        .await;
        finish_code_system_answer(
            state.backend(),
            &ctx,
            &system,
            &code,
            RequestPath::BareCode,
            &mut resp,
        )
        .await;
        // The `version` parameter is how a bare code carries its version.
        let no_version_path = find_str_param(&params, "version")
            .is_none()
            .then_some("version");
        let mut value = build_validate_response_versioned(
            state.backend(),
            &ctx,
            resp,
            Some(&code),
            Some(&system),
            None,
            RequestPath::BareCode,
            None,
            display_language.as_deref(),
            display.as_deref(),
            &supplements,
            lenient_display_validation,
            no_version_path,
        )
        .await;
        check_code_system_version(
            &params,
            &mut value,
            &system,
            no_version_path.is_none(),
            RequestPath::BareCode,
        );
        if req_version.is_none() {
            omit_version_of_unknown_code(&mut value);
        }
        append_used_supplements(&mut value, &supplements);
        return Ok(value);
    }

    // ── Path 2: `coding` parameter (valueCoding — system+code bundled together) ──
    // A Coding that was supplied but lacks its code or its system is a
    // validation outcome, not a request error. The `url` of the request does
    // not stand in for a missing `Coding.system`: a code with no system has
    // no defined meaning, as on the ValueSet path.
    if let Some(coding) = find_coding_param(&params) {
        let input = CodingInput::read(0, &coding);
        if let Some(problem) = input.problem() {
            return Ok(unvalidated_response(
                input.code.as_deref(),
                input.system.as_deref(),
                None,
                vec![problem_issue(problem, "Coding")],
                &[],
            ));
        }
    }
    if let Some((system, code, coding_display, coding_version)) =
        extract_coding_full(&params, "coding")
    {
        let no_version_path = coding_version.is_none().then_some("Coding.version");
        // Reject when the Coding.system points at a supplement.
        if let Some(value) = supplement_url_in_coding_error(
            state.backend(),
            &ctx,
            &system,
            Some(&code),
            RequestPath::Coding,
        )
        .await
        {
            return Ok(value);
        }
        // Coding.display takes precedence over a top-level `display` param —
        // the IG fixtures pin display via the Coding so the server can
        // report a mismatch.
        let display = coding_display.or_else(|| find_str_param(&params, "display"));
        // Coding.version takes precedence over a top-level `version` param.
        let req_version = resolve_cs_effective_version(
            state.backend(),
            &ctx,
            &params,
            &system,
            coding_version.or_else(|| find_str_param(&params, "version")),
        )
        .await;
        let supplements =
            resolve_supplements(state.backend(), &ctx, &params, Some(&system)).await?;
        let req = ValidateCodeRequest {
            selected_value_set_id: None,
            url: None,
            value_set_version: None,
            system: Some(system.clone()),
            code: code.clone(),
            version: req_version.clone(),
            display: display.clone(),
            date: find_str_param(&params, "date"),
            include_abstract: params
                .iter()
                .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("abstract"))
                .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool())),
            input_form: Some("coding".into()),
            lenient_display_validation: params
                .iter()
                .find(|p| {
                    p.get("name").and_then(|v| v.as_str()) == Some("lenient-display-validation")
                })
                .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool())),
            default_value_set_versions: std::collections::HashMap::new(),
            use_supplements: Vec::new(),
        };
        let mut resp = CodeSystemOperations::validate_code(state.backend(), &ctx, req).await?;
        super::supplements::check_supplement_versions(
            &supplements,
            &system,
            resp.cs_version.as_deref(),
        )?;
        // A code the code system does not define may be in a code space it
        // reserves, and is then a valid code.
        reserved_code_space::rescue_code_system_answer(
            state.backend(),
            &ctx,
            &supplements,
            &system,
            &code,
            display.as_deref(),
            &mut resp,
        )
        .await?;
        rescue_via_supplements(
            state.backend(),
            &ctx,
            &supplements,
            &system,
            &code,
            display.as_deref(),
            &mut resp,
        )
        .await;
        finish_code_system_answer(
            state.backend(),
            &ctx,
            &system,
            &code,
            RequestPath::Coding,
            &mut resp,
        )
        .await;
        let mut value = build_validate_response_versioned(
            state.backend(),
            &ctx,
            resp,
            Some(&code),
            Some(&system),
            None,
            RequestPath::Coding,
            None,
            display_language.as_deref(),
            display.as_deref(),
            &supplements,
            lenient_display_validation,
            no_version_path,
        )
        .await;
        check_code_system_version(
            &params,
            &mut value,
            &system,
            no_version_path.is_none(),
            RequestPath::Coding,
        );
        append_used_supplements(&mut value, &supplements);
        return Ok(value);
    }

    // ── Path 3: `codeableConcept` parameter (multiple codings — true if any matches) ──
    if let Some(cc_value) = find_codeable_concept_param(&params) {
        return validate_codeable_concept_in_code_systems(
            state,
            &ctx,
            &params,
            cc_value,
            display_language.as_deref(),
            lenient_display_validation,
        )
        .await;
    }

    Err(HtsError::InvalidData(NO_CODE_FOR_CODE_SYSTEM.into()))
}

/// `result = false` for input that could not be validated, or of which no
/// part validated: the issues say why, `message` repeats the errors and
/// warnings, and `extra` (the `x-unknown-system` and
/// `x-caused-by-unknown-system` parameters) follows `result`.
///
/// Unlike [`build_validate_response`], the result does not depend on the
/// severity of the issues: a coding with no code is reported as a warning,
/// and still does not validate.
fn unvalidated_response(
    code: Option<&str>,
    system: Option<&str>,
    codeable_concept: Option<&Value>,
    issues: Vec<ValidationIssue>,
    extra: &[Value],
) -> Value {
    let mut parameter: Vec<Value> = Vec::new();
    if let Some(code) = code {
        parameter.push(json!({"name": "code", "valueCode": code}));
    }
    if let Some(cc) = codeable_concept {
        parameter.push(json!({"name": "codeableConcept", "valueCodeableConcept": cc}));
    }
    if !issues.is_empty() {
        parameter.push(json!({
            "name": "issues",
            "resource": {
                "resourceType": "OperationOutcome",
                "issue": issues.iter().map(render_issue).collect::<Vec<_>>(),
            }
        }));
        let mut texts: Vec<&str> = issues
            .iter()
            .filter(|i| i.severity != "information")
            .map(|i| i.text.as_str())
            .collect();
        texts.sort_unstable();
        texts.dedup();
        if !texts.is_empty() {
            parameter.push(json!({"name": "message", "valueString": texts.join("; ")}));
        }
    }
    parameter.push(json!({"name": "result", "valueBoolean": false}));
    if let Some(system) = system {
        parameter.push(json!({"name": "system", "valueUri": system}));
    }
    parameter.extend(extra.iter().cloned());
    json!({"resourceType": "Parameters", "parameter": parameter})
}

/// `x-unknown-system` or `x-caused-by-unknown-system` parameters, one for each
/// system, in the order given.
fn unknown_system_params(name: &str, systems: &[String]) -> Vec<Value> {
    systems
        .iter()
        .map(|system| json!({"name": name, "valueCanonical": system}))
        .collect()
}

/// The issue for a code system the server does not have, on the `system` of
/// coding `index` of a CodeableConcept.
fn cc_unknown_system_issue(
    index: usize,
    system: &str,
    version: Option<&str>,
    severity: &str,
) -> ValidationIssue {
    let (text, message_id) = match version {
        Some(version) => (
            format!(
                "A definition for CodeSystem '{system}' version '{version}' could not be found, \
                 so the code cannot be validated. No versions of this code system are known"
            ),
            "UNKNOWN_CODESYSTEM_VERSION_NONE",
        ),
        None => (
            format!(
                "A definition for CodeSystem '{system}' could not be found, \
                 so the code cannot be validated"
            ),
            "UNKNOWN_CODESYSTEM",
        ),
    };
    let path = format!("{}.system", cc_coding_path(index));
    ValidationIssue {
        severity: severity.into(),
        fhir_code: "not-found".into(),
        tx_code: "not-found".into(),
        text,
        expression: Some(path.clone()),
        location: Some(path),
        message_id: Some(message_id.into()),
    }
}

/// In a built response, moves the issue about the display from the first
/// coding of the CodeableConcept, where the response builder puts it, to
/// coding `index`.
fn point_display_issue_at_coding(response: &mut Value, index: usize) {
    const FIRST: &str = "CodeableConcept.coding[0].display";
    let issues = response
        .get_mut("parameter")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter(|p| p.get("name").and_then(Value::as_str) == Some("issues"))
        .filter_map(|p| {
            p.pointer_mut("/resource/issue")
                .and_then(Value::as_array_mut)
        })
        .flatten();
    for issue in issues {
        for field in ["expression", "location"] {
            for path in issue
                .get_mut(field)
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                if path.as_str() == Some(FIRST) {
                    *path = Value::String(format!("{}.display", cc_coding_path(index)));
                }
            }
        }
    }
}

/// Point the issues of one coding of a CodeableConcept at that coding:
/// `Coding.code` becomes `CodeableConcept.coding[index].code`.
fn point_issues_at_coding(issues: &mut [ValidationIssue], index: usize) {
    let root = cc_coding_path(index);
    for issue in issues {
        for field in [&mut issue.expression, &mut issue.location] {
            let Some(path) = field.as_deref() else {
                continue;
            };
            // A backend names the coding `Coding` or, for a CodeableConcept,
            // its first coding: either way it is the one validated here.
            let rest = path
                .strip_prefix("CodeableConcept.coding[0]")
                .or_else(|| path.strip_prefix("Coding"));
            if let Some(rest) = rest.filter(|rest| rest.is_empty() || rest.starts_with('.')) {
                *field = Some(format!("{root}{rest}"));
            }
        }
    }
}

/// `CodeSystem/$validate-code` of a CodeableConcept, with no code system named
/// by the request: each coding is validated in its own code system.
///
/// * The answer is the first coding that is valid, wherever it stands, so the
///   order of the codings does not decide the result.
/// * Every coding whose code system the server does not have is reported at
///   its `system`. Next to a valid coding that is a warning. When nothing is
///   valid it is an error, and each such system is named once in
///   `x-caused-by-unknown-system` (it may be why the result is false) or, when
///   another coding fails in a code system the server has, in
///   `x-unknown-system` (the result is false anyway).
/// * A coding with no system or no code cannot be validated, and is reported
///   as a warning on that coding.
///
/// A code system is asked once however many codings name it when it is
/// unknown, and every coding costs one validation, as it did before.
async fn validate_codeable_concept_in_code_systems<B: TerminologyBackend>(
    state: &AppState<B>,
    ctx: &TenantContext,
    params: &[Value],
    cc_value: Value,
    display_language: Option<&str>,
    lenient_display_validation: bool,
) -> Result<Value, HtsError> {
    let inputs = codeable_concept_codings(&cc_value);
    ensure_fan_out_within_limit(inputs.len(), shared_param_bytes(params))?;
    // Bad-supplement rejection still applies — we don't yet know which
    // coding's system will win, so verify each supplement is *known* (no
    // target enforcement until we know the matched coding's system).
    let supplements = resolve_supplements(state.backend(), ctx, params, None).await?;
    let explicit_version = find_str_param(params, "version");
    let lenient = params
        .iter()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("lenient-display-validation"))
        .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool()));
    let date = find_str_param(params, "date");
    let include_abstract = params
        .iter()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("abstract"))
        .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool()));

    // Issues of codings that cannot be validated at all.
    let mut problems: Vec<ValidationIssue> = Vec::new();
    // The first valid coding and its answer, and what the code is when it is
    // in a code space its code system reserves.
    let mut winner: Option<(
        &CodingInput,
        ValidateCodeResponse,
        Option<reserved_code_space::ReservedCode>,
    )> = None;
    // Codings of code systems the server does not have.
    let mut unknown: Vec<&CodingInput> = Vec::new();
    let mut unknown_systems: Vec<String> = Vec::new();
    // Codings of a version of a code system the server does not have, and
    // what could not be used (`system|version`).
    let mut unknown_versions: Vec<(&CodingInput, ValidateCodeResponse)> = Vec::new();
    let mut unknown_canonicals: Vec<String> = Vec::new();
    // Codings that are not valid in a code system the server has.
    let mut failed: Vec<(&CodingInput, ValidateCodeResponse)> = Vec::new();

    for input in &inputs {
        let Some((system, code)) = input.pair() else {
            if let Some(problem) = input.problem() {
                problems.push(problem_issue(problem, &cc_coding_path(input.index)));
            }
            continue;
        };
        if unknown_systems.iter().any(|known| known == system) {
            unknown.push(input);
            continue;
        }
        // Resolved per coding: the version pins are keyed by system canonical
        // (`system-version=<url>|<version>`), and a CodeableConcept may carry
        // codings from several systems, so the effective version can differ
        // between codings.
        let version = resolve_cs_effective_version(
            state.backend(),
            ctx,
            params,
            system,
            input.version.clone().or_else(|| explicit_version.clone()),
        )
        .await;
        let req = ValidateCodeRequest {
            selected_value_set_id: None,
            url: None,
            value_set_version: None,
            system: Some(system.to_string()),
            code: code.to_string(),
            version,
            display: None,
            date: date.clone(),
            include_abstract,
            input_form: Some("codeableConcept".into()),
            lenient_display_validation: lenient,
            default_value_set_versions: std::collections::HashMap::new(),
            use_supplements: Vec::new(),
        };
        let mut resp = CodeSystemOperations::validate_code(state.backend(), ctx, req).await?;
        // A code in a code space the code system reserves is valid. Its
        // display is judged with the winner's, below.
        let reserved = reserved_code_space::rescue_code_system_answer(
            state.backend(),
            ctx,
            &supplements,
            system,
            code,
            None,
            &mut resp,
        )
        .await?;
        if resp.result {
            if winner.is_none() {
                winner = Some((input, resp, reserved));
            }
            continue;
        }
        finish_code_system_answer(
            state.backend(),
            ctx,
            system,
            code,
            RequestPath::Coding,
            &mut resp,
        )
        .await;
        match resp.caused_by_unknown_system.clone() {
            Some(canonical) if canonical == system => {
                unknown_systems.push(system.to_string());
                unknown_canonicals.push(canonical);
                unknown.push(input);
            }
            // The code system is known and the version is not: the coding
            // could not be checked either.
            Some(canonical) => {
                if !unknown_canonicals.contains(&canonical) {
                    unknown_canonicals.push(canonical);
                }
                unknown_versions.push((input, resp));
            }
            None => failed.push((input, resp)),
        }
    }

    if let Some((input, mut resp, reserved)) = winner {
        point_issues_at_coding(&mut resp.issues, input.index);
        // The code system of this coding is known, so the others are not why
        // anything fails: they could not be checked, which is a warning.
        for other in &unknown {
            resp.issues.push(cc_unknown_system_issue(
                other.index,
                other.system.as_deref().unwrap_or_default(),
                other.version.as_deref(),
                "warning",
            ));
        }
        for (other, mut unchecked) in unknown_versions {
            point_issues_at_coding(&mut unchecked.issues, other.index);
            for issue in &mut unchecked.issues {
                issue.severity = "warning".into();
            }
            resp.issues.extend(unchecked.issues);
        }
        resp.issues.extend(problems);
        let no_version_path = input
            .version
            .is_none()
            .then(|| format!("{}.version", cc_coding_path(input.index)));
        // The display of the coding is checked as the `display` of a code or
        // a Coding is: a display that differs from the code's is marked here,
        // and judged against all the displays of the code (designations,
        // languages) when the response is built.
        let claimed_display = input.display.as_deref().filter(|d| !d.is_empty());
        if let Some(reserved) = &reserved {
            // What a display that differs amounts to depends on what defines
            // the code.
            reserved_code_space::judge_display(
                input.system.as_deref().unwrap_or_default(),
                input.code.as_deref().unwrap_or_default(),
                claimed_display,
                reserved,
                &mut resp,
            );
        } else if let (Some(claimed), Some(actual)) = (claimed_display, resp.display.as_deref()) {
            if !actual.eq_ignore_ascii_case(claimed) {
                resp.issues.push(ValidationIssue {
                    severity: if lenient_display_validation {
                        "warning"
                    } else {
                        "error"
                    }
                    .into(),
                    fhir_code: "invalid".into(),
                    tx_code: "invalid-display".into(),
                    text: format!("Wrong Display Name '{claimed}'"),
                    expression: Some("Coding.display".into()),
                    location: None,
                    message_id: Some("Display_Name_for__should_be_one_of__instead_of".into()),
                });
            }
        }
        let mut value = build_validate_response_versioned(
            state.backend(),
            ctx,
            resp,
            input.code.as_deref(),
            input.system.as_deref(),
            Some(&cc_value),
            RequestPath::CodeableConcept,
            None,
            display_language,
            claimed_display,
            &[],
            lenient_display_validation,
            no_version_path.as_deref(),
        )
        .await;
        if input.index != 0 {
            point_display_issue_at_coding(&mut value, input.index);
        }
        check_code_system_version(
            params,
            &mut value,
            input.system.as_deref().unwrap_or_default(),
            no_version_path.is_none(),
            RequestPath::CodeableConcept,
        );
        return Ok(value);
    }

    // Nothing is valid.
    let mut issues: Vec<ValidationIssue> = Vec::new();
    let caused_by_unknown = failed.is_empty();
    for (input, mut resp) in failed {
        point_issues_at_coding(&mut resp.issues, input.index);
        if resp.issues.is_empty() {
            // A backend that only says no.
            let path = format!("{}.code", cc_coding_path(input.index));
            resp.issues.push(ValidationIssue {
                severity: "error".into(),
                fhir_code: "code-invalid".into(),
                tx_code: "invalid-code".into(),
                text: resp.message.clone().unwrap_or_else(|| {
                    format!(
                        "Unknown code '{}' in the CodeSystem '{}'",
                        input.code.as_deref().unwrap_or_default(),
                        input.system.as_deref().unwrap_or_default()
                    )
                }),
                expression: Some(path.clone()),
                location: Some(path),
                message_id: Some("Unknown_Code_in_Version".into()),
            });
        }
        issues.extend(resp.issues);
    }
    for input in &unknown {
        issues.push(cc_unknown_system_issue(
            input.index,
            input.system.as_deref().unwrap_or_default(),
            input.version.as_deref(),
            "error",
        ));
    }
    for (input, mut resp) in unknown_versions {
        point_issues_at_coding(&mut resp.issues, input.index);
        issues.extend(resp.issues);
    }
    if issues.is_empty() && problems.is_empty() {
        // A CodeableConcept with no coding at all.
        issues.push(ValidationIssue {
            severity: "error".into(),
            fhir_code: "invalid".into(),
            tx_code: "invalid-data".into(),
            text: "The CodeableConcept has no coding, so there is no code to validate".into(),
            expression: Some("CodeableConcept".into()),
            location: Some("CodeableConcept".into()),
            message_id: None,
        });
    }
    issues.extend(problems);
    let extra = unknown_system_params(
        if caused_by_unknown {
            "x-caused-by-unknown-system"
        } else {
            "x-unknown-system"
        },
        &unknown_canonicals,
    );
    Ok(unvalidated_response(
        None,
        None,
        Some(&cc_value),
        issues,
        &extra,
    ))
}

/// What `CodeSystem/$validate-code` of one `code` or `coding` adds to the
/// answer of the backend, whichever backend it is:
///
/// * a code system the server does not know is reported once, as
///   `UNKNOWN_CODESYSTEM` on the element that names it, and the answer carries
///   `x-caused-by-unknown-system`;
/// * a concept that is inactive is reported as such (`inactive`, and the
///   `INACTIVE_CONCEPT_FOUND` warning on the element that was validated), as
///   `ValueSet/$validate-code` reports it.
async fn finish_code_system_answer<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    system: &str,
    code: &str,
    path: RequestPath,
    resp: &mut ValidateCodeResponse,
) {
    let is = |issue: &ValidationIssue, id: &str| issue.message_id.as_deref() == Some(id);

    if !resp.result
        && resp.caused_by_unknown_system.is_none()
        && resp.issues.iter().any(|i| is(i, "UNKNOWN_CODESYSTEM"))
        && !canonical_is_stored(backend, ctx, system).await
    {
        let element = match path {
            RequestPath::BareCode => "system",
            _ => "Coding.system",
        };
        resp.issues.retain(|i| !is(i, "UNKNOWN_CODESYSTEM"));
        resp.issues.push(ValidationIssue {
            severity: "error".into(),
            fhir_code: "not-found".into(),
            tx_code: "not-found".into(),
            text: format!(
                "A definition for CodeSystem '{system}' could not be found, so the code cannot be validated"
            ),
            expression: Some(element.into()),
            location: Some(element.into()),
            message_id: Some("UNKNOWN_CODESYSTEM".into()),
        });
        resp.caused_by_unknown_system = Some(system.to_string());
        return;
    }

    // A code or a version the code system does not have matched no concept,
    // so there is nothing to look up.
    if resp.issues.iter().any(|i| {
        i.severity == "error" && matches!(i.tx_code.as_str(), "invalid-code" | "not-found")
    }) {
        return;
    }
    // A backend that looked the flag up itself says so either way; the
    // others are asked. The code the backend matched may differ from the one
    // given by case.
    let matched = resp
        .normalized_code
        .clone()
        .unwrap_or_else(|| code.to_string());
    let inactive = match resp.inactive {
        Some(inactive) => inactive,
        None => CodeSystemOperations::concept_expansion_flags(
            backend,
            ctx,
            system,
            std::slice::from_ref(&matched),
        )
        .await
        .ok()
        .and_then(|flags| flags.get(&matched).map(|f| f.inactive))
        .unwrap_or(false),
    };
    if !inactive {
        return;
    }
    resp.inactive = Some(true);
    let element = match path {
        RequestPath::BareCode => "code",
        _ => "Coding",
    };
    match resp
        .issues
        .iter_mut()
        .find(|i| is(i, "INACTIVE_CONCEPT_FOUND"))
    {
        Some(issue) => {
            issue.expression = Some(element.into());
            issue.location = Some(element.into());
        }
        None => resp.issues.push(ValidationIssue {
            severity: "warning".into(),
            fhir_code: "business-rule".into(),
            tx_code: "code-comment".into(),
            text: format!(
                "The concept '{matched}' has a status of inactive and its use should be reviewed"
            ),
            expression: Some(element.into()),
            location: Some(element.into()),
            message_id: Some("INACTIVE_CONCEPT_FOUND".into()),
        }),
    }
}

/// Whether `url` is the canonical of a stored CodeSystem or ValueSet.
async fn canonical_is_stored<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    url: &str,
) -> bool {
    let query = || crate::types::ResourceSearchQuery {
        url: Some(url.to_string()),
        count: Some(1),
        ..Default::default()
    };
    let code_system = CodeSystemOperations::search(backend, ctx, query())
        .await
        .is_ok_and(|hits| !hits.is_empty());
    code_system
        || ValueSetOperations::search(backend, ctx, query())
            .await
            .is_ok_and(|hits| !hits.is_empty())
}

/// POST /CodeSystem/$validate-code
pub async fn validate_code_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let mut params = super::params::take_parameter_array(body)?;
    crate::operations::expand::inject_accept_language(&headers, &mut params);
    Ok(fhir_respond(
        super::on_request_state!(&state, &params, |st| process_validate_code(st, params)
            .await)?,
        format,
    ))
}

/// GET /CodeSystem/$validate-code?url=...&code=...
pub async fn get_validate_code_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let pairs = parse_query_string(raw.as_deref().unwrap_or(""));
    let mut params = query_params_to_fhir_params(pairs);
    crate::operations::expand::inject_accept_language(&headers, &mut params);
    Ok(fhir_respond(
        super::on_request_state!(&state, &params, |st| process_validate_code(st, params)
            .await)?,
        format,
    ))
}

// ── ValueSet/$validate-code ────────────────────────────────────────────────────

/// Returns true if `version` satisfies the wildcard `pattern`.
/// "1.x" matches "1.0.0", "1.2.0", etc. "1.0.x" matches "1.0.0", "1.0.1".
/// "1.x.x" matches "1.0.0", "1.2.3" (segment-wise: each "x" is any segment).
/// Mirrors the helper in `backends/sqlite/value_set.rs`.
fn version_satisfies_wildcard(version: &str, pattern: &str) -> bool {
    if pattern == "x" {
        return true;
    }
    let pat_segs: Vec<&str> = pattern.split('.').collect();
    let ver_segs: Vec<&str> = version.split('.').collect();

    let ends_with_x = pat_segs.last().is_some_and(|s| *s == "x");
    if !ends_with_x && pat_segs.len() != ver_segs.len() {
        return false;
    }
    if ends_with_x && ver_segs.len() < pat_segs.len() - 1 {
        return false;
    }
    for (i, ps) in pat_segs.iter().enumerate() {
        if *ps == "x" {
            continue;
        }
        match ver_segs.get(i) {
            Some(vs) if vs == ps => {}
            _ => return false,
        }
    }
    true
}

/// Pull the include-pinned version for `system_url` out of a ValueSet
/// resource. Returns `Some(Some(v))` when an include for that system pins a
/// specific version, `Some(None)` for a versionless include match, and
/// `None` when no include matches the system at all. Used by the IG-style
/// version-param resolver to skip applying a default when the VS already
/// pins the include.
fn vs_include_pin_for_system(vs: &Value, system_url: &str) -> Option<Option<String>> {
    let includes = vs.get("compose")?.get("include")?.as_array()?;
    for inc in includes {
        if inc.get("system").and_then(|v| v.as_str()) == Some(system_url) {
            let ver = inc
                .get("version")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            return Some(ver);
        }
    }
    None
}

/// Resolve the effective CodeSystem version for a `CodeSystem/$validate-code`
/// call, honouring the tx.fhir.org version-pin parameters.
///
/// Priority (the ValueSet path's `resolve_version_for_system` minus its
/// ValueSet-include tier, which has no meaning here):
///
/// 1. `force-system-version|<url>` — overrides even an explicitly supplied version.
/// 2. Explicit: `Coding.version`, then `version`, then `systemVersion`.
/// 3. `system-version|<url>` — a *default*, applied only when the caller
///    supplied no explicit version. (`check-system-version` chooses nothing:
///    `check_code_system_version` checks the version that was used.)
/// 4. `None` — the backend applies its own default resolution.
///
/// The official `CodeSystem/$validate-code` OperationDefinition declares only
/// `version`; `systemVersion` and the `*-system-version` canonical pins are
/// tx.fhir.org extensions. HTS already honoured them on `$expand` and
/// `ValueSet/$validate-code` but silently ignored them here, so a client pinning
/// `systemVersion=1.0.0` got the default row anyway — the second defect reported
/// in issue #200. Accepting them removes that asymmetry.
///
/// Caching is unaffected: `build_validate_code_cache_key` already refuses to
/// cache any request carrying the canonical pins, and `systemVersion` is part of
/// the key like any other value parameter.
async fn resolve_cs_effective_version<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    params: &[Value],
    system: &str,
    explicit: Option<String>,
) -> Option<String> {
    let force_pins = collect_canonical_params(params, "force-system-version");
    if let Some(pattern) = find_pin_for_system(&force_pins, system) {
        return Some(
            resolve_cs_version_pattern(backend, ctx, system, pattern)
                .await
                .unwrap_or_else(|| pattern.to_string()),
        );
    }

    if let Some(version) = explicit.or_else(|| find_str_param(params, "systemVersion")) {
        return Some(version);
    }

    // `check-system-version` is not a default: it never chooses the version.
    let defaults = collect_canonical_params(params, "system-version");
    if let Some(pattern) = find_pin_for_system(&defaults, system) {
        return Some(
            resolve_cs_version_pattern(backend, ctx, system, pattern)
                .await
                .unwrap_or_else(|| pattern.to_string()),
        );
    }

    None
}

/// Leave `version` out of the answer for a bare code the code system does not
/// define, when the request named no version of the code system.
///
/// `version` says which version the code is a code of. A code that is in no
/// version is a code of none; the version that was looked in is named in the
/// `Unknown_Code_in_Version` message. A request that names a version (through
/// `version`, `systemVersion` or a `system-version` pin) gets it back as the
/// version it asked about.
fn omit_version_of_unknown_code(value: &mut Value) {
    let Some(parameters) = value.get_mut("parameter").and_then(Value::as_array_mut) else {
        return;
    };
    let named = |p: &Value, name: &str| p.get("name").and_then(Value::as_str) == Some(name);
    let invalid = parameters
        .iter()
        .any(|p| named(p, "result") && p.get("valueBoolean") == Some(&Value::Bool(false)));
    let unknown_code = parameters
        .iter()
        .filter(|p| named(p, "issues"))
        .filter_map(|p| p.pointer("/resource/issue").and_then(Value::as_array))
        .flatten()
        .filter_map(|issue| issue.get("extension").and_then(Value::as_array))
        .flatten()
        .any(|ext| {
            ext.get("valueString").and_then(Value::as_str) == Some("Unknown_Code_in_Version")
        });
    if invalid && unknown_code {
        parameters.retain(|p| !named(p, "version"));
    }
}

/// Resolve a (possibly wildcard) version pattern against the set of stored
/// versions for a CodeSystem URL. Picks the highest matching version.
/// Returns `None` when no stored version matches (or the CS is unknown).
async fn resolve_cs_version_pattern<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    system_url: &str,
    pattern: &str,
) -> Option<String> {
    // Exact (non-wildcard) version: just return it as-is. The backend will
    // detect mismatches against stored data when relevant.
    if !pattern.contains(".x") && pattern != "x" {
        return Some(pattern.to_string());
    }
    let hits = CodeSystemOperations::search(
        backend,
        ctx,
        crate::types::ResourceSearchQuery {
            url: Some(system_url.to_string()),
            count: Some(50),
            ..Default::default()
        },
    )
    .await
    .ok()?;
    let mut versions: Vec<String> = hits
        .iter()
        .filter_map(|cs| {
            cs.get("version")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .filter(|v| version_satisfies_wildcard(v, pattern))
        .collect();
    versions.sort();
    versions.pop()
}

/// The answer for a `Coding` that has a code and no system, against a value
/// set: the code is not in the value set (there is no system to find it in)
/// and the coding cannot be validated. `inferSystem` is for the `code`
/// parameter and does not apply. The same for a stored and an inline value
/// set.
fn coding_without_system_response(code: &str, vs_label: &str) -> Value {
    let not_in_vs_text =
        format!("The provided code '#{code}' was not found in the value set '{vs_label}'");
    let no_system_text = "Coding has no system. A code with no system has no defined meaning, \
         and it cannot be validated. A system should be provided"
        .to_string();
    build_validate_response(
        ValidateCodeResponse {
            result: false,
            message: Some(no_system_text.clone()),
            display: None,
            system: None,
            cs_version: None,
            inactive: None,
            issues: vec![
                ValidationIssue {
                    severity: "error".into(),
                    fhir_code: "code-invalid".into(),
                    tx_code: "not-in-vs".into(),
                    text: not_in_vs_text,
                    expression: Some("Coding.code".into()),
                    location: Some("Coding.code".into()),
                    message_id: Some("None_of_the_provided_codes_are_in_the_value_set_one".into()),
                },
                ValidationIssue {
                    severity: "warning".into(),
                    fhir_code: "invalid".into(),
                    tx_code: "invalid-data".into(),
                    text: no_system_text,
                    expression: Some("Coding".into()),
                    location: Some("Coding".into()),
                    message_id: Some("Coding_has_no_system__cannot_validate".into()),
                },
            ],
            caused_by_unknown_system: None,
            concept_status: None,
            normalized_code: None,
            unknown_system: None,
        },
        Some(code),
        None,
        None,
        None,
        None,
        RequestPath::Coding,
    )
}

/// `check-system-version` on `CodeSystem/$validate-code`: the version the
/// code was validated in is checked against the pattern, as on the ValueSet
/// path. The parameter chooses nothing, so this runs on the built answer and
/// reads no storage. The issue points at the version element only when the
/// caller named a version.
fn check_code_system_version(
    params: &[Value],
    response: &mut Value,
    system: &str,
    caller_named_version: bool,
    request_path: RequestPath,
) {
    let checks = collect_canonical_params(params, "check-system-version");
    let Some(pattern) = find_pin_for_system(&checks, system) else {
        return;
    };
    let Some(used) = extract_response_version(response) else {
        return;
    };
    if !version_satisfies_wildcard(&used, pattern) {
        apply_check_version_failure(
            response,
            system,
            &used,
            pattern,
            request_path,
            caller_named_version,
        );
    }
}

/// Find the first `(system, version_pattern)` pair matching `target_system`
/// in a list collected via [`collect_canonical_params`].
fn find_pin_for_system<'a>(pins: &'a [(String, String)], target_system: &str) -> Option<&'a str> {
    pins.iter()
        .find(|(s, _)| s == target_system)
        .map(|(_, v)| v.as_str())
}

/// Strip VS-pin-mismatch issues from a backend response when a
/// `force-system-version` parameter overrode the version selection. The
/// backend's mismatch detector looks at the request's version vs the VS
/// compose pin; when the operations layer has *forced* a different version
/// for that system (potentially making the VS pin moot), the resulting
/// mismatch issue is incorrect. Removes `VALUESET_VALUE_MISMATCH` and the
/// paired `UNKNOWN_CODESYSTEM_VERSION` issues, flips `result` back to true
/// (when the only barriers were those), clears `cs_version` echo to the
/// forced value, and clears `caused_by_unknown_system`. Also attempts to
/// repopulate `resp.display` from the forced version when possible (the
/// expansion may have been computed against a different version).
async fn suppress_forced_version_mismatch<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    resp: &mut crate::types::ValidateCodeResponse,
    system_url: &str,
    code: &str,
    forced_version: &str,
) {
    let had_mismatch = resp
        .issues
        .iter()
        .any(|i| i.message_id.as_deref() == Some("VALUESET_VALUE_MISMATCH"));
    if !had_mismatch {
        return;
    }
    resp.issues.retain(|i| {
        let mid = i.message_id.as_deref();
        !matches!(
            mid,
            Some("VALUESET_VALUE_MISMATCH") | Some("UNKNOWN_CODESYSTEM_VERSION")
        )
    });
    resp.caused_by_unknown_system = None;
    // If no error-severity issues remain, treat the validation as a pass.
    let any_error = resp.issues.iter().any(|i| i.severity == "error");
    if !any_error {
        resp.result = true;
        resp.message = None;
        resp.cs_version = Some(forced_version.to_string());
        // Look up the display at the forced version via a CodeSystem-level
        // validate-code (cheaper than a generic $lookup) so the response
        // reflects the canonical display for the forced version, not the
        // expansion's chosen version.
        let cs_req = ValidateCodeRequest {
            selected_value_set_id: None,
            url: None,
            value_set_version: None,
            system: Some(system_url.to_string()),
            code: code.to_string(),
            version: Some(forced_version.to_string()),
            display: None,
            date: None,
            include_abstract: None,
            input_form: None,
            lenient_display_validation: None,
            default_value_set_versions: std::collections::HashMap::new(),
            use_supplements: Vec::new(),
        };
        if let Ok(cs_resp) = CodeSystemOperations::validate_code(backend, ctx, cs_req).await {
            if cs_resp.result {
                if let Some(d) = cs_resp.display {
                    resp.display = Some(d);
                }
            }
        }
    }
}

/// Strip a `Some(None)` (versionless include) `VALUESET_VALUE_MISMATCH` from
/// a backend response when a `system-version` (DEFAULT) parameter applied for
/// the system. The default *is* the effective VS version when the include is
/// versionless, so the backend's mismatch detector — which compares the
/// caller's version against the latest stored CS version — produces a
/// spurious error.
///
/// Mutates `resp` in-place: removes the mismatch issue, clears
/// `caused_by_unknown_system`, restores `cs_version` to the default-applied
/// version, and re-runs a CodeSystem-level validate at that version to
/// repopulate `display`. When all errors are gone, flips `result=true`.
async fn suppress_default_versionless_mismatch<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    resp: &mut crate::types::ValidateCodeResponse,
    system_url: &str,
    code: &str,
    default_version: &str,
) {
    let had_mismatch = resp
        .issues
        .iter()
        .any(|i| i.message_id.as_deref() == Some("VALUESET_VALUE_MISMATCH"));
    if !had_mismatch {
        return;
    }
    resp.issues
        .retain(|i| i.message_id.as_deref() != Some("VALUESET_VALUE_MISMATCH"));
    let any_error = resp.issues.iter().any(|i| i.severity == "error");
    if !any_error {
        resp.result = true;
        resp.message = None;
        resp.cs_version = Some(default_version.to_string());
        resp.caused_by_unknown_system = None;
        let cs_req = ValidateCodeRequest {
            selected_value_set_id: None,
            url: None,
            value_set_version: None,
            system: Some(system_url.to_string()),
            code: code.to_string(),
            version: Some(default_version.to_string()),
            display: None,
            date: None,
            include_abstract: None,
            input_form: None,
            lenient_display_validation: None,
            default_value_set_versions: std::collections::HashMap::new(),
            use_supplements: Vec::new(),
        };
        if let Ok(cs_resp) = CodeSystemOperations::validate_code(backend, ctx, cs_req).await {
            if cs_resp.result {
                if let Some(d) = cs_resp.display {
                    resp.display = Some(d);
                }
            }
        }
    }
}

/// Transform the backend's `VALUESET_VALUE_MISMATCH` (and the warning-severity
/// `VALUESET_VALUE_MISMATCH_DEFAULT`) into the IG-mandated
/// `VALUESET_VALUE_MISMATCH_CHANGED` (severity=error) when:
///
/// 1. The VS include for `system_url` is versionless,
/// 2. A `system-version` (DEFAULT) pin applied for that system, and
/// 3. The caller supplied an explicit version that disagrees with the default.
///
/// The IG fixtures (`code-vbb-vsnn-default`, `coding-vbb-vsnn-default`,
/// `codeableconcept-vbb-vsnn-default`) expect the response to reflect the
/// default-applied version (`<default>`) on the top-level `version` echo, with
/// the mismatch text reading "...version 'X' resulting from the version '<orig>'
/// in the ValueSet include is different to the one in the value ('<orig>')"
/// rather than the legacy "...for the versionless include..." form.
///
/// Mutates `resp` in-place. Does nothing when no mismatch issue is present
/// (e.g. when the caller's version equals the default — the base
/// `suppress_default_versionless_mismatch` helper already handles that case).
#[allow(clippy::too_many_arguments)]
async fn transform_default_versionless_mismatch_to_changed<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    resp: &mut crate::types::ValidateCodeResponse,
    system_url: &str,
    code: &str,
    default_version: &str,
    original_version: &str,
    text_version: &str,
) {
    // Find any backend-emitted mismatch issue (error or warning variant).
    let mismatch_idx = resp.issues.iter().position(|i| {
        matches!(
            i.message_id.as_deref(),
            Some("VALUESET_VALUE_MISMATCH") | Some("VALUESET_VALUE_MISMATCH_DEFAULT")
        )
    });
    let Some(idx) = mismatch_idx else {
        return;
    };
    // Replace the issue with the IG-canonical CHANGED form. The text format:
    //   "The code system '<sys>' version '<resolved_or_pattern>' resulting
    //    from the version '<vs_include_version>' in the ValueSet include is
    //    different to the one in the value ('<caller_version>')"
    //
    // - `text_version` is the resolved CS version for system-version=...|1.0.0
    //   pins (matches the resolved row), and the wildcard pattern itself for
    //   check-system-version=...|1.0.x pins (the pattern is preserved in the
    //   IG fixtures' text even though the matched CS row is 1.0.0).
    // - The "resulting from the version 'X' in the ValueSet include" piece
    //   names the include's pinned version. The caller of this helper only
    //   reaches this branch when the include is *versionless*, so X is `""`.
    // - The trailing `('Y')` is the caller's actual version.
    let new_text = format!(
        "The code system '{system_url}' version '{text_version}' resulting from the version '' in the ValueSet include is different to the one in the value ('{original_version}')"
    );
    let original_loc = resp.issues[idx].location.clone();
    let original_expr = resp.issues[idx].expression.clone();
    resp.issues[idx] = crate::types::ValidationIssue {
        severity: "error".into(),
        fhir_code: "invalid".into(),
        tx_code: "vs-invalid".into(),
        text: new_text,
        expression: original_expr,
        location: original_loc,
        message_id: Some("VALUESET_VALUE_MISMATCH_CHANGED".into()),
    };
    // The backend echoed the *latest* CS version on this failure path. The
    // IG fixtures expect the default-applied version instead, so we override
    // the response's cs_version + re-resolve the display at that version.
    resp.cs_version = Some(default_version.to_string());
    let cs_req = ValidateCodeRequest {
        selected_value_set_id: None,
        url: None,
        value_set_version: None,
        system: Some(system_url.to_string()),
        code: code.to_string(),
        version: Some(default_version.to_string()),
        display: None,
        date: None,
        include_abstract: None,
        input_form: None,
        lenient_display_validation: None,
        default_value_set_versions: std::collections::HashMap::new(),
        use_supplements: Vec::new(),
    };
    if let Ok(cs_resp) = CodeSystemOperations::validate_code(backend, ctx, cs_req).await {
        if cs_resp.result {
            if let Some(d) = cs_resp.display {
                resp.display = Some(d);
            }
        }
    }
    // Recompute the response message from the (possibly transformed) issue
    // texts so the top-level `message` reflects the new wording.
    let mut texts: Vec<&str> = resp
        .issues
        .iter()
        .filter(|i| i.severity == "error")
        .map(|i| i.text.as_str())
        .collect();
    texts.sort_unstable();
    if !texts.is_empty() {
        resp.message = Some(texts.join("; "));
    }
}

/// Override the response's echoed `cs_version` (and re-resolve `display`) to
/// the default-applied version when:
///
/// 1. A `system-version` (DEFAULT) pin applied for `system_url`,
/// 2. The backend emitted `UNKNOWN_CODESYSTEM_VERSION` because the VS-include
///    pinned a non-existent version, and
/// 3. The default version exists in the stored CS rows.
///
/// The IG `code-vnn-vs1wb-default` / `coding-vnn-vs1wb-default` fixtures
/// expect the response to echo the default-applied version (1.0.0) on the
/// top-level `version` parameter rather than the latest stored CS version
/// (1.2.0) — the default takes effect even though the include pin itself is
/// invalid. Mutates `resp` in-place; no-op when no UNKNOWN issue is present
/// or the existing echo already matches the default.
async fn apply_default_to_unknown_version_echo<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    resp: &mut crate::types::ValidateCodeResponse,
    system_url: &str,
    code: &str,
    default_version: &str,
) {
    let has_unknown = resp
        .issues
        .iter()
        .any(|i| i.message_id.as_deref() == Some("UNKNOWN_CODESYSTEM_VERSION"));
    if !has_unknown {
        return;
    }
    if resp.cs_version.as_deref() == Some(default_version) {
        return;
    }
    resp.cs_version = Some(default_version.to_string());
    let cs_req = ValidateCodeRequest {
        selected_value_set_id: None,
        url: None,
        value_set_version: None,
        system: Some(system_url.to_string()),
        code: code.to_string(),
        version: Some(default_version.to_string()),
        display: None,
        date: None,
        include_abstract: None,
        input_form: None,
        lenient_display_validation: None,
        default_value_set_versions: std::collections::HashMap::new(),
        use_supplements: Vec::new(),
    };
    if let Ok(cs_resp) = CodeSystemOperations::validate_code(backend, ctx, cs_req).await {
        if cs_resp.result {
            if let Some(d) = cs_resp.display {
                resp.display = Some(d);
            }
        }
    }
}

/// Look up all stored `CodeSystem.version` strings for `system_url` (sorted
/// ascending). Used by the force-caller-version-unknown helper to (a) decide
/// whether the caller's version is actually unknown and (b) format the
/// "Valid versions: …" suffix in the UNKNOWN_CODESYSTEM_VERSION message.
async fn cs_stored_versions<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    system_url: &str,
) -> Vec<String> {
    let hits = match CodeSystemOperations::search(
        backend,
        ctx,
        crate::types::ResourceSearchQuery {
            url: Some(system_url.to_string()),
            count: Some(50),
            ..Default::default()
        },
    )
    .await
    {
        Ok(h) => h,
        Err(_) => return vec![],
    };
    let mut versions: Vec<String> = hits
        .iter()
        .filter_map(|cs| {
            cs.get("version")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .collect();
    versions.sort();
    versions
}

/// Format "X", "X or Y", or "X, Y or Z" — mirrors the SQLite backend's
/// `format_valid_versions_msg` so the operations-layer-emitted UNKNOWN
/// message text matches the IG fixtures verbatim.
fn format_valid_versions_msg_op(versions: &[String]) -> String {
    match versions {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} or {second}"),
        _ => {
            let (last, rest) = versions.split_last().unwrap();
            format!("{} or {}", rest.join(", "), last)
        }
    }
}

/// Inject the IG-required `VALUESET_VALUE_MISMATCH_CHANGED` +
/// `UNKNOWN_CODESYSTEM_VERSION` failure pair when a `force-system-version`
/// pin has overridden the caller's *unknown* version.
///
/// Triggered by the operations-layer caller when:
/// 1. A `force-system-version` pin applies for `system_url`,
/// 2. The caller supplied an explicit version (`original_version`),
/// 3. That version does NOT satisfy the force pattern, and
/// 4. That version is NOT a stored CodeSystem version.
///
/// Without this transformation the response would (incorrectly) report
/// success — the upstream `req_version` is rewritten to the resolved force
/// version before the backend is invoked, so the backend never sees the
/// caller's unknown version.
///
/// IG fixtures driving this branch: `code/coding/codeableconcept-vbb-vs10-force`
/// and `…-vbb-vsnn-force` (see `tests/version/`). The mismatch text format is:
///
///   "The code system '<sys>' version '<force_pattern>' resulting from the
///    version '<vs_include_version_or_empty>' in the ValueSet include is
///    different to the one in the value ('<original_version>')"
///
/// Mutates `resp` in-place: appends issues, sets `result=false`, sets
/// `cs_version` to the resolved force version, sets
/// `caused_by_unknown_system=<sys>|<original_version>`, and recomputes
/// `message` from the new error texts.
#[allow(clippy::too_many_arguments)]
async fn apply_force_caller_version_unknown_failure<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    resp: &mut crate::types::ValidateCodeResponse,
    system_url: &str,
    original_version: &str,
    force_pattern: &str,
    vs_include_version: Option<&str>,
    resolved_force_version: &str,
    request_path: RequestPath,
) {
    // Don't double-apply when the failure shape is already present.
    if resp
        .issues
        .iter()
        .any(|i| i.message_id.as_deref() == Some("VALUESET_VALUE_MISMATCH_CHANGED"))
    {
        return;
    }

    let stored = cs_stored_versions(backend, ctx, system_url).await;
    if stored.iter().any(|v| v == original_version) {
        // Caller's version is actually known — fall back to the standard
        // suppression / mismatch detection path.
        return;
    }

    // Strip any pre-existing mismatch issues (we replace them with the
    // CHANGED + UNKNOWN pair). The base `suppress_forced_version_mismatch`
    // helper already removed VALUESET_VALUE_MISMATCH and
    // UNKNOWN_CODESYSTEM_VERSION when it ran, but defend against re-runs.
    resp.issues.retain(|i| {
        !matches!(
            i.message_id.as_deref(),
            Some("VALUESET_VALUE_MISMATCH")
                | Some("VALUESET_VALUE_MISMATCH_DEFAULT")
                | Some("UNKNOWN_CODESYSTEM_VERSION")
        )
    });

    let (version_loc, system_loc) = match request_path {
        RequestPath::BareCode => ("version", "system"),
        RequestPath::CodeableConcept => (
            "CodeableConcept.coding[0].version",
            "CodeableConcept.coding[0].system",
        ),
        RequestPath::Coding => ("Coding.version", "Coding.system"),
    };

    let inc_ver_text = vs_include_version.unwrap_or("");
    let mismatch_text = format!(
        "The code system '{system_url}' version '{force_pattern}' resulting from the version '{inc_ver_text}' in the ValueSet include is different to the one in the value ('{original_version}')"
    );
    let valid_str = format_valid_versions_msg_op(&stored);
    let unknown_text = format!(
        "A definition for CodeSystem '{system_url}' version '{original_version}' could not be found, so the code cannot be validated. Valid versions: {valid_str}"
    );

    resp.issues.push(crate::types::ValidationIssue {
        severity: "error".into(),
        fhir_code: "invalid".into(),
        tx_code: "vs-invalid".into(),
        text: mismatch_text.clone(),
        expression: Some(version_loc.into()),
        location: Some(version_loc.into()),
        message_id: Some("VALUESET_VALUE_MISMATCH_CHANGED".into()),
    });
    resp.issues.push(crate::types::ValidationIssue {
        severity: "error".into(),
        fhir_code: "not-found".into(),
        tx_code: "not-found".into(),
        text: unknown_text.clone(),
        expression: Some(system_loc.into()),
        location: Some(system_loc.into()),
        message_id: Some("UNKNOWN_CODESYSTEM_VERSION".into()),
    });

    resp.result = false;
    resp.cs_version = Some(resolved_force_version.to_string());
    resp.caused_by_unknown_system = Some(format!("{system_url}|{original_version}"));

    // Order matches the IG fixtures: UNKNOWN first, then MISMATCH.
    resp.message = Some(format!("{unknown_text}; {mismatch_text}"));
}

/// Pull the `version` valueString out of an already-built validate-code
/// response (FHIR Parameters resource). Used as a fallback when the backend
/// did not populate `resp.cs_version` directly.
fn extract_response_version(response: &Value) -> Option<String> {
    response
        .get("parameter")
        .and_then(|v| v.as_array())?
        .iter()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("version"))
        .and_then(|p| p.get("valueString").and_then(|v| v.as_str()))
        .map(str::to_string)
}

/// Append the IG-mandated VALUESET_VERSION_CHECK error issue to a built
/// validate-code response when the resolved CS version doesn't satisfy the
/// `check-system-version` pattern. Mutates `response` in-place: appends an
/// issue to the OperationOutcome (creating it if absent), flips `result` to
/// false, sets `message`, and adjusts the displayed `version` echo when
/// needed. The location/expression varies with the request shape.
fn apply_check_version_failure(
    response: &mut Value,
    system_url: &str,
    resolved_version: &str,
    pattern: &str,
    request_path: RequestPath,
    located: bool,
) {
    let location = match request_path {
        RequestPath::BareCode => "version",
        RequestPath::CodeableConcept => "CodeableConcept.coding[0].version",
        RequestPath::Coding => "Coding.version",
    };
    let text = format!(
        "The version '{resolved_version}' is not allowed for system '{system_url}': required \
         to be '{pattern}' by a version-check parameter"
    );
    let mut issue = json!({
        "extension": [{
            "url": "http://hl7.org/fhir/StructureDefinition/operationoutcome-message-id",
            "valueString": "VALUESET_VERSION_CHECK"
        }],
        "severity": "error",
        "code": "exception",
        "details": {
            "coding": [{
                "system": "http://hl7.org/fhir/tools/CodeSystem/tx-issue-type",
                "code": "version-error"
            }],
            "text": text,
        },
    });
    if located {
        issue["location"] = json!([location]);
        issue["expression"] = json!([location]);
    }

    let params = match response.get_mut("parameter").and_then(|v| v.as_array_mut()) {
        Some(a) => a,
        None => return,
    };

    // Locate (or create) the `issues` parameter and push our new issue.
    let mut found_issues = false;
    for p in params.iter_mut() {
        if p.get("name").and_then(|v| v.as_str()) == Some("issues") {
            if let Some(oo) = p.get_mut("resource") {
                if let Some(arr) = oo.get_mut("issue").and_then(|v| v.as_array_mut()) {
                    arr.push(issue.clone());
                } else {
                    oo["issue"] = json!([issue.clone()]);
                }
                found_issues = true;
                break;
            }
        }
    }
    if !found_issues {
        params.push(json!({
            "name": "issues",
            "resource": {
                "resourceType": "OperationOutcome",
                "issue": [issue],
            }
        }));
    }

    // Recompose the top-level `message` string from ALL error-severity issue
    // texts in the OperationOutcome (sorted alphabetically, joined with `; `),
    // matching the convention used in `build_validate_response` so the message
    // includes both the new VALUESET_VERSION_CHECK text AND any pre-existing
    // VALUESET_VALUE_MISMATCH / UNKNOWN_CODESYSTEM_VERSION texts. The IG
    // fixtures (e.g. code-v10-vs20-check, code-v10-vsnn-check) expect the
    // mismatch and version-check messages joined together when both are
    // present.
    let combined_message: String = {
        let mut texts: Vec<String> = Vec::new();
        for p in params.iter() {
            if p.get("name").and_then(|v| v.as_str()) != Some("issues") {
                continue;
            }
            let issues = match p
                .get("resource")
                .and_then(|r| r.get("issue"))
                .and_then(|v| v.as_array())
            {
                Some(a) => a,
                None => continue,
            };
            for iss in issues {
                let sev = iss.get("severity").and_then(|v| v.as_str()).unwrap_or("");
                if sev != "error" {
                    continue;
                }
                if let Some(t) = iss
                    .get("details")
                    .and_then(|d| d.get("text"))
                    .and_then(|v| v.as_str())
                {
                    texts.push(t.to_string());
                }
            }
        }
        texts.sort();
        texts.join("; ")
    };
    let final_message = if combined_message.is_empty() {
        text.clone()
    } else {
        combined_message
    };

    // Flip `result` to false and set/replace `message` with the recomposed
    // text (which includes the version-check error plus any prior errors).
    for p in params.iter_mut() {
        match p.get("name").and_then(|v| v.as_str()) {
            Some("result") => {
                if let Some(obj) = p.as_object_mut() {
                    obj.insert("valueBoolean".into(), Value::Bool(false));
                }
            }
            Some("message") => {
                if let Some(obj) = p.as_object_mut() {
                    obj.insert("valueString".into(), Value::String(final_message.clone()));
                }
            }
            _ => {}
        }
    }
    // If `message` was absent, append it just after `issues`.
    let has_message = params
        .iter()
        .any(|p| p.get("name").and_then(|v| v.as_str()) == Some("message"));
    if !has_message {
        // Insert message right before `result` to preserve spec ordering.
        let result_idx = params
            .iter()
            .position(|p| p.get("name").and_then(|v| v.as_str()) == Some("result"));
        let entry = json!({"name": "message", "valueString": final_message});
        match result_idx {
            Some(i) => params.insert(i, entry),
            None => params.push(entry),
        }
    }
}

/// Inspect the compose.include[*].valueSet entries of the named ValueSet and
/// return the first canonical URL that does not resolve to a stored
/// ValueSet (after stripping any `|version` suffix). Returns `None` when the
/// VS isn't found, has no compose.include, has no valueSet imports, or every
/// import resolves successfully.
///
/// The IG `validation/simple-*-bad-import` fixtures expect a single
/// `not-found / Unable_to_resolve_value_Set_` issue when an import cannot
/// be resolved — this helper drives the early-exit detection in
/// `process_vs_validate_code`.
/// Inline-VS variant of [`detect_bad_vs_import`]. Takes the VS body directly
/// (typically a tx-resource shadow) and walks its `compose.include[].valueSet[]`
/// looking for unresolvable imports. An import is unresolvable when:
///   1. The URL doesn't exist in the backend store, AND
///   2. The URL isn't supplied as another `tx-resource` ValueSet in the request.
///
/// Returns the first unresolvable URL (formatted with `|version` when a pin is
/// in effect) so the operations layer can emit the IG-spec
/// `Unable_to_resolve_value_Set_` issue. Mirrors the detection logic of
/// [`detect_bad_vs_import`] but skips the initial backend lookup of the main
/// VS — the caller already has its body in hand.
async fn detect_bad_vs_import_inline<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    vs_body: &Value,
    tx_resources: &[Value],
    default_vs_versions: &std::collections::HashMap<String, String>,
) -> Option<String> {
    let includes = vs_body
        .get("compose")
        .and_then(|c| c.get("include"))
        .and_then(|v| v.as_array())?;
    let tx_value_sets = TxValueSets::new(tx_resources);
    let mut checked: HashSet<&str> = HashSet::new();
    for inc in includes {
        let imports = match inc.get("valueSet").and_then(|v| v.as_array()) {
            Some(a) => a,
            None => continue,
        };
        for imp in imports {
            let canonical = match imp.as_str() {
                Some(s) => s,
                None => continue,
            };
            // `#fragment` refs are contained-VS — they're resolved against the
            // VS's own `contained[]` array, not via search. Skip them.
            if canonical.starts_with('#') || !checked.insert(canonical) {
                continue;
            }
            let (bare_url, ver) = match canonical.split_once('|') {
                Some((u, v)) => (u, Some(v.to_string())),
                None => (canonical, None),
            };
            let (lookup_ver, reported) = match (ver, default_vs_versions.get(bare_url)) {
                (Some(v), _) => {
                    let r = format!("{bare_url}|{v}");
                    (Some(v), r)
                }
                (None, Some(default_v)) => {
                    let r = format!("{bare_url}|{default_v}");
                    (Some(default_v.clone()), r)
                }
                (None, None) => (None, bare_url.to_string()),
            };
            let in_backend = crate::traits::ValueSetOperations::search(
                backend,
                ctx,
                crate::types::ResourceSearchQuery {
                    url: Some(bare_url.to_string()),
                    version: lookup_ver.clone(),
                    count: Some(1),
                    ..Default::default()
                },
            )
            .await
            .map(|hs| !hs.is_empty())
            .unwrap_or(false);
            if in_backend {
                continue;
            }
            if tx_value_sets.get(bare_url, lookup_ver.as_deref()).is_none() {
                return Some(reported);
            }
        }
    }
    None
}

/// Reuse the selected instance for metadata checks as well as membership.
/// Canonical searches keep their existing version ordering and pagination.
async fn search_validation_value_set<B: TerminologyBackend>(
    instance: Option<&Value>,
    backend: &B,
    ctx: &TenantContext,
    query: crate::types::ResourceSearchQuery,
) -> Result<Vec<Value>, HtsError> {
    if let Some(resource) = instance {
        Ok(vec![resource.clone()])
    } else {
        ValueSetOperations::search(backend, ctx, query).await
    }
}

/// The ValueSet a `ValueSet/$validate-code` call names: the instance of an
/// instance-level call, else the stored row for `url` (at `vs_version`, or
/// the highest version when none is given — the row the backend validates
/// against).
async fn load_source_value_set<B: TerminologyBackend>(
    instance: Option<&Value>,
    backend: &B,
    ctx: &TenantContext,
    url: &str,
    vs_version: Option<&str>,
) -> Option<Value> {
    let mut hits = search_validation_value_set(
        instance,
        backend,
        ctx,
        crate::types::ResourceSearchQuery {
            url: Some(url.to_string()),
            version: vs_version.map(str::to_string),
            count: Some(20),
            ..Default::default()
        },
    )
    .await
    .ok()?;
    if vs_version.is_some() {
        hits.into_iter().next()
    } else {
        hits.sort_by(|a, b| {
            let av = a.get("version").and_then(|v| v.as_str()).unwrap_or("");
            let bv = b.get("version").and_then(|v| v.as_str()).unwrap_or("");
            av.cmp(bv)
        });
        hits.pop()
    }
}

/// The version named by the `UNKNOWN_CODESYSTEM_VERSION` issue of a built
/// response, read from its `x-caused-by-unknown-system` canonical.
fn unknown_version_in_response(response: &Value) -> Option<String> {
    let params = response.get("parameter")?.as_array()?;
    let has_issue = params.iter().any(|p| {
        p.get("name").and_then(Value::as_str) == Some("issues")
            && p.get("resource")
                .and_then(|r| r.get("issue"))
                .and_then(Value::as_array)
                .is_some_and(|issues| {
                    issues
                        .iter()
                        .any(|issue| issue_message_id(issue) == Some("UNKNOWN_CODESYSTEM_VERSION"))
                })
    });
    if !has_issue {
        return None;
    }
    params
        .iter()
        .find(|p| p.get("name").and_then(Value::as_str) == Some("x-caused-by-unknown-system"))
        .and_then(|p| p.get("valueCanonical").and_then(Value::as_str))
        .and_then(|canonical| canonical.split_once('|'))
        .map(|(_, version)| version.to_string())
}

/// The `operationoutcome-message-id` of an OperationOutcome issue.
fn issue_message_id(issue: &Value) -> Option<&str> {
    issue
        .get("extension")
        .and_then(Value::as_array)?
        .iter()
        .find(|ext| {
            ext.get("url").and_then(Value::as_str)
                == Some("http://hl7.org/fhir/StructureDefinition/operationoutcome-message-id")
        })
        .and_then(|ext| ext.get("valueString").and_then(Value::as_str))
}

/// What a `ValueSet/$validate-code` call knows when it finishes the version
/// part of its answer.
struct VersionReport<'a, B: TerminologyBackend> {
    backend: &'a B,
    ctx: &'a TenantContext,
    instance: Option<&'a Value>,
    url: &'a str,
    vs_version: Option<&'a str>,
    /// The ValueSet, when the call already loaded it.
    source_vs: Option<&'a Value>,
    check_pins: &'a [(String, String)],
}

impl<B: TerminologyBackend> VersionReport<'_, B> {
    /// Finish the version part of a built answer for one code of `system`.
    ///
    /// - A value set that pins a version of `system` nobody has loaded was
    ///   not validated against any version, so the answer names none: the
    ///   `version` parameter is dropped. (An unknown version the caller sent
    ///   is different: the value set's own version was used and is named.)
    /// - `check-system-version` then checks the version that was used and
    ///   never chooses it. A version that does not match is an error,
    ///   `VALUESET_VERSION_CHECK`, next to whatever the answer already
    ///   reports. It points at the code's version element when the caller or
    ///   the value set named a version, and at nothing when the version is
    ///   only the server's default.
    async fn finish(
        &self,
        response: &mut Value,
        system: &str,
        resolved_version: Option<String>,
        caller_version: Option<&str>,
        request_path: RequestPath,
    ) {
        let unknown = unknown_version_in_response(response);
        let caller_named_unknown = unknown.is_some() && unknown.as_deref() == caller_version;
        let pin_unknown = unknown.is_some() && !caller_named_unknown;
        let used = resolved_version.or_else(|| extract_response_version(response));
        if pin_unknown {
            if let Some(params) = response.get_mut("parameter").and_then(Value::as_array_mut) {
                params.retain(|p| p.get("name").and_then(Value::as_str) != Some("version"));
            }
            return;
        }
        let Some(pattern) = find_pin_for_system(self.check_pins, system) else {
            return;
        };
        let Some(used) = used else {
            return;
        };
        if version_satisfies_wildcard(&used, pattern) {
            return;
        }
        let located = (caller_version.is_some() && !caller_named_unknown) || {
            let loaded;
            let vs = match self.source_vs {
                Some(vs) => Some(vs),
                None => {
                    loaded = load_source_value_set(
                        self.instance,
                        self.backend,
                        self.ctx,
                        self.url,
                        self.vs_version,
                    )
                    .await;
                    loaded.as_ref()
                }
            };
            vs.and_then(|vs| vs_include_pin_for_system(vs, system))
                .flatten()
                .is_some()
        };
        apply_check_version_failure(response, system, &used, pattern, request_path, located);
    }
}

async fn detect_bad_vs_import<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    vs_url: &str,
    vs_version: Option<&str>,
    instance: Option<&Value>,
    default_vs_versions: &std::collections::HashMap<String, String>,
) -> Option<String> {
    let mut hits = search_validation_value_set(
        instance,
        backend,
        ctx,
        crate::types::ResourceSearchQuery {
            url: Some(vs_url.to_string()),
            version: vs_version.map(str::to_string),
            count: Some(1),
            ..Default::default()
        },
    )
    .await
    .ok()?;
    let vs = hits.pop()?;
    let includes = vs
        .get("compose")
        .and_then(|c| c.get("include"))
        .and_then(|v| v.as_array())?;
    for inc in includes {
        let imports = match inc.get("valueSet").and_then(|v| v.as_array()) {
            Some(a) => a,
            None => continue,
        };
        for imp in imports {
            let canonical = match imp.as_str() {
                Some(s) => s,
                None => continue,
            };
            let (bare_url, ver) = match canonical.split_once('|') {
                Some((u, v)) => (u, Some(v.to_string())),
                None => (canonical, None),
            };
            // Apply a `default-valueset-version` pin when the import does
            // not carry an explicit `|version`. The IG
            // `valueset-version/coding-indirect-zero-pinned-wrong` fixture
            // pins a non-existent version on a versionless import and the
            // failure text must name the pinned `<url>|<version>`.
            let (lookup_ver, reported) = match (ver, default_vs_versions.get(bare_url)) {
                (Some(v), _) => {
                    let r = format!("{bare_url}|{v}");
                    (Some(v), r)
                }
                (None, Some(default_v)) => {
                    let r = format!("{bare_url}|{default_v}");
                    (Some(default_v.clone()), r)
                }
                (None, None) => (None, bare_url.to_string()),
            };
            let exists = ValueSetOperations::search(
                backend,
                ctx,
                crate::types::ResourceSearchQuery {
                    url: Some(bare_url.to_string()),
                    version: lookup_ver,
                    count: Some(1),
                    ..Default::default()
                },
            )
            .await
            .map(|hs| !hs.is_empty())
            .unwrap_or(false);
            if !exists {
                return Some(reported);
            }
        }
    }
    None
}

/// Inspect the supplements the named ValueSet asks for (`valueset-supplement`
/// extensions, `useSupplement` expansion parameters on its compose) and verify
/// every referenced supplement CodeSystem is loaded. Returns the resolved
/// [`SupplementInfo`] list on success so callers can auto-apply the supplements
/// (matches the IG `extensions/validate-coding-good-supplement` fixtures —
/// the supplement's designations rescue display mismatches and the
/// `valueset-deprecated` concept extension surfaces as a warning). Returns
/// `Err(NotFound)` when any referenced supplement CS is missing — matches
/// `extensions/validate-*-bad-supplement` 4xx fixtures.
async fn enforce_vs_supplement_extensions<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    vs_url: &str,
    vs_version: Option<&str>,
    instance: Option<&Value>,
    tx_value_set: &(dyn for<'u> Fn(&'u str, Option<&'u str>) -> Option<Value> + Sync),
    default_value_set_versions: &HashMap<String, String>,
) -> Result<Vec<SupplementInfo>, HtsError> {
    let mut hits = match search_validation_value_set(
        instance,
        backend,
        ctx,
        crate::types::ResourceSearchQuery {
            url: Some(vs_url.to_string()),
            version: vs_version.map(str::to_string),
            count: Some(1),
            ..Default::default()
        },
    )
    .await
    {
        Ok(h) => h,
        Err(_) => return Ok(Vec::new()),
    };
    let vs = match hits.pop() {
        Some(v) => v,
        None => return Ok(Vec::new()),
    };
    let mut out: Vec<SupplementInfo> = Vec::new();
    for raw in super::supplements::asked_for_by_value_set(&vs) {
        let bare = raw.split('|').next().unwrap_or(&raw);
        match backend.supplement_target(ctx, bare).await? {
            Some(info) => {
                info.usable()?;
                out.push(info)
            }
            None => {
                return Err(HtsError::NotFound(format!(
                    "Required supplement not found: {bare}"
                )));
            }
        }
    }
    // And those the value sets it imports ask for, where they apply to every
    // code of the supplemented code system that the value set has.
    for info in super::supplements::asked_for_through_imports(
        backend,
        ctx,
        &vs,
        tx_value_set,
        default_value_set_versions,
    )
    .await?
    {
        if !out
            .iter()
            .any(|have| have.supplement_canonical == info.supplement_canonical)
        {
            info.usable()?;
            out.push(info);
        }
    }
    Ok(out)
}

/// An inline ValueSet to validate codes against. `$batch-validate-code` uses
/// one for all its items, so the ValueSet is expanded once.
pub(crate) struct InlineValueSet {
    resource: Value,
    /// Set when the ValueSet is the BCP-13 one, which is not expanded.
    mimetypes_url: Option<String>,
    /// The `tx-resource`s of the request, which the imports of the value set
    /// may name. They decide whether its compose can be used.
    tx_resources: Vec<Value>,
    /// The `default-valueset-version` pins of the request.
    default_value_set_versions: Vec<(String, String)>,
    /// The supplements the request asks for (`useSupplement`): compose
    /// filters read their property values.
    use_supplements: Vec<String>,
    expansion: tokio::sync::OnceCell<Result<InlineExpansion, HtsError>>,
}

/// The codes of an [`InlineValueSet`].
struct InlineExpansion {
    contains: Vec<ExpansionContains>,
    /// For each code, the systems that have it and the position in `contains`
    /// of the first entry of each, in order.
    by_code: HashMap<String, Vec<(String, usize)>>,
    /// Set when the codes are those of stored expansions (`ValueSet.expansion`)
    /// and not of the compose; see [`super::stored_expansion`].
    stored: Option<StoredPlan>,
}

impl InlineExpansion {
    /// The codes of the stored expansions `plan` answers from.
    fn from_stored(plan: StoredPlan) -> Self {
        let mut expansion = Self::new(plan.codes());
        expansion.stored = Some(plan);
        expansion
    }

    fn new(contains: Vec<ExpansionContains>) -> Self {
        let mut by_code: HashMap<String, Vec<(String, usize)>> = HashMap::new();
        for (index, entry) in contains.iter().enumerate() {
            let systems = by_code.entry(entry.code.clone()).or_default();
            if !systems.iter().any(|(system, _)| *system == entry.system) {
                systems.push((entry.system.clone(), index));
            }
        }
        Self {
            contains,
            by_code,
            stored: None,
        }
    }

    /// The first entry with `code`, in `system` when one is given.
    fn find(&self, system: Option<&str>, code: &str) -> Option<&ExpansionContains> {
        self.by_code
            .get(code)?
            .iter()
            .find(|(s, _)| system.is_none_or(|system| s == system))
            .map(|&(_, index)| &self.contains[index])
    }

    /// The entries whose code is `code` in another case (ASCII letters
    /// only), in `system` when one is given, one per code system and
    /// spelling. Only looked at for a code that [`Self::find`] did not find:
    /// it reads the whole expansion.
    fn other_spellings(&self, system: Option<&str>, code: &str) -> Vec<&ExpansionContains> {
        if !code.bytes().any(|b| b.is_ascii_alphabetic()) {
            return Vec::new();
        }
        let mut found: Vec<&ExpansionContains> = Vec::new();
        for entry in &self.contains {
            if entry.code != code
                && entry.code.eq_ignore_ascii_case(code)
                && system.is_none_or(|system| entry.system == system)
                && !found
                    .iter()
                    .any(|f| f.system == entry.system && f.code == entry.code)
            {
                found.push(entry);
            }
        }
        found
    }
}

impl InlineValueSet {
    pub(crate) fn new(resource: Value) -> Self {
        // Inline mimetypes ValueSet (from IG Publisher / core package): BCP-13
        // is unbounded — validate MIME syntax instead of expanding an empty
        // compose.
        let mimetypes_url = crate::bcp13::mimetypes_url_from_resource(&resource).or_else(|| {
            crate::bcp13::compose_is_bcp13_only(&resource)
                .then(|| crate::bcp13::MIMETYPES_VS_URL.to_string())
        });
        Self {
            resource,
            mimetypes_url,
            tx_resources: Vec::new(),
            default_value_set_versions: Vec::new(),
            use_supplements: Vec::new(),
            expansion: tokio::sync::OnceCell::new(),
        }
    }

    /// The value set `resource` of the request `params`: what the request
    /// supplies beside it (`tx-resource`, `default-valueset-version`) is
    /// what `$expand` of the same body resolves its imports with.
    pub(crate) fn for_request(resource: Value, params: &[Value]) -> Self {
        Self {
            tx_resources: super::params::collect_resource_params(params, "tx-resource"),
            default_value_set_versions: collect_canonical_params(
                params,
                "default-valueset-version",
            ),
            use_supplements: super::supplements::requested(params),
            ..Self::new(resource)
        }
    }

    /// A value set that `plan` answers from stored expansions.
    fn answered_from_stored(resource: Value, plan: StoredPlan) -> Self {
        let value_set = Self::new(resource);
        value_set
            .expansion
            .set(Ok(InlineExpansion::from_stored(plan)))
            .unwrap_or_else(|_| unreachable!("the cell was just created"));
        value_set
    }

    /// Name for messages. The inline VS is anonymous (no top-level `url`) in
    /// the IG fixtures — surface "(unidentified)" in `not-in-vs` text per the
    /// expected output.
    pub(crate) fn label(&self) -> &str {
        self.resource
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("(unidentified)")
    }

    /// Expand the inline VS via the backend, the first time only. The backend
    /// resolves `compose.include[].valueSet[]` references with the inline
    /// `contained[]` array as the first lookup tier, so `#vs1` resolves to the
    /// inline contained ValueSet.
    ///
    /// A refusal is kept: when the ValueSet is too costly, evaluating it again
    /// would read as many rows to be refused again. A failure of the server is
    /// not kept: the next code tries again.
    async fn expansion<B: TerminologyBackend>(
        &self,
        state: &AppState<B>,
        ctx: &TenantContext,
    ) -> Result<&InlineExpansion, HtsError> {
        self.expansion
            .get_or_try_init(|| async {
                // A value set whose compose cannot be used is answered from
                // the expansion it carries, not from an empty compose.
                let scope = super::stored_expansion::Scope::with_pins(
                    self.default_value_set_versions.clone(),
                    &self.tx_resources,
                );
                match StoredPlan::of(state.backend(), &self.resource, &scope).await {
                    Ok(Some(plan)) => return Ok(Ok(InlineExpansion::from_stored(plan))),
                    Ok(None) => {}
                    Err(
                        e @ (HtsError::StorageError(_) | HtsError::Internal(_) | HtsError::Busy(_)),
                    ) => return Err(e),
                    Err(e) => return Ok(Err(e)),
                }
                let request = crate::types::ExpandRequest {
                    url: None,
                    value_set_version: None,
                    selected_value_set_id: None,
                    value_set: Some(self.resource.clone()),
                    filter: None,
                    count: None,
                    offset: None,
                    active_only: false,
                    exclude_not_for_ui: false,
                    max_expansion_size: Some(state.max_expansion_size),
                    persisted_expansion_limit: Some(state.max_expansion_size),
                    date: None,
                    hierarchical: None,
                    hierarchical_explicit: false,
                    // The compose is expanded the way `$expand` of the same
                    // body expands it: an import the request supplies as a
                    // `tx-resource`, and the version a
                    // `default-valueset-version` pins, are used (#4182).
                    tx_resources: self.tx_resources.clone(),
                    force_system_versions: HashMap::new(),
                    system_version_defaults: HashMap::new(),
                    // The first pin of a URL holds, as in `$expand`.
                    default_value_set_versions: self.default_value_set_versions.iter().fold(
                        HashMap::new(),
                        |mut pins, (url, version)| {
                            pins.entry(url.clone()).or_insert_with(|| version.clone());
                            pins
                        },
                    ),
                    use_supplements: self.use_supplements.clone(),
                };
                match ValueSetOperations::expand(state.backend(), ctx, request).await {
                    Ok(response) => Ok(Ok(InlineExpansion::new(response.contains))),
                    Err(
                        e @ (HtsError::StorageError(_) | HtsError::Internal(_) | HtsError::Busy(_)),
                    ) => Err(e),
                    Err(e) => Ok(Err(super::expand::without_unknown_version_marker(e))),
                }
            })
            .await?
            .as_ref()
            .map_err(Clone::clone)
    }
}

/// `ValueSet/$validate-code` of `params` against `value_set`, for parameters
/// that name neither a `url` nor a `valueSet` of their own.
pub(crate) async fn process_vs_validate_code_against<B: TerminologyBackend>(
    state: &AppState<B>,
    params: &[Value],
    value_set: &InlineValueSet,
) -> Result<Value, HtsError> {
    super::params::ensure_codeable_concept_within_limit(params)?;
    super::params::ensure_value_set_scalar_params_within_limit(params)?;
    process_inline_vs_validate_code(state, params, value_set).await
}

/// `ValueSet/$validate-code` against an inline `valueSet` body.
///
/// Drives the IG `validation/validate-contained-{good,bad}` fixtures: the
/// caller supplies a `valueSet` resource whose `compose.include[].valueSet[]`
/// chain references a `#contained` ValueSet alongside an external canonical.
/// We expand the inline VS via the backend (which resolves `#contained` refs
/// from the inline body before falling back to the local store), then check
/// membership of the supplied code within the resulting expansion.
///
/// Display lookups for the "Display 1" / "inactive" / "version" echo
/// parameters delegate to the underlying CodeSystem via
/// `CodeSystemOperations::validate_code`.
/// The version part of `ValueSet/$validate-code` for one code of `system`
/// against a value set the request carries, by the rules of the path for a
/// stored value set (#4266).
#[derive(Default)]
struct InlineVersion {
    /// The version to validate the code in, when the request chooses one:
    /// `force-system-version`, else the version the code comes with, else
    /// `system-version` when the value set does not pin a version itself.
    used: Option<String>,
    /// What the version the code comes with, or the `system-version`
    /// default, says against the versions there are and the includes of the
    /// value set (`cs_version_mismatch`).
    conflict: Option<crate::backends::validate_answer::VersionConflict>,
    /// The conflict is about the `system-version` default, not a version the
    /// code comes with: the answer then names no version, as for a stored
    /// value set (`VersionReport::finish`).
    from_default: bool,
}

impl InlineVersion {
    /// `caller` is the version the code comes with (`Coding.version`, or
    /// `version` / `systemVersion` for a bare code); `locations` are the
    /// version and system elements the issues point at.
    async fn of<B: TerminologyBackend>(
        backend: &B,
        ctx: &TenantContext,
        params: &[Value],
        value_set: &Value,
        system: &str,
        caller: Option<&str>,
        (version_loc, system_loc): (&str, &str),
    ) -> Self {
        let resolve = |pattern: String| async move {
            resolve_cs_version_pattern(backend, ctx, system, &pattern)
                .await
                .unwrap_or(pattern)
        };
        let force = collect_canonical_params(params, "force-system-version");
        if let Some(pattern) = find_pin_for_system(&force, system) {
            return Self {
                used: Some(resolve(pattern.to_string()).await),
                ..Self::default()
            };
        }
        let defaults = collect_canonical_params(params, "system-version");
        // The value set's own pin is applied by its expansion; a default
        // applies only to an include that pins nothing.
        let default = find_pin_for_system(&defaults, system).filter(|_| {
            vs_include_pin_for_system(value_set, system)
                .flatten()
                .is_none()
        });
        let (asked, from_default) = match (caller, default) {
            (Some(version), _) => (Some(version.to_string()), false),
            (None, Some(pattern)) => (Some(resolve(pattern.to_string()).await), true),
            (None, None) => (None, false),
        };
        if let Some(version) = asked.as_deref() {
            let candidates = code_system_candidates(backend, ctx, system).await;
            let compose = value_set.get("compose").map(Value::to_string);
            let conflict = crate::backends::validate_answer::cs_version_mismatch(
                &candidates,
                system,
                version,
                compose.as_deref(),
                value_set.get("version").and_then(Value::as_str),
                version_loc,
                system_loc,
            );
            let used = conflict.is_none().then(|| {
                crate::backends::validate_answer::resolve_ver_against_candidates(
                    &candidates,
                    version,
                )
                .unwrap_or_else(|| version.to_string())
            });
            return Self {
                used,
                conflict,
                from_default,
            };
        }
        Self::default()
    }
}

/// The versions of `system` there are, stored and supplied with the request,
/// as the `(id, version)` rows `cs_version_mismatch` reads: the one an
/// unversioned reference means first.
async fn code_system_candidates<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    system: &str,
) -> Vec<(String, Option<String>)> {
    let default = CodeSystemOperations::code_system_version_for_url(backend, ctx, system)
        .await
        .ok()
        .flatten();
    let hits = CodeSystemOperations::search(
        backend,
        ctx,
        crate::types::ResourceSearchQuery {
            url: Some(system.to_string()),
            count: Some(256),
            ..Default::default()
        },
    )
    .await
    .unwrap_or_default();
    let mut versions: Vec<Option<String>> = Vec::new();
    if default.is_some() {
        versions.push(default);
    }
    for hit in &hits {
        let version = hit
            .get("version")
            .and_then(Value::as_str)
            .map(str::to_string);
        if !versions.contains(&version) {
            versions.push(version);
        }
    }
    versions
        .into_iter()
        .enumerate()
        .map(|(index, version)| (index.to_string(), version))
        .collect()
}

/// The version and system elements of a code's request form, for issues.
fn version_locations(req_path: RequestPath, cc_index: usize) -> (String, String) {
    match req_path {
        RequestPath::BareCode => ("version".into(), "system".into()),
        RequestPath::Coding => ("Coding.version".into(), "Coding.system".into()),
        RequestPath::CodeableConcept => {
            let coding = cc_coding_path(cc_index);
            (format!("{coding}.version"), format!("{coding}.system"))
        }
    }
}

async fn process_inline_vs_validate_code<B: TerminologyBackend>(
    state: &AppState<B>,
    params: &[Value],
    value_set: &InlineValueSet,
) -> Result<Value, HtsError> {
    let vs_resource = &value_set.resource;
    let ctx = TenantContext::system();

    // `lenient-display-validation` (R6): downgrade a display mismatch to a
    // warning with result=true (see `process_validate_code_inner`).
    let lenient_display_validation: bool = params
        .iter()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("lenient-display-validation"))
        .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool()))
        .unwrap_or(false);

    ensure_version_params_agree(params)?;
    // A Coding that was supplied with no code is a validation outcome.
    if let Some(value) = coding_without_code_response(params) {
        return Ok(value);
    }
    // So is one with no system: the code is not looked for by itself.
    if let Some((system, code, _, _)) = extract_coding_full(params, "coding") {
        if system.is_empty() {
            return Ok(coding_without_system_response(&code, value_set.label()));
        }
    }

    // Extract the input coding/code (priority: coding → code → codeableConcept).
    // For CodeableConcept, try each coding first-to-last (IG "first match wins").
    let cc_value = find_codeable_concept_param(params);
    // The version each attempt comes with, and its place in the
    // CodeableConcept, in the order of `coding_attempts` (#4266).
    let mut attempt_versions: Vec<(Option<String>, usize)> = Vec::new();
    let coding_attempts: Vec<(Option<String>, String, Option<String>, RequestPath)> =
        if let Some((sys, cd, disp, ver)) = extract_coding_full(params, "coding") {
            let sys_opt = if sys.is_empty() { None } else { Some(sys) };
            attempt_versions.push((ver.filter(|v| !v.is_empty()), 0));
            vec![(sys_opt, cd, disp, RequestPath::Coding)]
        } else if let Some(cd) = find_str_param(params, "code") {
            // An empty `system` names nothing.
            let system = find_str_param(params, "system").filter(|s| !s.is_empty());
            ensure_code_names_its_system(params, system.as_deref())?;
            attempt_versions.push((
                find_str_param(params, "version")
                    .or_else(|| find_str_param(params, "systemVersion"))
                    .filter(|v| !v.is_empty()),
                0,
            ));
            vec![(
                system,
                cd,
                find_str_param(params, "display"),
                RequestPath::BareCode,
            )]
        } else if let Some(cc) = cc_value.as_ref() {
            let attempts: Vec<_> = coding_entries_from_codeable_concept(cc)
                .unwrap_or_default()
                .iter()
                .enumerate()
                .filter_map(|(index, c)| {
                    let code = c
                        .get("code")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())?
                        .to_string();
                    // A coding with no system is not looked for by its code
                    // alone, as for a stored value set.
                    let system = c
                        .get("system")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())?
                        .to_string();
                    let display = c
                        .get("display")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    let version = c
                        .get("version")
                        .and_then(|v| v.as_str())
                        .filter(|v| !v.is_empty())
                        .map(str::to_string);
                    Some((
                        Some(system),
                        code,
                        display,
                        RequestPath::CodeableConcept,
                        version,
                        index,
                    ))
                })
                .collect();
            let attempts: Vec<_> = attempts
                .into_iter()
                .map(|(system, code, display, path, version, index)| {
                    attempt_versions.push((version, index));
                    (system, code, display, path)
                })
                .collect();
            if attempts.is_empty() {
                // A CodeableConcept that was supplied with no code in it (no
                // coding at all, or codings with no code) is a validation
                // outcome: no coding of it is in the value set.
                let label = value_set.label();
                let mut issues = vec![ValidationIssue {
                    severity: "error".into(),
                    fhir_code: "code-invalid".into(),
                    tx_code: "not-in-vs".into(),
                    text: format!("No valid coding was found for the value set '{label}'"),
                    expression: None,
                    location: None,
                    message_id: Some("TX_GENERAL_CC_ERROR_MESSAGE".into()),
                }];
                issues.extend(cc_problem_issues(&codeable_concept_codings(cc), label));
                return Ok(unvalidated_response(None, None, Some(cc), issues, &[]));
            }
            attempts
        } else {
            return Err(HtsError::InvalidData(NO_CODE_FOR_VALUE_SET.into()));
        };

    // Determine the request path so issue locations / parameter echoes match
    // the IG fixture conventions (use the first attempt's path — all CC attempts
    // share CodeableConcept).
    let req_path = coding_attempts
        .first()
        .map(|(_, _, _, p)| *p)
        .unwrap_or(RequestPath::BareCode);

    if let Some(url) = &value_set.mimetypes_url {
        for (in_system, in_code, in_display, path) in &coding_attempts {
            let req = ValidateCodeRequest {
                selected_value_set_id: None,
                url: Some(url.clone()),
                value_set_version: vs_resource
                    .get("version")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                system: in_system.clone(),
                code: in_code.clone(),
                version: None,
                display: in_display.clone(),
                date: None,
                include_abstract: None,
                input_form: Some(match path {
                    RequestPath::BareCode => "code".into(),
                    RequestPath::Coding => "coding".into(),
                    RequestPath::CodeableConcept => "codeableConcept".into(),
                }),
                lenient_display_validation: None,
                default_value_set_versions: std::collections::HashMap::new(),
                use_supplements: super::supplements::requested(params),
            };
            if let Some(resp) = crate::bcp13::validate_mimetypes_code(url, &req) {
                if resp.result {
                    let value = build_validate_response_async(
                        state.backend(),
                        &ctx,
                        resp,
                        Some(in_code),
                        in_system.as_deref().or(Some(crate::bcp13::BCP13_SYSTEM)),
                        cc_value.as_ref(),
                        *path,
                        Some(url),
                        find_str_param(params, "displayLanguage").as_deref(),
                        in_display.as_deref(),
                        &[],
                        lenient_display_validation,
                    )
                    .await;
                    return Ok(value);
                }
            }
        }
        // All attempts failed MIME syntax check — emit not-in-vs for the first
        // code (matching first-wins coding selection).
        if let Some((_, in_code, in_display, path)) = coding_attempts.first() {
            let req = ValidateCodeRequest {
                selected_value_set_id: None,
                url: Some(url.clone()),
                value_set_version: vs_resource
                    .get("version")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
                system: None,
                code: in_code.clone(),
                version: None,
                display: in_display.clone(),
                date: None,
                include_abstract: None,
                input_form: None,
                lenient_display_validation: None,
                default_value_set_versions: std::collections::HashMap::new(),
                use_supplements: super::supplements::requested(params),
            };
            if let Some(resp) = crate::bcp13::validate_mimetypes_code(url, &req) {
                let value = build_validate_response_async(
                    state.backend(),
                    &ctx,
                    resp,
                    Some(in_code),
                    None,
                    cc_value.as_ref(),
                    *path,
                    Some(url),
                    find_str_param(params, "displayLanguage").as_deref(),
                    in_display.as_deref(),
                    &[],
                    lenient_display_validation,
                )
                .await;
                return Ok(value);
            }
        }
    }

    let expansion = value_set.expansion(state, &ctx).await?;
    // Codes of a stored expansion: it has to be one made the way this request
    // asks, as far as that decides membership.
    let answered_from_stored = expansion.stored.is_some();
    if let Some(plan) = &expansion.stored {
        plan.check_validation(params)?;
    }
    // Messages name the value set with its version, `url|version`, whether
    // its codes come from its compose or from a stored expansion (#4354).
    let vs_label = super::stored_expansion::value_set_label(&value_set.resource);
    let tx_resources = if answered_from_stored {
        collect_resource_params(params, "tx-resource")
    } else {
        Vec::new()
    };

    // Try each coding attempt (first-to-last for CodeableConcept) until one
    // is found in the inline VS expansion.
    for (attempt, (in_system, in_code, in_display)) in coding_attempts
        .iter()
        .map(|(s, c, d, _)| (s.clone(), c.clone(), d.clone()))
        .enumerate()
    {
        // Membership check: match by (system, code) when system is supplied,
        // else by code alone (and infer the system from the matched entry).
        let mut matched = expansion.find(in_system.as_deref(), &in_code);
        if matched.is_none() {
            // A code system that is not case sensitive has the code in any
            // case (#4130): an entry that is the code in another spelling
            // counts when its code system says the two are one code. That is
            // the code system's answer for the code as the request writes it.
            // One question per code system, whatever the number of
            // spellings the value set lists.
            let candidates = expansion.other_spellings(in_system.as_deref(), &in_code);
            let mut asked_systems: Vec<&str> = Vec::new();
            for candidate in &candidates {
                if asked_systems.contains(&candidate.system.as_str()) {
                    continue;
                }
                asked_systems.push(&candidate.system);
                let asked = ValidateCodeRequest {
                    selected_value_set_id: None,
                    url: None,
                    value_set_version: None,
                    system: Some(candidate.system.clone()),
                    code: in_code.clone(),
                    version: None,
                    display: None,
                    date: None,
                    include_abstract: None,
                    input_form: None,
                    lenient_display_validation: None,
                    default_value_set_versions: std::collections::HashMap::new(),
                    use_supplements: Vec::new(),
                };
                let stored = CodeSystemOperations::validate_code(state.backend(), &ctx, asked)
                    .await
                    .ok()
                    .and_then(|found| found.normalized_code);
                matched = stored.and_then(|stored| {
                    candidates
                        .iter()
                        .copied()
                        .find(|c| c.system == candidate.system && c.code == stored)
                });
                if matched.is_some() {
                    break;
                }
            }
        }

        // The expansion has the codes code systems define. A code in a code
        // space its code system reserves is in the value set when the
        // definition holds it. Looked at only for a code that was not found.
        let reserved_entry = match (matched, in_system.as_deref()) {
            (None, Some(system)) if !answered_from_stored => {
                reserved_code_space::member_of_definition(
                    state.backend(),
                    &ctx,
                    &value_set.resource,
                    params,
                    system,
                    &in_code,
                )
                .await?
            }
            _ => None,
        };
        let matched = matched.or(reserved_entry.as_ref());

        let resolved_system: Option<String> = matched
            .map(|c| c.system.clone())
            .or_else(|| in_system.clone());

        if let Some(concept) = matched {
            // The version the request asks the code to be validated in, as
            // for a stored value set (#4266). A stored expansion is refused
            // a request about versions before this.
            let (caller_version, cc_index) =
                attempt_versions.get(attempt).cloned().unwrap_or_default();
            let (version_loc, system_loc) = version_locations(req_path, cc_index);
            let version = if answered_from_stored {
                InlineVersion::default()
            } else {
                InlineVersion::of(
                    state.backend(),
                    &ctx,
                    params,
                    &value_set.resource,
                    &concept.system,
                    caller_version.as_deref(),
                    (&version_loc, &system_loc),
                )
                .await
            };
            // The code is in the value set, but not in the version the
            // request names: it cannot be validated there.
            if let Some((issues, caused_by, echo_version)) = version.conflict {
                let echo_version = echo_version.filter(|_| !version.from_default);
                let mut texts: Vec<&str> = issues
                    .iter()
                    .filter(|i| i.severity == "error")
                    .map(|i| i.text.as_str())
                    .collect();
                texts.sort_unstable();
                let resp = ValidateCodeResponse {
                    result: false,
                    message: Some(texts.join("; ")),
                    display: concept.display.clone(),
                    system: Some(concept.system.clone()),
                    cs_version: echo_version.clone(),
                    issues,
                    caused_by_unknown_system: caused_by,
                    ..Default::default()
                };
                return Ok(build_validate_response(
                    resp,
                    Some(&in_code),
                    Some(&concept.system),
                    echo_version.as_deref(),
                    cc_value.as_ref(),
                    None,
                    req_path,
                ));
            }
            // Look up canonical display + CodeSystem version via the CS
            // validate-code path. The expansion entry's `display` is sufficient
            // for the membership echo, but the CS path also computes
            // `cs_version` and triggers display-mismatch detection.
            let cs_req = ValidateCodeRequest {
                selected_value_set_id: None,
                url: None,
                value_set_version: None,
                system: Some(concept.system.clone()),
                code: in_code.clone(),
                // A code system that comes with the request is asked in the
                // version the value set draws the code from: the request may
                // supply several.
                version: version.used.clone().or_else(|| {
                    concept
                        .version
                        .clone()
                        .filter(|_| state.backend().supplied_with_request(&concept.system))
                }),
                display: in_display.clone(),
                date: None,
                include_abstract: None,
                input_form: Some(match req_path {
                    RequestPath::BareCode => "code".into(),
                    RequestPath::Coding => "coding".into(),
                    RequestPath::CodeableConcept => "codeableConcept".into(),
                }),
                lenient_display_validation: None,
                default_value_set_versions: std::collections::HashMap::new(),
                use_supplements: Vec::new(),
            };
            // A stored expansion can hold codes of a code system this server
            // does not have: the code is in the value set all the same, and
            // there is no code system to check its display against.
            let code_system_known = !answered_from_stored
                || (CodeSystemOperations::code_system_exists(
                    state.backend(),
                    &ctx,
                    &concept.system,
                )
                .await
                .unwrap_or(false)
                    && !state.backend().supplied_with_request(&concept.system));
            let from_entry = || ValidateCodeResponse {
                result: true,
                display: concept.display.clone(),
                ..Default::default()
            };
            let mut cs_resp = if code_system_known {
                CodeSystemOperations::validate_code(state.backend(), &ctx, cs_req)
                    .await
                    .unwrap_or_else(|_| from_entry())
            } else {
                from_entry()
            };
            if reserved_entry.is_some() {
                reserved_code_space::rescue_code_system_answer(
                    state.backend(),
                    &ctx,
                    &[],
                    &concept.system,
                    &in_code,
                    in_display.as_deref(),
                    &mut cs_resp,
                )
                .await?;
            }
            if answered_from_stored && cs_resp.cs_version.is_none() {
                cs_resp.cs_version = concept.version.clone();
            }
            // Prefer the expansion-supplied display (already language-resolved
            // by the backend) when the CS lookup didn't return one.
            if cs_resp.display.is_none() {
                cs_resp.display = concept.display.clone();
            }
            // The CS path may set `system` to None; surface the resolved one so
            // the response echoes it back per the IG fixtures.
            if cs_resp.system.is_none() {
                cs_resp.system = resolved_system.clone();
            }
            // Look up inactive flag for the matched concept; the IG
            // `validate-contained-good` fixture expects an `inactive=true`
            // top-level parameter and a pair of INACTIVE_CONCEPT_FOUND warnings
            // (one for the generic `inactive` status, one for the specific
            // status `retired`/`deprecated`/`withdrawn` from the
            // structuredefinition-standards-status extension).
            let flags_map = CodeSystemOperations::concept_expansion_flags(
                state.backend(),
                &ctx,
                &concept.system,
                std::slice::from_ref(&concept.code),
            )
            .await
            .ok()
            .unwrap_or_default();
            let is_inactive = flags_map
                .get(&concept.code)
                .map(|f| f.inactive)
                .unwrap_or(false)
                || (answered_from_stored && concept.inactive == Some(true));
            if is_inactive {
                cs_resp.inactive = Some(true);
                // Generic INACTIVE_CONCEPT_FOUND warning. Mirrors the SQLite
                // backend's VS path so the operations layer's
                // `lookup_concept_status` follow-up (in
                // `build_validate_response_async`) can surface a second issue
                // when the specific status is retired/deprecated/withdrawn.
                let already = cs_resp.issues.iter().any(|i| {
                    i.message_id.as_deref() == Some("INACTIVE_CONCEPT_FOUND")
                        && i.text.contains("has a status of inactive")
                });
                if !already {
                    cs_resp.issues.push(ValidationIssue {
                    severity: "warning".into(),
                    fhir_code: "business-rule".into(),
                    tx_code: "code-comment".into(),
                    text: format!(
                        "The concept '{in_code}' has a status of inactive and its use should be reviewed"
                    ),
                    expression: Some("Coding".into()),
                    // The inline-VS path's IG `validate-contained-good`
                    // fixture pins the INACTIVE_CONCEPT_FOUND issue WITHOUT
                    // a `location` (only `expression`).  The URL-based
                    // path (e.g. `simple-coding-bad-code-inactive`) does
                    // expect both — that issue is built elsewhere.
                    location: None,
                    message_id: Some("INACTIVE_CONCEPT_FOUND".into()),
                });
                }
            }
            // Force result=true for membership-only success — display mismatches
            // surface as issues, not as a hard membership failure.
            let has_error = cs_resp.issues.iter().any(|i| i.severity == "error");
            cs_resp.result = !has_error;
            if answered_from_stored {
                // `activeOnly` is applied to a stored expansion: an inactive
                // code of it is not in the value set then.
                apply_active_only_inactive(
                    find_str_param(params, "activeOnly").is_some_and(|v| v == "true"),
                    &mut cs_resp,
                    &in_code,
                    &concept.system,
                    value_set.label(),
                    value_set.resource.get("version").and_then(|v| v.as_str()),
                );
            }
            // A code system this server does not have, but the request
            // supplies: it is not an unknown one.
            let supplied = (!code_system_known)
                .then(|| {
                    super::stored_expansion::supplied_code_system(
                        &tx_resources,
                        &concept.system,
                        concept.version.as_deref(),
                    )
                })
                .flatten();
            if let Some(code_system) = supplied {
                if let Some(display) =
                    super::stored_expansion::supplied_display(code_system, &in_code)
                {
                    cs_resp.display = Some(display);
                }
                let version = cs_resp.cs_version.clone();
                return Ok(build_validate_response(
                    cs_resp,
                    Some(&in_code),
                    resolved_system.as_deref(),
                    version.as_deref(),
                    cc_value.as_ref(),
                    None,
                    req_path,
                ));
            }
            let mut value = build_validate_response_async(
                state.backend(),
                &ctx,
                cs_resp,
                Some(&in_code),
                resolved_system.as_deref(),
                cc_value.as_ref(),
                req_path,
                None, // no VS canonical URL to surface
                find_str_param(params, "displayLanguage").as_deref(),
                in_display.as_deref(),
                &[],
                lenient_display_validation,
            )
            .await;
            // `check-system-version` checks the version that was used and
            // chooses none. The issue points at the version element when
            // the code or the value set named a version.
            if !answered_from_stored {
                let named = caller_version.is_some()
                    || vs_include_pin_for_system(&value_set.resource, &concept.system)
                        .flatten()
                        .is_some();
                check_code_system_version(params, &mut value, &concept.system, named, req_path);
            }
            return Ok(value);
        }
    }

    // A CodeableConcept none of whose codings is in the value set is not
    // valid as a whole, and each coding gets a note of its own, as for a
    // stored value set (`membership/membership-listed-excluded-codeableconcept`).
    if let (RequestPath::CodeableConcept, Some(cc)) = (req_path, cc_value.as_ref()) {
        return Ok(inline_codeable_concept_miss(
            state,
            &ctx,
            params,
            (!answered_from_stored).then_some(&value_set.resource),
            cc,
            &vs_label,
        )
        .await);
    }

    // Membership miss for every coding — echo the FIRST input coding (matching
    // first-wins selection) in the not-in-vs issue.
    let (in_system, in_code, in_display) = coding_attempts
        .first()
        .map(|(s, c, d, _)| (s.clone(), c.clone(), d.clone()))
        .unwrap_or_else(|| (None, String::new(), None));
    let resolved_system = in_system.clone();
    // The version the code comes with counts for a code that is not in the
    // value set too (#4266).
    let (caller_version, _) = attempt_versions.first().cloned().unwrap_or_default();
    let (version_loc, system_loc) = version_locations(req_path, 0);
    let version = match resolved_system.as_deref() {
        Some(system) if !answered_from_stored => {
            InlineVersion::of(
                state.backend(),
                &ctx,
                params,
                &value_set.resource,
                system,
                caller_version.as_deref(),
                (&version_loc, &system_loc),
            )
            .await
        }
        _ => InlineVersion::default(),
    };

    // Membership miss for every coding — emit the IG `not-in-vs` issue text.
    // qualified code per IG convention: `system#code ('display')`, with the
    // version the code comes with: `system|version#code`.
    let qualified_system = match (in_system.as_deref(), caller_version.as_deref()) {
        (Some(s), Some(v)) if !v.contains(".x") && v != "x" => Some(format!("{s}|{v}")),
        (Some(s), _) => Some(s.to_string()),
        (None, _) => None,
    };
    let qualified = match (qualified_system.as_deref(), in_display.as_deref()) {
        (Some(s), Some(d)) => format!("{s}#{in_code} ('{d}')"),
        (Some(s), None) => format!("{s}#{in_code}"),
        (None, Some(d)) => format!("{in_code} ('{d}')"),
        (None, None) => in_code.clone(),
    };
    let text =
        format!("The provided code '{qualified}' was not found in the value set '{vs_label}'");
    let issue = ValidationIssue {
        severity: "error".into(),
        fhir_code: "code-invalid".into(),
        tx_code: "not-in-vs".into(),
        text,
        expression: Some(match req_path {
            RequestPath::BareCode => "code".into(),
            _ => "Coding.code".into(),
        }),
        location: None,
        message_id: Some("None_of_the_provided_codes_are_in_the_value_set_one".into()),
    };
    // Look up the CS version for the `version` echo so the IG fixture can
    // confirm which CS row was checked even though the code wasn't found.
    let cs_version_lookup = match resolved_system.as_deref() {
        Some(s) => CodeSystemOperations::code_system_version_for_url(state.backend(), &ctx, s)
            .await
            .ok()
            .flatten(),
        None => None,
    };

    // When the code is not in the VS BUT the user supplied a `display` AND the
    // code IS known in the underlying CodeSystem, additionally check the
    // display against that CS's canonical display. If they diverge, emit a
    // SECOND warning-severity issue ("Wrong Display Name 'X' for ...") so the
    // tx-ecosystem `batch/batch-validate-bad` fixture sees both signals.
    //
    // The display-mismatch is severity=warning (not error) because the primary
    // failure is membership; the wrong display is informational on top of
    // that. validation[0] of the same fixture (code IS in VS, display wrong)
    // continues to emit its display-mismatch as severity=error via the
    // membership-hit branch above — that path is untouched.
    let mut issues = vec![issue];
    let mut canonical_display: Option<String> = None;
    // The code system is asked about the code too: a code it does not have
    // is reported beside the value set miss, as for a stored value set. A
    // fragment does not know every code, so there it is a warning
    // (`membership/membership-fragment-list-unknown`).
    if let Some(sys) = resolved_system.as_deref() {
        let cs_req = ValidateCodeRequest {
            selected_value_set_id: None,
            url: None,
            value_set_version: None,
            system: Some(sys.to_string()),
            code: in_code.clone(),
            version: version.used.clone(),
            display: in_display.clone(),
            date: None,
            include_abstract: None,
            input_form: Some(match req_path {
                RequestPath::BareCode => "code".into(),
                RequestPath::Coding => "coding".into(),
                RequestPath::CodeableConcept => "codeableConcept".into(),
            }),
            lenient_display_validation: params
                .iter()
                .find(|p| {
                    p.get("name").and_then(|v| v.as_str()) == Some("lenient-display-validation")
                })
                .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool())),
            default_value_set_versions: std::collections::HashMap::new(),
            use_supplements: Vec::new(),
        };
        if let Ok(cs_resp) =
            CodeSystemOperations::validate_code(state.backend(), &ctx, cs_req).await
        {
            // Pick up the canonical display so the response's `display` echo
            // is the CS-known value rather than the user's wrong input. The
            // IG fixture marks `display` as `$optional$:true` with the
            // canonical value — the validator tolerates either presence
            // (with that value) or absence, but rejects a divergent value.
            // A code of a fragment that a filter of the value set does not
            // select: the complete code system may say otherwise, so the code
            // is not refused (`membership/membership-fragment-filter-not-known`).
            if cs_resp.result {
                if let Some(filter) =
                    fragment_filter_may_select(state, &ctx, &value_set.resource, sys, &in_code)
                        .await
                {
                    let resp = ValidateCodeResponse {
                        result: true,
                        display: cs_resp.display.clone(),
                        system: Some(sys.to_string()),
                        cs_version: cs_resp.cs_version.clone(),
                        issues: vec![ValidationIssue {
                            severity: "warning".into(),
                            fhir_code: "informational".into(),
                            tx_code: "code-comment".into(),
                            text: format!(
                                "The code '{in_code}' is not selected by the filter '{filter}' \
                                 in the CodeSystem '{sys}' - note that the code system is \
                                 labeled as a fragment, so the filter may select the code in \
                                 the complete code system"
                            ),
                            expression: Some(match req_path {
                                RequestPath::BareCode => "code".into(),
                                _ => "Coding.code".into(),
                            }),
                            location: None,
                            message_id: Some("VALUESET_FILTER_FRAGMENT".into()),
                        }],
                        ..Default::default()
                    };
                    let version = resp.cs_version.clone();
                    return Ok(build_validate_response(
                        resp,
                        Some(&in_code),
                        Some(sys),
                        version.as_deref(),
                        None,
                        None,
                        req_path,
                    ));
                }
            }
            if in_display.is_some() {
                canonical_display = cs_resp.display.clone();
            }
            // Take any display-mismatch issues (tx_code = "invalid-display")
            // and append a warning-severity copy. The membership-miss
            // demotes severity from error to warning.
            let reserved = in_reserved_code_space(state, &ctx, sys, &in_code).await;
            for iss in cs_resp.issues {
                if iss.tx_code == "invalid-code" {
                    // The code system does not have the code, unless the
                    // code is in a code space it reserves.
                    if !reserved {
                        issues.push(iss);
                    }
                } else if iss.tx_code == "invalid-display" && iss.severity == "error" {
                    issues.push(ValidationIssue {
                        severity: "warning".into(),
                        ..iss
                    });
                } else if iss.tx_code == "invalid-display" {
                    // Already warning/info (e.g. lenient-display-validation
                    // already downgraded it). Pass through as-is.
                    issues.push(iss);
                }
            }
        }
    }

    // A version the code comes with that there is not, or that the value set
    // does not take its codes from: reported beside the miss, which it is
    // not the cause of (`version/coding-vbb-vsnn-unknown-code`).
    let mut cs_version_lookup = cs_version_lookup;
    let mut unknown_beside: Option<String> = None;
    if let Some((more, caused_by, _)) = version.conflict {
        issues.extend(more);
        unknown_beside = caused_by;
        cs_version_lookup = None;
    }

    // The code is not in a stored expansion, and its code system is one the
    // request supplies: the code system is not unknown, so the answer is only
    // that the code is not in the value set.
    if let (true, Some(system)) = (answered_from_stored, resolved_system.as_deref()) {
        let known = CodeSystemOperations::code_system_exists(state.backend(), &ctx, system)
            .await
            .unwrap_or(false)
            && !state.backend().supplied_with_request(system);
        let supplied = (!known)
            .then(|| super::stored_expansion::supplied_code_system(&tx_resources, system, None))
            .flatten();
        if let Some(code_system) = supplied {
            let version = code_system.get("version").and_then(|v| v.as_str());
            let resp = ValidateCodeResponse {
                result: false,
                display: super::stored_expansion::supplied_display(code_system, &in_code),
                system: resolved_system.clone(),
                issues,
                ..Default::default()
            };
            return Ok(build_validate_response(
                resp,
                Some(&in_code),
                Some(system),
                version,
                None,
                None,
                req_path,
            ));
        }
    }

    let resp = ValidateCodeResponse {
        result: false,
        message: None,
        display: canonical_display.or_else(|| in_display.clone()),
        system: resolved_system.clone(),
        cs_version: cs_version_lookup,
        inactive: None,
        issues,
        caused_by_unknown_system: None,
        concept_status: None,
        normalized_code: None,
        unknown_system: unknown_beside,
    };
    let value = build_validate_response_async(
        state.backend(),
        &ctx,
        resp,
        Some(&in_code),
        resolved_system.as_deref(),
        None,
        req_path,
        None,
        find_str_param(params, "displayLanguage").as_deref(),
        in_display.as_deref(),
        &[],
        lenient_display_validation,
    )
    .await;
    Ok(value)
}

/// The filter of `value_set` that may select `code` of `system` although the
/// value set does not have it, as `property op value`: when `system` is a
/// fragment (`content = fragment`), a filter of an include of it is decided
/// on the codes the fragment has, and the complete code system may have more
/// of the hierarchy or properties the filter reads. `None` when `system` is
/// not a fragment, when no include of it has a filter, or when an exclude
/// lists the code.
async fn fragment_filter_may_select<B: TerminologyBackend>(
    state: &AppState<B>,
    ctx: &TenantContext,
    value_set: &Value,
    system: &str,
    code: &str,
) -> Option<String> {
    let clauses = |name: &str| {
        value_set["compose"][name]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|clause| clause["system"].as_str() == Some(system))
    };
    let excluded = clauses("exclude").any(|clause| {
        clause["concept"]
            .as_array()
            .is_some_and(|concepts| concepts.iter().any(|c| c["code"].as_str() == Some(code)))
    });
    if excluded {
        return None;
    }
    let filters = clauses("include")
        .filter_map(|clause| clause["filter"].as_array())
        .find(|filters| !filters.is_empty())?;
    let code_systems = CodeSystemOperations::search(
        state.backend(),
        ctx,
        crate::types::ResourceSearchQuery {
            url: Some(system.to_string()),
            ..Default::default()
        },
    )
    .await
    .ok()?;
    if !code_systems
        .iter()
        .any(|cs| cs["content"].as_str() == Some("fragment"))
    {
        return None;
    }
    let described: Vec<String> = filters
        .iter()
        .map(|filter| {
            let part = |key: &str| filter[key].as_str().unwrap_or_default();
            format!("{} {} {}", part("property"), part("op"), part("value"))
        })
        .collect();
    Some(described.join(" and "))
}

/// Whether `code` is in a code space that `system` reserves: a code of the
/// code system although it does not define it (#4138). A failure to read the
/// code spaces counts as no.
async fn in_reserved_code_space<B: TerminologyBackend>(
    state: &AppState<B>,
    ctx: &TenantContext,
    system: &str,
    code: &str,
) -> bool {
    matches!(
        super::reserved_code_space::resolve(state.backend(), ctx, system, None, code, &[]).await,
        Ok(Some(_))
    )
}

/// The answer of `ValueSet/$validate-code` against an inline value set,
/// named `vs_label` in messages, when no coding of the CodeableConcept `cc`
/// is in it: the `TX_GENERAL_CC_ERROR_MESSAGE` error, then for each coding
/// the error of its code system when that does not have the code, and a
/// `this-code-not-in-vs` note. A version a coding comes with is checked as
/// for a stored value set when the value set's own definition answered
/// (`value_set`): one there is not is reported at the coding, beside the
/// miss (`x-unknown-system`, #4266).
async fn inline_codeable_concept_miss<B: TerminologyBackend>(
    state: &AppState<B>,
    ctx: &TenantContext,
    params: &[Value],
    value_set: Option<&Value>,
    cc: &Value,
    vs_label: &str,
) -> Value {
    let inputs = codeable_concept_codings(cc);
    let mut issues = vec![ValidationIssue {
        severity: "error".into(),
        fhir_code: "code-invalid".into(),
        tx_code: "not-in-vs".into(),
        text: format!("No valid coding was found for the value set '{vs_label}'"),
        expression: None,
        location: None,
        message_id: Some("TX_GENERAL_CC_ERROR_MESSAGE".into()),
    }];
    let mut unknown_beside: Vec<String> = Vec::new();
    for input in &inputs {
        let Some((system, code)) = input.pair() else {
            continue;
        };
        let code_path = format!("{}.code", cc_coding_path(input.index));
        let caller_version = cc["coding"][input.index]["version"]
            .as_str()
            .filter(|v| !v.is_empty());
        let (version_loc, system_loc) =
            version_locations(RequestPath::CodeableConcept, input.index);
        let version = match value_set {
            Some(value_set) => {
                InlineVersion::of(
                    state.backend(),
                    ctx,
                    params,
                    value_set,
                    system,
                    caller_version,
                    (&version_loc, &system_loc),
                )
                .await
            }
            None => InlineVersion::default(),
        };
        let (version_errors, version_notes, caused_by) = match version.conflict {
            Some((issues, caused_by, _)) => {
                let (errors, notes): (Vec<_>, Vec<_>) =
                    issues.into_iter().partition(|i| i.severity == "error");
                (errors, notes, caused_by)
            }
            None => (Vec::new(), Vec::new(), None),
        };
        unknown_beside.extend(caused_by);
        let request = ValidateCodeRequest {
            selected_value_set_id: None,
            url: None,
            value_set_version: None,
            system: Some(system.to_string()),
            code: code.to_string(),
            version: version.used.clone(),
            display: None,
            date: None,
            include_abstract: None,
            input_form: Some("codeableConcept".into()),
            lenient_display_validation: None,
            default_value_set_versions: HashMap::new(),
            use_supplements: Vec::new(),
        };
        // A failure to answer is not a finding about the code, and a code in
        // a code space the code system reserves is one of its codes.
        if let Ok(answer) = CodeSystemOperations::validate_code(state.backend(), ctx, request).await
            && !in_reserved_code_space(state, ctx, system, code).await
        {
            issues.extend(
                answer
                    .issues
                    .into_iter()
                    .filter(|issue| issue.tx_code == "invalid-code")
                    .map(|issue| ValidationIssue {
                        expression: Some(code_path.clone()),
                        location: Some(code_path.clone()),
                        ..issue
                    }),
            );
        }
        issues.extend(version_errors);
        let qualified = match caller_version {
            Some(v) if !v.contains(".x") && v != "x" => format!("{system}|{v}#{code}"),
            _ => format!("{system}#{code}"),
        };
        issues.push(ValidationIssue {
            severity: "information".into(),
            fhir_code: "code-invalid".into(),
            tx_code: "this-code-not-in-vs".into(),
            text: format!(
                "The provided code '{qualified}' was not found in the value set '{vs_label}'"
            ),
            expression: Some(code_path.clone()),
            location: Some(code_path),
            message_id: Some("None_of_the_provided_codes_are_in_the_value_set_one".into()),
        });
        issues.extend(version_notes);
    }
    // Codings with no system or no code.
    issues.extend(cc_problem_issues(&inputs, vs_label));
    unknown_beside.dedup();
    let extra = unknown_system_params("x-unknown-system", &unknown_beside);
    unvalidated_response(None, None, Some(cc), issues, &extra)
}

/// Core validate-code logic for `ValueSet/$validate-code`.
///
/// Always requires the `url` parameter (ValueSet canonical URL).  The optional
/// `system` parameter can further scope the check to a specific code system
/// within the expanded value set.
///
/// Supports the same three input forms as [`process_validate_code`] (bare
/// `code`, `coding`, and `codeableConcept`), with the same priority order.
///
/// Unlike `CodeSystem/$validate-code`, a missing or unknown ValueSet URL
/// returns `result = false` (not an error), consistent with the FHIR spec's
/// intent to treat absence of a value set as a negative match.
pub(crate) async fn process_vs_validate_code<B: TerminologyBackend>(
    state: &AppState<B>,
    params: Vec<Value>,
) -> Result<Value, HtsError> {
    process_vs_validate_code_selected(state, params, None).await
}

async fn process_vs_validate_code_selected<B: TerminologyBackend>(
    state: &AppState<B>,
    params: Vec<Value>,
    instance: Option<&Value>,
) -> Result<Value, HtsError> {
    // First: nothing has looked at the codings yet.
    super::params::ensure_codeable_concept_within_limit(&params)?;
    super::params::ensure_value_set_scalar_params_within_limit(&params)?;
    crate::modifiers::ensure_request_usable(state, &params).await?;
    // ── Handler-level response cache (VS path) ───────────────────────────────
    // The VS validate-code handler is dominated by pre-call helpers that hit
    // the DB even when no work is needed:
    //   * `enforce_vs_supplement_extensions` (always runs ValueSetOperations::search)
    //   * `detect_bad_vs_import` (additional DB calls)
    //   * `resolve_supplements` / `supplement_url_in_coding_error`
    // A warm hit here returns the previously-built JSON response directly,
    // skipping all of those.  Cleared on every bundle import / CRUD write.
    let cache_key = build_validate_code_cache_key(&params).map(|key| {
        serde_json::to_string(&(
            instance.and_then(|resource| resource.get("id").and_then(Value::as_str)),
            key,
        ))
        .expect("validation cache key contains only strings")
    });
    if let Some(ref key) = cache_key {
        if let Some(cached) = validate_code_cache_get(&state.vs_validate_code_handler_cache, key) {
            // Field exprs evaluated only when the probe target is enabled.
            tracing::debug!(
                target: "hts::probe",
                "VC_CACHE: path=vs hit=true cache_key={}",
                key.chars().take(100).collect::<String>(),
            );
            return Ok((*cached).clone());
        }
    }
    // Probe: cache miss (or skipped) on VS path. Capture key length / shape.
    tracing::debug!(
        target: "hts::probe",
        "VC_CACHE: path=vs hit=false skip={} key_len={} cache_key={}",
        cache_key.is_none(),
        cache_key.as_ref().map_or(0, |k| k.len()),
        cache_key
            .as_ref()
            .map_or(String::new(), |k| k.chars().take(100).collect::<String>()),
    );
    // Taken before the store is read; see `CacheEpoch`.
    let epoch = state.cache_epoch();
    // The codings of a codeableConcept are validated one by one.
    let result = crate::backends::request_rows::with_total(process_vs_validate_code_inner(
        state, params, instance,
    ))
    .await;
    if let (Ok(value), Some(key)) = (&result, cache_key) {
        validate_code_cache_put(
            &state.vs_validate_code_handler_cache,
            &epoch,
            key,
            Arc::new(value.clone()),
        );
    }
    result
}

/// Builds the `result=false` / `Unable_to_resolve_value_Set_` response for an
/// inline ValueSet whose `compose.include[].valueSet[]` names an import that
/// is neither stored nor supplied as a `tx-resource`.
fn unresolved_import_response(params: &[Value], unresolved_vs_url: &str) -> Value {
    let cc_value = params
        .iter()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("codeableConcept"))
        .and_then(|p| p.get("valueCodeableConcept"))
        .cloned();
    let req_path = if extract_codeable_concept(params, "codeableConcept").is_some() {
        RequestPath::CodeableConcept
    } else if extract_coding_full(params, "coding").is_some() {
        RequestPath::Coding
    } else {
        RequestPath::BareCode
    };
    let text = format!("A definition for the value Set '{unresolved_vs_url}' could not be found");
    let issue = ValidationIssue {
        severity: "error".into(),
        fhir_code: "not-found".into(),
        tx_code: "not-found".into(),
        text,
        expression: None,
        location: None,
        message_id: Some("Unable_to_resolve_value_Set_".into()),
    };
    // Surface message via the response struct's `message`
    // field — build_validate_response emits it as the
    // top-level `message` Parameters entry. Setting it here
    // (rather than appending after) keeps single emission.
    let text_for_msg =
        format!("A definition for the value Set '{unresolved_vs_url}' could not be found");
    build_validate_response(
        ValidateCodeResponse {
            result: false,
            message: Some(text_for_msg),
            display: None,
            system: None,
            cs_version: None,
            inactive: None,
            issues: vec![issue],
            caused_by_unknown_system: None,
            concept_status: None,
            normalized_code: None,
            unknown_system: None,
        },
        find_str_param(params, "code").as_deref(),
        find_str_param(params, "system").as_deref(),
        None,
        cc_value.as_ref(),
        None,
        req_path,
    )
}

async fn process_vs_validate_code_inner<B: TerminologyBackend>(
    state: &AppState<B>,
    params: Vec<Value>,
    instance: Option<&Value>,
) -> Result<Value, HtsError> {
    // ValueSet/$validate-code accepts either `url` (canonical URL of a stored
    // ValueSet) or `valueSet` (an inline ValueSet resource). The IG
    // `validation/validate-contained-{good,bad}` fixtures exercise the inline
    // form where the supplied ValueSet's `compose.include[].valueSet[]` chain
    // names a `#contained` fragment alongside an external canonical reference.
    //
    // When only `valueSet` is supplied, hand off to a dedicated inline-VS
    // validator that resolves contained refs from the inline body before
    // falling back to the local store / tx-resources.
    //
    // A VCL implicit-ValueSet `url` is rewritten to that inline form here
    // (after the handler cache key, which uses the original VCL URL).
    ensure_version_params_agree(&params)?;
    let is_vcl = instance.is_none()
        && find_str_param(&params, "url").is_some_and(|u| crate::vcl::is_vcl_url(&u));
    let mut params = if instance.is_some() {
        params
    } else {
        crate::vcl::rewrite_vcl_params(params)?
    };
    // `url=X|V` resolves as `url=X` + `valueSetVersion=V` (#2119). Done after
    // the VCL rewrite, whose URLs may themselves contain `|`.
    if instance.is_none() {
        split_versioned_canonical(&mut params, "url", "valueSetVersion");
    }
    if find_str_param(&params, "url").is_none() {
        if let Some(vs_resource) = find_resource_param(&params, "valueSet") {
            if is_vcl {
                // The inline validator silently drops unresolved `^(vs)`
                // imports; surface them as the IG-pinned not-found outcome.
                let ctx = TenantContext::system();
                let default_vs_pins: std::collections::HashMap<String, String> =
                    collect_canonical_params(&params, "default-valueset-version")
                        .into_iter()
                        .collect();
                let tx_resources = collect_resource_params(&params, "tx-resource");
                if let Some(unresolved) = detect_bad_vs_import_inline(
                    state.backend(),
                    &ctx,
                    &vs_resource,
                    &tx_resources,
                    &default_vs_pins,
                )
                .await
                {
                    return Ok(unresolved_import_response(&params, &unresolved));
                }
            }
            let value_set = InlineValueSet::for_request(vs_resource, &params);
            return process_inline_vs_validate_code(state, &params, &value_set).await;
        }
    }
    // ValueSet/$validate-code requires `url` (the ValueSet canonical URL) when
    // no inline `valueSet` body was supplied.
    let url = find_str_param(&params, "url").ok_or_else(|| {
        HtsError::InvalidRequest("Missing required parameter: url (ValueSet canonical URL)".into())
    })?;

    let ctx = TenantContext::system();

    // A value set whose compose cannot be used is answered from the expansion
    // it carries (and so is one that imports such a value set): its codes are
    // those of the stored expansion, validated like an inline value set's.
    if !is_implicit_fhir_vs_url(&url) {
        let answered =
            super::stored_expansion::for_validation(state.backend(), &params, &url, instance)
                .await?;
        if let Some((resource, plan)) = answered {
            let value_set = InlineValueSet::answered_from_stored(resource, plan);
            return process_inline_vs_validate_code(state, &params, &value_set).await;
        }
    }

    // tx-resource fallback for URL-based requests: when the backend has NO
    // stored ValueSet for this URL but the caller supplied one as a
    // `tx-resource`, promote that body to the inline-VS validator. This is
    // strictly a fallback — when the URL IS in the store, the backend path
    // wins, preserving every existing passing URL-based test.
    //
    // Drives the IG `validation/validation-simple-*-bad-import`,
    // `validation/validation-contained-good`, and `deprecated/withdrawn-validate`
    // fixtures, which never store the test VS in the DB and rely on the
    // tx-resource being used for resolution.
    {
        let bare_url = url.split_once('|').map(|(u, _)| u).unwrap_or(&url);
        let pipe_ver = url.split_once('|').map(|(_, v)| v.to_string());
        let want_ver = pipe_ver
            .clone()
            .or_else(|| find_str_param(&params, "valueSetVersion"));
        let backend_has_vs = search_validation_value_set(
            instance,
            state.backend(),
            &ctx,
            crate::types::ResourceSearchQuery {
                url: Some(bare_url.to_string()),
                version: want_ver.clone(),
                count: Some(1),
                ..Default::default()
            },
        )
        .await
        .map(|hs| !hs.is_empty())
        .unwrap_or(false);
        if !backend_has_vs {
            let tx_resources = collect_resource_params(&params, "tx-resource");
            let inline_match = tx_resources.into_iter().find(|r| {
                if r.get("resourceType").and_then(|v| v.as_str()) != Some("ValueSet")
                    || r.get("url").and_then(|v| v.as_str()) != Some(bare_url)
                {
                    return false;
                }
                match want_ver.as_deref() {
                    Some(want) => r.get("version").and_then(|v| v.as_str()) == Some(want),
                    None => true,
                }
            });
            if let Some(vs) = inline_match {
                // Before handing off to the inline-VS validator, run the
                // bad-import detector against the tx-resource VS body. The
                // IG `validation/validation-simple-*-bad-import` fixtures
                // expect an `Unable_to_resolve_value_Set_` issue when the
                // tx-resource VS imports a URL that isn't in the backend
                // and isn't in the supplied tx-resources either.
                // process_inline_vs_validate_code only does the
                // expand-then-membership-check flow which silently drops
                // unresolved imports, so we'd otherwise return a
                // not-in-vs error instead of the IG-pinned not-found one.
                let default_vs_pin_pairs: Vec<(String, String)> =
                    collect_canonical_params(&params, "default-valueset-version");
                let default_vs_pins: std::collections::HashMap<String, String> =
                    default_vs_pin_pairs.iter().cloned().collect();
                let tx_resources_for_detect = collect_resource_params(&params, "tx-resource");
                if let Some(unresolved_vs_url) = detect_bad_vs_import_inline(
                    state.backend(),
                    &ctx,
                    &vs,
                    &tx_resources_for_detect,
                    &default_vs_pins,
                )
                .await
                {
                    return Ok(unresolved_import_response(&params, &unresolved_vs_url));
                }
                return process_inline_vs_validate_code(
                    state,
                    &params,
                    &InlineValueSet::for_request(vs, &params),
                )
                .await;
            }
        }
    }
    // The IG `display/`, `language2/`, and parts of `validation/` test groups
    // pin the response display + invalid-display issue text against the
    // requested `displayLanguage` parameter. Pulled here so all three input
    // forms (code / coding / codeableConcept) can pass it to the post-build
    // language-aware display validator.
    let mut display_language: Option<String> = find_str_param(&params, "displayLanguage");
    // Reject malformed BCP-47 displayLanguage early — IG
    // `display/validation-wrong-de-en-bad` expects 4xx + INVALID_DISPLAY_NAME.
    if let Some(ref lang) = display_language {
        if !is_well_formed_display_language(lang) {
            return Err(HtsError::invalid_display_language(lang));
        }
    }
    // VS-implied displayLanguage: the IG `validation/simple-coding-bad-language-vs`
    // and `-vslang` fixtures pin the language on the ValueSet itself rather
    // than supplying `displayLanguage` in the request. Look the VS up once and,
    // if the caller didn't supply `displayLanguage`, adopt the VS-pinned one
    // so the language-aware display validator (`apply_language_display_validation`)
    // rejects displays that don't match the VS's pinned language.
    //
    // Skip the lookup for synthesised `?fhir_vs` URLs — those are computed
    // implicit ValueSets that never carry a stored row, so the search would
    // always return empty (iter6 VC03 fast path).
    let url_is_implicit_fhir_vs = instance.is_none() && is_implicit_fhir_vs_url(&url);
    if display_language.is_none() && !url_is_implicit_fhir_vs {
        let vs_for_lang = search_validation_value_set(
            instance,
            state.backend(),
            &ctx,
            crate::types::ResourceSearchQuery {
                url: Some(url.clone()),
                version: find_str_param(&params, "valueSetVersion"),
                count: Some(1),
                ..Default::default()
            },
        )
        .await
        .ok()
        .and_then(|mut hits| hits.pop());
        if let Some(vs) = vs_for_lang.as_ref() {
            if let Some(lang) = vs_implied_display_language(vs) {
                display_language = Some(lang);
            }
        }
    }
    // ValueSet validate-code can carry useSupplement that targets ANY
    // CodeSystem in the VS expansion. We can't (yet) verify the target
    // matches a system in the VS without expanding, so pass `None` for
    // expected_target here — bad-supplement-not-found is still rejected.
    let mut supplements = resolve_supplements(state.backend(), &ctx, &params, None).await?;
    // Used to rewrite "...'url'..." → "...'url|version'..." in NotFound
    // messages so the IG-expected text format is met.
    let vs_version = find_str_param(&params, "valueSetVersion");

    // `default-valueset-version` pins (canonical URL → version pin).  Used
    // here so `detect_bad_vs_import` can apply the pin to versionless
    // imports — and reused below to build the ValidateCodeRequest.
    let default_vs_pin_pairs_early: Vec<(String, String)> =
        collect_canonical_params(&params, "default-valueset-version");
    let default_value_set_versions_early: std::collections::HashMap<String, String> =
        default_vs_pin_pairs_early.iter().cloned().collect();

    // The VS may pin one or more CS supplements via the `valueset-supplement`
    // extension. Reject the request with 4xx if any of those supplements is
    // not loaded — matches the IG `extensions/validate-*-bad-supplement`
    // fixtures. The returned list of resolved SupplementInfo gets merged into
    // the active `supplements` list so VS-pinned supplements auto-rescue
    // displays just like an explicit `useSupplement` would (per IG
    // `extensions/validate-coding-good-supplement`).
    //
    // Synthesised `?fhir_vs` URLs never carry a stored ValueSet row (and
    // therefore no `valueset-supplement` extension), so this enforcement
    // is a no-op for them — skip the search round-trip entirely (iter6
    // VC03 fast path).
    // A bare `code` with no `system` has its system inferred, which needs
    // the value set in hand (below). It is read once, here, and the read of
    // the supplements it asks for uses the same copy.
    let infers_system = find_str_param(&params, "code").is_some()
        && find_str_param(&params, "system")
            .filter(|s| !s.is_empty())
            .is_none();
    let inferred_from: Option<Value> = if infers_system && !url_is_implicit_fhir_vs {
        load_source_value_set(instance, state.backend(), &ctx, &url, vs_version.as_deref()).await
    } else {
        None
    };
    if !url_is_implicit_fhir_vs {
        let tx_value_set = |url: &str, version: Option<&str>| {
            crate::tx_resources::tx_value_set_in_params(&params, url, version).cloned()
        };
        let vs_ext_supplements = enforce_vs_supplement_extensions(
            state.backend(),
            &ctx,
            &url,
            vs_version.as_deref(),
            inferred_from.as_ref().or(instance),
            &tx_value_set,
            &default_value_set_versions_early,
        )
        .await?;
        for s in vs_ext_supplements {
            if !supplements
                .iter()
                .any(|existing| existing.supplement_canonical == s.supplement_canonical)
            {
                supplements.push(s);
            }
        }
    }

    // Detect a ValueSet whose compose.include[*].valueSet imports an
    // unresolvable ValueSet up-front. The IG `validation/simple-*-bad-import`
    // fixtures expect a single `not-found / Unable_to_resolve_value_Set_`
    // issue with text "A definition for the value Set 'X' could not be
    // found" — not the cascade of TX_GENERAL_CC_ERROR_MESSAGE/this-code-not-in-vs
    // that the regular CC fallback emits.
    //
    // Synthesised `?fhir_vs` URLs have no stored compose at all (they're
    // built from the CodeSystem at validate time), so `detect_bad_vs_import`
    // is a no-op for them — skip the search (iter6 VC03 fast path).
    let bad_vs_import: Option<String> = if instance.is_none()
        && (url_is_implicit_fhir_vs || crate::bcp13::is_mimetypes_valueset_url(&url))
    {
        None
    } else {
        detect_bad_vs_import(
            state.backend(),
            &ctx,
            &url,
            vs_version.as_deref(),
            instance,
            &default_value_set_versions_early,
        )
        .await
    };
    if let Some(unresolved_vs_url) = bad_vs_import {
        let cc_value = params
            .iter()
            .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("codeableConcept"))
            .and_then(|p| p.get("valueCodeableConcept"))
            .cloned();
        let req_path = if extract_codeable_concept(&params, "codeableConcept").is_some() {
            RequestPath::CodeableConcept
        } else if extract_coding_full(&params, "coding").is_some() {
            RequestPath::Coding
        } else {
            RequestPath::BareCode
        };
        let text =
            format!("A definition for the value Set '{unresolved_vs_url}' could not be found");
        let issue = ValidationIssue {
            severity: "error".into(),
            fhir_code: "not-found".into(),
            tx_code: "not-found".into(),
            text,
            expression: None,
            location: None,
            message_id: Some("Unable_to_resolve_value_Set_".into()),
        };
        let mut value = build_validate_response(
            ValidateCodeResponse {
                result: false,
                message: None,
                display: None,
                system: None,
                cs_version: None,
                inactive: None,
                issues: vec![issue],
                caused_by_unknown_system: None,
                concept_status: None,
                normalized_code: None,
                unknown_system: None,
            },
            None,
            None,
            None,
            cc_value.as_ref(),
            None,
            req_path,
        );
        append_used_supplements(&mut value, &supplements);
        return Ok(value);
    }
    // systemVersion pins the CS version to use for this validation call.
    // Falls back when the explicit `version` param is absent.
    let system_version = find_str_param(&params, "systemVersion");
    let lenient_display = params
        .iter()
        .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("lenient-display-validation"))
        .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool()));

    // ── IG-style version pin parameters ─────────────────────────────────────
    // The FHIR R5 IG `version/parameters-*-version.json` profiles inject these
    // into the request body to steer CodeSystem version selection:
    //   - `force-system-version` (FORCE): override Coding.version / version /
    //     systemVersion / VS-pinned version.
    //   - `system-version`        (DEFAULT): apply only when neither the
    //     request nor the VS pins a version for the matching system.
    //   - `check-system-version`  (CHECK): same DEFAULT semantics as
    //     system-version PLUS a post-check that emits VALUESET_VERSION_CHECK
    //     when the resolved CS version doesn't satisfy the pattern.
    let force_pins: Vec<(String, String)> =
        collect_canonical_params(&params, "force-system-version");
    let default_pins: Vec<(String, String)> = collect_canonical_params(&params, "system-version");
    let check_pins: Vec<(String, String)> =
        collect_canonical_params(&params, "check-system-version");
    // `check-system-version` never chooses the version: the version is
    // chosen as if the parameter was not there, and then checked.
    let effective_defaults: Vec<(String, String)> = default_pins.clone();
    // `default-valueset-version` pins were already parsed earlier (so the
    // bad-import detector can honour them).
    let default_value_set_versions = default_value_set_versions_early.clone();
    // Promote a default-valueset-version pin matching the request's `url` to
    // an effective `valueSetVersion` so the backend resolves the correct
    // (url, version) row up front.
    let effective_vs_version = if instance.is_some() {
        vs_version.clone()
    } else {
        vs_version
            .clone()
            .or_else(|| default_value_set_versions.get(url.as_str()).cloned())
    };

    // Look up the source ValueSet once so we can ask whether a given system
    // is pinned in any include (drives the "default applies only if VS
    // doesn't pin" rule). Only worth doing when there are version-pin
    // parameters to apply.
    let source_vs: Option<Value> = if !force_pins.is_empty() || !effective_defaults.is_empty() {
        load_source_value_set(instance, state.backend(), &ctx, &url, vs_version.as_deref()).await
    } else {
        None
    };
    let version_report = VersionReport {
        backend: state.backend(),
        ctx: &ctx,
        instance,
        url: &url,
        vs_version: vs_version.as_deref(),
        source_vs: source_vs.as_ref(),
        check_pins: &check_pins,
    };

    // Helper: resolve the effective `version` for a given system based on the
    // priority order:  force > explicit (Coding.version / version /
    // systemVersion) > VS-pin > default (system-version / check-system-version)
    // > (None, backend will fall back to latest).
    //
    // Wildcards are resolved to a concrete stored version where possible to
    // avoid the backend's mismatch detector flagging the wildcard against a
    // VS pin.  Inlined per call site (cannot use a closure here because the
    // body needs `.await` and would require `futures::BoxFuture`).
    async fn resolve_version_for_system<B: TerminologyBackend>(
        backend: &B,
        ctx: &TenantContext,
        system: &str,
        original: Option<String>,
        force_pins: &[(String, String)],
        effective_defaults: &[(String, String)],
        source_vs: Option<&Value>,
    ) -> Option<String> {
        // 1. Force always wins.
        if let Some(pat) = find_pin_for_system(force_pins, system) {
            return Some(
                resolve_cs_version_pattern(backend, ctx, system, pat)
                    .await
                    .unwrap_or_else(|| pat.to_string()),
            );
        }
        // 2. Explicit caller-supplied version.
        if original.is_some() {
            return original;
        }
        // 3. VS-pinned include version (handled by backend).
        // Skip applying a default ONLY when the VS include for this system has
        // an explicit version pin. A versionless include (`Some(None)`) does
        // not pin the version — the system-version / check-system-version
        // default should still apply (per IG `coding-vnn-vsnn-default` etc.,
        // which expect the default to drive the effective CS version when the
        // VS include has no explicit version).
        let vs_has_explicit_pin = source_vs
            .and_then(|vs| vs_include_pin_for_system(vs, system))
            .map(|opt_v| opt_v.is_some())
            .unwrap_or(false);
        if vs_has_explicit_pin {
            return None;
        }
        // 4. Default from system-version / check-system-version.
        if let Some(pat) = find_pin_for_system(effective_defaults, system) {
            return Some(
                resolve_cs_version_pattern(backend, ctx, system, pat)
                    .await
                    .unwrap_or_else(|| pat.to_string()),
            );
        }
        None
    }
    let rewrite = |e: HtsError| -> HtsError {
        match (e, vs_version.as_deref()) {
            (HtsError::NotFound(msg), Some(v)) => {
                let needle = format!("'{url}'");
                let replacement = format!("'{url}|{v}'");
                HtsError::NotFound(msg.replace(&needle, &replacement))
            }
            (e, _) => e,
        }
    };

    // ── Path 1: bare `code` parameter ────────────────────────────────────────────
    if let Some(code) = find_str_param(&params, "code") {
        // An empty `system` names nothing.
        let system = find_str_param(&params, "system").filter(|s| !s.is_empty());
        ensure_code_names_its_system(&params, system.as_deref())?;
        if system.is_none() {
            ensure_system_can_be_inferred(state.backend(), &ctx, &params, inferred_from, &url)
                .await?;
        }
        let display = find_str_param(&params, "display");
        let original_version = find_str_param(&params, "version").or(system_version.clone());
        // `version` (or `systemVersion`) is how a bare code carries its version.
        let no_version_path = original_version.is_none().then_some("version");
        let req_version = if let Some(sys) = system.as_deref() {
            resolve_version_for_system(
                state.backend(),
                &ctx,
                sys,
                original_version.clone(),
                &force_pins,
                &effective_defaults,
                source_vs.as_ref(),
            )
            .await
        } else {
            original_version.clone()
        };
        let req = ValidateCodeRequest {
            selected_value_set_id: instance
                .and_then(|resource| resource.get("id").and_then(Value::as_str))
                .map(str::to_owned),
            url: Some(url.clone()),
            value_set_version: effective_vs_version.clone(),
            system: system.clone(),
            code: code.clone(),
            version: req_version.clone(),
            display: display.clone(),
            date: find_str_param(&params, "date"),
            include_abstract: params
                .iter()
                .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("abstract"))
                .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool())),
            input_form: Some("code".into()),
            lenient_display_validation: lenient_display,
            default_value_set_versions: default_value_set_versions.clone(),
            use_supplements: super::supplements::requested(&params),
        };
        let mut resp = ValueSetOperations::validate_code(state.backend(), &ctx, req)
            .await
            .map_err(rewrite)?;
        keep_version_of_unknown_system(
            state.backend(),
            &ctx,
            system.as_deref(),
            original_version.as_deref(),
            &mut resp,
        )
        .await;
        // When force-system-version was active for this system, suppress the
        // backend's VS-pin mismatch issues — the forced version overrides the
        // VS pin entirely.
        if let (Some(sys), Some(forced)) = (system.as_deref(), req_version.as_deref()) {
            if let Some(force_pat) = find_pin_for_system(&force_pins, sys) {
                let force_pat = force_pat.to_string();
                suppress_forced_version_mismatch(
                    state.backend(),
                    &ctx,
                    &mut resp,
                    sys,
                    &code,
                    forced,
                )
                .await;
                // When the caller's original version is incompatible with the
                // force pattern AND not a known stored CS version, the IG
                // expects a CHANGED + UNKNOWN failure pair (the suppress above
                // turned a passing validation into a success — re-fail it).
                // Drives `code-vbb-vs10-force` and `code-vbb-vsnn-force`.
                if let Some(orig) = original_version.as_deref() {
                    let satisfies = if force_pat.contains(".x") || force_pat == "x" {
                        version_satisfies_wildcard(orig, &force_pat)
                    } else {
                        orig == force_pat.as_str()
                    };
                    if !satisfies {
                        let inc_ver = source_vs
                            .as_ref()
                            .and_then(|vs| vs_include_pin_for_system(vs, sys))
                            .unwrap_or(None);
                        apply_force_caller_version_unknown_failure(
                            state.backend(),
                            &ctx,
                            &mut resp,
                            sys,
                            orig,
                            &force_pat,
                            inc_ver.as_deref(),
                            forced,
                            RequestPath::BareCode,
                        )
                        .await;
                    }
                }
            }
        }
        // When system-version (DEFAULT) applied — i.e. caller had no version,
        // VS include is versionless, and a default pin matches this system —
        // the default IS the effective VS version, so any
        // `VALUESET_VALUE_MISMATCH` from the backend's "versionless include"
        // branch is spurious. Drop it.
        if let (Some(sys), Some(default_v)) = (system.as_deref(), req_version.as_deref()) {
            let default_applied = original_version.is_none()
                && find_pin_for_system(&force_pins, sys).is_none()
                && find_pin_for_system(&effective_defaults, sys).is_some()
                && source_vs
                    .as_ref()
                    .and_then(|vs| vs_include_pin_for_system(vs, sys))
                    .map(|opt| opt.is_none())
                    .unwrap_or(false);
            if default_applied {
                suppress_default_versionless_mismatch(
                    state.backend(),
                    &ctx,
                    &mut resp,
                    sys,
                    &code,
                    default_v,
                )
                .await;
            }
        }
        // When the caller DID supply a version AND a system-version default
        // is in effect AND the VS include for this system is versionless,
        // the backend's MISMATCH_DEFAULT (warning) needs to be transformed
        // into VALUESET_VALUE_MISMATCH_CHANGED (error) — see
        // `transform_default_versionless_mismatch_to_changed` for rationale.
        // Skip when the caller's version satisfies the default pattern (e.g.
        // check-system-version=1.0.x and the caller passed 1.0.0): there's
        // no actual mismatch to report.
        if let Some(sys) = system.as_deref() {
            if let (Some(orig), Some(default_pat)) = (
                original_version.as_deref(),
                find_pin_for_system(&effective_defaults, sys),
            ) {
                let vs_versionless = source_vs
                    .as_ref()
                    .and_then(|vs| vs_include_pin_for_system(vs, sys))
                    .map(|opt| opt.is_none())
                    .unwrap_or(false);
                let no_force = find_pin_for_system(&force_pins, sys).is_none();
                let satisfies = if default_pat.contains(".x") || default_pat == "x" {
                    version_satisfies_wildcard(orig, default_pat)
                } else {
                    orig == default_pat
                };
                if vs_versionless && no_force && !satisfies {
                    let resolved_default =
                        resolve_cs_version_pattern(state.backend(), &ctx, sys, default_pat)
                            .await
                            .unwrap_or_else(|| default_pat.to_string());
                    transform_default_versionless_mismatch_to_changed(
                        state.backend(),
                        &ctx,
                        &mut resp,
                        sys,
                        &code,
                        &resolved_default,
                        orig,
                        default_pat,
                    )
                    .await;
                }
            }
        }
        // When the caller supplied no version AND a system-version default is
        // in effect AND the backend emitted UNKNOWN_CODESYSTEM_VERSION (because
        // the VS-include pinned a non-existent version), override the echoed
        // CS version with the default so the response reflects the
        // default-applied semantics rather than the latest stored CS version.
        if let Some(sys) = system.as_deref() {
            if original_version.is_none() && find_pin_for_system(&force_pins, sys).is_none() {
                if let Some(default_pat) = find_pin_for_system(&effective_defaults, sys) {
                    let resolved_default =
                        resolve_cs_version_pattern(state.backend(), &ctx, sys, default_pat)
                            .await
                            .unwrap_or_else(|| default_pat.to_string());
                    apply_default_to_unknown_version_echo(
                        state.backend(),
                        &ctx,
                        &mut resp,
                        sys,
                        &code,
                        &resolved_default,
                    )
                    .await;
                }
            }
        }
        if let Some(sys) = system.as_deref() {
            // A code the code system does not define may be in a code space
            // it reserves: a valid code, and in the value set when the
            // definition holds it.
            reserved_code_space::rescue_value_set_answer(
                state.backend(),
                &ctx,
                &supplements,
                reserved_code_space::ValueSetSource {
                    resource: source_vs.as_ref().or(instance),
                    url: &url,
                    version: effective_vs_version.as_deref(),
                    params: &params,
                    default_versions: &default_value_set_versions,
                },
                sys,
                &code,
                display.as_deref(),
                &mut resp,
            )
            .await?;
            rescue_via_supplements(
                state.backend(),
                &ctx,
                &supplements,
                sys,
                &code,
                display.as_deref(),
                &mut resp,
            )
            .await;
        }
        // `activeOnly=true` semantics — see Path 2 handling for rationale.
        let active_only = params
            .iter()
            .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("activeOnly"))
            .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        // Fall back to the stored VS version when the caller didn't supply
        // a `valueSetVersion` — keeps the not-in-vs message consistent with
        // the IG fixture's `<url>|<version>` form (mirrors the Path 2 fix).
        //
        // Synthesised `?fhir_vs` URLs are computed implicit ValueSets with no
        // stored row — the search would always return empty, so skip it
        // (iter6 VC03 fast path).
        let effective_vs_version_for_msg: Option<String> = if effective_vs_version.is_some() {
            effective_vs_version.clone()
        } else if url_is_implicit_fhir_vs {
            None
        } else {
            search_validation_value_set(
                instance,
                state.backend(),
                &ctx,
                crate::types::ResourceSearchQuery {
                    url: Some(url.clone()),
                    count: Some(1),
                    ..Default::default()
                },
            )
            .await
            .ok()
            .and_then(|mut hits| hits.pop())
            .and_then(|vs| {
                vs.get("version")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
        };
        if let Some(sys) = system.as_deref() {
            apply_active_only_inactive(
                active_only,
                &mut resp,
                &code,
                sys,
                &url,
                effective_vs_version_for_msg.as_deref(),
            );
        }
        // Capture cs_version BEFORE moving resp into build_validate_response_async,
        // so we can post-validate against the check pattern.
        let resolved_version = resp.cs_version.clone();
        let mut value = build_validate_response_versioned(
            state.backend(),
            &ctx,
            resp,
            Some(&code),
            system.as_deref(),
            None,
            RequestPath::BareCode,
            Some(&url),
            display_language.as_deref(),
            display.as_deref(),
            &supplements,
            lenient_display.unwrap_or(false),
            no_version_path,
        )
        .await;
        append_used_supplements(&mut value, &supplements);
        if let Some(sys) = system.as_deref() {
            version_report
                .finish(
                    &mut value,
                    sys,
                    resolved_version,
                    original_version.as_deref(),
                    RequestPath::BareCode,
                )
                .await;
        }
        return Ok(value);
    }

    // ── Path 2: `coding` parameter (valueCoding) ──────────────────────────────
    if let Some(value) = coding_without_code_response(&params) {
        return Ok(value);
    }
    if let Some((system, code, coding_display, coding_version)) =
        extract_coding_full(&params, "coding")
    {
        let no_version_path = coding_version.is_none().then_some("Coding.version");
        // Empty system from extract_coding means the Coding had no system
        // field. Per the IG fixtures, that should produce result=false with
        // a "Coding has no system" message rather than matching by code
        // alone.
        if system.is_empty() {
            // The IG `validation/simple-coding-no-system` fixture expects two
            // issues: an error-level not-in-vs (the code clearly isn't in the
            // VS expansion since we have no system to anchor it) plus a
            // warning-level invalid-data with the canonical
            // "Coding has no system. A code with no system has no defined
            // meaning..." text. Result is false because of the error issue.
            // Need vs_version to format the not-in-vs URL with `|version`.
            let vs_version_owned = search_validation_value_set(
                instance,
                state.backend(),
                &ctx,
                crate::types::ResourceSearchQuery {
                    url: Some(url.clone()),
                    count: Some(1),
                    ..Default::default()
                },
            )
            .await
            .ok()
            .and_then(|mut hits| {
                hits.pop().and_then(|vs| {
                    vs.get("version")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
            });
            let vs_qualified = match vs_version_owned.as_deref() {
                Some(v) => format!("{url}|{v}"),
                None => url.clone(),
            };
            return Ok(coding_without_system_response(&code, &vs_qualified));
        }
        // Coding.display takes precedence over a top-level `display` param —
        // the IG fixtures pin display via the Coding so the server can
        // report a mismatch.
        let display = coding_display.or_else(|| find_str_param(&params, "display"));
        // Coding.version > explicit `version` param > systemVersion pin.
        let original_version = coding_version
            .or_else(|| find_str_param(&params, "version"))
            .or(system_version.clone());
        let req_version = resolve_version_for_system(
            state.backend(),
            &ctx,
            &system,
            original_version.clone(),
            &force_pins,
            &effective_defaults,
            source_vs.as_ref(),
        )
        .await;
        let req = ValidateCodeRequest {
            selected_value_set_id: instance
                .and_then(|resource| resource.get("id").and_then(Value::as_str))
                .map(str::to_owned),
            url: Some(url.clone()),
            value_set_version: effective_vs_version.clone(),
            system: Some(system.clone()),
            code: code.clone(),
            version: req_version.clone(),
            display: display.clone(),
            date: find_str_param(&params, "date"),
            include_abstract: params
                .iter()
                .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("abstract"))
                .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool())),
            input_form: Some("coding".into()),
            lenient_display_validation: lenient_display,
            default_value_set_versions: default_value_set_versions.clone(),
            use_supplements: super::supplements::requested(&params),
        };
        let mut resp = ValueSetOperations::validate_code(state.backend(), &ctx, req)
            .await
            .map_err(rewrite)?;
        keep_version_of_unknown_system(
            state.backend(),
            &ctx,
            Some(&system),
            original_version.as_deref(),
            &mut resp,
        )
        .await;
        // When force-system-version was active for this system, suppress the
        // backend's VS-pin mismatch issues — the forced version overrides the
        // VS pin entirely.
        if let Some(forced) = req_version.as_deref() {
            if let Some(force_pat) = find_pin_for_system(&force_pins, &system) {
                let force_pat = force_pat.to_string();
                suppress_forced_version_mismatch(
                    state.backend(),
                    &ctx,
                    &mut resp,
                    &system,
                    &code,
                    forced,
                )
                .await;
                // When the caller's original version is incompatible with the
                // force pattern AND not a known stored CS version, the IG
                // expects a CHANGED + UNKNOWN failure pair. Drives
                // `coding-vbb-vs10-force` and `coding-vbb-vsnn-force`.
                if let Some(orig) = original_version.as_deref() {
                    let satisfies = if force_pat.contains(".x") || force_pat == "x" {
                        version_satisfies_wildcard(orig, &force_pat)
                    } else {
                        orig == force_pat.as_str()
                    };
                    if !satisfies {
                        let inc_ver = source_vs
                            .as_ref()
                            .and_then(|vs| vs_include_pin_for_system(vs, &system))
                            .unwrap_or(None);
                        apply_force_caller_version_unknown_failure(
                            state.backend(),
                            &ctx,
                            &mut resp,
                            &system,
                            orig,
                            &force_pat,
                            inc_ver.as_deref(),
                            forced,
                            RequestPath::Coding,
                        )
                        .await;
                    }
                }
            }
        }
        // When system-version (DEFAULT) applied for this system + the VS
        // include is versionless + caller had no version, the default IS the
        // effective VS version. Drop the spurious VALUESET_VALUE_MISMATCH the
        // backend emits from comparing latest-stored vs the default version.
        if let Some(default_v) = req_version.as_deref() {
            let default_applied = original_version.is_none()
                && find_pin_for_system(&force_pins, &system).is_none()
                && find_pin_for_system(&effective_defaults, &system).is_some()
                && source_vs
                    .as_ref()
                    .and_then(|vs| vs_include_pin_for_system(vs, &system))
                    .map(|opt| opt.is_none())
                    .unwrap_or(false);
            if default_applied {
                suppress_default_versionless_mismatch(
                    state.backend(),
                    &ctx,
                    &mut resp,
                    &system,
                    &code,
                    default_v,
                )
                .await;
            }
        }
        // Caller-supplied version + default-pin + versionless include →
        // transform backend mismatch into VALUESET_VALUE_MISMATCH_CHANGED.
        if let (Some(orig), Some(default_pat)) = (
            original_version.as_deref(),
            find_pin_for_system(&effective_defaults, &system),
        ) {
            let vs_versionless = source_vs
                .as_ref()
                .and_then(|vs| vs_include_pin_for_system(vs, &system))
                .map(|opt| opt.is_none())
                .unwrap_or(false);
            let no_force = find_pin_for_system(&force_pins, &system).is_none();
            let satisfies = if default_pat.contains(".x") || default_pat == "x" {
                version_satisfies_wildcard(orig, default_pat)
            } else {
                orig == default_pat
            };
            if vs_versionless && no_force && !satisfies {
                let resolved_default =
                    resolve_cs_version_pattern(state.backend(), &ctx, &system, default_pat)
                        .await
                        .unwrap_or_else(|| default_pat.to_string());
                transform_default_versionless_mismatch_to_changed(
                    state.backend(),
                    &ctx,
                    &mut resp,
                    &system,
                    &code,
                    &resolved_default,
                    orig,
                    default_pat,
                )
                .await;
            }
        }
        // No caller version + default-pin + UNKNOWN_CODESYSTEM_VERSION →
        // override echoed version with default.
        if original_version.is_none() && find_pin_for_system(&force_pins, &system).is_none() {
            if let Some(default_pat) = find_pin_for_system(&effective_defaults, &system) {
                let resolved_default =
                    resolve_cs_version_pattern(state.backend(), &ctx, &system, default_pat)
                        .await
                        .unwrap_or_else(|| default_pat.to_string());
                apply_default_to_unknown_version_echo(
                    state.backend(),
                    &ctx,
                    &mut resp,
                    &system,
                    &code,
                    &resolved_default,
                )
                .await;
            }
        }
        reserved_code_space::rescue_value_set_answer(
            state.backend(),
            &ctx,
            &supplements,
            reserved_code_space::ValueSetSource {
                resource: source_vs.as_ref().or(instance),
                url: &url,
                version: effective_vs_version.as_deref(),
                params: &params,
                default_versions: &default_value_set_versions,
            },
            &system,
            &code,
            display.as_deref(),
            &mut resp,
        )
        .await?;
        rescue_via_supplements(
            state.backend(),
            &ctx,
            &supplements,
            &system,
            &code,
            display.as_deref(),
            &mut resp,
        )
        .await;
        // `activeOnly=true` semantics — when the validated code is inactive,
        // the activeOnly filter would have excluded it from the expansion.
        // Flip result=false and add the missing not-in-vs / code-rule issues.
        // Drives the IG `validation/simple-coding-bad-code-inactive` fixture.
        let active_only = params
            .iter()
            .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("activeOnly"))
            .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        // For the not-in-vs message format, fall back to the stored VS's
        // version when the caller didn't supply one (the IG
        // `validation/simple-coding-bad-code-inactive` fixture expects the
        // message to reference `<url>|<stored-version>`, not the bare URL).
        //
        // Synthesised `?fhir_vs` URLs are computed implicit ValueSets with
        // no stored row — skip the search (iter6 fast path).
        let effective_vs_version_for_msg: Option<String> = if effective_vs_version.is_some() {
            effective_vs_version.clone()
        } else if url_is_implicit_fhir_vs {
            None
        } else {
            search_validation_value_set(
                instance,
                state.backend(),
                &ctx,
                crate::types::ResourceSearchQuery {
                    url: Some(url.clone()),
                    count: Some(1),
                    ..Default::default()
                },
            )
            .await
            .ok()
            .and_then(|mut hits| hits.pop())
            .and_then(|vs| {
                vs.get("version")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
        };
        apply_active_only_inactive(
            active_only,
            &mut resp,
            &code,
            &system,
            &url,
            effective_vs_version_for_msg.as_deref(),
        );
        let resolved_version = resp.cs_version.clone();
        let mut value = build_validate_response_versioned(
            state.backend(),
            &ctx,
            resp,
            Some(&code),
            Some(&system),
            None,
            RequestPath::Coding,
            Some(&url),
            display_language.as_deref(),
            display.as_deref(),
            &supplements,
            lenient_display.unwrap_or(false),
            no_version_path,
        )
        .await;
        append_used_supplements(&mut value, &supplements);
        version_report
            .finish(
                &mut value,
                &system,
                resolved_version,
                original_version.as_deref(),
                RequestPath::Coding,
            )
            .await;
        return Ok(value);
    }

    // ── Path 3: `codeableConcept` parameter (true if any coding is in the ValueSet) ──
    if let Some(cc) = find_codeable_concept_param(&params) {
        // The codings that can be validated (`codings`), and where each one
        // stands in the CodeableConcept (`positions`): a coding with no
        // system or no code is reported on its own, and the issues of the
        // others keep naming them by their place in the request.
        let cc_inputs = codeable_concept_codings(&cc);
        let (positions, codings): (Vec<usize>, Vec<(String, String)>) = cc_inputs
            .iter()
            .filter_map(|input| {
                let (system, code) = input.pair()?;
                Some((input.index, (system.to_string(), code.to_string())))
            })
            .unzip();
        let cc_value = Some(cc);
        // Capture per-coding `display` and `version` from the original
        // CodeableConcept. `display` is used for the IG `permutations/bad-cc*`
        // text format; `version` is needed so the per-coding CS version check
        // fires correctly (the coding's version is NOT a top-level parameter).
        let coding_entries = cc_value
            .as_ref()
            .and_then(coding_entries_from_codeable_concept);
        // Keep-first per (system,code): when a CodeableConcept carries two
        // codings sharing the same (system,code) but different display/version
        // (e.g. `overload/validate-good2a`), first-wins coding selection must
        // echo the FIRST coding's display/version, so these maps must retain the
        // first occurrence, not the last (`.collect()` would keep the last).
        let coding_displays: std::collections::HashMap<(String, String), String> = coding_entries
            .as_ref()
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| {
                        let s = c.get("system").and_then(|v| v.as_str())?.to_string();
                        let cd = c.get("code").and_then(|v| v.as_str())?.to_string();
                        let d = c.get("display").and_then(|v| v.as_str())?.to_string();
                        Some(((s, cd), d))
                    })
                    .fold(std::collections::HashMap::new(), |mut m, (k, v)| {
                        m.entry(k).or_insert(v);
                        m
                    })
            })
            .unwrap_or_default();
        let coding_versions: std::collections::HashMap<(String, String), String> = coding_entries
            .as_ref()
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| {
                        let s = c.get("system").and_then(|v| v.as_str())?.to_string();
                        let cd = c.get("code").and_then(|v| v.as_str())?.to_string();
                        let v = c.get("version").and_then(|v| v.as_str())?.to_string();
                        Some(((s, cd), v))
                    })
                    .fold(std::collections::HashMap::new(), |mut m, (k, v)| {
                        m.entry(k).or_insert(v);
                        m
                    })
            })
            .unwrap_or_default();
        // The IG fixtures expect the FIRST matching coding to win (when several
        // codings in a CodeableConcept all validate, the response echoes the
        // first one in input order, matching the reference server's
        // document-order processing). Iterate forward and return on the first
        // "yes".
        //
        // Also track per-coding `unknown-code` failures (codes that don't
        // exist in their CS) so we can surface them in the response even when
        // a different coding succeeds. The IG `permutations/simple-bad-cc2-*`
        // fixtures expect: when a CC has BOTH a bad coding (unknown CS code)
        // AND a good coding, the response echoes the good coding's metadata
        // (code/display/system/version) but `result=false` and surfaces the
        // bad coding's `Unknown_Code_in_Version` error +
        // `None_of_the_provided_codes_are_in_the_value_set_one` info.
        let cc_req_version = find_str_param(&params, "version").or(system_version.clone());
        // Map (system, code) → original CC index so per-coding failure issues
        // reference `CodeableConcept.coding[N]` with the input order's N. Keep
        // the FIRST occurrence to match first-wins coding selection.
        let coding_index: std::collections::HashMap<(String, String), usize> = codings
            .iter()
            .enumerate()
            .fold(std::collections::HashMap::new(), |mut m, (i, (s, c))| {
                m.entry((s.clone(), c.clone())).or_insert(i);
                m
            });
        ensure_fan_out_within_limit(codings.len(), shared_param_bytes(&params))?;
        // `Unknown_Code_in_Version` as the value set reported it for a coding.
        let mut unknown_in_version: std::collections::HashMap<(String, String), String> =
            std::collections::HashMap::new();
        // The codings whose code is in a code space its code system
        // reserves: valid codes that the code system does not define.
        let mut reserved_codings: HashSet<(String, String)> = HashSet::new();
        // Read once for the request, at the first such coding.
        let mut reserved_in_value_set = reserved_code_space::ReservedInValueSet::new(
            reserved_code_space::ValueSetSource {
                resource: source_vs.as_ref().or(instance),
                url: &url,
                version: effective_vs_version.as_deref(),
                params: &params,
                default_versions: &default_value_set_versions,
            },
            &supplements,
        );
        for (system, code) in codings.clone().into_iter() {
            // Prefer the per-coding version (embedded in the CC) over the
            // top-level `version` parameter so that version-mismatch detection
            // fires correctly for each coding.
            let original_version = coding_versions
                .get(&(system.clone(), code.clone()))
                .cloned()
                .or(cc_req_version.clone());
            let per_coding_version = resolve_version_for_system(
                state.backend(),
                &ctx,
                &system,
                original_version.clone(),
                &force_pins,
                &effective_defaults,
                source_vs.as_ref(),
            )
            .await;
            // Plumb the per-coding display down to the backend so it can emit
            // an `invalid-display` issue when the supplied display doesn't
            // match any of the concept's display/designation values. The IG
            // `validation/simple-codeableconcept-bad-display(W)` fixtures
            // expect this validation to fire just like the bare-Coding path.
            let coding_display_for_req = coding_displays
                .get(&(system.clone(), code.clone()))
                .cloned();
            let req = ValidateCodeRequest {
                selected_value_set_id: instance
                    .and_then(|resource| resource.get("id").and_then(Value::as_str))
                    .map(str::to_owned),
                url: Some(url.clone()),
                value_set_version: effective_vs_version.clone(),
                system: Some(system.clone()),
                code: code.clone(),
                version: per_coding_version.clone(),
                display: coding_display_for_req.clone(),
                date: find_str_param(&params, "date"),
                include_abstract: params
                    .iter()
                    .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("abstract"))
                    .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool())),
                input_form: Some("codeableConcept".into()),
                lenient_display_validation: lenient_display,
                default_value_set_versions: default_value_set_versions.clone(),
                use_supplements: super::supplements::requested(&params),
            };
            let mut resp = ValueSetOperations::validate_code(state.backend(), &ctx, req)
                .await
                .map_err(rewrite)?;
            // As for a `code` or a `coding`: a code in a code space its code
            // system reserves is a valid code. Read only for a coding the
            // backend did not find.
            let reserved = reserved_in_value_set
                .rescue(
                    state.backend(),
                    &ctx,
                    &system,
                    &code,
                    coding_display_for_req.as_deref(),
                    &mut resp,
                )
                .await?;
            if reserved {
                reserved_codings.insert((system.clone(), code.clone()));
            }
            // When force-system-version was active for this system, suppress
            // the backend's VS-pin mismatch issues for this coding.
            if let Some(forced) = per_coding_version.as_deref() {
                if let Some(force_pat) = find_pin_for_system(&force_pins, &system) {
                    let force_pat = force_pat.to_string();
                    suppress_forced_version_mismatch(
                        state.backend(),
                        &ctx,
                        &mut resp,
                        &system,
                        &code,
                        forced,
                    )
                    .await;
                    // When the per-coding original version is incompatible with
                    // the force pattern AND not a known stored CS version, the
                    // IG expects a CHANGED + UNKNOWN failure pair. Drives
                    // `codeableconcept-vbb-vs10-force` and
                    // `codeableconcept-vbb-vsnn-force`.
                    if let Some(orig) = original_version.as_deref() {
                        let satisfies = if force_pat.contains(".x") || force_pat == "x" {
                            version_satisfies_wildcard(orig, &force_pat)
                        } else {
                            orig == force_pat.as_str()
                        };
                        if !satisfies {
                            let inc_ver = source_vs
                                .as_ref()
                                .and_then(|vs| vs_include_pin_for_system(vs, &system))
                                .unwrap_or(None);
                            apply_force_caller_version_unknown_failure(
                                state.backend(),
                                &ctx,
                                &mut resp,
                                &system,
                                orig,
                                &force_pat,
                                inc_ver.as_deref(),
                                forced,
                                RequestPath::CodeableConcept,
                            )
                            .await;
                        }
                    }
                }
            }
            // When system-version (DEFAULT) applied for this coding's system +
            // the VS include is versionless + this coding had no version, the
            // default IS the effective VS version. Drop the spurious
            // VALUESET_VALUE_MISMATCH from the backend.
            if let Some(default_v) = per_coding_version.as_deref() {
                let default_applied = original_version.is_none()
                    && find_pin_for_system(&force_pins, &system).is_none()
                    && find_pin_for_system(&effective_defaults, &system).is_some()
                    && source_vs
                        .as_ref()
                        .and_then(|vs| vs_include_pin_for_system(vs, &system))
                        .map(|opt| opt.is_none())
                        .unwrap_or(false);
                if default_applied {
                    suppress_default_versionless_mismatch(
                        state.backend(),
                        &ctx,
                        &mut resp,
                        &system,
                        &code,
                        default_v,
                    )
                    .await;
                }
            }
            // Per-coding caller-supplied version + default-pin + versionless
            // include → transform mismatch into VALUESET_VALUE_MISMATCH_CHANGED.
            if let (Some(orig), Some(default_pat)) = (
                original_version.as_deref(),
                find_pin_for_system(&effective_defaults, &system),
            ) {
                let vs_versionless = source_vs
                    .as_ref()
                    .and_then(|vs| vs_include_pin_for_system(vs, &system))
                    .map(|opt| opt.is_none())
                    .unwrap_or(false);
                let no_force = find_pin_for_system(&force_pins, &system).is_none();
                let satisfies = if default_pat.contains(".x") || default_pat == "x" {
                    version_satisfies_wildcard(orig, default_pat)
                } else {
                    orig == default_pat
                };
                if vs_versionless && no_force && !satisfies {
                    let resolved_default =
                        resolve_cs_version_pattern(state.backend(), &ctx, &system, default_pat)
                            .await
                            .unwrap_or_else(|| default_pat.to_string());
                    transform_default_versionless_mismatch_to_changed(
                        state.backend(),
                        &ctx,
                        &mut resp,
                        &system,
                        &code,
                        &resolved_default,
                        orig,
                        default_pat,
                    )
                    .await;
                }
            }
            // No caller version + default-pin + UNKNOWN_CODESYSTEM_VERSION →
            // override echoed version with default.
            if original_version.is_none() && find_pin_for_system(&force_pins, &system).is_none() {
                if let Some(default_pat) = find_pin_for_system(&effective_defaults, &system) {
                    let resolved_default =
                        resolve_cs_version_pattern(state.backend(), &ctx, &system, default_pat)
                            .await
                            .unwrap_or_else(|| default_pat.to_string());
                    apply_default_to_unknown_version_echo(
                        state.backend(),
                        &ctx,
                        &mut resp,
                        &system,
                        &code,
                        &resolved_default,
                    )
                    .await;
                }
            }
            // Treat a coding as "in VS" when either:
            //   - the backend confirmed it (`resp.result == true`), OR
            //   - the only error is `invalid-display` (i.e. the code+system
            //     was found in the VS expansion, but the supplied display
            //     didn't match any of the concept's display/designation
            //     values). The IG `validation/complex-codeableconcept-full`
            //     fixture expects this case to suppress the generic
            //     `TX_GENERAL_CC_ERROR_MESSAGE` + per-coding `this-code-not-in-vs`
            //     for the in-VS coding, and emit the `Display_Name_for_*`
            //     `invalid-display` issue instead.
            let in_vs_bad_display_only = !resp.result
                && resp.issues.iter().any(|i| i.tx_code == "invalid-display")
                && !resp.issues.iter().any(|i| {
                    matches!(
                        i.tx_code.as_str(),
                        "not-in-vs"
                            | "this-code-not-in-vs"
                            | "invalid-code"
                            | "not-found"
                            | "vs-invalid"
                    )
                });
            if resp.result || in_vs_bad_display_only {
                let resolved_version = resp.cs_version.clone();
                let coding_display = coding_displays
                    .get(&(system.clone(), code.clone()))
                    .cloned();
                // ── Walk remaining codings (those we haven't reached yet in
                // reverse iteration, i.e. earlier in input order) and check
                // for hard `unknown-code` failures. If any exist, the IG
                // `permutations/simple-bad-cc2-*` fixtures expect us to echo
                // THIS coding's metadata but mark result=false and surface
                // the bad coding's issues.
                let success_idx = coding_index
                    .get(&(system.clone(), code.clone()))
                    .copied()
                    .unwrap_or(0);
                let mut accumulated_issues: Vec<ValidationIssue> = Vec::new();
                // Issues of the other codings that do not change the result.
                let mut unchecked_issues: Vec<ValidationIssue> = Vec::new();
                let vs_version_owned = search_validation_value_set(
                    instance,
                    state.backend(),
                    &ctx,
                    crate::types::ResourceSearchQuery {
                        url: Some(url.clone()),
                        version: vs_version.clone(),
                        count: Some(1),
                        ..Default::default()
                    },
                )
                .await
                .ok()
                .and_then(|mut hits| {
                    hits.pop().and_then(|vs| {
                        vs.get("version")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    })
                });
                let url_with_version = match vs_version_owned.as_deref() {
                    Some(v) => format!("{url}|{v}"),
                    None => url.clone(),
                };
                for (other_idx, (other_system, other_code)) in codings.iter().enumerate() {
                    if other_idx == success_idx {
                        continue;
                    }
                    let cs_exists = state
                        .backend()
                        .code_system_exists(&ctx, other_system)
                        .await
                        .unwrap_or(false);
                    if !cs_exists {
                        // The value set has another coding of the concept, so
                        // this one is not why anything fails: it is not in
                        // the value set, and its code system could not be
                        // checked.
                        let position = positions[other_idx];
                        let code_path = format!("{}.code", cc_coding_path(position));
                        let system_path = format!("{}.system", cc_coding_path(position));
                        unchecked_issues.push(ValidationIssue {
                            severity: "information".into(),
                            fhir_code: "code-invalid".into(),
                            tx_code: "this-code-not-in-vs".into(),
                            text: format!(
                                "The provided code '{other_system}#{other_code}' was not found \
                                 in the value set '{url_with_version}'"
                            ),
                            expression: Some(code_path.clone()),
                            location: Some(code_path),
                            message_id: Some(
                                "None_of_the_provided_codes_are_in_the_value_set_one".into(),
                            ),
                        });
                        unchecked_issues.push(ValidationIssue {
                            severity: "warning".into(),
                            fhir_code: "not-found".into(),
                            tx_code: "not-found".into(),
                            text: format!(
                                "A definition for CodeSystem '{other_system}' could not be \
                                 found, so the coding could not be checked"
                            ),
                            expression: Some(system_path.clone()),
                            location: Some(system_path),
                            message_id: Some("UNKNOWN_CODESYSTEM_CODING_NOT_CHECKED".into()),
                        });
                        continue;
                    }
                    let cs_version = state
                        .backend()
                        .code_system_version_for_url(&ctx, other_system)
                        .await
                        .ok()
                        .flatten();
                    // Per-coding lookup: does the code exist in the CS at all?
                    let req = ValidateCodeRequest {
                        selected_value_set_id: None,
                        url: None,
                        value_set_version: None,
                        system: Some(other_system.clone()),
                        code: other_code.clone(),
                        version: None,
                        display: None,
                        date: None,
                        include_abstract: None,
                        input_form: None,
                        lenient_display_validation: None,
                        default_value_set_versions: std::collections::HashMap::new(),
                        use_supplements: Vec::new(),
                    };
                    let code_in_cs =
                        CodeSystemOperations::validate_code(state.backend(), &ctx, req)
                            .await
                            .map(|r| r.result)
                            .unwrap_or(false);
                    // A code in a code space its code system reserves is a
                    // code of it, wherever the coding stands, and whether
                    // the value set holds it is read from the definition.
                    let reserved_member = if code_in_cs {
                        None
                    } else {
                        reserved_in_value_set
                            .member(
                                state.backend(),
                                &ctx,
                                other_system,
                                coding_versions
                                    .get(&(other_system.clone(), other_code.clone()))
                                    .map(String::as_str),
                                other_code,
                            )
                            .await?
                            .map(|(_, member)| member)
                    };
                    if let Some(true) = reserved_member {
                        continue;
                    }
                    if code_in_cs || reserved_member.is_some() {
                        // A code of its code system that the value set does
                        // not have: the concept is in the value set through
                        // another coding, so this is a note on this coding.
                        // The codings before the one that was found have
                        // been looked for already; the ones after it have
                        // not.
                        let in_value_set =
                            reserved_member.is_none() && other_idx > success_idx && {
                                let req = ValidateCodeRequest {
                                    selected_value_set_id: instance
                                        .and_then(|resource| {
                                            resource.get("id").and_then(Value::as_str)
                                        })
                                        .map(str::to_owned),
                                    url: Some(url.clone()),
                                    value_set_version: effective_vs_version.clone(),
                                    system: Some(other_system.clone()),
                                    code: other_code.clone(),
                                    version: coding_versions
                                        .get(&(other_system.clone(), other_code.clone()))
                                        .cloned(),
                                    display: None,
                                    date: find_str_param(&params, "date"),
                                    include_abstract: None,
                                    input_form: Some("codeableConcept".into()),
                                    lenient_display_validation: None,
                                    default_value_set_versions: default_value_set_versions.clone(),
                                    use_supplements: super::supplements::requested(&params),
                                };
                                // A failure to answer is not a finding.
                                ValueSetOperations::validate_code(state.backend(), &ctx, req)
                                    .await
                                    .map(|r| {
                                        r.result
                                            || !r.issues.iter().any(|i| i.tx_code == "not-in-vs")
                                    })
                                    .unwrap_or(true)
                            };
                        if !in_value_set {
                            let code_path =
                                format!("{}.code", cc_coding_path(positions[other_idx]));
                            unchecked_issues.push(ValidationIssue {
                                severity: "information".into(),
                                fhir_code: "code-invalid".into(),
                                tx_code: "this-code-not-in-vs".into(),
                                text: format!(
                                    "The provided code '{other_system}#{other_code}' was not \
                                     found in the value set '{url_with_version}'"
                                ),
                                expression: Some(code_path.clone()),
                                location: Some(code_path),
                                message_id: Some(
                                    "None_of_the_provided_codes_are_in_the_value_set_one".into(),
                                ),
                            });
                        }
                        continue;
                    }
                    // Hard failure: emit `Unknown_Code_in_Version` error +
                    // `None_of_the_provided_codes_are_in_the_value_set_one` info.
                    let cs_text = match cs_version.as_deref() {
                        Some(v) => format!(
                            "Unknown code '{other_code}' in the CodeSystem \
                             '{other_system}' version '{v}'"
                        ),
                        None => format!(
                            "Unknown code '{other_code}' in the CodeSystem '{other_system}'"
                        ),
                    };
                    accumulated_issues.push(ValidationIssue {
                        severity: "error".into(),
                        fhir_code: "code-invalid".into(),
                        tx_code: "invalid-code".into(),
                        text: cs_text,
                        expression: Some(format!(
                            "CodeableConcept.coding[{}].code",
                            positions[other_idx]
                        )),
                        location: None,
                        message_id: Some("Unknown_Code_in_Version".into()),
                    });
                    let other_disp =
                        coding_displays.get(&(other_system.clone(), other_code.clone()));
                    let other_ver =
                        coding_versions.get(&(other_system.clone(), other_code.clone()));
                    let qualified = match (other_ver, other_disp) {
                        (Some(v), Some(d)) => {
                            format!("{other_system}|{v}#{other_code} ('{d}')")
                        }
                        (Some(v), None) => format!("{other_system}|{v}#{other_code}"),
                        (None, Some(d)) => format!("{other_system}#{other_code} ('{d}')"),
                        (None, None) => format!("{other_system}#{other_code}"),
                    };
                    accumulated_issues.push(ValidationIssue {
                        severity: "information".into(),
                        fhir_code: "code-invalid".into(),
                        tx_code: "this-code-not-in-vs".into(),
                        text: format!(
                            "The provided code '{qualified}' was not found in the \
                             value set '{url_with_version}'"
                        ),
                        expression: Some(format!(
                            "CodeableConcept.coding[{}].code",
                            positions[other_idx]
                        )),
                        location: None,
                        message_id: Some(
                            "None_of_the_provided_codes_are_in_the_value_set_one".into(),
                        ),
                    });
                }
                let has_bad_codings = !accumulated_issues.is_empty();
                let mut hybrid_resp = resp.clone();
                // An inactive coding is reported on that coding: the one
                // that was validated at its own index, and every other
                // inactive coding of the concept at its index too (the IG
                // `inactive-4-validate` / `inactive-5-validate` cases).
                let coding_path = |index: usize| format!("CodeableConcept.coding[{index}]");
                for issue in &mut hybrid_resp.issues {
                    if issue.message_id.as_deref() == Some("INACTIVE_CONCEPT_FOUND")
                        && issue.expression.as_deref() == Some("Coding")
                    {
                        issue.expression = Some(coding_path(positions[success_idx]));
                        issue.location = Some(coding_path(positions[success_idx]));
                    }
                }
                if codings.len() > 1 {
                    let inactive_others = inactive_other_codings(
                        state.backend(),
                        &ctx,
                        &codings,
                        success_idx,
                        (system.as_str(), code.as_str()),
                    )
                    .await;
                    for (other_idx, other_code) in inactive_others {
                        hybrid_resp.issues.push(ValidationIssue {
                            severity: "warning".into(),
                            fhir_code: "business-rule".into(),
                            tx_code: "code-comment".into(),
                            text: format!(
                                "The concept '{other_code}' has a status of inactive and its use should be reviewed"
                            ),
                            expression: Some(coding_path(positions[other_idx])),
                            location: Some(coding_path(positions[other_idx])),
                            message_id: Some("INACTIVE_CONCEPT_FOUND".into()),
                        });
                    }
                }
                hybrid_resp.issues.extend(unchecked_issues);
                hybrid_resp
                    .issues
                    .extend(cc_problem_issues(&cc_inputs, &url_with_version));
                if has_bad_codings {
                    hybrid_resp.result = false;
                    hybrid_resp.issues.extend(accumulated_issues);
                    // Promote the first error issue's text to `message`
                    // (matches IG fixture: top-level `message` echoes the
                    // unknown-code error text).
                    if let Some(first_err) =
                        hybrid_resp.issues.iter().find(|i| i.severity == "error")
                    {
                        hybrid_resp.message = Some(first_err.text.clone());
                    }
                }
                let no_version_path = (!coding_versions
                    .contains_key(&(system.clone(), code.clone())))
                .then(|| format!("{}.version", cc_coding_path(positions[success_idx])));
                let mut value = build_validate_response_versioned(
                    state.backend(),
                    &ctx,
                    hybrid_resp,
                    Some(&code),
                    Some(&system),
                    cc_value.as_ref(),
                    RequestPath::CodeableConcept,
                    Some(&url),
                    display_language.as_deref(),
                    coding_display.as_deref(),
                    &supplements,
                    lenient_display.unwrap_or(false),
                    no_version_path.as_deref(),
                )
                .await;
                append_used_supplements(&mut value, &supplements);
                version_report
                    .finish(
                        &mut value,
                        &system,
                        resolved_version,
                        coding_versions
                            .get(&(system.clone(), code.clone()))
                            .map(String::as_str),
                        RequestPath::CodeableConcept,
                    )
                    .await;
                return Ok(value);
            }
            // Propagate version-mismatch failures — they carry the correct
            // VALUESET_VALUE_MISMATCH / UNKNOWN_CODESYSTEM_VERSION issues and
            // must not be replaced by the generic "no valid coding" fallback.
            //
            // Two trigger conditions:
            //   1. tx_code == "vs-invalid"  → the original mismatch path
            //      (multi-version overload, regex-bad VS pin, …).
            //   2. message_id == "UNKNOWN_CODESYSTEM_VERSION" AND this is a
            //      single-coding CC  → fired by `detect_vs_pin_unknown` in the
            //      SQLite backend when the VS include pins a CS version that
            //      doesn't exist (e.g. the `version-w-bad` fixture pins
            //      `version="1"` against a CS that only has `1.0.0` / `1.2.0`).
            //      Without this, the CC path drops the diagnostic and emits
            //      the generic `TX_GENERAL_CC_ERROR_MESSAGE` instead — the IG
            //      `codeableconcept-vnn-vs1wb` family expects the
            //      `UNKNOWN_CODESYSTEM_VERSION` issue + `x-caused-by-unknown-system`
            //      parameter. Limited to single-coding to avoid short-circuiting
            //      the reverse loop before a later (good) coding gets visited
            //      in multi-coding CCs.
            let has_unknown_cs_version = codings.len() == 1
                && resp
                    .issues
                    .iter()
                    .any(|i| i.message_id.as_deref() == Some("UNKNOWN_CODESYSTEM_VERSION"));
            if resp.issues.iter().any(|i| i.tx_code == "vs-invalid") || has_unknown_cs_version {
                let resolved_version = resp.cs_version.clone();
                let coding_display = coding_displays
                    .get(&(system.clone(), code.clone()))
                    .cloned();
                let mut value = build_validate_response_async(
                    state.backend(),
                    &ctx,
                    resp,
                    Some(&code),
                    Some(&system),
                    cc_value.as_ref(),
                    RequestPath::CodeableConcept,
                    Some(&url),
                    display_language.as_deref(),
                    coding_display.as_deref(),
                    &supplements,
                    lenient_display.unwrap_or(false),
                )
                .await;
                append_used_supplements(&mut value, &supplements);
                version_report
                    .finish(
                        &mut value,
                        &system,
                        resolved_version,
                        coding_versions
                            .get(&(system.clone(), code.clone()))
                            .map(String::as_str),
                        RequestPath::CodeableConcept,
                    )
                    .await;
                return Ok(value);
            }
            // Display-only failure: the coding's code+system matched the VS
            // but the supplied display didn't match the concept's known
            // displays/designations. The IG
            // `validation/simple-codeableconcept-bad-display(W)` fixtures
            // (single-coding CC) expect this coding to win — echo its data
            // with the backend-emitted `invalid-display` issue intact.
            //
            // Limited to the single-coding case so multi-coding CCs (e.g.
            // `complex-codeableconcept-full`) still fall through to the
            // comprehensive issue-collection path below.
            //
            // Detected by: (a) we have an `invalid-display` issue, and
            // (b) we don't also have a "code not in VS" / "code not in CS"
            // failure (which would mean the code itself didn't validate).
            let has_invalid_display = resp.issues.iter().any(|i| i.tx_code == "invalid-display");
            let has_real_failure = resp.issues.iter().any(|i| {
                matches!(
                    i.tx_code.as_str(),
                    "not-in-vs" | "this-code-not-in-vs" | "invalid-code" | "not-found"
                )
            });
            if codings.len() == 1 && has_invalid_display && !has_real_failure {
                let coding_display = coding_displays
                    .get(&(system.clone(), code.clone()))
                    .cloned();
                let mut value = build_validate_response_async(
                    state.backend(),
                    &ctx,
                    resp,
                    Some(&code),
                    Some(&system),
                    cc_value.as_ref(),
                    RequestPath::CodeableConcept,
                    Some(&url),
                    display_language.as_deref(),
                    coding_display.as_deref(),
                    &supplements,
                    lenient_display.unwrap_or(false),
                )
                .await;
                append_used_supplements(&mut value, &supplements);
                return Ok(value);
            }
            // The value set looked the code up in a version of its own (the
            // one it takes its codes from) and the code is not in it: keep
            // what it said, for the answer below.
            if let Some(issue) = resp
                .issues
                .iter()
                .find(|i| i.message_id.as_deref() == Some("Unknown_Code_in_Version"))
            {
                unknown_in_version.insert((system.clone(), code.clone()), issue.text.clone());
            }
        }

        // No coding matched. The IG `permutations/bad-cc*` fixtures expect:
        //   1. one error code-invalid/not-in-vs "No valid coding was found ..."
        //   2. per-coding error code-invalid/invalid-code "Unknown code 'X' in
        //      the CodeSystem 'sys' version 'Y'" when the code isn't in CS
        //   3. per-coding info code-invalid/this-code-not-in-vs "The provided
        //      code 'sys#code ('Display')' was not found in the value set ..."
        let vs_resource = search_validation_value_set(
            instance,
            state.backend(),
            &ctx,
            crate::types::ResourceSearchQuery {
                url: Some(url.clone()),
                version: vs_version.clone(),
                count: Some(1),
                ..Default::default()
            },
        )
        .await
        .ok()
        .and_then(|mut hits| hits.pop());
        let vs_version_owned = vs_resource
            .as_ref()
            .and_then(|vs| vs.get("version"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let url_with_version = match vs_version_owned.as_deref() {
            Some(v) => format!("{url}|{v}"),
            None => url.clone(),
        };
        // The code systems the value set itself includes. A coding of one of
        // these that the server does not have may well be in the value set:
        // the unknown code system is then why the result is false.
        let included_systems: std::collections::HashSet<&str> = vs_resource
            .as_ref()
            .and_then(|vs| vs.get("compose"))
            .and_then(|c| c.get("include"))
            .and_then(|i| i.as_array())
            .map(|includes| {
                includes
                    .iter()
                    .filter_map(|inc| inc.get("system").and_then(|s| s.as_str()))
                    .collect()
            })
            .unwrap_or_default();

        // `valueset-membership-only=true` (IG
        // `validation/complex-codeableconcept-vsonly`) tells the server to
        // report only VS-membership issues; per-CodeSystem diagnostics
        // (`Unknown_Code_in_Version`, `UNKNOWN_CODESYSTEM`) are suppressed.
        let membership_only = params
            .iter()
            .find(|p| p.get("name").and_then(|v| v.as_str()) == Some("valueset-membership-only"))
            .and_then(|p| p.get("valueBoolean").and_then(|v| v.as_bool()))
            .unwrap_or(false);

        // TX_GENERAL_CC_ERROR_MESSAGE: top-level "no valid coding" error.
        // The IG fixtures do NOT expect location or expression on this issue.
        let mut issues: Vec<ValidationIssue> = vec![ValidationIssue {
            severity: "error".into(),
            fhir_code: "code-invalid".into(),
            tx_code: "not-in-vs".into(),
            text: format!("No valid coding was found for the value set '{url_with_version}'"),
            expression: None,
            location: None,
            message_id: Some("TX_GENERAL_CC_ERROR_MESSAGE".into()),
        }];

        // For each coding, emit per-coding issues based on whether the
        // CodeSystem and code exist.
        // Track unknown CSes (per-coding) so we can emit `x-unknown-system`
        // and the per-CS `UNKNOWN_CODESYSTEM` issue once per coding when the
        // referenced CS isn't stored.
        // Unknown code systems the value set does not include (the result is
        // false anyway), and those it does (they may be why it is false).
        let mut unknown_systems: Vec<String> = Vec::new();
        let mut causing_systems: Vec<String> = Vec::new();
        for (idx, (system, code)) in codings.iter().enumerate() {
            let idx = positions[idx];
            // Use a real existence check (cached `SELECT EXISTS(...)`) rather
            // than relying on `code_system_version_for_url` — a stored CS that
            // has no `version` field would otherwise look "unknown" here.
            let cs_exists = state
                .backend()
                .code_system_exists(&ctx, system)
                .await
                .unwrap_or(false);
            // Look up the CS version for messaging (best-effort; may be None
            // even when cs_exists=true if the CS has no `version` field).
            let cs_version = state
                .backend()
                .code_system_version_for_url(&ctx, system)
                .await
                .ok()
                .flatten();
            // Per-coding lookup: does the code exist in the CS at all?
            let code_in_cs = if reserved_codings.contains(&(system.clone(), code.clone())) {
                true
            } else if cs_exists {
                let req = ValidateCodeRequest {
                    selected_value_set_id: None,
                    url: None,
                    value_set_version: None,
                    system: Some(system.clone()),
                    code: code.clone(),
                    version: None,
                    display: None,
                    date: None,
                    include_abstract: None,
                    input_form: None,
                    lenient_display_validation: None,
                    default_value_set_versions: std::collections::HashMap::new(),
                    use_supplements: Vec::new(),
                };
                CodeSystemOperations::validate_code(state.backend(), &ctx, req)
                    .await
                    .map(|r| r.result)
                    .unwrap_or(false)
            } else {
                false
            };

            let reported = unknown_in_version.get(&(system.clone(), code.clone()));
            if cs_exists && (!code_in_cs || reported.is_some()) && !membership_only {
                let cs_text = match (reported, cs_version.as_deref()) {
                    (Some(text), _) => text.clone(),
                    (None, Some(v)) => {
                        format!("Unknown code '{code}' in the CodeSystem '{system}' version '{v}'")
                    }
                    (None, None) => format!("Unknown code '{code}' in the CodeSystem '{system}'"),
                };
                issues.push(ValidationIssue {
                    severity: "error".into(),
                    fhir_code: "code-invalid".into(),
                    tx_code: "invalid-code".into(),
                    text: cs_text,
                    expression: Some(format!("CodeableConcept.coding[{idx}].code")),
                    location: None,
                    message_id: Some("Unknown_Code_in_Version".into()),
                });
            } else if !cs_exists && !membership_only {
                // CS not found: emit per-coding UNKNOWN_CODESYSTEM issue. Per
                // IG fixture (validation/simple-codeableconcept-bad-system),
                // text quotes the CS URL with single-quotes. Location goes
                // on .system, expression too.
                //
                // When the coding carries a `version` for the unknown system,
                // the IG `simple-codeableconcept-bad-version2` fixture expects
                // the version-aware variant `UNKNOWN_CODESYSTEM_VERSION_NONE`
                // with text "...version 'X' could not be found ... No versions
                // of this code system are known". The `_NONE` suffix marks the
                // case where the system itself is unknown (zero stored
                // versions), distinguishing it from `UNKNOWN_CODESYSTEM_VERSION`
                // (the system exists but the requested version doesn't).
                let coding_version = coding_versions
                    .get(&(system.clone(), code.clone()))
                    .cloned();
                let (text, message_id) = match coding_version.as_deref() {
                    Some(v) => (
                        format!(
                            "A definition for CodeSystem '{system}' version '{v}' could not be found, \
                             so the code cannot be validated. No versions of this code system are known"
                        ),
                        "UNKNOWN_CODESYSTEM_VERSION_NONE",
                    ),
                    None => (
                        format!(
                            "A definition for CodeSystem '{system}' could not be found, so the code cannot be validated"
                        ),
                        "UNKNOWN_CODESYSTEM",
                    ),
                };
                let loc = format!("CodeableConcept.coding[{idx}].system");
                issues.push(ValidationIssue {
                    severity: "error".into(),
                    fhir_code: "not-found".into(),
                    tx_code: "not-found".into(),
                    text,
                    expression: Some(loc.clone()),
                    location: Some(loc),
                    message_id: Some(message_id.into()),
                });
                // Every unknown code system is named, once.
                if included_systems.contains(system.as_str()) {
                    if !causing_systems.contains(system) {
                        causing_systems.push(system.clone());
                    }
                    // Whether this coding is in the value set cannot be said.
                    continue;
                }
                if !unknown_systems.contains(system) {
                    unknown_systems.push(system.clone());
                }
            }

            // Per-coding "this code wasn't in VS" issue. The IG fixtures expect
            // severity=information and tx_code=this-code-not-in-vs.
            let display = coding_displays.get(&(system.clone(), code.clone()));
            // Include the coding's version (when present) in the qualified
            // form, per the IG `simple-codeableconcept-bad-version2` fixture
            // which expects `system|version#code` for codings that carry an
            // explicit version. Versionless codings still use `system#code`.
            let coding_version_for_qual = coding_versions.get(&(system.clone(), code.clone()));
            let qualified = match (coding_version_for_qual, display) {
                (Some(v), Some(d)) => format!("{system}|{v}#{code} ('{d}')"),
                (Some(v), None) => format!("{system}|{v}#{code}"),
                (None, Some(d)) => format!("{system}#{code} ('{d}')"),
                (None, None) => format!("{system}#{code}"),
            };
            // For unknown systems, expression also goes to a location[] entry
            // (matches IG `simple-codeableconcept-bad-version2` which has both
            // location and expression on the not-in-vs issue).
            let coding_loc = format!("CodeableConcept.coding[{idx}].code");
            let location_for_issue = if !cs_exists {
                Some(coding_loc.clone())
            } else {
                None
            };
            issues.push(ValidationIssue {
                severity: "information".into(),
                fhir_code: "code-invalid".into(),
                tx_code: "this-code-not-in-vs".into(),
                text: format!(
                    "The provided code '{qualified}' was not found in the value set '{url_with_version}'"
                ),
                expression: Some(coding_loc),
                location: location_for_issue,
                message_id: Some(
                    "None_of_the_provided_codes_are_in_the_value_set_one".into(),
                ),
            });
        }

        issues.extend(cc_problem_issues(&cc_inputs, &url_with_version));
        if !causing_systems.is_empty() {
            // The result is false because code systems are unknown, not
            // because no coding is in the value set.
            issues.retain(|i| i.message_id.as_deref() != Some("TX_GENERAL_CC_ERROR_MESSAGE"));
        }
        let mut value = build_validate_response(
            ValidateCodeResponse {
                result: false,
                message: None,
                display: None,
                system: None,
                cs_version: None,
                inactive: None,
                issues,
                caused_by_unknown_system: None,
                concept_status: None,
                normalized_code: None,
                unknown_system: None,
            },
            None,
            None,
            None,
            cc_value.as_ref(),
            // We've already emitted UNKNOWN_CODESYSTEM issue(s) inline above
            // with the IG-correct CodeableConcept location/expression. Pass
            // None here to avoid build_validate_response synthesising a
            // duplicate (with the generic Coding.system location).
            None,
            RequestPath::CodeableConcept,
        );
        // Every unknown code system is named once: `x-unknown-system`, or
        // `x-caused-by-unknown-system` when the value set includes it.
        if let Some(arr) = value.get_mut("parameter").and_then(|p| p.as_array_mut()) {
            arr.extend(unknown_system_params("x-unknown-system", &unknown_systems));
            arr.extend(unknown_system_params(
                "x-caused-by-unknown-system",
                &causing_systems,
            ));
        }
        append_used_supplements(&mut value, &supplements);
        return Ok(value);
    }

    Err(HtsError::InvalidData(NO_CODE_FOR_VALUE_SET.into()))
}

/// `ValueSet/$validate-code` of a bare `code` needs to know the code system
/// the code is from: the `system` parameter, or `inferSystem = true` to have
/// it inferred from the value set. With neither the server cannot tell what
/// the code means, and the request is refused.
///
/// ## Errors
///
/// Returns [`HtsError::InvalidData`] (HTTP 400).
fn ensure_code_names_its_system(params: &[Value], system: Option<&str>) -> Result<(), HtsError> {
    if system.is_some() || find_str_param(params, "inferSystem").as_deref() == Some("true") {
        return Ok(());
    }
    Err(HtsError::InvalidData(NO_CODE_FOR_VALUE_SET.into()))
}

/// A code of a code system the server does not have is reported with the
/// version it was sent with: there is no other version to report. Costs a
/// lookup only for a code that is not valid, came with a version, and for
/// which the backend found no version of the code system.
async fn keep_version_of_unknown_system<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    system: Option<&str>,
    version: Option<&str>,
    resp: &mut ValidateCodeResponse,
) {
    if resp.result || resp.cs_version.is_some() {
        return;
    }
    let (Some(system), Some(version)) = (system, version) else {
        return;
    };
    if !canonical_is_stored(backend, ctx, system).await {
        resp.cs_version = Some(version.to_string());
    }
}

/// Most value sets followed to find out whether a system can be inferred.
const MAX_INFER_VALUE_SETS: usize = 64;

/// Most code systems looked up to find out whether a system can be
/// inferred. Each costs one existence check, and a caller can name as many
/// as fit in a request with `tx-resource` value sets.
const MAX_INFER_SYSTEMS: usize = 64;

/// The system of a code cannot be inferred from a value set that includes
/// all of a code system the server does not have: the code may be one of
/// that system's, and nothing here can tell. Value sets the value set
/// imports are followed, [`MAX_INFER_VALUE_SETS`] of them at most.
///
/// An include that lists its codes says what they are without the code
/// system, and is not a reason to refuse.
///
/// `value_set` is the value set the code is validated against, `url` its
/// url; without one there is nothing to check.
///
/// The work is bounded: the resources sent with the request are indexed
/// once, each code system is looked for once, without reading it, and a
/// value set with more than [`MAX_INFER_SYSTEMS`] code systems to look for
/// is refused.
///
/// ## Errors
///
/// Returns [`HtsError::NotFound`] (HTTP 404) naming the code system, and
/// [`HtsError::TooCostly`] (HTTP 422) past [`MAX_INFER_SYSTEMS`].
async fn ensure_system_can_be_inferred<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    params: &[Value],
    value_set: Option<Value>,
    url: &str,
) -> Result<(), HtsError> {
    let Some(first) = value_set else {
        return Ok(());
    };
    // The resources sent with the request, indexed once: a value set by its
    // url (the first one sent wins), a code system by its url.
    let mut supplied_value_sets: HashMap<&str, &Value> = HashMap::new();
    let mut supplied_code_systems: HashSet<&str> = HashSet::new();
    for resource in params
        .iter()
        .filter(|p| p.get("name").and_then(Value::as_str) == Some("tx-resource"))
        .filter_map(|p| p.get("resource"))
    {
        let Some(canonical) = resource.get("url").and_then(Value::as_str) else {
            continue;
        };
        match resource.get("resourceType").and_then(Value::as_str) {
            Some("ValueSet") => {
                supplied_value_sets.entry(canonical).or_insert(resource);
            }
            Some("CodeSystem") => {
                supplied_code_systems.insert(canonical);
            }
            _ => {}
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(url.to_string());
    // The code systems to look for, each once, in the order met. One that
    // was sent with the request, or that the server knows without a
    // resource, is not looked for.
    let mut systems: Vec<String> = Vec::new();
    let mut met: HashSet<String> = HashSet::new();
    let mut pending = vec![first];
    while let Some(value_set) = pending.pop() {
        let includes = value_set
            .pointer("/compose/include")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        for include in includes {
            let lists_codes = include
                .get("concept")
                .and_then(Value::as_array)
                .is_some_and(|concepts| !concepts.is_empty());
            if let Some(system) = include.get("system").and_then(Value::as_str) {
                if !lists_codes
                    && system != crate::bcp13::BCP13_SYSTEM
                    && !supplied_code_systems.contains(system)
                    && !met.contains(system)
                {
                    if systems.len() >= MAX_INFER_SYSTEMS {
                        return Err(HtsError::TooCostly(format!(
                            "The system of the code cannot be inferred: the value set '{url}' \
                             includes more than {MAX_INFER_SYSTEMS} code systems that would \
                             have to be looked up; give the system of the code"
                        )));
                    }
                    met.insert(system.to_string());
                    systems.push(system.to_string());
                }
            }
            for reference in include
                .get("valueSet")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                let (imported, version) = match reference.split_once('|') {
                    Some((imported, version)) => (imported, Some(version)),
                    None => (reference, None),
                };
                if imported.starts_with('#')
                    || seen.len() >= MAX_INFER_VALUE_SETS
                    || !seen.insert(imported.to_string())
                {
                    continue;
                }
                let found = match supplied_value_sets.get(imported) {
                    Some(resource) => Some((*resource).clone()),
                    None => load_source_value_set(None, backend, ctx, imported, version).await,
                };
                pending.extend(found);
            }
        }
    }
    for system in systems {
        // Whether it is there, without reading it.
        if !CodeSystemOperations::code_system_exists(backend, ctx, &system).await? {
            return Err(HtsError::NotFound(format!(
                "The system of the code cannot be inferred: the value set '{url}' includes \
                 the code system '{system}', which this server has no definition of, and \
                 the code may be one of its codes"
            )));
        }
    }
    Ok(())
}

/// The answer of `ValueSet/$validate-code` to a `coding` that was supplied
/// with no code: a validation outcome (`result = false`), with one warning on
/// the Coding. There is no code to report as not being in the value set.
/// `None` when the request has no `coding`, or one with a code.
fn coding_without_code_response(params: &[Value]) -> Option<Value> {
    let input = CodingInput::read(0, &find_coding_param(params)?);
    let problem = input
        .problem()
        .filter(|problem| *problem != CodingProblem::NoSystem)?;
    Some(unvalidated_response(
        None,
        input.system.as_deref(),
        None,
        vec![problem_issue(problem, "Coding")],
        &[],
    ))
}

/// The issues of the codings of a CodeableConcept that cannot be validated
/// against a value set: a warning on each such coding and, for one that has a
/// code but no system, the note that this code was not found in the value
/// set `value_set` (it cannot be: nothing says what the code means).
fn cc_problem_issues(inputs: &[CodingInput], value_set: &str) -> Vec<ValidationIssue> {
    let mut issues = Vec::new();
    for input in inputs {
        let Some(problem) = input.problem() else {
            continue;
        };
        let path = cc_coding_path(input.index);
        if let (CodingProblem::NoSystem, Some(code)) = (problem, input.code.as_deref()) {
            let code_path = format!("{path}.code");
            issues.push(ValidationIssue {
                severity: "information".into(),
                fhir_code: "code-invalid".into(),
                tx_code: "this-code-not-in-vs".into(),
                text: format!(
                    "The provided code '#{code}' was not found in the value set '{value_set}'"
                ),
                expression: Some(code_path.clone()),
                location: Some(code_path),
                message_id: Some("None_of_the_provided_codes_are_in_the_value_set_one".into()),
            });
        }
        issues.push(problem_issue(problem, &path));
    }
    issues
}

/// What `CodeSystem/$validate-code` answers when the request names nothing to
/// validate. The wording is the one the tx-ecosystem tests give for
/// tx.fhir.org.
const NO_CODE_FOR_CODE_SYSTEM: &str =
    "Unable to find code to validate (looked for coding | codeableConcept | code in parameters)";

/// What `CodeSystem/$validate-code` answers to a `code` when nothing names
/// the code system to validate it against.
const NO_CODE_SYSTEM_FOR_CODE: &str = "Unable to find the code system to validate the code \
     against (looked for url | system in parameters)";

/// What `ValueSet/$validate-code` answers when the request names nothing to
/// validate. `batch/batch-validate-bad` of the tx-ecosystem tests compares
/// this text.
const NO_CODE_FOR_VALUE_SET: &str = "Unable to find code to validate \
     (looked for coding | codeableConcept | code+system | code+inferSystem in parameters)";

/// Returns `true` when `lang` is a syntactically plausible BCP-47 tag, OR a
/// comma-separated list of such tags (e.g. `de,it,zh` or `en, en-AU`).
///
/// We reject the tag forms that the IG `display/validation-wrong-de-en-bad`
/// fixture expects to fail: empty, leading hyphen, trailing hyphen, double
/// hyphen, or non-ASCII letters in the primary subtag. This is intentionally
/// loose — we don't validate against the IANA registry — so any reasonable
/// language code (e.g. `de`, `en-US`, `zh-Hans-CN`) still passes.
///
/// FHIR R5 `displayLanguage` accepts a comma-separated preference list — IG
/// `validation/simple-*-language*` fixtures pass `de,it,zh` / `en, en-AU` and
/// expect the server to interpret each comma-separated token as a language
/// preference rather than rejecting the whole string. We split on `,`, trim
/// surrounding whitespace, and require every non-empty token to be
/// well-formed; an empty token (e.g. trailing comma) makes the whole input
/// malformed.
fn is_well_formed_display_language(lang: &str) -> bool {
    fn is_single_tag_well_formed(tag: &str) -> bool {
        if tag.is_empty() || tag.starts_with('-') || tag.ends_with('-') || tag.contains("--") {
            return false;
        }
        let primary = tag.split('-').next().unwrap_or("");
        (2..=3).contains(&primary.len()) && primary.chars().all(|c| c.is_ascii_alphabetic())
    }
    if lang.is_empty() {
        return false;
    }
    // Comma-separated list: every non-empty token must be well-formed; a
    // bare comma (e.g. `,` or `de,`) is malformed.
    if lang.contains(',') {
        return lang.split(',').all(|t| is_single_tag_well_formed(t.trim()));
    }
    is_single_tag_well_formed(lang)
}

/// POST /ValueSet/$validate-code
pub async fn vs_validate_code_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let mut params = super::params::take_parameter_array(body)?;
    crate::operations::expand::inject_accept_language(&headers, &mut params);
    Ok(fhir_respond(
        super::on_request_state!(&state, &params, |st| process_vs_validate_code(st, params)
            .await)?,
        format,
    ))
}

/// GET /ValueSet/$validate-code?url=...&code=...
pub async fn get_vs_validate_code_handler<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let pairs = parse_query_string(raw.as_deref().unwrap_or(""));
    let mut params = query_params_to_fhir_params(pairs);
    crate::operations::expand::inject_accept_language(&headers, &mut params);
    Ok(fhir_respond(
        super::on_request_state!(&state, &params, |st| process_vs_validate_code(st, params)
            .await)?,
        format,
    ))
}

// ── Instance-level: /ValueSet/{id}/$validate-code ─────────────────────────────

/// The route-selected resource takes precedence over request selectors.
fn instance_validate_params(
    mut params: Vec<Value>,
    resource: &Value,
) -> Result<Vec<Value>, HtsError> {
    let url = resource
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| HtsError::InvalidRequest("Stored ValueSet has no canonical URL".into()))?;
    params.retain(|p| {
        !matches!(
            p.get("name").and_then(Value::as_str),
            Some("url" | "valueSetVersion" | "valueSet")
        )
    });
    params.push(json!({"name": "url", "valueUri": url}));
    if let Some(version) = resource.get("version").and_then(Value::as_str) {
        params.push(json!({"name": "valueSetVersion", "valueString": version}));
    }
    Ok(params)
}

/// POST /ValueSet/{id}/$validate-code
///
/// Resolves the exact stored ValueSet from its FHIR `id`, then delegates to
/// the same validate-code logic used by the system-level endpoint.
pub async fn vs_validate_by_id_post<B: TerminologyBackend>(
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
        .resource_by_id("ValueSet", &id)?
        .ok_or_else(|| HtsError::NotFound(format!("ValueSet/{id}")))?;

    // Before the body is copied.
    if let Some(parameters) = body
        .as_ref()
        .and_then(|Json(body)| body.get("parameter"))
        .and_then(Value::as_array)
    {
        super::params::ensure_codeable_concept_within_limit(parameters)?;
    }
    let raw_params = super::params::optional_parameter_array(body.as_ref().map(|Json(v)| v))?;
    let mut params = instance_validate_params(raw_params, &instance)?;
    crate::operations::expand::inject_accept_language(&headers, &mut params);
    Ok(fhir_respond(
        super::on_request_state!(&state, &params, |st| {
            process_vs_validate_code_selected(st, params, Some(&instance)).await
        })?,
        format,
    ))
}

/// GET /ValueSet/{id}/$validate-code?code=...
pub async fn get_vs_validate_by_id<B: TerminologyBackend>(
    State(state): State<AppState<B>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Response, HtsError> {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let format = negotiate_format(raw.as_deref(), accept);
    let instance = state
        .backend()
        .resource_by_id("ValueSet", &id)?
        .ok_or_else(|| HtsError::NotFound(format!("ValueSet/{id}")))?;

    let pairs = parse_query_string(raw.as_deref().unwrap_or(""));
    let params = query_params_to_fhir_params(pairs);
    let mut params = instance_validate_params(params, &instance)?;
    crate::operations::expand::inject_accept_language(&headers, &mut params);
    Ok(fhir_respond(
        super::on_request_state!(&state, &params, |st| {
            process_vs_validate_code_selected(st, params, Some(&instance)).await
        })?,
        format,
    ))
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_is_refused_for_a_parameter_validate_code_does_not_read() {
        let recognised = vec![
            json!({"name": "url", "valueUri": "http://example.org/vs"}),
            json!({"name": "system", "valueUri": "http://example.org/cs"}),
            json!({"name": "code", "valueCode": "ABC"}),
            json!({"name": "display", "valueString": "Alpha"}),
            json!({"name": "displayLanguage", "valueCode": "en"}),
            json!({"name": "lenient-display-validation", "valueBoolean": true}),
        ];
        assert!(build_validate_code_cache_key(&recognised).is_some());

        let mut with_junk = recognised.clone();
        with_junk.push(json!({"name": "junk", "valueString": "1"}));
        assert!(build_validate_code_cache_key(&with_junk).is_none());

        let coding = vec![json!({
            "name": "coding",
            "valueCoding": {"system": "http://example.org/cs", "code": "ABC"}
        })];
        assert!(build_validate_code_cache_key(&coding).is_some());
    }

    #[test]
    fn cache_key_does_not_depend_on_the_format_parameter() {
        let plain = vec![
            json!({"name": "url", "valueString": "http://example.org/cs"}),
            json!({"name": "code", "valueString": "ABC"}),
        ];
        let mut with_format = plain.clone();
        with_format.push(json!({"name": "_format", "valueString": "xml"}));
        assert_eq!(
            build_validate_code_cache_key(&plain),
            build_validate_code_cache_key(&with_format)
        );
    }

    /// A response computed before a terminology write is not cached after it.
    #[test]
    fn a_response_computed_before_a_write_is_not_cached_after_it() {
        let state = crate::state::AppState::new(
            crate::backends::sqlite::SqliteTerminologyBackend::in_memory().unwrap(),
        );
        let value = Arc::new(json!({"parameter": [{"name": "result", "valueBoolean": true}]}));
        let before = state.cache_epoch();
        state.clear_expand_cache(); // the write
        validate_code_cache_put(
            &state.vs_validate_code_handler_cache,
            &before,
            "k".to_string(),
            value.clone(),
        );
        assert!(
            state
                .vs_validate_code_handler_cache
                .read()
                .unwrap()
                .is_empty()
        );

        validate_code_cache_put(
            &state.vs_validate_code_handler_cache,
            &state.cache_epoch(),
            "k".to_string(),
            value,
        );
        assert_eq!(
            state.vs_validate_code_handler_cache.read().unwrap().len(),
            1
        );
    }
    use axum::{Router, body::Body, http::Request, routing::post};
    use tower::ServiceExt;

    use crate::backends::sqlite::SqliteTerminologyBackend;
    use crate::state::AppState;

    fn make_app() -> Router {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs1', 'http://example.org/cs', '1.0', 'Example CS',
                         'active', 'complete', '2024-01-01', '2024-01-01');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'cs1', 'ABC', 'Alpha Beta Charlie');",
            )
            .unwrap();
        }
        let state = AppState::new(backend);
        Router::new()
            .route(
                "/CodeSystem/$validate-code",
                post(validate_code_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state)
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
    async fn valid_code_returns_true() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "ABC"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result_param = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result_param["valueBoolean"], true);
    }

    #[tokio::test]
    async fn valid_code_returns_display() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "ABC"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        let json = body_json(resp).await;

        let params = json["parameter"].as_array().unwrap();
        let display_param = params.iter().find(|p| p["name"] == "display").unwrap();
        assert_eq!(display_param["valueString"], "Alpha Beta Charlie");
    }

    fn make_ucum_app() -> Router {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs-ucum', 'http://unitsofmeasure.org', '2.2', 'UCUM',
                         'active', 'complete', '2024-01-01', '2024-01-01');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'cs-ucum', 'g', 'gram');",
            )
            .unwrap();
        }
        let state = AppState::new(backend);
        Router::new()
            .route(
                "/CodeSystem/$validate-code",
                post(validate_code_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state)
    }

    /// IG Publisher ActivityDefinition dosage: `mg` is composed (milli+gram), not in essence rows.
    #[tokio::test]
    async fn cs_ucum_composed_mg_validates_when_not_in_essence_table() {
        let app = make_ucum_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://unitsofmeasure.org"},
                {"name": "code", "valueCode": "mg"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], true);
        let system = params.iter().find(|p| p["name"] == "system").unwrap();
        assert_eq!(system["valueUri"], "http://unitsofmeasure.org");
    }

    /// Regression: a SNOMED-style German designation whose `use.system` is the
    /// SNOMED CT system and whose `use.code` is a description-type concept id
    /// (here `900000000000013009`, the synonym type) must be recognised as a
    /// valid display. With `displayLanguage=de` the response `display` must be
    /// the German term and validating that German display must return
    /// `result=true` — matching `$lookup`. Previously the `is_display_alternative`
    /// filter only accepted `use.code` of `None`/`display`, so the SNOMED-typed
    /// designation was dropped and the English default was returned instead.
    fn make_snomed_like_app() -> Router {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at, resource_json)
                 VALUES ('cs1', 'http://snomed.info/sct', '1.0', 'SNOMED CT',
                         'active', 'complete', '2024-01-01', '2024-01-01',
                         '{\"resourceType\":\"CodeSystem\",\"url\":\"http://snomed.info/sct\",\"version\":\"1.0\",\"status\":\"active\",\"content\":\"complete\",\"language\":\"en\"}');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'cs1', '22298006', 'Myocardial infarction (disorder)');

                 INSERT INTO concept_designations (concept_id, language, use_system, use_code, value)
                 VALUES (1, 'de', 'http://snomed.info/sct', '900000000000013009', 'Myokardinfarkt');",
            )
            .unwrap();
        }
        let state = AppState::new(backend);
        Router::new()
            .route(
                "/CodeSystem/$validate-code",
                post(validate_code_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state)
    }

    #[tokio::test]
    async fn snomed_german_designation_resolves_display() {
        let app = make_snomed_like_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://snomed.info/sct"},
                {"name": "code", "valueCode": "22298006"},
                {"name": "displayLanguage", "valueCode": "de"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();

        let result_param = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result_param["valueBoolean"], true);

        let display_param = params.iter().find(|p| p["name"] == "display").unwrap();
        assert_eq!(display_param["valueString"], "Myokardinfarkt");
    }

    /// `lenient-display-validation` must also apply when the mismatch is
    /// surfaced by the language-aware layer rather than the backend: here the
    /// supplied display is the concept's English default (which the backend
    /// accepts), but `displayLanguage=de` makes the German designation the only
    /// valid display, so the operations layer flags a mismatch the backend
    /// never emitted. With the flag set this must still be a `warning` with
    /// `result=true`, not an error.
    #[tokio::test]
    async fn lenient_applies_to_display_language_mismatch() {
        let app = make_snomed_like_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://snomed.info/sct"},
                {"name": "code", "valueCode": "22298006"},
                {"name": "display", "valueString": "Myocardial infarction (disorder)"},
                {"name": "displayLanguage", "valueCode": "de"},
                {"name": "lenient-display-validation", "valueBoolean": true}
            ]
        });
        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();

        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(
            result["valueBoolean"], true,
            "lenient-display-validation must keep result=true even when the \
             displayLanguage layer surfaces the mismatch: {json}"
        );

        let issues = params
            .iter()
            .find(|p| p["name"] == "issues")
            .expect("issues OperationOutcome expected");
        let display_issue = issues["resource"]["issue"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| {
                i["details"]["coding"]
                    .as_array()
                    .map(|cs| cs.iter().any(|c| c["code"] == "invalid-display"))
                    .unwrap_or(false)
            })
            .expect("invalid-display issue expected");
        assert_eq!(
            display_issue["severity"], "warning",
            "display-language mismatch must be a warning under lenient validation: {json}"
        );
    }

    /// Counterpart guard: without the flag, the same display-language mismatch
    /// remains a hard `error` with `result=false` (the spec default).
    #[tokio::test]
    async fn display_language_mismatch_without_lenient_is_error() {
        let app = make_snomed_like_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://snomed.info/sct"},
                {"name": "code", "valueCode": "22298006"},
                {"name": "display", "valueString": "Myocardial infarction (disorder)"},
                {"name": "displayLanguage", "valueCode": "de"}
            ]
        });
        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(
            result["valueBoolean"], false,
            "without lenient-display-validation the mismatch must fail: {json}"
        );
    }

    #[tokio::test]
    async fn snomed_german_display_validates_true() {
        let app = make_snomed_like_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://snomed.info/sct"},
                {"name": "code", "valueCode": "22298006"},
                {"name": "display", "valueString": "Myokardinfarkt"},
                {"name": "displayLanguage", "valueCode": "de"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();

        let result_param = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(
            result_param["valueBoolean"], true,
            "supplying the correct German SNOMED display must validate true: {json}"
        );
    }

    /// A concept with several designations in the *same* language: one
    /// language-preferred term plus additional synonyms. Mirrors a real SNOMED
    /// concept, e.g. `22298006` has the German synonyms "Myokardinfarkt"
    /// (preferred) and "Herzinfarkt".
    fn make_snomed_multi_de_app() -> Router {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at, resource_json)
                 VALUES ('cs1', 'http://snomed.info/sct', '1.0', 'SNOMED CT',
                         'active', 'complete', '2024-01-01', '2024-01-01',
                         '{\"resourceType\":\"CodeSystem\",\"url\":\"http://snomed.info/sct\",\"version\":\"1.0\",\"status\":\"active\",\"content\":\"complete\",\"language\":\"en\"}');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'cs1', '22298006', 'Myocardial infarction (disorder)');

                 INSERT INTO concept_designations (concept_id, language, use_system, use_code, value)
                 VALUES (1, 'de', 'http://snomed.info/sct', '900000000000013009', 'Myokardinfarkt'),
                        (1, 'de', 'http://snomed.info/sct', '900000000000013009', 'Herzinfarkt');",
            )
            .unwrap();
        }
        let state = AppState::new(backend);
        Router::new()
            .route(
                "/CodeSystem/$validate-code",
                post(validate_code_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state)
    }

    /// Regression: a *non-preferred* designation in the requested language must
    /// validate as a correct display. Previously only the single
    /// language-preferred designation ("Myokardinfarkt") was accepted, so the
    /// equally-valid synonym "Herzinfarkt" — which the mismatch message itself
    /// advertised as one of the valid choices — was wrongly reported as a
    /// "Wrong Display Name" with `result=false`. It must now return
    /// `result=true` with no `invalid-display` issue.
    #[tokio::test]
    async fn snomed_nonpreferred_german_synonym_validates_true() {
        let app = make_snomed_multi_de_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://snomed.info/sct"},
                {"name": "code", "valueCode": "22298006"},
                {"name": "display", "valueString": "Herzinfarkt"},
                {"name": "displayLanguage", "valueCode": "de"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();

        let result_param = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(
            result_param["valueBoolean"], true,
            "a valid non-preferred German synonym must validate true: {json}"
        );

        let has_invalid_display = params
            .iter()
            .find(|p| p["name"] == "issues")
            .and_then(|p| p["resource"]["issue"].as_array())
            .map(|issues| {
                issues.iter().any(|i| {
                    i["details"]["coding"]
                        .as_array()
                        .map(|cs| cs.iter().any(|c| c["code"] == "invalid-display"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        assert!(
            !has_invalid_display,
            "a valid synonym must not produce an invalid-display issue: {json}"
        );
    }

    /// IG Publisher sends `system` + `code` (not `url`) for CodeSystem validate-code.
    #[tokio::test]
    async fn system_param_alias_validates_code() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "system", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "ABC"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], true);
    }

    #[tokio::test]
    async fn unknown_code_returns_false() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "NOPE"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result_param = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result_param["valueBoolean"], false);
    }

    #[tokio::test]
    async fn unknown_system_returns_false() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://unknown.org/cs"},
                {"name": "code", "valueCode": "ABC"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result_param = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result_param["valueBoolean"], false);
    }

    #[tokio::test]
    async fn display_match_has_no_message() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "ABC"},
                {"name": "display", "valueString": "Alpha Beta Charlie"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        let json = body_json(resp).await;

        let params = json["parameter"].as_array().unwrap();
        assert!(
            params.iter().all(|p| p["name"] != "message"),
            "no message expected when display matches"
        );
    }

    #[tokio::test]
    async fn display_mismatch_returns_false_with_message() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "ABC"},
                {"name": "display", "valueString": "Wrong Display"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        let json = body_json(resp).await;

        let params = json["parameter"].as_array().unwrap();
        let result_param = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(
            result_param["valueBoolean"], false,
            "display mismatch makes result=false per FHIR spec"
        );

        let has_message = params.iter().any(|p| p["name"] == "message");
        assert!(has_message, "message expected for display mismatch");
    }

    /// `lenient-display-validation=true` downgrades a display mismatch from an
    /// error (result=false) to a warning with result=true, per the FHIR spec.
    #[tokio::test]
    async fn lenient_display_validation_downgrades_mismatch_to_warning() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/cs"},
                {"name": "code", "valueCode": "ABC"},
                {"name": "display", "valueString": "Wrong Display"},
                {"name": "lenient-display-validation", "valueBoolean": true}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();

        let result_param = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(
            result_param["valueBoolean"], true,
            "lenient-display-validation keeps result=true on a display mismatch: {json}"
        );

        // The mismatch must still be surfaced, but as a `warning`.
        let issues = params
            .iter()
            .find(|p| p["name"] == "issues")
            .expect("issues OperationOutcome expected for a display mismatch");
        let issue_list = issues["resource"]["issue"].as_array().unwrap();
        let display_issue = issue_list
            .iter()
            .find(|i| {
                i["details"]["coding"]
                    .as_array()
                    .map(|cs| cs.iter().any(|c| c["code"] == "invalid-display"))
                    .unwrap_or(false)
            })
            .expect("invalid-display issue expected");
        assert_eq!(
            display_issue["severity"], "warning",
            "display mismatch must be a warning under lenient validation: {json}"
        );
    }

    #[tokio::test]
    async fn missing_url_returns_400() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "code", "valueCode": "ABC"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn missing_code_returns_400() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/cs"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn wrong_resource_type_returns_400() {
        let app = make_app();
        let body = json!({
            "resourceType": "CodeSystem",
            "parameter": []
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 400);
    }

    // ── ValueSet/$validate-code tests ──────────────────────────────────────────

    fn make_vs_app() -> Router {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();

        // Seed directly via SQL (same pattern as other operation handler tests).
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs-vs', 'http://example.org/cs', '1.0', 'TestCS',
                         'active', 'complete', '2024-01-01', '2024-01-01');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'cs-vs', 'A', 'Alpha'),
                        (2, 'cs-vs', 'B', 'Beta'),
                        (3, 'cs-vs', 'C', 'Gamma');

                 INSERT INTO value_sets
                     (id, url, name, status, compose_json, created_at, updated_at)
                 VALUES ('vs-main', 'http://example.org/vs', 'TestVS', 'active',
                         '{\"include\":[{\"system\":\"http://example.org/cs\",\"concept\":[{\"code\":\"A\"},{\"code\":\"B\"}]}]}',
                         '2024-01-01', '2024-01-01');",
            )
            .unwrap();
        }

        let state = AppState::new(backend);
        Router::new()
            .route(
                "/ValueSet/$validate-code",
                post(vs_validate_code_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state)
    }

    #[tokio::test]
    async fn vs_code_in_set_returns_true() {
        let app = make_vs_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                { "name": "url", "valueUri": "http://example.org/vs" },
                { "name": "code", "valueCode": "A" },
                // A bare code names no system: it is taken from the value set.
                { "name": "inferSystem", "valueBoolean": true }
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], true);
    }

    #[tokio::test]
    async fn vs_code_not_in_set_returns_false() {
        let app = make_vs_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                { "name": "url", "valueUri": "http://example.org/vs" },
                { "name": "code", "valueCode": "C" },
                // A bare code names no system: it is taken from the value set.
                { "name": "inferSystem", "valueBoolean": true }
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], false);
    }

    #[tokio::test]
    async fn vs_missing_url_returns_400() {
        let app = make_vs_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                { "name": "code", "valueCode": "A" }
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn vs_missing_code_returns_400() {
        let app = make_vs_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                { "name": "url", "valueUri": "http://example.org/vs" }
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 400);
    }

    #[tokio::test]
    async fn vs_unknown_value_set_returns_404() {
        let app = make_vs_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                { "name": "url", "valueUri": "http://unknown.org/vs" },
                { "name": "code", "valueCode": "A" },
                // A bare code names no system: it is taken from the value set.
                { "name": "inferSystem", "valueBoolean": true }
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 404);
    }

    #[tokio::test]
    async fn vs_returns_display_for_valid_code() {
        let app = make_vs_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                { "name": "url", "valueUri": "http://example.org/vs" },
                { "name": "code", "valueCode": "A" },
                // A bare code names no system: it is taken from the value set.
                { "name": "inferSystem", "valueBoolean": true }
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        let json = body_json(resp).await;

        let params = json["parameter"].as_array().unwrap();
        let display = params.iter().find(|p| p["name"] == "display").unwrap();
        assert_eq!(display["valueString"], "Alpha");
    }

    // ── IG Publisher inline ValueSet (no url param) ─────────────────────────

    fn make_inline_snomed_app() -> Router {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs-snomed', 'http://snomed.info/sct', '20250901', 'SNOMED CT',
                         'active', 'complete', '2024-01-01', '2024-01-01');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'cs-snomed', '371530004', 'Clinical consultation report');",
            )
            .unwrap();
        }
        let state = AppState::new(backend);
        Router::new()
            .route(
                "/ValueSet/$validate-code",
                post(vs_validate_code_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state)
    }

    /// IG Publisher Library `contentType`: inline core `mimetypes` ValueSet, no `url` param.
    #[tokio::test]
    async fn vs_inline_mimetypes_publisher_shape_validates_text_cql() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let state = AppState::new(backend);
        let app = Router::new()
            .route(
                "/ValueSet/$validate-code",
                post(vs_validate_code_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state);

        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "code", "valueCode": "text/cql"},
                {"name": "inferSystem", "valueBoolean": true},
                {
                    "name": "valueSet",
                    "resource": {
                        "resourceType": "ValueSet",
                        "url": "http://hl7.org/fhir/ValueSet/mimetypes",
                        "version": "4.0.1",
                        "status": "active",
                        "compose": {
                            "include": [{"system": "urn:ietf:bcp:13"}]
                        }
                    }
                }
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], true);
        let system = params.iter().find(|p| p["name"] == "system").unwrap();
        assert_eq!(system["valueUri"], "urn:ietf:bcp:13");
    }

    #[tokio::test]
    async fn vs_inline_mimetypes_rejects_invalid_syntax() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let state = AppState::new(backend);
        let app = Router::new()
            .route(
                "/ValueSet/$validate-code",
                post(vs_validate_code_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state);

        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "code", "valueCode": "not-a-mime"},
                {"name": "inferSystem", "valueBoolean": true},
                {
                    "name": "valueSet",
                    "resource": {
                        "resourceType": "ValueSet",
                        "url": "http://hl7.org/fhir/ValueSet/mimetypes",
                        "status": "active",
                        "compose": {
                            "include": [{"system": "urn:ietf:bcp:13"}]
                        }
                    }
                }
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], false);
    }

    /// Composition.type: inline ValueSet + `valueCodeableConcept`, no `url` param.
    #[tokio::test]
    async fn vs_inline_codeable_concept_publisher_shape_validates() {
        let app = make_inline_snomed_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {
                    "name": "valueCodeableConcept",
                    "valueCodeableConcept": {
                        "coding": [{
                            "system": "http://snomed.info/sct",
                            "code": "371530004",
                            "display": "Clinical consultation report"
                        }]
                    }
                },
                {
                    "name": "valueSet",
                    "resource": {
                        "resourceType": "ValueSet",
                        "url": "https://example.org/fhir/ValueSet/composition-type",
                        "status": "active",
                        "compose": {
                            "include": [{
                                "system": "http://snomed.info/sct",
                                "concept": [{"code": "371530004"}]
                            }]
                        }
                    }
                }
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], true);
    }

    // ── valueCoding input ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn cs_validate_coding_valid_returns_true() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {
                    "name": "coding",
                    "valueCoding": {
                        "system": "http://example.org/cs",
                        "code": "ABC",
                        "display": "Alpha Beta Charlie"
                    }
                }
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], true);
    }

    #[tokio::test]
    async fn cs_validate_coding_unknown_code_returns_false() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [{
                "name": "coding",
                "valueCoding": {"system": "http://example.org/cs", "code": "UNKNOWN"}
            }]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], false);
    }

    #[tokio::test]
    async fn vs_validate_coding_in_set_returns_true() {
        let app = make_vs_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/vs"},
                {
                    "name": "coding",
                    "valueCoding": {
                        "system": "http://example.org/cs",
                        "code": "A"
                    }
                }
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], true);
    }

    // ── valueCodeableConcept input ────────────────────────────────────────────

    #[tokio::test]
    async fn cs_validate_codeable_concept_one_match_returns_true() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [{
                "name": "codeableConcept",
                "valueCodeableConcept": {
                    "coding": [
                        {"system": "http://other.org/cs", "code": "NOPE"},
                        {"system": "http://example.org/cs", "code": "ABC"}
                    ]
                }
            }]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], true);
    }

    #[tokio::test]
    async fn cs_validate_codeable_concept_no_match_returns_false() {
        let app = make_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [{
                "name": "codeableConcept",
                "valueCodeableConcept": {
                    "coding": [
                        {"system": "http://example.org/cs", "code": "X"},
                        {"system": "http://example.org/cs", "code": "Y"}
                    ]
                }
            }]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], false);
    }

    #[tokio::test]
    async fn vs_validate_codeable_concept_one_match_returns_true() {
        let app = make_vs_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/vs"},
                {
                    "name": "codeableConcept",
                    "valueCodeableConcept": {
                        "coding": [
                            {"system": "http://example.org/cs", "code": "C"}, // not in VS
                            {"system": "http://example.org/cs", "code": "A"}  // in VS
                        ]
                    }
                }
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], true);
    }

    // ── #339 Group C: CodeableConcept first-matching-coding wins ──────────────

    #[tokio::test]
    async fn cs_validate_codeable_concept_echoes_first_matching_coding() {
        // When several codings all validate, the response must echo the FIRST
        // coding in input order (not the last). Guards the `.rev()` removal in
        // the CS CodeableConcept path.
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs-cc', 'http://example.org/cc', '1.0', 'CC CS',
                         'active', 'complete', '2024-01-01', '2024-01-01');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'cs-cc', 'code1', 'Display 1'),
                        (2, 'cs-cc', 'code2', 'Display 2'),
                        (3, 'cs-cc', 'code3', 'Display 3');",
            )
            .unwrap();
        }
        let state = AppState::new(backend);
        let app = Router::new()
            .route(
                "/CodeSystem/$validate-code",
                post(validate_code_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state);

        let body = json!({
            "resourceType": "Parameters",
            "parameter": [{
                "name": "codeableConcept",
                "valueCodeableConcept": {
                    "coding": [
                        {"system": "http://example.org/cc", "code": "code1", "display": "Display 1"},
                        {"system": "http://example.org/cc", "code": "code2", "display": "Display 2"},
                        {"system": "http://example.org/cc", "code": "code3", "display": "Display 3"}
                    ]
                }
            }]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        assert_eq!(
            params.iter().find(|p| p["name"] == "result").unwrap()["valueBoolean"],
            true
        );
        assert_eq!(
            params.iter().find(|p| p["name"] == "code").unwrap()["valueCode"],
            "code1",
            "first matching coding must win"
        );
        assert_eq!(
            params.iter().find(|p| p["name"] == "display").unwrap()["valueString"],
            "Display 1"
        );
    }

    #[tokio::test]
    async fn vs_validate_codeable_concept_echoes_first_matching_coding() {
        // VS-path counterpart: make_vs_app's VS contains both A and B, so a CC
        // with codings [B, A] (both valid) must echo the FIRST one, B.
        let app = make_vs_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/vs"},
                {
                    "name": "codeableConcept",
                    "valueCodeableConcept": {
                        "coding": [
                            {"system": "http://example.org/cs", "code": "B", "display": "Beta"},
                            {"system": "http://example.org/cs", "code": "A", "display": "Alpha"}
                        ]
                    }
                }
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        assert_eq!(
            params.iter().find(|p| p["name"] == "result").unwrap()["valueBoolean"],
            true
        );
        assert_eq!(
            params.iter().find(|p| p["name"] == "code").unwrap()["valueCode"],
            "B",
            "first matching coding must win"
        );
    }

    // ── #339 Group B: keep-first display/version for a duplicate (system,code) ─

    #[tokio::test]
    async fn vs_validate_duplicate_coding_echoes_first_coding_version() {
        // Mirrors `overload/validate-good2a`: two codings share (overload,code2)
        // but pin different versions ("2.0" then "1.0"). First-wins selection +
        // keep-first version map must echo the FIRST coding's version, "2.0".
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('ov1', 'http://example.org/overload', '1.0', 'Overload',
                         'active', 'complete', '2024-01-01', '2024-01-01'),
                        ('ov2', 'http://example.org/overload', '2.0', 'Overload',
                         'active', 'complete', '2024-01-01', '2024-01-01');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'ov1', 'code2', 'Display 2'),
                        (2, 'ov2', 'code2', 'Display #2');

                 INSERT INTO value_sets
                     (id, url, name, status, compose_json, created_at, updated_at)
                 VALUES ('vs-ov', 'http://example.org/vs-ov', 'OverloadVS', 'active',
                         '{\"include\":[{\"system\":\"http://example.org/overload\"}]}',
                         '2024-01-01', '2024-01-01');",
            )
            .unwrap();
        }
        let state = AppState::new(backend);
        let app = Router::new()
            .route(
                "/ValueSet/$validate-code",
                post(vs_validate_code_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state);

        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/vs-ov"},
                {
                    "name": "codeableConcept",
                    "valueCodeableConcept": {
                        "coding": [
                            {"system": "http://example.org/overload", "code": "code2",
                             "version": "2.0", "display": "Display #2"},
                            {"system": "http://example.org/overload", "code": "code2",
                             "version": "1.0", "display": "Display 2"}
                        ]
                    }
                }
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        assert_eq!(
            params.iter().find(|p| p["name"] == "result").unwrap()["valueBoolean"],
            true
        );
        assert_eq!(
            params
                .iter()
                .find(|p| p["name"] == "version")
                .expect("version echoed")["valueString"],
            "2.0",
            "first coding's pinned version must win"
        );
    }

    // ── #339 Group A: retired+inactive merges into ONE status issue ───────────

    #[tokio::test]
    async fn vs_validate_retired_inactive_concept_emits_single_merged_issue() {
        // A concept that is both retired (status property) and inactive must
        // yield ONE merged "...has a status of retired and inactive..." warning,
        // not two separate ("...inactive..." + "...retired...") issues.
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs-ret', 'http://example.org/ret', '1.0', 'RetCS',
                         'active', 'complete', '2024-01-01', '2024-01-01');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (1, 'cs-ret', 'OLD', 'Old Concept');

                 INSERT INTO concept_properties (id, concept_id, property, value_type, value)
                 VALUES (1, 1, 'status', 'code', 'retired');

                 INSERT INTO value_sets
                     (id, url, name, status, compose_json, created_at, updated_at)
                 VALUES ('vs-ret', 'http://example.org/vs-ret', 'RetVS', 'active',
                         '{\"include\":[{\"system\":\"http://example.org/ret\"}]}',
                         '2024-01-01', '2024-01-01');",
            )
            .unwrap();
        }
        let state = AppState::new(backend);
        let app = Router::new()
            .route(
                "/ValueSet/$validate-code",
                post(vs_validate_code_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state);

        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/vs-ret"},
                {"name": "system", "valueUri": "http://example.org/ret"},
                {"name": "code", "valueCode": "OLD"}
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();

        let status_issue_texts: Vec<String> = params
            .iter()
            .find(|p| p["name"] == "issues")
            .and_then(|p| p["resource"]["issue"].as_array())
            .map(|issues| {
                issues
                    .iter()
                    .filter_map(|i| i["details"]["text"].as_str())
                    .filter(|t| t.contains("has a status of"))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        assert_eq!(
            status_issue_texts.len(),
            1,
            "expected exactly one merged status issue, got {status_issue_texts:?}"
        );
        assert!(
            status_issue_texts[0].contains("has a status of retired and inactive"),
            "status issue must merge retired+inactive: {}",
            status_issue_texts[0]
        );
    }

    #[tokio::test]
    async fn no_input_param_returns_400() {
        let app = make_app();
        // No code, coding, or codeableConcept — should be rejected
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/cs"}
            ]
        });

        let resp = post_json(app, "/CodeSystem/$validate-code", body).await;
        assert_eq!(resp.status(), 400);
    }

    // ── Supplement-aware display matching (IG `parameters-validate-supplement-good`) ──

    fn make_supplement_vs_app() -> Router {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        {
            let conn = backend.pool().get().unwrap();
            conn.execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at, resource_json)
                 VALUES ('base', 'http://hl7.org/fhir/test/CodeSystem/extensions', '5.0.0',
                         'ExtensionsTestCodeSystem', 'active', 'complete',
                         '2024-01-01', '2024-01-01',
                         '{\"resourceType\":\"CodeSystem\"}');

                 INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at, resource_json)
                 VALUES ('supp', 'http://hl7.org/fhir/test/CodeSystem/supplement', '0.1.1',
                         'SupplementCS', 'active', 'supplement',
                         '2024-01-01', '2024-01-01',
                         '{\"resourceType\":\"CodeSystem\",\"supplements\":\"http://hl7.org/fhir/test/CodeSystem/extensions\"}');

                 INSERT INTO concepts (id, system_id, code, display)
                 VALUES (10, 'base', 'code1', 'Display 1'),
                        (11, 'supp', 'code1', NULL);

                 INSERT INTO concept_designations (concept_id, language, value)
                 VALUES (10, 'de', 'Mein erster Code'),
                        (11, 'nl', 'ectenoot');

                 INSERT INTO value_sets
                     (id, url, name, status, compose_json, created_at, updated_at, resource_json)
                 VALUES ('vs-extns', 'http://hl7.org/fhir/test/ValueSet/extensions-all-ns',
                         'ExtensionsValueSetAllNS', 'active',
                         '{\"include\":[{\"system\":\"http://hl7.org/fhir/test/CodeSystem/extensions\"}]}',
                         '2024-01-01', '2024-01-01',
                         '{\"resourceType\":\"ValueSet\"}');",
            )
            .unwrap();
        }
        let state = AppState::new(backend);
        Router::new()
            .route(
                "/ValueSet/$validate-code",
                post(vs_validate_code_handler::<SqliteTerminologyBackend>),
            )
            .with_state(state)
    }

    #[tokio::test]
    async fn vs_validate_supplement_display_matches_via_supplement_designation() {
        let app = make_supplement_vs_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://hl7.org/fhir/test/ValueSet/extensions-all-ns"},
                {"name": "coding", "valueCoding": {
                    "system": "http://hl7.org/fhir/test/CodeSystem/extensions",
                    "code": "code1",
                    "display": "ectenoot"
                }},
                {"name": "useSupplement", "valueCanonical": "http://hl7.org/fhir/test/CodeSystem/supplement"}
            ]
        });
        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(
            result["valueBoolean"], true,
            "supplement designation 'ectenoot' should be accepted as alt display"
        );
        // IG parameters-validate-supplement-good response does NOT echo
        // used-supplement on $validate-code (only on $expand and $lookup),
        // so we don't assert its presence here. result=true is the proof
        // that the supplement designation rescued the display match.
    }

    #[tokio::test]
    async fn vs_validate_supplement_omitted_then_display_mismatch_fails() {
        // Mirror IG `parameters-validate-supplement-none-response`: same
        // request shape but no useSupplement → result=false because
        // 'ectenoot' is not in the base CS.
        let app = make_supplement_vs_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://hl7.org/fhir/test/ValueSet/extensions-all-ns"},
                {"name": "coding", "valueCoding": {
                    "system": "http://hl7.org/fhir/test/CodeSystem/extensions",
                    "code": "code1",
                    "display": "ectenoot"
                }}
            ]
        });
        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], false);
    }

    #[tokio::test]
    async fn vs_validate_unknown_supplement_returns_404() {
        let app = make_supplement_vs_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://hl7.org/fhir/test/ValueSet/extensions-all-ns"},
                {"name": "coding", "valueCoding": {
                    "system": "http://hl7.org/fhir/test/CodeSystem/extensions",
                    "code": "code1"
                }},
                {"name": "useSupplement", "valueCanonical": "http://does-not-exist/cs"}
            ]
        });
        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 404);
    }

    // ── Multi-issue OperationOutcome ─────────────────────────────────────────

    #[tokio::test]
    async fn vs_validate_unknown_system_emits_two_issues() {
        // Mirror IG fixture validation/simple-coding-bad-system: when the
        // Coding's system isn't loaded, the OperationOutcome should carry
        // BOTH a `code-invalid`/`not-in-vs` issue (code not in VS) and a
        // `not-found`/`not-found` issue (CodeSystem unknown).
        let app = make_vs_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/vs"},
                {
                    "name": "coding",
                    "valueCoding": {
                        "system": "http://unknown.org/cs",
                        "code": "anything"
                    }
                }
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 200);

        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let issues_param = params.iter().find(|p| p["name"] == "issues").unwrap();
        let issues = issues_param["resource"]["issue"].as_array().unwrap();
        assert_eq!(
            issues.len(),
            2,
            "expected 2 issues (code-invalid + not-found), got {issues:?}"
        );
        // One of the two issues must be code-invalid + not-in-vs.
        assert!(
            issues.iter().any(|i| {
                i["code"] == "code-invalid" && i["details"]["coding"][0]["code"] == "not-in-vs"
            }),
            "missing code-invalid/not-in-vs issue: {issues:?}"
        );
        // The other must be not-found / not-found pointing at the unknown CS.
        assert!(
            issues.iter().any(|i| {
                i["code"] == "not-found" && i["details"]["coding"][0]["code"] == "not-found"
            }),
            "missing not-found/not-found issue: {issues:?}"
        );
        // x-unknown-system parameter still echoed.
        assert!(
            params.iter().any(|p| p["name"] == "x-unknown-system"
                && p["valueCanonical"] == "http://unknown.org/cs"),
            "missing x-unknown-system param"
        );
    }

    #[tokio::test]
    async fn vs_validate_no_system_on_coding_emits_invalid_data_issue() {
        // Coding without `system` is a structural problem — emit
        // `invalid` / `invalid-data` rather than a generic not-in-vs issue.
        let app = make_vs_app();
        let body = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "url", "valueUri": "http://example.org/vs"},
                {"name": "coding", "valueCoding": {"code": "A"}}
            ]
        });

        let resp = post_json(app, "/ValueSet/$validate-code", body).await;
        assert_eq!(resp.status(), 200);
        let json = body_json(resp).await;
        let params = json["parameter"].as_array().unwrap();
        let result = params.iter().find(|p| p["name"] == "result").unwrap();
        assert_eq!(result["valueBoolean"], false);
        let issues = params.iter().find(|p| p["name"] == "issues").unwrap()["resource"]["issue"]
            .as_array()
            .unwrap()
            .clone();
        assert!(
            issues.iter().any(|i| {
                i["code"] == "invalid" && i["details"]["coding"][0]["code"] == "invalid-data"
            }),
            "expected invalid/invalid-data issue: {issues:?}"
        );
    }

    #[test]
    fn inline_expansion_finds_the_first_entry_in_order() {
        let entry = |system: &str, code: &str, display: &str| ExpansionContains {
            display: Some(display.into()),
            ..ExpansionContains::for_test(system, code)
        };
        let expansion = InlineExpansion::new(vec![
            entry("s2", "a", "first"),
            entry("s1", "a", "second"),
            entry("s1", "a", "third"),
        ]);
        let display = |system, code| {
            expansion
                .find(system, code)
                .and_then(|c| c.display.as_deref())
        };
        assert_eq!(display(None, "a"), Some("first"));
        assert_eq!(display(Some("s1"), "a"), Some("second"));
        assert_eq!(display(Some("s3"), "a"), None);
        assert_eq!(display(None, "b"), None);
    }
}
