//! AWS CloudWatch Logs audit sink.
//!
//! Sends each `AuditEvent` as a JSON log event to a CloudWatch Logs log
//! group and stream.  The log group and stream are created on startup if
//! they don't already exist.
//!
//! Requires the `cloudwatch` feature flag.

use crate::fhir_model::AuditEvent;
use async_trait::async_trait;
use aws_sdk_cloudwatchlogs::Client;
use aws_sdk_cloudwatchlogs::types::InputLogEvent;

use crate::limits;
use crate::metrics;
use crate::sink::AuditSink;

const SINK_NAME: &str = "cloudwatch";

/// CloudWatch Logs audit sink.
///
/// Each audit event is serialized to JSON and sent as a single log event.
/// The [`record_batch`] override sends multiple events in a single
/// `PutLogEvents` call for efficiency. When the service refuses that call,
/// the events are sent again one call each, so an event the service will not
/// take does not cost the rest of its batch.
pub struct CloudWatchLogsSink {
    client: Client,
    log_group: String,
    log_stream: String,
}

impl CloudWatchLogsSink {
    /// Create a new CloudWatch Logs sink.
    ///
    /// Loads AWS configuration from the default credential chain and
    /// optionally overrides the region. Creates the log group and stream
    /// if they don't already exist.
    pub async fn new(log_group: String, log_stream: String, region: Option<String>) -> Self {
        let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest());
        if let Some(ref r) = region {
            loader = loader.region(aws_config::Region::new(r.clone()));
        }
        let sdk_config = loader.load().await;
        let client = Client::new(&sdk_config);

        // Best-effort creation — ignore "already exists" errors.
        if let Err(e) = client
            .create_log_group()
            .log_group_name(&log_group)
            .send()
            .await
        {
            let is_exists = e
                .as_service_error()
                .is_some_and(|se| se.is_resource_already_exists_exception());
            if !is_exists {
                tracing::warn!(error = %e, log_group = %log_group, "Failed to create CloudWatch log group");
            }
        }

        if let Err(e) = client
            .create_log_stream()
            .log_group_name(&log_group)
            .log_stream_name(&log_stream)
            .send()
            .await
        {
            let is_exists = e
                .as_service_error()
                .is_some_and(|se| se.is_resource_already_exists_exception());
            if !is_exists {
                tracing::warn!(error = %e, log_stream = %log_stream, "Failed to create CloudWatch log stream");
            }
        }

        Self {
            client,
            log_group,
            log_stream,
        }
    }

    /// Serialize `event` for CloudWatch, bounded to
    /// [`limits::MAX_EVENT_BYTES`] so the API does not refuse it for size.
    fn event_json(event: AuditEvent) -> Option<String> {
        let event = limits::bound_event(event, SINK_NAME);
        match serde_json::to_string(&event) {
            Ok(json) => Some(json),
            Err(e) => {
                metrics::record_dropped(SINK_NAME, metrics::REASON_SERIALIZE, 1);
                tracing::error!(error = %e, "Failed to serialize audit event");
                None
            }
        }
    }

    fn serialize_event(event: AuditEvent) -> Option<InputLogEvent> {
        let json = Self::event_json(event)?;
        let timestamp = chrono::Utc::now().timestamp_millis();
        Some(
            InputLogEvent::builder()
                .timestamp(timestamp)
                .message(json)
                .build()
                .expect("timestamp and message are set"),
        )
    }

    async fn try_put(&self, events: Vec<InputLogEvent>) -> PutOutcome {
        let count = events.len();
        match self
            .client
            .put_log_events()
            .log_group_name(&self.log_group)
            .log_stream_name(&self.log_stream)
            .set_log_events(Some(events))
            .send()
            .await
        {
            Ok(_) => PutOutcome::Accepted,
            Err(e) => {
                let refused = e.as_service_error().is_some();
                tracing::error!(
                    error = %e,
                    log_group = %self.log_group,
                    log_stream = %self.log_stream,
                    count,
                    "Failed to put audit events to CloudWatch Logs"
                );
                if refused {
                    PutOutcome::Refused
                } else {
                    PutOutcome::Unreachable
                }
            }
        }
    }

    async fn put_events(&self, events: Vec<InputLogEvent>) {
        let dropped = put_with_fallback(events, move |batch| self.try_put(batch)).await;
        if dropped > 0 {
            metrics::record_dropped(SINK_NAME, metrics::REASON_WRITE_FAILED, dropped);
        }
    }
}

/// Result of one `PutLogEvents` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PutOutcome {
    /// The service took the call.
    Accepted,
    /// The service answered with an error, which may be about one event.
    Refused,
    /// No answer from the service (connection, timeout, credentials).
    Unreachable,
}

