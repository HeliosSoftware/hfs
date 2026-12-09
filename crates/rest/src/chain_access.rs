//! Authorization of the hops of a chained or `_has` search (#2501).
//!
//! The authorization middleware judges a search by its base type only, and
//! [`PatientCompartment`] confines its base query. A chained parameter
//! (`Observation?subject:Patient.name=…`) or a reverse chain
//! (`Patient?_has:Observation:subject:code=…`) also searches other types —
//! one search per hop, built by the chain resolver — and decides which base
//! resources match by what those searches find. Left unjudged, a hop runs
//! over the whole tenant: a `user/Patient.rs` token learns which patients
//! have an Observation with a given code, and a `patient/` token learns, one
//! value per request, whether another patient's resource names its launch
//! patient.
//!
//! [`ChainAccess`] judges every hop as the same token's direct search on the
//! hop's type would be judged:
//!
//! - a type the token may not search refuses the whole search with `403`;
//! - a type granted only by a `patient/` scope is confined to the launch
//!   patient's compartment ([`PatientCompartment::confine_query`]): a member
//!   type gets the compartment filter, `Patient` is pinned to the launch
//!   patient, and a type outside the compartment (`Practitioner`,
//!   `Organization`) is refused;
//! - a type granted by a `user/` or `system/` scope runs as before.
//!
//! An untyped hop over a polymorphic reference has several candidate types;
//! a refused candidate contributes nothing and the search is refused only when
//! every candidate is (see [`ChainHopGuard`]).
//!
//! `_list` and `_in` select by the members of a `List` or `Group` the
//! resolver reads by id (#3070). [`MembershipAccess`] judges that container as
//! the same token's direct read of it would be judged:
//!
//! - a container type the token may neither read nor search refuses the
//!   search with `403`;
//! - a container type granted only by a `patient/` scope contributes members
//!   only from a container in the launch patient's compartment; any other
//!   container contributes none, as a missing one does;
//! - a container type granted by a `user/` or `system/` scope is read as
//!   before.
//!
//! Without a [`Principal`] (authentication disabled) nothing is judged.

use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use helios_auth::{AccessScope, AuthError, FhirOperation, Principal, SmartScopePolicy};
use helios_fhir::FhirVersion;
use helios_persistence::error::{SearchError, StorageError, StorageResult};
use helios_persistence::search::{ChainHopGuard, MembershipGuard, SearchParameterRegistry};
use helios_persistence::types::{SearchQuery, StoredResource};
use parking_lot::RwLock;

use crate::error::RestError;
use crate::patient_compartment::PatientCompartment;

/// The token a chained or `_has` search's hops are judged against.
///
/// As an extractor it never fails; it reads the [`Principal`] the
/// authentication middleware stored in the request extensions.
#[derive(Debug, Clone, Default)]
pub struct ChainAccess(Option<Principal>);

impl ChainAccess {
    /// Hops are not judged: authentication is disabled.
    pub fn unrestricted() -> Self {
        Self(None)
    }

    /// Hops are judged against `principal`'s scopes, when there is one.
    pub fn for_principal(principal: Option<&Principal>) -> Self {
        Self(principal.cloned())
    }

    /// The principal whose grants judge the hops, or `None` when every hop is
    /// permitted (authentication off).
    pub fn principal(&self) -> Option<&Principal> {
        self.0.as_ref()
    }

    /// The guard to hand the chain resolver for a search in `version`, or
    /// `None` when hops are not judged.
    pub fn guard(&self, version: FhirVersion) -> Option<ChainHopAccess<'_>> {
        self.0
            .as_ref()
            .map(|principal| ChainHopAccess { principal, version })
    }

    /// The guard to hand the `_list` and `_in` resolvers for a search in
    /// `version`, or `None` when containers are not judged. `registry` is the
    /// tenant's search parameter registry; it is only called when there is a
    /// principal.
    pub fn membership_guard(
        &self,
        version: FhirVersion,
        registry: impl FnOnce() -> Arc<RwLock<SearchParameterRegistry>>,
    ) -> Option<MembershipAccess<'_>> {
        self.0.as_ref().map(|principal| MembershipAccess {
            principal,
            version,
            registry: registry(),
        })
    }
}

