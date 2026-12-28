//! Codes in a code space that a code system reserves for users to define
//! their own codes (`codesystem-reservedCodeSpace`), for `$lookup`,
//! `$validate-code` and `$expand`.
//!
//! The storage backends know the concepts a code system defines. A code in a
//! reserved code space is a valid code of the code system without being one
//! of them, so it is handled here, in one place for every backend:
//!
//! * The code is valid, whether or not anything defines it. Its display is
//!   the one a supplement in use gives it, or else the default display of the
//!   code space, which is a placeholder.
//! * A supplement marked global defines the code as the code system would: a
//!   different display is an error. A supplement the request or the value set
//!   refers to gives the code a display that is not the only correct one: a
//!   different display is a warning. When nothing defines the code any
//!   display is accepted.
//! * In a value set, the code is a member of an include of all of its code
//!   system and of an include that lists it. A filter never selects it: it
//!   has no properties and no place in a hierarchy.
//! * An expansion lists the reserved codes the value set lists, and is
//!   unclosed when the value set holds reserved codes it does not list.
//!
//! None of this is looked at for a code the code system defines, or for a
//! code system that reserves nothing. What a request can cost is bounded:
//! see [`MAX_VALUE_SETS`], [`MAX_IMPORT_DEPTH`] and [`MAX_LISTED_CODES`].

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use helios_persistence::tenant::TenantContext;
use serde_json::Value;

use super::supplements::supplements_in_use;
use crate::error::HtsError;
use crate::traits::{
    CodeSystemOperations, ConceptDesignation, MATCHES_PER_CHECK, ReservedCodeSpaces,
    SupplementInfo, TerminologyBackend, ValueSetOperations,
};
use crate::tx_resources::tx_value_set_in_params;
use crate::types::{
    ExpansionContains, LookupResponse, PropertyValue, ResourceSearchQuery, ValidateCodeResponse,
    ValidationIssue,
};

/// Message id of the note that a display was not checked because nothing
/// defines the code. `$validate-code` leaves the display of an answer that
/// carries it alone.
pub(crate) const DISPLAY_NOT_FIXED: &str = "Display_Name_Not_Fixed_use_Supplement";

/// Most value sets that are read to follow the imports
/// (`compose.include.valueSet`) of one value set.
pub(crate) const MAX_VALUE_SETS: usize = 32;

/// Deepest chain of imports that is followed.
pub(crate) const MAX_IMPORT_DEPTH: usize = 16;

/// Most codes in reserved code spaces that one value set may list, over all
/// the value sets it imports. An expansion of a value set that lists more is
/// refused.
pub(crate) const MAX_LISTED_CODES: usize = 10_000;

/// The most listed codes one `$expand` matches against reserved code spaces,
/// whether or not they are in one. Only the codes of code systems that
/// reserve a code space count: a code is matched against nothing else.
///
/// This bounds the matching of an expansion by count: at about 0.6 ms for a
/// code against the 16 most expensive spaces that can be stored (see
/// [`crate::traits::MAX_MATCHED_CODE_LEN`]), 12 s.
pub(crate) const MAX_MATCHED_CODES: usize = 20_000;

/// Most codes in one statement that reads what the code system or the
/// supplements say about the listed codes.
const CODES_PER_STATEMENT: usize = 500;

/// What defines a code in a reserved code space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DefinedBy {
    /// Nothing in scope: the display is the default display of the space.
    Nothing,
    /// A supplement the request or the value set refers to.
    Referenced,
    /// A supplement marked global, which is as if the code system did.
    Global,
}

/// A code in a reserved code space of its code system.
#[derive(Debug, Clone)]
pub(crate) struct ReservedCode {
    /// The reserved code spaces of the code system, and its version, name
    /// and language.
    pub code_system: Arc<ReservedCodeSpaces>,
    /// The display of the code: the one a supplement in use gives it (a
    /// global supplement first), or else the default display of the space.
    pub display: String,
    pub defined_by: DefinedBy,
    /// The displays the supplements in use give the code, in their order.
    pub displays: Vec<ConceptDesignation>,
    /// The canonicals of the global supplements that give the code a display.
    pub global_sources: Vec<String>,
}

/// Whether the designation of a supplement is a display of the code.
fn is_display(designation: &ConceptDesignation) -> bool {
    !designation.value.is_empty()
        && designation
            .use_code
            .as_deref()
            .is_none_or(|code| code.eq_ignore_ascii_case("display"))
}

/// What the supplements in `designations` make of a code in the reserved
/// code space `default_display` belongs to.
fn describe(
    code_system: &Arc<ReservedCodeSpaces>,
    default_display: &str,
    designations: Vec<ConceptDesignation>,
    global: &HashSet<&str>,
) -> ReservedCode {
    let displays: Vec<ConceptDesignation> = designations.into_iter().filter(is_display).collect();
    let from_global = |d: &&ConceptDesignation| {
        d.source
            .as_deref()
            .is_some_and(|source| global.contains(source))
    };
    let mut global_sources: Vec<String> = Vec::new();
    for display in displays.iter().filter(from_global) {
        let source = display.source.clone().unwrap_or_default();
        if !global_sources.contains(&source) {
            global_sources.push(source);
        }
    }
    let (display, defined_by) = match (displays.iter().find(from_global), displays.first()) {
        (Some(global), _) => (global.value.clone(), DefinedBy::Global),
        (None, Some(referenced)) => (referenced.value.clone(), DefinedBy::Referenced),
        (None, None) => (default_display.to_string(), DefinedBy::Nothing),
    };
    ReservedCode {
        code_system: code_system.clone(),
        display,
        defined_by,
        displays,
        global_sources,
    }
}

/// The supplements in use for a code system version: their URLs for the
/// statements that read them, and the canonicals of the global ones.
struct InUse {
    urls: Vec<String>,
    global: Vec<String>,
}

