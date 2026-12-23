//! Codes that a `compose` selects more than once, shared by every backend.

use std::collections::HashSet;

use crate::types::ExpansionContains;

/// Whether `includes` can select one code more than once: several of them, or a
/// list of codes that repeats one.
pub(crate) fn may_list_twice(includes: &[serde_json::Value]) -> bool {
    includes.len() > 1 || includes.iter().any(|include| include["concept"].is_array())
}

/// Keeps each code of a system version where it is listed first. Includes that
/// overlap list a code more than once. The version does not tell the codes of a
/// system apart if one of them has none, as those of a referenced value set.
pub(crate) fn retain_first_listed(codes: &mut Vec<ExpansionContains>) {
    let without_version = codes.iter().filter(|c| c.version.is_none());
    let unversioned: HashSet<&str> = without_version.map(|c| c.system.as_str()).collect();
    let mut listed = HashSet::with_capacity(codes.len());
    let first: Vec<bool> = codes
        .iter()
        .map(|c| {
            let versioned = !unversioned.contains(c.system.as_str());
            let version = c.version.as_deref().filter(|_| versioned);
            listed.insert((c.system.as_str(), version, c.code.as_str()))
        })
        .collect();
    let mut first = first.into_iter();
    codes.retain(|_| first.next().unwrap_or(false));
}
