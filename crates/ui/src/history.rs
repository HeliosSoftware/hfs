//! History & Versions diff rendering (#236).
//!
//! The decision is recorded in `crates/ui/docs/history-diff-rendering.md`; this is the
//! prototype Steve asked for on PR #246. It renders the difference between two
//! versions of a resource — from `_history` — **server-side, in two layers**,
//! into an Askama template. No client-side diff library, and the essence (the
//! diff itself) is computed here, not in the browser.
//!
//! - **Semantic layer** — [`json_patch::diff`], a default-feature dependency
//!   already in the workspace, and the exact inverse of the RFC 6902 patches
//!   the FHIR `PATCH` interaction already applies. Rendered as a field-level
//!   change list (`replace /name/0/family  Smith → Smythe`).
//! - **Textual layer** — [`similar`] with word-level inline highlighting over
//!   the pretty-printed JSON of both versions. `similar` has no HTML formatter,
//!   so the changes are iterated into template rows — which is what the crate's
//!   no-embedded-markup stance wants anyway.
//!
//! `meta.versionId` / `meta.lastUpdated` change on every version, so they are
//! filtered from the semantic view by default, behind a "show metadata" toggle.

use serde_json::Value;
use similar::{ChangeTag, TextDiff};
use std::time::Duration;

/// Longest the line diff searches for a minimal diff. Myers' algorithm costs
/// the product of the documents' length and their difference, so two large
/// documents that share no lines would otherwise keep a thread busy for
/// minutes; past the deadline it settles for a correct, coarser diff.
pub const TEXT_DIFF_TIMEOUT: Duration = Duration::from_millis(500);

/// Most rows the textual layer renders. A row is several hundred bytes of
/// markup around a line that may be a few bytes of JSON, so two documents that
/// share no lines would otherwise come back many times the size they were
/// posted at. Past the budget the view stops and says so.
pub const MAX_DIFF_LINES: usize = 4_000;

/// Most rows the semantic layer renders, for the same reason: two long arrays
/// that differ in every element yield one operation per element.
pub const MAX_FIELD_CHANGES: usize = 1_000;

/// Most characters of a path or of a value that one row of the semantic layer
/// prints. The row budget alone does not bound the output: every change under
/// one long object key repeats that key in its path, so a thousand rows could
/// each carry most of the posted document.
pub const MAX_CHANGE_FIELD_CHARS: usize = 200;

/// One field-level change from the semantic layer.
pub struct FieldChange {
    /// `add` | `remove` | `replace` | `move` | `copy`
    pub op: &'static str,
    /// JSON Pointer to the changed element (`/name/0/family`).
    pub path: String,
    /// The value being set, pretty enough for one line. Empty for `remove`.
    pub value: String,
    /// The prior value, when the op is a `replace` (best-effort — RFC 6902
    /// `replace` does not carry the old value, so this is filled by looking it
    /// up in the previous document).
    pub was: Option<String>,
}

/// One row of the textual layer.
pub struct DiffLine {
    /// `ctx` (unchanged) | `add` | `del`
    pub tag: &'static str,
    /// The old-side line number, blank on an addition.
    pub old_ln: String,
    /// The new-side line number, blank on a deletion.
    pub new_ln: String,
    /// Word-level segments, so an intra-line edit highlights only what changed.
    pub segments: Vec<Segment>,
}

/// A run of characters within a diff line, flagged if it is the changed part.
pub struct Segment {
    pub text: String,
    /// Emphasised as the specific words that changed within the line.
    pub emphasis: bool,
}

/// The whole rendered comparison of two versions.
pub struct Diff {
    /// The field-level semantic view.
    pub changes: Vec<FieldChange>,
    /// True when there were more field-level changes than
    /// [`MAX_FIELD_CHANGES`] and the rest were left out.
    pub changes_truncated: bool,
    /// The metadata ops that were filtered out (count, so the toggle can say
    /// how many are hidden).
    pub metadata_hidden: usize,
    /// The textual line-by-line view.
    pub lines: Vec<DiffLine>,
    /// True when the line-by-line view had more rows than [`MAX_DIFF_LINES`]
    /// and the rest were left out.
    pub lines_truncated: bool,
    /// True when the two documents are byte-identical after normalisation.
    pub identical: bool,
}

