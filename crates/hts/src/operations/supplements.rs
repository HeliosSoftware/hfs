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

/// Most supplements one value set can ask for; the rest are ignored.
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
    let mut asked: Vec<String> = Vec::new();
    for canonical in extensions.chain(parameters) {
        if canonical.is_empty() || asked.contains(&canonical) {
            continue;
        }
        if asked.len() >= MAX_VALUE_SET_SUPPLEMENTS {
            break;
        }
        asked.push(canonical);
    }
    asked
}

const VALUESET_SUPPLEMENT: &str = "http://hl7.org/fhir/StructureDefinition/valueset-supplement";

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
                warn_unusable_once(info, &reason);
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
