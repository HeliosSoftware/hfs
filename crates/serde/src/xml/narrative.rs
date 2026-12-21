//! Narrative (`text.div`) content for FHIR XML output.
//!
//! In FHIR XML the narrative is the one place where a string from a resource
//! is written as markup instead of as an attribute value. The string comes
//! from whoever wrote the resource, and a browser that opens the XML response
//! renders XHTML-namespace elements in it, scripts included
//! (GHSA-h2vw-29cv-v5v5). [`sanitize_narrative_div`] therefore rebuilds the
//! markup from an allowlist and never copies it through.
//!
//! The allowlist follows the FHIR narrative rules (`txt-1`): the basic HTML
//! formatting elements, `<a>`, images and inline `style` attributes; no
//! scripts, forms, frames, objects, external stylesheets or event attributes.

use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};
use quick_xml::{Reader, Writer, XmlVersion};

/// The namespace every narrative element is in.
pub const XHTML_NAMESPACE: &str = "http://www.w3.org/1999/xhtml";

/// Elements a narrative may contain. XHTML names are case-sensitive, so
/// `<SCRIPT>` is not a script, and it is not on this list either.
const ALLOWED_ELEMENTS: &[&str] = &[
    "a",
    "abbr",
    "acronym",
    "address",
    "area",
    "b",
    "bdo",
    "big",
    "blockquote",
    "br",
    "caption",
    "cite",
    "code",
    "col",
    "colgroup",
    "dd",
    "del",
    "dfn",
    "div",
    "dl",
    "dt",
    "em",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "i",
    "img",
    "ins",
    "kbd",
    "li",
    "map",
    "ol",
    "p",
    "pre",
    "q",
    "s",
    "samp",
    "small",
    "span",
    "strong",
    "sub",
    "sup",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "tr",
    "tt",
    "u",
    "ul",
    "var",
];

/// Elements dropped together with everything inside them: their content is
/// code, a stylesheet or another document, not text of the narrative. Compared
/// without regard to case. Any other element that is not allowed is dropped
/// alone and its content kept.
const DROPPED_WITH_CONTENT: &[&str] = &[
    "applet", "embed", "frame", "frameset", "head", "iframe", "math", "noframes", "noscript",
    "object", "script", "style", "svg", "template", "title",
];

/// Attributes allowed on every element.
const GLOBAL_ATTRIBUTES: &[&str] = &[
    "abbr",
    "accesskey",
    "align",
    "axis",
    "char",
    "charoff",
    "class",
    "colspan",
    "dir",
    "headers",
    "id",
    "lang",
    "rowspan",
    "scope",
    "span",
    "style",
    "tabindex",
    "title",
    "valign",
    "width",
    "xml:lang",
];

/// Attributes allowed on one element only.
const ELEMENT_ATTRIBUTES: &[(&str, &[&str])] = &[
    ("a", &["href", "name"]),
    (
        "area",
        &["alt", "coords", "href", "nohref", "shape", "target"],
    ),
    (
        "img",
        &[
            "alt", "border", "height", "ismap", "longdesc", "src", "usemap",
        ],
    ),
    ("map", &["name"]),
    ("ol", &["start", "type"]),
    (
        "table",
        &[
            "border",
            "cellpadding",
            "cellspacing",
            "frame",
            "rules",
            "summary",
        ],
    ),
    ("td", &["height", "nowrap"]),
    ("th", &["height", "nowrap"]),
];

/// Attributes whose value is a URL.
const URL_ATTRIBUTES: &[&str] = &["href", "longdesc", "src", "usemap"];

/// URL schemes a narrative link or image may use. A URL with no scheme is
/// relative and always allowed.
const ALLOWED_SCHEMES: &[&str] = &["http", "https", "ftp", "mailto", "tel", "urn"];

/// Image types an `<img src="data:…">` may carry. SVG is left out: it is a
/// document, not a bitmap.
const DATA_IMAGE_PREFIXES: &[&str] = &[
    "data:image/png",
    "data:image/jpeg",
    "data:image/jpg",
    "data:image/gif",
    "data:image/webp",
    "data:image/bmp",
];

