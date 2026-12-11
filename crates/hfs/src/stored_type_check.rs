//! Startup check for resources stored under a type that is not a FHIR
//! resource type (#3106).
//!
//! The FHIR routes refuse such a type before any handler runs, so a resource
//! stored under one cannot be read, searched or deleted through the API. This
//! check tells the operator that a tenant holds some. It only reports: it
//! changes nothing in storage.
//!
//! It runs in its own task, off the startup path, with one grouped count per
//! tenant and no read of any resource body.

use std::sync::Arc;
use std::time::Duration;

use helios_persistence::search::ResourceTypeScope;
use helios_persistence::{ResourceStorage, TenantContext, TenantId, TenantPermissions};

/// Most tenant-and-type lines logged by one check. The rest are summed up in
/// the closing line.
const MAX_REPORTED: usize = 20;

/// Longest stored type quoted in a log line. The value was chosen by whoever
/// wrote the resource.
const MAX_QUOTED_TYPE_CHARS: usize = 64;

/// Longest wait for one tenant's count before the tenant is left unchecked.
const COUNT_TIMEOUT: Duration = Duration::from_secs(60);

/// One tenant's resources of one type that is not a FHIR resource type.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Finding {
    tenant: String,
    resource_type: String,
    count: u64,
}

/// What one check found.
#[derive(Debug, Default)]
struct Report {
    findings: Vec<Finding>,
    /// Tenants whose count failed or timed out.
    unchecked_tenants: usize,
}

/// The stored types that are not resource types, with their counts, largest
/// first and by name within a count.
///
/// `counts` is a tenant's `(resource_type, count)` list as
/// [`ResourceStorage::count_all_types`] returns it. `is_resource_type` is the
/// exact, case-sensitive rule.
fn unknown_stored_types(
    counts: Vec<(String, u64)>,
    is_resource_type: impl Fn(&str) -> bool,
) -> Vec<(String, u64)> {
    let mut unknown: Vec<(String, u64)> = counts
        .into_iter()
        .filter(|(resource_type, count)| *count > 0 && !is_resource_type(resource_type))
        .collect();
    unknown.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    unknown
}

/// The rule a stored type is judged by: the name tables the bulk-submit
/// ingest refuses an output file by (`refused_file_type`), over every FHIR
/// version enabled in this build. A type of an enabled version other than the
/// default one is reachable with the `fhirVersion` MIME parameter, so it is
/// not reported.
fn is_servable_resource_type(resource_type: &str) -> bool {
    ResourceTypeScope::any_enabled().contains(resource_type)
}

/// A stored type as it is logged: cut to [`MAX_QUOTED_TYPE_CHARS`], quoted,
/// with control characters and quotes escaped.
fn quoted_type(resource_type: &str) -> String {
    let mut cut: String = resource_type.chars().take(MAX_QUOTED_TYPE_CHARS).collect();
    if cut.len() < resource_type.len() {
        cut.push('…');
    }
    format!("{cut:?}")
}

