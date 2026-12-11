//! Scope checks for the SQL-on-FHIR operations.
//!
//! `$sql-run` and `$sql-export` are mounted at the system level, so the
//! authorization middleware cannot name the resource types a request reads:
//! they are whatever the resolved subject names — a ViewDefinition's
//! `resource`, the `resource` of every leaf ViewDefinition in a Library's
//! dependency graph, and `ValueSet` or `ConceptMap` for each of its
//! terminology dependencies. Each of those types needs the same Search grant
//! a plain search on it would, judged by [`SmartScopePolicy`] exactly as the
//! middleware judges `GET /{type}`. A grant that rests on a `patient/` scope
//! is refused: a view cannot be confined to the launch patient's compartment.
//!
//! The `patient` and `group` parameters read too: the runner fetches each
//! named Patient or Group, and a Group's rows tell which patients it holds.
//! So a run that names a `patient` also needs the grant on `Patient`, and one
//! that names a `group` needs it on `Group` and on `Patient`
//! ([`compartment_filter_types`], #3482). They are checked with the subject's
//! types, before any of those resources is read.
//!
//! Which of the two a terminology dependency is, is only known once it is
//! resolved, from the persisted table or from the terminology server. So a
//! token that may search neither is refused before either is consulted
//! ([`check_terminology_reachable`]), and the resolved kind is checked with
//! the rest of the plan ([`plan_resource_types`]).
//!
//! A view's paths can also read other types: FHIRPath `resolve()` follows a
//! reference to whatever resource it names, and a runner that dereferences
//! references from storage reads that resource. The types reached that way
//! are known only as the rows are scanned, so they are not checked up front.
//! The run carries a [`ResolveGrant`] instead ([`resolve_grant`]), and a
//! reference to a type the token could not read directly stays unresolved.

use std::borrow::Cow;

use helios_audit::{AuditAction, AuditEventBuilder};
use helios_auth::scope::{ResourceTypeSpec, ScopeContext, SmartPermissions};
use helios_auth::{AccessScope, FhirOperation, Principal, SmartScopePolicy};
use helios_persistence::core::sof_runner::ResolveGrant;
use helios_persistence::tenant::TenantContext;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::graph::{DependencyOrigin, GraphPlan, PlanNode};
use super::peek::PeekAuditDetails;
use super::subject::{ResolvedSubject, SubjectSource};
use crate::audit::AttributeToPrincipal;
use crate::error::RestError;
use crate::export::controller::{ExportTask, ExportWork};
use crate::state::AppState;

/// The resource type a ViewDefinition reads, when it names one.
pub(super) fn view_resource_type(view: &Value) -> Option<&str> {
    view.get("resource").and_then(|v| v.as_str())
}

/// The resource type of every node a resolved plan reads: the `resource` of
/// a leaf ViewDefinition, and `ValueSet` or `ConceptMap` for a terminology
/// dependency.
pub(super) fn plan_resource_types(plan: &GraphPlan) -> impl Iterator<Item = &str> {
    plan.nodes.iter().filter_map(|node| match node {
        PlanNode::Leaf { view, .. } => view_resource_type(view),
        PlanNode::Terminology { relation, .. } => Some(relation.kind.as_str()),
        PlanNode::SqlView { .. } => None,
    })
}

/// The resource types the `patient` and `group` filters of a run read:
/// `Patient` when a patient is named, `Group` and `Patient` (its members)
/// when a group is named, none when neither is.
pub(super) fn compartment_filter_types(
    patient: &[String],
    group: &[String],
) -> &'static [&'static str] {
    match (patient.is_empty(), group.is_empty()) {
        (_, false) => &["Group", "Patient"],
        (false, true) => &["Patient"],
        (true, true) => &[],
    }
}

impl ExportTask {
    /// The resource types this job reads, sorted and without repeats: those
    /// of its subjects ([`ExportWork::read_resource_types`]) and those of its
    /// `patient` and `group` filters ([`compartment_filter_types`]).
    pub(crate) fn read_resource_types(&self) -> Vec<String> {
        let mut types = self.work.read_resource_types();
        types.extend(
            compartment_filter_types(&self.filters.patient, &self.filters.group)
                .iter()
                .copied()
                .map(str::to_string),
        );
        types.sort_unstable();
        types.dedup();
        types
    }
}

