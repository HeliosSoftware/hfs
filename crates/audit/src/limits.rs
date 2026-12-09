//! Size bounds for audit events (#3089).
//!
//! Two bounds keep one `AuditEvent` small whichever handler built it:
//!
//! - [`cap_value`] bounds a single free-form value. [`AuditEventBuilder`]
//!   applies it to `outcome_desc` and to every `detail` name and value, so a
//!   producer that copies a request-supplied string into an event cannot
//!   forget it.
//! - [`bound_event`] bounds the serialized event. The file, database and
//!   CloudWatch sinks apply it before writing, which also covers events that
//!   carry pre-built entities or were not built by the builder at all.
//!
//! Neither bound drops an event: an oversized value is cut and ends in
//! [`TRUNCATION_MARKER`], and an oversized event is replaced by a smaller one
//! that keeps its identity and carries a [`TRUNCATED_DETAIL`] entity detail.
//! Both are counted in `audit_events_truncated_total`.
//!
//! [`AuditEventBuilder`]: crate::AuditEventBuilder

use helios_fhir::Element;

use crate::balp::code_systems;
use crate::fhir_model::{
    AuditEvent, AuditEventAgent, AuditEventEntity, AuditEventSource, Identifier, Reference,
    String as FhirString, Uri,
};
use crate::helpers::{boolean, coding, entity_detail, fhir_string, reference};
use crate::metrics;

/// Largest `outcome_desc`, detail name or detail value, in UTF-8 bytes,
/// marker included.
pub const MAX_VALUE_BYTES: usize = 4 * 1024;

/// Largest serialized `AuditEvent` a sink writes, in bytes of JSON.
///
/// Well under the per-event limit of CloudWatch Logs `PutLogEvents`.
pub const MAX_EVENT_BYTES: usize = 64 * 1024;

/// Suffix of a value cut by [`cap_value`].
pub const TRUNCATION_MARKER: &str = "...[truncated]";

/// `type` of the entity detail a truncated event carries.
pub const TRUNCATED_DETAIL: &str = "truncated";

const FALLBACK_OBSERVER: &str = "Device/hfs";

fn cut(mut value: String) -> (String, bool) {
    if value.len() <= MAX_VALUE_BYTES {
        return (value, false);
    }
    let mut end = MAX_VALUE_BYTES - TRUNCATION_MARKER.len();
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    value.push_str(TRUNCATION_MARKER);
    (value, true)
}

/// Bound one free-form value to [`MAX_VALUE_BYTES`].
///
/// A longer value is cut on a character boundary and ends in
/// [`TRUNCATION_MARKER`]; the cut is counted in
/// `audit_events_truncated_total{stage="builder"}`.
pub fn cap_value(value: String) -> String {
    let (value, truncated) = cut(value);
    if truncated {
        metrics::record_truncated(metrics::STAGE_BUILDER);
    }
    value
}

struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Size of `event` as JSON, or `None` when it cannot be serialized.
pub fn serialized_len(event: &AuditEvent) -> Option<usize> {
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, event).ok()?;
    Some(counter.0)
}

fn fits(event: &AuditEvent) -> bool {
    serialized_len(event).is_some_and(|size| size <= MAX_EVENT_BYTES)
}

/// Bound the serialized size of `event` to [`MAX_EVENT_BYTES`].
///
/// An event within the bound is returned unchanged. A larger one is reduced
/// in steps until it fits, and every reduced event carries an entity detail
/// of type [`TRUNCATED_DETAIL`] stating the original size:
///
/// 1. Narrative, contained resources and extensions are removed,
///    `outcomeDesc` is capped, each entity keeps only `what`, `type`, `role`
///    and `lifecycle`, and the strings of every entity's `what` and of every
///    agent's `who`, `name` and `altId` are capped at [`MAX_VALUE_BYTES`].
///    One oversized reference therefore costs only its own tail: the event
///    still says who did what.
/// 2. Only `id`, `meta`, `type`, `subtype`, `action`, `recorded`, `outcome`
///    and `source` are kept, with one agent carrying the first agent's
///    capped `who` and its `requestor` flag.
/// 3. A fixed-shape event with a new id and the original `recorded` time.
///
/// Each reduced event is counted in `audit_events_truncated_total` with
/// `stage` set to `sink`. An event that cannot be serialized is returned
/// unchanged for the sink to report.
pub fn bound_event(event: AuditEvent, sink: &str) -> AuditEvent {
    let Some(size) = serialized_len(&event) else {
        return event;
    };
    if size <= MAX_EVENT_BYTES {
        return event;
    }
    metrics::record_truncated(sink);
    tracing::warn!(
        sink,
        size,
        limit = MAX_EVENT_BYTES,
        "Audit event exceeded the size limit and was truncated"
    );
    reduce(event, size)
}

