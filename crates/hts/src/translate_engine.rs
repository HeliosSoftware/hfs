//! The rules of `ConceptMap/$translate`, shared by the storage backends.
//!
//! A backend answers [`ConceptMapOperations::translate`] by calling
//! [`translate`] with itself: this module decides which maps apply and what
//! they say, and reads storage only through
//! [`ConceptMapOperations::translate_maps`],
//! [`ConceptMapOperations::translate_elements`] and the value set and code
//! system operations. SQLite and PostgreSQL therefore answer alike.
//!
//! What a translation of one concept does:
//!
//! 1. **The maps.** The map the request names (`url`), or without one every
//!    stored map with a group from the concept's code system (to the
//!    requested target system, when there is one). A named map that is not
//!    stored is an answer (`result = false` and an issue), not an error.
//! 2. **Scope.** A map applies to a concept only when the concept is in the
//!    map's `sourceScope` (R4 `source[x]`), named map or not; in reverse it is
//!    the `targetScope`. A scope value set this server cannot evaluate does
//!    not limit the map.
//! 3. **Elements, then `unmapped`.** Each group reports the targets of its
//!    elements for the code, or that the code has no mapping (`noMap`). A
//!    group with no element for the code falls back to its `unmapped`:
//!    `fixed` (a code, or every code of a value set), `use-source-code`, or
//!    `other-map`, which is followed up to [`MAX_OTHER_MAP_DEPTH`] maps deep.
//!    When the request names no map, `unmapped` is a fallback across maps
//!    too: it is used only when no applicable map has an element for the
//!    code.
//! 4. **Provenance.** Without a named map only the maps of the strongest
//!    authority rank among those that answer are used (#3225).
//! 5. **Targets.** Each target is checked against its code system (an
//!    unknown code system is a `note`, an invalid code an `error`), and
//!    against the requested target scope, which drops targets outside it.
//!
//! Statements per translation do not grow with the number of matches: the
//! maps and the elements are one statement each, a scope is checked once per
//! value set, and the targets of one code system are checked together. The
//! exceptions are bounded, per request: at most [`MAX_TARGET_CONFIRMATIONS`]
//! targets that their code system does not list are validated one by one,
//! and with a target scope at most [`MAX_TARGET_SCOPE_CHECKS`] distinct
//! targets are checked against it.
//!
//! What a request can make the server read is bounded as well, since the
//! operation is open to anyone who can reach the server: the scopes of at
//! most [`MAX_SCOPE_CHECKS`] maps, the codes of at most
//! [`MAX_TARGET_SYSTEMS_CHECKED`] target code systems, at most
//! [`MAX_EXPANSIONS`] value set expansions of [`MAX_VALUE_SET_CODES`] codes,
//! and at most [`MAX_DELEGATIONS`] `other-map` references. The storage
//! backends bound the group and element rows of one read, and the matches of
//! an answer are bounded in number and, since a map's comments and
//! `dependsOn` / `product` are repeated in every match, in bytes.
//!
//! Every one of these limits is the request's, not the coding's: the
//! codings of a CodeableConcept are translated with one [`Reader`], which
//! holds the counters and what was already read. That a value set cannot be
//! evaluated (it is not stored, say) is found out once a request, whatever
//! the number of codes that would have been looked up in it, and at most
//! [`MAX_FAILED_SCOPE_LOOKUPS`] map scopes are looked up in vain: with more
//! scopes than that, those that resolve to no value set are told apart in
//! one statement and not looked up.
//!
//! The rows read to evaluate value sets have one total for the request as
//! well (`HTS_MAX_COMPOSE_ROWS`); a request that spends it is refused as
//! `too-costly`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use helios_persistence::tenant::TenantContext;
use serde::Deserialize;

use crate::backends::request_rows;
use crate::backends::{
    MAX_TRANSLATE_CONTENT_BYTES, MAX_TRANSLATE_MATCHES, ensure_translate_within,
};
use crate::error::HtsError;
use crate::operations::format::json_bytes;
use crate::traits::{CodeSystemOperations, ConceptMapOperations, ValueSetOperations};
use crate::types::{
    ExpandRequest, MapGroupQuery, StoredMap, StoredMapElement, StoredMapGroup, TranslateIssue,
    TranslateRequest, TranslateResponse, TranslationMatch, ValidateCodeRequest,
};

/// How many maps an `unmapped.mode = other-map` chain may go through.
pub const MAX_OTHER_MAP_DEPTH: usize = 8;

/// The most codes a value set may stand for where a map names one in place
/// of a code (`target.valueSet`, `unmapped.valueSet`, `element.valueSet`).
pub const MAX_VALUE_SET_CODES: u32 = 1000;

/// The most targets, of those their code system does not list, that one
/// request validates one by one before one is reported as invalid.
pub const MAX_TARGET_CONFIRMATIONS: usize = 20;

/// The most distinct targets one request checks against a requested target
/// scope.
pub const MAX_TARGET_SCOPE_CHECKS: usize = 50;

/// The most value sets one request checks its concepts against to see
/// which maps apply (their source scopes; in reverse their target scopes). A
/// scope this server cannot evaluate limits no map and is not counted (see
/// [`MAX_FAILED_SCOPE_LOOKUPS`]). A
/// request that names no map can meet any number of maps from the concept's
/// code system: the maps whose scope is not checked are left out, and the
/// message says so.
pub const MAX_SCOPE_CHECKS: usize = 50;

/// The most map scopes one request looks up in vain. A scope that names no
/// value set this server can evaluate does not limit its map, and finding
/// that out is the slow path of `$validate-code`. A request that could
/// meet more such scopes first asks, in one statement, which of its scopes
/// resolve to a value set at all (`value_sets_resolvable`); one that does
/// not is not looked up, since the lookup could only fail. The answer is
/// the same either way.
pub const MAX_FAILED_SCOPE_LOOKUPS: usize = 4;

/// How often one value set may fail to evaluate, for a reason that could be
/// the code's, before it is taken as one this server cannot evaluate.
const MAX_FAILURES_PER_VALUE_SET: usize = 3;

/// The most value sets one request expands where maps name a value set
/// in place of a code, and the most `other-map` delegations it follows over
/// all the maps it consults.
pub const MAX_EXPANSIONS: usize = 20;
/// See [`MAX_EXPANSIONS`].
pub const MAX_DELEGATIONS: usize = 20;

/// The most target code systems (with their versions) whose codes one
/// request checks. The targets in any further code system carry a note
/// that they were not validated.
pub const MAX_TARGET_SYSTEMS_CHECKED: usize = 20;

/// What the backend has to provide.
pub trait TranslateStore: CodeSystemOperations + ValueSetOperations + ConceptMapOperations {}
impl<T: CodeSystemOperations + ValueSetOperations + ConceptMapOperations> TranslateStore for T {}

/// `ConceptMap.group.unmapped` as the importer stores it.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Unmapped {
    pub mode: String,
    pub code: Option<String>,
    pub display: Option<String>,
    pub relationship: Option<String>,
    pub value_set: Option<String>,
    pub other_map: Option<String>,
}

/// The `extra` column of a `concept_map_elements` row.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct ElementExtra {
    pub no_map: bool,
    pub source_comment: Option<String>,
    pub target_comment: Option<String>,
    pub source_value_set: Option<String>,
    pub target_value_set: Option<String>,
    pub source_version: Option<String>,
    pub target_version: Option<String>,
    pub depends_on: Vec<serde_json::Value>,
    pub product: Vec<serde_json::Value>,
}

impl ElementExtra {
    fn of(row: &StoredMapElement) -> Self {
        row.extra
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_default()
    }
}

/// The relationship of a mapping in the R5 vocabulary
/// (`ConceptMap.group.element.target.relationship`), whichever vocabulary
/// the map was written in. `None` for R4's `unmatched`, which R5 states as
/// `noMap`, and for a code of neither vocabulary.
pub fn relationship_r5(stored: &str) -> Option<&'static str> {
    Some(match stored {
        "related-to" | "relatedto" | "inexact" => "related-to",
        "equivalent" | "equal" => "equivalent",
        "source-is-narrower-than-target" | "wider" | "subsumes" => "source-is-narrower-than-target",
        "source-is-broader-than-target" | "narrower" | "specializes" => {
            "source-is-broader-than-target"
        }
        "not-related-to" | "disjoint" => "not-related-to",
        _ => return None,
    })
}

