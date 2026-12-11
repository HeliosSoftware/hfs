//! Axum middleware for recording FHIR operation audit events.
//!
//! Intercepts HTTP requests, executes the handler, then hands an `AuditEvent`
//! to the sink before returning the response.
//!
//! The server's sink is a [`QueuedSink`](crate::sinks::QueuedSink), so handing
//! the event over only queues it; the write happens on the queue's writers.
//! When the queue is full and its overflow policy is `block`, the response
//! waits for room, which is the backpressure that keeps events from being lost
//! (#2234). This used to spawn one detached task per request, which put no
//! bound on outstanding writes.

use std::sync::{Arc, OnceLock};

use axum::extract::State;
use axum::middleware::Next;
use axum::response::Response;

pub use crate::agent::AuditAgent;
use crate::balp;
use crate::builder::AuditEventBuilder;
use crate::config::AuditConfig;
use crate::correlation::{self, AuditCorrelation, BundleAuditEntry};
use crate::exclusion::ExclusionFilter;
use crate::patient::PatientResolver;
use crate::sink::AuditSink;

/// Shared state for the audit middleware layer.
pub struct AuditMiddlewareState {
    /// The active audit sink.
    pub sink: Arc<dyn AuditSink>,
    /// Audit configuration.
    pub config: AuditConfig,
    /// Pre-built exclusion filter.
    pub exclusion_filter: ExclusionFilter,
}

impl AuditMiddlewareState {
    /// Record correlated audit events for each entry in a batch or transaction bundle.
    ///
    /// This produces one `AuditEvent` per entry, all sharing the same `bundle-id`
    /// detail so they can be traced together.  The outer HTTP-level event recorded
    /// by the middleware is still emitted independently.
    pub async fn record_bundle_entries(
        &self,
        correlation: &AuditCorrelation,
        entries: Vec<BundleAuditEntry>,
        agent: Option<&str>,
    ) {
        let events: Vec<_> = entries
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                correlation::build_entry_event(
                    correlation,
                    &self.config.source_observer,
                    i,
                    entry,
                    agent,
                )
            })
            .collect();
        self.sink.record_batch(events).await;
    }
}

/// Slot for the tenant a request resolved to (#1515).
///
/// The tenant is resolved inside the handler (by the REST layer's tenant
/// extractor), after this middleware has handed the request on. The middleware
/// inserts an empty slot into the request extensions; whatever resolves the
/// tenant fills it, and the middleware reads it back once the handler returns
/// to tag the event. A request that never resolved a tenant (rejected before
/// the handler, or naming a reserved tenant) leaves the event untagged.
#[derive(Clone, Debug, Default)]
pub struct AuditTenant(Arc<OnceLock<String>>);

impl AuditTenant {
    /// Records the resolved tenant. Only the first value is kept.
    pub fn set(&self, tenant_id: &str) {
        let _ = self.0.set(tenant_id.to_string());
    }

    /// The resolved tenant, if any.
    pub fn get(&self) -> Option<&str> {
        self.0.get().map(String::as_str)
    }
}

/// Optional audit context attached by handlers to enrich middleware audit events.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct AuditResponseContext {
    /// Final resource type after handler processing.
    pub resource_type: Option<String>,
    /// Final resource ID after handler processing (e.g., create-assigned IDs).
    pub resource_id: Option<String>,
    /// Resolved patient reference from the resulting resource.
    pub patient_reference: Option<String>,
}

/// The reason a handler gave for refusing a request with `403`, placed in the
/// response extensions by whatever renders the refusal.
///
/// [`audit_middleware`] records it as the `outcomeDesc` of the event it writes
/// for that response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForbiddenReason(pub String);

impl ForbiddenReason {
    /// The most characters of a refusal an audit event records. The text can
    /// quote values the request supplied.
    pub const MAX_CHARS: usize = 512;

    /// The reason as an audit event records it: its first
    /// [`Self::MAX_CHARS`] characters.
    pub fn capped(&self) -> String {
        self.0.chars().take(Self::MAX_CHARS).collect()
    }
}