impl ExportWork {
    /// The resource types this job's subjects read, sorted and without
    /// repeats: the `resource` of every ViewDefinition subject, and what
    /// [`plan_resource_types`] names for every Library subject's plan.
    pub(crate) fn read_resource_types(&self) -> Vec<String> {
        let mut types: Vec<String> = self
            .views
            .iter()
            .filter_map(|named| view_resource_type(&named.view))
            .chain(
                self.queries
                    .iter()
                    .flat_map(|query| plan_resource_types(&query.plan)),
            )
            .map(str::to_string)
            .collect();
        types.sort_unstable();
        types.dedup();
        types
    }
}

/// Requires, of whoever reads the output of a finished `$sql-export` job,
/// the grant its kick-off required: an unrestricted Search grant on every
/// resource type in `read_types`, the types the job's subjects and its
/// `patient` and `group` filters read. A job
/// that recorded no types (`None`) is readable only with a wildcard-type
/// Search scope outside `patient/`. With authentication disabled there is no
/// principal and nothing to check.
pub(super) fn check_job_output_scopes(
    principal: Option<&Principal>,
    read_types: Option<&[String]>,
) -> Result<(), RestError> {
    let Some(principal) = principal else {
        return Ok(());
    };
    let Some(read_types) = read_types else {
        let reads_every_type = principal.scopes.scopes().iter().any(|s| {
            s.resource_type == ResourceTypeSpec::Wildcard
                && s.context != ScopeContext::Patient
                && s.permissions.contains(SmartPermissions::SEARCH)
        });
        return if reads_every_type {
            Ok(())
        } else {
            Err(RestError::Forbidden {
                message: "this $sql-export job did not record the resource types it read; \
                          its output needs a wildcard-type search scope outside patient/"
                    .to_string(),
            })
        };
    };
    check_read_scopes(
        Some(principal),
        "$sql-export",
        read_types.iter().map(String::as_str),
    )
}

/// The resource types a terminology dependency may turn out to be.
const TERMINOLOGY_TYPES: [&str; 2] = ["ValueSet", "ConceptMap"];

/// Refuses, before terminology dependency `url` is resolved, a token that
/// could not read it whichever kind it turns out to be: one with no
/// unrestricted Search grant on `ValueSet` nor on `ConceptMap`. Neither the
/// persisted table nor the terminology server is consulted for such a token.
/// With authentication disabled there is no principal and nothing to check.
pub(super) fn check_terminology_reachable(
    principal: Option<&Principal>,
    operation: &str,
    url: &str,
) -> Result<(), RestError> {
    let Some(principal) = principal else {
        return Ok(());
    };
    let granted = TERMINOLOGY_TYPES.iter().any(|resource_type| {
        matches!(
            SmartScopePolicy::check(principal, resource_type, FhirOperation::Search),
            Ok(AccessScope::Unrestricted)
        )
    });
    if granted {
        Ok(())
    } else {
        Err(RestError::Forbidden {
            message: format!(
                "{operation} depends on '{url}', which is not a stored ViewDefinition or Library. \
                 Resolving it as a ValueSet or ConceptMap needs an unrestricted search grant on \
                 one of the two, and this token has neither"
            ),
        })
    }
}

/// The resource types a run for `principal` may read through FHIRPath
/// `resolve()`: those the token holds an unrestricted Read or Search grant
/// on, which are the types it could fetch directly. A type granted only by a
/// `patient/` scope is not among them: the runner cannot confine a
/// dereferenced resource to the launch patient's compartment. With
/// authentication disabled there is no principal and no restriction.
pub(super) fn resolve_grant(principal: Option<&Principal>) -> Option<ResolveGrant> {
    let principal = principal?.clone();
    Some(ResolveGrant::new(move |resource_type| {
        [FhirOperation::Read, FhirOperation::Search]
            .into_iter()
            .any(|operation| {
                matches!(
                    SmartScopePolicy::check(&principal, resource_type, operation),
                    Ok(AccessScope::Unrestricted)
                )
            })
    }))
}

/// The subject an audit event names, and where its definition came from.
#[derive(Clone, Copy)]
pub(super) struct AuditedSubject<'a> {
    /// The definition that ran.
    pub(super) resource: &'a Value,
    /// How the caller supplied it.
    pub(super) source: SubjectSource,
    /// The stored version that was read, when there is one.
    pub(super) version_id: Option<&'a str>,
}