/// The relationship of a mapping in the R4 vocabulary
/// (`ConceptMap.group.element.target.equivalence`). A map written in R4
/// keeps its own code (`equal`, `subsumes`, `inexact` … have no R5
/// counterpart to come back from); an R5 relationship becomes the R4 code
/// that says the same.
pub fn equivalence_r4(stored: &str) -> Option<&'static str> {
    Some(match stored {
        "relatedto" | "related-to" => "relatedto",
        "equivalent" => "equivalent",
        "equal" => "equal",
        "wider" | "source-is-narrower-than-target" => "wider",
        "subsumes" => "subsumes",
        "narrower" | "source-is-broader-than-target" => "narrower",
        "specializes" => "specializes",
        "inexact" => "inexact",
        "unmatched" => "unmatched",
        "disjoint" | "not-related-to" => "disjoint",
        _ => return None,
    })
}

/// `url|version`, or the URL alone when there is no version.
pub fn versioned(url: &str, version: Option<&str>) -> String {
    match version {
        Some(version) if !version.is_empty() => format!("{url}|{version}"),
        _ => url.to_owned(),
    }
}

fn split_canonical(canonical: &str) -> (&str, Option<&str>) {
    match canonical.split_once('|') {
        Some((url, version)) if !version.is_empty() => (url, Some(version)),
        Some((url, _)) => (url, None),
        None => (canonical, None),
    }
}

/// The concept a translation is asked for, and the direction.
#[derive(Debug, Clone)]
struct Ask {
    /// The concept named is on the target side of the maps.
    reverse: bool,
    system: String,
    code: String,
    version: Option<String>,
    /// The code system on the other side, when the request names one.
    other_system: Option<String>,
    /// The value set the request says the named concept is in.
    concept_scope: Option<String>,
    /// The value set the targets have to be in (forward only).
    target_scope: Option<String>,
}

impl Ask {
    fn from(req: &TranslateRequest) -> Result<Self, HtsError> {
        let clean = |value: &Option<String>| value.clone().filter(|text| !text.is_empty());
        let (reverse, system, code, other_system, concept_scope, target_scope) =
            match clean(&req.target_code) {
                // R5: the target concept is named; `system` says where the
                // answers come from.
                Some(code) => (
                    true,
                    clean(&req.target_system),
                    code,
                    clean(&req.system),
                    clean(&req.target),
                    None,
                ),
                // R4: `reverse` reverses the meaning of the source and target
                // parameters, so the concept named is a target concept.
                None if req.reverse => (
                    true,
                    clean(&req.system),
                    req.code.clone(),
                    clean(&req.target_system),
                    clean(&req.target),
                    None,
                ),
                None => (
                    false,
                    clean(&req.system),
                    req.code.clone(),
                    clean(&req.target_system),
                    clean(&req.source),
                    clean(&req.target),
                ),
            };
        if code.is_empty() {
            return Err(HtsError::InvalidRequest(
                "No concept to translate: the code is empty".into(),
            ));
        }
        // Without a code system the code names no concept. Only a request
        // that names its map can go on: the map's groups then say which code
        // system the code is taken to be in (see `infer_system`).
        let named = req.url.as_deref().is_some_and(|url| !url.is_empty());
        let system = match system {
            Some(system) => system,
            None if named => String::new(),
            None => {
                return Err(HtsError::InvalidRequest(format!(
                    "The code system of the code '{code}' is required: send system with code \
                     (R5 sourceSystem with sourceCode, targetSystem with targetCode), or a \
                     Coding. Only a request that names its ConceptMap (url) may leave it out"
                )));
            }
        };
        Ok(Self {
            reverse,
            system,
            code,
            version: clean(&req.version),
            other_system,
            concept_scope,
            target_scope,
        })
    }

    fn concept(&self) -> String {
        if self.system.is_empty() {
            self.code.clone()
        } else {
            format!("{}#{}", self.system, self.code)
        }
    }
}

/// A group applies to a concept of `version` unless it names another one.
fn version_fits(group_version: Option<&str>, asked: Option<&str>) -> bool {
    match (group_version, asked) {
        (Some(group), Some(asked)) => group == asked,
        _ => true,
    }
}

/// What is gathered while the maps are consulted.
#[derive(Default)]
struct Answer {
    matches: Vec<TranslationMatch>,
    used_concept_maps: Vec<String>,
    messages: Vec<String>,
    /// [`content_bytes`] of `matches`.
    content_bytes: usize,
    /// Those of the request's earlier codings, when every match added here is
    /// also returned: the request can then be refused at the first match too
    /// many. Zero when a target scope may still drop some of them.
    earlier_bytes: usize,
}

/// The bytes of a match that depend on what the map holds: its texts and its
/// `dependsOn` / `product` as JSON, which is counted and not built.
fn content_bytes(found: &TranslationMatch) -> usize {
    let optional = [
        &found.concept_display,
        &found.concept_version,
        &found.source,
        &found.map_version,
        &found.source_system,
        &found.source_code,
        &found.source_version,
        &found.source_comment,
        &found.target_comment,
    ];
    let mut bytes = found.equivalence.len()
        + found.concept_system.len()
        + found.concept_code.len()
        + optional
            .into_iter()
            .flatten()
            .chain(&found.via)
            .map(String::len)
            .sum::<usize>();
    for attributes in [&found.depends_on, &found.product] {
        if !attributes.is_empty() {
            bytes = bytes.saturating_add(json_bytes(attributes));
        }
    }
    bytes
}

fn ensure_content_within(bytes: usize) -> Result<(), HtsError> {
    ensure_translate_within(bytes, MAX_TRANSLATE_CONTENT_BYTES, "bytes of match content")
}

impl Answer {
    /// An empty answer to `ask`, one of the codings of the request.
    fn of_request<B: TranslateStore>(reader: &Reader<'_, B>, ask: &Ask) -> Self {
        Self {
            earlier_bytes: match ask.target_scope {
                Some(_) => 0,
                None => reader.content_bytes,
            },
            ..Default::default()
        }
    }

    /// Adds a match, refusing the request past [`MAX_TRANSLATE_MATCHES`]
    /// matches or [`MAX_TRANSLATE_CONTENT_BYTES`] of content: a map that
    /// names a value set in place of a code stands for up to
    /// [`MAX_VALUE_SET_CODES`] targets per element, each with a copy of the
    /// element's comments, `dependsOn` and `product`.
    fn push(&mut self, found: TranslationMatch) -> Result<(), HtsError> {
        ensure_translate_within(self.matches.len() + 1, MAX_TRANSLATE_MATCHES, "matches")?;
        let bytes = self.content_bytes.saturating_add(content_bytes(&found));
        ensure_content_within(self.earlier_bytes.saturating_add(bytes))?;
        self.content_bytes = bytes;
        self.matches.push(found);
        Ok(())
    }

    fn note(&mut self, message: String) {
        if !self.messages.contains(&message) {
            self.messages.push(message);
        }
    }
}

/// A code of an expanded value set: system, code, display.
type ExpandedCode = (String, String, Option<String>);

/// A code system and the version of it a target is in.
type SystemAndVersion = (String, Option<String>);

/// The reads one request makes, each answer kept for the rest of it, and
/// what the request has spent of its budgets.
///
/// One request translates one concept, or every coding of a
/// CodeableConcept: all of them share one `Reader`, so the limits in this
/// module hold for the request and a second coding does not pay again for
/// what the first one found out.
pub struct Reader<'a, B: TranslateStore> {
    backend: &'a B,
    ctx: &'a TenantContext,
    /// `(value set, system, version, code)` → member or not; `None` when the
    /// value set could not be evaluated.
    membership: HashMap<(String, String, String, String), Option<bool>>,
    /// The value sets this server cannot evaluate (not stored, not
    /// supported, too costly): no code is looked up in one of them again.
    unevaluable: HashSet<String>,
    /// Failed lookups per value set that did not settle the above.
    failures: HashMap<String, usize>,
    /// Value set → its codes, `None` when it could not be expanded.
    expansions: HashMap<String, Option<Arc<Vec<ExpandedCode>>>>,
    /// The map scopes concepts were checked against.
    scopes_checked: HashSet<String>,
    /// Map scope (without version) → whether it resolves to a value set
    /// from what is stored (`value_sets_resolvable`).
    scopes_resolvable: HashMap<String, bool>,
    /// Map scopes that turned out not to be evaluable.
    failed_scope_lookups: usize,
    /// Targets looked up in a requested target scope.
    target_scope_checks: usize,
    /// The target code systems whose codes were checked.
    target_systems: HashSet<SystemAndVersion>,
    /// Targets validated one by one.
    confirmations: usize,
    /// `other-map` references followed.
    delegations: usize,
    /// Calls of `ValueSet/$validate-code` made.
    value_set_lookups: usize,
    /// Bytes of match content in the answers given so far (see
    /// [`Reader::add_content`]).
    content_bytes: usize,
}