/// Parts of a `style` value that ran code in browsers of the past, or that
/// hide one of those from this check. A plain `url(…)` is not among them: it
/// fetches an image and runs nothing, and generated narratives use it.
const STYLE_DENYLIST: &[&str] = &[
    "expression",
    "-moz-binding",
    "javascript:",
    "vbscript:",
    "@import",
    "\\",
    "/*",
];

/// Returns the narrative `div` to write into FHIR XML for the stored value
/// `raw`.
///
/// The result is always one well-formed `<div>` in the XHTML namespace, built
/// from the allowlist of this module:
///
/// - Elements that are not allowed are removed. Scripts, stylesheets, frames
///   and embedded objects go with their content; the content of any other
///   removed element stays.
/// - Attributes that are not allowed are removed, among them every `on*`
///   handler and every namespace declaration, as are links and images with a
///   scheme other than `http`, `https`, `ftp`, `mailto`, `tel` or `urn` (a `data:`
///   bitmap is allowed on `<img>`).
/// - Everything else is copied as it was typed, so a narrative with nothing
///   to remove is returned unchanged.
///
/// A value that is not a single XHTML `div` is not a narrative: malformed
/// XML, another root element or namespace, several top-level elements, text
/// outside the root, or a document type, processing instruction or XML
/// declaration anywhere. It is written as the *text* of a `div`, so a reader
/// still sees what was stored and none of it is markup. That keeps one bad
/// resource from making a whole search `Bundle` unreadable as XML.
pub fn sanitize_narrative_div(raw: &str) -> String {
    sanitize(raw).unwrap_or_else(|| as_text(raw))
}

/// What became of an element that is open.
enum Open {
    /// Written; its end tag has to be written too.
    Kept,
    /// Left out, with its content written.
    Unwrapped,
}

