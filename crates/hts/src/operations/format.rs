//! Content-type negotiation and XML serialization for FHIR responses.
//!
//! FHIR servers SHOULD support both JSON (`application/fhir+json`) and XML
//! (`application/fhir+xml`) response formats.  The format is selected by:
//!
//! 1. The `_format` query parameter (takes precedence over the Accept header).
//! 2. The `Accept` request header.
//! 3. Default: JSON.
//!
//! # XML conversion
//!
//! All HTS handlers work with `serde_json::Value` internally.  The
//! [`json_to_fhir_xml`] function converts a FHIR JSON object to a valid FHIR
//! XML string by applying the standard JSON↔XML mapping rules:
//!
//! | JSON | XML |
//! |------|-----|
//! | `{"resourceType": "Foo", …}` | `<Foo xmlns="http://hl7.org/fhir">…</Foo>` |
//! | `{"field": "value"}` | `<field value="value"/>` |
//! | `{"field": true}` | `<field value="true"/>` |
//! | `{"field": {…}}` | `<field>…</field>` |
//! | `{"field": [{…}, {…}]}` | `<field>…</field><field>…</field>` |
//! | `{"field": {"resourceType": "X", …}}` | `<field><X>…</X></field>` |

use axum::Json;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use crate::error::HtsError;

// ── Format negotiation ─────────────────────────────────────────────────────────

/// The response serialization format requested by the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseFormat {
    Json,
    Xml,
}

/// Determine the response format from the `_format` query parameter and/or the
/// `Accept` header.
///
/// Priority:
/// 1. `_format` query parameter (`xml`, `json`, or MIME type containing `xml`/`json`)
/// 2. `Accept` header (any value containing `xml`)
/// 3. Default: JSON
pub fn negotiate_format(raw_query: Option<&str>, accept: Option<&str>) -> ResponseFormat {
    // 1. Check _format query param.
    if let Some(raw) = raw_query {
        for (k, v) in form_urlencoded::parse(raw.as_bytes()) {
            if k == "_format" {
                let v = v.as_ref();
                if v.contains("xml") {
                    return ResponseFormat::Xml;
                }
                if v.contains("json") {
                    return ResponseFormat::Json;
                }
            }
        }
    }

    // 2. Check Accept header.
    if let Some(accept) = accept {
        if accept.contains("xml") {
            return ResponseFormat::Xml;
        }
    }

    ResponseFormat::Json
}

// ── Response builder ───────────────────────────────────────────────────────────

/// Serialize `body` using the negotiated format and return an Axum response.
pub fn fhir_respond(body: Value, format: ResponseFormat) -> Response {
    match format {
        ResponseFormat::Json => Json(body).into_response(),
        ResponseFormat::Xml => {
            let xml = json_to_fhir_xml(&body);
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/fhir+xml; charset=utf-8")],
                xml,
            )
                .into_response()
        }
    }
}

/// The answer [`fhir_respond`] gives for JSON, from its text.
pub(crate) fn json_text_response(text: Vec<u8>) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], text).into_response()
}

/// An `io::Write` sink that only counts the bytes written to it.
struct ByteCount(usize);

impl std::io::Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// How many bytes `value` takes as compact JSON, without building the text.
/// `usize::MAX` when it cannot be serialized.
pub(crate) fn json_bytes(value: &impl serde::Serialize) -> usize {
    let mut counter = ByteCount(0);
    match serde_json::to_writer(&mut counter, value) {
        Ok(()) => counter.0,
        Err(_) => usize::MAX,
    }
}

/// `value` as compact JSON, or `None` when that takes more than `limit`
/// bytes. The text is dropped as soon as it passes the limit.
pub(crate) fn json_bytes_within(
    value: &impl serde::Serialize,
    limit: usize,
) -> Result<Option<Vec<u8>>, HtsError> {
    let mut out = Vec::new();
    Ok(append_json_within(&mut out, value, limit)?.map(|_| out))
}