impl<'a, B: TranslateStore> Reader<'a, B> {
    pub fn new(backend: &'a B, ctx: &'a TenantContext) -> Self {
        Self {
            backend,
            ctx,
            membership: HashMap::new(),
            unevaluable: HashSet::new(),
            failures: HashMap::new(),
            expansions: HashMap::new(),
            scopes_checked: HashSet::new(),
            scopes_resolvable: HashMap::new(),
            failed_scope_lookups: 0,
            target_scope_checks: 0,
            target_systems: HashSet::new(),
            confirmations: 0,
            delegations: 0,
            value_set_lookups: 0,
            content_bytes: 0,
        }
    }

    /// Counts the `bytes` of match content one coding is answered with,
    /// refusing the request when its codings together have more than
    /// [`MAX_TRANSLATE_CONTENT_BYTES`]. Only what is returned counts, so an
    /// answer from a cache counts the same as one worked out now.
    fn add_content(&mut self, bytes: usize) -> Result<(), HtsError> {
        self.content_bytes = self.content_bytes.saturating_add(bytes);
        ensure_content_within(self.content_bytes)
    }

    /// How often the request asked `ValueSet/$validate-code` whether a code
    /// is in a value set: the costly read of a translation.
    pub fn value_set_lookups(&self) -> usize {
        self.value_set_lookups
    }

    /// Whether `system#code` is in the value set `canonical`. `None` when
    /// this server cannot tell (the value set is not stored, or cannot be
    /// evaluated): a server fault is still an error, and so is a server too
    /// busy to evaluate it now, which says nothing about the value set.
    ///
    /// That a value set cannot be evaluated is remembered for the request,
    /// so it is found out once and not once per code. "This code is not in
    /// it" is an answer about the code and is kept per code only.
    async fn in_value_set(
        &mut self,
        canonical: &str,
        system: &str,
        version: Option<&str>,
        code: &str,
    ) -> Result<Option<bool>, HtsError> {
        if self.unevaluable.contains(canonical) {
            return Ok(None);
        }
        let key = (
            canonical.to_owned(),
            system.to_owned(),
            version.unwrap_or_default().to_owned(),
            code.to_owned(),
        );
        if let Some(known) = self.membership.get(&key) {
            return Ok(*known);
        }
        let (url, value_set_version) = split_canonical(canonical);
        let request = ValidateCodeRequest {
            url: Some(url.to_owned()),
            value_set_version: value_set_version.map(str::to_owned),
            system: Some(system.to_owned()),
            code: code.to_owned(),
            version: version.map(str::to_owned),
            ..Default::default()
        };
        self.value_set_lookups += 1;
        let member = match ValueSetOperations::validate_code(self.backend, self.ctx, request).await
        {
            Ok(response) => Some(response.result),
            Err(error) if is_not_an_answer(&error) => return Err(error),
            Err(error) => {
                // These say the value set is the reason, whatever the code.
                // Any other refusal could be about this code: it is taken
                // for the value set's after a few codes met it.
                let about_the_value_set = matches!(
                    error,
                    HtsError::NotFound(_)
                        | HtsError::Gone(_)
                        | HtsError::NotSupported(_)
                        | HtsError::VsInvalid(_)
                        | HtsError::CyclicValueSet(_)
                        | HtsError::ExpansionTooCostly(_)
                        | HtsError::TooCostly(_)
                        | HtsError::UnknownModifier(..)
                        | HtsError::StoredExpansionRefused { .. }
                );
                let failures = self.failures.entry(canonical.to_owned()).or_default();
                *failures += 1;
                if about_the_value_set || *failures >= MAX_FAILURES_PER_VALUE_SET {
                    self.unevaluable.insert(canonical.to_owned());
                    return Ok(None);
                }
                None
            }
        };
        self.membership.insert(key, member);
        Ok(member)
    }

    /// Finds out in one statement which of `scopes` can be resolved to a
    /// value set at all, when there are more of them than this request may
    /// still look up in vain. With fewer, each is simply looked up.
    async fn learn_scopes(&mut self, scopes: &[&str]) -> Result<(), HtsError> {
        let mut unknown: Vec<String> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        for scope in scopes {
            let url = split_canonical(scope).0;
            if !self.scopes_checked.contains(*scope)
                && !self.unevaluable.contains(*scope)
                && !self.scopes_resolvable.contains_key(url)
                && !needs_no_stored_row(url)
                && seen.insert(url)
            {
                unknown.push(url.to_owned());
            }
        }
        if self.failed_scope_lookups + unknown.len() <= MAX_FAILED_SCOPE_LOOKUPS {
            return Ok(());
        }
        let resolvable: HashSet<String> = self
            .backend
            .value_sets_resolvable(self.ctx, &unknown)
            .await?
            .into_iter()
            .collect();
        for url in unknown {
            let is_resolvable = resolvable.contains(&url);
            self.scopes_resolvable.insert(url, is_resolvable);
        }
        Ok(())
    }

    /// Whether a map with the scope `scope` applies to the concept asked
    /// for: [`Self::in_value_set`], within [`MAX_SCOPE_CHECKS`] value sets
    /// evaluated. `Err(())` when the budget is used up.
    ///
    /// A scope that [`Self::learn_scopes`] found not to resolve to a value
    /// set is not looked up: the lookup could only fail, so the answer is
    /// the one it would have given, whatever was looked up before.
    async fn in_scope(
        &mut self,
        scope: &str,
        ask: &Ask,
    ) -> Result<Result<Option<bool>, ()>, HtsError> {
        if self.unevaluable.contains(scope) {
            return Ok(Ok(None));
        }
        let url = split_canonical(scope).0;
        let resolvable = self.scopes_resolvable.get(url).copied();
        if !self.scopes_checked.contains(scope) {
            if resolvable == Some(false) && !needs_no_stored_row(url) {
                self.unevaluable.insert(scope.to_owned());
                return Ok(Ok(None));
            }
            if self.scopes_checked.len() >= MAX_SCOPE_CHECKS {
                return Ok(Err(()));
            }
            self.scopes_checked.insert(scope.to_owned());
        }
        let member = self
            .in_value_set(scope, &ask.system, ask.version.as_deref(), &ask.code)
            .await?;
        if member.is_none() && self.unevaluable.contains(scope) && resolvable != Some(true) {
            // A scope that limits nothing does not use up the budget of the
            // scopes that do, as long as finding that out is within its own.
            if self.failed_scope_lookups < MAX_FAILED_SCOPE_LOOKUPS {
                self.scopes_checked.remove(scope);
            }
            self.failed_scope_lookups += 1;
        }
        Ok(Ok(member))
    }

    /// Whether a target is in the target scope the request names, within
    /// [`MAX_TARGET_SCOPE_CHECKS`] lookups a request. `None` when it was not
    /// or could not be checked.
    async fn in_target_scope(
        &mut self,
        scope: &str,
        system: &str,
        version: Option<&str>,
        code: &str,
    ) -> Result<Option<bool>, HtsError> {
        if self.unevaluable.contains(scope) {
            return Ok(None);
        }
        let key = (
            scope.to_owned(),
            system.to_owned(),
            version.unwrap_or_default().to_owned(),
            code.to_owned(),
        );
        if let Some(known) = self.membership.get(&key) {
            return Ok(*known);
        }
        if self.target_scope_checks >= MAX_TARGET_SCOPE_CHECKS {
            return Ok(None);
        }
        self.target_scope_checks += 1;
        self.in_value_set(scope, system, version, code).await
    }

    /// The codes of the value set `canonical`, as `(system, code, display)`;
    /// `None` when it cannot be expanded or has more than
    /// [`MAX_VALUE_SET_CODES`] codes.
    async fn codes_of(
        &mut self,
        canonical: &str,
    ) -> Result<Option<Arc<Vec<ExpandedCode>>>, HtsError> {
        if let Some(known) = self.expansions.get(canonical) {
            return Ok(known.clone());
        }
        if self.expansions.len() >= MAX_EXPANSIONS {
            return Ok(None);
        }
        let (url, value_set_version) = split_canonical(canonical);
        let request = ExpandRequest {
            url: Some(url.to_owned()),
            value_set_version: value_set_version.map(str::to_owned),
            count: Some(MAX_VALUE_SET_CODES + 1),
            max_expansion_size: Some(MAX_VALUE_SET_CODES),
            ..Default::default()
        };
        let codes = match ValueSetOperations::expand(self.backend, self.ctx, request).await {
            Ok(expansion)
                if expansion.contains.len() <= MAX_VALUE_SET_CODES as usize
                    && expansion
                        .total
                        .is_none_or(|total| total <= MAX_VALUE_SET_CODES) =>
            {
                Some(Arc::new(
                    expansion
                        .contains
                        .into_iter()
                        .map(|entry| (entry.system, entry.code, entry.display))
                        .collect(),
                ))
            }
            Ok(_) => None,
            Err(error) if is_not_an_answer(&error) => return Err(error),
            Err(_) => None,
        };
        self.expansions.insert(canonical.to_owned(), codes.clone());
        Ok(codes)
    }
}