/// The sanitized form of `raw`, or `None` when it is not a single XHTML `div`.
///
/// What is allowed is copied as it was typed, so a narrative with nothing to
/// remove comes back byte for byte. Only an element that loses an attribute
/// is written anew.
fn sanitize(raw: &str) -> Option<String> {
    let mut reader = Reader::from_str(raw);
    reader.config_mut().trim_text(false);

    let mut out = Writer::new(Vec::new());
    let mut open: Vec<Open> = Vec::new();
    // Depth inside an element dropped with its content; 0 outside one.
    let mut dropped_depth = 0usize;
    let mut root_seen = false;

    loop {
        // A read error is malformed XML, mismatched end tags included.
        match reader.read_event().ok()? {
            Event::Eof => break,
            Event::Decl(_) | Event::PI(_) | Event::DocType(_) => return None,
            // Inside a dropped element only the depth is tracked. `Empty`
            // opens nothing, so it does not deepen.
            Event::Start(_) if dropped_depth > 0 => dropped_depth += 1,
            Event::Empty(_) if dropped_depth > 0 => {}
            Event::End(_) if dropped_depth > 0 => dropped_depth -= 1,
            Event::Start(start) if open.is_empty() => {
                if std::mem::replace(&mut root_seen, true) {
                    return None;
                }
                let root = allowed_form(start, true)?;
                out.write_event(Event::Start(root)).ok()?;
                open.push(Open::Kept);
            }
            Event::Empty(start) if open.is_empty() => {
                if std::mem::replace(&mut root_seen, true) {
                    return None;
                }
                let root = allowed_form(start, true)?;
                out.write_event(Event::Empty(root)).ok()?;
            }
            Event::Start(start) => match classify(&start)? {
                Element::Allowed => {
                    let element = allowed_form(start, false)?;
                    out.write_event(Event::Start(element)).ok()?;
                    open.push(Open::Kept);
                }
                Element::Unwrapped => open.push(Open::Unwrapped),
                Element::Dropped => dropped_depth = 1,
            },
            Event::Empty(start) => {
                if let Element::Allowed = classify(&start)? {
                    let element = allowed_form(start, false)?;
                    out.write_event(Event::Empty(element)).ok()?;
                }
            }
            // The reader has checked that this end tag names the element it
            // closes.
            Event::End(end) => match open.pop()? {
                Open::Kept => out.write_event(Event::End(end)).ok()?,
                Open::Unwrapped => {}
            },
            Event::Text(text) => {
                let decoded = text.decode().ok()?;
                if open.is_empty() {
                    // Only whitespace may surround the root element.
                    if !decoded.trim().is_empty() {
                        return None;
                    }
                } else if dropped_depth > 0 {
                } else if is_xml_text(&decoded) && !decoded.contains("]]>") {
                    out.write_event(Event::Text(text)).ok()?;
                } else {
                    write_text(&mut out, &decoded)?;
                }
            }
            Event::CData(data) => {
                if open.is_empty() {
                    return None;
                }
                let decoded = data.decode().ok()?;
                if dropped_depth > 0 {
                } else if is_xml_text(&decoded) {
                    // Character data: nothing in the section is markup.
                    out.write_event(Event::CData(data)).ok()?;
                } else {
                    write_text(&mut out, &decoded)?;
                }
            }
            Event::GeneralRef(reference) => {
                if open.is_empty() {
                    return None;
                }
                // A character reference to no character is malformed.
                let character = reference.resolve_char_ref().ok()?;
                if dropped_depth > 0 {
                    continue;
                }
                let name = reference.decode().ok()?;
                match character {
                    Some(c) if is_xml_char(c) => {
                        out.write_event(Event::GeneralRef(reference)).ok()?;
                    }
                    // A reference to a character XML does not allow.
                    Some(_) => {}
                    None if PREDEFINED_ENTITIES.contains(&name.as_ref()) => {
                        out.write_event(Event::GeneralRef(reference)).ok()?;
                    }
                    // Common in narratives, although XML does not define it.
                    None if name == "nbsp" => write_text(&mut out, "\u{a0}")?,
                    // A parser of the response could not resolve any other
                    // name, so it is written out as it was typed.
                    None => write_text(&mut out, &format!("&{name};"))?,
                }
            }
            Event::Comment(comment) => {
                // `--` inside a comment is not well-formed, and a comment
                // carries no narrative, so such a comment is left out.
                let decoded = comment.decode().ok()?;
                if !open.is_empty()
                    && dropped_depth == 0
                    && is_xml_text(&decoded)
                    && !decoded.contains("--")
                    && !decoded.ends_with('-')
                {
                    out.write_event(Event::Comment(comment)).ok()?;
                }
            }
        }
    }

    // Every element must be closed, and there must have been a root.
    if !root_seen || !open.is_empty() || dropped_depth > 0 {
        return None;
    }
    String::from_utf8(out.into_inner()).ok()
}

/// `raw` as the text of a `div`: nothing in it is markup.
fn as_text(raw: &str) -> String {
    let mut out = Writer::new(Vec::new());
    let written = (|| {
        let mut root = BytesStart::new("div");
        root.push_attribute(("xmlns", XHTML_NAMESPACE));
        out.write_event(Event::Start(root)).ok()?;
        write_text(&mut out, raw)?;
        out.write_event(Event::End(BytesEnd::new("div"))).ok()
    })();
    written
        .and_then(|()| String::from_utf8(out.into_inner()).ok())
        // Writing to a `Vec` does not fail; an empty `div` is the safe answer
        // if it ever does.
        .unwrap_or_else(|| format!("<div xmlns=\"{XHTML_NAMESPACE}\"/>"))
}

/// What to do with an element below the root.
enum Element {
    Allowed,
    Unwrapped,
    Dropped,
}