fn cap_string(value: &mut Option<FhirString>) {
    if let Some(element) = value.as_mut() {
        element.value = element.value.take().map(|value| cut(value).0);
    }
}

fn cap_uri(value: &mut Option<Uri>) {
    if let Some(element) = value.as_mut() {
        element.value = element.value.take().map(|value| cut(value).0);
    }
}

/// `reference` reduced to its identifying strings, each capped at
/// [`MAX_VALUE_BYTES`]: `reference`, `type`, `display` and the `system` and
/// `value` of `identifier`.
fn bounded_reference(reference: Reference) -> Reference {
    let mut bounded = Reference {
        reference: reference.reference,
        r#type: reference.r#type,
        display: reference.display,
        identifier: reference.identifier.map(|identifier| {
            let mut identifier = Identifier {
                system: identifier.system,
                value: identifier.value,
                ..Default::default()
            };
            cap_uri(&mut identifier.system);
            cap_string(&mut identifier.value);
            Box::new(identifier)
        }),
        ..Default::default()
    };
    cap_string(&mut bounded.reference);
    cap_uri(&mut bounded.r#type);
    cap_string(&mut bounded.display);
    bounded
}

fn reduce(mut event: AuditEvent, size: usize) -> AuditEvent {
    let marker = AuditEventEntity {
        detail: Some(vec![entity_detail(
            TRUNCATED_DETAIL,
            &format!("event of {size} bytes exceeded the {MAX_EVENT_BYTES}-byte limit"),
        )]),
        ..Default::default()
    };

    event.text = None;
    event.contained = None;
    event.extension = None;
    event.modifier_extension = None;
    if let Some(desc) = event.outcome_desc.as_mut() {
        desc.value = desc.value.take().map(|value| cut(value).0);
    }
    let mut entities: Vec<AuditEventEntity> = event
        .entity
        .take()
        .unwrap_or_default()
        .into_iter()
        .map(|entity| AuditEventEntity {
            what: entity.what.map(bounded_reference),
            r#type: entity.r#type,
            role: entity.role,
            lifecycle: entity.lifecycle,
            ..Default::default()
        })
        .collect();
    entities.push(marker.clone());
    event.entity = Some(entities);
    for agent in event.agent.iter_mut().flatten() {
        agent.who = agent.who.take().map(bounded_reference);
        cap_string(&mut agent.name);
        cap_string(&mut agent.alt_id);
    }
    if fits(&event) {
        return event;
    }

    let first_agent = event.agent.as_mut().and_then(|agents| agents.first_mut());
    let requestor = first_agent
        .as_ref()
        .and_then(|agent| agent.requestor.value)
        .unwrap_or(false);
    let who = first_agent.and_then(|agent| agent.who.take());
    let event = AuditEvent {
        id: event.id,
        meta: event.meta,
        r#type: event.r#type,
        subtype: event.subtype,
        action: event.action,
        recorded: event.recorded,
        outcome: event.outcome,
        source: event.source,
        agent: Some(vec![AuditEventAgent {
            who,
            requestor: boolean(requestor),
            ..Default::default()
        }]),
        entity: Some(vec![marker.clone()]),
        ..Default::default()
    };
    if fits(&event) {
        return event;
    }

    AuditEvent {
        id: Some(fhir_string(uuid::Uuid::new_v4().to_string())),
        r#type: coding(code_systems::AUDIT_EVENT_TYPE, "rest"),
        recorded: Element {
            value: event.recorded.value,
            id: None,
            extension: None,
        },
        source: AuditEventSource {
            observer: reference(FALLBACK_OBSERVER),
            ..Default::default()
        },
        agent: Some(vec![AuditEventAgent {
            requestor: boolean(requestor),
            ..Default::default()
        }]),
        entity: Some(vec![marker]),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::balp::AuditAction;
    use crate::builder::AuditEventBuilder;

    fn json_len(event: &AuditEvent) -> usize {
        serde_json::to_string(event).unwrap().len()
    }

    fn truncation_note(event: &AuditEvent) -> Option<String> {
        let json = serde_json::to_value(event).unwrap();
        json["entity"]
            .as_array()?
            .iter()
            .filter_map(|entity| entity["detail"].as_array())
            .flatten()
            .find(|detail| detail["type"] == TRUNCATED_DETAIL)
            .and_then(|detail| detail["valueString"].as_str())
            .map(str::to_string)
    }

    #[test]
    fn cap_value_leaves_a_short_value_alone() {
        assert_eq!(cap_value("abc".to_string()), "abc");
        let exact = "x".repeat(MAX_VALUE_BYTES);
        assert_eq!(cap_value(exact.clone()), exact);
    }

    #[test]
    fn cap_value_cuts_a_long_value_and_marks_it() {
        let capped = cap_value("x".repeat(MAX_VALUE_BYTES + 1));
        assert_eq!(capped.len(), MAX_VALUE_BYTES);
        assert!(capped.ends_with(TRUNCATION_MARKER));
    }

    #[test]
    fn cap_value_cuts_on_a_character_boundary() {
        let capped = cap_value(format!("a{}", "é".repeat(MAX_VALUE_BYTES)));
        assert_eq!(capped.len(), MAX_VALUE_BYTES - 1);
        assert!(capped.ends_with(TRUNCATION_MARKER));
        assert!(
            capped
                .trim_end_matches(TRUNCATION_MARKER)
                .chars()
                .skip(1)
                .all(|c| c == 'é')
        );
    }

    #[test]
    fn serialized_len_matches_the_json_length() {
        let event = AuditEventBuilder::new("Device/hfs")
            .action(AuditAction::Read)
            .resource("Patient", "123")
            .build();
        assert_eq!(serialized_len(&event), Some(json_len(&event)));
    }

    #[test]
    fn bound_event_leaves_a_normal_event_unchanged() {
        let event = AuditEventBuilder::new("Device/hfs")
            .action(AuditAction::Read)
            .outcome("0")
            .resource("Patient", "123")
            .detail("job-id", "abc")
            .build();
        let bounded = bound_event(event.clone(), "file");
        assert_eq!(bounded, event);
        assert!(truncation_note(&bounded).is_none());
    }

    #[test]
    fn bound_event_strips_an_oversized_entity_and_keeps_the_rest() {
        let oversized = AuditEventEntity {
            what: Some(reference("Job/export-1")),
            description: Some(fhir_string("x".repeat(4 * MAX_EVENT_BYTES))),
            ..Default::default()
        };
        let event = AuditEventBuilder::new("Device/hfs")
            .action(AuditAction::Execute)
            .outcome("4")
            .resource("Patient", "123")
            .agent("Practitioner/dr-smith", None, true)
            .tenant("acme")
            .entity(oversized)
            .build();
        let id = event.id.clone();
        let original_size = json_len(&event);

        let bounded = bound_event(event, "file");

        assert!(json_len(&bounded) <= MAX_EVENT_BYTES);
        assert_eq!(bounded.id, id);
        let note = truncation_note(&bounded).expect("truncation detail");
        assert!(note.contains(&original_size.to_string()));
        let json = serde_json::to_value(&bounded).unwrap();
        assert_eq!(
            json["agent"][0]["who"]["reference"],
            "Practitioner/dr-smith"
        );
        assert_eq!(json["entity"][0]["what"]["reference"], "Patient/123");
        assert_eq!(json["entity"][1]["what"]["reference"], "Job/export-1");
        assert!(json["entity"][1].get("description").is_none());
        assert_eq!(json["meta"]["tag"][0]["code"], "acme");
    }

    #[test]
    fn bound_event_caps_an_oversized_reference_and_keeps_who_did_what() {
        // What a batch entry records for a create whose `subject.reference`
        // is as long as the client cares to make it.
        let event = AuditEventBuilder::new("Device/hfs")
            .action(AuditAction::Create)
            .outcome("0")
            .resource("Observation", "obs-1")
            .patient(format!("Patient/{}", "p".repeat(4 * MAX_EVENT_BYTES)))
            .agent("probe-client", None, true)
            .tenant("acme")
            .build();
        let id = event.id.clone();
        let agent_before = serde_json::to_value(&event).unwrap()["agent"].clone();

        let bounded = bound_event(event, "file");

        assert!(json_len(&bounded) <= MAX_EVENT_BYTES);
        assert_eq!(bounded.id, id);
        assert!(truncation_note(&bounded).is_some());
        let json = serde_json::to_value(&bounded).unwrap();
        assert_eq!(json["agent"], agent_before);
        assert_eq!(json["entity"][0]["what"]["reference"], "Observation/obs-1");
        let patient = json["entity"][1]["what"]["reference"].as_str().unwrap();
        assert_eq!(patient.len(), MAX_VALUE_BYTES);
        assert!(patient.starts_with("Patient/ppp"));
        assert!(patient.ends_with(TRUNCATION_MARKER));
    }

    #[test]
    fn bound_event_caps_an_oversized_agent_and_keeps_the_entities() {
        let mut event = AuditEventBuilder::new("Device/hfs")
            .action(AuditAction::Read)
            .outcome("0")
            .resource("Patient", "123")
            .agent(
                "Practitioner/dr-smith",
                Some("n".repeat(4 * MAX_EVENT_BYTES)),
                true,
            )
            .build();
        event.agent.as_mut().unwrap()[0].who = Some(reference(&format!(
            "Practitioner/{}",
            "w".repeat(4 * MAX_EVENT_BYTES)
        )));

        let bounded = bound_event(event, "file");

        assert!(json_len(&bounded) <= MAX_EVENT_BYTES);
        let json = serde_json::to_value(&bounded).unwrap();
        let who = json["agent"][0]["who"]["reference"].as_str().unwrap();
        assert_eq!(who.len(), MAX_VALUE_BYTES);
        assert!(who.starts_with("Practitioner/www"));
        assert!(who.ends_with(TRUNCATION_MARKER));
        let name = json["agent"][0]["name"].as_str().unwrap();
        assert_eq!(name.len(), MAX_VALUE_BYTES);
        assert_eq!(json["entity"][0]["what"]["reference"], "Patient/123");
    }

    #[test]
    fn bound_event_falls_back_to_the_event_header_when_an_agent_stays_oversized() {
        use crate::fhir_model::AuditEventAgentNetwork;

        let mut event = AuditEventBuilder::new("Device/hfs")
            .action(AuditAction::Read)
            .outcome("0")
            .resource("Patient", "123")
            .agent("Practitioner/dr-smith", Some("Dr Smith".to_string()), true)
            .tenant("acme")
            .build();
        // A field the first step does not cap.
        event.agent.as_mut().unwrap()[0].network = Some(AuditEventAgentNetwork {
            address: Some(fhir_string("a".repeat(4 * MAX_EVENT_BYTES))),
            ..Default::default()
        });
        let id = event.id.clone();

        let bounded = bound_event(event, "database");

        assert!(json_len(&bounded) <= MAX_EVENT_BYTES);
        assert_eq!(bounded.id, id);
        assert!(truncation_note(&bounded).is_some());
        let json = serde_json::to_value(&bounded).unwrap();
        assert_eq!(json["action"], "R");
        assert_eq!(json["outcome"], "0");
        assert_eq!(json["agent"][0]["requestor"], true);
        assert_eq!(
            json["agent"][0]["who"]["reference"],
            "Practitioner/dr-smith"
        );
        assert!(json["agent"][0].get("name").is_none());
        assert!(json["agent"][0].get("network").is_none());
        assert_eq!(json["meta"]["tag"][0]["code"], "acme");
        assert_eq!(json["source"]["observer"]["reference"], "Device/hfs");
    }

    #[test]
    fn bound_event_falls_back_to_a_fixed_event_when_the_header_is_oversized() {
        let event = AuditEventBuilder::new("Device/hfs")
            .action(AuditAction::Read)
            .tenant("t".repeat(4 * MAX_EVENT_BYTES))
            .build();
        let recorded = event.recorded.value.clone();

        let bounded = bound_event(event, "cloudwatch");

        assert!(json_len(&bounded) <= MAX_EVENT_BYTES);
        assert!(truncation_note(&bounded).is_some());
        assert!(bounded.id.is_some());
        assert!(bounded.meta.is_none());
        assert_eq!(bounded.recorded.value, recorded);
    }
}