/// Whether a failed read says nothing about what was read: a server fault, a
/// server too busy to do it now, or the request's total of rows spent (see
/// [`request_rows::with_total`]). It ends the request, where any other failure
/// is taken as "cannot be evaluated" and kept. Ignoring a spent total would
/// answer with maps whose scope was never checked.
fn is_not_an_answer(error: &HtsError) -> bool {
    error.is_server_fault()
        || matches!(error, HtsError::Busy(_))
        || (matches!(error, HtsError::ExpansionTooCostly(_)) && request_rows::spent())
}

/// A map that applies, with its groups that concern the concept asked for
/// and the element rows of each, in the order the map lists them.
struct Candidate<'m> {
    map: &'m StoredMap,
    groups: Vec<(&'m StoredMapGroup, &'m [&'m StoredMapElement])>,
}

impl<'m> Candidate<'m> {
    fn new(map: &'m StoredMap, groups: Vec<&'m StoredMapGroup>, rows: &'m RowsByGroup<'m>) -> Self {
        Self {
            map,
            groups: groups
                .into_iter()
                .map(|group| (group, rows.of(map, group)))
                .collect(),
        }
    }

    fn has_elements(&self) -> bool {
        self.groups.iter().any(|(_, rows)| !rows.is_empty())
    }

    fn has_unmapped(&self) -> bool {
        self.groups
            .iter()
            .any(|(group, _)| group.unmapped.is_some())
    }

    fn canonical(&self) -> String {
        versioned(&self.map.url, self.map.version.as_deref())
    }
}

/// The groups of `map` that go from (in reverse: to) the concept's system,
/// and to (from) the other system when the request names one.
fn groups_for<'m>(map: &'m StoredMap, ask: &Ask) -> Vec<&'m StoredMapGroup> {
    map.groups
        .iter()
        .filter(|group| {
            let (near, near_version, far) = if ask.reverse {
                (
                    &group.target_system,
                    group.target_version.as_deref(),
                    &group.source_system,
                )
            } else {
                (
                    &group.source_system,
                    group.source_version.as_deref(),
                    &group.target_system,
                )
            };
            *near == ask.system
                && version_fits(near_version, ask.version.as_deref())
                && ask.other_system.as_ref().is_none_or(|other| far == other)
        })
        .collect()
}

/// The versions an element row repeats of its group: the part of
/// [`ElementExtra`] that says which group the row is of. The rest of the
/// JSON is skipped over and not built, so the rows of maps that turn out not
/// to apply cost no memory.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct RowVersions {
    source_version: Option<String>,
    target_version: Option<String>,
}

/// What tells a group apart: its map, its systems and their versions.
#[derive(PartialEq, Eq, Hash)]
struct GroupKey<'k> {
    map_id: &'k str,
    source_system: &'k str,
    target_system: &'k str,
    source_version: Option<Cow<'k, str>>,
    target_version: Option<Cow<'k, str>>,
}

/// Element rows by the group they are of: the same systems, in the same
/// versions. One map may hold a group per version of a code system, and each
/// has its own elements and `unmapped`.
///
/// Built in one pass over the rows, so what a request costs grows with the
/// rows plus the groups and not with their product.
struct RowsByGroup<'m>(HashMap<GroupKey<'m>, Vec<&'m StoredMapElement>>);

impl<'m> RowsByGroup<'m> {
    fn new(rows: &'m [StoredMapElement]) -> Self {
        let mut by_group: HashMap<GroupKey<'m>, Vec<&'m StoredMapElement>> = HashMap::new();
        for row in rows {
            let versions: RowVersions = row
                .extra
                .as_deref()
                .and_then(|text| serde_json::from_str(text).ok())
                .unwrap_or_default();
            by_group
                .entry(GroupKey {
                    map_id: &row.map_id,
                    source_system: &row.source_system,
                    target_system: &row.target_system,
                    source_version: versions.source_version.map(Cow::Owned),
                    target_version: versions.target_version.map(Cow::Owned),
                })
                .or_default()
                .push(row);
        }
        Self(by_group)
    }

    /// The rows of the group `group` of `map`.
    fn of<'s>(
        &'s self,
        map: &'s StoredMap,
        group: &'s StoredMapGroup,
    ) -> &'s [&'m StoredMapElement] {
        self.0
            .get(&GroupKey {
                map_id: &map.id,
                source_system: &group.source_system,
                target_system: &group.target_system,
                source_version: group.source_version.as_deref().map(Cow::Borrowed),
                target_version: group.target_version.as_deref().map(Cow::Borrowed),
            })
            .map_or(&[], Vec::as_slice)
    }
}

/// Translate one concept. See the module documentation.
pub async fn translate<B: TranslateStore>(
    backend: &B,
    ctx: &TenantContext,
    req: &TranslateRequest,
) -> Result<TranslateResponse, HtsError> {
    translate_with(&mut Reader::new(backend, ctx), req).await
}

/// Translate the concepts of one request (the codings of a
/// CodeableConcept), one answer each, in order. They share one [`Reader`]:
/// its caches, and the budgets of this module, which are the request's.
pub async fn translate_all<B: TranslateStore>(
    backend: &B,
    ctx: &TenantContext,
    requests: &[TranslateRequest],
) -> Result<Vec<TranslateResponse>, HtsError> {
    translate_all_cached(backend, ctx, requests, |_| None).await
}

/// [`translate_all`], taking the answer of a concept from `cached` when it
/// has one. Such an answer counts towards the limit on match content as if it
/// had been worked out here.
pub(crate) async fn translate_all_cached<B: TranslateStore>(
    backend: &B,
    ctx: &TenantContext,
    requests: &[TranslateRequest],
    cached: impl Fn(&TranslateRequest) -> Option<Arc<TranslateResponse>>,
) -> Result<Vec<TranslateResponse>, HtsError> {
    let mut reader = Reader::new(backend, ctx);
    let mut answers = Vec::with_capacity(requests.len());
    for request in requests {
        answers.push(match cached(request) {
            Some(answer) => {
                reader.add_content(answer.matches.iter().map(content_bytes).sum())?;
                (*answer).clone()
            }
            None => translate_with(&mut reader, request).await?,
        });
    }
    Ok(answers)
}

