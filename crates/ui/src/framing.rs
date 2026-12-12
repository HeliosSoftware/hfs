//! Tells browsers which pages may show `/ui` inside a frame.
//!
//! A page that frames the UI can overlay it and steer a signed-in visitor's
//! clicks onto its one-click actions. Those clicks are same-origin requests,
//! so the cross-site write check does not see them; the browser has to refuse
//! to render the frame. Every response of the UI router therefore carries
//! `Content-Security-Policy: frame-ancestors …` and, where the policy has an
//! equivalent, `X-Frame-Options`.
//!
//! The same responses carry the script policy of
//! [`helios_ui_chrome::scripting`] as a second `Content-Security-Policy`
//! header, so a page runs script only from the UI's own origin. A browser
//! enforces every policy it is sent.
//!
//! They also carry the `X-Content-Type-Options` and `Referrer-Policy` values
//! of [`helios_ui_chrome::response_headers`] (#3648).

use std::sync::{Arc, RwLock};

use axum::{
    extract::Request,
    http::{HeaderMap, HeaderValue, header},
    middleware::Next,
    response::Response,
};
use helios_ui_chrome::{
    framing::FrameAncestors,
    response_headers,
    scripting::{SCRIPT_POLICY, sets_directive},
};

static FRAME_ANCESTORS: RwLock<Option<FrameAncestors>> = RwLock::new(None);

/// Install the pages allowed to frame the UI. Called once from the server's
/// startup, before the UI is mounted; the most recent call wins, and a router
/// mounted without one lets nobody frame it.
pub fn set_frame_ancestors(policy: FrameAncestors) {
    *FRAME_ANCESTORS
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(policy);
}

/// The policy a router mounted now answers with.
pub(crate) fn installed() -> FrameAncestors {
    FRAME_ANCESTORS
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .unwrap_or_default()
}

/// The response header values of one [`FrameAncestors`] policy.
#[derive(Debug, Clone)]
pub(crate) struct FramingHeaders {
    content_security_policy: HeaderValue,
    x_frame_options: Option<HeaderValue>,
}

impl FramingHeaders {
    pub(crate) fn new(policy: &FrameAncestors) -> Arc<Self> {
        let none = FrameAncestors::none();
        let headers = HeaderValue::from_str(&policy.content_security_policy())
            .map(|content_security_policy| Self {
                content_security_policy,
                x_frame_options: policy.x_frame_options().map(HeaderValue::from_static),
            })
            .unwrap_or_else(|_| Self {
                content_security_policy: HeaderValue::from_static("frame-ancestors 'none'"),
                x_frame_options: none.x_frame_options().map(HeaderValue::from_static),
            });
        Arc::new(headers)
    }

    /// Adds the framing policy, the script policy, `X-Content-Type-Options`
    /// and `Referrer-Policy` to a response. A `frame-ancestors` directive, a
    /// `script-src` directive or a value of one of the other three headers
    /// that the handler set itself is left as it is.
    /// Directive names are matched whole: a handler's `script-src-elem` is
    /// not a `script-src`, and the script policy is still added (#3679).
    fn apply(&self, headers: &mut HeaderMap) {
        let sets = |directive: &str| {
            headers
                .get_all(header::CONTENT_SECURITY_POLICY)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .any(|value| sets_directive(value, directive))
        };
        let sets_frame_ancestors = sets("frame-ancestors");
        let sets_script_src = sets("script-src");
        if !sets_frame_ancestors {
            headers.append(
                header::CONTENT_SECURITY_POLICY,
                self.content_security_policy.clone(),
            );
        }
        if !sets_script_src {
            headers.append(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(SCRIPT_POLICY),
            );
        }
        if let Some(value) = &self.x_frame_options {
            headers
                .entry(header::X_FRAME_OPTIONS)
                .or_insert_with(|| value.clone());
        }
        headers
            .entry(header::X_CONTENT_TYPE_OPTIONS)
            .or_insert(HeaderValue::from_static(
                response_headers::CONTENT_TYPE_OPTIONS,
            ));
        headers
            .entry(header::REFERRER_POLICY)
            .or_insert(HeaderValue::from_static(response_headers::REFERRER_POLICY));
    }
}

