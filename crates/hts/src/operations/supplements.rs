//! Helpers shared by `$lookup`, `$expand` and `$validate-code` for deciding
//! which CodeSystem supplements are in use.
//!
//! A supplement is in use for a code system when
//!
//! * the request (`useSupplement`) or the value set (`valueset-supplement`
//!   extension, or a `useSupplement` `valueset-expansion-parameter` on its
//!   compose) refers to it, or
//! * it is marked global (`codesystem-supplement-global` = `true`),
//!
//! and its `CodeSystem.supplements` canonical names that code system. When
//! the canonical carries a version, the supplement only applies to that
//! version of the code system.

use crate::error::HtsError;
use crate::traits::{SupplementInfo, TerminologyBackend};
use helios_persistence::tenant::TenantContext;

/// The URL part of a canonical (`url|version` → `url`).
pub(crate) fn canonical_url(canonical: &str) -> &str {
    canonical.split('|').next().unwrap_or(canonical)
}

/// Most supplements one value set can ask for with `useSupplement`
/// parameters on its compose; the rest are ignored. Those it asks for with
/// the `valueset-supplement` extension are all honoured.
pub(crate) const MAX_VALUE_SET_SUPPLEMENTS: usize = 32;

/// The supplements `value_set` asks for, as the canonicals it gives: with the
/// `valueset-supplement` extension, and with a `useSupplement`
/// `valueset-expansion-parameter` on its compose. Each once, in that order.
pub(crate) fn asked_for_by_value_set(value_set: &serde_json::Value) -> Vec<String> {
    use serde_json::Value;
    let extensions = value_set
        .get("extension")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|extension| {
            extension.get("url").and_then(Value::as_str) == Some(VALUESET_SUPPLEMENT)
        })
        .filter_map(|extension| {
            extension
                .get("valueCanonical")
                .or_else(|| extension.get("valueUri"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let empty = Value::Null;
    let compose = value_set.get("compose").unwrap_or(&empty);
    let parameters = crate::backends::compose_parameters::texts(compose, "useSupplement");
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut asked: Vec<String> = Vec::new();
    for canonical in extensions {
        if !canonical.is_empty() && seen.insert(canonical.clone()) {
            asked.push(canonical);
        }
    }
    let mut from_compose = 0;
    for canonical in parameters {
        if canonical.is_empty() || !seen.insert(canonical.clone()) {
            continue;
        }
        if from_compose >= MAX_VALUE_SET_SUPPLEMENTS {
            break;
        }
        from_compose += 1;
        asked.push(canonical);
    }
    asked
}

const VALUESET_SUPPLEMENT: &str = "http://hl7.org/fhir/StructureDefinition/valueset-supplement";

/// Deepest chain of imports that is followed when looking for the
/// supplements imported value sets ask for.
pub(crate) const MAX_IMPORT_DEPTH: usize = 4;
/// Most imported value sets that are read for it.
pub(crate) const MAX_IMPORTS_READ: usize = 16;

/// One value set in the tree of imports below the value set that is used.
struct Imported {
    /// The supplements it asks for (URL part of the canonical).
    asks: Vec<String>,
    /// The code systems its own includes name.
    systems: Vec<String>,
    /// The value sets it imports, where they were read.
    imports: Vec<Import>,
}

enum Import {
    Read(Imported),
    /// Not read: beyond the bounds, or a reference back to a value set on
    /// the way down. What it asks for is not known.
    Unknown,
}

/// Whether the codes of one code system that a value set has all come
/// through a value set that asks for a given supplement.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scope {
    /// It has no code of the code system.
    None,
    /// Every include of the code system is in a value set that asks for the
    /// supplement, or below one.
    Within,
    /// An include of the code system is outside any such value set.
    Outside,
}

impl Imported {
    fn of(value_set: &serde_json::Value) -> (Self, Vec<String>) {
        use serde_json::Value;
        let includes = value_set
            .pointer("/compose/include")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut systems: Vec<String> = Vec::new();
        let mut references: Vec<String> = Vec::new();
        for include in includes {
            if let Some(system) = include.get("system").and_then(Value::as_str) {
                if !systems.iter().any(|known| known == system) {
                    systems.push(system.to_string());
                }
            }
            let imported = include
                .get("valueSet")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str);
            for reference in imported {
                if !references.iter().any(|known| known == reference) {
                    references.push(reference.to_string());
                }
            }
        }
        let asks = asked_for_by_value_set(value_set)
            .iter()
            .map(|canonical| canonical_url(canonical).to_string())
            .collect();
        (
            Self {
                asks,
                systems,
                imports: Vec::new(),
            },
            references,
        )
    }

    fn scope(&self, supplement: &str, system: &str) -> Scope {
        if self.asks.iter().any(|asked| asked == supplement) {
            return Scope::Within;
        }
        if self.systems.iter().any(|own| own == system) {
            return Scope::Outside;
        }
        let mut scope = Scope::None;
        for import in &self.imports {
            match import {
                Import::Unknown => return Scope::Outside,
                Import::Read(imported) => match imported.scope(supplement, system) {
                    Scope::Outside => return Scope::Outside,
                    Scope::Within => scope = Scope::Within,
                    Scope::None => {}
                },
            }
        }
        scope
    }

    fn asked_below(&self, into: &mut Vec<String>) {
        for import in &self.imports {
            if let Import::Read(imported) = import {
                for asked in &imported.asks {
                    if !into.contains(asked) {
                        into.push(asked.clone());
                    }
                }
                imported.asked_below(into);
            }
        }
    }
}

/// The supplements that apply to `value_set` because the value sets it
/// imports ask for them.
///
/// A supplement a value set asks for applies to that value set and to what
/// it imports, not to a value set that imports it. So one that an imported
/// value set asks for is used for `value_set` only when every code of the
/// supplemented code system that `value_set` has comes through a value set
/// that asks for it: when no include of that code system lies outside such a
/// value set. Displays and designations are per code, not per include, so
/// anything less would give the supplement's content to codes that are in
/// `value_set` by its own includes.
///
/// A value set with no imports costs nothing. Otherwise at most
/// [`MAX_IMPORTS_READ`] imported value sets are read, down to
/// [`MAX_IMPORT_DEPTH`]; an import beyond that counts as one that does not
/// ask, and at most [`MAX_VALUE_SET_SUPPLEMENTS`] of the supplements they
/// ask for are looked up. `tx_value_set` resolves a reference from the request's
/// `tx-resource`s, which come before the store; `pins` are the request's
/// `default-valueset-version`s. A supplement that is not stored is left out.
pub(crate) async fn asked_for_through_imports<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    value_set: &serde_json::Value,
    tx_value_set: &(dyn for<'u> Fn(&'u str, Option<&'u str>) -> Option<serde_json::Value> + Sync),
    pins: &std::collections::HashMap<String, String>,
) -> Result<Vec<SupplementInfo>, HtsError> {
    let (mut root, references) = Imported::of(value_set);
    if references.is_empty() {
        return Ok(Vec::new());
    }
    let mut budget = MAX_IMPORTS_READ;
    let mut path: Vec<String> = value_set
        .get("url")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .into_iter()
        .collect();
    root.imports = read_imports(
        backend,
        ctx,
        references,
        tx_value_set,
        pins,
        &mut budget,
        &mut path,
    )
    .await?;
    let mut candidates: Vec<String> = Vec::new();
    root.asked_below(&mut candidates);
    candidates.truncate(MAX_VALUE_SET_SUPPLEMENTS);
    let mut applying: Vec<SupplementInfo> = Vec::new();
    for supplement in candidates {
        if root.asks.contains(&supplement) {
            continue;
        }
        let Some(info) = backend.supplement_target(ctx, &supplement).await? else {
            continue;
        };
        if root.scope(&supplement, &info.target_url) == Scope::Within {
            applying.push(info);
        }
    }
    Ok(applying)
}

fn read_imports<'a, B: TerminologyBackend>(
    backend: &'a B,
    ctx: &'a TenantContext,
    references: Vec<String>,
    tx_value_set: &'a (
            dyn for<'u> Fn(&'u str, Option<&'u str>) -> Option<serde_json::Value> + Sync
        ),
    pins: &'a std::collections::HashMap<String, String>,
    budget: &'a mut usize,
    path: &'a mut Vec<String>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<Import>, HtsError>> + Send + 'a>>
{
    Box::pin(async move {
        let mut imports: Vec<Import> = Vec::new();
        for reference in references {
            let (url, version) = match reference.split_once('|') {
                Some((url, version)) => (url, Some(version.to_string())),
                None => (reference.as_str(), pins.get(&reference).cloned()),
            };
            if path.len() > MAX_IMPORT_DEPTH || *budget == 0 || path.iter().any(|on| on == url) {
                imports.push(Import::Unknown);
                continue;
            }
            *budget -= 1;
            let stored = match tx_value_set(url, version.as_deref()) {
                Some(resource) => Some(resource),
                None => crate::traits::ValueSetOperations::search(
                    backend,
                    ctx,
                    crate::types::ResourceSearchQuery {
                        url: Some(url.to_string()),
                        version: version.clone(),
                        count: Some(1),
                        ..Default::default()
                    },
                )
                .await?
                .pop(),
            };
            // An import that does not resolve adds no codes; the expansion
            // itself says what is wrong with it.
            let Some(resource) = stored else {
                continue;
            };
            let (mut imported, below) = Imported::of(&resource);
            if !below.is_empty() {
                path.push(url.to_string());
                imported.imports =
                    read_imports(backend, ctx, below, tx_value_set, pins, budget, path).await?;
                path.pop();
            }
            imports.push(Import::Read(imported));
        }
        Ok(imports)
    })
}