impl<'a> AuditedSubject<'a> {
    /// A subject the request itself carried.
    pub(super) fn inline(resource: &'a Value) -> Self {
        Self {
            resource,
            source: SubjectSource::Inline,
            version_id: None,
        }
    }
}

impl<'a> From<&'a ResolvedSubject> for AuditedSubject<'a> {
    fn from(subject: &'a ResolvedSubject) -> Self {
        Self {
            resource: &subject.resource,
            source: subject.source,
            version_id: subject.version_id.as_deref(),
        }
    }
}

/// [`check_read_scopes`] for `subject`, with the decision recorded as an
/// `AuditEvent` when an audit sink is configured: outcome `0` naming every
/// resource type the operation reads, or `8` for a refusal.
///
/// The `subject` detail is the name the definition gives itself, which for an
/// inline subject is whatever the request claims. So the event also carries
/// `subject-source` (`inline`, `canonical` or `reference`), and identifies
/// the definition that ran: `subject-version`, the
/// `{type}/{id}/_history/{versionId}` read from storage, or `subject-digest`,
/// the SHA-256 of an inline subject.
///
/// A Library subject runs the ViewDefinitions and Libraries it depends on,
/// and a dependency storage does not have may come from the request's inline
/// `context`. So each of `dependencies` is identified the same way:
/// `dependency-version` for a stored one, `dependency-digest` for one taken
/// from `context`. An event with no `dependency-digest` ran stored
/// dependencies only. At most [`MAX_AUDIT_DEPENDENCIES`] are listed, those
/// from `context` first, and `dependencies-omitted` counts the rest.
///
/// Neither middleware records these operations. The authorization middleware
/// leaves them to their handler, and the audit middleware leaves every `POST`
/// without a resource type to the batch handler. So this event is their only
/// trace in the audit trail.
#[allow(clippy::too_many_arguments)]
pub(super) async fn authorize_reads<'a, S>(
    state: &AppState<S>,
    tenant: &TenantContext,
    principal: Option<&Principal>,
    operation: &str,
    subject: AuditedSubject<'_>,
    dependencies: &[DependencyOrigin],
    resource_types: impl IntoIterator<Item = &'a str>,
    peek: Option<&PeekAuditDetails>,
) -> Result<(), RestError>
where
    S: helios_persistence::core::ResourceStorage,
{
    let mut types: Vec<&str> = resource_types.into_iter().collect();
    types.sort_unstable();
    types.dedup();
    let decision = check_read_scopes(principal, operation, types.iter().copied());
    let Some(sink) = state.audit_sink() else {
        return decision;
    };
    // The types and the subject's name come from the request body, an inline
    // subject's included, and are recorded for a refused caller too. So each is
    // capped: one request cannot write an event the size of its body.
    let types: Vec<Cow<'_, str>> = types.into_iter().map(audit_label).collect();
    let reads = if types.is_empty() {
        "no resource type".to_string()
    } else {
        types.join(", ")
    };
    let (outcome, verdict) = match &decision {
        Ok(()) => ("0", "Granted"),
        Err(_) => ("8", "Forbidden"),
    };
    let mut event = AuditEventBuilder::new(state.audit_source_observer())
        .action(AuditAction::Execute)
        .outcome(outcome)
        .outcome_desc(format!("{verdict}: {operation} reading {reads}"))
        .tenant(tenant.tenant_id().as_str())
        .detail("audit-operation", operation.trim_start_matches('$'));
    for resource_type in &types {
        event = event.detail("resource-type", resource_type.as_ref());
    }
    if let Some(label) = subject_label(subject.resource) {
        event = event.detail("subject", audit_label(&label));
    }
    event = event.detail("subject-source", subject.source.as_str());
    let identity = match subject.source {
        SubjectSource::Inline => Some(("subject-digest", definition_digest(subject.resource))),
        SubjectSource::Canonical | SubjectSource::Reference => {
            stored_version(subject.resource, subject.version_id)
                .map(|version| ("subject-version", version))
        }
    };
    if let Some((name, value)) = identity {
        event = event.detail(name, value);
    }
    let (listed, omitted) = dependency_details(dependencies);
    for (name, value) in listed {
        event = event.detail(name, audit_label(value));
    }
    if omitted > 0 {
        event = event.detail("dependencies-omitted", omitted.to_string());
    }
    if let Some(peek) = peek {
        event = event
            .detail("peek-requested", "true")
            .detail("peek-basis-requested", peek.basis_requested)
            .detail("peek-wait", peek.wait_secs.to_string());
        if let Some(patients) = peek.patients_requested {
            event = event.detail("peek-patients-requested", patients.to_string());
        }
    }
    if let Some(principal) = principal {
        event = event.principal(principal);
    }
    sink.record(event.build()).await;
    if decision.is_err() {
        crate::audit::note_handler_denial_recorded();
    }
    decision
}