/// Middleware: stamps the framing policy, the script policy,
/// `X-Content-Type-Options` and `Referrer-Policy` on every response of the UI
/// router.
pub(crate) async fn restrict_framing(
    headers: Arc<FramingHeaders>,
    request: Request,
    next: Next,
) -> Response {
    let mut response = next.run(request).await;
    headers.apply(response.headers_mut());
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn applied(policy: &FrameAncestors, mut headers: HeaderMap) -> HeaderMap {
        FramingHeaders::new(policy).apply(&mut headers);
        headers
    }

    fn values(headers: &HeaderMap, name: header::HeaderName) -> Vec<String> {
        headers
            .get_all(name)
            .iter()
            .map(|value| value.to_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn the_default_policy_forbids_every_frame() {
        let headers = applied(&FrameAncestors::none(), HeaderMap::new());
        assert_eq!(
            values(&headers, header::CONTENT_SECURITY_POLICY),
            ["frame-ancestors 'none'", SCRIPT_POLICY]
        );
        assert_eq!(values(&headers, header::X_FRAME_OPTIONS), ["DENY"]);
    }

    #[test]
    fn a_listed_origin_is_named_and_x_frame_options_is_left_out() {
        let policy = FrameAncestors::parse("https://portal.example.org").unwrap();
        let headers = applied(&policy, HeaderMap::new());
        assert_eq!(
            values(&headers, header::CONTENT_SECURITY_POLICY),
            ["frame-ancestors https://portal.example.org", SCRIPT_POLICY]
        );
        assert!(headers.get(header::X_FRAME_OPTIONS).is_none());
    }

    #[test]
    fn an_unrelated_policy_of_the_handler_is_kept_and_ours_is_added() {
        let mut existing = HeaderMap::new();
        existing.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("default-src 'self'"),
        );
        let headers = applied(&FrameAncestors::none(), existing);
        assert_eq!(
            values(&headers, header::CONTENT_SECURITY_POLICY),
            [
                "default-src 'self'",
                "frame-ancestors 'none'",
                SCRIPT_POLICY
            ]
        );
    }

    #[test]
    fn a_script_policy_of_the_handler_is_not_doubled() {
        let mut existing = HeaderMap::new();
        existing.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("Script-Src 'none'"),
        );
        let headers = applied(&FrameAncestors::none(), existing);
        assert_eq!(
            values(&headers, header::CONTENT_SECURITY_POLICY),
            ["Script-Src 'none'", "frame-ancestors 'none'"]
        );
    }

    #[test]
    fn a_narrower_script_directive_of_the_handler_does_not_replace_the_script_policy() {
        for narrower in [
            "script-src-elem 'self'",
            "script-src-attr 'none'",
            "report-to script-src-endpoint",
        ] {
            let mut existing = HeaderMap::new();
            existing.insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(narrower),
            );
            let headers = applied(&FrameAncestors::none(), existing);
            assert_eq!(
                values(&headers, header::CONTENT_SECURITY_POLICY),
                [narrower, "frame-ancestors 'none'", SCRIPT_POLICY]
            );
        }
    }

    #[test]
    fn a_framing_decision_of_the_handler_is_not_overridden() {
        let mut existing = HeaderMap::new();
        existing.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("default-src 'self'; Frame-Ancestors 'self'"),
        );
        existing.insert(
            header::X_FRAME_OPTIONS,
            HeaderValue::from_static("SAMEORIGIN"),
        );
        let headers = applied(&FrameAncestors::none(), existing);
        assert_eq!(
            values(&headers, header::CONTENT_SECURITY_POLICY),
            ["default-src 'self'; Frame-Ancestors 'self'", SCRIPT_POLICY]
        );
        assert_eq!(values(&headers, header::X_FRAME_OPTIONS), ["SAMEORIGIN"]);
    }

    #[test]
    fn sniffing_is_refused_and_the_referrer_stays_on_the_origin() {
        let policy = FrameAncestors::parse("https://portal.example.org").unwrap();
        for policy in [FrameAncestors::none(), policy] {
            let headers = applied(&policy, HeaderMap::new());
            assert_eq!(
                values(&headers, header::X_CONTENT_TYPE_OPTIONS),
                ["nosniff"]
            );
            assert_eq!(values(&headers, header::REFERRER_POLICY), ["same-origin"]);
        }
    }

    #[test]
    fn a_sniffing_or_referrer_decision_of_the_handler_is_not_overridden() {
        let mut existing = HeaderMap::new();
        existing.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("sniff"),
        );
        existing.insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        );
        let headers = applied(&FrameAncestors::none(), existing);
        assert_eq!(values(&headers, header::X_CONTENT_TYPE_OPTIONS), ["sniff"]);
        assert_eq!(values(&headers, header::REFERRER_POLICY), ["no-referrer"]);
    }
}