/// The registered tenants plus the default tenant. Read-only: it registers
/// nothing.
async fn tenants_to_check<S>(storage: &S, default_tenant: &str) -> Vec<String>
where
    S: ResourceStorage + ?Sized,
{
    let mut ids: Vec<String> = if storage.supports_tenant_registry() {
        match storage.list_tenants().await {
            Ok(records) => records.into_iter().map(|record| record.id).collect(),
            Err(e) => {
                tracing::debug!(
                    "Stored resource type check could not list tenants; checking the default tenant only: {e}"
                );
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    if !ids.iter().any(|id| id == default_tenant) {
        ids.push(default_tenant.to_string());
    }
    ids
}

/// Reads each tenant's per-type counts once and keeps the types that are not
/// resource types.
async fn collect<S>(storage: &S, default_tenant: &str) -> Report
where
    S: ResourceStorage + ?Sized,
{
    let mut report = Report::default();
    for tenant in tenants_to_check(storage, default_tenant).await {
        let context = TenantContext::new(
            TenantId::new(tenant.clone()),
            TenantPermissions::full_access(),
        );
        match tokio::time::timeout(COUNT_TIMEOUT, storage.count_all_types(&context)).await {
            Ok(Ok(counts)) => {
                for (resource_type, count) in
                    unknown_stored_types(counts, is_servable_resource_type)
                {
                    report.findings.push(Finding {
                        tenant: tenant.clone(),
                        resource_type,
                        count,
                    });
                }
            }
            Ok(Err(e)) => {
                report.unchecked_tenants += 1;
                tracing::debug!(tenant = %tenant, "Stored resource type check could not count this tenant: {e}");
            }
            Err(_elapsed) => {
                report.unchecked_tenants += 1;
                tracing::debug!(
                    tenant = %tenant,
                    waited_secs = COUNT_TIMEOUT.as_secs(),
                    "Stored resource type check gave up counting this tenant"
                );
            }
        }
    }
    report
}

/// The findings that get a line of their own, and how many do not.
fn listed(findings: &[Finding]) -> (&[Finding], usize) {
    let shown = findings.len().min(MAX_REPORTED);
    (&findings[..shown], findings.len() - shown)
}

/// Logs a report: one `WARN` per tenant and type up to [`MAX_REPORTED`], then
/// one closing `WARN` with the totals.
fn log_report(report: &Report) {
    if report.unchecked_tenants > 0 {
        tracing::warn!(
            tenants = report.unchecked_tenants,
            "Stored resource types could not be checked for some tenants; the server runs normally"
        );
    }
    if report.findings.is_empty() {
        return;
    }
    let (shown, not_listed) = listed(&report.findings);
    for finding in shown {
        tracing::warn!(
            tenant = %finding.tenant,
            resource_type = %quoted_type(&finding.resource_type),
            count = finding.count,
            "Resources are stored under a type that is not a FHIR resource type"
        );
    }
    let resources = report
        .findings
        .iter()
        .fold(0u64, |sum, finding| sum.saturating_add(finding.count));
    tracing::warn!(
        tenant_and_type_pairs = report.findings.len(),
        not_listed,
        resources,
        "Resources stored under a type that is not a FHIR resource type are not reachable \
         through the FHIR API: it refuses the type, so they cannot be read, searched or deleted \
         there. They stay in storage until they are removed in the database itself (#3106)"
    );
}

/// Starts the check in its own task. Nothing it does can delay or fail
/// startup: a backend without per-type counts is skipped, and a failed or
/// slow count is logged and leaves that tenant unchecked.
pub(crate) fn spawn<S>(storage: Arc<S>, default_tenant: String)
where
    S: ResourceStorage + ?Sized + 'static,
{
    tokio::spawn(async move {
        helios_observability::background::guard("stored_type_check", async {
            if !storage.supports_type_counts() {
                tracing::debug!(
                    backend = storage.backend_name(),
                    "Stored resource types are not checked: this backend has no per-type counts"
                );
                return;
            }
            log_report(&collect(&*storage, &default_tenant).await);
        })
        .await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(pairs: &[(&str, u64)]) -> Vec<(String, u64)> {
        pairs
            .iter()
            .map(|(resource_type, count)| (resource_type.to_string(), *count))
            .collect()
    }

    fn only_patient_and_observation(resource_type: &str) -> bool {
        matches!(resource_type, "Patient" | "Observation")
    }

    #[test]
    fn known_types_are_not_reported() {
        assert_eq!(
            unknown_stored_types(
                counts(&[("Patient", 3), ("Observation", 1)]),
                only_patient_and_observation
            ),
            vec![]
        );
        assert_eq!(
            unknown_stored_types(Vec::new(), only_patient_and_observation),
            vec![]
        );
    }

    #[test]
    fn unknown_types_are_reported_with_their_counts_largest_first() {
        assert_eq!(
            unknown_stored_types(
                counts(&[
                    ("Patient", 9),
                    ("Zeta", 2),
                    ("../../etc", 7),
                    ("Alpha", 2),
                    ("Observation", 1),
                ]),
                only_patient_and_observation
            ),
            counts(&[("../../etc", 7), ("Alpha", 2), ("Zeta", 2)])
        );
    }

    #[test]
    fn the_rule_is_exact_and_case_sensitive() {
        assert_eq!(
            unknown_stored_types(
                counts(&[("patient", 1), ("PATIENT", 1), ("Patient ", 1), ("", 1)]),
                only_patient_and_observation
            ),
            counts(&[("", 1), ("PATIENT", 1), ("Patient ", 1), ("patient", 1)])
        );
    }

    #[test]
    fn a_type_with_no_resources_is_not_reported() {
        assert_eq!(
            unknown_stored_types(counts(&[("Bogus", 0)]), only_patient_and_observation),
            vec![]
        );
    }

    /// The warning and the bulk-submit refusal read the same name tables.
    #[test]
    fn the_rule_follows_the_resource_types_of_the_enabled_versions() {
        let version = helios_fhir::FhirVersion::default_enabled();
        for resource_type in ["Patient", "Observation", "Bundle", "SearchParameter"] {
            assert!(
                ResourceTypeScope::version(version).contains(resource_type),
                "{resource_type}"
            );
            assert!(is_servable_resource_type(resource_type), "{resource_type}");
        }
        for resource_type in ["Bogus", "patient", "<script>", ""] {
            assert!(
                !is_servable_resource_type(resource_type),
                "{resource_type:?}"
            );
        }
    }

    #[test]
    fn a_logged_type_is_cut_and_escaped() {
        assert_eq!(quoted_type("Bogus"), "\"Bogus\"");
        assert_eq!(quoted_type("a\nb\"c"), "\"a\\nb\\\"c\"");
        let long = "x".repeat(MAX_QUOTED_TYPE_CHARS + 10);
        assert_eq!(
            quoted_type(&long),
            format!("\"{}…\"", "x".repeat(MAX_QUOTED_TYPE_CHARS))
        );
        let exact = "x".repeat(MAX_QUOTED_TYPE_CHARS);
        assert_eq!(quoted_type(&exact), format!("\"{exact}\""));
    }

    #[test]
    fn only_the_first_findings_get_a_line_of_their_own() {
        let findings = |n: usize| -> Vec<Finding> {
            (0..n)
                .map(|i| Finding {
                    tenant: "acme".to_string(),
                    resource_type: format!("Bogus{i}"),
                    count: 1,
                })
                .collect()
        };

        let few = findings(3);
        assert_eq!(listed(&few), (&few[..], 0));

        let exact = findings(MAX_REPORTED);
        assert_eq!(listed(&exact), (&exact[..], 0));

        let many = findings(MAX_REPORTED + 7);
        assert_eq!(listed(&many), (&many[..MAX_REPORTED], 7));
    }

    #[cfg(feature = "sqlite")]
    mod sqlite {
        use super::*;
        use helios_fhir::FhirVersion;
        use helios_persistence::backends::sqlite::SqliteBackend;
        use serde_json::json;

        fn tenant(id: &str) -> TenantContext {
            TenantContext::new(TenantId::new(id), TenantPermissions::full_access())
        }

        async fn store(backend: &SqliteBackend, tenant_id: &str, resource_type: &str) {
            backend
                .create(
                    &tenant(tenant_id),
                    resource_type,
                    json!({}),
                    FhirVersion::default_enabled(),
                )
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn each_tenant_is_counted_and_only_unknown_types_are_kept() {
            let backend = SqliteBackend::in_memory().unwrap();
            backend.init_schema().unwrap();
            backend.register_tenant("acme", None).await.unwrap();

            store(&backend, "acme", "Patient").await;
            store(&backend, "acme", "Bogus").await;
            store(&backend, "acme", "Bogus").await;
            store(&backend, "default", "Observation").await;
            store(&backend, "default", "patient").await;
            // Not a registered tenant and not the default one: not enumerated.
            store(&backend, "unregistered", "Bogus").await;

            let mut report = collect(&backend, "default").await;
            report.findings.sort_by(|a, b| {
                a.tenant
                    .cmp(&b.tenant)
                    .then(a.resource_type.cmp(&b.resource_type))
            });

            assert_eq!(report.unchecked_tenants, 0);
            assert_eq!(
                report.findings,
                vec![
                    Finding {
                        tenant: "acme".to_string(),
                        resource_type: "Bogus".to_string(),
                        count: 2,
                    },
                    Finding {
                        tenant: "default".to_string(),
                        resource_type: "patient".to_string(),
                        count: 1,
                    },
                ]
            );
        }

        #[tokio::test]
        async fn a_store_of_resource_types_only_reports_nothing() {
            let backend = SqliteBackend::in_memory().unwrap();
            backend.init_schema().unwrap();
            store(&backend, "default", "Patient").await;

            let report = collect(&backend, "default").await;
            assert!(report.findings.is_empty(), "{:?}", report.findings);
            assert_eq!(report.unchecked_tenants, 0);
        }
    }
}
