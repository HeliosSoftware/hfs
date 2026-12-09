//! Authorization for bulk-export file downloads.
//!
//! The [`ExportFileAuth`] trait gates the HFS-served download path
//! (`requiresAccessToken = true`). Pre-signed-URL downloads bypass HFS
//! entirely and never reach this trait.

use async_trait::async_trait;
use helios_auth::{AccessScope, FhirOperation, Principal, SmartScopePolicy};
use helios_persistence::core::ExportFileMetadata;
use helios_persistence::tenant::TenantContext;

/// Error returned when a download is not authorized.
#[derive(Debug, Clone)]
pub enum ExportAuthError {
    /// No authenticated principal was supplied.
    Unauthenticated,
    /// The principal is not permitted to download this file.
    Forbidden(String),
}

impl std::fmt::Display for ExportAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthenticated => write!(f, "authentication required"),
            Self::Forbidden(m) => write!(f, "forbidden: {m}"),
        }
    }
}

impl std::error::Error for ExportAuthError {}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use helios_auth::{LaunchContext, ScopeSet};
    use helios_persistence::core::{ExportFileMetadata, ExportJobId, ExportPartKey};
    use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};

    fn make_principal(subject: &str, scopes: &str) -> Principal {
        Principal {
            subject: subject.to_string(),
            issuer: "test-issuer".to_string(),
            tenant_id: None,
            scopes: ScopeSet::parse(scopes),
            jti: None,
            expires_at: Utc::now() + chrono::Duration::hours(1),
            custom_claims: serde_json::Map::new(),
            ..Default::default()
        }
    }

    fn make_file_meta(resource_type: &str, owner_sub: Option<&str>) -> ExportFileMetadata {
        ExportFileMetadata {
            key: ExportPartKey::output("t1", ExportJobId::new(), resource_type, 0, 1),
            resource_type: resource_type.to_string(),
            file_type: "output".to_string(),
            line_count: 0,
            job_owner_subject: owner_sub.map(str::to_string),
            job_confined_to_patient: None,
        }
    }

    fn make_launched_principal(subject: &str, scopes: &str, patient: &str) -> Principal {
        Principal {
            launch_context: Some(LaunchContext {
                patient: Some(patient.to_string()),
                ..Default::default()
            }),
            ..make_principal(subject, scopes)
        }
    }

    fn make_confined_file_meta(resource_type: &str, patient: &str) -> ExportFileMetadata {
        ExportFileMetadata {
            job_confined_to_patient: Some(patient.to_string()),
            ..make_file_meta(resource_type, Some("owner"))
        }
    }

    async fn download(principal: &Principal, file_meta: &ExportFileMetadata) -> bool {
        BearerScopeAuth
            .authorize_download(
                Some(principal),
                &test_tenant(),
                file_meta.job_owner_subject.as_deref(),
                file_meta,
            )
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn a_patient_scope_downloads_only_a_job_confined_to_its_launch_patient() {
        let confined = make_confined_file_meta("Observation", "pA");
        for scopes in ["patient/*.rs", "patient/Observation.rs"] {
            let same = make_launched_principal("owner", scopes, "pA");
            assert!(download(&same, &confined).await, "{scopes}");
            let another = make_launched_principal("owner", scopes, "pB");
            assert!(!download(&another, &confined).await, "{scopes}");
            let unconfined = make_file_meta("Observation", Some("owner"));
            assert!(!download(&same, &unconfined).await, "{scopes}");
        }
    }

    #[tokio::test]
    async fn a_type_granted_only_by_a_patient_scope_needs_the_job_confined_to_that_patient() {
        let confined = make_confined_file_meta("Observation", "pA");
        let mixed_other = make_launched_principal("owner", "user/Patient.rs patient/*.rs", "pB");
        assert!(!download(&mixed_other, &confined).await);
        let mixed_same = make_launched_principal("owner", "user/Patient.rs patient/*.rs", "pA");
        assert!(download(&mixed_same, &confined).await);
        let unrestricted = make_principal("owner", "user/Observation.rs");
        assert!(download(&unrestricted, &confined).await);
    }

    #[tokio::test]
    async fn a_wildcard_reader_outside_patient_downloads_a_confined_job() {
        let confined = make_confined_file_meta("Observation", "pA");
        let wildcard = make_principal("other", "system/*.rs");
        assert!(download(&wildcard, &confined).await);
    }

    fn test_tenant() -> TenantContext {
        TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access())
    }

    #[tokio::test]
    async fn no_principal_bypasses_auth() {
        let auth = BearerScopeAuth;
        let result = auth
            .authorize_download(
                None,
                &test_tenant(),
                Some("owner"),
                &make_file_meta("Patient", Some("owner")),
            )
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn owner_with_read_scope_passes() {
        let auth = BearerScopeAuth;
        let p = make_principal("owner", "system/Patient.rs");
        let result = auth
            .authorize_download(
                Some(&p),
                &test_tenant(),
                Some("owner"),
                &make_file_meta("Patient", Some("owner")),
            )
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn non_owner_without_wildcard_is_forbidden() {
        let auth = BearerScopeAuth;
        let p = make_principal("other", "system/Patient.rs");
        let result = auth
            .authorize_download(
                Some(&p),
                &test_tenant(),
                Some("owner"),
                &make_file_meta("Patient", Some("owner")),
            )
            .await;
        assert!(matches!(result, Err(ExportAuthError::Forbidden(_))));
    }

    #[tokio::test]
    async fn wildcard_scope_overrides_ownership() {
        let auth = BearerScopeAuth;
        let p = make_principal("other", "system/*.rs");
        let result = auth
            .authorize_download(
                Some(&p),
                &test_tenant(),
                Some("owner"),
                &make_file_meta("Patient", Some("owner")),
            )
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn patient_wildcard_does_not_override_ownership() {
        let auth = BearerScopeAuth;
        let p = make_principal("other", "patient/*.rs");
        let result = auth
            .authorize_download(
                Some(&p),
                &test_tenant(),
                Some("owner"),
                &make_file_meta("Patient", Some("owner")),
            )
            .await;
        assert!(matches!(result, Err(ExportAuthError::Forbidden(_))));
        // The owner of a job confined to its launch patient may still
        // download it.
        let owner = make_launched_principal("owner", "patient/*.rs", "pA");
        let result = auth
            .authorize_download(
                Some(&owner),
                &test_tenant(),
                Some("owner"),
                &make_confined_file_meta("Patient", "pA"),
            )
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn owner_missing_read_scope_is_forbidden() {
        let auth = BearerScopeAuth;
        // No SMART read scope — empty scope string → ScopeSet::empty()
        let p = make_principal("owner", "openid profile");
        let result = auth
            .authorize_download(
                Some(&p),
                &test_tenant(),
                Some("owner"),
                &make_file_meta("Patient", Some("owner")),
            )
            .await;
        assert!(matches!(result, Err(ExportAuthError::Forbidden(_))));
    }
}

/// Authorizes a bulk-export file download.
#[async_trait]
pub trait ExportFileAuth: Send + Sync {
    /// Decides whether `principal` may download the file described by
    /// `file_meta` for a job owned by `job_owner_subject`.
    async fn authorize_download(
        &self,
        principal: Option<&Principal>,
        tenant: &TenantContext,
        job_owner_subject: Option<&str>,
        file_meta: &ExportFileMetadata,
    ) -> Result<(), ExportAuthError>;
}

/// The default [`ExportFileAuth`]: requires the kickoff Bearer token, the
/// job's owner-subject to match (or a wildcard scope outside `patient/`), and
/// a read scope covering the file's resource type. A read granted only by a
/// `patient/` scope covers the file only when the job's kick-off was confined
/// to the token's own launch patient.
#[derive(Debug, Clone, Default)]
pub struct BearerScopeAuth;

#[async_trait]
impl ExportFileAuth for BearerScopeAuth {
    async fn authorize_download(
        &self,
        principal: Option<&Principal>,
        _tenant: &TenantContext,
        job_owner_subject: Option<&str>,
        file_meta: &ExportFileMetadata,
    ) -> Result<(), ExportAuthError> {
        // When auth is disabled there is no principal — no enforcement, as
        // elsewhere in HFS.
        let Some(principal) = principal else {
            return Ok(());
        };

        let confined_to_patient = file_meta.job_confined_to_patient.as_deref();
        if !crate::handlers::bulk_export::owns_job(
            Some(principal),
            job_owner_subject,
            confined_to_patient,
        ) {
            return Err(ExportAuthError::Forbidden(
                "principal does not own this export job".to_string(),
            ));
        }

        match SmartScopePolicy::check(principal, &file_meta.resource_type, FhirOperation::Read) {
            Ok(AccessScope::Unrestricted) => Ok(()),
            Ok(AccessScope::PatientCompartment { patient_id })
                if confined_to_patient == Some(patient_id.as_str()) =>
            {
                Ok(())
            }
            Ok(AccessScope::PatientCompartment { .. }) => Err(ExportAuthError::Forbidden(format!(
                "the patient/ scope that grants read on {} is confined to a launch patient this export job was not started for",
                file_meta.resource_type
            ))),
            Err(_) => Err(ExportAuthError::Forbidden(format!(
                "missing read scope for {}",
                file_meta.resource_type
            ))),
        }
    }
}
