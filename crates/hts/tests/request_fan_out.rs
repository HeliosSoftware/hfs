//! Small requests that ask for work far beyond their own size: repeated and
//! nested `valueSet[]` references, repeated clauses, and many codes sharing
//! many parameters. Repetition is answered once, with the same result as
//! before; what cannot be shared is refused with 422 `too-costly`.
//!
//! The PostgreSQL half needs Docker:
//!   `cargo test -p helios-hts --features postgres --test request_fan_out`

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};

const COLOURS: &str = "http://fan-out.example/cs/colours";
const MANY: &str = "http://fan-out.example/cs/many";
/// Codes in the `MANY` CodeSystem.
const MANY_CODES: usize = 3000;
/// `a` with `a1` and `a2` below it, and `b`; `a` and `a2` are round.
const TREE: &str = "http://fan-out.example/cs/tree";
/// A stored ValueSet with every code of `MANY`.
const MANY_VS: &str = "http://fan-out.example/vs/many";

fn bundle() -> String {
    let concepts = |codes: Vec<String>| -> Vec<Value> {
        codes
            .into_iter()
            .map(|c| json!({"code": c, "display": format!("Display {c}")}))
            .collect()
    };
    let code_system = |url: &str, concept: Vec<Value>| {
        json!({"resource": {
            "resourceType": "CodeSystem", "url": url, "version": "1.0.0",
            "status": "active", "content": "complete", "concept": concept
        }})
    };
    let colours = ["red", "green", "blue", "white"].map(String::from).to_vec();
    let node = |code: &str, shape: &str, below: Vec<Value>| {
        json!({
            "code": code, "display": format!("Display {code}"), "concept": below,
            "property": [{"code": "shape", "valueCode": shape}]
        })
    };
    let leaves = vec![node("a1", "square", vec![]), node("a2", "round", vec![])];
    let tree = vec![node("a", "round", leaves), node("b", "square", vec![])];
    json!({
        "resourceType": "Bundle",
        "type": "collection",
        "entry": [
            code_system(COLOURS, concepts(colours)),
            code_system(MANY, concepts((0..MANY_CODES).map(|n| format!("c{n}")).collect())),
            code_system(TREE, tree),
            {"resource": {
                "resourceType": "ValueSet", "url": MANY_VS, "version": "1.0.0",
                "status": "active", "compose": {"include": [{"system": MANY}]}
            }},
            {"resource": {
                "resourceType": "ValueSet", "url": "http://fan-out.example/vs/white",
                "version": "1.0.0", "status": "active",
                "compose": {"include": [{"system": COLOURS, "concept": [{"code": "white"}]}]}
            }}
        ]
    })
    .to_string()
}

fn contained(id: &str, compose: Value) -> Value {
    json!({"resourceType": "ValueSet", "id": id, "status": "active", "compose": compose})
}

fn colours(codes: &[&str]) -> Value {
    let concept: Vec<Value> = codes.iter().map(|c| json!({"code": c})).collect();
    json!({"include": [{"system": COLOURS, "concept": concept}]})
}

fn expand_body(contained: Vec<Value>, compose: Value) -> String {
    json!({"resourceType": "Parameters", "parameter": [{
        "name": "valueSet",
        "resource": {
            "resourceType": "ValueSet", "status": "active",
            "contained": contained, "compose": compose
        }
    }]})
    .to_string()
}

fn codes(body: &Value) -> Vec<&str> {
    body["expansion"]["contains"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["code"].as_str())
        .collect()
}

/// The codes of a nested expansion, parents first.
fn flatten<'a>(node: &'a Value, into: &mut Vec<&'a str>) {
    for child in node["contains"].as_array().into_iter().flatten() {
        into.extend(child["code"].as_str());
        flatten(child, into);
    }
}

fn assert_too_costly((status, body): (StatusCode, Value)) {
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["issue"][0]["code"], "too-costly", "{body}");
}

/// `validation` entries of a batch, and the `code` and `result` of each answer.
fn validation(parameter: Value) -> Value {
    json!({"name": "validation", "resource": {
        "resourceType": "Parameters", "parameter": parameter
    }})
}

fn result_of(answer: &Value) -> Option<bool> {
    answer["resource"]["parameter"]
        .as_array()?
        .iter()
        .find(|p| p["name"] == "result")?["valueBoolean"]
        .as_bool()
}