async fn in_use<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    referenced: &[SupplementInfo],
    system: &str,
    version: Option<&str>,
) -> Result<InUse, HtsError> {
    let supplements = supplements_in_use(backend, ctx, referenced, system, version).await;
    // A global supplement that is also referenced is still global.
    let all_global = backend.global_supplements(ctx).await?;
    let global = supplements
        .iter()
        .filter(|info| {
            all_global
                .iter()
                .any(|g| g.supplement_canonical == info.supplement_canonical)
        })
        .map(|info| info.supplement_canonical.clone())
        .collect();
    let mut urls: Vec<String> = Vec::new();
    for info in &supplements {
        let url = info.supplement_url().to_string();
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    Ok(InUse { urls, global })
}

/// `code` as a code in a reserved code space of `system`, or `None` when the
/// code system is not stored, reserves no code space or `code` is in none.
///
/// The caller has established that the code system does not define the code.
/// `version` is the version of the code system in use, or `None` for the one
/// the server prefers. `referenced` are the supplements the request or the
/// value set refers to; the global ones are added here.
///
/// One statement reads the code spaces of a code system version the first
/// time, none after that until the next write. A code that is in a space
/// costs the statements that read its displays from the supplements in use,
/// when there are any.
pub(crate) async fn resolve<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    system: &str,
    version: Option<&str>,
    code: &str,
    referenced: &[SupplementInfo],
) -> Result<Option<ReservedCode>, HtsError> {
    let Some(code_system) = backend.reserved_code_spaces(ctx, system, version).await? else {
        return Ok(None);
    };
    let Some(space) = code_system.space_of(code) else {
        return Ok(None);
    };
    let default_display = space.display().to_string();
    let supplements = in_use(
        backend,
        ctx,
        referenced,
        system,
        code_system.version.as_deref(),
    )
    .await?;
    let designations = if supplements.urls.is_empty() {
        Vec::new()
    } else {
        backend
            .supplement_designations(ctx, &supplements.urls, &[code.to_string()])
            .await?
            .remove(code)
            .unwrap_or_default()
    };
    let global: HashSet<&str> = supplements.global.iter().map(String::as_str).collect();
    Ok(Some(describe(
        &code_system,
        &default_display,
        designations,
        &global,
    )))
}

/// For each of `codes`, whether it is in a code space `code_system` reserves.
///
/// One match is bounded (see [`crate::traits::ReservedCodeSpaces`]), a list
/// of codes is as long as a value set makes it. A list of more than
/// [`MATCHES_PER_CHECK`] codes is therefore matched on a blocking thread, as
/// the stores do their work, and given up within that many matches once the
/// request is no longer waited for (client gone, request timeout).
pub(super) async fn held_by(
    code_system: &Arc<ReservedCodeSpaces>,
    codes: Vec<String>,
) -> Result<Vec<bool>, HtsError> {
    if codes.len() <= MATCHES_PER_CHECK {
        return Ok(codes
            .iter()
            .map(|code| code_system.space_of(code).is_some())
            .collect());
    }
    let code_system = code_system.clone();
    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    {
        use crate::backends::request_scope;
        request_scope::request_blocking(move || code_system.hold_each(&codes, request_scope::check))
            .await
            .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))?
    }
    #[cfg(not(any(feature = "sqlite", feature = "postgres")))]
    {
        code_system.hold_each(&codes, || Ok(()))
    }
}

// ── $lookup ──────────────────────────────────────────────────────────────────

/// What the backend would answer to `$lookup` of a code in a reserved code
/// space if the code system defined it: the display, and the `inactive`
/// property when `properties` asks for it (none named, or `*`, asks for
/// every property). The designations of the supplements in use are added by
/// `$lookup` itself, as for any code.
pub(crate) fn lookup_response(reserved: &ReservedCode, properties: &[String]) -> LookupResponse {
    let wants_inactive =
        properties.is_empty() || properties.iter().any(|p| p == "*" || p == "inactive");
    LookupResponse {
        name: reserved.code_system.name.clone().unwrap_or_default(),
        version: reserved.code_system.version.clone(),
        display: Some(reserved.display.clone()),
        // A display that a supplement gives is a designation of that
        // supplement, not the code system's own display.
        default_display: (reserved.defined_by == DefinedBy::Nothing)
            .then(|| reserved.display.clone()),
        definition: None,
        properties: if wants_inactive {
            vec![PropertyValue {
                code: "inactive".into(),
                value_type: "boolean".into(),
                value: "false".into(),
                description: None,
            }]
        } else {
            Vec::new()
        },
        designations: Vec::new(),
        not_selectable: false,
    }
}

// ── $validate-code ───────────────────────────────────────────────────────────

fn is_unknown_code(issue: &ValidationIssue) -> bool {
    issue
        .message_id
        .as_deref()
        .is_some_and(|id| id.starts_with("Unknown_Code_in"))
}

fn is_not_in_value_set(issue: &ValidationIssue) -> bool {
    issue.tx_code == "not-in-vs"
}

/// The text of a display that differs from the ones the code has, in the
/// words `$validate-code` uses for any code.
fn wrong_display_text(system: &str, code: &str, given: &str, reserved: &ReservedCode) -> String {
    let language = reserved.code_system.language.as_deref();
    let mut valid: Vec<String> = Vec::new();
    for display in &reserved.displays {
        let rendered = match display.language.as_deref().or(language) {
            Some(language) if !language.is_empty() => {
                format!("'{}' ({language})", display.value)
            }
            _ => format!("'{}'", display.value),
        };
        if !valid.contains(&rendered) {
            valid.push(rendered);
        }
    }
    let valid = match valid.as_slice() {
        [one] => format!("Valid display is {one}"),
        many => format!(
            "Valid display is one of {} choices: {}",
            many.len(),
            many.join(" or ")
        ),
    };
    format!("Wrong Display Name '{given}' for {system}#{code}. {valid} (for the language(s) '--')")
}

/// Judges the display the request gives for a code in a reserved code space.
///
/// The issue is the one `$validate-code` writes for a wrong display of any
/// code, with the severity the definition of the code calls for; the
/// response builder words it again with the languages of the request and
/// applies `lenient-display-validation`.
pub(crate) fn judge_display(
    system: &str,
    code: &str,
    given: Option<&str>,
    reserved: &ReservedCode,
    resp: &mut ValidateCodeResponse,
) {
    let Some(given) = given.filter(|display| !display.is_empty()) else {
        return;
    };
    let issue = |severity: &str, text: String, message_id: &str| ValidationIssue {
        severity: severity.into(),
        fhir_code: "invalid".into(),
        tx_code: "invalid-display".into(),
        text,
        expression: Some("Coding.display".into()),
        location: None,
        message_id: Some(message_id.into()),
    };
    if reserved.defined_by == DefinedBy::Nothing {
        // The default display is a placeholder: another display is neither
        // an error nor a warning.
        if !reserved.display.eq_ignore_ascii_case(given) {
            let language = match reserved.code_system.language.as_deref() {
                Some(language) if !language.is_empty() => format!(" ({language})"),
                _ => String::new(),
            };
            resp.issues.push(issue(
                "information",
                format!(
                    "The display name '{given}' is not a known display name for \
                     {system}#{code}. Known display is '{}'{language} (for the language(s) \
                     '--'). Use a supplement to define displays for user assigned codes",
                    reserved.display
                ),
                DISPLAY_NOT_FIXED,
            ));
        }
        return;
    }
    if reserved
        .displays
        .iter()
        .any(|display| display.value.eq_ignore_ascii_case(given))
    {
        return;
    }
    let severity = match reserved.defined_by {
        DefinedBy::Global => "error",
        _ => "warning",
    };
    let text = wrong_display_text(system, code, given, reserved);
    resp.issues.push(issue(
        severity,
        text.clone(),
        "Display_Name_for__should_be_one_of__instead_of",
    ));
    if severity == "error" {
        resp.result = false;
    }
    resp.message = Some(text);
}