/// Appends `value` to `out` as compact JSON and returns how many bytes that
/// took, or `None` when it takes more than `limit`. Nothing past the limit is
/// written; `out` then ends in the middle of the value.
pub(crate) fn append_json_within(
    out: &mut Vec<u8>,
    value: &impl serde::Serialize,
    limit: usize,
) -> Result<Option<usize>, HtsError> {
    struct Bounded<'a> {
        out: &'a mut Vec<u8>,
        room: usize,
        full: bool,
    }

    impl std::io::Write for Bounded<'_> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if buf.len() > self.room {
                self.full = true;
                return Err(std::io::Error::other("over the byte limit"));
            }
            self.room -= buf.len();
            self.out.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut bounded = Bounded {
        out,
        room: limit,
        full: false,
    };
    match serde_json::to_writer(&mut bounded, value) {
        Ok(()) => Ok(Some(limit - bounded.room)),
        Err(_) if bounded.full => Ok(None),
        Err(e) => Err(HtsError::Internal(format!(
            "JSON serialization failed: {e}"
        ))),
    }
}

// ── FHIR JSON → XML conversion ─────────────────────────────────────────────────

/// Convert a FHIR JSON value (a `serde_json::Value::Object` with a
/// `resourceType` key) to a FHIR XML string.
///
/// The output conforms to the FHIR XML format specification:
/// - The root element tag is the `resourceType` value.
/// - The FHIR namespace `xmlns="http://hl7.org/fhir"` is added to the root.
/// - Primitive fields (string, bool, number) serialize as `<field value="…"/>`.
/// - Complex fields (objects, arrays) serialize as nested elements.
/// - `null` fields are silently skipped.
/// - Nested FHIR resources (objects with a `resourceType` key) are wrapped in
///   a container element: `<field><ResourceType>…</ResourceType></field>`.
pub fn json_to_fhir_xml(value: &Value) -> String {
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
    if let Some(obj) = value.as_object() {
        let rt = obj
            .get("resourceType")
            .and_then(|v| v.as_str())
            .filter(|rt| is_xml_element_name(rt))
            .unwrap_or("Resource");
        out.push('<');
        out.push_str(rt);
        out.push_str(" xmlns=\"http://hl7.org/fhir\">");
        write_object_children(&mut out, obj);
        out.push_str("</");
        out.push_str(rt);
        out.push('>');
    }
    out
}

/// Append all child elements of a JSON object, skipping `resourceType` and
/// any key that cannot be an XML element name.
fn write_object_children(out: &mut String, obj: &serde_json::Map<String, Value>) {
    for (key, val) in obj {
        if key == "resourceType" || !is_xml_element_name(key) {
            continue;
        }
        write_value(out, key, val);
    }
}

/// Whether `name` can be spliced into an element tag as is: a letter or
/// underscore followed by letters, digits, `_`, `-` or `.`. Every FHIR
/// element and resource name satisfies this; stored JSON keys that do not
/// are left out of the XML form rather than written into the markup, and the
/// write paths refuse a resource that carries one.
pub(crate) fn is_xml_element_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Append the XML representation of a single `(name, value)` pair.
fn write_value(out: &mut String, name: &str, value: &Value) {
    match value {
        Value::Null => {} // omit null fields
        Value::Bool(b) => {
            out.push('<');
            out.push_str(name);
            out.push_str(" value=\"");
            out.push_str(if *b { "true" } else { "false" });
            out.push_str("\"/>");
        }
        Value::Number(n) => {
            out.push('<');
            out.push_str(name);
            out.push_str(" value=\"");
            out.push_str(&n.to_string());
            out.push_str("\"/>");
        }
        Value::String(s) => {
            out.push('<');
            out.push_str(name);
            out.push_str(" value=\"");
            out.push_str(&xml_escape(s));
            out.push_str("\"/>");
        }
        Value::Array(arr) => {
            // Each array element repeats the parent element name.
            for item in arr {
                write_value(out, name, item);
            }
        }
        Value::Object(obj) => {
            // Nested FHIR resource container: <name><ResourceType>…</ResourceType></name>
            if let Some(rt) = obj
                .get("resourceType")
                .and_then(|v| v.as_str())
                .filter(|rt| is_xml_element_name(rt))
            {
                out.push('<');
                out.push_str(name);
                out.push('>');
                out.push('<');
                out.push_str(rt);
                out.push('>');
                write_object_children(out, obj);
                out.push_str("</");
                out.push_str(rt);
                out.push_str("></");
                out.push_str(name);
                out.push('>');
            } else {
                // Plain complex element.
                out.push('<');
                out.push_str(name);
                out.push('>');
                write_object_children(out, obj);
                out.push_str("</");
                out.push_str(name);
                out.push('>');
            }
        }
    }
}