impl<S> FromRequestParts<S> for ChainAccess
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self::for_principal(parts.extensions.get::<Principal>()))
    }
}

/// [`ChainHopGuard`] for one token and FHIR version.
pub struct ChainHopAccess<'a> {
    principal: &'a Principal,
    version: FhirVersion,
}

impl ChainHopGuard for ChainHopAccess<'_> {
    fn confine_hop(&self, query: &mut SearchQuery) -> StorageResult<()> {
        let resource_type = query.resource_type.clone();
        let refused = |reason: String| {
            StorageError::Search(SearchError::ChainHopRefused {
                message: format!(
                    "a chained or _has search through {resource_type} is not permitted: {reason}"
                ),
            })
        };
        match SmartScopePolicy::check(self.principal, &resource_type, FhirOperation::Search) {
            Ok(AccessScope::Unrestricted) => Ok(()),
            Ok(AccessScope::PatientCompartment { patient_id }) => {
                PatientCompartment::confined_to(patient_id)
                    .confine_query(self.version, query)
                    .map_err(|e| match e {
                        RestError::Forbidden { message } => refused(message),
                        other => refused(other.to_string()),
                    })
            }
            Err(e) => Err(refused(e.to_string())),
        }
    }
}

/// [`MembershipGuard`] for one token and FHIR version.
pub struct MembershipAccess<'a> {
    principal: &'a Principal,
    version: FhirVersion,
    registry: Arc<RwLock<SearchParameterRegistry>>,
}

impl MembershipAccess<'_> {
    /// The widest grant the token holds to read or search `container_type`.
    fn scope(&self, container_type: &str) -> Result<AccessScope, AuthError> {
        let search = SmartScopePolicy::check(self.principal, container_type, FhirOperation::Search);
        let read = SmartScopePolicy::check(self.principal, container_type, FhirOperation::Read);
        match (search, read) {
            (Ok(AccessScope::Unrestricted), _) | (_, Ok(AccessScope::Unrestricted)) => {
                Ok(AccessScope::Unrestricted)
            }
            (Ok(scope), _) | (_, Ok(scope)) => Ok(scope),
            (Err(e), _) => Err(e),
        }
    }
}

impl MembershipGuard for MembershipAccess<'_> {
    fn admit_type(&self, container_type: &str) -> StorageResult<()> {
        match self.scope(container_type) {
            Ok(_) => Ok(()),
            Err(e) => Err(StorageError::Search(SearchError::ChainHopRefused {
                message: format!(
                    "a _list or _in search through {container_type} is not permitted: {e}"
                ),
            })),
        }
    }

    fn admit_container(&self, container: &StoredResource) -> bool {
        match self.scope(container.resource_type()) {
            Ok(AccessScope::Unrestricted) => true,
            Ok(AccessScope::PatientCompartment { patient_id }) => {
                PatientCompartment::confined_to(patient_id).is_member(
                    || Arc::clone(&self.registry),
                    self.version,
                    container.content(),
                )
            }
            Err(_) => false,
        }
    }
}

/// [`ChainHopGuard`] for the hops of a bulk-export `_typeFilter`, judged at
/// kick-off (#2668).
///
/// The export worker resolves a chained or `_has` `_typeFilter` after the
/// request has returned, with no token, so its hops run over the whole
/// tenant. What the worker may run unjudged is therefore only what this
/// token could search without confinement: a hop type the token may not
/// search is refused, and so is one it may search only under a `patient/`
/// scope, which the worker could not confine to the launch patient.
///
/// The kick-off judges every hop type of the filter, one probe query per type,
/// and refuses the export on the first refusal. Every refusal is also kept
/// ([`Self::refusal`]): where a resolver drives this guard, a polymorphic hop
/// with one refused candidate goes on with the others, as a search does, but
/// the worker would search all of them.
pub struct UnconfinedHopAccess<'a> {
    principal: &'a Principal,
    refusal: std::sync::Mutex<Option<String>>,
}

