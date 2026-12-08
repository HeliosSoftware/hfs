pub mod permissions;
pub mod smart_v2;

pub use permissions::SmartPermissions;
pub use smart_v2::{ResourceTypeSpec, ScopeContext, SmartScope};

/// A set of parsed SMART v2 scopes from a JWT token.
///
/// Retains the original raw scope tokens alongside the parsed resource scopes so
/// that *operation* scopes (e.g. `system/bulk-submit`), which do not match the
/// `context/resourceType.permissions` grammar and are therefore dropped by
/// [`SmartScope::parse`], can still be inspected — see [`ScopeSet::grants_operation`].
#[derive(Debug, Clone, Default)]
pub struct ScopeSet {
    scopes: Vec<SmartScope>,
    raw: Vec<String>,
}

impl ScopeSet {
    /// Create an empty scope set.
    pub fn empty() -> Self {
        Self {
            scopes: Vec::new(),
            raw: Vec::new(),
        }
    }

    /// Parse a space-delimited scope string (from JWT `scope` claim).
    ///
    /// Non-SMART scopes (e.g., `openid`, `profile`) are silently ignored for
    /// resource-permission checks but retained in [`ScopeSet::raw`].
    pub fn parse(scope_str: &str) -> Self {
        let raw: Vec<String> = scope_str.split_whitespace().map(str::to_string).collect();
        let scopes = raw.iter().filter_map(|s| SmartScope::parse(s)).collect();
        Self { scopes, raw }
    }

    /// Parse from an array of scope strings (from JWT `scp` claim, e.g., Okta).
    pub fn parse_array(scope_strs: &[String]) -> Self {
        let raw: Vec<String> = scope_strs.to_vec();
        let scopes = raw.iter().filter_map(|s| SmartScope::parse(s)).collect();
        Self { scopes, raw }
    }

    /// Check if any scope grants the given permission on the given resource type.
    pub fn is_permitted(&self, resource_type: &str, permission: SmartPermissions) -> bool {
        self.scopes
            .iter()
            .any(|scope| scope.permits(resource_type, permission))
    }

    /// Check whether this set holds a **system-context, all-resource** scope
    /// (`system/*.<perm>`) granting the given permission.
    ///
    /// Unlike [`is_permitted`](Self::is_permitted), this requires the scope's
    /// context to be [`ScopeContext::System`] **and** its resource specifier to
    /// be [`ResourceTypeSpec::Wildcard`] — a `user/*` or `patient/*` token, or a
    /// system token scoped to a single resource type (`system/Patient.rs`), never
    /// satisfies it.
    ///
    /// This is the gate for backend-service / administrative endpoints that span
    /// every tenant (e.g. the cross-tenant console metrics), which no per-user or
    /// per-patient app — however broad its wildcard — should be able to reach.
    pub fn has_system_scope(&self, permission: SmartPermissions) -> bool {
        self.scopes.iter().any(|scope| {
            scope.context == ScopeContext::System
                && matches!(scope.resource_type, ResourceTypeSpec::Wildcard)
                && scope.permissions.contains(permission)
        })
    }

    /// Whether a scope in a context **other than** `patient/` (`user/` or
    /// `system/`) grants the permission on the resource type.
    ///
    /// Such a grant is not confined to a patient compartment. Pair with
    /// [`is_permitted_by_patient_scope`](Self::is_permitted_by_patient_scope)
    /// to decide whether a request is unrestricted or compartment-confined;
    /// [`is_permitted`](Self::is_permitted) alone cannot tell the two apart.
    pub fn is_permitted_unrestricted(
        &self,
        resource_type: &str,
        permission: SmartPermissions,
    ) -> bool {
        self.scopes.iter().any(|scope| {
            scope.context != ScopeContext::Patient && scope.permits(resource_type, permission)
        })
    }