fn classify(start: &BytesStart<'_>) -> Option<Element> {
    let name = std::str::from_utf8(start.name().into_inner()).ok()?;
    if ALLOWED_ELEMENTS.contains(&name) {
        return Some(Element::Allowed);
    }
    // A prefixed name may be bound to any namespace, XHTML included, so
    // `<x:script>` is treated as the script it can be.
    let local = name.rsplit(':').next().unwrap_or(name);
    let foreign = name.contains(':') || declares_namespace(start);
    if foreign
        || DROPPED_WITH_CONTENT
            .iter()
            .any(|dropped| dropped.eq_ignore_ascii_case(local))
    {
        Some(Element::Dropped)
    } else {
        Some(Element::Unwrapped)
    }
}

/// Whether `start` declares a default namespace other than XHTML, which puts
/// it and its content outside the narrative.
fn declares_namespace(start: &BytesStart<'_>) -> bool {
    start.attributes().with_checks(false).any(|attribute| {
        attribute.is_ok_and(|attribute| {
            attribute.key.as_ref() == b"xmlns"
                && attribute
                    .normalized_value(XmlVersion::Implicit1_0)
                    .map_or(true, |value| value.as_ref() != XHTML_NAMESPACE)
        })
    })
}

/// The start tag to write for `source`, an element that is kept: `source`
/// itself when every attribute on it is allowed, and otherwise a new tag with
/// the allowed attributes, each once.
///
/// With `root`, `source` is the top-level element. It has to be a `div` in
/// the XHTML namespace, and the tag written always declares that namespace,
/// so a `div` that declared none is in it afterwards, as FHIR requires.
///
/// `None` when `source` is not well-formed, or is not an XHTML `div` where
/// the root is expected.
fn allowed_form<'a>(source: BytesStart<'a>, root: bool) -> Option<BytesStart<'a>> {
    let name = std::str::from_utf8(source.name().into_inner())
        .ok()?
        .to_string();
    if root && name != "div" {
        return None;
    }

    let mut element = BytesStart::new(name.clone());
    if root {
        element.push_attribute(("xmlns", XHTML_NAMESPACE));
    }
    // A literal `<` in an attribute value is not well-formed; writing the
    // tag anew escapes it.
    let mut changed = source.attributes_raw().contains(&b'<');
    let mut namespace_declared = false;
    let mut written: Vec<String> = Vec::new();

    for attribute in source.attributes().with_checks(false) {
        let attribute = attribute.ok()?;
        let key = std::str::from_utf8(attribute.key.as_ref()).ok()?;
        let value = attribute.normalized_value(XmlVersion::Implicit1_0);

        if root && key == "xmlns" {
            if value.ok()? != XHTML_NAMESPACE {
                return None;
            }
            changed |= std::mem::replace(&mut namespace_declared, true);
            continue;
        }
        // A value with an entity XML does not define is left out.
        let kept = value.ok().filter(|value| {
            attribute_allowed(&name, key)
                && !written.iter().any(|seen| seen == key)
                && if URL_ATTRIBUTES.contains(&key) {
                    url_allowed(value, name == "img" && key == "src")
                } else if key == "style" {
                    style_allowed(value)
                } else {
                    true
                }
        });
        match kept {
            Some(value) => {
                changed |= !is_xml_text(&value);
                element.push_attribute((key, xml_chars(&value).as_str()));
                written.push(key.to_string());
            }
            None => changed = true,
        }
    }

    if changed || (root && !namespace_declared) {
        Some(element)
    } else {
        Some(source)
    }
}

fn attribute_allowed(element: &str, attribute: &str) -> bool {
    GLOBAL_ATTRIBUTES.contains(&attribute)
        || ELEMENT_ATTRIBUTES
            .iter()
            .any(|(name, attributes)| *name == element && attributes.contains(&attribute))
}