/// Marks a `403` response whose refusal [`audit_middleware`] recorded with
/// its [`ForbiddenReason`], so that an outer layer does not record the same
/// refusal again (#3500).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DenialRecorded;

/// Axum middleware function that records audit events for FHIR operations.
///
/// A `403` whose response carries a [`ForbiddenReason`] is recorded with that
/// reason as its `outcomeDesc`, and the response is marked [`DenialRecorded`].
///
/// Register with:
/// ```rust,ignore
/// router.layer(axum::middleware::from_fn_with_state(audit_state, audit_middleware))
/// ```
pub async fn audit_middleware(
    State(state): State<Arc<AuditMiddlewareState>>,
    mut request: axum::extract::Request,
    next: Next,
) -> Response {
    let method = request.method().to_string();
    let path = request.uri().path().to_string();

    // Skip excluded paths
    if state.exclusion_filter.is_excluded(&path, &method) {
        return next.run(request).await;
    }

    // Extract pre-request context
    let resource_type = extract_resource_type(&path);

    // Batch/transaction requests are audited per-entry in the batch handler.
    if method == "POST" && resource_type.is_none() {
        return next.run(request).await;
    }

    let resource_id = extract_resource_id(&path);
    let compartment_search =
        matches!(method.as_str(), "GET" | "HEAD") && balp::is_compartment_search_path(&path);
    let query_params = request.uri().query().map(parse_query_params);
    let agent = request.extensions().get::<AuditAgent>().cloned();
    let tenant = AuditTenant::default();
    request.extensions_mut().insert(tenant.clone());

    // Execute the actual handler
    let mut response = next.run(request).await;
    let status = response.status().as_u16();
    let audit_ctx = response.extensions().get::<AuditResponseContext>().cloned();
    let forbidden_reason = if status == 403 {
        response
            .extensions()
            .get::<ForbiddenReason>()
            .map(ForbiddenReason::capped)
    } else {
        None
    };

    let mut resource_type = resource_type;
    let mut resource_id = resource_id;
    let mut patient_ref_from_response = None;

    if let Some(ctx) = &audit_ctx {
        if resource_id.is_none() {
            resource_id = ctx.resource_id.clone();
        }
        if resource_type.is_none() {
            resource_type = ctx.resource_type.clone();
        }
        patient_ref_from_response = ctx.patient_reference.clone();
    }

    let action = balp::detect_interaction(
        &method,
        &path,
        resource_type.as_deref(),
        resource_id.as_deref(),
    );
    let outcome = if status < 400 { "0" } else { "8" };

    let mut patient_ref = PatientResolver::resolve(
        resource_type.as_deref().unwrap_or(""),
        resource_id.as_deref(),
        None, // body not available post-response
        query_params.as_deref(),
    );
    if patient_ref_from_response.is_some() {
        patient_ref = patient_ref_from_response;
    }

    let mut builder = AuditEventBuilder::new(&state.config.source_observer)
        .action(action)
        .outcome(outcome);

    // A compartment search reads the target type, not the resource that names
    // the compartment, so it records no resource entity.
    let entity = if compartment_search {
        None
    } else {
        resource_type.as_deref().zip(resource_id.as_deref())
    };
    if let Some((rt, rid)) = entity {
        builder = builder.resource(rt, rid);
    }
    if let Some(pr) = patient_ref {
        builder = builder.patient(pr);
    }
    if let Some(a) = agent {
        builder = builder.agent_identity(a);
    }
    if let Some(t) = tenant.get() {
        builder = builder.tenant(t);
    }
    if let Some(reason) = forbidden_reason {
        builder = builder.outcome_desc(reason);
        response.extensions_mut().insert(DenialRecorded);
    }

    state.sink.record(builder.build()).await;

    response
}