/// The answer for a code the backend did not find, once it is known to be in
/// a reserved code space: the issues about the code go, the display is the
/// code's, and what else the backend said stays.
fn accept(
    system: &str,
    code: &str,
    given_display: Option<&str>,
    reserved: &ReservedCode,
    in_value_set: bool,
    resp: &mut ValidateCodeResponse,
) {
    resp.issues
        .retain(|issue| !is_unknown_code(issue) && (!in_value_set || !is_not_in_value_set(issue)));
    resp.display = Some(reserved.display.clone());
    // The backend did not look, and there is nothing to look up.
    resp.inactive = Some(false);
    if resp.cs_version.is_none() {
        resp.cs_version = reserved.code_system.version.clone();
    }
    let errors: Vec<&str> = resp
        .issues
        .iter()
        .filter(|issue| issue.severity == "error")
        .map(|issue| issue.text.as_str())
        .collect();
    resp.result = errors.is_empty();
    resp.message = (!errors.is_empty()).then(|| errors.join("; "));
    if resp.result {
        judge_display(system, code, given_display, reserved, resp);
    }
}

/// `CodeSystem/$validate-code`: turns the answer for a code the code system
/// does not define into the answer for a code in one of its reserved code
/// spaces, when it is one, and returns what the code is then.
///
/// A display that is given is judged here; a caller that judges it later
/// passes none and calls [`judge_display`]. Nothing is read unless the
/// backend answered that the code is unknown.
pub(crate) async fn rescue_code_system_answer<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    supplements: &[SupplementInfo],
    system: &str,
    code: &str,
    given_display: Option<&str>,
    resp: &mut ValidateCodeResponse,
) -> Result<Option<ReservedCode>, HtsError> {
    if resp.result || !resp.issues.iter().any(is_unknown_code) {
        return Ok(None);
    }
    let version = resp.cs_version.clone();
    let Some(reserved) =
        resolve(backend, ctx, system, version.as_deref(), code, supplements).await?
    else {
        return Ok(None);
    };
    accept(system, code, given_display, &reserved, true, resp);
    Ok(Some(reserved))
}

/// The value set a code is validated against, and where the value sets it
/// imports are found.
pub(crate) struct ValueSetSource<'a> {
    /// The value set itself, when the caller has it (an inline `valueSet`, a
    /// `tx-resource`, an instance-level call).
    pub resource: Option<&'a Value>,
    pub url: &'a str,
    pub version: Option<&'a str>,
    /// The parameters of the request, for its `tx-resource` value sets.
    pub params: &'a [Value],
    /// `default-valueset-version` of the request, by value set URL.
    pub default_versions: &'a HashMap<String, String>,
}

/// `ValueSet/$validate-code`: as [`rescue_code_system_answer`], for a code
/// the backend found neither in its code system nor in the value set.
///
/// A code in a reserved code space is a valid code. Whether it is in the
/// value set is read from the definition: see [`Definitions::selects`]. When
/// it is not, the answer still says so, and no longer says that the code is
/// unknown. Returns whether the answer changed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn rescue_value_set_answer<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    supplements: &[SupplementInfo],
    value_set: ValueSetSource<'_>,
    system: &str,
    code: &str,
    given_display: Option<&str>,
    resp: &mut ValidateCodeResponse,
) -> Result<bool, HtsError> {
    ReservedInValueSet::new(value_set, supplements)
        .rescue(backend, ctx, system, code, given_display, resp)
        .await
}

/// The reserved codes of one value set, for one request: the definition of
/// the value set and of the value sets it imports is read once, at the first
/// code that is in a reserved code space, however many codings the request
/// has. A request with no such code reads nothing.
pub(crate) struct ReservedInValueSet<'a> {
    value_set: ValueSetSource<'a>,
    supplements: &'a [SupplementInfo],
    /// `Some(None)` when the value set could not be read.
    definitions: Option<Option<Definitions>>,
}

impl<'a> ReservedInValueSet<'a> {
    pub(crate) fn new(value_set: ValueSetSource<'a>, supplements: &'a [SupplementInfo]) -> Self {
        Self {
            value_set,
            supplements,
            definitions: None,
        }
    }

    /// `code` as a code in a reserved code space of `system`, and whether
    /// the value set holds it; `None` for a code that is in no such space.
    /// `version` is the version of the code system in use, when it is known.
    pub(crate) async fn member<B: TerminologyBackend>(
        &mut self,
        backend: &B,
        ctx: &TenantContext,
        system: &str,
        version: Option<&str>,
        code: &str,
    ) -> Result<Option<(ReservedCode, bool)>, HtsError> {
        let Some(reserved) = resolve(backend, ctx, system, version, code, self.supplements).await?
        else {
            return Ok(None);
        };
        if self.definitions.is_none() {
            let scope = ImportScope {
                params: self.value_set.params,
                default_versions: self.value_set.default_versions,
            };
            let loaded;
            let root = match self.value_set.resource {
                Some(resource) => Some(resource),
                None => {
                    loaded = load_value_set(
                        backend,
                        ctx,
                        &scope,
                        self.value_set.url,
                        self.value_set.version,
                    )
                    .await?;
                    loaded.as_ref()
                }
            };
            self.definitions = Some(match root {
                Some(root) => Some(Definitions::read(backend, ctx, root, &scope).await?),
                None => None,
            });
        }
        let member = self
            .definitions
            .as_ref()
            .and_then(Option::as_ref)
            .is_some_and(|definitions| {
                definitions.selects(&Target {
                    system,
                    version: reserved.code_system.version.as_deref(),
                    code: Some(code),
                    any_case: reserved.code_system.any_case,
                })
            });
        Ok(Some((reserved, member)))
    }

