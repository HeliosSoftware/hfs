//! `$expand`: what `activeOnly` and `excludeNotForUI` leave out, and how the
//! result is counted and paged.
//!
//! The total of an expansion is the number of codes the expansion holds: it
//! leaves out what the request leaves out (inactive codes with `activeOnly`,
//! abstract codes with `excludeNotForUI`, excluded codes) and counts a code
//! that two includes both bring in once. `count` and `offset` page through
//! that same list, so the pages add up to it. Each case runs against SQLite
//! and, with the `postgres` feature, against PostgreSQL.
//!
//! Run with:
//!   `cargo test -p helios-hts --features sqlite,postgres --test expand_restriction`

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

/// The server under test: both harnesses post a FHIR body and return the answer.
trait App {
    async fn post(&self, path: &str, body: String) -> (StatusCode, Value);
}

#[cfg(feature = "sqlite")]
impl App for common::TestApp {
    async fn post(&self, path: &str, body: String) -> (StatusCode, Value) {
        self.post_fhir(path, body).await
    }
}

#[cfg(feature = "postgres")]
impl App for common::TestAppPg {
    async fn post(&self, path: &str, body: String) -> (StatusCode, Value) {
        self.post_fhir(path, body).await
    }
}

/// A code system with every combination of inactive and abstract:
/// `a`, `b` (inactive), `c` (abstract) with children `c1` and `c2`, `d`
/// (inactive and abstract), and `e`, a child of both `a` and `c`.
fn bundle(base: &str) -> String {
    let cs = format!("{base}/cs");
    let value_set = |id: &str, compose: Value| {
        json!({"resource": {
            "resourceType": "ValueSet",
            "id": format!("{}-{id}", base.rsplit('/').next().unwrap_or("vs")),
            "url": format!("{base}/vs-{id}"),
            "version": "1.0.0",
            "name": "RestrictionVS",
            "status": "active",
            "compose": compose,
        }})
    };
    let is_a_c = json!([{"property": "concept", "op": "is-a", "value": "c"}]);
    // Two versions of a second code system: `x` and the abstract `z` in both,
    // `y` only in the second.
    let versioned = format!("{base}/versioned");
    let versioned_cs = |version: &str, codes: &[&str]| {
        let mut concepts: Vec<Value> = codes
            .iter()
            .map(|code| json!({"code": code, "display": format!("{code} of {version}")}))
            .collect();
        concepts.push(json!({"code": "z", "display": "Abstract",
            "property": [{"code": "notSelectable", "valueBoolean": true}]}));
        json!({"resource": {
            "resourceType": "CodeSystem",
            "id": format!("{}-versioned-{version}", base.rsplit('/').next().unwrap_or("cs")),
            "url": versioned,
            "version": version,
            "name": "VersionedCS",
            "status": "active",
            "caseSensitive": true,
            "content": "complete",
            "property": [{"code": "notSelectable",
                "uri": "http://hl7.org/fhir/concept-properties#notSelectable", "type": "boolean"}],
            "concept": concepts,
        }})
    };
    json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            {"resource": {
                "resourceType": "CodeSystem",
                "id": format!("{}-cs", base.rsplit('/').next().unwrap_or("cs")),
                "url": cs,
                "version": "1.0.0",
                "language": "en",
                "name": "RestrictionCS",
                "status": "active",
                "caseSensitive": true,
                "hierarchyMeaning": "is-a",
                "content": "complete",
                "property": [
                    {"code": "status", "uri": "http://hl7.org/fhir/concept-properties#status", "type": "code"},
                    {"code": "notSelectable", "uri": "http://hl7.org/fhir/concept-properties#notSelectable", "type": "boolean"},
                    {"code": "parent", "uri": "http://hl7.org/fhir/concept-properties#parent", "type": "code"}
                ],
                "concept": [
                    {"code": "a", "display": "Alpha",
                     "designation": [{"value": "First"}, {"language": "de", "value": "Erste"}],
                     "concept": [{"code": "e", "display": "Epsilon",
                                  "property": [{"code": "parent", "valueCode": "c"}]}]},
                    {"code": "b", "display": "Beta",
                     "property": [{"code": "status", "valueCode": "retired"}]},
                    {"code": "c", "display": "Gamma",
                     "property": [{"code": "notSelectable", "valueBoolean": true}],
                     "concept": [{"code": "c1", "display": "Gamma one"},
                                 {"code": "c2", "display": "Gamma two"}]},
                    {"code": "d", "display": "Delta",
                     "property": [{"code": "status", "valueCode": "retired"},
                                  {"code": "notSelectable", "valueBoolean": true}]}
                ]
            }},
            value_set("all", json!({"include": [{"system": cs}]})),
            value_set("isa", json!({"include": [{"system": cs, "filter": is_a_c}]})),
            value_set("enum", json!({"include": [{"system": cs, "concept": [
                {"code": "a"}, {"code": "b"}, {"code": "c"}, {"code": "d"}, {"code": "e"}]}]})),
            value_set("overlap", json!({"include": [
                {"system": cs}, {"system": cs, "filter": is_a_c}]})),
            value_set("overlap-enum", json!({"include": [
                {"system": cs, "concept": [{"code": "a"}, {"code": "b"}]},
                {"system": cs, "concept": [{"code": "b"}, {"code": "c"}]}]})),
            value_set("exclude", json!({
                "include": [{"system": cs}],
                "exclude": [{"system": cs, "concept": [{"code": "c1"}]}]})),
            value_set("active-compose", json!({"inactive": false, "include": [{"system": cs}]})),
            versioned_cs("1", &["x"]),
            versioned_cs("2", &["x", "y"]),
            value_set("two-versions", json!({"include": [
                {"system": versioned, "version": "1", "concept": [{"code": "x"}]},
                {"system": versioned, "version": "2", "concept": [{"code": "x"}, {"code": "y"}]}]})),
            value_set("with-and-without-version", json!({"include": [
                {"system": versioned, "concept": [{"code": "x"}]},
                {"system": versioned, "version": "1", "concept": [{"code": "x"}]}]})),
            value_set("pins-1", json!({"include": [{"system": versioned, "version": "1"}]})),
            value_set("pins-2", json!({"include": [{"system": versioned, "version": "2"}]})),
            value_set("imports-two-versions", json!({"include": [
                {"valueSet": [format!("{base}/vs-pins-1")]},
                {"valueSet": [format!("{base}/vs-pins-2")]}]})),
            // Its code system is not on the server, so it is answered from the
            // expansion it carries, which lists `a` twice.
            {"resource": {
                "resourceType": "ValueSet",
                "id": format!("{}-stored", base.rsplit('/').next().unwrap_or("vs")),
                "url": format!("{base}/vs-stored"),
                "version": "1.0.0",
                "name": "StoredVS",
                "status": "active",
                "compose": {"include": [{"system": format!("{base}/not-loaded")}]},
                "expansion": {
                    "timestamp": "2026-12-01T00:00:00Z",
                    "total": 6,
                    "contains": [
                        {"system": format!("{base}/not-loaded"), "code": "a", "display": "Alpha"},
                        {"system": format!("{base}/not-loaded"), "code": "a", "display": "Alpha"},
                        {"system": format!("{base}/not-loaded"), "code": "b", "display": "Beta",
                         "inactive": true},
                        {"system": format!("{base}/not-loaded"), "code": "c", "display": "Gamma",
                         "abstract": true, "contains": [
                            {"system": format!("{base}/not-loaded"), "code": "c1"},
                            {"system": format!("{base}/not-loaded"), "code": "c2"}]},
                    ],
                },
            }},
        ]
    })
    .to_string()
}