/// Whether a link or image may point at `value`.
///
/// The value is read the way a browser reads it before it looks for the
/// scheme: tabs and line breaks are removed anywhere, and leading control
/// characters and spaces are skipped, so `java&#9;script:` and ` javascript:`
/// are both the `javascript` scheme.
fn url_allowed(value: &str, data_image: bool) -> bool {
    let url: String = value
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect::<String>()
        .trim_start_matches(|c: char| c <= ' ')
        .to_ascii_lowercase();

    // The scheme ends at the first `:` that comes before any `/`, `?` or `#`.
    let Some(end) = url.find([':', '/', '?', '#']) else {
        return true;
    };
    if !url[end..].starts_with(':') {
        return true;
    }
    let scheme = &url[..end];
    ALLOWED_SCHEMES.contains(&scheme)
        || (data_image
            && DATA_IMAGE_PREFIXES.iter().any(|prefix| {
                url.strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with([';', ',']))
            }))
}

fn style_allowed(value: &str) -> bool {
    let style = value.to_ascii_lowercase();
    !STYLE_DENYLIST.iter().any(|denied| style.contains(denied))
}

/// The entity names XML defines.
const PREDEFINED_ENTITIES: &[&str] = &["amp", "lt", "gt", "quot", "apos"];

/// Writes `text` as character data, escaped.
fn write_text(out: &mut Writer<Vec<u8>>, text: &str) -> Option<()> {
    let text = xml_chars(text);
    out.write_event(Event::Text(BytesText::new(&text))).ok()
}

/// `text` without the characters XML 1.0 does not allow in a document.
fn xml_chars(text: &str) -> String {
    text.chars().filter(|c| is_xml_char(*c)).collect()
}

fn is_xml_text(text: &str) -> bool {
    text.chars().all(is_xml_char)
}