    /// See [`rescue_value_set_answer`].
    pub(crate) async fn rescue<B: TerminologyBackend>(
        &mut self,
        backend: &B,
        ctx: &TenantContext,
        system: &str,
        code: &str,
        given_display: Option<&str>,
        resp: &mut ValidateCodeResponse,
    ) -> Result<bool, HtsError> {
        if resp.result || !resp.issues.iter().any(is_unknown_code) {
            return Ok(false);
        }
        let version = resp.cs_version.clone();
        let Some((reserved, member)) = self
            .member(backend, ctx, system, version.as_deref(), code)
            .await?
        else {
            return Ok(false);
        };
        if member {
            accept(system, code, given_display, &reserved, true, resp);
        } else {
            // Not in the value set, and a valid code: only the first is said.
            resp.issues.retain(|issue| !is_unknown_code(issue));
            resp.display = Some(reserved.display.clone());
            resp.inactive = Some(false);
            let errors: Vec<&str> = resp
                .issues
                .iter()
                .filter(|issue| issue.severity == "error")
                .map(|issue| issue.text.as_str())
                .collect();
            if !errors.is_empty() {
                resp.message = Some(errors.join("; "));
            }
        }
        Ok(true)
    }
}

/// `ValueSet/$validate-code` against a value set the request supplies, which
/// is answered from its expansion: the entry the expansion would have for
/// `code` if it could list every reserved code the value set holds. `None`
/// for a code that is in no reserved code space or not in the value set.
///
/// The caller has not found the code in the expansion. Supplements a request
/// refers to are not used on this path; global ones are.
pub(crate) async fn member_of_definition<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    value_set: &Value,
    params: &[Value],
    system: &str,
    code: &str,
) -> Result<Option<ExpansionContains>, HtsError> {
    let Some(reserved) = resolve(backend, ctx, system, None, code, &[]).await? else {
        return Ok(None);
    };
    let scope = ImportScope {
        params,
        default_versions: &HashMap::new(),
    };
    let definitions = Definitions::read(backend, ctx, value_set, &scope).await?;
    let member = definitions.selects(&Target {
        system,
        version: reserved.code_system.version.as_deref(),
        code: Some(code),
        any_case: reserved.code_system.any_case,
    });
    Ok(member.then(|| ExpansionContains {
        system: system.to_string(),
        version: reserved.code_system.version.clone(),
        code: code.to_string(),
        display: Some(reserved.display),
        is_abstract: None,
        inactive: None,
        designations: vec![],
        properties: vec![],
        extensions: vec![],
        contains: vec![],
    }))
}

// ── Value set definitions ────────────────────────────────────────────────────

/// Where the value sets a value set imports are found.
pub(crate) struct ImportScope<'a> {
    /// The parameters of the request, for its `tx-resource` value sets.
    pub params: &'a [Value],
    /// `default-valueset-version` of the request, by value set URL.
    pub default_versions: &'a HashMap<String, String>,
}

/// Reads the value set `url` as an import resolves it: a `tx-resource` of
/// the request first, then the store, at `version` or at the version the
/// server prefers. One statement for a version that is given, two otherwise.
async fn load_value_set<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    scope: &ImportScope<'_>,
    url: &str,
    version: Option<&str>,
) -> Result<Option<Value>, HtsError> {
    let version = version
        .map(str::to_string)
        .or_else(|| scope.default_versions.get(url).cloned());
    if let Some(supplied) = tx_value_set_in_params(scope.params, url, version.as_deref()) {
        return Ok(Some(supplied.clone()));
    }
    let version = match version {
        Some(version) => Some(version),
        None => ValueSetOperations::value_set_version_for_url(backend, ctx, url).await?,
    };
    let mut hits = ValueSetOperations::search(
        backend,
        ctx,
        ResourceSearchQuery {
            url: Some(url.to_string()),
            version,
            count: Some(1),
            ..Default::default()
        },
    )
    .await?;
    Ok(hits.pop())
}

/// One `compose.include` or `compose.exclude`, as far as a code in a reserved
/// code space is concerned.
#[derive(Debug, Default)]
struct Clause {
    system: Option<String>,
    version: Option<String>,
    /// The clause has a filter, which never selects a reserved code.
    filtered: bool,
    /// The codes the clause lists (`concept`), when it lists any.
    listed: Option<Vec<String>>,
    /// The same codes for looking one up, made at the first lookup in a long
    /// list: as written, and in lower case for a code system that is not
    /// case sensitive.
    exact: OnceLock<HashSet<String>>,
    folded: OnceLock<HashSet<String>>,
    /// The value sets the clause imports, as written.
    value_sets: Vec<String>,
}

