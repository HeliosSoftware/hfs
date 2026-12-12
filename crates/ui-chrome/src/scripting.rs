//! Which script a web UI page may run, and where its styles, fonts and
//! frames may come from.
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
//! The same policy keeps an injected element from loading a stylesheet, a
//! font or a frame from another origin (#3679). The pages load one
//! stylesheet and two fonts, all from the asset route, and hold no frame.
//!
//! Images, connections and form targets are deliberately left alone, and
//! there is no `default-src`, which would restrict them:
//!
//! - a signed-in user's avatar is the URL of the `picture` claim, on an
//!   origin the server does not know;
//! - the search results follow the paging links of a Bundle, which name
//!   the server's configured base URL, not always the page's origin;
//! - signing out redirects the form post to the identity provider, and
//!   Chrome applies `form-action` to that redirect.

/// The `Content-Security-Policy` value each host crate sets on every
/// response of its UI router, next to the framing policy.
///
/// - `script-src 'self'`: script runs only from files of the serving
///   origin; inline script, inline handlers and `eval` are refused.
/// - `object-src 'none'`: no plugin content.
/// - `base-uri 'none'`: an injected `<base>` cannot re-aim the relative
///   script URLs at another origin's path.
/// - `style-src 'self' 'unsafe-inline'`: a stylesheet loads only from the
///   serving origin. Inline styles stay allowed: the templates use `style`
///   attributes, and htmx and the code editor insert `<style>` elements.
/// - `font-src 'self'`: a font loads only from the serving origin.
/// - `frame-src 'none'`: a page shows no frame.
pub const SCRIPT_POLICY: &str = "script-src 'self'; object-src 'none'; base-uri 'none'; \
    style-src 'self' 'unsafe-inline'; font-src 'self'; frame-src 'none'";

/// Whether a `Content-Security-Policy` header value sets `directive`.
///
/// Directive names are compared whole and without regard to case, so
/// `script-src-elem` does not count as `script-src`. A value that joins
/// several policies with commas is searched in full.
pub fn sets_directive(header_value: &str, directive: &str) -> bool {
    header_value.split([';', ',']).any(|part| {
        part.split_ascii_whitespace()
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case(directive))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directive_is_found_by_its_whole_name() {
        assert!(sets_directive("script-src 'self'", "script-src"));
        assert!(sets_directive(
            "default-src 'self';Script-Src 'none'",
            "script-src"
        ));
        assert!(sets_directive("script-src", "script-src"));
        assert!(sets_directive(
            "default-src 'self', frame-ancestors 'none'",
            "frame-ancestors"
        ));
    }

    #[test]
    fn a_longer_directive_name_or_a_source_is_not_a_match() {
        assert!(!sets_directive("script-src-elem 'self'", "script-src"));
        assert!(!sets_directive(
            "script-src-attr 'none'; script-src-elem 'self'",
            "script-src"
        ));
        assert!(!sets_directive(
            "report-to script-src; default-src 'self'",
            "script-src"
        ));
        assert!(!sets_directive("", "script-src"));
    }

    #[test]
    fn the_policy_restricts_no_image_connection_or_form_target() {
        for left_alone in ["default-src", "img-src", "connect-src", "form-action"] {
            assert!(!sets_directive(SCRIPT_POLICY, left_alone), "{left_alone}");
        }
        for set in [
            "script-src",
            "object-src",
            "base-uri",
            "style-src",
            "font-src",
            "frame-src",
        ] {
            assert!(sets_directive(SCRIPT_POLICY, set), "{set}");
        }
    }
}