/// The supplements a request asks for with `useSupplement`, as the
/// canonicals it gives.
pub(crate) fn requested(params: &[serde_json::Value]) -> Vec<String> {
    params
        .iter()
        .filter(|p| p.get("name").and_then(|v| v.as_str()) == Some("useSupplement"))
        .filter_map(|p| {
            p.get("valueCanonical")
                .or_else(|| p.get("valueUri"))
                .and_then(|v| v.as_str())
        })
        .map(str::to_string)
        .collect()
}

/// The error for a supplement that the request or the value set requires and
/// that cannot be used. The text names the supplement, as the IG expects.
pub(crate) fn supplement_not_found(supplement_url: &str) -> HtsError {
    HtsError::NotFound(format!("Required supplement not found: {supplement_url}"))
}

/// The error for a required supplement that is stored but is for another
/// version of the code system than the one in use.
pub(crate) fn supplement_wrong_version(
    info: &SupplementInfo,
    system: &str,
    version_in_use: Option<&str>,
) -> HtsError {
    HtsError::NotFound(format!(
        "Required supplement not found: {} supplements version {} of {}, not version {}",
        info.supplement_url(),
        info.target_version.as_deref().unwrap_or("?"),
        system,
        version_in_use.unwrap_or("?"),
    ))
}