impl Clause {
    fn read(clause: &Value) -> Self {
        let text = |name: &str| {
            clause
                .get(name)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let array = |name: &str| {
            clause
                .get(name)
                .and_then(Value::as_array)
                .filter(|items| !items.is_empty())
        };
        Self {
            system: text("system"),
            version: text("version"),
            filtered: array("filter").is_some(),
            listed: array("concept").map(|concepts| {
                concepts
                    .iter()
                    .filter_map(|concept| concept.get("code").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            }),
            value_sets: array("valueSet")
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            exact: OnceLock::new(),
            folded: OnceLock::new(),
        }
    }

    /// Whether the clause lists `code`, in any case when `any_case`. A list
    /// of more than [`LINEAR_LIST`] codes is indexed at the first question,
    /// so that asking about every code of a long list is not quadratic.
    fn lists(&self, code: &str, any_case: bool) -> bool {
        let Some(listed) = &self.listed else {
            return false;
        };
        if listed.len() <= LINEAR_LIST {
            return listed
                .iter()
                .any(|listed| listed == code || (any_case && listed.eq_ignore_ascii_case(code)));
        }
        if self
            .exact
            .get_or_init(|| listed.iter().cloned().collect())
            .contains(code)
        {
            return true;
        }
        any_case
            && self
                .folded
                .get_or_init(|| {
                    listed
                        .iter()
                        .map(|code| code.to_ascii_lowercase())
                        .collect()
                })
                .contains(&code.to_ascii_lowercase())
    }
}

/// Longest list of codes that is searched as it is.
const LINEAR_LIST: usize = 16;

/// The `compose` of one value set.
#[derive(Debug, Default)]
struct Definition {
    includes: Vec<Clause>,
    excludes: Vec<Clause>,
}

impl Definition {
    fn read(value_set: &Value) -> Self {
        let clauses = |name: &str| -> Vec<Clause> {
            value_set
                .pointer(&format!("/compose/{name}"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(Clause::read)
                .collect()
        };
        Self {
            includes: clauses("include"),
            excludes: clauses("exclude"),
        }
    }

    fn references(&self) -> impl Iterator<Item = &String> {
        self.includes
            .iter()
            .chain(&self.excludes)
            .flat_map(|clause| &clause.value_sets)
    }
}

/// A code in a reserved code space of `system`, or with no `code` any code
/// in one that no value set lists.
struct Target<'a> {
    system: &'a str,
    /// The version of the code system in use, when it has one.
    version: Option<&'a str>,
    code: Option<&'a str>,
    /// The code system is not case sensitive.
    any_case: bool,
}

/// The definition of a value set and of the value sets it imports, to any
/// depth, read once.
pub(crate) struct Definitions {
    root: Definition,
    /// By the reference as it is written in a `valueSet`. `None` for one
    /// that could not be read, or was not read because [`MAX_VALUE_SETS`]
    /// had been read already.
    imports: HashMap<String, Option<Definition>>,
}

impl Definitions {
    /// Reads `root` and what it imports. A value set without imports costs
    /// no statement; an import costs the statements of [`load_value_set`],
    /// and at most [`MAX_VALUE_SETS`] are read.
    pub(crate) async fn read<B: TerminologyBackend>(
        backend: &B,
        ctx: &TenantContext,
        root: &Value,
        scope: &ImportScope<'_>,
    ) -> Result<Self, HtsError> {
        let definition = Definition::read(root);
        let mut pending: Vec<String> = definition.references().cloned().collect();
        let mut imports: HashMap<String, Option<Definition>> = HashMap::new();
        let mut read = 0usize;
        while let Some(reference) = pending.pop() {
            if imports.contains_key(&reference) {
                continue;
            }
            let found = if let Some(id) = reference.strip_prefix('#') {
                // A value set contained in the one being read.
                root.get("contained")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .find(|contained| contained.get("id").and_then(Value::as_str) == Some(id))
                    .cloned()
            } else if read == MAX_VALUE_SETS {
                None
            } else {
                read += 1;
                let (url, version) = match reference.split_once('|') {
                    Some((url, version)) => (url, Some(version)),
                    None => (reference.as_str(), None),
                };
                load_value_set(backend, ctx, scope, url, version).await?
            };
            let imported = found.as_ref().map(Definition::read);
            if let Some(imported) = &imported {
                pending.extend(imported.references().cloned());
            }
            imports.insert(reference, imported);
        }
        Ok(Self {
            root: definition,
            imports,
        })
    }

    /// Whether the value set holds the reserved code `target`.
    ///
    /// An include of the code system of the code holds it when it has no
    /// filter and either lists the code or lists nothing (all of the code
    /// system), and every value set the include imports holds it too. An
    /// include that only imports holds what all of its value sets hold. An
    /// exclude takes away what it would hold as an include.
    ///
    /// `false` when the answer depends on a value set that was not read
    /// (missing, past [`MAX_VALUE_SETS`], deeper than [`MAX_IMPORT_DEPTH`] or
    /// in a cycle): the code is then treated as any code the code system does
    /// not define.
    fn selects(&self, target: &Target<'_>) -> bool {
        let unknown = Cell::new(false);
        let selected = self.definition_selects(&self.root, target, 0, &unknown);
        selected && !unknown.get()
    }

    fn definition_selects(
        &self,
        definition: &Definition,
        target: &Target<'_>,
        depth: usize,
        unknown: &Cell<bool>,
    ) -> bool {
        if depth > MAX_IMPORT_DEPTH {
            unknown.set(true);
            return false;
        }
        definition
            .includes
            .iter()
            .any(|clause| self.clause_selects(clause, target, depth, unknown))
            && !definition
                .excludes
                .iter()
                .any(|clause| self.clause_selects(clause, target, depth, unknown))
    }

    fn clause_selects(
        &self,
        clause: &Clause,
        target: &Target<'_>,
        depth: usize,
        unknown: &Cell<bool>,
    ) -> bool {
        match clause.system.as_deref() {
            Some(system) => {
                if system != target.system || clause.filtered {
                    return false;
                }
                // A clause that names another version of the code system
                // than the one in use is about other codes.
                if let (Some(pinned), Some(used)) = (clause.version.as_deref(), target.version) {
                    if pinned != used {
                        return false;
                    }
                }
                let holds = match (&clause.listed, target.code) {
                    (None, _) => true,
                    (Some(_), None) => false,
                    (Some(_), Some(code)) => clause.lists(code, target.any_case),
                };
                if !holds {
                    return false;
                }
            }
            None if clause.value_sets.is_empty() => return false,
            None => {}
        }
        clause
            .value_sets
            .iter()
            .all(|reference| match self.imports.get(reference) {
                Some(Some(imported)) => {
                    self.definition_selects(imported, target, depth + 1, unknown)
                }
                _ => {
                    unknown.set(true);
                    false
                }
            })
    }

    /// Every definition that was read, the root first.
    fn all(&self) -> impl Iterator<Item = &Definition> {
        std::iter::once(&self.root).chain(self.imports.values().flatten())
    }
}

// ── $expand ──────────────────────────────────────────────────────────────────

/// What `$expand` needs to know about one expansion.
pub(crate) struct ExpansionScope<'a> {
    pub imports: ImportScope<'a>,
    /// The supplements the request or the value set refers to.
    pub supplements: &'a [SupplementInfo],
    /// `force-system-version` of the request, by code system URL.
    pub forced_versions: &'a HashMap<String, String>,
    /// `system-version` of the request, by code system URL.
    pub default_versions: &'a HashMap<String, String>,
    /// The text `filter` of the request.
    pub filter: Option<&'a str>,
}

impl ExpansionScope<'_> {
    /// The version of `system` an include that names `pinned` asks for.
    fn version(&self, system: &str, pinned: Option<&str>) -> Option<String> {
        self.forced_versions
            .get(system)
            .map(String::as_str)
            .or(pinned)
            .or_else(|| self.default_versions.get(system).map(String::as_str))
            .map(str::to_string)
    }
}

/// What reserved code spaces add to the expansion of a value set.
#[derive(Debug, Default)]
pub(crate) struct ExpansionAdditions {
    /// The codes in reserved code spaces that the value set lists and holds,
    /// in the order the definition lists them. They follow the codes the
    /// backend expanded.
    pub listed: Vec<ExpansionContains>,
    /// The canonicals of the global supplements that give one of `listed`
    /// its display.
    pub used_global_supplements: Vec<String>,
    /// A code system whose reserved codes the value set holds without
    /// listing them, which is why the expansion is not closed.
    pub unclosed_by: Option<String>,
}

impl ExpansionAdditions {
    /// Takes the codes of `listed` out of `page`, the entries a backend
    /// returned, and returns how many it took.
    ///
    /// A backend expands what code systems define, and `listed` holds only
    /// codes their code systems do not define, so a backend that answered
    /// from the general path returns none of them. A short cut that answers
    /// with the codes as the compose writes them does (the paged and the
    /// text-filter routes did, #4138). Those routes decline a compose that
    /// lists codes of a code system with reserved code spaces; this is what
    /// keeps a route that does not from listing a reserved code twice, once
    /// as written and once as it is added here.
    pub(crate) fn take_out_of(&self, page: &mut Vec<ExpansionContains>) -> usize {
        if self.listed.is_empty() || page.is_empty() {
            return 0;
        }
        let listed: HashSet<(&str, &str)> = self
            .listed
            .iter()
            .map(|entry| (entry.system.as_str(), entry.code.as_str()))
            .collect();
        let before = page.len();
        page.retain(|entry| !listed.contains(&(entry.system.as_str(), entry.code.as_str())));
        before - page.len()
    }