/// Send `events` in one call and, when the service refuses a call holding
/// several events, send them again one call each, so an event the service
/// will not take costs only itself. A call that never reached the service is
/// not retried. Returns how many events were not accepted.
async fn put_with_fallback<T, F, Fut>(events: Vec<T>, put: F) -> u64
where
    T: Clone,
    F: Fn(Vec<T>) -> Fut,
    Fut: Future<Output = PutOutcome>,
{
    if events.is_empty() {
        return 0;
    }
    let count = events.len() as u64;
    if count == 1 {
        return u64::from(put(events).await != PutOutcome::Accepted);
    }
    match put(events.clone()).await {
        PutOutcome::Accepted => return 0,
        PutOutcome::Unreachable => return count,
        PutOutcome::Refused => {}
    }
    let mut dropped = 0;
    for event in events {
        if put(vec![event]).await != PutOutcome::Accepted {
            dropped += 1;
        }
    }
    dropped
}

#[async_trait]
impl AuditSink for CloudWatchLogsSink {
    async fn record(&self, event: AuditEvent) {
        if let Some(log_event) = Self::serialize_event(event) {
            self.put_events(vec![log_event]).await;
        }
    }

    async fn record_batch(&self, events: Vec<AuditEvent>) {
        let log_events: Vec<_> = events
            .into_iter()
            .filter_map(Self::serialize_event)
            .collect();
        self.put_events(log_events).await;
    }

    async fn flush(&self) {
        // CloudWatch writes are immediate — nothing to flush.
    }

    fn name(&self) -> &str {
        SINK_NAME
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::AuditAction;
    use crate::builder::AuditEventBuilder;
    use crate::fhir_model::AuditEventEntity;
    use crate::helpers::fhir_string;

    const BAD: u32 = 13;

    async fn run(events: Vec<u32>, on_bad: PutOutcome) -> (u64, Vec<Vec<u32>>) {
        let calls = Mutex::new(Vec::new());
        let calls_ref = &calls;
        let dropped = put_with_fallback(events, move |batch: Vec<u32>| async move {
            let outcome = if batch.contains(&BAD) {
                on_bad
            } else {
                PutOutcome::Accepted
            };
            calls_ref.lock().unwrap().push(batch);
            outcome
        })
        .await;
        (dropped, calls.into_inner().unwrap())
    }

    #[test]
    fn test_name() {
        assert_eq!(SINK_NAME, "cloudwatch");
    }

    #[test]
    fn test_event_serializes_to_valid_json() {
        let event = AuditEventBuilder::new("Device/hfs")
            .action(AuditAction::Read)
            .outcome("0")
            .resource("Patient", "123")
            .build();
        let json = CloudWatchLogsSink::event_json(event).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(parsed["id"].is_string());
        assert!(parsed["recorded"].is_string());
        assert!(!json.contains(limits::TRUNCATED_DETAIL));
    }

    #[test]
    fn test_oversized_event_is_truncated_before_batching() {
        let event = AuditEventBuilder::new("Device/hfs")
            .action(AuditAction::Execute)
            .resource("Patient", "big")
            .entity(AuditEventEntity {
                description: Some(fhir_string("x".repeat(4 * limits::MAX_EVENT_BYTES))),
                ..Default::default()
            })
            .build();
        let json = CloudWatchLogsSink::event_json(event).unwrap();
        assert!(json.len() <= limits::MAX_EVENT_BYTES);
        assert!(json.contains(limits::TRUNCATED_DETAIL));
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["entity"][0]["what"]["reference"], "Patient/big");
    }

    #[tokio::test]
    async fn test_accepted_batch_is_sent_once() {
        let (dropped, calls) = run(vec![1, 2, 3], PutOutcome::Refused).await;
        assert_eq!(dropped, 0);
        assert_eq!(calls, vec![vec![1, 2, 3]]);
    }

    #[tokio::test]
    async fn test_refused_batch_is_retried_singly_and_loses_one_event() {
        let (dropped, calls) = run(vec![1, BAD, 3], PutOutcome::Refused).await;
        assert_eq!(dropped, 1);
        assert_eq!(calls, vec![vec![1, BAD, 3], vec![1], vec![BAD], vec![3]]);
    }

    #[tokio::test]
    async fn test_unreachable_batch_is_not_retried() {
        let (dropped, calls) = run(vec![1, BAD, 3], PutOutcome::Unreachable).await;
        assert_eq!(dropped, 3);
        assert_eq!(calls.len(), 1);
    }

    #[tokio::test]
    async fn test_single_refused_event_is_not_sent_twice() {
        let (dropped, calls) = run(vec![BAD], PutOutcome::Refused).await;
        assert_eq!(dropped, 1);
        assert_eq!(calls, vec![vec![BAD]]);
    }

    #[tokio::test]
    async fn test_empty_batch_makes_no_call() {
        let (dropped, calls) = run(Vec::new(), PutOutcome::Refused).await;
        assert_eq!(dropped, 0);
        assert!(calls.is_empty());
    }
}