/// The most characters of a caller-supplied value an audit event records.
/// Longer than any resource type name and than a canonical in practical use.
const MAX_AUDIT_LABEL_CHARS: usize = 256;

/// `value` as an audit event records it: whole when it fits in
/// [`MAX_AUDIT_LABEL_CHARS`], else its first characters and an ellipsis.
fn audit_label(value: &str) -> Cow<'_, str> {
    match value.char_indices().nth(MAX_AUDIT_LABEL_CHARS) {
        None => Cow::Borrowed(value),
        Some((end, _)) => Cow::Owned(format!("{}…", &value[..end])),
    }
}

/// How an audit event names a subject: its canonical `url`, else
/// `{resourceType}/{id}`; `None` for an inline subject with neither.
fn subject_label(subject: &Value) -> Option<String> {
    if let Some(url) = subject.get("url").and_then(Value::as_str) {
        return Some(url.to_string());
    }
    let resource_type = subject.get("resourceType")?.as_str()?;
    let id = subject.get("id")?.as_str()?;
    Some(format!("{resource_type}/{id}"))
}

/// The most dependencies an audit event identifies. A plan holds at most
/// `sof_sqlquery_max_vds` of them (16 by default), which an operator may
/// raise; the event stays bounded whatever that is set to.
const MAX_AUDIT_DEPENDENCIES: usize = 64;