/// Renders the difference from `old` to `new`.
///
/// `show_metadata` keeps `meta.versionId` / `meta.lastUpdated` in the semantic
/// view; by default they are filtered, since they change on every version and
/// would bury the real edit.
pub fn diff(old: &Value, new: &Value, show_metadata: bool) -> Diff {
    let (changes, changes_truncated) = semantic_changes(old, new, show_metadata);
    let metadata_hidden = if show_metadata {
        0
    } else {
        // How many ops we suppressed: the difference between diffing with and
        // without meta. Cheap, and it lets the toggle be honest.
        let full = json_patch::diff(old, new).0.len();
        full.saturating_sub(json_patch::diff(&strip_meta(old), &strip_meta(new)).0.len())
    };

    let old_pretty = serde_json::to_string_pretty(old).unwrap_or_default();
    let new_pretty = serde_json::to_string_pretty(new).unwrap_or_default();
    let (lines, lines_truncated) = textual_lines(&old_pretty, &new_pretty);

    Diff {
        identical: changes.is_empty() && old_pretty == new_pretty,
        changes,
        changes_truncated,
        metadata_hidden,
        lines,
        lines_truncated,
    }
}

/// A copy of the resource without `meta`, so the noise floor
/// (`versionId`/`lastUpdated`, which move every version) does not dominate.
fn strip_meta(value: &Value) -> Value {
    let mut clone = value.clone();
    if let Some(object) = clone.as_object_mut() {
        object.remove("meta");
    }
    clone
}

/// The semantic layer: `json_patch::diff`, rendered field by field, and
/// whether operations past [`MAX_FIELD_CHANGES`] were left out.
fn semantic_changes(old: &Value, new: &Value, show_metadata: bool) -> (Vec<FieldChange>, bool) {
    let (old, new) = if show_metadata {
        (old.clone(), new.clone())
    } else {
        (strip_meta(old), strip_meta(new))
    };

    let operations = json_patch::diff(&old, &new).0;
    let truncated = operations.len() > MAX_FIELD_CHANGES;
    let changes = operations
        .into_iter()
        .take(MAX_FIELD_CHANGES)
        .map(|operation| render_operation(operation, &old))
        .collect();
    (changes, truncated)
}

