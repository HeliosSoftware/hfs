//! Which script a web UI page may run.
//!
//! Both UIs escape what they render, but one unescaped sink is enough to run
//! an attacker's script on the server's origin. [`SCRIPT_POLICY`] makes the
//! browser refuse it: script loads only from the UI's own origin, so an
//! inline `<script>`, an inline event handler, a `javascript:` URL and
//! `eval` are all blocked, wherever they came from.
//!
//! The pages are written to that rule. Every script is a file under the
//! UI's asset route, no template carries an event-handler attribute, and no
//! htmx attribute needs evaluation (`hx-on`, a `js:` value, a trigger
//! filter). `tests/script_policy.rs` holds the templates and scripts to it.
//!
//! Styles, images, fonts and connections are deliberately left alone: the
//! templates use `style` attributes, the editor injects its stylesheet, and
//! a signed-in user's avatar comes from the identity provider's origin.

/// The `Content-Security-Policy` value each host crate sets on every
/// response of its UI router, next to the framing policy.
///
/// - `script-src 'self'`: script runs only from files of the serving
///   origin; inline script, inline handlers and `eval` are refused.
/// - `object-src 'none'`: no plugin content.
/// - `base-uri 'none'`: an injected `<base>` cannot re-aim the relative
///   script URLs at another origin's path.
pub const SCRIPT_POLICY: &str = "script-src 'self'; object-src 'none'; base-uri 'none'";