/// Translate one concept of a request with the request's `reader`.
pub async fn translate_with<B: TranslateStore>(
    reader: &mut Reader<'_, B>,
    req: &TranslateRequest,
) -> Result<TranslateResponse, HtsError> {
    let (backend, ctx) = (reader.backend, reader.ctx);
    let mut ask = Ask::from(req)?;

    let named = req.url.as_deref().filter(|url| !url.is_empty());
    let maps = backend
        .translate_maps(
            ctx,
            match named {
                Some(url) => MapGroupQuery {
                    url: Some(split_canonical(url).0.to_owned()),
                    date: req.date.clone(),
                    ..Default::default()
                },
                None => MapGroupQuery {
                    url: None,
                    system: Some(ask.system.clone()),
                    other_system: ask.other_system.clone(),
                    reverse: ask.reverse,
                    date: req.date.clone(),
                },
            },
        )
        .await?;

    if let Some(url) = named {
        // `url` may carry the version (`url|version`); `conceptMapVersion`
        // names it otherwise.
        let (bare, in_url) = split_canonical(url);
        let wanted = req.concept_map_version.as_deref().or(in_url);
        let known = maps.iter().any(|map| {
            map.url == bare && wanted.is_none_or(|version| map.version.as_deref() == Some(version))
        });
        if !known {
            let text = format!(
                "The ConceptMap {} is not known, so it can't translate {}",
                versioned(bare, wanted),
                ask.concept()
            );
            return Ok(TranslateResponse {
                message: Some(text.clone()),
                issues: vec![TranslateIssue {
                    message_id: "TRANSLATE_CONCEPTMAP_UNKNOWN".into(),
                    code: "not-found".into(),
                    tx_issue_type: "not-found".into(),
                    text,
                }],
                ..Default::default()
            });
        }
    }
    if maps.is_empty() {
        return no_maps(backend, ctx, &ask, false, Vec::new()).await;
    }

    let only_map = named.map(|_| maps[0].id.as_str());
    if ask.system.is_empty() {
        match infer_system(backend, ctx, &ask, &maps[0]).await? {
            Some(system) => ask.system = system,
            None => {
                return Ok(TranslateResponse {
                    message: Some(format!(
                        "The code system of the code '{}' was not given, and the ConceptMap {} \
                         does not settle it: none of its groups has a mapping for the code",
                        ask.code,
                        versioned(&maps[0].url, maps[0].version.as_deref())
                    )),
                    ..Default::default()
                });
            }
        }
    }

    // The scope the request puts on the concept it names is a precondition
    // of the whole operation, whatever map is used.
    if let Some(scope) = ask.concept_scope.clone()
        && reader
            .in_value_set(&scope, &ask.system, ask.version.as_deref(), &ask.code)
            .await?
            == Some(false)
    {
        return Ok(TranslateResponse {
            message: Some(format!(
                "'{}' is not in the value set '{scope}', so no ConceptMap can translate it",
                ask.concept()
            )),
            ..Default::default()
        });
    }

    let mut rows = backend
        .translate_elements(ctx, &ask.system, &ask.code, ask.reverse, only_map)
        .await?;
    // Some terminology packages write several source codes in one element as
    // a comma separated string ("unconfirmed, provisional"). The importer
    // stores one row per code, but a client may still send the string as it
    // found it: when nothing is stored for it, the first of its codes that
    // has a row is translated.
    if rows.is_empty() && ask.code.contains(',') {
        let tokens: Vec<String> = ask
            .code
            .split(',')
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
            .take(MAX_OTHER_MAP_DEPTH)
            .collect();
        for token in tokens {
            let found = backend
                .translate_elements(ctx, &ask.system, &token, ask.reverse, only_map)
                .await?;
            if !found.is_empty() {
                rows = found;
                ask.code = token;
                break;
            }
        }
    }

    if ask.reverse {
        reverse(reader, &ask, named.is_some(), &maps, &rows).await
    } else {
        forward(reader, &ask, named.is_some(), &maps, &rows).await
    }
}

/// The code system a code is taken to be in when the request names a map
/// and no code system: the one the map's groups go from (in reverse: to),
/// or when they go from several, the first of up to
/// [`MAX_OTHER_MAP_DEPTH`] that has a mapping for the code.
async fn infer_system<B: TranslateStore>(
    backend: &B,
    ctx: &TenantContext,
    ask: &Ask,
    map: &StoredMap,
) -> Result<Option<String>, HtsError> {
    let mut systems: Vec<&str> = Vec::new();
    for group in &map.groups {
        let system = if ask.reverse {
            group.target_system.as_str()
        } else {
            group.source_system.as_str()
        };
        if !systems.contains(&system) {
            systems.push(system);
            // No more than these are looked at, however many groups there are.
            if systems.len() == MAX_OTHER_MAP_DEPTH {
                break;
            }
        }
    }
    if systems.len() <= 1 {
        return Ok(systems.first().map(|system| (*system).to_owned()));
    }
    for system in systems {
        let rows = backend
            .translate_elements(ctx, system, &ask.code, ask.reverse, Some(&map.id))
            .await?;
        if !rows.is_empty() {
            return Ok(Some(system.to_owned()));
        }
    }
    Ok(None)
}

/// The answer when no map can translate the concept: a successful operation
/// with a negative result. Where a candidate map declared a scope the
/// message names the concept, because the concept is then the reason.
async fn no_maps<B: TranslateStore>(
    backend: &B,
    ctx: &TenantContext,
    ask: &Ask,
    any_scoped: bool,
    issues: Vec<TranslateIssue>,
) -> Result<TranslateResponse, HtsError> {
    let (from, to) = if ask.reverse {
        (
            format!(
                "'{}'",
                ask.other_system.as_deref().unwrap_or("(unspecified)")
            ),
            ask.system.clone(),
        )
    } else {
        // Which version of the source it is decides which maps apply, so the
        // message says which one the server took it to be.
        let from = match ask.version.as_deref() {
            Some(version) => format!("'{}|{version}'", ask.system),
            None => match backend
                .code_system_version_for_url(ctx, &ask.system)
                .await?
            {
                Some(version) => format!(
                    "'{system}' (no version given, so '{system}|{version}')",
                    system = ask.system
                ),
                None => format!("'{}' (no version given)", ask.system),
            },
        };
        let to = ask
            .other_system
            .clone()
            .or_else(|| ask.target_scope.clone())
            .unwrap_or_else(|| "(unspecified)".into());
        (from, to)
    };
    let message = if any_scoped {
        format!(
            "No ConceptMap that translates from {from} to '{to}' has '{}' in scope",
            ask.concept()
        )
    } else {
        format!("No ConceptMap is available to translate from {from} to '{to}'")
    };
    Ok(TranslateResponse {
        message: Some(message),
        issues,
        ..Default::default()
    })
}

fn issue(message_id: &str, tx_issue_type: &str, text: String) -> TranslateIssue {
    TranslateIssue {
        message_id: message_id.into(),
        code: "business-rule".into(),
        tx_issue_type: tx_issue_type.into(),
        text,
    }
}

async fn forward<B: TranslateStore>(
    reader: &mut Reader<'_, B>,
    ask: &Ask,
    named: bool,
    maps: &[StoredMap],
    rows: &[StoredMapElement],
) -> Result<TranslateResponse, HtsError> {
    // Why the named map gives no translation. Only a named map is explained:
    // which maps the server considers when it chooses is its own business.
    let mut issues: Vec<TranslateIssue> = Vec::new();
    let mut any_scoped_out = false;
    let mut unchecked = 0usize;
    let mut candidates: Vec<Candidate<'_>> = Vec::new();

    let scopes: Vec<&str> = maps
        .iter()
        .filter_map(|map| map.source_scope.as_deref())
        .collect();
    reader.learn_scopes(&scopes).await?;
    let rows = RowsByGroup::new(rows);
    for map in maps {
        let groups = groups_for(map, ask);
        let name = versioned(&map.url, map.version.as_deref());
        if groups.is_empty() {
            if named {
                issues.push(issue(
                    "TRANSLATE_CONCEPTMAP_NO_GROUP",
                    "code-rule",
                    format!(
                        "The ConceptMap {name} has no group that maps from {} to {}",
                        ask.system,
                        ask.other_system
                            .as_deref()
                            .or(ask.target_scope.as_deref())
                            .unwrap_or("(any)")
                    ),
                ));
            }
            continue;
        }
        let candidate = Candidate::new(map, groups, &rows);
        // A map with nothing to say about the code is not asked whether the
        // code is in its scope, unless it is the one the request names.
        if !named && !candidate.has_elements() && !candidate.has_unmapped() {
            continue;
        }
        let in_scope = match map.source_scope.as_deref() {
            Some(scope) => reader.in_scope(scope, ask).await?,
            None => Ok(None),
        };
        let Ok(in_scope) = in_scope else {
            unchecked += 1;
            continue;
        };
        if let (Some(scope), Some(false)) = (map.source_scope.as_deref(), in_scope) {
            any_scoped_out = true;
            if named {
                issues.push(issue(
                    "TRANSLATE_CONCEPTMAP_SOURCE_SCOPE",
                    "not-in-vs",
                    format!(
                        "The ConceptMap {name} doesn't apply: {} is not in its source scope {scope}",
                        ask.concept()
                    ),
                ));
            }
            continue;
        }
        candidates.push(candidate);
    }

    if !named {
        // `unmapped` says what a map does with a code it has no element for.
        // When the server chooses the maps, a map that has an element for the
        // code answers before any map that only has a fallback.
        if candidates.iter().any(Candidate::has_elements) {
            candidates.retain(Candidate::has_elements);
        }
        crate::backends::retain_strongest_rank(&mut candidates, |candidate| {
            candidate.map.authority_rank
        });
        // A map that defers to another (`other-map`) is consulted before the
        // map it defers to, which then has nothing to add.
        let deferred_to: HashSet<String> = candidates
            .iter()
            .flat_map(|candidate| candidate.groups.iter())
            .filter_map(|(group, _)| unmapped_of(group))
            .filter_map(|unmapped| unmapped.other_map)
            .map(|reference| split_canonical(&reference).0.to_owned())
            .collect();
        candidates.sort_by_key(|candidate| deferred_to.contains(&candidate.map.url));
    }

    if candidates.is_empty() && any_scoped_out {
        // The concept is outside the scope of every map that could have
        // translated it.
        return no_maps(reader.backend, reader.ctx, ask, true, issues).await;
    }

    let mut answer = Answer::of_request(reader, ask);
    if unchecked > 0 {
        answer.note(too_many_scopes(unchecked));
    }
    for candidate in &candidates {
        let canonical = candidate.canonical();
        if !named && answer.used_concept_maps.contains(&canonical) {
            continue;
        }
        let mut chain = vec![canonical.clone()];
        consult(reader, ask, candidate, &mut chain, &mut answer).await?;
    }

    // The maps that gave a translation before the target scope is applied.
    let translated_by: HashSet<String> = answer
        .matches
        .iter()
        .filter(|found| found.is_translation())
        .map(origin_of)
        .collect();
    let dropped = match ask.target_scope.as_deref() {
        Some(scope) => hold_to_target_scope(reader, scope, &mut answer).await?,
        None => Vec::new(),
    };
    reader.add_content(answer.content_bytes)?;
    let errors = check_targets(reader, &mut answer.matches).await?;

    let result = answer.matches.iter().any(TranslationMatch::is_translation);
    if !result && let Some(scope) = ask.target_scope.as_deref() {
        // What the target scope kept out is the reason there is no
        // translation. With a translation it is no more than the scope doing
        // what the client asked for.
        let mut concepts: Vec<&str> = Vec::new();
        for (_, concept) in &dropped {
            if !concepts.contains(&concept.as_str()) {
                concepts.push(concept);
            }
        }
        if !concepts.is_empty() {
            answer.note(format!(
                "{} left out because {} not in the target scope '{scope}': {}",
                if concepts.len() == 1 {
                    "A translation was".to_owned()
                } else {
                    format!("{} translations were", concepts.len())
                },
                if concepts.len() == 1 {
                    "it is"
                } else {
                    "they are"
                },
                concepts.join(", ")
            ));
        }
    }
    if named && !result {
        for candidate in &candidates {
            let name = candidate.canonical();
            if translated_by.contains(&name) {
                let left: Vec<&str> = dropped
                    .iter()
                    .filter(|(map, _)| *map == name)
                    .map(|(_, concept)| concept.as_str())
                    .collect();
                issues.push(issue(
                    "TRANSLATE_CONCEPTMAP_TARGET_SCOPE",
                    "not-in-vs",
                    format!(
                        "The ConceptMap {name} maps {} to {}, which is not in the target scope {}",
                        ask.concept(),
                        left.join(", "),
                        ask.target_scope.as_deref().unwrap_or_default()
                    ),
                ));
            } else {
                issues.push(issue(
                    "TRANSLATE_CONCEPTMAP_NO_MAPPING",
                    "code-rule",
                    format!("The ConceptMap {name} has no mapping for {}", ask.concept()),
                ));
            }
        }
    }
    if answer.matches.is_empty() && answer.messages.is_empty() {
        answer
            .messages
            .push(format!("No translation found for '{}'", ask.concept()));
    }

    // The maps a delegation went through, for the matches that are returned.
    let mut used_concept_maps: Vec<String> = Vec::new();
    for map in answer.matches.iter().flat_map(|found| found.via.iter()) {
        if !used_concept_maps.contains(map) {
            used_concept_maps.push(map.clone());
        }
    }
    Ok(TranslateResponse {
        result,
        message: (!answer.messages.is_empty()).then(|| answer.messages.join("; ")),
        matches: answer.matches,
        issues: if result { Vec::new() } else { issues },
        errors,
        used_concept_maps,
    })
}