/// Extract the FHIR resource type from a URL path.
///
/// Handles patterns like `/Patient`, `/Patient/123`, `/Patient/123/_history/1`,
/// and tenant-prefixed paths like `/tenant-a/Patient`.
fn extract_resource_type(path: &str) -> Option<String> {
    let segments: Vec<&str> = path
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    for segment in &segments {
        // Resource types start with an uppercase letter
        if segment
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase())
        {
            return Some((*segment).to_string());
        }
    }
    None
}

/// Extract the resource ID from a URL path.
///
/// Returns the segment immediately following the resource type.
fn extract_resource_id(path: &str) -> Option<String> {
    let segments: Vec<&str> = path
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    let mut found_type = false;
    for segment in &segments {
        if found_type {
            // Skip special segments
            if *segment == "_history" || *segment == "_search" || segment.starts_with('$') {
                return None;
            }
            return Some((*segment).to_string());
        }
        if segment
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase())
        {
            found_type = true;
        }
    }
    None
}

/// Parse a query string into key-value pairs.
fn parse_query_params(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter_map(|pair| {
            let mut parts = pair.splitn(2, '=');
            let key = parts.next()?.to_string();
            let value = parts.next().unwrap_or("").to_string();
            Some((key, value))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_resource_type_simple() {
        assert_eq!(
            extract_resource_type("/Patient"),
            Some("Patient".to_string())
        );
    }

    #[test]
    fn test_extract_resource_type_with_id() {
        assert_eq!(
            extract_resource_type("/Patient/123"),
            Some("Patient".to_string())
        );
    }

    #[test]
    fn test_extract_resource_type_with_history() {
        assert_eq!(
            extract_resource_type("/Patient/123/_history/1"),
            Some("Patient".to_string())
        );
    }

    #[test]
    fn test_extract_resource_type_tenant_prefixed() {
        assert_eq!(
            extract_resource_type("/tenant-a/Patient/123"),
            Some("Patient".to_string())
        );
    }

    #[test]
    fn test_extract_resource_type_none_for_system_paths() {
        assert_eq!(extract_resource_type("/health"), None);
        assert_eq!(extract_resource_type("/metadata"), None);
    }

    #[test]
    fn test_extract_resource_id_simple() {
        assert_eq!(extract_resource_id("/Patient/123"), Some("123".to_string()));
    }

    #[test]
    fn test_extract_resource_id_none_for_type_only() {
        assert_eq!(extract_resource_id("/Patient"), None);
    }

    #[test]
    fn test_extract_resource_id_none_for_search() {
        assert_eq!(extract_resource_id("/Patient/_search"), None);
    }

    #[test]
    fn test_parse_query_params() {
        let params = parse_query_params("patient=123&status=active");
        assert_eq!(params.len(), 2);
        assert_eq!(params[0], ("patient".to_string(), "123".to_string()));
        assert_eq!(params[1], ("status".to_string(), "active".to_string()));
    }

    #[test]
    fn test_parse_query_params_empty() {
        let params = parse_query_params("");
        // Empty string produces one entry with empty key
        assert!(params.is_empty() || params[0].0.is_empty());
    }

    #[test]
    fn test_forbidden_reason_is_capped_by_characters() {
        let short = ForbiddenReason("the `system/reindex` scope is required".to_string());
        assert_eq!(short.capped(), short.0);

        let long = ForbiddenReason("é".repeat(ForbiddenReason::MAX_CHARS + 10));
        assert_eq!(long.capped().chars().count(), ForbiddenReason::MAX_CHARS);
    }

    #[test]
    fn test_audit_response_context_roundtrip_response_extensions() {
        let mut response = Response::new(axum::body::Body::empty());
        let ctx = AuditResponseContext {
            resource_type: Some("Observation".to_string()),
            resource_id: Some("obs-1".to_string()),
            patient_reference: Some("Patient/123".to_string()),
        };
        response.extensions_mut().insert(ctx.clone());

        let extracted = response
            .extensions()
            .get::<AuditResponseContext>()
            .cloned()
            .unwrap();
        assert_eq!(extracted, ctx);
    }
}
