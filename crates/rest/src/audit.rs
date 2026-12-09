//! Attributing `AuditEvent`s to the authenticated caller (#1515).
//!
//! `helios-audit` does not depend on `helios-auth`, so the mapping from a
//! [`Principal`] to the recorded agent lives here.

use std::cell::Cell;

use helios_audit::{AuditAction, AuditAgent, AuditEventBuilder, AuditSink};
use helios_auth::{AuthError, Principal, RequestOrigin, SessionPrincipal};

tokio::task_local! {
    /// Whether the handler serving the current request recorded its own
    /// denial `AuditEvent`.
    static HANDLER_DENIAL_RECORDED: Cell<bool>;
}

/// Notes that the handler serving the current request recorded a denial
/// `AuditEvent` for the refusal it is about to return, so that the
/// authorization layer does not record the same refusal again (#3500).
///
/// Does nothing outside [`tracking_handler_denials`].
pub(crate) fn note_handler_denial_recorded() {
    let _ = HANDLER_DENIAL_RECORDED.try_with(|recorded| recorded.set(true));
}

/// Runs `serve`, and returns its output with whether
/// [`note_handler_denial_recorded`] was called while it ran.
pub(crate) async fn tracking_handler_denials<F>(serve: F) -> (F::Output, bool)
where
    F: Future,
{
    HANDLER_DENIAL_RECORDED
        .scope(Cell::new(false), async move {
            let output = serve.await;
            (output, HANDLER_DENIAL_RECORDED.with(Cell::get))
        })
        .await
}

/// Claims tried, in order, for `AuditEvent.agent.who.display`. Email is left
/// out on purpose: the display only has to let a reader recognise the user,
/// and the audit trail should not collect more personal data than that.
const DISPLAY_CLAIMS: [&str; 2] = ["preferred_username", "name"];

/// The audit agent for an authenticated principal: `sub` scoped by `iss` as
/// the identifier, the `fhirUser` claim as the reference, and the first of
/// [`DISPLAY_CLAIMS`] the token carries as the display.
pub fn audit_agent(principal: &Principal) -> AuditAgent {
    let display = DISPLAY_CLAIMS.iter().find_map(|claim| {
        principal
            .custom_claims
            .get(*claim)
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    });
    AuditAgent {
        subject: principal.subject().to_string(),
        issuer: Some(principal.issuer().to_string()).filter(|i| !i.is_empty()),
        reference: principal
            .launch_context
            .as_ref()
            .and_then(|lc| lc.fhir_user.clone()),
        display,
    }
}

/// Attributes an event under construction to a principal.
pub(crate) trait AttributeToPrincipal {
    /// Records `principal` as the requesting agent and, when its token is
    /// bound to a tenant, tags the event with that tenant.
    fn principal(self, principal: &Principal) -> Self;
}

impl AttributeToPrincipal for AuditEventBuilder {
    fn principal(self, principal: &Principal) -> Self {
        let builder = self.agent_identity(audit_agent(principal));
        match principal.tenant_id() {
            Some(tenant) => builder.tenant(tenant),
            None => builder,
        }
    }
}

/// The audit agent for the user a web-UI session belongs to: `sub` scoped by
/// `iss`, displayed as `preferred_username`, else `name`.
fn session_agent(user: &SessionPrincipal) -> AuditAgent {
    AuditAgent {
        subject: user.subject.clone(),
        issuer: Some(user.issuer.clone()).filter(|i| !i.is_empty()),
        reference: None,
        display: user
            .preferred_username
            .clone()
            .or_else(|| user.name.clone())
            .filter(|d| !d.is_empty()),
    }
}

/// Records that a request was refused because it came from another origin.
///
/// The event is a serious failure (`outcome` 8) described by
/// [`AuthError::CrossOriginRefused`]. Its entity details carry the `Origin`
/// and `Sec-Fetch-Site` the request declared, under those header names in
/// lower case, each only when the request sent it. `user` is the owner of the
/// session cookie the request carried, when it named a live session: the
/// user the request tried to act as, recorded as the agent.
pub async fn record_cross_origin_refusal(
    sink: &dyn AuditSink,
    source_observer: &str,
    origin: &RequestOrigin,
    user: Option<&SessionPrincipal>,
) {
    let mut builder = AuditEventBuilder::new(source_observer)
        .action(AuditAction::Execute)
        .outcome("8")
        .outcome_desc(AuthError::CrossOriginRefused.to_string());
    if let Some(value) = &origin.origin {
        builder = builder.detail("origin", value.as_str());
    }
    if let Some(value) = &origin.sec_fetch_site {
        builder = builder.detail("sec-fetch-site", value.as_str());
    }
    if let Some(user) = user {
        builder = builder.agent_identity(session_agent(user));
    }
    sink.record(builder.build()).await;
}