/// One `$expand` request for the value set `id`.
#[derive(Clone, Copy, Default)]
struct Ask<'a> {
    id: &'a str,
    active_only: bool,
    exclude_not_for_ui: bool,
    count: Option<u32>,
    offset: Option<u32>,
    filter: Option<&'a str>,
    nested: bool,
    designations: bool,
}

async fn expand(app: &impl App, base: &str, ask: Ask<'_>) -> Value {
    let source = json!({"name": "url", "valueUri": format!("{base}/vs-{}", ask.id)});
    expand_source(app, source, ask).await
}

/// `$expand` of the value set `source` names: a `url` or a `valueSet` parameter.
async fn expand_source(app: &impl App, source: Value, ask: Ask<'_>) -> Value {
    let mut params = vec![
        source,
        json!({"name": "excludeNested", "valueBoolean": !ask.nested}),
    ];
    if ask.active_only {
        params.push(json!({"name": "activeOnly", "valueBoolean": true}));
    }
    if ask.exclude_not_for_ui {
        params.push(json!({"name": "excludeNotForUI", "valueBoolean": true}));
    }
    if let Some(count) = ask.count {
        params.push(json!({"name": "count", "valueInteger": count}));
    }
    if let Some(offset) = ask.offset {
        params.push(json!({"name": "offset", "valueInteger": offset}));
    }
    if let Some(filter) = ask.filter {
        params.push(json!({"name": "filter", "valueString": filter}));
    }
    if ask.designations {
        params.push(json!({"name": "includeDesignations", "valueBoolean": true}));
    }
    let body = json!({"resourceType": "Parameters", "parameter": params}).to_string();
    let (status, answer) = app.post("/ValueSet/$expand", body).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "expand of {} failed: {answer}",
        ask.id
    );
    answer
}