impl<'a> UnconfinedHopAccess<'a> {
    /// Judges hops against `principal`'s scopes.
    pub fn new(principal: &'a Principal) -> Self {
        Self {
            principal,
            refusal: std::sync::Mutex::new(None),
        }
    }

    /// The first hop refused, if any was.
    pub fn refusal(&self) -> Option<String> {
        self.refusal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl ChainHopGuard for UnconfinedHopAccess<'_> {
    fn confine_hop(&self, query: &mut SearchQuery) -> StorageResult<()> {
        let resource_type = &query.resource_type;
        let reason = match SmartScopePolicy::check(self.principal, resource_type, FhirOperation::Search)
        {
            Ok(AccessScope::Unrestricted) => return Ok(()),
            Ok(AccessScope::PatientCompartment { .. }) => {
                "it is granted only by a patient/ scope, and the export runs a _typeFilter's hops after the request, where they cannot be confined to the launch patient".to_string()
            }
            Err(e) => e.to_string(),
        };
        let message = format!(
            "a chained or _has _typeFilter through {resource_type} is not permitted: {reason}"
        );
        self.refusal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_or_insert_with(|| message.clone());
        Err(StorageError::Search(SearchError::ChainHopRefused {
            message,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use helios_auth::{LaunchContext, ScopeSet};

    fn principal(scopes: &str, patient: Option<&str>) -> Principal {
        Principal {
            subject: "client".to_string(),
            scopes: ScopeSet::parse(scopes),
            launch_context: patient.map(|p| LaunchContext {
                patient: Some(p.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn judge(access: &ChainAccess, resource_type: &str) -> StorageResult<SearchQuery> {
        let mut query = SearchQuery::new(resource_type);
        if let Some(guard) = access.guard(FhirVersion::R4) {
            guard.confine_hop(&mut query)?;
        }
        Ok(query)
    }

    fn is_refused(result: StorageResult<SearchQuery>) -> bool {
        matches!(
            result,
            Err(StorageError::Search(SearchError::ChainHopRefused { .. }))
        )
    }

    #[test]
    fn without_a_principal_nothing_is_judged() {
        let access = ChainAccess::unrestricted();
        let query = judge(&access, "Practitioner").unwrap();
        assert!(query.parameters.is_empty() && query.compartment.is_none());
    }

    #[test]
    fn a_type_the_token_cannot_search_is_refused() {
        let access = ChainAccess::for_principal(Some(&principal("user/Patient.rs", None)));
        assert!(judge(&access, "Patient").is_ok());
        assert!(is_refused(judge(&access, "Observation")));
    }

    #[test]
    fn a_patient_scope_confines_each_hop() {
        let access = ChainAccess::for_principal(Some(&principal("patient/*.rs", Some("p1"))));
        let observations = judge(&access, "Observation").unwrap();
        let membership = observations.compartment.expect("compartment filter");
        assert_eq!(membership.reference, "Patient/p1");

        let patients = judge(&access, "Patient").unwrap();
        assert_eq!(patients.parameters[0].name, "_id");
        assert_eq!(patients.parameters[0].values[0].value, "p1");

        assert!(is_refused(judge(&access, "Practitioner")));
    }

    #[test]
    fn a_type_filter_hop_is_refused_unless_the_token_searches_it_unconfined() {
        let judge_unconfined = |scopes: &str, resource_type: &str| {
            let principal = principal(scopes, Some("p1"));
            let guard = UnconfinedHopAccess::new(&principal);
            let mut query = SearchQuery::new(resource_type);
            let result = guard.confine_hop(&mut query);
            assert!(query.parameters.is_empty() && query.compartment.is_none());
            (result.is_ok(), guard.refusal())
        };
        assert_eq!(judge_unconfined("system/*.rs", "Observation"), (true, None));
        let (allowed, refusal) = judge_unconfined("patient/*.rs", "Observation");
        assert!(!allowed);
        assert!(refusal.unwrap().contains("patient/ scope"));
        let (allowed, refusal) = judge_unconfined("user/Patient.rs", "Observation");
        assert!(!allowed);
        assert!(refusal.unwrap().contains("through Observation"));
    }

    fn membership(access: &ChainAccess) -> MembershipAccess<'_> {
        access
            .membership_guard(FhirVersion::R4, || {
                Arc::new(RwLock::new(crate::test_support::spec_registry_r4()))
            })
            .expect("a guard for a principal")
    }

    fn stored_list(subject: Option<&str>) -> StoredResource {
        let mut content = serde_json::json!({
            "resourceType": "List", "id": "l1", "status": "current", "mode": "working"
        });
        if let Some(subject) = subject {
            content["subject"] = serde_json::json!({ "reference": subject });
        }
        StoredResource::new(
            "List",
            "l1",
            helios_persistence::tenant::TenantId::new("t"),
            content,
            FhirVersion::R4,
        )
    }

    #[test]
    fn without_a_principal_no_container_is_judged() {
        let access = ChainAccess::unrestricted();
        let guard = access.membership_guard(FhirVersion::R4, || {
            panic!("the registry is not needed without a principal")
        });
        assert!(guard.is_none());
    }

    #[test]
    fn a_container_type_the_token_cannot_read_or_search_is_refused() {
        let access = ChainAccess::for_principal(Some(&principal("system/Patient.s", None)));
        let guard = membership(&access);
        assert!(matches!(
            guard.admit_type("List"),
            Err(StorageError::Search(SearchError::ChainHopRefused { .. }))
        ));
        assert!(!guard.admit_container(&stored_list(None)));

        let access = ChainAccess::for_principal(Some(&principal("patient/Patient.rs", Some("p1"))));
        assert!(membership(&access).admit_type("List").is_err());
    }

    #[test]
    fn a_read_or_a_search_grant_admits_the_container_type() {
        for scopes in ["system/*.rs", "system/List.r", "user/List.s"] {
            let access = ChainAccess::for_principal(Some(&principal(scopes, None)));
            let guard = membership(&access);
            assert!(guard.admit_type("List").is_ok(), "{scopes}");
            assert!(guard.admit_container(&stored_list(None)), "{scopes}");
            assert_eq!(
                guard.admit_type("Group").is_ok(),
                scopes == "system/*.rs",
                "{scopes}"
            );
        }
    }

    #[test]
    fn a_patient_scope_admits_only_a_container_in_the_compartment() {
        let access = ChainAccess::for_principal(Some(&principal("patient/*.rs", Some("p1"))));
        let guard = membership(&access);
        assert!(guard.admit_type("List").is_ok());
        assert!(guard.admit_container(&stored_list(Some("Patient/p1"))));
        assert!(!guard.admit_container(&stored_list(Some("Patient/p2"))));
        assert!(!guard.admit_container(&stored_list(None)));

        let access =
            ChainAccess::for_principal(Some(&principal("user/List.rs patient/*.rs", Some("p1"))));
        assert!(membership(&access).admit_container(&stored_list(Some("Patient/p2"))));
    }

    #[test]
    fn a_wider_grant_leaves_its_types_unconfined() {
        let access = ChainAccess::for_principal(Some(&principal(
            "user/Practitioner.rs patient/*.rs",
            Some("p1"),
        )));
        let practitioners = judge(&access, "Practitioner").unwrap();
        assert!(practitioners.parameters.is_empty() && practitioners.compartment.is_none());
        assert!(judge(&access, "Observation").unwrap().compartment.is_some());
    }
}