fn too_many_scopes(unchecked: usize) -> String {
    format!(
        "{unchecked} ConceptMap(s) were left out: more than {MAX_SCOPE_CHECKS} maps with a scope \
         of their own could apply. Name the map (url) or the target system to narrow the request"
    )
}

/// Whether `$validate-code` evaluates the value set `url` without a stored
/// row to resolve it from: the implicit value sets of a code system
/// (`<system>?fhir_vs…`) and the mimetypes value set.
fn needs_no_stored_row(url: &str) -> bool {
    url.contains("?fhir_vs") || crate::bcp13::is_mimetypes_valueset_url(url)
}

fn origin_of(found: &TranslationMatch) -> String {
    versioned(
        found.source.as_deref().unwrap_or_default(),
        found.map_version.as_deref(),
    )
}

fn unmapped_of(group: &StoredMapGroup) -> Option<Unmapped> {
    serde_json::from_str::<Unmapped>(group.unmapped.as_deref()?)
        .ok()
        .filter(|unmapped| !unmapped.mode.is_empty())
}

type Consulted<'f> = Pin<Box<dyn Future<Output = Result<bool, HtsError>> + Send + 'f>>;

/// Ask one map, group by group: a group with elements for the code reports
/// them, a group without falls back to its own `unmapped`. `chain` is the
/// maps (`url|version`) from the one the translation entered to this one:
/// every match names the first as its origin and the rest as the maps it
/// went through. Returns whether the map said anything.
fn consult<'f, B: TranslateStore>(
    reader: &'f mut Reader<'_, B>,
    ask: &'f Ask,
    candidate: &'f Candidate<'_>,
    chain: &'f mut Vec<String>,
    answer: &'f mut Answer,
) -> Consulted<'f> {
    Box::pin(async move {
        let origin = chain[0].clone();
        let (origin_url, origin_version) = split_canonical(&origin);
        let mut said = false;
        for (group, rows) in &candidate.groups {
            let base = TranslationMatch {
                source: Some(origin_url.to_owned()),
                map_version: origin_version.map(str::to_owned),
                via: chain[1..].to_vec(),
                source_system: Some(group.source_system.clone()),
                source_code: Some(ask.code.clone()),
                source_version: group.source_version.clone().or_else(|| ask.version.clone()),
                concept_system: group.target_system.clone(),
                concept_version: group.target_version.clone(),
                ..Default::default()
            };
            let mut group_said = false;
            for row in rows.iter() {
                let extra = ElementExtra::of(row);
                let stated = TranslationMatch {
                    source_comment: extra.source_comment.clone(),
                    ..base.clone()
                };
                if extra.no_map {
                    group_said = true;
                    answer.push(TranslationMatch {
                        no_map: true,
                        ..stated
                    })?;
                    continue;
                }
                let targets = if !row.target_code.is_empty() {
                    vec![(row.target_code.clone(), None)]
                } else if let Some(value_set) = extra.target_value_set.as_deref() {
                    value_set_targets(reader, value_set, &group.target_system, answer).await?
                } else {
                    Vec::new()
                };
                for (code, display) in targets {
                    group_said = true;
                    answer.push(TranslationMatch {
                        equivalence: row.equivalence.clone(),
                        concept_code: code,
                        concept_display: display,
                        target_comment: extra.target_comment.clone(),
                        depends_on: extra.depends_on.clone(),
                        product: extra.product.clone(),
                        ..stated.clone()
                    })?;
                }
            }
            if !group_said && let Some(unmapped) = unmapped_of(group) {
                group_said =
                    use_unmapped(reader, ask, group, &unmapped, &base, chain, answer).await?;
            }
            said |= group_said;
        }
        Ok(said)
    })
}

/// The codes of a value set a map names in place of a code, in the group's
/// system. A value set that cannot be expanded gives no target and a message.
async fn value_set_targets<B: TranslateStore>(
    reader: &mut Reader<'_, B>,
    value_set: &str,
    system: &str,
    answer: &mut Answer,
) -> Result<Vec<(String, Option<String>)>, HtsError> {
    match reader.codes_of(value_set).await? {
        Some(codes) => Ok(codes
            .iter()
            .filter(|(code_system, _, _)| code_system == system)
            .map(|(_, code, _)| (code.clone(), None))
            .collect()),
        None => {
            answer.note(format!(
                "The value set '{value_set}' a ConceptMap maps with could not be expanded \
                 (not known, more than {MAX_VALUE_SET_CODES} codes, or more than \
                 {MAX_EXPANSIONS} value sets in one request), so its codes are left out"
            ));
            Ok(Vec::new())
        }
    }
}