macro_rules! scenarios {
    ($backend:ident, $app:expr) => {
        mod $backend {
            use super::*;

            #[tokio::test(flavor = "multi_thread")]
            async fn repeated_references_keep_order_and_list_a_code_once() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let sets = || {
                    vec![
                        contained("a", colours(&["blue", "red", "green"])),
                        contained("b", colours(&["green", "blue"])),
                    ]
                };

                // One clause: the intersection, in the order of the first.
                let once = json!({"include": [{"valueSet": ["#a", "#b"]}]});
                let again = json!({"include": [{"valueSet": ["#a", "#b", "#a", "#b"]}]});
                let (status, first) = app
                    .post_fhir("/ValueSet/$expand", expand_body(sets(), once))
                    .await;
                assert_eq!(status, StatusCode::OK, "{first}");
                let (_, second) = app
                    .post_fhir("/ValueSet/$expand", expand_body(sets(), again))
                    .await;
                assert_eq!(codes(&first), ["blue", "green"]);
                assert_eq!(codes(&second), ["blue", "green"]);

                // Several clauses: each adds the codes the expansion does not
                // hold yet, in order. A code that two clauses bring in is in
                // the expansion once, as it is for references that differ.
                let (_, clauses) = app
                    .post_fhir(
                        "/ValueSet/$expand",
                        expand_body(
                            sets(),
                            json!({
                                "include": [
                                    {"valueSet": ["#b"]},
                                    {"valueSet": ["#a"]},
                                    {"valueSet": ["#b"]}
                                ],
                                "exclude": [
                                    {"valueSet": ["#b", "#a", "#b"], "system": COLOURS,
                                     "concept": [{"code": "green"}]},
                                    {"valueSet": ["#b"], "system": COLOURS,
                                     "concept": [{"code": "green"}]}
                                ]
                            }),
                        ),
                    )
                    .await;
                assert_eq!(codes(&clauses), ["blue", "red"]);
            }

            /// Includes that overlap give each code once, in every form of the
            /// answer: whole, filtered, nested, and page by page. Every request
            /// is sent twice, so that the second may come from a cache, and the
            /// paged ones also before the whole expansion was ever asked for.
            #[tokio::test(flavor = "multi_thread")]
            async fn overlapping_includes_give_each_code_once() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let system = json!({"system": TREE});
                let listed = |codes: &[&str]| {
                    let concept: Vec<Value> = codes
                        .iter()
                        .map(|c| json!({"code": c, "display": format!("Display {c}")}))
                        .collect();
                    json!({"system": TREE, "concept": concept})
                };
                let below = |op: &str, code: &str| {
                    json!({"system": TREE, "filter": [
                        {"property": "concept", "op": op, "value": code}
                    ]})
                };
                let shape = |op: &str, value: &str| {
                    json!({"system": TREE, "filter": [
                        {"property": "shape", "op": op, "value": value}
                    ]})
                };
                let own = contained("own", json!({"include": [listed(&["a", "a2"])]}));
                let all = ["a", "a1", "a2", "b"];
                // Name, includes, contained ValueSets, codes.
                let cases = [
                    ("systems", vec![system.clone(), system.clone()], vec![], &all[..]),
                    (
                        "lists",
                        vec![listed(&["b", "a2", "b"]), listed(&["a2", "a1", "b"])],
                        vec![],
                        &["b", "a2", "a1"],
                    ),
                    (
                        "system and list",
                        vec![listed(&["a2", "b"]), system.clone()],
                        vec![],
                        &["a2", "b", "a", "a1"],
                    ),
                    (
                        "subtrees",
                        vec![below("is-a", "a"), below("descendent-of", "a"), below("is-a", "a2")],
                        vec![],
                        &all[..3],
                    ),
                    (
                        "properties",
                        vec![shape("=", "round"), shape("=", "round")],
                        vec![],
                        &["a", "a2"],
                    ),
                    (
                        "regex and list",
                        vec![shape("regex", "r.*"), listed(&["a2", "b"])],
                        vec![],
                        &["a", "a2", "b"],
                    ),
                    (
                        "contained",
                        vec![json!({"valueSet": ["#own"]}), system.clone()],
                        vec![own],
                        &["a", "a2", "a1", "b"],
                    ),
                ];
                // SQLite does not count what lies past the page of a subtree.
                let no_total = stringify!($backend) == "sqlite";
                let wrong = std::cell::RefCell::new(Vec::new());
                for (n, (name, include, contained, expected)) in cases.into_iter().enumerate() {
                    let url = |form: &str| format!("http://fan-out.example/vs/{form}-{n}");
                    let compose = json!({"include": include});
                    let stored = |form: &str| {
                        json!({"resource": {
                            "resourceType": "ValueSet", "url": url(form), "version": "1.0.0",
                            "status": "active", "contained": contained, "compose": compose
                        }})
                    };
                    app.import_bundle_ok(
                        &json!({"resourceType": "Bundle", "type": "collection",
                                "entry": [stored("paged"), stored("whole")]})
                        .to_string(),
                    )
                    .await;
                    // `pinned` changes nothing but keeps the answer out of the
                    // tables of stored expansions.
                    let pinned = json!({"name": "system-version", "valueUri": format!("{TREE}|1.0.0")});
                    for (source, pin) in [
                        (json!({"name": "valueSet", "resource": {
                            "resourceType": "ValueSet", "status": "active",
                            "contained": contained, "compose": compose
                        }}), false),
                        (json!({"name": "url", "valueUri": url("paged")}), false),
                        (json!({"name": "url", "valueUri": url("whole")}), true),
                    ] {
                        // A stored ValueSet does not resolve its own `contained`.
                        if !contained.is_empty() && source["name"] == "url" {
                            continue;
                        }
                        let ask = async |more: Vec<Value>| {
                            let mut parameter = vec![source.clone()];
                            if pin {
                                parameter.push(pinned.clone());
                            }
                            parameter.extend(more);
                            let body = json!({"resourceType": "Parameters", "parameter": parameter});
                            let (status, answer) =
                                app.post_fhir("/ValueSet/$expand", body.to_string()).await;
                            assert_eq!(status, StatusCode::OK, "{name}: {answer}");
                            answer
                        };
                        let nested = |on: bool| json!({"name": "hierarchical", "valueBoolean": on});
                        let flat = || json!({"name": "excludeNested", "valueBoolean": true});
                        let check = |form: &str, answer: &Value, expected: Vec<&str>, total: usize| {
                            let stated = &answer["expansion"]["total"];
                            let got = codes(answer);
                            if got != expected || !(*stated == total || no_total && stated.is_null()) {
                                wrong.borrow_mut().push(format!("{name}, {} pin={pin}, {form}: {got:?} of {stated}, not {expected:?} of {total}", source["name"]));
                            }
                        };
                        let paged = |filter: Option<&str>, offset: usize| {
                            let mut more = vec![
                                flat(),
                                json!({"name": "count", "valueInteger": 2}),
                                json!({"name": "offset", "valueInteger": offset}),
                            ];
                            more.extend(filter.map(|f| json!({"name": "filter", "valueString": f})));
                            more
                        };
                        let with_2: Vec<&str> =
                            expected.iter().copied().filter(|c| c.contains('2')).collect();
                        for pass in ["first", "again", "after the whole"] {
                            for offset in [0, 2, 4] {
                                let page = |all: &[&'static str]| -> Vec<&'static str> {
                                    all.iter().skip(offset).take(2).copied().collect()
                                };
                                let answer = ask(paged(None, offset)).await;
                                check(&format!("page {offset} {pass}"), &answer, page(expected), expected.len());
                                let answer = ask(paged(Some("display a2"), offset)).await;
                                check(&format!("filtered page {offset} {pass}"), &answer, page(&with_2), with_2.len());
                            }
                            if pass == "first" {
                                continue;
                            }
                            let answer = ask(vec![flat()]).await;
                            check(&format!("whole {pass}"), &answer, expected.to_vec(), expected.len());
                            let filter = json!({"name": "filter", "valueString": "display a2"});
                            let answer = ask(vec![flat(), filter]).await;
                            check(&format!("filtered {pass}"), &answer, with_2.clone(), with_2.len());
                            let answer = ask(vec![nested(true)]).await;
                            let mut nodes = Vec::new();
                            flatten(&answer["expansion"], &mut nodes);
                            nodes.sort_unstable();
                            let mut sorted = expected.to_vec();
                            sorted.sort_unstable();
                            if nodes != sorted || answer["expansion"]["total"] != expected.len() {
                                wrong.borrow_mut().push(format!("{name}, {} pin={pin}, nested {pass}: {nodes:?} of {}", source["name"], answer["expansion"]["total"]));
                            }
                        }
                    }
                }
                let wrong = wrong.into_inner();
                assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
            }

            /// Pages of any size, cut before and after the whole expansion was
            /// asked for, give the same codes in the same order.
            #[tokio::test(flavor = "multi_thread")]
            async fn pages_keep_the_order_of_the_whole() {
                let app = $app;
                let system = "http://fan-out.example/cs/order";
                // Not in the order of the codes, and `r`, `z` have the longest
                // displays: each way to order the codes gives another result.
                let node = |code: &str, shape: &str, below: Vec<Value>| {
                    let long = if code.len() == 1 { " long" } else { "" };
                    json!({
                        "code": code, "display": format!("Display {code}{long}"),
                        "property": [{"code": "shape", "valueCode": shape}], "concept": below
                    })
                };
                let z = node("z", "round", vec![node("zb", "round", vec![]), node("za", "square", vec![])]);
                let m = node("m", "round", vec![node("ma", "round", vec![])]);
                let concept = [node("r", "round", vec![z, m]), node("q", "round", vec![])];
                let listed = |codes: &[&str]| {
                    let concept: Vec<Value> = codes
                        .iter()
                        .map(|c| {
                            let long = if c.len() == 1 { " long" } else { "" };
                            json!({"code": c, "display": format!("Display {c}{long}")})
                        })
                        .collect();
                    json!({"system": system, "concept": concept})
                };
                let by = |property: &str, op: &str, value: &str| {
                    json!({"system": system, "filter": [
                        {"property": property, "op": op, "value": value}
                    ]})
                };
                let all = json!({"system": system});
                let cases = [
                    ("lists", vec![listed(&["q", "ma", "za"]), listed(&["r", "za", "zb", "q"])]),
                    ("list and system", vec![listed(&["q", "ma"]), all.clone()]),
                    ("system", vec![all]),
                    ("subtrees", vec![by("concept", "is-a", "m"), by("concept", "is-a", "r")]),
                    ("properties", vec![by("shape", "=", "square"), by("shape", "=", "round"), by("shape", "=", "square")]),
                    ("regex and list", vec![by("shape", "regex", "s.*"), listed(&["q", "za", "r"])]),
                ];
                let url = |n: usize| format!("http://fan-out.example/vs/order-{n}");
                let mut entry = vec![json!({"resource": {
                    "resourceType": "CodeSystem", "url": system, "version": "1.0.0",
                    "status": "active", "content": "complete", "concept": concept
                }})];
                entry.extend(cases.iter().enumerate().map(|(n, (_, include))| {
                    json!({"resource": {
                        "resourceType": "ValueSet", "url": url(n), "version": "1.0.0",
                        "status": "active", "compose": {"include": include}
                    }})
                }));
                let bundle = json!({"resourceType": "Bundle", "type": "collection", "entry": entry});
                app.import_bundle_ok(&bundle.to_string()).await;

                let mut wrong = Vec::new();
                for (n, (name, include)) in cases.iter().enumerate() {
                    for source in [
                        json!({"name": "valueSet", "resource": {
                            "resourceType": "ValueSet", "status": "active",
                            "compose": {"include": include}
                        }}),
                        json!({"name": "url", "valueUri": url(n)}),
                    ] {
                        let ask = async |filter: Option<&str>, page: Option<(usize, usize)>| {
                            let mut parameter = vec![
                                source.clone(),
                                json!({"name": "excludeNested", "valueBoolean": true}),
                            ];
                            parameter.extend(filter.map(|f| json!({"name": "filter", "valueString": f})));
                            if let Some((count, offset)) = page {
                                parameter.push(json!({"name": "count", "valueInteger": count}));
                                parameter.push(json!({"name": "offset", "valueInteger": offset}));
                            }
                            let body = json!({"resourceType": "Parameters", "parameter": parameter});
                            let (status, answer) =
                                app.post_fhir("/ValueSet/$expand", body.to_string()).await;
                            assert_eq!(status, StatusCode::OK, "{name}: {answer}");
                            codes(&answer).into_iter().map(str::to_owned).collect::<Vec<_>>()
                        };
                        // The last round finds the whole expansion stored.
                        let mut sets = Vec::new();
                        for filter in [Some("display"), None, Some("display")] {
                            let mut seen = Vec::new();
                            for count in [2, 3, 1] {
                                let mut pages = Vec::new();
                                for offset in (0..9).step_by(count) {
                                    pages.extend(ask(filter, Some((count, offset))).await);
                                }
                                seen.push(pages);
                                seen.push(ask(filter, None).await);
                            }
                            // Every display matches the filter.
                            let mut sorted = seen[0].clone();
                            sorted.sort_unstable();
                            sorted.dedup();
                            if sorted.len() != seen[0].len() || seen.iter().any(|s| *s != seen[0]) {
                                wrong.push(format!("{name}, {} {filter:?}: {seen:?}", source["name"]));
                            }
                            sets.push(sorted);
                        }
                        assert!(sets.iter().all(|s| *s == sets[0]), "{name}: {sets:?}");
                    }
                }
                assert!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
            }

            /// A code in two versions of a system is two codes, whole and paged.
            #[tokio::test(flavor = "multi_thread")]
            async fn pinned_versions_of_a_system_keep_their_codes() {
                let app = $app;
                let url = "http://fan-out.example/cs/versions";
                let version = |v: &str| {
                    json!({"resource": {
                        "resourceType": "CodeSystem", "id": format!("versions-{v}"),
                        "url": url, "version": v, "status": "active", "content": "complete",
                        "concept": [{"code": "x", "display": format!("X {v}")}, {"code": "y"}]
                    }})
                };
                let systems = json!({"resourceType": "Bundle", "type": "collection",
                                     "entry": [version("1.0.0"), version("2.0.0")]});
                app.import_bundle_ok(&systems.to_string()).await;
                let list = json!([{"code": "x"}, {"code": "y"}]);
                // Equal codes of two versions are put side by side in the answer.
                fn sorted(answer: &Value) -> Vec<&str> {
                    let mut codes = codes(answer);
                    codes.sort_unstable();
                    codes
                }
                for include in [
                    json!([{"system": url, "version": "1.0.0"}, {"system": url, "version": "2.0.0"}]),
                    json!([{"system": url, "version": "1.0.0", "concept": list},
                           {"system": url, "version": "2.0.0", "concept": list}]),
                ] {
                    let whole = expand_body(vec![], json!({"include": include}));
                    let mut paged: Value = serde_json::from_str(&whole).unwrap();
                    paged["parameter"].as_array_mut().unwrap().extend([
                        json!({"name": "count", "valueInteger": 2}),
                        json!({"name": "offset", "valueInteger": 1}),
                    ]);
                    for _ in 0..2 {
                        let (_, answer) = app.post_fhir("/ValueSet/$expand", whole.clone()).await;
                        assert_eq!(sorted(&answer), ["x", "x", "y", "y"], "{answer}");
                        let (_, answer) = app
                            .post_fhir("/ValueSet/$expand", paged.to_string())
                            .await;
                        assert_eq!(sorted(&answer), ["x", "y"], "{answer}");
                        assert_eq!(answer["expansion"]["total"], 4, "{answer}");
                    }
                }
            }

            /// A repeated reference denies the same codes in every exclude that
            /// names it, alone or intersected with another one.
            #[tokio::test(flavor = "multi_thread")]
            async fn repeated_references_exclude_the_same_codes() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let sets = vec![
                    contained("a", colours(&["blue", "red"])),
                    contained("b", colours(&["green", "blue"])),
                ];
                let exclude = |clauses: Value| {
                    json!({"include": [{"system": COLOURS}], "exclude": clauses})
                };
                for (clauses, left) in [
                    (json!([{"valueSet": ["#a", "#b", "#a"]}]), vec!["red", "green", "white"]),
                    (
                        json!([{"valueSet": ["#a", "#b"]}, {"valueSet": ["#b", "#b"]}]),
                        vec!["red", "white"],
                    ),
                    (
                        json!([{"valueSet": ["#b"]}, {"valueSet": ["#a"]}, {"valueSet": ["#b"]}]),
                        vec!["white"],
                    ),
                ] {
                    let (status, body) = app
                        .post_fhir("/ValueSet/$expand", expand_body(sets.clone(), exclude(clauses)))
                        .await;
                    assert_eq!(status, StatusCode::OK, "{body}");
                    assert_eq!(codes(&body), left);
                }
            }

            /// A cycle below an exclude is an error that names the reference
            /// with the cycle, not the one reused beside it.
            #[tokio::test(flavor = "multi_thread")]
            async fn a_cyclic_exclude_beside_a_reused_reference_is_an_error() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let sets = vec![
                    contained("a", colours(&["blue"])),
                    contained("loop", json!({"include": [{"valueSet": ["#a", "#loop"]}]})),
                ];
                let (status, body) = app
                    .post_fhir(
                        "/ValueSet/$expand",
                        expand_body(
                            sets,
                            json!({
                                "include": [{"system": COLOURS}],
                                "exclude": [
                                    {"valueSet": ["#a"]},
                                    {"valueSet": ["#a", "#loop"]},
                                    {"valueSet": ["#loop"]}
                                ]
                            }),
                        ),
                    )
                    .await;
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
                assert_eq!(body["issue"][0]["code"], "processing", "{body}");
                let text = body["issue"][0]["details"]["text"].as_str().unwrap();
                assert!(
                    text.starts_with("Cyclic reference detected when excluding #loop via [#loop"),
                    "{text}"
                );
            }

            /// 64 uses, the most a clause may have, of each of three levels are
            /// 64^3 expansions, past the budget, unless a repeated reference is
            /// expanded once.
            #[tokio::test(flavor = "multi_thread")]
            async fn nested_repeated_references_are_expanded_once() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let repeat = |id: &str| json!({"include": [{"valueSet": vec![id; 64]}]});
                let sets = vec![
                    contained("one", repeat("#two")),
                    contained("two", repeat("#three")),
                    contained("three", colours(&["red"])),
                ];
                let (status, body) = app
                    .post_fhir("/ValueSet/$expand", expand_body(sets, repeat("#one")))
                    .await;
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(codes(&body), ["red"]);
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn a_compose_that_gathers_too_many_codes_is_refused() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                // Ten times all of `MANY`. A reference holds each code once, so
                // two of them in a clause keep the entries within their limit.
                let ten = json!({"include": vec![json!({"system": MANY}); 10]});
                let clauses = 3_000_000 / (2 * MANY_CODES) + 1;
                let (status, body) = app
                    .post_fhir(
                        "/ValueSet/$expand",
                        expand_body(
                            vec![contained("ten", ten)],
                            json!({
                                "include": [{"system": COLOURS}],
                                "exclude": vec![json!({"valueSet": ["#ten", MANY_VS]}); clauses]
                            }),
                        ),
                    )
                    .await;
                assert!(body.to_string().contains("3000000 codes"), "{body}");
                assert_eq!(
                    body["issue"][0]["extension"][0]["valueString"], "VALUESET_TOO_COSTLY",
                    "{body}"
                );
                assert_too_costly((status, body));
            }

            /// The codes of a reference count once where they are gathered and
            /// once more for each further clause: 999 clauses gather
            /// 2,997,000 codes, and the 1000th passes the limit.
            #[tokio::test(flavor = "multi_thread")]
            async fn a_stored_value_set_just_under_the_budget_still_validates() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let stored = |url: &str, clauses: usize| {
                    json!({"resource": {
                        "resourceType": "ValueSet", "url": url, "version": "1.0.0",
                        "status": "active",
                        "compose": {
                            "include": [{"system": COLOURS}],
                            "exclude": vec![json!({"valueSet": [MANY_VS]}); clauses]
                        }
                    }})
                };
                let clauses = 3_000_000 / MANY_CODES;
                let (under, over) = ("urn:fan-out:under", "urn:fan-out:over");
                let sets = json!({"resourceType": "Bundle", "type": "collection", "entry": [
                    stored(under, clauses - 1), stored(over, clauses)
                ]});
                app.import_bundle_ok(&sets.to_string()).await;
                let request = |url: &str| {
                    json!({"resourceType": "Parameters", "parameter": [
                        {"name": "url", "valueUri": url},
                        {"name": "system", "valueUri": COLOURS},
                        {"name": "code", "valueCode": "red"}
                    ]})
                    .to_string()
                };

                let (status, body) = app
                    .post_fhir("/ValueSet/$validate-code", request(under))
                    .await;
                assert_eq!(status, StatusCode::OK, "{body}");
                assert_eq!(result_of(&json!({"resource": body})), Some(true), "{body}");
                assert_too_costly(
                    app.post_fhir("/ValueSet/$validate-code", request(over)).await,
                );
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn hierarchy_terms_past_the_limit_are_refused() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let filter = json!({"property": "concept", "op": "is-a", "value": "red"});
                let clause = |filters: usize| {
                    json!({"system": COLOURS, "filter": vec![filter.clone(); filters]})
                };
                let compose =
                    |extra: usize| json!({"include": [clause(1000)], "exclude": [clause(extra)]});

                let (status, body) = app
                    .post_fhir("/ValueSet/$expand", expand_body(vec![], compose(24)))
                    .await;
                assert_eq!(status, StatusCode::OK, "{body}");
                let (status, body) = app
                    .post_fhir("/ValueSet/$expand", expand_body(vec![], compose(25)))
                    .await;
                assert!(body.to_string().contains("hierarchy terms"), "{body}");
                assert_too_costly((status, body));
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn batch_entries_share_the_principal_unless_they_name_a_value_set() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let coding = |code: &str| {
                    json!({"name": "coding", "valueCoding": {"system": COLOURS, "code": code}})
                };
                let own = json!({"name": "valueSet", "resource": {
                    "resourceType": "ValueSet", "status": "active", "compose": colours(&["blue"])
                }});
                let stored = json!({
                    "name": "url", "valueUri": "http://fan-out.example/vs/white"
                });
                let body = json!({"resourceType": "Parameters", "parameter": [
                    {"name": "tx-resource", "resource": {
                        "resourceType": "ValueSet", "url": "urn:principal", "status": "active",
                        "compose": colours(&["red", "green"])
                    }},
                    {"name": "url", "valueUri": "urn:principal"},
                    validation(json!([coding("red")])),
                    validation(json!([coding("blue")])),
                    validation(json!([coding("blue"), own])),
                    validation(json!([coding("red"), stored])),
                    validation(json!([coding("white"), stored])),
                    validation(json!([
                        {"name": "code", "valueCode": "green"},
                        {"name": "inferSystem", "valueBoolean": true}
                    ])),
                    validation(json!([]))
                ]});
                let (status, answer) = app
                    .post_fhir("/ValueSet/$batch-validate-code", body.to_string())
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                let results: Vec<Option<bool>> = answer["parameter"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(result_of)
                    .collect();
                assert_eq!(
                    results,
                    [
                        Some(true),
                        Some(false),
                        Some(true),
                        Some(false),
                        Some(true),
                        Some(true),
                        None
                    ],
                    "{answer}"
                );
                assert_eq!(
                    answer["parameter"][6]["resource"]["resourceType"],
                    "OperationOutcome"
                );
            }

            /// The same failure of the principal ValueSet reaches every entry.
            #[tokio::test(flavor = "multi_thread")]
            async fn every_batch_entry_reports_a_principal_that_cannot_be_expanded() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let entry = validation(json!([
                    {"name": "coding", "valueCoding": {"system": COLOURS, "code": "red"}}
                ]));
                let body = json!({"resourceType": "Parameters", "parameter": [
                    {"name": "tx-resource", "resource": {
                        "resourceType": "ValueSet", "url": "urn:principal", "status": "active",
                        "compose": {"include": [{"system": COLOURS, "version": "9.9"}]}
                    }},
                    entry, entry
                ]});
                let (status, answer) = app
                    .post_fhir("/ValueSet/$batch-validate-code", body.to_string())
                    .await;
                assert_eq!(status, StatusCode::OK, "{answer}");
                let entries = answer["parameter"].as_array().unwrap();
                assert_eq!(entries.len(), 2);
                assert_eq!(entries[0]["resource"]["resourceType"], "OperationOutcome");
                assert_eq!(entries[0], entries[1]);
            }

            #[tokio::test(flavor = "multi_thread")]
            async fn many_codes_with_many_shared_parameters_are_refused() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let shared = json!({"name": "date", "valueDateTime": "2".repeat(8000)});

                let mut batch = vec![shared; 40];
                batch.resize(1040, json!({"name": "validation"}));
                for form in ["ValueSet", "CodeSystem"] {
                    let (status, body) = app
                        .post_fhir(
                            &format!("/{form}/$batch-validate-code"),
                            json!({"resourceType": "Parameters", "parameter": batch}).to_string(),
                        )
                        .await;
                    assert!(body.to_string().contains("1000 codes to validate"), "{body}");
                    assert_too_costly((status, body));
                }
            }

            /// `useSupplement` counts over the batch and the validation
            /// together, and the refusal says how many came from each.
            #[tokio::test(flavor = "multi_thread")]
            async fn supplements_of_the_batch_and_the_validation_count_together() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                const SUPPLEMENT: &str = "http://fan-out.example/cs/colours-supplement";
                let supplement = json!({"resourceType": "Bundle", "type": "collection", "entry": [
                    {"resource": {
                        "resourceType": "CodeSystem", "url": SUPPLEMENT, "version": "1.0.0",
                        "status": "active", "content": "supplement", "supplements": COLOURS,
                        "concept": [{"code": "red"}]
                    }}
                ]});
                app.import_bundle_ok(&supplement.to_string()).await;
                let used = json!({"name": "useSupplement", "valueCanonical": SUPPLEMENT});
                let entry = |own: usize| {
                    let mut parameter = vec![used.clone(); own];
                    parameter.push(json!({
                        "name": "coding", "valueCoding": {"system": COLOURS, "code": "red"}
                    }));
                    validation(Value::Array(parameter))
                };
                let mut parameter = vec![used.clone(); 20];
                parameter.push(json!({"name": "tx-resource", "resource": {
                    "resourceType": "ValueSet", "url": "urn:principal", "status": "active",
                    "compose": colours(&["red"])
                }}));
                parameter.extend([entry(13), entry(12)]);
                let body = json!({"resourceType": "Parameters", "parameter": parameter});
                for form in ["ValueSet", "CodeSystem"] {
                    let (status, answer) = app
                        .post_fhir(&format!("/{form}/$batch-validate-code"), body.to_string())
                        .await;
                    assert_eq!(status, StatusCode::OK, "{answer}");
                    let issue = &answer["parameter"][0]["resource"]["issue"][0];
                    assert_eq!(issue["code"], "too-costly", "{answer}");
                    assert!(
                        issue["details"]["text"].as_str().unwrap().contains(
                            "at most 32 'useSupplement' parameters, got 33 \
                             (20 shared by the batch and 13 of this validation)"
                        ),
                        "{answer}"
                    );
                    assert_eq!(result_of(&answer["parameter"][1]), Some(true), "{answer}");
                }
            }

            /// A CodeableConcept is refused for its codings times the shared
            /// parameters, and the same shared parameters pass with one coding.
            /// A CodeableConcept carries at most 100 codings, so it takes a
            /// few megabytes of shared parameters to get there.
            #[tokio::test(flavor = "multi_thread")]
            async fn a_codeable_concept_past_the_fan_out_limit_is_refused() {
                let app = $app;
                app.import_bundle_ok(&bundle()).await;
                let body = |url: &str, codings: usize| {
                    let coding = json!({"system": COLOURS, "code": "white"});
                    let mut parameter = vec![
                        json!({"name": "url", "valueUri": url}),
                        json!({"name": "codeableConcept",
                            "valueCodeableConcept": {"coding": vec![coding; codings]}}),
                    ];
                    parameter.extend(
                        (0..400).map(|_| json!({"name": "shared", "valueString": "x".repeat(8000)})),
                    );
                    json!({"resourceType": "Parameters", "parameter": parameter}).to_string()
                };
                for (path, url) in [
                    ("/ValueSet/$validate-code", "http://fan-out.example/vs/white"),
                    ("/CodeSystem/$validate-code", COLOURS),
                ] {
                    let (status, answer) = app.post_fhir(path, body(url, 1)).await;
                    assert_eq!(status, StatusCode::OK, "{answer}");
                    let (status, answer) = app.post_fhir(path, body(url, 100)).await;
                    assert!(
                        answer.to_string().contains("100 codes to validate"),
                        "{path}: {answer}"
                    );
                    assert_too_costly((status, answer));
                }
            }
        }
    };
}