/// Records, as one event, `count` requests refused for their origin that were
/// not recorded one by one because too many arrived in a short time.
pub async fn record_suppressed_cross_origin_refusals(
    sink: &dyn AuditSink,
    source_observer: &str,
    count: u64,
) {
    let event = AuditEventBuilder::new(source_observer)
        .action(AuditAction::Execute)
        .outcome("8")
        .outcome_desc(format!(
            "{count} further cross-origin requests were refused and not recorded individually"
        ))
        .build();
    sink.record(event).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use helios_auth::principal::LaunchContext;
    use serde_json::json;

    fn principal(claims: serde_json::Value) -> Principal {
        Principal {
            subject: "937f5c4f".into(),
            issuer: "https://idp.example.org/realms/fhir".into(),
            custom_claims: claims.as_object().unwrap().clone(),
            ..Default::default()
        }
    }

    #[test]
    fn session_agent_is_the_subject_scoped_by_its_issuer() {
        let mut user = SessionPrincipal {
            subject: "937f5c4f".into(),
            issuer: "https://idp.example.org/realms/fhir".into(),
            name: Some("Demo User".into()),
            preferred_username: Some("demo".into()),
            email: Some("d@x".into()),
            picture: None,
        };
        let agent = session_agent(&user);
        assert_eq!(agent.subject, "937f5c4f");
        assert_eq!(
            agent.issuer.as_deref(),
            Some("https://idp.example.org/realms/fhir")
        );
        assert_eq!(agent.display.as_deref(), Some("demo"));
        assert!(agent.reference.is_none());

        user.preferred_username = None;
        assert_eq!(session_agent(&user).display.as_deref(), Some("Demo User"));
        user.name = None;
        assert!(session_agent(&user).display.is_none());
    }

    #[test]
    fn display_prefers_preferred_username_over_name() {
        let p =
            principal(json!({"preferred_username": "demo", "name": "Demo User", "email": "d@x"}));
        let agent = audit_agent(&p);
        assert_eq!(agent.display.as_deref(), Some("demo"));
        assert_eq!(agent.subject, "937f5c4f");
        assert_eq!(
            agent.issuer.as_deref(),
            Some("https://idp.example.org/realms/fhir")
        );
        assert!(agent.reference.is_none());
    }

    #[test]
    fn display_falls_back_to_name_and_never_email() {
        assert_eq!(
            audit_agent(&principal(json!({"name": "Demo User"})))
                .display
                .as_deref(),
            Some("Demo User")
        );
        assert!(
            audit_agent(&principal(json!({"email": "d@x"})))
                .display
                .is_none()
        );
    }

    #[test]
    fn fhir_user_becomes_the_reference() {
        let mut p = principal(json!({}));
        p.launch_context = Some(LaunchContext {
            fhir_user: Some("Practitioner/123".into()),
            ..Default::default()
        });
        assert_eq!(
            audit_agent(&p).reference.as_deref(),
            Some("Practitioner/123")
        );
    }

    #[tokio::test]
    async fn a_handler_denial_is_seen_by_the_scope_that_tracks_it() {
        let ((), recorded) = tracking_handler_denials(async {}).await;
        assert!(!recorded);

        let ((), recorded) = tracking_handler_denials(async {
            note_handler_denial_recorded();
        })
        .await;
        assert!(recorded);

        note_handler_denial_recorded();
        let ((), recorded) = tracking_handler_denials(async {}).await;
        assert!(!recorded);
    }

    #[test]
    fn principal_tags_the_token_tenant() {
        let mut p = principal(json!({}));
        p.tenant_id = Some("acme".into());
        let event = AuditEventBuilder::new("Device/hfs").principal(&p).build();
        let tags = event.meta.unwrap().tag.unwrap();
        assert_eq!(
            tags[0].code.as_ref().unwrap().value.as_deref(),
            Some("acme")
        );
    }
}