/// Log, once per supplement and process, that a global supplement is left
/// out and why, so that an operator can tell where its designations went.
fn warn_unusable_once(info: &SupplementInfo, reason: &HtsError) {
    use std::collections::HashSet;
    use std::sync::{Mutex, OnceLock};
    /// Enough for any real set of supplements; past it nothing more is
    /// remembered, or logged.
    const REMEMBERED: usize = 1024;
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let Ok(mut seen) = SEEN.get_or_init(Default::default).lock() else {
        return;
    };
    if seen.len() < REMEMBERED && seen.insert(info.supplement_canonical.clone()) {
        tracing::warn!(
            supplement = %info.supplement_canonical,
            code_system = %info.target_url,
            reason = %reason,
            "A global supplement is not used"
        );
    }
}

/// The stored global supplements that apply to version `version_in_use` of
/// `system` and are not already in `have`.
pub(crate) async fn applicable_global_supplements<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    system: &str,
    version_in_use: Option<&str>,
    have: &[SupplementInfo],
) -> Result<Vec<SupplementInfo>, HtsError> {
    let all = backend.global_supplements(ctx).await?;
    Ok(all
        .iter()
        .filter(|info| info.applies_to(system, version_in_use))
        // Nobody asked for a global supplement, so one that cannot be used
        // (see `SupplementInfo::usable`) is left out instead of failing every
        // request for its code system. The log says so once.
        .filter(|info| match info.usable() {
            Ok(()) => true,
            Err(reason) => {
                // One that came with the request is not the operator's, and
                // would use up what the log remembers.
                if !backend.supplied_with_request(info.supplement_url()) {
                    warn_unusable_once(info, &reason);
                }
                false
            }
        })
        .filter(|info| {
            !have
                .iter()
                .any(|h| h.supplement_url() == info.supplement_url())
        })
        .cloned()
        .collect())
}