#[cfg(feature = "sqlite")]
scenarios!(sqlite, common::TestApp::new());

#[cfg(feature = "postgres")]
scenarios!(postgres, common::TestAppPg::new_isolated().await);

/// Each use of a reference that is not found gives its own warning, also when
/// the reference is looked up only once.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_repeated_missing_reference_warns_for_every_use() {
    let app = common::TestApp::new();
    app.import_bundle_ok(&bundle()).await;
    let missing = "http://fan-out.example/vs/missing";
    let (status, body) = app
        .post_fhir(
            "/ValueSet/$expand",
            expand_body(
                vec![],
                json!({"include": [
                    {"system": COLOURS, "concept": [{"code": "red"}]},
                    {"valueSet": [missing, missing]},
                    {"valueSet": [missing]}
                ]}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes(&body), ["red"]);
    let warnings = body["expansion"]["parameter"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["name"] == "warning")
        .count();
    assert_eq!(warnings, 3, "{body}");
}

/// A URL with a multi-byte character across byte 80 is shortened for the log,
/// not cut in the middle of the character.
#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_long_non_ascii_url_is_answered_not_panicked_on() {
    let app = common::TestApp::new();
    let url = format!("http://x/{}€€", "a".repeat(70));
    let (status, body) = app
        .post_fhir(
            "/ValueSet/$expand",
            json!({"resourceType": "Parameters", "parameter": [
                {"name": "url", "valueUri": url}
            ]})
            .to_string(),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

/// Sends one request to `router`, with `body` as FHIR JSON.
async fn send(
    router: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    use tower::ServiceExt;

    let body = body.map_or_else(String::new, Value::to_string);
    let request = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/fhir+json")
        .body(axum::body::Body::from(body))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await;
    let json = serde_json::from_slice(&bytes.unwrap()).unwrap_or(Value::Null);
    (status, json)
}

/// The scenario of the two tests below, on a server that allows a code system
/// 5 closure rows: a chain of two concepts takes 3, one of three takes 6.
async fn a_code_system_over_the_closure_limit_is_not_written(router: axum::Router) {
    const URL: &str = "http://fan-out.example/cs/chain";
    let chain = |below: Value| {
        json!({"resourceType": "CodeSystem", "id": "chain", "url": URL, "status": "active",
            "content": "complete",
            "concept": [{"code": "a", "concept": [{"code": "b", "concept": below}]}]})
    };
    let small = chain(json!([]));
    let large = chain(json!([{"code": "c"}]));
    let lookup = |code: &str| format!("/CodeSystem/$lookup?system={URL}&code={code}");

    assert_too_costly(send(&router, "POST", "/CodeSystem", Some(&large)).await);
    assert_too_costly(send(&router, "PUT", "/CodeSystem/chain", Some(&large)).await);
    let (status, found) = send(&router, "GET", &format!("/CodeSystem?url={URL}"), None).await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert!(
        found["entry"].as_array().is_none_or(Vec::is_empty),
        "{found}"
    );
    let (status, body) = send(&router, "GET", "/CodeSystem/chain", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = send(&router, "GET", &lookup("a"), None).await;
    assert_ne!(status, StatusCode::OK, "{body}");

    // A refused replacement leaves the resource and its concepts as they were.
    let (status, body) = send(&router, "PUT", "/CodeSystem/chain", Some(&small)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (_, before) = send(&router, "GET", "/CodeSystem/chain", None).await;
    assert_too_costly(send(&router, "PUT", "/CodeSystem/chain", Some(&large)).await);
    let (_, after) = send(&router, "GET", "/CodeSystem/chain", None).await;
    assert_eq!(before, after);
    let (status, body) = send(&router, "GET", &lookup("b"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(&router, "GET", &lookup("c"), None).await;
    assert_ne!(status, StatusCode::OK, "{body}");
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn a_rest_write_over_the_closure_limit_stores_nothing_on_sqlite() {
    use helios_hts::{backends::SqliteTerminologyBackend, config::HtsConfig, state::AppState};
    use helios_persistence::backends::sqlite::SqliteBackend;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("hts.db");
    let store = SqliteBackend::open(&path).unwrap();
    store.init_schema().unwrap();
    let backend = SqliteTerminologyBackend::new(path.to_str().unwrap())
        .unwrap()
        .with_max_closure_rows(5);
    let state = AppState::new(backend).with_resource_store(store);
    let router = helios_hts::server::create_app(&HtsConfig::default(), state);
    a_code_system_over_the_closure_limit_is_not_written(router).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread")]
async fn a_rest_write_over_the_closure_limit_stores_nothing_on_postgres() {
    use helios_hts::{backends::PostgresTerminologyBackend, config::HtsConfig, state::AppState};
    use helios_persistence::backends::postgres::PostgresBackend;

    let url = common::TestAppPg::isolated_database_url().await;
    let store = PostgresBackend::from_connection_string(&url).await.unwrap();
    let backend = PostgresTerminologyBackend::new(&url)
        .await
        .unwrap()
        .with_max_closure_rows(5);
    let state = AppState::new(backend).with_resource_store_pg(store);
    let router = helios_hts::server::create_app(&HtsConfig::default(), state);
    a_code_system_over_the_closure_limit_is_not_written(router).await;
}