/// The codes of an expansion, every level of it, sorted.
fn codes(answer: &Value) -> Vec<String> {
    fn walk(contains: &Value, out: &mut Vec<String>) {
        for c in contains.as_array().into_iter().flatten() {
            out.push(c["code"].as_str().unwrap_or_default().to_string());
            walk(&c["contains"], out);
        }
    }
    let mut out = Vec::new();
    walk(&answer["expansion"]["contains"], &mut out);
    out.sort();
    out
}

fn total(answer: &Value) -> Option<u64> {
    answer["expansion"]["total"].as_u64()
}

/// `(value set, activeOnly, excludeNotForUI, text filter, the codes)`.
type Case = (
    &'static str,
    bool,
    bool,
    Option<&'static str>,
    &'static [&'static str],
);

const CASES: &[Case] = &[
    (
        "all",
        false,
        false,
        None,
        &["a", "b", "c", "c1", "c2", "d", "e"],
    ),
    ("all", true, false, None, &["a", "c", "c1", "c2", "e"]),
    ("all", false, true, None, &["a", "b", "c1", "c2", "e"]),
    ("all", true, true, None, &["a", "c1", "c2", "e"]),
    ("all", false, false, Some("gamma"), &["c", "c1", "c2"]),
    ("all", true, false, Some("gamma"), &["c", "c1", "c2"]),
    ("all", false, true, Some("gamma"), &["c1", "c2"]),
    ("isa", false, false, None, &["c", "c1", "c2", "e"]),
    ("isa", true, false, None, &["c", "c1", "c2", "e"]),
    ("isa", false, true, None, &["c1", "c2", "e"]),
    // An enumerated include is the listed codes: the abstract `c` does not
    // bring `c1` and `c2` with it.
    ("enum", false, false, None, &["a", "b", "c", "d", "e"]),
    ("enum", true, false, None, &["a", "c", "e"]),
    ("enum", false, true, None, &["a", "b", "e"]),
    ("enum", true, true, None, &["a", "e"]),
    // A code two includes bring in is in the expansion once.
    (
        "overlap",
        false,
        false,
        None,
        &["a", "b", "c", "c1", "c2", "d", "e"],
    ),
    ("overlap", true, false, None, &["a", "c", "c1", "c2", "e"]),
    ("overlap", true, true, None, &["a", "c1", "c2", "e"]),
    ("overlap-enum", false, false, None, &["a", "b", "c"]),
    ("overlap-enum", true, false, None, &["a", "c"]),
    ("overlap-enum", true, true, None, &["a"]),
    (
        "exclude",
        false,
        false,
        None,
        &["a", "b", "c", "c2", "d", "e"],
    ),
    ("exclude", true, false, None, &["a", "c", "c2", "e"]),
    ("exclude", true, true, None, &["a", "c2", "e"]),
    // `compose.inactive: false` leaves the inactive codes out by itself.
    (
        "active-compose",
        false,
        false,
        None,
        &["a", "c", "c1", "c2", "e"],
    ),
    ("active-compose", false, true, None, &["a", "c1", "c2", "e"]),
];

