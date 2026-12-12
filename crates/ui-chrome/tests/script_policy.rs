//! Holds the templates and scripts of both web UIs to the script policy they
//! are served with (`helios_ui_chrome::scripting::SCRIPT_POLICY`).
//!
//! Under `script-src 'self'` a browser runs no inline `<script>`, no inline
//! event handler, no `javascript:` URL, no `eval` and no timer given a string
//! of code. A template or script
//! that needs one of them would not fail any server-side test: the page
//! would render and then quietly not work. These tests fail instead.

use std::fs;
use std::path::{Path, PathBuf};

fn crate_dir(relative: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
}

fn files_with_extension(dir: &Path, extension: &str, found: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|err| panic!("{}: {err}", dir.display()));
    for entry in entries {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            files_with_extension(&path, extension, found);
        } else if path.extension().is_some_and(|ext| ext == extension) {
            found.push(path);
        }
    }
}

fn templates() -> Vec<(PathBuf, String)> {
    let mut paths = Vec::new();
    for dir in ["templates", "../ui/templates", "../hts-ui/templates"] {
        files_with_extension(&crate_dir(dir), "html", &mut paths);
    }
    assert!(paths.len() > 20, "found only {} templates", paths.len());
    paths
        .into_iter()
        .map(|path| {
            let text = fs::read_to_string(&path).expect("template is UTF-8");
            (path, without_template_comments(&text))
        })
        .collect()
}

/// The template with its `{# … #}` comments removed: they never reach the
/// browser, and their prose may name the very things these tests refuse.
fn without_template_comments(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{#") {
        kept.push_str(&rest[..start]);
        match rest[start..].find("#}") {
            Some(end) => rest = &rest[start + end + 2..],
            None => return kept,
        }
    }
    kept.push_str(rest);
    kept
}

/// Whether `token` opens an event-handler attribute such as `onclick=`.
fn is_event_handler_attribute(token: &str) -> bool {
    let Some(name) = token.strip_prefix("on") else {
        return false;
    };
    let letters = name.chars().take_while(|c| c.is_ascii_lowercase()).count();
    letters > 0 && name[letters..].starts_with('=')
}

/// The first `setTimeout(` or `setInterval(` call in `script` whose first
/// argument is a string literal, which the browser would compile as code.
/// A timer given a variable that holds a string is not seen.
fn string_timer(script: &str) -> Option<&str> {
    for timer in ["setTimeout", "setInterval"] {
        for (at, _) in script.match_indices(timer) {
            let after_name = script[at + timer.len()..].trim_start();
            let Some(argument) = after_name.strip_prefix('(') else {
                continue;
            };
            if argument.trim_start().starts_with(['"', '\'', '`']) {
                let call = &script[at..];
                let shown = call
                    .char_indices()
                    .nth(40)
                    .map_or(call.len(), |(end, _)| end);
                return Some(&call[..shown]);
            }
        }
    }
    None
}

#[test]
fn every_script_element_loads_a_file_or_carries_json_data() {
    for (path, text) in templates() {
        for (at, _) in text.match_indices("<script") {
            let tag_end = text[at..].find('>').expect("script tag closes");
            let tag = &text[at..at + tag_end];
            assert!(
                tag.contains(" src=\"/ui/") || tag.contains("type=\"application/json\""),
                "{}: `{tag}>` would be refused by script-src 'self'",
                path.display()
            );
        }
    }
}

#[test]
fn no_template_uses_an_inline_event_handler_or_a_javascript_url() {
    for (path, text) in templates() {
        let lowered = text.to_ascii_lowercase();
        for token in lowered.split_whitespace() {
            assert!(
                !is_event_handler_attribute(token),
                "{}: inline event handler `{token}`",
                path.display()
            );
        }
        assert!(
            !lowered.contains("javascript:"),
            "{}: javascript: URL",
            path.display()
        );
    }
}

#[test]
fn no_htmx_attribute_needs_evaluation() {
    for (path, text) in templates() {
        for refused in ["hx-on", "hx-vars", "\"js:", "'js:"] {
            assert!(
                !text.contains(refused),
                "{}: `{refused}` makes htmx evaluate script",
                path.display()
            );
        }
        for (at, opening) in text.match_indices("hx-trigger=\"") {
            let value = &text[at + opening.len()..];
            let value = &value[..value.find('"').expect("hx-trigger value closes")];
            assert!(
                !value.contains('['),
                "{}: the trigger filter in `{value}` is compiled with Function()",
                path.display()
            );
        }
    }
}

#[test]
fn the_ui_scripts_evaluate_no_strings() {
    let mut scripts = Vec::new();
    files_with_extension(&crate_dir("../ui/assets"), "js", &mut scripts);
    scripts.retain(|path| {
        let vendored = path.components().any(|part| part.as_os_str() == "vendor")
            || path.file_name().is_some_and(|name| name == "htmx.min.js");
        !vendored
    });
    assert!(scripts.len() > 20, "found only {} scripts", scripts.len());
    for path in scripts {
        let text = fs::read_to_string(&path).expect("script is UTF-8");
        for refused in ["eval(", "new Function", "Function(\"", "Function('"] {
            assert!(
                !text.contains(refused),
                "{}: `{refused}` is refused by script-src 'self'",
                path.display()
            );
        }
        let timer = string_timer(&text);
        assert!(
            timer.is_none(),
            "{}: `{}` passes a timer a string, which script-src 'self' refuses",
            path.display(),
            timer.unwrap_or_default()
        );
    }
}

#[test]
fn a_timer_given_a_string_is_recognised() {
    assert_eq!(
        string_timer("x = 1; setTimeout(\"tick()\", 100);"),
        Some("setTimeout(\"tick()\", 100);")
    );
    assert!(string_timer("window.setInterval('poll()', 1000)").is_some());
    assert!(string_timer("setTimeout (\n  `refresh()`, 0)").is_some());
    assert!(string_timer("setTimeout(tick, 0); setInterval( \"poll()\", 5)").is_some());

    assert!(string_timer("setTimeout(function () { tick(\"a\"); }, 100)").is_none());
    assert!(string_timer("timer = setInterval(elapsed, 1000)").is_none());
    assert!(string_timer("window.setTimeout(\n  settle,\n  1000)").is_none());
    assert!(string_timer("clearTimeout(timer); var setTimeoutLabel = \"x\";").is_none());
}

#[test]
fn template_comments_are_dropped_and_handlers_are_recognised() {
    assert_eq!(without_template_comments("a{# onclick= #}b{# c"), "ab");
    assert!(is_event_handler_attribute("onclick=\"x()\""));
    assert!(is_event_handler_attribute("onerror=alert(1)>"));
    assert!(!is_event_handler_attribute("once"));
    assert!(!is_event_handler_attribute("on"));
    assert!(!is_event_handler_attribute("data-on=\"1\""));
}