    /// Whether a `patient/` scope grants the permission on the resource type.
    ///
    /// A `patient/` grant is confined to the launch patient's compartment
    /// (SMART App Launch, "Patient-specific scopes"); it must never be
    /// honoured without a launch patient to confine it to.
    pub fn is_permitted_by_patient_scope(
        &self,
        resource_type: &str,
        permission: SmartPermissions,
    ) -> bool {
        self.scopes.iter().any(|scope| {
            scope.context == ScopeContext::Patient && scope.permits(resource_type, permission)
        })
    }

    /// True when the token carries at least one resource scope and every one
    /// of them is a `patient/` scope.
    ///
    /// Such a token has no grant that reaches outside a patient compartment,
    /// so endpoints that cannot be confined to one (system history, system
    /// export, administrative operations) must refuse it.
    pub fn is_patient_only(&self) -> bool {
        !self.scopes.is_empty()
            && self
                .scopes
                .iter()
                .all(|scope| scope.context == ScopeContext::Patient)
    }

    /// True when the token carries at least one `system/` scope and no
    /// `user/` or `patient/` scope.
    ///
    /// Read from the raw scope tokens, so an operation scope such as
    /// `system/bulk-submit` counts. Scopes in no SMART context (`openid`,
    /// `offline_access`) are ignored. Such a token is a backend-service
    /// credential rather than one issued on behalf of a user.
    pub fn is_system_only(&self) -> bool {
        self.raw.iter().any(|s| s.starts_with("system/"))
            && !self
                .raw
                .iter()
                .any(|s| s.starts_with("user/") || s.starts_with("patient/"))
    }

    /// Returns the parsed scopes.
    pub fn scopes(&self) -> &[SmartScope] {
        &self.scopes
    }

    /// Returns the raw, unparsed scope tokens exactly as presented in the token.
    pub fn raw(&self) -> &[String] {
        &self.raw
    }

    /// Returns true if no SMART scopes were parsed.
    pub fn is_empty(&self) -> bool {
        self.scopes.is_empty()
    }