/// Every case, asked for in full, for its total alone, and page by page: the
/// three agree. Each is asked twice, so the second answer comes from whatever
/// the server kept of the first.
async fn totals_and_pages_agree(app: &impl App, base: &str) {
    for round in 0..2 {
        for &(id, active_only, exclude_not_for_ui, filter, expected) in CASES {
            let ask = Ask {
                id,
                active_only,
                exclude_not_for_ui,
                filter,
                ..Ask::default()
            };
            let what = format!(
                "{id} activeOnly={active_only} excludeNotForUI={exclude_not_for_ui} \
                 filter={filter:?} round={round}"
            );
            let want = expected.len() as u64;

            let full = expand(app, base, ask).await;
            assert_eq!(codes(&full), expected, "full expansion: {what}");
            assert_eq!(
                total(&full),
                Some(want),
                "total of the full expansion: {what}"
            );

            let count0 = expand(
                app,
                base,
                Ask {
                    count: Some(0),
                    ..ask
                },
            )
            .await;
            assert_eq!(codes(&count0), Vec::<String>::new(), "count=0: {what}");
            assert_eq!(total(&count0), Some(want), "total with count=0: {what}");

            // Pages of two, to one page past the end.
            let mut paged: Vec<String> = Vec::new();
            for offset in (0..=expected.len() as u32 + 2).step_by(2) {
                let page = expand(
                    app,
                    base,
                    Ask {
                        count: Some(2),
                        offset: Some(offset),
                        ..ask
                    },
                )
                .await;
                let page_codes = codes(&page);
                let left = expected.len().saturating_sub(offset as usize).min(2);
                assert_eq!(page_codes.len(), left, "page at {offset}: {what}");
                assert_eq!(
                    total(&page),
                    Some(want),
                    "total of the page at {offset}: {what}"
                );
                paged.extend(page_codes);
            }
            paged.sort();
            assert_eq!(paged, expected, "the pages together: {what}");
        }
    }
}

/// A nested expansion keeps the children of a code that was left out, at the
/// level it stood on, and counts what it lists.
async fn a_tree_keeps_the_children_of_a_code_left_out(app: &impl App, base: &str) {
    let ask = Ask {
        id: "all",
        nested: true,
        ..Ask::default()
    };
    let plain = expand(app, base, ask).await;
    assert_eq!(total(&plain), Some(7));
    let roots = |answer: &Value| -> Vec<String> {
        let mut roots: Vec<String> = answer["expansion"]["contains"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| c["code"].as_str().unwrap_or_default().to_string())
            .collect();
        roots.sort();
        roots
    };
    assert_eq!(roots(&plain), ["a", "b", "c", "d"]);

    let selectable = expand(
        app,
        base,
        Ask {
            exclude_not_for_ui: true,
            ..ask
        },
    )
    .await;
    assert_eq!(total(&selectable), Some(5));
    // `c` is gone and its children stand where it stood; `e` stays below `a`.
    assert_eq!(roots(&selectable), ["a", "b", "c1", "c2", "e"]);
    let mut all = codes(&selectable);
    all.dedup();
    assert_eq!(all, ["a", "b", "c1", "c2", "e"]);
}

/// A designation that states no language is in the language of its code system.
async fn a_designation_without_a_language_has_the_code_system_language(app: &impl App, base: &str) {
    let answer = expand(
        app,
        base,
        Ask {
            id: "enum",
            designations: true,
            ..Ask::default()
        },
    )
    .await;
    let a = answer["expansion"]["contains"]
        .as_array()
        .and_then(|list| list.iter().find(|c| c["code"] == "a"))
        .unwrap_or_else(|| panic!("no code a in {answer}"));
    let mut designations: Vec<(String, String)> = a["designation"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|d| {
            (
                d["value"].as_str().unwrap_or_default().to_string(),
                d["language"].as_str().unwrap_or("<none>").to_string(),
            )
        })
        .collect();
    designations.sort();
    assert_eq!(
        designations,
        [
            ("Erste".to_string(), "de".to_string()),
            ("First".to_string(), "en".to_string())
        ]
    );
}

/// The top-level entries of an expansion as `(code, version)`, sorted.
fn versioned_codes(answer: &Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = answer["expansion"]["contains"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            (
                c["code"].as_str().unwrap_or_default().to_string(),
                c["version"].as_str().unwrap_or("<none>").to_string(),
            )
        })
        .collect();
    out.sort();
    out
}

fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(code, version)| (code.to_string(), version.to_string()))
        .collect()
}

/// A code of two versions of a code system is two entries, and a page of the
/// expansion lists what the whole expansion lists.
async fn a_page_keeps_each_version_of_a_code(app: &impl App, base: &str) {
    for _round in 0..2 {
        let whole = expand(
            app,
            base,
            Ask {
                id: "two-versions",
                ..Ask::default()
            },
        )
        .await;
        assert_eq!(
            versioned_codes(&whole),
            pairs(&[("x", "1"), ("x", "2"), ("y", "2")])
        );
        assert_eq!(total(&whole), Some(3));

        for id in ["two-versions", "with-and-without-version"] {
            let ask = Ask {
                id,
                ..Ask::default()
            };
            let whole = expand(app, base, ask).await;
            let page = expand(
                app,
                base,
                Ask {
                    count: Some(5),
                    ..ask
                },
            )
            .await;
            assert_eq!(codes(&page), codes(&whole), "page of {id}");
            assert_eq!(total(&page), total(&whole), "total of the page of {id}");
            assert_eq!(total(&whole), Some(codes(&whole).len() as u64), "{id}");
        }
    }
}

/// An inline value set over two versions of a code system keeps both, with
/// their versions, when a restricted request follows a plain one.
async fn a_restricted_inline_expansion_keeps_each_version(app: &impl App, base: &str) {
    let versioned = format!("{base}/versioned");
    let source = || {
        json!({"name": "valueSet", "resource": {
            "resourceType": "ValueSet",
            "status": "active",
            "compose": {"include": [
                {"system": versioned, "version": "1"},
                {"system": versioned, "version": "2"}]},
        }})
    };
    let everything = pairs(&[("x", "1"), ("x", "2"), ("y", "2"), ("z", "1"), ("z", "2")]);
    let selectable = pairs(&[("x", "1"), ("x", "2"), ("y", "2")]);
    for round in 0..2 {
        let plain = expand_source(app, source(), Ask::default()).await;
        assert_eq!(versioned_codes(&plain), everything, "plain, round {round}");
        assert_eq!(total(&plain), Some(5), "plain, round {round}");

        let restricted = Ask {
            exclude_not_for_ui: true,
            ..Ask::default()
        };
        let answer = expand_source(app, source(), restricted).await;
        assert_eq!(
            versioned_codes(&answer),
            selectable,
            "restricted, round {round}"
        );
        assert_eq!(total(&answer), Some(3), "restricted, round {round}");

        let page = expand_source(
            app,
            source(),
            Ask {
                count: Some(2),
                offset: Some(1),
                ..restricted
            },
        )
        .await;
        assert_eq!(versioned_codes(&page).len(), 2, "page, round {round}");
        assert!(
            versioned_codes(&page)
                .iter()
                .all(|c| selectable.contains(c)),
            "page, round {round}: {page}"
        );
        assert_eq!(total(&page), Some(3), "page, round {round}");
    }
}

/// Two imported value sets that pin different versions of one code system:
/// each entry has the version of the import it came from, on every request.
async fn imports_keep_the_version_of_each_import(app: &impl App, base: &str) {
    let everything = pairs(&[("x", "1"), ("x", "2"), ("y", "2"), ("z", "1"), ("z", "2")]);
    let selectable = pairs(&[("x", "1"), ("x", "2"), ("y", "2")]);
    let inline = json!({"name": "valueSet", "resource": {
        "resourceType": "ValueSet",
        "status": "active",
        "compose": {"include": [
            {"valueSet": [format!("{base}/vs-pins-1")]},
            {"valueSet": [format!("{base}/vs-pins-2")]}]},
    }});
    let stored = json!({"name": "url", "valueUri": format!("{base}/vs-imports-two-versions")});
    for (name, source) in [("stored", stored), ("inline", inline)] {
        for round in 0..2 {
            let whole = expand_source(app, source.clone(), Ask::default()).await;
            assert_eq!(versioned_codes(&whole), everything, "{name}, round {round}");
            assert_eq!(total(&whole), Some(5), "{name}, round {round}");

            let page = expand_source(
                app,
                source.clone(),
                Ask {
                    count: Some(10),
                    ..Ask::default()
                },
            )
            .await;
            assert_eq!(
                versioned_codes(&page),
                everything,
                "{name} page, round {round}"
            );
            assert_eq!(total(&page), Some(5), "{name} page, round {round}");

            let restricted = expand_source(
                app,
                source.clone(),
                Ask {
                    exclude_not_for_ui: true,
                    ..Ask::default()
                },
            )
            .await;
            assert_eq!(
                versioned_codes(&restricted),
                selectable,
                "{name} restricted, round {round}"
            );
            assert_eq!(
                total(&restricted),
                Some(3),
                "{name} restricted, round {round}"
            );
        }
    }
}