/// `group.unmapped` for a code the group has no element for.
async fn use_unmapped<B: TranslateStore>(
    reader: &mut Reader<'_, B>,
    ask: &Ask,
    group: &StoredMapGroup,
    unmapped: &Unmapped,
    base: &TranslationMatch,
    chain: &mut Vec<String>,
    answer: &mut Answer,
) -> Result<bool, HtsError> {
    let origin = chain[0].clone();
    let relationship = unmapped.relationship.clone().unwrap_or_default();
    let add = |answer: &mut Answer, code: String, display: Option<String>| {
        answer.push(TranslationMatch {
            equivalence: relationship.clone(),
            concept_code: code,
            concept_display: display,
            ..base.clone()
        })
    };
    match unmapped.mode.as_str() {
        "use-source-code" => {
            add(answer, ask.code.clone(), None)?;
            Ok(true)
        }
        "fixed" => {
            if let Some(code) = unmapped.code.clone() {
                add(answer, code, unmapped.display.clone())?;
                Ok(true)
            } else if let Some(value_set) = unmapped.value_set.as_deref() {
                let targets =
                    value_set_targets(reader, value_set, &group.target_system, answer).await?;
                let any = !targets.is_empty();
                for (code, display) in targets {
                    add(answer, code, display)?;
                }
                Ok(any)
            } else {
                Ok(false)
            }
        }
        "other-map" => {
            let Some(reference) = unmapped.other_map.as_deref() else {
                return Ok(false);
            };
            let (other_url, other_version) = split_canonical(reference);
            if chain
                .iter()
                .any(|consulted| split_canonical(consulted).0 == other_url)
            {
                answer.note(format!(
                    "The ConceptMap {origin} defers to {reference} (group.unmapped.otherMap), \
                     which defers back to a map already consulted: the chain was not followed further"
                ));
                return Ok(false);
            }
            if reader.delegations >= MAX_DELEGATIONS {
                answer.note(format!(
                    "More than {MAX_DELEGATIONS} group.unmapped.otherMap references in one \
                     request: the one from the ConceptMap {origin} to {reference} was not followed"
                ));
                return Ok(false);
            }
            reader.delegations += 1;
            if chain.len() >= MAX_OTHER_MAP_DEPTH {
                answer.note(format!(
                    "The chain of group.unmapped.otherMap references from the ConceptMap {origin} \
                     is longer than {MAX_OTHER_MAP_DEPTH} maps and was not followed further"
                ));
                return Ok(false);
            }
            let others = reader
                .backend
                .translate_maps(
                    reader.ctx,
                    MapGroupQuery {
                        url: Some(other_url.to_owned()),
                        ..Default::default()
                    },
                )
                .await?;
            let Some(other) = others.iter().find(|map| {
                other_version.is_none_or(|version| map.version.as_deref() == Some(version))
            }) else {
                answer.note(format!(
                    "The ConceptMap {reference} named in group.unmapped.otherMap of {origin} is not known"
                ));
                return Ok(false);
            };
            let canonical = versioned(&other.url, other.version.as_deref());
            if !answer.used_concept_maps.contains(&canonical) {
                answer.used_concept_maps.push(canonical.clone());
            }
            // The map deferred to applies to the code under its own scope.
            if let Some(scope) = other.source_scope.as_deref()
                && reader
                    .in_value_set(scope, &ask.system, ask.version.as_deref(), &ask.code)
                    .await?
                    == Some(false)
            {
                return Ok(false);
            }
            let rows = reader
                .backend
                .translate_elements(reader.ctx, &ask.system, &ask.code, false, Some(&other.id))
                .await?;
            let rows = RowsByGroup::new(&rows);
            let candidate = Candidate::new(other, groups_for(other, ask), &rows);
            chain.push(canonical);
            let said = consult(reader, ask, &candidate, chain, answer).await;
            chain.pop();
            said
        }
        _ => Ok(false),
    }
}

/// Check the targets against their code systems, the targets of one code
/// system together: a target in a code system this server does not have gets
/// a `note`, and a target that is not a code of its code system is reported
/// in the returned errors (the match stays as the map states it). A code
/// system whose content is not `complete` cannot say a code is not in it.
async fn check_targets<B: TranslateStore>(
    reader: &mut Reader<'_, B>,
    matches: &mut [TranslationMatch],
) -> Result<Vec<String>, HtsError> {
    let mut by_system: Vec<(SystemAndVersion, Vec<String>)> = Vec::new();
    for found in matches.iter().filter(|found| !found.no_map) {
        let key = (found.concept_system.clone(), found.concept_version.clone());
        let codes = match by_system.iter_mut().find(|(known, _)| *known == key) {
            Some((_, codes)) => codes,
            None => {
                by_system.push((key, Vec::new()));
                &mut by_system.last_mut().expect("just pushed").1
            }
        };
        if !codes.contains(&found.concept_code) {
            codes.push(found.concept_code.clone());
        }
    }

    let mut errors = Vec::new();
    for ((system, version), codes) in by_system {
        let name = versioned(&system, version.as_deref());
        let key = (system.clone(), version.clone());
        if !reader.target_systems.contains(&key)
            && reader.target_systems.len() >= MAX_TARGET_SYSTEMS_CHECKED
        {
            for found in matches.iter_mut().filter(|found| {
                !found.no_map && found.concept_system == system && found.concept_version == version
            }) {
                found.note = Some(format!(
                    "The code '{}' has not been validated: the translation has targets in more \
                     than {MAX_TARGET_SYSTEMS_CHECKED} code systems",
                    found.concept_code
                ));
            }
            continue;
        }
        reader.target_systems.insert(key);
        let present = reader
            .backend
            .concept_codes_present(reader.ctx, &system, version.as_deref(), &codes)
            .await?;
        if !present.system_known {
            for found in matches.iter_mut().filter(|found| {
                !found.no_map && found.concept_system == system && found.concept_version == version
            }) {
                found.note = Some(format!(
                    "The code system '{name}' is not known to this server, so the code '{}' has not been validated",
                    found.concept_code
                ));
            }
            continue;
        }
        if present
            .content
            .as_deref()
            .is_some_and(|content| content != "complete")
        {
            continue;
        }
        for code in codes.iter().filter(|code| !present.present.contains(*code)) {
            // Not listed is not yet invalid: a code system can accept codes
            // it does not list (a grammar, another letter case).
            if reader.confirmations >= MAX_TARGET_CONFIRMATIONS {
                break;
            }
            reader.confirmations += 1;
            let request = ValidateCodeRequest {
                system: Some(system.clone()),
                code: code.clone(),
                version: version.clone(),
                ..Default::default()
            };
            let valid = match CodeSystemOperations::validate_code(
                reader.backend,
                reader.ctx,
                request,
            )
            .await
            {
                Ok(response) => response.result,
                Err(error) if is_not_an_answer(&error) => return Err(error),
                Err(_) => continue,
            };
            if !valid {
                errors.push(format!(
                    "The target code '{code}' is not valid in the code system '{name}'"
                ));
            }
        }
    }
    Ok(errors)
}

/// Drop the matches whose target is not in the requested target scope. A
/// target that cannot be checked is kept, with a note. Returns
/// what was dropped as `(map, system#code)`.
async fn hold_to_target_scope<B: TranslateStore>(
    reader: &mut Reader<'_, B>,
    scope: &str,
    answer: &mut Answer,
) -> Result<Vec<(String, String)>, HtsError> {
    let mut verdicts: HashMap<(String, Option<String>, String), Option<bool>> = HashMap::new();
    for found in answer.matches.iter().filter(|found| !found.no_map) {
        let key = (
            found.concept_system.clone(),
            found.concept_version.clone(),
            found.concept_code.clone(),
        );
        if verdicts.contains_key(&key) {
            continue;
        }
        let verdict = reader
            .in_target_scope(scope, &key.0, key.1.as_deref(), &key.2)
            .await?;
        verdicts.insert(key, verdict);
    }

    let mut dropped: Vec<(String, String)> = Vec::new();
    let mut kept = Vec::with_capacity(answer.matches.len());
    for mut found in std::mem::take(&mut answer.matches) {
        if found.no_map {
            kept.push(found);
            continue;
        }
        let key = (
            found.concept_system.clone(),
            found.concept_version.clone(),
            found.concept_code.clone(),
        );
        let concept = format!("{}#{}", found.concept_system, found.concept_code);
        match verdicts.get(&key).copied().flatten() {
            Some(true) => kept.push(found),
            Some(false) => {
                answer.content_bytes -= content_bytes(&found);
                dropped.push((origin_of(&found), concept));
            }
            None => {
                found.note = Some(format!(
                    "'{concept}' could not be checked against the target scope '{scope}'"
                ));
                kept.push(found);
            }
        }
    }
    answer.matches = kept;
    Ok(dropped)
}

