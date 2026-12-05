//! REST-hook channel dispatcher.
//!
//! Delivers notification bundles via HTTP POST to the subscriber's endpoint.
//!
//! Endpoints that are, or resolve to, a loopback / private / link-local IP are
//! rejected unless `HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS=true`, and
//! redirects are never followed (see [`super::egress`]).

use async_trait::async_trait;
use helios_persistence::core::bulk_submit_input::{redact_url, redact_urls_in};
use reqwest::Client;
use tracing::{debug, warn};

use crate::channels::egress::{self, check_endpoint_host};
use crate::channels::{ChannelDispatcher, DispatchResult};
use crate::error::SubscriptionError;
use crate::manager::{ActiveSubscription, PayloadContent};

/// REST-hook channel implementation.
///
/// Uses an HTTP client to POST notification bundles to subscriber endpoints.
/// Supports custom headers and TLS enforcement for full-resource payloads.
pub struct RestHookChannel {
    client: Client,
    /// When `true`, delivery to private/loopback IPs is allowed. Default
    /// `false`; tests and local dev opt in.
    private_endpoints_allowed: bool,
}

impl RestHookChannel {
    /// Creates a new REST-hook channel with default HTTP client settings.
    pub fn new() -> Self {
        Self {
            client: egress::build_client(false),
            private_endpoints_allowed: false,
        }
    }

    /// Creates a new REST-hook channel with a custom HTTP client. The client
    /// brings its own DNS and redirect behaviour; literal private/loopback
    /// endpoint hosts are still refused unless
    /// [`with_private_endpoints_allowed`](Self::with_private_endpoints_allowed)
    /// says otherwise.
    pub fn with_client(client: Client) -> Self {
        Self {
            client,
            private_endpoints_allowed: false,
        }
    }

    /// Enable or disable delivery to private/loopback IPs
    /// (`HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS`). Replaces the HTTP client.
    pub fn with_private_endpoints_allowed(mut self, allowed: bool) -> Self {
        self.private_endpoints_allowed = allowed;
        self.client = egress::build_client(allowed);
        self
    }

    /// Sends a notification bundle to the given endpoint.
    async fn send(
        &self,
        subscription: &ActiveSubscription,
        bundle: &serde_json::Value,
    ) -> Result<DispatchResult, SubscriptionError> {
        let endpoint = subscription.channel.endpoint.as_deref().ok_or_else(|| {
            SubscriptionError::InvalidEndpoint {
                message: "rest-hook channel requires an endpoint".to_string(),
            }
        })?;

        // Enforce TLS for full-resource payloads.
        if subscription.channel.payload_content == PayloadContent::FullResource
            && !endpoint.starts_with("https://")
        {
            return Ok(DispatchResult::PermanentError(
                "full-resource payload requires HTTPS endpoint".to_string(),
            ));
        }

        // SSRF guard.
        if !self.private_endpoints_allowed {
            if let Some(reason) = check_endpoint_host(endpoint) {
                return Ok(DispatchResult::PermanentError(reason));
            }
            if let Some(reason) = egress::check_endpoint_resolution(endpoint).await {
                return Ok(DispatchResult::PermanentError(reason));
            }
        }

        let mut request = self
            .client
            .post(endpoint)
            .header("Content-Type", "application/fhir+json")
            .json(bundle);

        // Add custom headers from the subscription.
        for header in &subscription.channel.headers {
            if let Some((name, value)) = header.split_once(':') {
                let name = name.trim();
                let value = value.trim();
                if egress::is_refused_delivery_header(name) {
                    warn!(
                        subscription_id = %subscription.id,
                        header = %name,
                        "skipping a routing or framing Subscription header"
                    );
                    continue;
                }
                request = request.header(name, value);
            }
        }

        debug!(
            subscription_id = %subscription.id,
            endpoint = %redact_url(endpoint),
            "Dispatching rest-hook notification"
        );

        match request.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                if response.status().is_success() {
                    debug!(
                        subscription_id = %subscription.id,
                        status,
                        "Notification delivered successfully"
                    );
                    Ok(DispatchResult::Success)
                } else if response.status().is_client_error() {
                    warn!(
                        subscription_id = %subscription.id,
                        status,
                        "Notification delivery failed (client error)"
                    );
                    Ok(DispatchResult::PermanentError(format!("HTTP {status}")))
                } else if response.status().is_redirection() {
                    warn!(
                        subscription_id = %subscription.id,
                        status,
                        "Notification delivery failed (endpoint redirects; redirects are not followed)"
                    );
                    Ok(DispatchResult::PermanentError(format!(
                        "HTTP {status}: redirects are not followed"
                    )))
                } else {
                    warn!(
                        subscription_id = %subscription.id,
                        status,
                        "Notification delivery failed (server error)"
                    );
                    Ok(DispatchResult::RetryableError(format!("HTTP {status}")))
                }
            }
            Err(e) => {
                // reqwest's message ends with `for url (...)`, query included.
                let error = redact_urls_in(&e.to_string());
                if let Some(reason) = egress::blocked_resolution(&e) {
                    warn!(
                        subscription_id = %subscription.id,
                        reason = %reason,
                        "Notification delivery refused"
                    );
                    Ok(DispatchResult::PermanentError(reason))
                } else if e.is_timeout() {
                    warn!(
                        subscription_id = %subscription.id,
                        "Notification delivery timed out"
                    );
                    Ok(DispatchResult::RetryableError("timeout".to_string()))
                } else if e.is_connect() {
                    warn!(
                        subscription_id = %subscription.id,
                        error = %error,
                        "Connection failed"
                    );
                    Ok(DispatchResult::RetryableError(format!(
                        "connection error: {error}"
                    )))
                } else {
                    warn!(
                        subscription_id = %subscription.id,
                        error = %error,
                        "Notification delivery failed"
                    );
                    Ok(DispatchResult::RetryableError(error))
                }
            }
        }
    }
}