/// At most `max` characters of `text`: its start, then an ellipsis when any
/// were cut.
fn clip_end(text: &str, max: usize) -> String {
    if text.char_indices().nth(max).is_none() {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(max.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

/// At most `max` characters of `text`: an ellipsis when any were cut, then its
/// end. A JSON pointer is cut from the front because its last segments are
/// what tell one change from the next.
fn clip_start(text: &str, max: usize) -> String {
    if text.char_indices().rev().nth(max).is_none() {
        return text.to_string();
    }
    let tail: Vec<char> = text.chars().rev().take(max.saturating_sub(1)).collect();
    std::iter::once('…').chain(tail.into_iter().rev()).collect()
}

/// Turns one RFC 6902 operation into a display row. For a `replace`, the old
/// value is recovered by resolving the pointer against the previous document —
/// the patch format itself does not carry it.
fn render_operation(operation: json_patch::PatchOperation, previous: &Value) -> FieldChange {
    use json_patch::PatchOperation::*;

    let one_line = |value: &Value| -> String {
        let text = serde_json::to_string(value).unwrap_or_default();
        // Keep the change list to one line per op; the textual view is where a
        // whole added object is read in full.
        if text.chars().count() > 80 {
            let mut truncated: String = text.chars().take(77).collect();
            truncated.push('…');
            truncated
        } else {
            text
        }
    };
    let plain = |value: &Value| -> String {
        match value {
            Value::String(text) => clip_end(text, MAX_CHANGE_FIELD_CHARS),
            other => one_line(other),
        }
    };
    let path = |pointer: &str| clip_start(pointer, MAX_CHANGE_FIELD_CHARS);

    match operation {
        Add(op) => FieldChange {
            op: "add",
            path: path(op.path.as_str()),
            value: plain(&op.value),
            was: None,
        },
        Remove(op) => FieldChange {
            op: "remove",
            path: path(op.path.as_str()),
            value: String::new(),
            was: previous.pointer(op.path.as_str()).map(plain),
        },
        Replace(op) => FieldChange {
            op: "replace",
            path: path(op.path.as_str()),
            value: plain(&op.value),
            was: previous.pointer(op.path.as_str()).map(plain),
        },
        Move(op) => FieldChange {
            op: "move",
            path: path(op.path.as_str()),
            value: format!("from {}", path(op.from.as_str())),
            was: None,
        },
        Copy(op) => FieldChange {
            op: "copy",
            path: path(op.path.as_str()),
            value: format!("from {}", path(op.from.as_str())),
            was: None,
        },
        Test(op) => FieldChange {
            op: "test",
            path: path(op.path.as_str()),
            value: plain(&op.value),
            was: None,
        },
    }
}

/// The textual layer: a line diff with word-level intra-line highlighting.
///
/// `iter_inline_changes` gives, per changed line, the runs that actually
/// differ — so a one-character rename highlights `Smith`→`Smythe`, not the
/// whole line. `grouped_ops(3)` keeps three lines of context around each
/// change, the way a unified diff reads.
///
/// Stops at [`MAX_DIFF_LINES`] rows; the flag says whether any were left out.
fn textual_lines(old: &str, new: &str) -> (Vec<DiffLine>, bool) {
    let text_diff = TextDiff::configure()
        .timeout(TEXT_DIFF_TIMEOUT)
        .diff_lines(old, new);
    let mut lines = Vec::new();
    let mut truncated = false;

    'groups: for group in text_diff.grouped_ops(3) {
        for op in group {
            for change in text_diff.iter_inline_changes(&op) {
                if lines.len() >= MAX_DIFF_LINES {
                    truncated = true;
                    break 'groups;
                }
                let tag = match change.tag() {
                    ChangeTag::Equal => "ctx",
                    ChangeTag::Delete => "del",
                    ChangeTag::Insert => "add",
                };
                let segments = change
                    .iter_strings_lossy()
                    .map(|(emphasis, text)| Segment {
                        text: text.trim_end_matches('\n').to_string(),
                        emphasis: emphasis && tag != "ctx",
                    })
                    .collect();

                lines.push(DiffLine {
                    tag,
                    old_ln: change
                        .old_index()
                        .map(|i| (i + 1).to_string())
                        .unwrap_or_default(),
                    new_ln: change
                        .new_index()
                        .map(|i| (i + 1).to_string())
                        .unwrap_or_default(),
                    segments,
                });
            }
        }
    }
    (lines, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Two large documents that share no lines are diffed within a bounded
    /// time: the line diff gives up minimising at its deadline.
    #[test]
    fn diffing_two_large_unrelated_documents_finishes() {
        let doc = |prefix: &str| {
            json!({
                "resourceType": "Basic",
                "item": (0..20_000).map(|i| format!("{prefix}{i}")).collect::<Vec<_>>()
            })
        };
        let (old, new) = (doc("a"), doc("b"));
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = diff(&old, &new, true);
            let _ = done.send(result.lines.len());
        });
        let lines = finished
            .recv_timeout(Duration::from_secs(20))
            .expect("the diff finishes");
        assert!(lines > 0);
    }

    fn numbers(start: usize, count: usize) -> Value {
        json!({
            "resourceType": "Basic",
            "item": (start..start + count).collect::<Vec<_>>()
        })
    }

    #[test]
    fn the_textual_layer_stops_at_its_line_budget() {
        let result = diff(&numbers(0, 20_000), &numbers(1_000_000, 20_000), true);
        assert_eq!(result.lines.len(), MAX_DIFF_LINES);
        assert!(result.lines_truncated);
    }

    #[test]
    fn the_semantic_layer_stops_at_its_change_budget() {
        let result = diff(&numbers(0, 20_000), &numbers(1_000_000, 20_000), true);
        assert_eq!(result.changes.len(), MAX_FIELD_CHANGES);
        assert!(result.changes_truncated);
        assert!(!result.identical);
    }

    #[test]
    fn a_diff_within_both_budgets_is_complete() {
        let result = diff(&numbers(0, 500), &numbers(1_000_000, 500), true);
        assert_eq!(result.changes.len(), 500);
        assert!(!result.changes_truncated);
        assert!(!result.lines_truncated);
        let last_added: String = result
            .lines
            .iter()
            .rfind(|line| line.tag == "add")
            .map(|line| line.segments.iter().map(|s| s.text.as_str()).collect())
            .unwrap_or_default();
        assert_eq!(last_added.trim(), "1000499");
    }

    /// Every change under one long key repeats that key in its path: the row
    /// budget alone would let a thousand rows each carry the whole key.
    #[test]
    fn a_change_row_cuts_a_long_path_and_a_long_string() {
        let key = "k".repeat(10_000);
        let children = |value: usize| -> Value {
            let fields: serde_json::Map<String, Value> =
                (0..50).map(|n| (format!("a{n}"), json!(value))).collect();
            json!({ key.clone(): fields, "text": "é".repeat(value * 5_000) })
        };
        let result = diff(&children(1), &children(2), true);

        assert_eq!(result.changes.len(), 51);
        for change in &result.changes {
            assert!(change.path.chars().count() <= MAX_CHANGE_FIELD_CHARS);
            assert!(change.value.chars().count() <= MAX_CHANGE_FIELD_CHARS);
            let was = change.was.as_deref().unwrap_or_default();
            assert!(was.chars().count() <= MAX_CHANGE_FIELD_CHARS);
        }
        // The cut keeps the end of a path, which is what tells rows apart.
        let last = result
            .changes
            .iter()
            .find(|change| change.path.ends_with("/a49"))
            .expect("the last child's row");
        assert!(last.path.starts_with('…'));
        assert_eq!(last.path.chars().count(), MAX_CHANGE_FIELD_CHARS);
        // A long string keeps its start.
        let text = result
            .changes
            .iter()
            .find(|change| change.path == "/text")
            .expect("the string's row");
        assert!(text.value.starts_with('é') && text.value.ends_with('…'));
        assert_eq!(text.value.chars().count(), MAX_CHANGE_FIELD_CHARS);
    }

    #[test]
    fn a_path_and_a_string_at_the_limit_are_not_cut() {
        let text = "x".repeat(MAX_CHANGE_FIELD_CHARS);
        assert_eq!(clip_end(&text, MAX_CHANGE_FIELD_CHARS), text);
        assert_eq!(clip_start(&text, MAX_CHANGE_FIELD_CHARS), text);
    }

    /// The exact scenario the decision doc characterizes: v4 renames a family,
    /// front-inserts a new name, and appends a telecom. The point is not to be
    /// pretty about array churn (accepted for v1) but to confirm the layers
    /// produce what the doc says they do.
    fn v3() -> Value {
        json!({
            "resourceType": "Patient", "id": "a12",
            "meta": { "versionId": "3", "lastUpdated": "2026-07-09T10:32:00Z" },
            "name": [
                { "family": "Smith", "given": ["Johanna"], "use": "maiden" },
                { "family": "Jones", "given": ["Jon"], "use": "official" }
            ],
            "telecom": [{ "system": "phone", "value": "555" }]
        })
    }
    fn v4() -> Value {
        json!({
            "resourceType": "Patient", "id": "a12",
            "meta": { "versionId": "4", "lastUpdated": "2026-07-09T12:01:00Z" },
            "name": [
                { "family": "Smythe", "given": ["Johanna"], "use": "official" },
                { "family": "Jones", "given": ["Jon"] },
                { "family": "Smith", "given": ["J"], "use": "nickname" }
            ],
            "telecom": [
                { "system": "phone", "value": "555" },
                { "system": "email", "value": "j@x.org" }
            ]
        })
    }

    #[test]
    fn metadata_is_filtered_by_default_and_counted() {
        let result = diff(&v3(), &v4(), false);
        // No versionId / lastUpdated in the field list.
        assert!(
            !result
                .changes
                .iter()
                .any(|change| change.path.contains("meta"))
        );
        // Exactly the two meta ops were hidden.
        assert_eq!(result.metadata_hidden, 2);
    }

    #[test]
    fn metadata_appears_when_asked_for() {
        let result = diff(&v3(), &v4(), true);
        assert!(
            result
                .changes
                .iter()
                .any(|change| change.path == "/meta/versionId")
        );
        assert_eq!(result.metadata_hidden, 0);
    }

    #[test]
    fn a_rename_is_a_replace_that_carries_the_old_value() {
        let result = diff(&v3(), &v4(), false);
        let family = result
            .changes
            .iter()
            .find(|change| change.path == "/name/0/family")
            .expect("the family rename is in the semantic view");
        assert_eq!(family.op, "replace");
        assert_eq!(family.value, "Smythe");
        assert_eq!(family.was.as_deref(), Some("Smith"));
    }

    #[test]
    fn a_clean_append_is_a_single_op() {
        let result = diff(&v3(), &v4(), false);
        // The appended telecom is one add, as the doc's spike showed.
        assert!(
            result
                .changes
                .iter()
                .any(|change| change.op == "add" && change.path == "/telecom/1")
        );
    }

    #[test]
    fn the_textual_layer_shows_the_rename_as_a_delete_and_an_insert() {
        let result = diff(&v3(), &v4(), false);
        assert!(result.lines.iter().any(|line| line.tag == "del"));
        assert!(result.lines.iter().any(|line| line.tag == "add"));
        // Line numbers are tracked per side.
        assert!(result.lines.iter().any(|line| !line.old_ln.is_empty()));
        assert!(result.lines.iter().any(|line| !line.new_ln.is_empty()));
    }

    #[test]
    fn word_level_highlighting_isolates_the_changed_run() {
        // A minimal one-field rename, so the highlighted run is unambiguous.
        let old = json!({ "family": "Smith" });
        let new = json!({ "family": "Smythe" });
        let result = diff(&old, &new, false);

        // Some changed line emphasises a proper substring, not the whole line.
        let emphasised: Vec<&str> = result
            .lines
            .iter()
            .filter(|line| line.tag != "ctx")
            .flat_map(|line| &line.segments)
            .filter(|segment| segment.emphasis)
            .map(|segment| segment.text.as_str())
            .collect();
        assert!(
            emphasised
                .iter()
                .any(|text| text.contains("Smy") || text.contains("th")),
            "the changed characters are highlighted, got {emphasised:?}"
        );
    }

    #[test]
    fn identical_versions_report_no_change() {
        let result = diff(&v4(), &v4(), true);
        assert!(result.identical);
        assert!(result.changes.is_empty());
    }
}