    /// Returns true if the token grants the named system-level *operation* scope.
    ///
    /// Matches the literal raw scope `system/{name}` (e.g. `system/bulk-submit`),
    /// or a system-level wildcard scope (`system/*.<perms>`) whose permission
    /// bits include `wildcard_permission`: the bit the operation implies, so a
    /// read-only `system/*.rs` does not stand in for a destructive operation.
    pub fn grants_operation(&self, name: &str, wildcard_permission: SmartPermissions) -> bool {
        let target = format!("system/{name}");
        self.raw.iter().any(|s| s == &target) || self.has_system_scope(wildcard_permission)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_system_only_needs_a_system_scope_and_no_user_or_patient_scope() {
        for scopes in [
            "system/*.cruds",
            "system/SearchParameter.rs system/CompartmentDefinition.rs",
            "system/bulk-submit",
            "openid system/Patient.r offline_access",
        ] {
            assert!(ScopeSet::parse(scopes).is_system_only(), "{scopes}");
        }
        for scopes in [
            "",
            "openid profile",
            "user/*.cruds",
            "patient/*.rs",
            "system/*.cruds user/Patient.r",
            "system/*.cruds patient/Observation.rs",
            "systems/*.cruds",
        ] {
            assert!(!ScopeSet::parse(scopes).is_system_only(), "{scopes:?}");
        }
    }

    #[test]
    fn test_parse_space_delimited() {
        let set = ScopeSet::parse("system/Patient.rs system/Observation.r openid profile");
        assert_eq!(set.scopes().len(), 2);
        assert!(set.is_permitted("Patient", SmartPermissions::READ));
        assert!(set.is_permitted("Patient", SmartPermissions::SEARCH));
        assert!(set.is_permitted("Observation", SmartPermissions::READ));
        assert!(!set.is_permitted("Observation", SmartPermissions::SEARCH));
    }

    #[test]
    fn test_parse_array() {
        let scopes = vec![
            "system/Patient.rs".to_string(),
            "system/*.crud".to_string(),
            "openid".to_string(),
        ];
        let set = ScopeSet::parse_array(&scopes);
        assert_eq!(set.scopes().len(), 2);
        assert!(set.is_permitted("Patient", SmartPermissions::READ));
        // Wildcard scope grants CRUD on everything
        assert!(set.is_permitted("Condition", SmartPermissions::CREATE));
    }

    #[test]
    fn test_empty_scope() {
        let set = ScopeSet::parse("");
        assert!(set.is_empty());
        assert!(!set.is_permitted("Patient", SmartPermissions::READ));
    }

    #[test]
    fn test_wildcard_scope() {
        let set = ScopeSet::parse("system/*.cruds");
        assert!(set.is_permitted("Patient", SmartPermissions::CREATE));
        assert!(set.is_permitted("Observation", SmartPermissions::DELETE));
        assert!(set.is_permitted("Condition", SmartPermissions::SEARCH));
    }

    #[test]
    fn test_non_smart_scopes_ignored() {
        let set = ScopeSet::parse("openid profile email launch/patient");
        assert!(set.is_empty());
    }

    #[test]
    fn test_grants_operation_literal() {
        let set = ScopeSet::parse("openid system/bulk-submit profile");
        // Operation scope is dropped from parsed resource scopes but retained raw.
        assert!(set.is_empty());
        assert!(set.grants_operation("bulk-submit", SmartPermissions::CREATE));
        assert!(!set.grants_operation("export", SmartPermissions::CREATE));
        assert!(!set.has_system_scope(SmartPermissions::CREATE));
    }

    #[test]
    fn test_grants_operation_via_wildcard() {
        let set = ScopeSet::parse("system/*.cruds");
        assert!(set.has_system_scope(SmartPermissions::CREATE));
        // A system wildcard carrying the implied bit grants the operation.
        assert!(set.grants_operation("bulk-submit", SmartPermissions::CREATE));
        assert!(set.grants_operation("purge", SmartPermissions::DELETE));
    }

    /// The wildcard shortcut is tied to the permission bit the operation
    /// implies: a read-only system wildcard is not a licence to purge,
    /// reindex or ingest.
    #[test]
    fn test_read_only_wildcard_does_not_grant_write_operations() {
        for scopes in ["system/*.r", "system/*.rs", "system/*.s"] {
            let set = ScopeSet::parse(scopes);
            // Positive control: the scope parsed as a system wildcard, so the
            // refusals below are about the bits, not about a dropped scope.
            assert!(
                set.has_system_scope(SmartPermissions::READ)
                    || set.has_system_scope(SmartPermissions::SEARCH),
                "{scopes}"
            );
            assert!(!set.has_system_scope(SmartPermissions::DELETE), "{scopes}");
            assert!(
                !set.grants_operation("purge", SmartPermissions::DELETE),
                "{scopes}"
            );
            assert!(
                !set.grants_operation("reindex", SmartPermissions::UPDATE),
                "{scopes}"
            );
            assert!(
                !set.grants_operation("bulk-submit", SmartPermissions::CREATE),
                "{scopes}"
            );
        }
        // The bit decides, not the number of bits.
        let set = ScopeSet::parse("system/*.d");
        assert!(set.grants_operation("purge", SmartPermissions::DELETE));
        assert!(!set.grants_operation("reindex", SmartPermissions::UPDATE));
        // A user-context wildcard is not a system scope at all.
        let set = ScopeSet::parse("user/*.cruds");
        assert!(!set.grants_operation("purge", SmartPermissions::DELETE));
    }

    #[test]
    fn test_grants_operation_array_claim() {
        let set = ScopeSet::parse_array(&[
            "system/bulk-submit".to_string(),
            "system/Patient.rs".to_string(),
        ]);
        assert!(set.grants_operation("bulk-submit", SmartPermissions::CREATE));
        assert!(set.is_permitted("Patient", SmartPermissions::READ));
        assert!(!set.has_system_scope(SmartPermissions::READ));
    }

    #[test]
    fn test_raw_retained() {
        let set = ScopeSet::parse("system/Patient.rs system/bulk-submit");
        assert_eq!(set.raw().len(), 2);
    }

    #[test]
    fn test_has_system_scope_grants_for_system_wildcard() {
        assert!(ScopeSet::parse("system/*.r").has_system_scope(SmartPermissions::READ));
        assert!(ScopeSet::parse("system/*.rs").has_system_scope(SmartPermissions::READ));
        assert!(ScopeSet::parse("system/*.cruds").has_system_scope(SmartPermissions::READ));
        // The permission bit must actually be present.
        assert!(!ScopeSet::parse("system/*.cud").has_system_scope(SmartPermissions::READ));
    }

    #[test]
    fn test_has_system_scope_rejects_non_system_context() {
        // This is the exact class of token that leaks today: a broad, wildcard,
        // read-capable scope that is NOT system-context. It must be rejected.
        assert!(!ScopeSet::parse("patient/*.rs").has_system_scope(SmartPermissions::READ));
        assert!(!ScopeSet::parse("user/*.cruds").has_system_scope(SmartPermissions::READ));
    }

    #[test]
    fn test_has_system_scope_rejects_non_wildcard_system() {
        // System context but scoped to a single resource type is not system-wide.
        assert!(!ScopeSet::parse("system/Patient.rs").has_system_scope(SmartPermissions::READ));
    }

    #[test]
    fn test_patient_scope_is_not_an_unrestricted_grant() {
        let set = ScopeSet::parse("patient/*.rs");
        assert!(set.is_permitted("Observation", SmartPermissions::READ));
        assert!(!set.is_permitted_unrestricted("Observation", SmartPermissions::READ));
        assert!(set.is_permitted_by_patient_scope("Observation", SmartPermissions::READ));
        assert!(!set.is_permitted_by_patient_scope("Observation", SmartPermissions::CREATE));
    }

    #[test]
    fn test_user_and_system_scopes_are_unrestricted_grants() {
        for raw in ["user/Observation.rs", "system/*.r"] {
            let set = ScopeSet::parse(raw);
            assert!(
                set.is_permitted_unrestricted("Observation", SmartPermissions::READ),
                "{raw}"
            );
            assert!(
                !set.is_permitted_by_patient_scope("Observation", SmartPermissions::READ),
                "{raw}"
            );
        }
    }

    #[test]
    fn test_mixed_contexts_are_decided_per_resource_type() {
        let set = ScopeSet::parse("user/Observation.rs patient/Patient.rs");
        assert!(set.is_permitted_unrestricted("Observation", SmartPermissions::SEARCH));
        assert!(!set.is_permitted_unrestricted("Patient", SmartPermissions::SEARCH));
        assert!(set.is_permitted_by_patient_scope("Patient", SmartPermissions::SEARCH));
        assert!(!set.is_patient_only());
    }

    #[test]
    fn test_is_patient_only() {
        assert!(ScopeSet::parse("patient/*.rs patient/Patient.c").is_patient_only());
        assert!(ScopeSet::parse("openid patient/*.rs").is_patient_only());
        assert!(!ScopeSet::parse("patient/*.rs user/Patient.r").is_patient_only());
        // No resource scope at all is not "patient only" — it is nothing.
        assert!(!ScopeSet::parse("openid launch/patient").is_patient_only());
        assert!(!ScopeSet::empty().is_patient_only());
    }

    #[test]
    fn test_has_system_scope_finds_grant_among_many() {
        let set = ScopeSet::parse("patient/Patient.rs user/Observation.r system/*.r");
        assert!(set.has_system_scope(SmartPermissions::READ));
    }
}