impl Default for RestHookChannel {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ChannelDispatcher for RestHookChannel {
    async fn dispatch(
        &self,
        subscription: &ActiveSubscription,
        notification_bundle: &serde_json::Value,
    ) -> Result<DispatchResult, SubscriptionError> {
        self.send(subscription, notification_bundle).await
    }

    async fn handshake(
        &self,
        subscription: &ActiveSubscription,
        handshake_bundle: &serde_json::Value,
    ) -> Result<DispatchResult, SubscriptionError> {
        self.send(subscription, handshake_bundle).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::{ChannelConfig, ChannelType, PayloadContent, SubscriptionStatusCode};
    use helios_fhir::FhirVersion;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_subscription(endpoint: &str, payload: PayloadContent) -> ActiveSubscription {
        ActiveSubscription {
            id: "sub-1".to_string(),
            topic_url: "http://example.org/topic/test".to_string(),
            status: SubscriptionStatusCode::Active,
            channel: ChannelConfig {
                channel_type: ChannelType::RestHook,
                endpoint: Some(endpoint.to_string()),
                payload_mime_type: Some("application/fhir+json".to_string()),
                payload_content: payload,
                headers: vec!["Authorization: Bearer test-token".to_string()],
                heartbeat_period: None,
                timeout: None,
                max_count: None,
            },
            filters: vec![],
            fhir_version: FhirVersion::default(),
            events_since_start: 0,
            consecutive_failures: 0,
            tenant_id: "test".to_string(),
        }
    }

    fn test_bundle() -> serde_json::Value {
        json!({"resourceType": "Bundle", "type": "history", "entry": []})
    }

    #[tokio::test]
    async fn test_successful_delivery() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/webhook"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let channel = RestHookChannel::new().with_private_endpoints_allowed(true);
        let sub = test_subscription(&format!("{}/webhook", server.uri()), PayloadContent::IdOnly);
        let result = channel.dispatch(&sub, &test_bundle()).await.unwrap();

        assert!(matches!(result, DispatchResult::Success));
    }

    #[tokio::test]
    async fn test_server_error_retryable() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/webhook"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let channel = RestHookChannel::new().with_private_endpoints_allowed(true);
        let sub = test_subscription(&format!("{}/webhook", server.uri()), PayloadContent::IdOnly);
        let result = channel.dispatch(&sub, &test_bundle()).await.unwrap();