/// Escape a string for use as an XML 1.0 attribute value.
///
/// Markup characters become entity references. Tab, line feed and carriage
/// return become character references, so a parser's attribute-value
/// normalization does not turn them into spaces. Characters outside the
/// XML 1.0 `Char` production (C0 controls other than those three, U+FFFE and
/// U+FFFF) cannot appear in a document in any form and are written as U+FFFD.
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    push_xml_escaped(&mut out, s);
    out
}

/// Append `s` to `out` with the characters that are not valid in an XML
/// attribute value escaped.
pub(crate) fn push_xml_escaped(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\'' => out.push_str("&apos;"),
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            '\u{0}'..='\u{1F}' | '\u{FFFE}' | '\u{FFFF}' => out.push('\u{FFFD}'),
            other => out.push(other),
        }
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ── negotiate_format ───────────────────────────────────────────────────────

    #[test]
    fn format_default_is_json() {
        assert_eq!(negotiate_format(None, None), ResponseFormat::Json);
    }

    #[test]
    fn format_format_param_xml() {
        assert_eq!(
            negotiate_format(Some("_format=xml"), None),
            ResponseFormat::Xml
        );
    }

    #[test]
    fn format_format_param_fhir_xml() {
        assert_eq!(
            negotiate_format(Some("_format=application%2Ffhir%2Bxml"), None),
            ResponseFormat::Xml
        );
    }

    #[test]
    fn format_format_param_json_beats_xml_accept() {
        assert_eq!(
            negotiate_format(Some("_format=json"), Some("application/fhir+xml")),
            ResponseFormat::Json
        );
    }

    #[test]
    fn format_accept_header_xml() {
        assert_eq!(
            negotiate_format(None, Some("application/fhir+xml")),
            ResponseFormat::Xml
        );
    }

    #[test]
    fn format_accept_header_json() {
        assert_eq!(
            negotiate_format(None, Some("application/fhir+json")),
            ResponseFormat::Json
        );
    }

    // ── json_to_fhir_xml ───────────────────────────────────────────────────────

    #[test]
    fn xml_root_element_uses_resource_type() {
        let v = json!({"resourceType": "Parameters", "parameter": []});
        let xml = json_to_fhir_xml(&v);
        assert!(xml.contains("<Parameters xmlns=\"http://hl7.org/fhir\">"));
        assert!(xml.contains("</Parameters>"));
    }

    #[test]
    fn xml_primitive_string_becomes_value_attr() {
        let v = json!({"resourceType": "Parameters", "id": "abc"});
        let xml = json_to_fhir_xml(&v);
        assert!(xml.contains("<id value=\"abc\"/>"));
    }

    #[test]
    fn xml_primitive_bool_becomes_value_attr() {
        let v = json!({"resourceType": "Parameters", "active": true});
        let xml = json_to_fhir_xml(&v);
        assert!(xml.contains("<active value=\"true\"/>"));
    }

    #[test]
    fn xml_array_elements_repeated() {
        let v = json!({
            "resourceType": "Parameters",
            "parameter": [
                {"name": "result", "valueBoolean": true}
            ]
        });
        let xml = json_to_fhir_xml(&v);
        assert!(xml.contains("<parameter>"));
        assert!(xml.contains("</parameter>"));
    }

    #[test]
    fn xml_null_field_omitted() {
        let v = json!({"resourceType": "Parameters", "id": null, "status": "active"});
        let xml = json_to_fhir_xml(&v);
        assert!(!xml.contains("<id"));
        assert!(xml.contains("<status value=\"active\"/>"));
    }

    #[test]
    fn xml_special_chars_escaped_in_attr() {
        let v = json!({"resourceType": "Parameters", "url": "http://example.org/cs&test\"<>"});
        let xml = json_to_fhir_xml(&v);
        assert!(xml.contains("&amp;"));
        assert!(xml.contains("&quot;"));
        assert!(xml.contains("&lt;"));
        assert!(xml.contains("&gt;"));
    }

    #[test]
    fn xml_nested_resource_container() {
        let v = json!({
            "resourceType": "Bundle",
            "entry": [
                {
                    "resource": {
                        "resourceType": "Patient",
                        "id": "p1"
                    }
                }
            ]
        });
        let xml = json_to_fhir_xml(&v);
        assert!(xml.contains("<resource><Patient>"));
        assert!(xml.contains("</Patient></resource>"));
    }

    #[test]
    fn xml_keys_that_are_not_element_names_are_left_out() {
        let v = json!({
            "resourceType": "CodeSystem",
            "id": "demo",
            "not a name": "x",
            "a/><b": {"c": 1},
            "1starts": true,
            "title": "ok"
        });
        let xml = json_to_fhir_xml(&v);
        assert!(xml.contains("<id value=\"demo\"/>"));
        assert!(xml.contains("<title value=\"ok\"/>"));
        assert!(!xml.contains("not a name"));
        assert!(!xml.contains("<a/>"));
        assert!(!xml.contains("<b"));
        assert!(!xml.contains("1starts"));
    }

    #[test]
    fn xml_resource_type_that_is_not_an_element_name_falls_back() {
        let v = json!({"resourceType": "Code System/>", "id": "demo"});
        let xml = json_to_fhir_xml(&v);
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?><Resource xmlns="));
        assert!(xml.ends_with("</Resource>"));

        let nested = json!({
            "resourceType": "Bundle",
            "entry": [{"resource": {"resourceType": "<x>", "id": "p1"}}]
        });
        let xml = json_to_fhir_xml(&nested);
        assert!(xml.contains("<resource><id value=\"p1\"/></resource>"));
        assert!(!xml.contains("<x>"));
    }

    #[test]
    fn xml_element_name_rule() {
        assert!(is_xml_element_name("id"));
        assert!(is_xml_element_name("valueCodeableConcept"));
        assert!(is_xml_element_name("_id"));
        assert!(is_xml_element_name("a-b.c"));
        assert!(!is_xml_element_name(""));
        assert!(!is_xml_element_name("9x"));
        assert!(!is_xml_element_name("a b"));
        assert!(!is_xml_element_name("a:b"));
        assert!(!is_xml_element_name("a<b"));
    }

    #[test]
    fn xml_tab_and_line_breaks_become_character_references() {
        let v = json!({"resourceType": "CodeSystem", "title": "line1\nline2\ttab\rend"});
        let xml = json_to_fhir_xml(&v);
        assert!(xml.contains("<title value=\"line1&#10;line2&#9;tab&#13;end\"/>"));
        assert!(!xml.contains('\n'));
        assert!(!xml.contains('\t'));
        assert!(!xml.contains('\r'));
    }

    #[test]
    fn xml_forbidden_control_characters_are_replaced() {
        let v = json!({"resourceType": "CodeSystem", "title": "bell\u{1}here"});
        let xml = json_to_fhir_xml(&v);
        assert!(xml.contains("<title value=\"bell\u{FFFD}here\"/>"));
        assert!(!xml.contains('\u{1}'));
    }

    #[test]
    fn xml_escape_output_holds_only_xml_chars() {
        let mut input = String::new();
        for code in 0u32..=0x20 {
            input.push(char::from_u32(code).unwrap());
        }
        input.push_str("\u{7F}\u{85}\u{D7FF}\u{E000}\u{FFFD}\u{FFFE}\u{FFFF}\u{10000}\u{10FFFF}");

        let escaped = xml_escape(&input);
        assert!(escaped.chars().all(|c| matches!(
            c,
            '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}'
        )));
        assert_eq!(escaped.matches('\u{FFFD}').count(), 32);
        assert!(escaped.contains("&#9;"));
        assert!(escaped.contains("&#10;"));
        assert!(escaped.contains("&#13;"));
        assert!(
            escaped.ends_with(
                " \u{7F}\u{85}\u{D7FF}\u{E000}\u{FFFD}\u{FFFD}\u{FFFD}\u{10000}\u{10FFFF}"
            )
        );
    }

    #[test]
    fn xml_escape_leaves_ordinary_text_alone() {
        assert_eq!(xml_escape("Señor 日本語 😀 a-b"), "Señor 日本語 😀 a-b");
        assert_eq!(xml_escape("a&b'c"), "a&amp;b&apos;c");
    }
}