/// The supplements in use for version `version_in_use` of `system`: the
/// `referenced` ones (from the request or the value set) that supplement that
/// code system and apply to that version, then the global ones.
///
/// A failure to read the global supplements is not reported: the referenced
/// supplements are returned on their own.
pub(crate) async fn supplements_in_use<B: TerminologyBackend>(
    backend: &B,
    ctx: &TenantContext,
    referenced: &[SupplementInfo],
    system: &str,
    version_in_use: Option<&str>,
) -> Vec<SupplementInfo> {
    let mut out: Vec<SupplementInfo> = referenced
        .iter()
        .filter(|info| info.applies_to(system, version_in_use))
        .cloned()
        .collect();
    if let Ok(global) =
        applicable_global_supplements(backend, ctx, system, version_in_use, &out).await
    {
        out.extend(global);
    }
    out
}

/// Fails when one of the `referenced` supplements supplements `system` but
/// names another version of it than the one in use: a supplement that is
/// required and does not apply is an error, not something to leave out.
pub(crate) fn check_supplement_versions(
    referenced: &[SupplementInfo],
    system: &str,
    version_in_use: Option<&str>,
) -> Result<(), HtsError> {
    match referenced
        .iter()
        .find(|info| info.targets(system) && !info.applies_to_version(version_in_use))
    {
        Some(info) => Err(supplement_wrong_version(info, system, version_in_use)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_url_drops_the_version() {
        assert_eq!(canonical_url("http://x/cs|1.0"), "http://x/cs");
        assert_eq!(canonical_url("http://x/cs"), "http://x/cs");
    }

    #[test]
    fn supplements_canonical_is_split_into_url_and_version() {
        let pinned =
            SupplementInfo::from_canonical("http://x/cs|1.0.0", "http://x/supp", Some("2"));
        assert_eq!(pinned.target_url, "http://x/cs");
        assert_eq!(pinned.target_version.as_deref(), Some("1.0.0"));
        assert_eq!(pinned.supplement_canonical, "http://x/supp|2");
        assert_eq!(pinned.supplement_url(), "http://x/supp");

        let unpinned = SupplementInfo::from_canonical("http://x/cs", "http://x/supp", None);
        assert_eq!(unpinned.target_url, "http://x/cs");
        assert_eq!(unpinned.target_version, None);
        assert_eq!(unpinned.supplement_canonical, "http://x/supp");
    }

    #[test]
    fn a_pinned_supplement_applies_to_its_version_only() {
        let pinned = SupplementInfo::from_canonical("http://x/cs|1.0.0", "http://x/supp", None);
        assert!(pinned.applies_to("http://x/cs", Some("1.0.0")));
        assert!(!pinned.applies_to("http://x/cs", Some("0.9.0")));
        assert!(!pinned.applies_to("http://x/other", Some("1.0.0")));
        // Nothing contradicts the pin when the code system has no version.
        assert!(pinned.applies_to("http://x/cs", None));

        let unpinned = SupplementInfo::from_canonical("http://x/cs", "http://x/supp", None);
        assert!(unpinned.applies_to("http://x/cs", Some("1.0.0")));
        assert!(unpinned.applies_to("http://x/cs", Some("0.9.0")));
        assert!(!unpinned.applies_to("http://x/other", None));
    }
}

#[cfg(test)]
mod import_scope_tests {
    use super::*;
    use serde_json::json;

    const SUPPLEMENT: &str = "http://example.org/supplement";
    const SYSTEM: &str = "http://example.org/cs";

    fn node(asks: bool, own: bool, imports: Vec<Import>) -> Imported {
        Imported {
            asks: asks.then(|| SUPPLEMENT.to_string()).into_iter().collect(),
            systems: own.then(|| SYSTEM.to_string()).into_iter().collect(),
            imports,
        }
    }

    fn read(asks: bool, own: bool, imports: Vec<Import>) -> Import {
        Import::Read(node(asks, own, imports))
    }

    #[test]
    fn a_supplement_applies_only_when_no_include_is_outside_its_value_set() {
        let scope = |root: Imported| root.scope(SUPPLEMENT, SYSTEM);
        // Only an import that asks.
        assert_eq!(
            scope(node(false, false, vec![read(true, true, vec![])])),
            Scope::Within
        );
        // The same, with an include of the code system of its own.
        assert_eq!(
            scope(node(false, true, vec![read(true, true, vec![])])),
            Scope::Outside
        );
        // Two imports, one of which does not ask.
        assert_eq!(
            scope(node(
                false,
                false,
                vec![read(true, true, vec![]), read(false, true, vec![])]
            )),
            Scope::Outside
        );
        // An import that asks, and one of another code system.
        assert_eq!(
            scope(node(
                false,
                false,
                vec![read(true, true, vec![]), read(false, false, vec![])]
            )),
            Scope::Within
        );
        // Asked for two levels down; the level between has no include of it.
        let between = read(false, false, vec![read(true, true, vec![])]);
        assert_eq!(scope(node(false, false, vec![between])), Scope::Within);
        // An import that was not read is not known to ask.
        assert_eq!(
            scope(node(
                false,
                false,
                vec![read(true, true, vec![]), Import::Unknown]
            )),
            Scope::Outside
        );
        // Nothing of the code system at all.
        assert_eq!(
            scope(node(false, false, vec![read(false, false, vec![])])),
            Scope::None
        );
    }

    #[test]
    fn a_value_set_asks_with_the_extension_and_with_the_compose_parameter() {
        let value_set = json!({
            "extension": [
                {"url": VALUESET_SUPPLEMENT, "valueCanonical": "http://example.org/a|1"},
                {"url": "http://example.org/other", "valueCanonical": "http://example.org/x"}
            ],
            "compose": {
                "extension": [{
                    "url": crate::backends::compose_parameters::EXPANSION_PARAMETER,
                    "extension": [
                        {"url": "name", "valueCode": "useSupplement"},
                        {"url": "value", "valueCanonical": "http://example.org/b"}
                    ]
                }],
                "include": [
                    {"system": SYSTEM},
                    {"valueSet": ["http://example.org/vs1", "http://example.org/vs2|2"]}
                ]
            }
        });
        assert_eq!(
            asked_for_by_value_set(&value_set),
            ["http://example.org/a|1", "http://example.org/b"]
        );
        let (imported, references) = Imported::of(&value_set);
        assert_eq!(
            imported.asks,
            ["http://example.org/a", "http://example.org/b"]
        );
        assert_eq!(imported.systems, [SYSTEM]);
        assert_eq!(
            references,
            ["http://example.org/vs1", "http://example.org/vs2|2"]
        );
    }
}
