//! Process-level Prometheus metrics for authentication (#2704).
//!
//! One counter: authenticated requests whose token carried no tenant claim
//! and were therefore served from the default tenant. In a multi-tenant
//! deployment that expects every user token to carry the claim, a rising
//! count means the claim is not reaching the server (a misnamed
//! `HFS_AUTH_TENANT_CLAIM`, an identity-provider mapper that omits it).
//!
//! `/metrics` is public (see [`crate::metrics`]), so the counter has no
//! labels: no subject, no tenant. The subject is in the debug log event.
//!
//! Safe to call without an installed recorder: the [`metrics`] facade then
//! records into its no-op recorder.

/// Counter: authenticated requests bound to the default tenant because the
/// token carried no tenant claim.
pub(crate) const TENANT_CLAIM_FALLBACK: &str = "auth_tenant_claim_fallback_total";

/// Count one authenticated request served from the default tenant for want of
/// a tenant claim.
pub fn record_tenant_claim_fallback() {
    metrics::counter!(TENANT_CLAIM_FALLBACK).increment(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_without_a_recorder_does_not_panic() {
        record_tenant_claim_fallback();
    }

    #[test]
    fn the_counter_renders_without_identifying_labels() {
        let recorder = crate::metrics::builder("test").build_recorder();
        let handle = recorder.handle();
        metrics::with_local_recorder(&recorder, || {
            record_tenant_claim_fallback();
            record_tenant_claim_fallback();
        });
        let text = handle.render();

        let line = text
            .lines()
            .find(|line| line.starts_with(TENANT_CLAIM_FALLBACK))
            .unwrap_or_else(|| {
                panic!(
                    "counter missing:
{text}"
                )
            });
        assert!(line.ends_with(" 2"), "{line}");
        if let Some((_, labels)) = line.split_once('{') {
            let labels = labels.split_once('}').map(|(l, _)| l).unwrap_or(labels);
            for label in labels.split(',') {
                let key = label.split_once('=').map(|(k, _)| k).unwrap_or(label);
                assert_eq!(key, "service", "unexpected label in: {line}");
            }
        }
    }
}
