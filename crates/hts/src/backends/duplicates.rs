//! Codes that a `compose` selects more than once, shared by every backend.

/// Whether `includes` can select one code more than once: several of them, or a
/// list of codes that repeats one.
pub(crate) fn may_list_twice(includes: &[serde_json::Value]) -> bool {
    includes.len() > 1 || includes.iter().any(|include| include["concept"].is_array())
}