async fn reverse<B: TranslateStore>(
    reader: &mut Reader<'_, B>,
    ask: &Ask,
    named: bool,
    maps: &[StoredMap],
    rows: &[StoredMapElement],
) -> Result<TranslateResponse, HtsError> {
    let mut any_scoped_out = false;
    let mut unchecked = 0usize;
    let mut candidates: Vec<Candidate<'_>> = Vec::new();
    let scopes: Vec<&str> = maps
        .iter()
        .filter_map(|map| map.target_scope.as_deref())
        .collect();
    reader.learn_scopes(&scopes).await?;
    let rows = RowsByGroup::new(rows);
    for map in maps {
        let candidate = Candidate::new(map, groups_for(map, ask), &rows);
        if !candidate.has_elements() {
            continue;
        }
        // The concept named is a target concept, so the target scope of the
        // map governs.
        let in_scope = match map.target_scope.as_deref() {
            Some(scope) => reader.in_scope(scope, ask).await?,
            None => Ok(None),
        };
        match in_scope {
            Err(()) => {
                unchecked += 1;
                continue;
            }
            Ok(Some(false)) => {
                any_scoped_out = true;
                continue;
            }
            Ok(_) => {}
        }
        candidates.push(candidate);
    }
    if !named {
        crate::backends::retain_strongest_rank(&mut candidates, |candidate| {
            candidate.map.authority_rank
        });
    }

    let mut answer = Answer::of_request(reader, ask);
    if unchecked > 0 {
        answer.note(too_many_scopes(unchecked));
    }
    for candidate in &candidates {
        // In the order the map lists its elements, whatever their group.
        let mut elements: Vec<&StoredMapElement> = candidate
            .groups
            .iter()
            .flat_map(|(_, rows)| rows.iter().copied())
            .collect();
        elements.sort_unstable_by_key(|row| row.seq);
        for row in elements {
            let extra = ElementExtra::of(row);
            if extra.no_map || row.target_code.is_empty() {
                continue;
            }
            // An element that names a value set maps from every code in it.
            let sources = if !row.source_code.is_empty() {
                vec![row.source_code.clone()]
            } else if let Some(value_set) = extra.source_value_set.as_deref() {
                value_set_targets(reader, value_set, &row.source_system, &mut answer)
                    .await?
                    .into_iter()
                    .map(|(code, _)| code)
                    .collect()
            } else {
                Vec::new()
            };
            for source_code in sources {
                answer.push(TranslationMatch {
                    equivalence: row.equivalence.clone(),
                    concept_system: row.target_system.clone(),
                    concept_code: row.target_code.clone(),
                    concept_version: extra.target_version.clone(),
                    source: Some(candidate.map.url.clone()),
                    map_version: candidate.map.version.clone(),
                    source_system: Some(row.source_system.clone()),
                    source_code: Some(source_code),
                    source_version: extra.source_version.clone(),
                    source_comment: extra.source_comment.clone(),
                    target_comment: extra.target_comment.clone(),
                    depends_on: extra.depends_on.clone(),
                    product: extra.product.clone(),
                    ..Default::default()
                })?;
            }
        }
    }
    reader.add_content(answer.content_bytes)?;

    if answer.matches.is_empty() && answer.messages.is_empty() {
        if maps.iter().all(|map| groups_for(map, ask).is_empty()) || any_scoped_out {
            return no_maps(reader.backend, reader.ctx, ask, any_scoped_out, Vec::new()).await;
        }
        answer
            .messages
            .push(format!("No translation found for '{}'", ask.concept()));
    }
    let errors = check_targets(reader, &mut answer.matches).await?;
    Ok(TranslateResponse {
        result: answer.matches.iter().any(TranslationMatch::is_translation),
        message: (!answer.messages.is_empty()).then(|| answer.messages.join("; ")),
        matches: answer.matches,
        issues: Vec::new(),
        errors,
        used_concept_maps: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relationships_convert_between_the_r4_and_r5_vocabularies() {
        for (r4, r5) in [
            ("relatedto", "related-to"),
            ("equivalent", "equivalent"),
            ("equal", "equivalent"),
            ("wider", "source-is-narrower-than-target"),
            ("subsumes", "source-is-narrower-than-target"),
            ("narrower", "source-is-broader-than-target"),
            ("specializes", "source-is-broader-than-target"),
            ("inexact", "related-to"),
            ("disjoint", "not-related-to"),
        ] {
            assert_eq!(relationship_r5(r4), Some(r5), "{r4}");
            // A map written in R4 keeps its own code on an R4 server.
            assert_eq!(equivalence_r4(r4), Some(r4), "{r4}");
        }
        for (r5, r4) in [
            ("related-to", "relatedto"),
            ("equivalent", "equivalent"),
            ("source-is-narrower-than-target", "wider"),
            ("source-is-broader-than-target", "narrower"),
            ("not-related-to", "disjoint"),
        ] {
            assert_eq!(equivalence_r4(r5), Some(r4), "{r5}");
            assert_eq!(relationship_r5(r5), Some(r5), "{r5}");
        }
        // R5 says `unmatched` with noMap, not with a relationship.
        assert_eq!(relationship_r5("unmatched"), None);
        assert_eq!(equivalence_r4("unmatched"), Some("unmatched"));
        assert_eq!(relationship_r5("no-such-code"), None);
        assert_eq!(equivalence_r4("no-such-code"), None);
    }

    #[test]
    fn a_match_is_a_translation_unless_the_map_says_otherwise() {
        let found = |equivalence: &str, no_map: bool| TranslationMatch {
            equivalence: equivalence.into(),
            no_map,
            ..Default::default()
        };
        assert!(found("equivalent", false).is_translation());
        // An `unmapped` without a relationship still translates.
        assert!(found("", false).is_translation());
        assert!(!found("not-related-to", false).is_translation());
        assert!(!found("disjoint", false).is_translation());
        assert!(!found("", true).is_translation());
    }

    /// The content of the matches is bounded, whatever their number, and an
    /// attribute counts as the JSON it is.
    #[test]
    fn an_answer_is_refused_past_its_byte_budget() {
        let attribute = serde_json::json!({
            "attribute": "http://t.example/p",
            "valueString": "x".repeat(MAX_TRANSLATE_CONTENT_BYTES / 4)
        });
        let found = TranslationMatch {
            depends_on: vec![attribute.clone()],
            ..Default::default()
        };
        assert_eq!(
            content_bytes(&found),
            serde_json::to_string(&found.depends_on).unwrap().len()
        );
        assert_eq!(content_bytes(&TranslationMatch::default()), 0);

        let with_product = TranslationMatch {
            product: vec![attribute],
            ..Default::default()
        };
        let with_comment = TranslationMatch {
            source_comment: Some("x".repeat(MAX_TRANSLATE_CONTENT_BYTES / 4 + 1)),
            ..Default::default()
        };
        for found in [found, with_product, with_comment] {
            let mut answer = Answer::default();
            for _ in 0..3 {
                answer.push(found.clone()).unwrap();
            }
            let over = answer.push(found);
            assert!(matches!(over, Err(HtsError::TooCostly(_))), "{over:?}");
            assert_eq!(answer.matches.len(), 3);
        }
    }

    /// Rows are told apart by the versions in their `extra`, and keep their
    /// order within a group.
    #[test]
    fn rows_are_found_by_the_systems_and_versions_of_their_group() {
        let row = |seq: i64, map_id: &str, extra: Option<&str>| StoredMapElement {
            seq,
            map_id: map_id.into(),
            source_system: "s".into(),
            target_system: "t".into(),
            extra: extra.map(str::to_owned),
            ..Default::default()
        };
        let rows = [
            row(1, "m", None),
            row(
                2,
                "m",
                Some(r#"{"sourceVersion":"1","dependsOn":[{"a":1}]}"#),
            ),
            row(3, "m", Some(r#"{"targetVersion":"1"}"#)),
            row(4, "m", Some(r#"{"sourceComment":"c"}"#)),
            row(5, "other", None),
        ];
        let by_group = RowsByGroup::new(&rows);
        let map = StoredMap {
            id: "m".into(),
            ..Default::default()
        };
        let seqs = |source_version: Option<&str>, target_version: Option<&str>| {
            let group = StoredMapGroup {
                source_system: "s".into(),
                target_system: "t".into(),
                source_version: source_version.map(str::to_owned),
                target_version: target_version.map(str::to_owned),
                unmapped: None,
            };
            let found = by_group.of(&map, &group);
            found.iter().map(|row| row.seq).collect::<Vec<_>>()
        };
        assert_eq!(seqs(None, None), [1, 4]);
        assert_eq!(seqs(Some("1"), None), [2]);
        assert_eq!(seqs(None, Some("1")), [3]);
        assert!(seqs(Some("1"), Some("1")).is_empty());
    }

    #[test]
    fn a_group_that_names_a_version_applies_to_that_version_only() {
        assert!(version_fits(None, None));
        assert!(version_fits(None, Some("1")));
        assert!(version_fits(Some("1"), None));
        assert!(version_fits(Some("1"), Some("1")));
        assert!(!version_fits(Some("1"), Some("2")));
    }
}
