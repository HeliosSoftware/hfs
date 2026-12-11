//! Response headers both web UIs send on every response, next to the framing
//! policy and the script policy (#3648).
//!
//! Each host crate sets them on every response of its UI router, and leaves
//! a value the handler set itself as it is.

/// The `X-Content-Type-Options` value: the browser uses the `Content-Type`
/// the server sent and does not guess another one from the body.
pub const CONTENT_TYPE_OPTIONS: &str = "nosniff";

/// The `Referrer-Policy` value: a request to the UI's own origin carries the
/// full `Referer`, and a request to any other origin carries none. UI URLs
/// hold resource ids and search terms, so they are not sent to other sites.
///
/// `no-referrer` is not used. The version and tenant switchers read the
/// `Referer` of their own form post to return to the submitting page, and
/// under `no-referrer` a browser sends `Origin: null` on those posts.
pub const REFERRER_POLICY: &str = "same-origin";