/// The detail an audit event records for each of `dependencies`, and how
/// many were left out past [`MAX_AUDIT_DEPENDENCIES`]. Those taken from the
/// request's `context` come first, so the cap never hides one. A stored
/// dependency with no known version has no detail.
fn dependency_details(dependencies: &[DependencyOrigin]) -> (Vec<(&'static str, &str)>, usize) {
    let digests = dependencies.iter().filter_map(|origin| match origin {
        DependencyOrigin::Context { digest } => Some(("dependency-digest", digest.as_str())),
        DependencyOrigin::Stored { .. } => None,
    });
    let versions = dependencies.iter().filter_map(|origin| match origin {
        DependencyOrigin::Stored { version } => {
            version.as_deref().map(|v| ("dependency-version", v))
        }
        DependencyOrigin::Context { .. } => None,
    });
    let mut details: Vec<_> = digests.chain(versions).collect();
    let omitted = details.len().saturating_sub(MAX_AUDIT_DEPENDENCIES);
    details.truncate(MAX_AUDIT_DEPENDENCIES);
    (details, omitted)
}

/// The stored version `resource` was read as, in the form
/// `{resourceType}/{id}/_history/{versionId}`; `None` when the backend
/// reported no version or the resource lacks a type or an id.
pub(super) fn stored_version(resource: &Value, version_id: Option<&str>) -> Option<String> {
    let version_id = version_id?;
    let resource_type = resource.get("resourceType")?.as_str()?;
    let id = resource.get("id")?.as_str()?;
    Some(format!("{resource_type}/{id}/_history/{version_id}"))
}

/// `sha256:` and the lowercase hex SHA-256 of `definition` as the server
/// serializes it: compact JSON, with no whitespace between tokens.
pub(super) fn definition_digest(definition: &Value) -> String {
    let digest = Sha256::digest(definition.to_string());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("sha256:{hex}")
}

/// Requires an unrestricted Search grant on every resource type `operation`
/// reads. With authentication disabled there is no principal and nothing to
/// check.
pub(super) fn check_read_scopes<'a>(
    principal: Option<&Principal>,
    operation: &str,
    resource_types: impl IntoIterator<Item = &'a str>,
) -> Result<(), RestError> {
    let Some(principal) = principal else {
        return Ok(());
    };
    for resource_type in resource_types {
        match SmartScopePolicy::check(principal, resource_type, FhirOperation::Search) {
            Ok(AccessScope::Unrestricted) => {}
            Ok(AccessScope::PatientCompartment { .. }) => {
                return Err(RestError::Forbidden {
                    message: format!(
                        "{operation} reads {resource_type}, which this token is granted only by a \
                         patient/ scope; a view cannot be confined to the launch patient's \
                         compartment"
                    ),
                });
            }
            Err(error) => {
                return Err(RestError::Forbidden {
                    message: format!("{operation} reads {resource_type}: {error}"),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use helios_auth::ScopeSet;
    use helios_sof::sqlquery::{TerminologyKind, TerminologyRelation};
    use serde_json::json;

    fn principal(scopes: &str) -> Principal {
        Principal {
            subject: "sub".to_string(),
            issuer: "https://idp.example.com".to_string(),
            scopes: ScopeSet::parse(scopes),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            ..Default::default()
        }
    }

    #[test]
    fn job_output_needs_the_grant_the_kick_off_needed() {
        let types = vec!["Observation".to_string(), "Patient".to_string()];
        let types = Some(types.as_slice());
        assert!(check_job_output_scopes(None, types).is_ok());
        assert!(check_job_output_scopes(None, None).is_ok());
        for scopes in ["user/Observation.rs user/Patient.rs", "system/*.rs"] {
            assert!(
                check_job_output_scopes(Some(&principal(scopes)), types).is_ok(),
                "{scopes}"
            );
        }
        for scopes in [
            "user/Patient.rs",
            "user/Observation.rs",
            "patient/*.rs",
            "user/Observation.c user/Patient.rs",
            "openid",
        ] {
            let err = check_job_output_scopes(Some(&principal(scopes)), types).unwrap_err();
            assert!(matches!(err, RestError::Forbidden { .. }), "{scopes}");
        }
    }

    #[test]
    fn job_output_without_recorded_types_needs_a_wildcard_search_scope() {
        for scopes in ["user/*.rs", "system/*.s"] {
            assert!(
                check_job_output_scopes(Some(&principal(scopes)), None).is_ok(),
                "{scopes}"
            );
        }
        for scopes in ["user/Observation.rs", "patient/*.rs", "user/*.c", "openid"] {
            assert!(
                check_job_output_scopes(Some(&principal(scopes)), None).is_err(),
                "{scopes}"
            );
        }
    }

    #[test]
    fn an_export_job_reads_the_types_of_its_views() {
        let work = ExportWork {
            views: vec![
                crate::export::controller::NamedView {
                    name: "b".to_string(),
                    view: json!({"resourceType": "ViewDefinition", "resource": "Patient"}),
                },
                crate::export::controller::NamedView {
                    name: "a".to_string(),
                    view: json!({"resourceType": "ViewDefinition", "resource": "Observation"}),
                },
                crate::export::controller::NamedView {
                    name: "c".to_string(),
                    view: json!({"resourceType": "ViewDefinition", "resource": "Patient"}),
                },
            ],
            ..Default::default()
        };
        assert_eq!(work.read_resource_types(), ["Observation", "Patient"]);
    }

    #[test]
    fn a_patient_filter_reads_patient_and_a_group_filter_reads_both() {
        let none: Vec<String> = Vec::new();
        let patient = vec!["Patient/p1".to_string()];
        let group = vec!["Group/g1".to_string()];
        assert!(compartment_filter_types(&none, &none).is_empty());
        assert_eq!(compartment_filter_types(&patient, &none), ["Patient"]);
        assert_eq!(
            compartment_filter_types(&none, &group),
            ["Group", "Patient"]
        );
        assert_eq!(
            compartment_filter_types(&patient, &group),
            ["Group", "Patient"]
        );
    }

    #[test]
    fn a_run_filtered_by_patient_or_group_needs_a_grant_on_them() {
        let patient = vec!["Patient/p1".to_string()];
        let group = vec!["Group/g1".to_string()];
        let none: Vec<String> = Vec::new();
        let reads = |patient: &[String], group: &[String]| -> Vec<&'static str> {
            std::iter::once("Observation")
                .chain(compartment_filter_types(patient, group).iter().copied())
                .collect()
        };
        let allowed = |scopes: &str, types: Vec<&'static str>| {
            check_read_scopes(Some(&principal(scopes)), "$sql-run", types).is_ok()
        };

        assert!(allowed("user/Observation.rs", reads(&none, &none)));
        assert!(!allowed("user/Observation.rs", reads(&patient, &none)));
        assert!(!allowed("user/Observation.rs", reads(&none, &group)));
        assert!(allowed(
            "user/Observation.rs user/Patient.rs",
            reads(&patient, &none)
        ));
        assert!(!allowed(
            "user/Observation.rs patient/Patient.rs",
            reads(&patient, &none)
        ));
        assert!(!allowed(
            "user/Observation.rs user/Group.rs",
            reads(&none, &group)
        ));
        assert!(!allowed(
            "user/Observation.rs user/Patient.rs",
            reads(&none, &group)
        ));
        assert!(allowed(
            "user/Observation.rs user/Group.rs user/Patient.rs",
            reads(&none, &group)
        ));
        assert!(allowed("system/*.rs", reads(&patient, &group)));
        assert!(check_read_scopes(None, "$sql-run", reads(&patient, &group)).is_ok());
    }

    #[test]
    fn an_export_job_reads_the_types_of_its_filters() {
        let task = |patient: &[&str], group: &[&str]| ExportTask {
            work: ExportWork {
                views: vec![crate::export::controller::NamedView {
                    name: "a".to_string(),
                    view: json!({"resourceType": "ViewDefinition", "resource": "Observation"}),
                }],
                ..Default::default()
            },
            tenant: helios_persistence::tenant::TenantContext::new(
                helios_persistence::tenant::TenantId::new("default"),
                helios_persistence::tenant::TenantPermissions::full_access(),
            ),
            filters: helios_persistence::core::sof_runner::ViewFilters {
                patient: patient.iter().map(|s| s.to_string()).collect(),
                group: group.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            },
            format: "ndjson".to_string(),
            header: true,
            client_tracking_id: None,
            owner_subject: None,
        };
        assert_eq!(task(&[], &[]).read_resource_types(), ["Observation"]);
        assert_eq!(
            task(&["Patient/p1"], &[]).read_resource_types(),
            ["Observation", "Patient"]
        );
        assert_eq!(
            task(&[], &["Group/g1"]).read_resource_types(),
            ["Group", "Observation", "Patient"]
        );
    }

    #[test]
    fn no_principal_is_allowed() {
        assert!(check_read_scopes(None, "$sql-run", ["Observation"]).is_ok());
    }

    #[test]
    fn a_matching_user_scope_is_allowed() {
        let p = principal("user/Observation.rs");
        assert!(check_read_scopes(Some(&p), "$sql-run", ["Observation"]).is_ok());
    }

    #[test]
    fn a_wildcard_scope_covers_every_type() {
        let p = principal("system/*.rs");
        assert!(check_read_scopes(Some(&p), "$sql-run", ["Observation", "Patient"]).is_ok());
    }

    #[test]
    fn an_unrelated_scope_is_refused() {
        let p = principal("user/Appointment.rs");
        let err = check_read_scopes(Some(&p), "$sql-run", ["Observation"]).unwrap_err();
        assert!(
            matches!(err, RestError::Forbidden { ref message } if message.contains("Observation"))
        );
    }

    #[test]
    fn no_resource_scope_is_refused() {
        let p = principal("openid");
        assert!(check_read_scopes(Some(&p), "$sql-run", ["Observation"]).is_err());
    }

    #[test]
    fn a_patient_scope_alone_is_refused() {
        let p = principal("patient/*.rs");
        let err = check_read_scopes(Some(&p), "$sql-run", ["Observation"]).unwrap_err();
        assert!(matches!(err, RestError::Forbidden { .. }));
    }

    #[test]
    fn one_ungranted_type_refuses_the_whole_set() {
        let p = principal("user/Observation.rs");
        assert!(check_read_scopes(Some(&p), "$sql-run", ["Observation", "Patient"]).is_err());
    }

    #[test]
    fn no_principal_resolves_without_a_grant() {
        assert!(resolve_grant(None).is_none());
    }

    #[test]
    fn a_token_resolves_only_the_types_it_may_read_directly() {
        let p = principal("user/Observation.rs");
        let grant = resolve_grant(Some(&p)).expect("a principal is always restricted");
        assert!(grant.permits("Observation"));
        assert!(!grant.permits("Patient"));
        assert!(!grant.permits("Practitioner"));
    }

    #[test]
    fn a_read_or_a_search_grant_resolves_a_type() {
        for scopes in ["user/Patient.r", "user/Patient.s", "system/Patient.rs"] {
            let p = principal(scopes);
            let grant = resolve_grant(Some(&p)).unwrap();
            assert!(grant.permits("Patient"), "{scopes}");
            assert!(!grant.permits("Encounter"), "{scopes}");
        }
    }

    #[test]
    fn a_wildcard_scope_resolves_every_type() {
        let p = principal("system/*.rs");
        let grant = resolve_grant(Some(&p)).unwrap();
        assert!(grant.permits("Patient"));
        assert!(grant.permits("Practitioner"));
    }

    #[test]
    fn a_patient_scope_or_a_write_scope_resolves_nothing() {
        for scopes in [
            "openid",
            "patient/*.rs",
            "patient/Patient.rs",
            "user/Patient.cud",
        ] {
            let p = principal(scopes);
            let grant = resolve_grant(Some(&p)).unwrap();
            assert!(!grant.permits("Patient"), "{scopes}");
        }
    }

    fn plan(nodes: Vec<PlanNode>) -> GraphPlan {
        GraphPlan {
            nodes,
            dependencies: Vec::new(),
            subject_edges: Vec::new(),
        }
    }

    fn terminology_node(kind: TerminologyKind) -> PlanNode {
        PlanNode::Terminology {
            internal_name: "t0".to_string(),
            relation: TerminologyRelation {
                kind,
                rows: Vec::new(),
            },
            name: "http://example.org/terminology".to_string(),
        }
    }

    #[test]
    fn a_terminology_dependency_reads_its_kind() {
        let p = plan(vec![
            PlanNode::Leaf {
                internal_name: "v0".to_string(),
                view: json!({"resourceType": "ViewDefinition", "resource": "Patient"}),
            },
            terminology_node(TerminologyKind::ValueSet),
            terminology_node(TerminologyKind::ConceptMap),
        ]);
        assert_eq!(
            plan_resource_types(&p).collect::<Vec<_>>(),
            ["Patient", "ValueSet", "ConceptMap"]
        );
    }

    #[test]
    fn a_plan_of_terminology_alone_still_needs_a_grant() {
        let p = plan(vec![terminology_node(TerminologyKind::ValueSet)]);
        let openid = principal("openid");
        let err =
            check_read_scopes(Some(&openid), "$sql-run", plan_resource_types(&p)).unwrap_err();
        assert!(
            matches!(err, RestError::Forbidden { ref message } if message.contains("ValueSet"))
        );
        let concept_maps = principal("user/ConceptMap.rs");
        assert!(
            check_read_scopes(Some(&concept_maps), "$sql-run", plan_resource_types(&p)).is_err(),
            "a ConceptMap grant does not read a ValueSet"
        );
        let value_sets = principal("user/ValueSet.rs");
        assert!(check_read_scopes(Some(&value_sets), "$sql-run", plan_resource_types(&p)).is_ok());
    }

    #[test]
    fn a_terminology_dependency_is_reached_only_with_a_grant_on_either_kind() {
        let url = "http://example.org/vs";
        assert!(check_terminology_reachable(None, "$sql-run", url).is_ok());
        for scopes in ["user/ValueSet.rs", "user/ConceptMap.rs", "system/*.rs"] {
            assert!(
                check_terminology_reachable(Some(&principal(scopes)), "$sql-run", url).is_ok(),
                "{scopes}"
            );
        }
        for scopes in [
            "openid",
            "user/Observation.rs",
            "patient/*.rs",
            "user/ValueSet.c",
        ] {
            let err = check_terminology_reachable(Some(&principal(scopes)), "$sql-export", url)
                .unwrap_err();
            assert!(
                matches!(err, RestError::Forbidden { ref message }
                    if message.contains("$sql-export") && message.contains(url)),
                "{scopes}"
            );
        }
    }

    #[test]
    fn a_subject_is_named_by_its_canonical_then_its_id() {
        assert_eq!(
            subject_label(&json!({"resourceType": "Library", "id": "q", "url": "http://x/q"}))
                .as_deref(),
            Some("http://x/q")
        );
        assert_eq!(
            subject_label(&json!({"resourceType": "ViewDefinition", "id": "v"})).as_deref(),
            Some("ViewDefinition/v")
        );
        assert_eq!(
            subject_label(&json!({"resourceType": "ViewDefinition"})),
            None
        );
    }

    #[test]
    fn a_stored_subject_is_identified_by_the_version_read() {
        let view = json!({"resourceType": "ViewDefinition", "id": "v", "url": "http://x/v"});
        assert_eq!(
            stored_version(&view, Some("3")).as_deref(),
            Some("ViewDefinition/v/_history/3")
        );
        assert_eq!(stored_version(&view, None), None);
        assert_eq!(
            stored_version(&json!({"resourceType": "ViewDefinition"}), Some("3")),
            None
        );
    }

    #[test]
    fn dependencies_from_context_are_listed_first_and_the_list_is_capped() {
        let stored = |n: usize| DependencyOrigin::Stored {
            version: Some(format!("ViewDefinition/v{n}/_history/1")),
        };
        let unversioned = DependencyOrigin::Stored { version: None };
        let context = DependencyOrigin::Context {
            digest: "sha256:ab".to_string(),
        };
        assert_eq!(dependency_details(&[]), (Vec::new(), 0));
        assert_eq!(
            dependency_details(&[stored(0), unversioned, context.clone()]),
            (
                vec![
                    ("dependency-digest", "sha256:ab"),
                    ("dependency-version", "ViewDefinition/v0/_history/1"),
                ],
                0
            )
        );

        let mut many: Vec<_> = (0..MAX_AUDIT_DEPENDENCIES + 2).map(stored).collect();
        many.push(context);
        let (listed, omitted) = dependency_details(&many);
        assert_eq!(listed.len(), MAX_AUDIT_DEPENDENCIES);
        assert_eq!(omitted, 3);
        assert_eq!(listed[0], ("dependency-digest", "sha256:ab"));
    }

    #[test]
    fn a_resolved_subject_keeps_its_source_and_version() {
        let resolved = ResolvedSubject {
            kind: crate::handlers::sof::subject::SubjectKind::ViewDefinition,
            resource: json!({"resourceType": "ViewDefinition", "id": "v"}),
            source: SubjectSource::Reference,
            version_id: Some("2".to_string()),
        };
        let audited = AuditedSubject::from(&resolved);
        assert_eq!(audited.source, SubjectSource::Reference);
        assert_eq!(
            stored_version(audited.resource, audited.version_id).as_deref(),
            Some("ViewDefinition/v/_history/2")
        );
    }

    #[test]
    fn an_inline_subject_is_identified_by_its_digest() {
        assert_eq!(
            definition_digest(&json!({})),
            "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
        );
        let observations = json!({"resourceType": "ViewDefinition", "url": "http://x/v", "resource": "Observation"});
        let patients =
            json!({"resourceType": "ViewDefinition", "url": "http://x/v", "resource": "Patient"});
        let digest = definition_digest(&observations);
        assert_eq!(digest.len(), "sha256:".len() + 64);
        assert!(
            digest["sha256:".len()..]
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
        );
        assert_eq!(digest, definition_digest(&observations));
        assert_ne!(digest, definition_digest(&patients));
    }

    #[test]
    fn an_audit_label_is_cut_at_the_cap_on_a_character_boundary() {
        assert_eq!(audit_label("Observation"), "Observation");
        let at_cap = "é".repeat(MAX_AUDIT_LABEL_CHARS);
        assert_eq!(audit_label(&at_cap), at_cap);
        let over = format!("{at_cap}é");
        assert_eq!(audit_label(&over), format!("{at_cap}…"));
    }

    #[test]
    fn view_resource_type_reads_the_resource_element() {
        assert_eq!(
            view_resource_type(&json!({"resourceType": "ViewDefinition", "resource": "Patient"})),
            Some("Patient")
        );
        assert_eq!(
            view_resource_type(&json!({"resourceType": "ViewDefinition"})),
            None
        );
    }
}