        assert!(matches!(result, DispatchResult::RetryableError(_)));
    }

    #[tokio::test]
    async fn test_client_error_permanent() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/webhook"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let channel = RestHookChannel::new().with_private_endpoints_allowed(true);
        let sub = test_subscription(&format!("{}/webhook", server.uri()), PayloadContent::IdOnly);
        let result = channel.dispatch(&sub, &test_bundle()).await.unwrap();

        assert!(matches!(result, DispatchResult::PermanentError(_)));
    }

    #[tokio::test]
    async fn test_custom_headers_sent() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/webhook"))
            .and(wiremock::matchers::header(
                "Authorization",
                "Bearer test-token",
            ))
            .and(wiremock::matchers::header(
                "Content-Type",
                "application/fhir+json",
            ))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let channel = RestHookChannel::new().with_private_endpoints_allowed(true);
        let sub = test_subscription(&format!("{}/webhook", server.uri()), PayloadContent::IdOnly);
        let result = channel.dispatch(&sub, &test_bundle()).await.unwrap();

        assert!(matches!(result, DispatchResult::Success));
    }

    #[tokio::test]
    async fn test_tls_enforcement_for_full_resource() {
        let channel = RestHookChannel::new().with_private_endpoints_allowed(true);
        let sub = test_subscription(
            "http://insecure.example.com/webhook",
            PayloadContent::FullResource,
        );
        let result = channel.dispatch(&sub, &test_bundle()).await.unwrap();

        assert!(matches!(result, DispatchResult::PermanentError(_)));
        if let DispatchResult::PermanentError(msg) = result {
            assert!(msg.contains("HTTPS"));
        }
    }

    #[tokio::test]
    async fn test_tls_not_required_for_id_only() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/webhook"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let channel = RestHookChannel::new().with_private_endpoints_allowed(true);
        // MockServer uses HTTP, which is fine for id-only.
        let sub = test_subscription(&format!("{}/webhook", server.uri()), PayloadContent::IdOnly);
        let result = channel.dispatch(&sub, &test_bundle()).await.unwrap();

        assert!(matches!(result, DispatchResult::Success));
    }

    #[tokio::test]
    async fn test_handshake_success() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/webhook"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let channel = RestHookChannel::new().with_private_endpoints_allowed(true);
        let sub = test_subscription(&format!("{}/webhook", server.uri()), PayloadContent::IdOnly);
        let bundle = test_bundle();
        let result = channel.handshake(&sub, &bundle).await.unwrap();

        assert!(matches!(result, DispatchResult::Success));
    }

    #[tokio::test]
    async fn connection_error_message_redacts_endpoint_query() {
        let channel = RestHookChannel::new().with_private_endpoints_allowed(true);
        let sub = test_subscription(
            "http://127.0.0.1:1/webhook?token=QUERYSECRET",
            PayloadContent::IdOnly,
        );
        let result = channel.dispatch(&sub, &test_bundle()).await.unwrap();

        let DispatchResult::RetryableError(msg) = result else {
            panic!("expected a retryable error, got {result:?}");
        };
        assert!(!msg.contains("QUERYSECRET"), "{msg}");
        assert!(msg.contains("127.0.0.1:1/webhook"), "{msg}");
    }

    #[tokio::test]
    async fn test_connection_error() {
        let channel = RestHookChannel::new().with_private_endpoints_allowed(true);
        // Use a port that nothing is listening on.
        let sub = test_subscription("http://127.0.0.1:1/webhook", PayloadContent::IdOnly);
        let result = channel.dispatch(&sub, &test_bundle()).await.unwrap();

        assert!(matches!(result, DispatchResult::RetryableError(_)));
    }

    #[tokio::test]
    async fn test_missing_endpoint() {
        let channel = RestHookChannel::new().with_private_endpoints_allowed(true);
        let mut sub = test_subscription("http://example.com/webhook", PayloadContent::IdOnly);
        sub.channel.endpoint = None;

        let result = channel.dispatch(&sub, &test_bundle()).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn loopback_endpoints_are_refused_unless_private_endpoints_are_allowed() {
        let server = MockServer::start().await;
        let port = server.address().port();
        let channel = RestHookChannel::new();

        for endpoint in [
            format!("http://127.0.0.1:{port}/hook"),
            format!("http://[::1]:{port}/hook"),
            // Not an IP literal: refused when the name resolves.
            format!("http://localhost:{port}/hook"),
        ] {
            let sub = test_subscription(&endpoint, PayloadContent::IdOnly);
            let result = channel.dispatch(&sub, &test_bundle()).await.unwrap();
            match result {
                DispatchResult::PermanentError(msg) => {
                    assert!(msg.contains("private/loopback IP"), "{endpoint}: {msg}")
                }
                other => panic!("{endpoint}: expected PermanentError, got {other:?}"),
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A redirect would carry the Subscription's headers to a host nobody
    /// checked.
    #[tokio::test]
    async fn redirect_is_a_permanent_error_and_is_not_followed() {
        let target = MockServer::start().await;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("Location", format!("{}/elsewhere", target.uri())),
            )
            .mount(&server)
            .await;

        let channel = RestHookChannel::new().with_private_endpoints_allowed(true);
        let mut sub = test_subscription(&format!("{}/hook", server.uri()), PayloadContent::IdOnly);
        sub.channel.headers = vec!["X-Api-Key: receiver-secret".to_string()];
        let result = channel.dispatch(&sub, &test_bundle()).await.unwrap();
        match result {
            DispatchResult::PermanentError(msg) => {
                assert!(msg.contains("redirects are not followed"), "{msg}")
            }
            other => panic!("expected PermanentError, got {other:?}"),
        }
        assert!(target.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_host_header_does_not_reach_the_receiver() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let channel = RestHookChannel::new().with_private_endpoints_allowed(true);
        let mut sub = test_subscription(&format!("{}/hook", server.uri()), PayloadContent::IdOnly);
        sub.channel.headers = vec![
            "Host: internal-admin.example".to_string(),
            "X-Api-Key: receiver-secret".to_string(),
        ];
        let result = channel.dispatch(&sub, &test_bundle()).await.unwrap();
        assert!(matches!(result, DispatchResult::Success), "{result:?}");

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let host = requests[0].headers.get("host").unwrap().to_str().unwrap();
        assert_ne!(host, "internal-admin.example");
        assert_eq!(
            requests[0].headers.get("x-api-key").unwrap(),
            "receiver-secret"
        );
    }

    #[tokio::test]
    async fn forwarding_and_rewrite_headers_do_not_reach_the_receiver() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let channel = RestHookChannel::new().with_private_endpoints_allowed(true);
        let mut sub = test_subscription(&format!("{}/hook", server.uri()), PayloadContent::IdOnly);
        sub.channel.headers = vec![
            "Forwarded: for=127.0.0.1;host=internal-admin.example".to_string(),
            "X-Forwarded-For: 127.0.0.1".to_string(),
            "X-Forwarded-Host: internal-admin.example".to_string(),
            "X-Forwarded-Proto: https".to_string(),
            "X-Forwarded-Port: 443".to_string(),
            "X-Forwarded-Prefix: /admin".to_string(),
            "X-Real-IP: 127.0.0.1".to_string(),
            "X-Original-URL: /admin".to_string(),
            "X-Rewrite-URL: /admin".to_string(),
            "X-HTTP-Method-Override: DELETE".to_string(),
            "X-Method-Override: DELETE".to_string(),
            "X-HTTP-Method: DELETE".to_string(),
            "X-Api-Key: receiver-secret".to_string(),
        ];
        let result = channel.dispatch(&sub, &test_bundle()).await.unwrap();
        assert!(matches!(result, DispatchResult::Success), "{result:?}");

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        for name in [
            "forwarded",
            "x-forwarded-for",
            "x-forwarded-host",
            "x-forwarded-proto",
            "x-forwarded-port",
            "x-forwarded-prefix",
            "x-real-ip",
            "x-original-url",
            "x-rewrite-url",
            "x-http-method-override",
            "x-method-override",
            "x-http-method",
        ] {
            assert!(requests[0].headers.get(name).is_none(), "{name}");
        }
        assert_eq!(
            requests[0].headers.get("x-api-key").unwrap(),
            "receiver-secret"
        );
    }
}