/// Whether XML 1.0 allows `c` in a document.
fn is_xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{d7ff}' | '\u{e000}'..='\u{fffd}' | '\u{10000}'..)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPEN: &str = r#"<div xmlns="http://www.w3.org/1999/xhtml">"#;

    fn div(inner: &str) -> String {
        format!("{OPEN}{inner}</div>")
    }

    /// What is inside the root `div` of the sanitized form of `div(inner)`.
    fn inner(inner_markup: &str) -> String {
        let out = sanitize_narrative_div(&div(inner_markup));
        out.strip_prefix(OPEN)
            .and_then(|rest| rest.strip_suffix("</div>"))
            .unwrap_or_else(|| panic!("not a div: {out}"))
            .to_string()
    }

    #[test]
    fn ordinary_narrative_is_unchanged() {
        for narrative in [
            div("<p>Test content</p>"),
            div(r#"<p class="x" style="color: red">a <b>b</b> &amp; &lt;c&gt;</p>"#),
            div(
                r#"<table border="1"><thead><tr><th colspan="2">H</th></tr></thead><tbody><tr><td>1</td><td>2</td></tr></tbody></table>"#,
            ),
            div(r##"<a href="https://example.org/a?b=c#d">x</a><a href="#local" name="n">y</a>"##),
            div(r#"<img src="data:image/png;base64,iVBORw0KGgo=" alt="chart"/><br/>"#),
            div(r#"<p xml:lang="en" id="p1">line<br/>two</p>"#),
            div("<p\n  class='single'  title = \"a &gt; b\" >&#xA0;x&#39;s<br />\n</p>"),
            "<div\n xmlns=\"http://www.w3.org/1999/xhtml\" class=\"n\"><!-- c --><b>x</b></div>\n"
                .trim_end()
                .to_string(),
            r#"<div xmlns="http://www.w3.org/1999/xhtml"/>"#.to_string(),
        ] {
            assert_eq!(sanitize_narrative_div(&narrative), narrative);
        }
    }

    #[test]
    fn script_is_removed_with_its_content() {
        assert_eq!(inner("<p>a</p><script>alert(1)</script>"), "<p>a</p>");
        assert_eq!(inner(r#"<script src="https://evil.example/x.js"/>b"#), "b");
        assert_eq!(inner("<script><![CDATA[alert(1)]]></script>"), "");
    }

    #[test]
    fn dropped_depth_counts_nested_elements() {
        // The inner `</b>` must not end the dropped `<style>`.
        assert_eq!(
            inner("<style><b>x</b>body{display:none}<i/>y</style><p>kept</p>"),
            "<p>kept</p>"
        );
        assert_eq!(
            inner("<iframe><script>1</script><p>2</p></iframe>after"),
            "after"
        );
    }

    #[test]
    fn prefixed_and_foreign_namespace_elements_are_removed() {
        assert_eq!(
            inner(
                r#"<x:script xmlns:x="http://www.w3.org/1999/xhtml">alert(1)</x:script><p>a</p>"#
            ),
            "<p>a</p>"
        );
        assert_eq!(
            inner(
                r#"<svg xmlns="http://www.w3.org/2000/svg" onload="alert(1)"><text>t</text></svg>"#
            ),
            ""
        );
        // An allowed name in another namespace is not XHTML: the declaration
        // goes, so the element is the XHTML one.
        assert_eq!(
            inner(r#"<p xmlns="urn:other" xmlns:x="urn:x" x:onclick="1">a</p>"#),
            "<p>a</p>"
        );
        // An unknown element that changes the default namespace goes with
        // its content.
        assert_eq!(inner(r#"<foo xmlns="urn:other"><p>a</p></foo>b"#), "b");
    }

    #[test]
    fn unknown_elements_are_unwrapped() {
        assert_eq!(
            inner("<center><font color=\"red\">a</font> <p>b</p></center>"),
            "a <p>b</p>"
        );
        assert_eq!(
            inner("<form action=\"/x\"><input name=\"a\"/>label</form>"),
            "label"
        );
        // XHTML is case-sensitive: this is not a script, and not allowed.
        assert_eq!(inner("<P>a</P>"), "a");
        assert_eq!(inner("<SCRIPT>alert(1)</SCRIPT>"), "");
    }

    #[test]
    fn event_handlers_and_unknown_attributes_are_removed() {
        assert_eq!(
            inner(
                r#"<p onclick="alert(1)" ONCLICK="x" class="c" data-x="1" formaction="/x">a</p>"#
            ),
            r#"<p class="c">a</p>"#
        );
        assert_eq!(
            inner(r#"<img src="x.png" onerror="alert(1)" srcset="y"/>"#),
            r#"<img src="x.png"/>"#
        );
        // `href` belongs to `a` and `area` only.
        assert_eq!(inner(r#"<p href="https://e.example">a</p>"#), "<p>a</p>");
    }

    #[test]
    fn root_attributes_are_filtered() {
        assert_eq!(
            sanitize_narrative_div(
                r#"<div xmlns="http://www.w3.org/1999/xhtml" onclick="alert(1)" xmlns:x="urn:x" class="n">a</div>"#
            ),
            r#"<div xmlns="http://www.w3.org/1999/xhtml" class="n">a</div>"#
        );
    }

    #[test]
    fn duplicate_attributes_are_written_once() {
        assert_eq!(
            inner(r#"<p class="a" class="b">x</p>"#),
            r#"<p class="a">x</p>"#
        );
    }

    #[test]
    fn script_urls_are_removed() {
        for href in [
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            " javascript:alert(1)",
            "&#106;avascript:alert(1)",
            "java&#9;script:alert(1)",
            "java&#10;script:alert(1)",
            "&#1;javascript:alert(1)",
            "vbscript:msgbox(1)",
            "data:text/html,&lt;script&gt;alert(1)&lt;/script&gt;",
            "data:image/png;base64,AAAA",
            "file:///etc/passwd",
        ] {
            assert_eq!(
                inner(&format!(r#"<a href="{href}">x</a>"#)),
                "<a>x</a>",
                "{href}"
            );
        }
        for src in [
            "javascript:alert(1)",
            "data:image/svg+xml,&lt;svg/&gt;",
            "data:image/pngx,AAAA",
            "data:text/html;base64,AAAA",
        ] {
            assert_eq!(inner(&format!(r#"<img src="{src}"/>"#)), "<img/>", "{src}");
        }
    }

    #[test]
    fn ordinary_urls_are_kept() {
        for href in [
            "https://example.org/",
            "HTTP://example.org/",
            "ftp://ftp.example.org/x.xml",
            "mailto:a@example.org",
            "tel:+15551234",
            "urn:uuid:0c3151bd-1cbf-4d64-b04d-cd9187a4c6e0",
            "Patient/123",
            "/fhir/Patient/123?_format=json",
            "#section",
            "page?time=12:30",
            "a/b:c",
        ] {
            assert_eq!(
                inner(&format!(r#"<a href="{href}">x</a>"#)),
                format!(r#"<a href="{href}">x</a>"#),
                "{href}"
            );
        }
    }

    #[test]
    fn style_that_could_run_code_is_removed() {
        for style in [
            "width: expression(alert(1))",
            "width: EXPRESSION(alert(1))",
            "-moz-binding: url(x.xml#x)",
            "background: url(javascript:alert(1))",
            "background: url( JavaScript:alert(1) )",
            "width: e\\78pression(alert(1))",
            "width: ex/**/pression(alert(1))",
        ] {
            assert_eq!(
                inner(&format!(r#"<p style="{style}">x</p>"#)),
                "<p>x</p>",
                "{style}"
            );
        }
        for style in [
            "text-align: right; font-weight: bold",
            "background-image: url(tbl_bck1.png)",
            "scroll-behavior: smooth",
        ] {
            assert_eq!(
                inner(&format!(r#"<td style="{style}">x</td>"#)),
                format!(r#"<td style="{style}">x</td>"#),
                "{style}"
            );
        }
    }

    #[test]
    fn comments_and_cdata_stay_what_they_are() {
        assert_eq!(inner("a<!-- note -->b"), "a<!-- note -->b");
        // Not well-formed as a comment, so left out.
        assert_eq!(inner("a<!-- x -- y -->b<!-- z --->c"), "abc");
        // A CDATA section is character data, whatever it spells.
        assert_eq!(
            inner("<p><![CDATA[<script>alert(1)</script> & more]]></p>"),
            "<p><![CDATA[<script>alert(1)</script> & more]]></p>"
        );
        assert_eq!(inner("<p><![CDATA[a\u{1}<b>]]></p>"), "<p>a&lt;b&gt;</p>");
    }

    #[test]
    fn entity_references_are_kept_resolved_or_written_as_text() {
        assert_eq!(
            inner("&#60;script&#x3e; &quot;&amp;&#xA0;&#39;"),
            "&#60;script&#x3e; &quot;&amp;&#xA0;&#39;"
        );
        assert_eq!(inner("a&nbsp;b"), "a\u{a0}b");
        assert_eq!(inner("&copy; &xxe;"), "&amp;copy; &amp;xxe;");
        assert_eq!(inner("a&#1;b&#xFFFF;c"), "abc");
    }

    #[test]
    fn characters_xml_does_not_allow_are_removed() {
        assert_eq!(inner("a\u{1}b\u{b}c\u{ffff}d"), "abcd");
        assert_eq!(inner("a]]>b"), "a]]&gt;b");
        assert_eq!(
            inner(r#"<p title="a<b" class="c">x</p>"#),
            r#"<p title="a&lt;b" class="c">x</p>"#
        );
        assert_eq!(
            inner("<p title=\"a\u{1}b\">x</p>"),
            r#"<p title="ab">x</p>"#
        );
    }

    #[test]
    fn root_without_a_namespace_gets_the_xhtml_one() {
        assert_eq!(
            sanitize_narrative_div("<div><p>a</p></div>"),
            div("<p>a</p>")
        );
        assert_eq!(
            sanitize_narrative_div(" <div/>\n"),
            r#"<div xmlns="http://www.w3.org/1999/xhtml"/>"#
        );
    }

    /// Everything that is not a single XHTML `div` comes back as text.
    #[test]
    fn a_value_that_is_not_one_xhtml_div_is_written_as_text() {
        for raw in [
            // Not a div.
            "<script xmlns=\"http://www.w3.org/1999/xhtml\">alert(1)</script>",
            "<x:div xmlns:x=\"http://www.w3.org/1999/xhtml\">a</x:div>",
            "<div xmlns=\"urn:other\">a</div>",
            "<DIV>a</DIV>",
            // More than the one element.
            "<div>a</div><div>b</div>",
            "<div>a</div><script>alert(1)</script>",
            "<div/><div/>",
            "text<div>a</div>",
            "<div>a</div>text",
            "<div>a</div>&amp;",
            "<div>a</div><![CDATA[x]]>",
            // Elements that close what is outside the narrative.
            "</div></text><id value=\"injected\"/><text><div>",
            "<div>a</div></text>",
            // Declarations and processing instructions, anywhere.
            "<?xml version=\"1.0\"?><div>a</div>",
            "<!DOCTYPE div [<!ENTITY x \"y\">]><div>&x;</div>",
            "<div><?xml-stylesheet href=\"x\"?></div>",
            "<div><!DOCTYPE x></div>",
            // Malformed.
            "<div><p>a</div>",
            "<div><p>a</p>",
            "<div",
            "<div>&#0;</div>",
            "<div>&#xD800;</div>",
            "just text",
            "",
        ] {
            let out = sanitize_narrative_div(raw);
            let text = out
                .strip_prefix(OPEN)
                .and_then(|rest| rest.strip_suffix("</div>"))
                .unwrap_or_else(|| panic!("not a div for {raw:?}: {out}"));
            assert!(
                !text.contains('<') && !text.contains('>'),
                "markup left in {out:?} for {raw:?}"
            );
            assert_eq!(
                quick_xml::escape::unescape(text).unwrap(),
                raw,
                "text of {out:?}"
            );
        }
    }

    /// Whatever goes in, what comes out parses as one `div` element holding
    /// only allowed elements and attributes.
    #[test]
    fn output_is_always_one_allowed_div() {
        for raw in [
            div("<p onclick=\"x\">a<script>b</script><u>c</u></p>"),
            div("<a href=\"javascript:x\"><img src=\"x\" onerror=\"y\"/></a>"),
            "<div><math><mi xlink:href=\"javascript:x\">a</mi></math></div>".to_string(),
            "</div><script>x</script>".to_string(),
            "<div>\"'&lt;&gt;</div>".to_string(),
        ] {
            let out = sanitize_narrative_div(&raw);
            let mut reader = Reader::from_str(&out);
            let mut depth = 0usize;
            let mut roots = 0usize;
            loop {
                match reader.read_event().expect("well-formed") {
                    Event::Eof => break,
                    Event::Start(e) | Event::Empty(e) if depth == 0 => {
                        roots += 1;
                        assert_eq!(e.name().as_ref(), b"div");
                        if !out.ends_with("/>") || out.contains("</div>") {
                            depth += 1;
                        }
                    }
                    Event::Start(e) => {
                        let name = String::from_utf8(e.name().as_ref().to_vec()).unwrap();
                        assert!(ALLOWED_ELEMENTS.contains(&name.as_str()), "{name}");
                        depth += 1;
                    }
                    Event::Empty(e) => {
                        let name = String::from_utf8(e.name().as_ref().to_vec()).unwrap();
                        assert!(ALLOWED_ELEMENTS.contains(&name.as_str()), "{name}");
                    }
                    Event::End(_) => depth -= 1,
                    Event::Text(_) | Event::GeneralRef(_) => {}
                    other => panic!("unexpected {other:?} in {out}"),
                }
            }
            assert_eq!(roots, 1, "{out}");
            assert_eq!(depth, 0, "{out}");
            assert!(!out.contains("javascript"), "{out}");
            assert!(
                !out.contains("onclick") && !out.contains("onerror"),
                "{out}"
            );
        }
    }
}
