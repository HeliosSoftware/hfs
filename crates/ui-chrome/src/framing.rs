//! Which pages may show a web UI inside a frame.
//!
//! A page that frames a UI can overlay it and steer the visitor's clicks onto
//! its one-click actions (clickjacking). Those clicks are same-origin
//! requests, so neither `Sec-Fetch-Site` checks nor `SameSite` cookies stop
//! them; only the browser refusing to render the frame does.
//!
//! [`FrameAncestors`] is the policy both products answer with: nobody by
//! default, or the origins an operator listed. It yields the two response
//! header values, and each host crate sets them on every response of its UI
//! router.

use std::fmt;

const SELF_SOURCE: &str = "'self'";

/// The pages allowed to frame a UI: none by default, or an explicit list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FrameAncestors {
    sources: Vec<String>,
}

/// An entry of a frame-ancestors list that is neither `self` nor an
/// `http(s)://host[:port]` origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidFrameAncestor(pub String);

impl fmt::Display for InvalidFrameAncestor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "`{}` is not `self` or an http(s)://host[:port] origin",
            self.0
        )
    }
}

impl std::error::Error for InvalidFrameAncestor {}

impl FrameAncestors {
    /// No page may frame the UI.
    pub fn none() -> Self {
        Self::default()
    }

    /// Parse an operator's list, separated by commas or whitespace.
    ///
    /// Each entry is `self` (the UI's own origin) or an exact origin such as
    /// `https://portal.example.org`. An empty list, or `none` on its own,
    /// allows nobody. Wildcards, paths, credentials and other schemes are
    /// refused, as is the whole list when any entry is.
    pub fn parse(list: &str) -> Result<Self, InvalidFrameAncestor> {
        let entries: Vec<&str> = list
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|entry| !entry.is_empty())
            .collect();
        if let [only] = entries.as_slice() {
            let keyword = only.trim_matches('\'');
            if keyword.eq_ignore_ascii_case("none") {
                return Ok(Self::none());
            }
        }
        let mut sources: Vec<String> = Vec::with_capacity(entries.len());
        for entry in entries {
            let source = parse_source(entry)?;
            if !sources.contains(&source) {
                sources.push(source);
            }
        }
        Ok(Self { sources })
    }

    /// Whether no page at all may frame the UI.
    pub fn is_none(&self) -> bool {
        self.sources.is_empty()
    }

    /// The `Content-Security-Policy` value: `frame-ancestors 'none'`, or the
    /// directive followed by the allowed sources.
    pub fn content_security_policy(&self) -> String {
        if self.sources.is_empty() {
            String::from("frame-ancestors 'none'")
        } else {
            format!("frame-ancestors {}", self.sources.join(" "))
        }
    }

    /// The `X-Frame-Options` value for browsers that predate
    /// `frame-ancestors`: `DENY` when nobody may frame the UI, `SAMEORIGIN`
    /// when only the UI's own origin may. A list naming another origin has no
    /// equivalent in that header, so there is no value to send.
    pub fn x_frame_options(&self) -> Option<&'static str> {
        match self.sources.as_slice() {
            [] => Some("DENY"),
            [only] if only == SELF_SOURCE => Some("SAMEORIGIN"),
            _ => None,
        }
    }
}

fn parse_source(entry: &str) -> Result<String, InvalidFrameAncestor> {
    let invalid = || InvalidFrameAncestor(entry.to_string());
    if entry.trim_matches('\'').eq_ignore_ascii_case("self") {
        return Ok(SELF_SOURCE.to_string());
    }
    if entry.contains(['*', ';', '\'', '"']) {
        return Err(invalid());
    }
    let url = url::Url::parse(entry).map_err(|_| invalid())?;
    let plain_origin = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|host| !host.is_empty())
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.path(), "" | "/")
        && url.query().is_none()
        && url.fragment().is_none();
    if !plain_origin {
        return Err(invalid());
    }
    Ok(url.origin().ascii_serialization())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_may_frame_the_ui_by_default() {
        let policy = FrameAncestors::default();
        assert!(policy.is_none());
        assert_eq!(policy.content_security_policy(), "frame-ancestors 'none'");
        assert_eq!(policy.x_frame_options(), Some("DENY"));
        assert_eq!(policy, FrameAncestors::none());
    }

    #[test]
    fn an_empty_list_and_none_allow_nobody() {
        for list in ["", "   ", ",", "none", "'none'", " NONE "] {
            let policy = FrameAncestors::parse(list).expect(list);
            assert!(policy.is_none(), "{list:?}");
        }
    }

    #[test]
    fn self_alone_maps_to_sameorigin() {
        for list in ["self", "'self'", "SELF"] {
            let policy = FrameAncestors::parse(list).expect(list);
            assert_eq!(policy.content_security_policy(), "frame-ancestors 'self'");
            assert_eq!(policy.x_frame_options(), Some("SAMEORIGIN"));
        }
    }

    #[test]
    fn listed_origins_are_normalised_and_drop_x_frame_options() {
        let policy = FrameAncestors::parse(
            "https://Portal.Example.org/, self\thttp://localhost:3000,https://portal.example.org:443",
        )
        .expect("valid list");
        assert_eq!(
            policy.content_security_policy(),
            "frame-ancestors https://portal.example.org 'self' http://localhost:3000"
        );
        assert_eq!(policy.x_frame_options(), None);
        assert!(!policy.is_none());
    }

    #[test]
    fn anything_but_self_or_a_plain_origin_is_refused() {
        for list in [
            "*",
            "https://*.example.org",
            "portal.example.org",
            "https://portal.example.org/app",
            "https://portal.example.org/?a=1",
            "https://portal.example.org/#top",
            "https://user:secret@portal.example.org",
            "ftp://portal.example.org",
            "data:text/html,x",
            "https://portal.example.org;script-src",
            "none self",
            "https://portal.example.org none",
        ] {
            assert!(FrameAncestors::parse(list).is_err(), "{list:?}");
        }
    }

    #[test]
    fn one_bad_entry_refuses_the_whole_list() {
        let err = FrameAncestors::parse("self, https://*.example.org").unwrap_err();
        assert_eq!(err, InvalidFrameAncestor("https://*.example.org".into()));
        assert!(err.to_string().contains("https://*.example.org"));
    }
}
