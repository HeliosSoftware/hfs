//! Which terminology kinds a request's caller may be shown from the
//! terminology server (`HFS_TERMINOLOGY_SERVER`).
//!
//! A page reaches tenant data through self-calls that carry its caller's own
//! credential, so the FHIR API decides what the caller may read. The
//! terminology server is asked with the server's own credentials instead, so
//! nothing downstream judges the caller: the page has to. It applies the rule
//! `$sql-run` and `$sql-export` apply to a terminology dependency — an
//! unrestricted Search grant on `ValueSet` or `ConceptMap`, judged by
//! [`SmartScopePolicy`] exactly as the middleware judges `GET /{type}` — once
//! per request, and every lookup the request makes reads the result with
//! [`current`].

use helios_auth::{AccessScope, FhirOperation, Principal, SmartScopePolicy};

tokio::task_local! {
    static TERMINOLOGY_ACCESS: TerminologyAccess;
}

/// The terminology kinds a caller may search without restriction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TerminologyAccess {
    pub(crate) value_set: bool,
    pub(crate) concept_map: bool,
}

impl TerminologyAccess {
    /// Neither kind: nothing is asked of the terminology server.
    pub(crate) const NONE: Self = Self {
        value_set: false,
        concept_map: false,
    };

    /// Both kinds.
    pub(crate) const ALL: Self = Self {
        value_set: true,
        concept_map: true,
    };

    /// What `principal` may search. A principal is judged by its scopes: a
    /// kind needs an unrestricted Search grant, so a `patient/` scope, a
    /// grant without search, and the scopeless principal of a session whose
    /// token was not accepted all grant nothing. A request with no principal
    /// gets both kinds only when `open` — authentication is off, so there is
    /// no caller to judge — and neither otherwise.
    ///
    /// `unverified` is whether the session gate marked the request
    /// (`login::Unverified`): the FHIR API refuses the session's token,
    /// whatever its scopes, so it gets neither kind (#3677).
    pub(crate) fn for_request(principal: Option<&Principal>, unverified: bool, open: bool) -> Self {
        if unverified {
            return Self::NONE;
        }
        match principal {
            Some(principal) => Self {
                value_set: may_search(principal, "ValueSet"),
                concept_map: may_search(principal, "ConceptMap"),
            },
            None if open => Self::ALL,
            None => Self::NONE,
        }
    }

    /// Whether neither kind may be searched.
    pub(crate) fn is_empty(self) -> bool {
        !self.value_set && !self.concept_map
    }

    /// Whether both kinds may be searched, so a lookup that finds nothing has
    /// asked everything there is to ask.
    pub(crate) fn is_complete(self) -> bool {
        self.value_set && self.concept_map
    }
}

fn may_search(principal: &Principal, resource_type: &str) -> bool {
    matches!(
        SmartScopePolicy::check(principal, resource_type, FhirOperation::Search),
        Ok(AccessScope::Unrestricted)
    )
}

/// Runs `fut` with `access` as what every terminology lookup it makes may
/// show.
pub(crate) async fn scope<F: std::future::Future>(access: TerminologyAccess, fut: F) -> F::Output {
    TERMINOLOGY_ACCESS.scope(access, fut).await
}

/// What the request in progress may be shown; [`TerminologyAccess::NONE`]
/// outside [`scope`].
pub(crate) fn current() -> TerminologyAccess {
    TERMINOLOGY_ACCESS
        .try_with(|access| *access)
        .unwrap_or(TerminologyAccess::NONE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use helios_auth::ScopeSet;

    fn principal(scopes: &str) -> Principal {
        Principal {
            subject: "user".to_string(),
            issuer: "https://idp.example.com".to_string(),
            scopes: ScopeSet::parse(scopes),
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            ..Default::default()
        }
    }

    fn access(scopes: &str) -> TerminologyAccess {
        TerminologyAccess::for_request(Some(&principal(scopes)), false, false)
    }

    #[test]
    fn a_kind_needs_an_unrestricted_search_grant() {
        assert_eq!(access("system/*.rs"), TerminologyAccess::ALL);
        assert_eq!(
            access("user/ValueSet.rs user/ConceptMap.rs"),
            TerminologyAccess::ALL
        );
        assert_eq!(
            access("user/ValueSet.rs"),
            TerminologyAccess {
                value_set: true,
                concept_map: false,
            }
        );
        assert_eq!(
            access("user/ConceptMap.rs"),
            TerminologyAccess {
                value_set: false,
                concept_map: true,
            }
        );
        for scopes in [
            "",
            "openid",
            "user/Library.rs user/ViewDefinition.rs",
            "patient/*.rs",
            "user/ValueSet.c user/ConceptMap.r",
        ] {
            assert_eq!(access(scopes), TerminologyAccess::NONE, "{scopes}");
        }
    }

    #[test]
    fn a_principal_is_judged_by_its_scopes_whatever_the_posture() {
        let openid = principal("openid");
        assert_eq!(
            TerminologyAccess::for_request(Some(&openid), false, true),
            TerminologyAccess::NONE
        );
    }

    #[test]
    fn no_principal_is_shown_both_kinds_only_with_authentication_off() {
        assert_eq!(
            TerminologyAccess::for_request(None, false, true),
            TerminologyAccess::ALL
        );
        assert_eq!(
            TerminologyAccess::for_request(None, false, false),
            TerminologyAccess::NONE
        );
    }

    #[test]
    fn an_unverified_session_is_shown_neither_kind_whatever_its_scopes() {
        let granted = principal("system/*.rs user/ValueSet.rs user/ConceptMap.rs");
        for open in [false, true] {
            assert_eq!(
                TerminologyAccess::for_request(Some(&granted), true, open),
                TerminologyAccess::NONE
            );
            assert_eq!(
                TerminologyAccess::for_request(None, true, open),
                TerminologyAccess::NONE
            );
        }
    }

    #[test]
    fn completeness_and_emptiness() {
        assert!(TerminologyAccess::NONE.is_empty());
        assert!(!TerminologyAccess::NONE.is_complete());
        assert!(TerminologyAccess::ALL.is_complete());
        assert!(!TerminologyAccess::ALL.is_empty());
        let one = access("user/ValueSet.rs");
        assert!(!one.is_empty());
        assert!(!one.is_complete());
    }

    #[tokio::test]
    async fn outside_a_scope_nothing_may_be_shown() {
        assert_eq!(current(), TerminologyAccess::NONE);
        assert_eq!(
            scope(TerminologyAccess::ALL, async { current() }).await,
            TerminologyAccess::ALL
        );
    }
}