/// A value set answered from the expansion it carries: the request's
/// restrictions, `count` and `offset` act on that expansion, the total is
/// what they leave, and the stored entries are not de-duplicated.
async fn a_stored_expansion_is_restricted_and_paged_as_stored(app: &impl App, base: &str) {
    let ask = Ask {
        id: "stored",
        ..Ask::default()
    };
    // As stored: both `a` entries, and the hierarchy under `c`.
    let whole = expand(
        app,
        base,
        Ask {
            nested: true,
            ..ask
        },
    )
    .await;
    assert_eq!(codes(&whole), ["a", "a", "b", "c", "c1", "c2"]);
    assert_eq!(total(&whole), Some(6));
    assert_eq!(
        whole["expansion"]["contains"].as_array().map(Vec::len),
        Some(4),
        "{whole}"
    );

    for (restricted, expected) in [
        (
            Ask {
                active_only: true,
                ..ask
            },
            vec!["a", "a", "c", "c1", "c2"],
        ),
        (
            Ask {
                exclude_not_for_ui: true,
                ..ask
            },
            vec!["a", "a", "b", "c1", "c2"],
        ),
        (
            Ask {
                active_only: true,
                exclude_not_for_ui: true,
                ..ask
            },
            vec!["a", "a", "c1", "c2"],
        ),
    ] {
        let answer = expand(app, base, restricted).await;
        assert_eq!(codes(&answer), expected, "{answer}");
        assert_eq!(total(&answer), Some(expected.len() as u64), "{answer}");

        // The pages of the restricted list add up to it, under its total.
        let mut paged: Vec<String> = Vec::new();
        for offset in (0..expected.len() as u32).step_by(2) {
            let page = expand(
                app,
                base,
                Ask {
                    count: Some(2),
                    offset: Some(offset),
                    ..restricted
                },
            )
            .await;
            assert_eq!(total(&page), Some(expected.len() as u64), "{page}");
            paged.extend(
                page["expansion"]["contains"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| c["code"].as_str().unwrap_or_default().to_string()),
            );
        }
        paged.sort();
        assert_eq!(paged, expected);
    }
}

/// Each case as a test of its own, on SQLite and on PostgreSQL.
macro_rules! cases {
    ($($case:ident),+ $(,)?) => {
        #[cfg(feature = "sqlite")]
        mod sqlite {
            $(
                #[tokio::test]
                async fn $case() {
                    let base = concat!("http://example.org/expand-restriction/sqlite/", stringify!($case));
                    let app = super::common::TestApp::new();
                    app.import_bundle_ok(&super::bundle(base)).await;
                    super::$case(&app, base).await;
                }
            )+
        }

        #[cfg(feature = "postgres")]
        mod postgres {
            $(
                #[tokio::test]
                async fn $case() {
                    let base = concat!("http://example.org/expand-restriction/postgres/", stringify!($case));
                    let app = super::common::TestAppPg::new_isolated().await;
                    app.import_bundle_ok(&super::bundle(base)).await;
                    super::$case(&app, base).await;
                }
            )+
        }
    };
}

cases!(
    a_page_keeps_each_version_of_a_code,
    a_restricted_inline_expansion_keeps_each_version,
    imports_keep_the_version_of_each_import,
    a_stored_expansion_is_restricted_and_paged_as_stored,
    totals_and_pages_agree,
    a_tree_keeps_the_children_of_a_code_left_out,
    a_designation_without_a_language_has_the_code_system_language,
);