    /// The part of `listed` that belongs on the page `offset` / `count` of
    /// an expansion whose other entries number `total`, of which the page
    /// already holds `on_page`.
    pub(crate) fn page(
        self,
        total: usize,
        on_page: usize,
        offset: usize,
        count: Option<usize>,
    ) -> Vec<ExpansionContains> {
        let skip = offset.saturating_sub(total);
        let room = match count {
            Some(count) => count.saturating_sub(on_page),
            None => usize::MAX,
        };
        // Nothing follows a page that does not reach the end of the others.
        if offset.saturating_add(on_page) < total {
            return Vec::new();
        }
        self.listed.into_iter().skip(skip).take(room).collect()
    }
}

/// Whether `entry` matches the text `filter` of an expansion: every word of
/// the filter is in the code or the display, in any case.
fn matches_filter(entry: &ExpansionContains, filter: &str) -> bool {
    let code = entry.code.to_lowercase();
    let display = entry.display.as_deref().unwrap_or_default().to_lowercase();
    filter
        .split_whitespace()
        .map(str::to_lowercase)
        .all(|word| code.contains(&word) || display.contains(&word))
}

/// What reserved code spaces add to the expansion of `value_set`.
///
/// Costs nothing but the cached answer per code system the definition names
/// when none of them reserves a code space, plus the statements that read
/// the value sets it imports (see [`Definitions::read`]). When one does, the
/// listed codes in its spaces cost three statements per
/// [`CODES_PER_STATEMENT`] of them: one asks the code system which it
/// defines, two read the displays of the supplements in use.
///
/// # Errors
///
/// [`HtsError::TooCostly`] when the value set lists more than
/// [`MAX_LISTED_CODES`] codes in reserved code spaces, or more than
/// [`MAX_MATCHED_CODES`] codes of code systems that reserve code spaces.
pub(crate) async fn expansion_additions<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    value_set: &Value,
    scope: &ExpansionScope<'_>,
) -> Result<ExpansionAdditions, HtsError> {
    // Nothing is read for a value set that names no code system and imports
    // nothing (an expansion-only value set, an empty compose).
    let root = Definition::read(value_set);
    if root.includes.is_empty() {
        return Ok(ExpansionAdditions::default());
    }
    let definitions = Definitions::read(backend, ctx, value_set, &scope.imports).await?;

    // The code system versions the definition takes codes from without a
    // filter, with the codes it lists from each.
    type Named = (String, Option<String>);
    let mut named: Vec<(Named, Vec<&str>, bool)> = Vec::new();
    for clause in definitions.all().flat_map(|d| &d.includes) {
        let Some(system) = clause.system.as_deref().filter(|_| !clause.filtered) else {
            continue;
        };
        let key = (
            system.to_string(),
            scope.version(system, clause.version.as_deref()),
        );
        let at = match named.iter().position(|(have, _, _)| *have == key) {
            Some(at) => at,
            None => {
                named.push((key, Vec::new(), false));
                named.len() - 1
            }
        };
        match &clause.listed {
            Some(listed) => named[at].1.extend(listed.iter().map(String::as_str)),
            None => named[at].2 = true,
        }
    }

    let mut additions = ExpansionAdditions::default();
    let mut budget = MAX_LISTED_CODES;
    let mut to_match = MAX_MATCHED_CODES;
    for ((system, version), listed, whole) in named {
        let Some(code_system) = backend
            .reserved_code_spaces(ctx, &system, version.as_deref())
            .await?
        else {
            continue;
        };
        if code_system.is_empty() {
            continue;
        }
        let used = code_system.version.as_deref();
        if whole
            && additions.unclosed_by.is_none()
            && definitions.selects(&Target {
                system: &system,
                version: used,
                code: None,
                any_case: code_system.any_case,
            })
        {
            additions.unclosed_by = Some(match used {
                Some(version) => format!("{system}|{version}"),
                None => system.clone(),
            });
        }

        // The listed codes that are in a reserved code space and in the
        // value set, once each.
        let mut seen: HashSet<&str> = HashSet::new();
        let listed: Vec<String> = listed
            .into_iter()
            .filter(|code| seen.insert(code))
            .map(str::to_string)
            .collect();
        to_match = to_match.checked_sub(listed.len()).ok_or_else(|| {
            HtsError::TooCostly(format!(
                "The value set lists more than {MAX_MATCHED_CODES} codes of code systems that \
                 reserve code spaces; expand it in parts"
            ))
        })?;
        let held = held_by(&code_system, listed.clone()).await?;
        let mut candidates: Vec<String> = Vec::new();
        for (code, _) in listed.into_iter().zip(held).filter(|(_, held)| *held) {
            if budget == 0 {
                return Err(HtsError::TooCostly(format!(
                    "The value set lists more than {MAX_LISTED_CODES} codes in reserved code \
                     spaces of their code systems; expand it in parts"
                )));
            }
            budget -= 1;
            if definitions.selects(&Target {
                system: &system,
                version: used,
                code: Some(&code),
                any_case: code_system.any_case,
            }) {
                candidates.push(code);
            }
        }
        if candidates.is_empty() {
            continue;
        }
        let supplements = in_use(backend, ctx, scope.supplements, &system, used).await?;
        let global: HashSet<&str> = supplements.global.iter().map(String::as_str).collect();
        for codes in candidates.chunks(CODES_PER_STATEMENT) {
            // A code the code system defines is the backend's to expand.
            let defined =
                CodeSystemOperations::concept_codes_present(backend, ctx, &system, used, codes)
                    .await?
                    .present;
            let mut designations = if supplements.urls.is_empty() {
                HashMap::new()
            } else {
                backend
                    .supplement_designations(ctx, &supplements.urls, codes)
                    .await?
            };
            for code in codes.iter().filter(|code| !defined.contains(*code)) {
                let Some(space) = code_system.space_of(code) else {
                    continue;
                };
                let reserved = describe(
                    &code_system,
                    space.display(),
                    designations.remove(code).unwrap_or_default(),
                    &global,
                );
                let entry = ExpansionContains {
                    system: system.clone(),
                    version: used.map(str::to_string),
                    code: code.clone(),
                    display: Some(reserved.display),
                    is_abstract: None,
                    inactive: None,
                    designations: vec![],
                    properties: vec![],
                    extensions: vec![],
                    contains: vec![],
                };
                if scope
                    .filter
                    .is_some_and(|filter| !matches_filter(&entry, filter))
                {
                    continue;
                }
                for source in reserved.global_sources {
                    if !additions.used_global_supplements.contains(&source) {
                        additions.used_global_supplements.push(source);
                    }
                }
                additions.listed.push(entry);
            }
        }
    }
    Ok(additions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CS: &str = "http://example.org/cs";

    fn definitions(root: Value, imports: Vec<(&str, Option<Value>)>) -> Definitions {
        Definitions {
            root: Definition::read(&root),
            imports: imports
                .into_iter()
                .map(|(reference, value_set)| {
                    (
                        reference.to_string(),
                        value_set.as_ref().map(Definition::read),
                    )
                })
                .collect(),
        }
    }

    fn compose(include: Value, exclude: Value) -> Value {
        json!({"resourceType": "ValueSet", "compose": {"include": include, "exclude": exclude}})
    }

    fn code(code: &str) -> Target<'_> {
        Target {
            system: CS,
            version: Some("1"),
            code: Some(code),
            any_case: false,
        }
    }

    const UNLISTED: Target<'static> = Target {
        system: CS,
        version: Some("1"),
        code: None,
        any_case: false,
    };

    #[test]
    fn an_include_of_all_of_the_code_system_holds_every_reserved_code() {
        let all = definitions(compose(json!([{"system": CS}]), json!([])), vec![]);
        assert!(all.selects(&code("X1")));
        assert!(all.selects(&UNLISTED));
        let other = definitions(
            compose(json!([{"system": "http://example.org/other"}]), json!([])),
            vec![],
        );
        assert!(!other.selects(&code("X1")));
        assert!(!other.selects(&UNLISTED));
    }

    #[test]
    fn an_include_that_lists_codes_holds_those_only() {
        let listed = definitions(
            compose(
                json!([{"system": CS, "concept": [{"code": "A"}, {"code": "X1"}]}]),
                json!([]),
            ),
            vec![],
        );
        assert!(listed.selects(&code("X1")));
        assert!(!listed.selects(&code("X2")));
        assert!(!listed.selects(&code("x1")));
        assert!(!listed.selects(&UNLISTED));
        assert!(listed.selects(&Target {
            any_case: true,
            ..code("x1")
        }));
    }

    #[test]
    fn a_filter_never_selects_a_reserved_code() {
        for filter in [
            json!({"property": "concept", "op": "in", "value": "A,X1"}),
            json!({"property": "code", "op": "regex", "value": "X.*"}),
            json!({"property": "concept", "op": "is-not-a", "value": "A"}),
        ] {
            let filtered = definitions(
                compose(json!([{"system": CS, "filter": [filter]}]), json!([])),
                vec![],
            );
            assert!(!filtered.selects(&code("X1")));
            assert!(!filtered.selects(&UNLISTED));
        }
    }

    #[test]
    fn an_exclude_takes_away_what_it_would_hold() {
        let include = json!([{"system": CS}]);
        let listed = definitions(
            compose(
                include.clone(),
                json!([{"system": CS, "concept": [{"code": "X1"}]}]),
            ),
            vec![],
        );
        assert!(!listed.selects(&code("X1")));
        assert!(listed.selects(&code("X2")));
        assert!(listed.selects(&UNLISTED));
        let all = definitions(compose(include.clone(), json!([{"system": CS}])), vec![]);
        assert!(!all.selects(&code("X1")));
        assert!(!all.selects(&UNLISTED));
        // A filter in an exclude selects no reserved code either.
        let filtered = definitions(
            compose(
                include,
                json!([{"system": CS, "filter": [
                    {"property": "code", "op": "regex", "value": "X.*"}]}]),
            ),
            vec![],
        );
        assert!(filtered.selects(&code("X1")));
    }

    #[test]
    fn a_clause_for_another_version_is_about_other_codes() {
        let pinned = |version: &str| {
            definitions(
                compose(json!([{"system": CS, "version": version}]), json!([])),
                vec![],
            )
        };
        assert!(pinned("1").selects(&code("X1")));
        assert!(!pinned("2").selects(&code("X1")));
        // Nothing contradicts the pin when the code system has no version.
        assert!(pinned("2").selects(&Target {
            version: None,
            ..code("X1")
        }));
    }

    #[test]
    fn imports_are_followed_and_intersected() {
        let all = compose(json!([{"system": CS}]), json!([]));
        let only_x1 = compose(
            json!([{"system": CS, "concept": [{"code": "X1"}]}]),
            json!([]),
        );
        // Only an import: what the imported value set holds.
        let importing = definitions(
            compose(
                json!([{"valueSet": ["http://example.org/vs/all"]}]),
                json!([]),
            ),
            vec![("http://example.org/vs/all", Some(all.clone()))],
        );
        assert!(importing.selects(&code("X9")));
        assert!(importing.selects(&UNLISTED));
        // Two imports in one include: what both hold.
        let both = definitions(
            compose(
                json!([{"valueSet": ["http://example.org/vs/all", "http://example.org/vs/x1"]}]),
                json!([]),
            ),
            vec![
                ("http://example.org/vs/all", Some(all.clone())),
                ("http://example.org/vs/x1", Some(only_x1.clone())),
            ],
        );
        assert!(both.selects(&code("X1")));
        assert!(!both.selects(&code("X9")));
        assert!(!both.selects(&UNLISTED));
        // A system and an import in one include: both must hold the code.
        let narrowed = definitions(
            compose(
                json!([{"system": CS, "valueSet": ["http://example.org/vs/x1"]}]),
                json!([]),
            ),
            vec![("http://example.org/vs/x1", Some(only_x1.clone()))],
        );
        assert!(narrowed.selects(&code("X1")));
        assert!(!narrowed.selects(&code("X9")));
        // An exclude by import.
        let without = definitions(
            compose(
                json!([{"system": CS}]),
                json!([{"valueSet": ["http://example.org/vs/x1"]}]),
            ),
            vec![("http://example.org/vs/x1", Some(only_x1))],
        );
        assert!(!without.selects(&code("X1")));
        assert!(without.selects(&code("X9")));
    }

    #[test]
    fn an_import_that_was_not_read_decides_nothing() {
        let all = json!([{"system": CS}]);
        // In an include: not selected.
        let missing = definitions(
            compose(
                json!([{"valueSet": ["http://example.org/vs/gone"]}]),
                json!([]),
            ),
            vec![("http://example.org/vs/gone", None)],
        );
        assert!(!missing.selects(&code("X1")));
        // In an exclude: the code may be taken away, so it is not selected.
        let excluded = definitions(
            compose(
                all.clone(),
                json!([{"valueSet": ["http://example.org/vs/gone"]}]),
            ),
            vec![("http://example.org/vs/gone", None)],
        );
        assert!(!excluded.selects(&code("X1")));
        // A cycle ends at the depth limit, and decides nothing either.
        let cyclic = compose(
            json!([{"valueSet": ["http://example.org/vs/loop"]}]),
            json!([]),
        );
        let looping = definitions(
            cyclic.clone(),
            vec![("http://example.org/vs/loop", Some(cyclic))],
        );
        assert!(!looping.selects(&code("X1")));
        // Another include that holds the code does not make up for it: the
        // exclude side of the same value set is not known.
        let partly = definitions(
            compose(
                json!([{"system": CS}, {"valueSet": ["http://example.org/vs/gone"]}]),
                json!([]),
            ),
            vec![("http://example.org/vs/gone", None)],
        );
        assert!(partly.selects(&code("X1")));
    }

    #[test]
    fn the_listed_codes_follow_the_page_of_the_others() {
        let entry = |code: &str| ExpansionContains {
            system: CS.into(),
            version: None,
            code: code.into(),
            display: None,
            is_abstract: None,
            inactive: None,
            designations: vec![],
            properties: vec![],
            extensions: vec![],
            contains: vec![],
        };
        let additions = || ExpansionAdditions {
            listed: vec![entry("X1"), entry("X2"), entry("X3")],
            ..Default::default()
        };
        let codes = |page: Vec<ExpansionContains>| -> Vec<String> {
            page.into_iter().map(|entry| entry.code).collect()
        };
        // No paging: all of them.
        assert_eq!(codes(additions().page(5, 5, 0, None)), ["X1", "X2", "X3"]);
        // A page that ends before the others do gets none.
        assert!(additions().page(5, 2, 0, Some(2)).is_empty());
        // The page on which the others end is filled up.
        assert_eq!(codes(additions().page(5, 1, 4, Some(3))), ["X1", "X2"]);
        // A page past the others starts where the last one stopped.
        assert_eq!(codes(additions().page(5, 0, 7, Some(3))), ["X3"]);
        assert!(additions().page(5, 0, 8, Some(3)).is_empty());
        // `count = 0` asks for the total only.
        assert!(additions().page(5, 0, 0, Some(0)).is_empty());
        // Nothing else in the expansion.
        assert_eq!(codes(additions().page(0, 0, 1, Some(1))), ["X2"]);
    }

    #[test]
    fn the_text_filter_looks_at_code_and_display() {
        let entry = ExpansionContains {
            system: CS.into(),
            version: None,
            code: "XG1".into(),
            display: Some("Global Code One".into()),
            is_abstract: None,
            inactive: None,
            designations: vec![],
            properties: vec![],
            extensions: vec![],
            contains: vec![],
        };
        for matching in ["global", "CODE one", "xg", "one xg1"] {
            assert!(matches_filter(&entry, matching), "{matching}");
        }
        for other in ["local", "global two"] {
            assert!(!matches_filter(&entry, other), "{other}");
        }
    }

    #[test]
    fn a_display_of_a_global_supplement_defines_the_code() {
        let code_system = Arc::new(ReservedCodeSpaces::from_code_system(&json!({
            "resourceType": "CodeSystem", "url": CS, "language": "en",
            "extension": [{
                "url": crate::traits::RESERVED_CODE_SPACE_EXTENSION_URL,
                "extension": [{"url": "reservedCodeSpace", "valueString": "X.+"}]
            }]
        })));
        let display = |value: &str, source: &str, use_code: Option<&str>| ConceptDesignation {
            language: None,
            use_system: None,
            use_code: use_code.map(str::to_string),
            value: value.into(),
            source: Some(source.into()),
        };
        let global: HashSet<&str> = ["http://example.org/global|1"].into();

        let nothing = describe(&code_system, "User-assigned", vec![], &global);
        assert_eq!(nothing.defined_by, DefinedBy::Nothing);
        assert_eq!(nothing.display, "User-assigned");

        // A designation with another use is not a display, and defines nothing.
        let synonym = describe(
            &code_system,
            "User-assigned",
            vec![display(
                "Syn",
                "http://example.org/local|1",
                Some("synonym"),
            )],
            &global,
        );
        assert_eq!(synonym.defined_by, DefinedBy::Nothing);

        let referenced = describe(
            &code_system,
            "User-assigned",
            vec![display("Local", "http://example.org/local|1", None)],
            &global,
        );
        assert_eq!(referenced.defined_by, DefinedBy::Referenced);
        assert_eq!(referenced.display, "Local");
        assert!(referenced.global_sources.is_empty());

        // The global supplement wins whatever the order.
        let both = describe(
            &code_system,
            "User-assigned",
            vec![
                display("Local", "http://example.org/local|1", None),
                display("Global", "http://example.org/global|1", None),
            ],
            &global,
        );
        assert_eq!(both.defined_by, DefinedBy::Global);
        assert_eq!(both.display, "Global");
        assert_eq!(both.global_sources, ["http://example.org/global|1"]);
        assert_eq!(
            wrong_display_text(CS, "X1", "Other", &both),
            "Wrong Display Name 'Other' for http://example.org/cs#X1. Valid display is one \
             of 2 choices: 'Local' (en) or 'Global' (en) (for the language(s) '--')"
        );
    }
    #[test]
    fn listed_codes_a_backend_returned_are_taken_out_of_its_page() {
        let entry = |system: &str, code: &str, display: Option<&str>| ExpansionContains {
            system: system.to_string(),
            version: None,
            code: code.to_string(),
            display: display.map(str::to_string),
            is_abstract: None,
            inactive: None,
            designations: vec![],
            properties: vec![],
            extensions: vec![],
            contains: vec![],
        };
        let additions = ExpansionAdditions {
            listed: vec![
                entry("s", "X1", Some("User-assigned")),
                entry("s", "X2", Some("User-assigned")),
            ],
            ..ExpansionAdditions::default()
        };
        // The codes as a compose writes them: no display, another system.
        let mut page = vec![
            entry("s", "A1", Some("Code A1")),
            entry("s", "X1", None),
            entry("other", "X1", None),
            entry("s", "X2", None),
        ];
        assert_eq!(additions.take_out_of(&mut page), 2);
        let left: Vec<(&str, &str)> = page
            .iter()
            .map(|e| (e.system.as_str(), e.code.as_str()))
            .collect();
        assert_eq!(left, [("s", "A1"), ("other", "X1")]);
        // Nothing to take out of a page of the general path.
        assert_eq!(additions.take_out_of(&mut page), 0);
        assert_eq!(ExpansionAdditions::default().take_out_of(&mut page), 0);
    }
}
