//! Limits on the work one ValueSet request can cause: large `compose` bodies
//! are answered or refused without a server error, and a
//! `$batch-validate-code` reads a bounded number of rows (SQLite backend).

#![cfg(feature = "sqlite")]

mod common;

use axum::http::StatusCode;
use common::{TestApp, bundles};
use serde_json::{Value, json};

const SYS: &str = bundles::VCL_CS_URL;

async fn app() -> TestApp {
    let app = TestApp::new();
    app.import_bundle_ok(bundles::vcl_bundle()).await;
    app
}

async fn import(app: &TestApp, resource: Value) {
    let bundle = json!({
        "resourceType": "Bundle", "type": "collection", "entry": [{ "resource": resource }]
    });
    app.import_bundle_ok(&bundle.to_string()).await;
}

/// `$expand` of an inline ValueSet with `compose`, plus `extra` parameters.
async fn expand(app: &TestApp, compose: &Value, extra: &[Value]) -> (StatusCode, Value) {
    let mut parameter = vec![json!({
        "name": "valueSet",
        "resource": { "resourceType": "ValueSet", "status": "active", "compose": compose }
    })];
    parameter.extend_from_slice(extra);
    let body = json!({ "resourceType": "Parameters", "parameter": parameter });
    app.post_fhir("/ValueSet/$expand", body.to_string()).await
}

/// The codes of a flat expansion, sorted, repeats included.
fn codes_of(body: &Value) -> Vec<&str> {
    let mut codes: Vec<&str> = body["expansion"]["contains"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["code"].as_str())
        .collect();
    codes.sort_unstable();
    codes
}

fn region_filter(region: &str) -> Value {
    json!({ "property": "region", "op": "=", "value": region })
}

/// `n` includes with one property filter each. Two regions exist; the first
/// include and every tenth after it select `upper`, the last one `lower`.
fn property_includes(n: usize) -> Value {
    let includes: Vec<Value> = (0..n)
        .map(|i| {
            let region = match i {
                _ if i == n - 1 => "lower".to_string(),
                _ if i % 10 == 0 => "upper".to_string(),
                _ => format!("none-{i}"),
            };
            json!({ "system": SYS, "filter": [region_filter(&region)] })
        })
        .collect();
    json!({ "include": includes })
}

#[tokio::test]
async fn expand_joins_property_filter_includes_past_the_sqlite_compound_limit() {
    // One query for every 100 includes: SQLite refuses a compound SELECT of
    // more than 500 terms. A concept matched by several includes is listed
    // once however many queries there are.
    for n in [100, 101, 600] {
        let compose = property_includes(n);
        let (status, body) = expand(&app().await, &compose, &[]).await;
        assert_eq!(status, StatusCode::OK, "{n} includes: {body}");
        assert_eq!(codes_of(&body), ["arm", "head", "leg"], "{n} includes");

        // On a fresh server, so the page is not cut from a cached answer.
        let count = json!({ "name": "count", "valueInteger": 2 });
        let (status, body) = expand(&app().await, &compose, &[count]).await;
        assert_eq!(status, StatusCode::OK, "{n} includes, paged: {body}");
        assert_eq!(codes_of(&body).len(), 2, "{n} includes, paged: {body}");
    }
}

#[tokio::test]
async fn expand_accepts_more_property_filters_than_sqlite_binds() {
    // Two includes whose filters need more than SQLite's 32 766 parameters.
    let app = app().await;
    let include =
        |region: &str| json!({ "system": SYS, "filter": vec![region_filter(region); 9_000] });
    let compose = json!({ "include": [include("upper"), include("lower")] });
    let (status, body) = expand(&app, &compose, &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes_of(&body), ["arm", "head", "leg"]);
}

/// `body` without what differs between two runs of the same expansion.
fn stable(mut body: Value) -> Value {
    let expansion = body["expansion"].as_object_mut().expect("an expansion");
    expansion.remove("identifier");
    expansion.remove("timestamp");
    body
}

#[tokio::test]
async fn expansions_are_the_same_with_one_query_and_with_several() {
    let include = |system: &str, region: &str, version: Option<&str>| {
        let mut include = json!({ "system": system, "filter": [region_filter(region)] });
        if let Some(version) = version {
            include["version"] = json!(version);
        }
        include
    };
    let upper = include(SYS, "upper", None);
    let lower = include(SYS, "lower", None);
    let missing = include("http://hts.test/not-there", "upper", None);
    // (first include, what the others repeat, what the last one is)
    let cases = [
        // Definition order is arm, leg, head: not the order of the clauses,
        // and not that of the codes.
        ("order", &lower, include(SYS, "none", None), upper.clone()),
        (
            "order reversed",
            &upper,
            include(SYS, "none", None),
            lower.clone(),
        ),
        (
            "version",
            &upper,
            include(SYS, "none", None),
            include(SYS, "lower", Some("1.0")),
        ),
        ("empty value", &upper, include(SYS, "", None), lower.clone()),
        ("unknown system", &missing, missing.clone(), missing.clone()),
    ];
    for (name, first, middle, last) in cases {
        let mut bodies = Vec::new();
        for n in [3, 100, 101, 250] {
            let mut includes = vec![middle.clone(); n];
            includes[0] = first.clone();
            includes[n - 1] = last.clone();
            let compose = json!({ "include": includes });
            let paged = json!({ "name": "count", "valueInteger": 2 });
            for extra in [&[][..], &[paged]] {
                // A fresh server, so nothing is answered from a cache.
                let (status, body) = expand(&app().await, &compose, extra).await;
                assert_eq!(status, StatusCode::OK, "{name}, {n} includes: {body}");
                bodies.push((n, extra.len(), stable(body)));
            }
        }
        for (n, extra, body) in &bodies {
            let (_, _, one_query) = &bodies[*extra];
            assert_eq!(body, one_query, "{name}, {n} includes, {extra} extra");
        }
    }
}

#[tokio::test]
async fn an_include_split_over_several_queries_keeps_its_and() {
    // 600 filters need two queries; only `arm` has every property.
    let app = app().await;
    let mut filters = vec![region_filter("upper"); 599];
    filters.push(json!({ "property": "paired", "op": "=", "value": "true" }));
    let none = json!({ "system": SYS, "filter": [region_filter("none")] });
    let compose = json!({ "include": [{ "system": SYS, "filter": filters }, none] });
    let (status, body) = expand(&app, &compose, &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes_of(&body), ["arm"]);
}

#[tokio::test]
async fn expand_refuses_filters_that_read_more_rows_than_the_limit() {
    // The two filters read 2 + 2 rows, whatever is left at the end.
    let filters =
        json!([region_filter("upper"), { "property": "paired", "op": "=", "value": "true" }]);
    let compose = json!({ "include": [{ "system": SYS, "filter": filters }] });
    for (limit, expected) in [(4, StatusCode::OK), (3, StatusCode::UNPROCESSABLE_ENTITY)] {
        let app = app_with_limit(limit).await;
        let (status, body) = expand(&app, &compose, &[]).await;
        assert_eq!(status, expected, "limit {limit}: {body}");
        if status != StatusCode::OK {
            assert_eq!(body["issue"][0]["code"], "too-costly", "{body}");
            assert!(body.to_string().contains("HTS_MAX_COMPOSE_ROWS"), "{body}");
        }
    }
}

async fn app_with_limit(max_compose_rows: usize) -> TestApp {
    let app = TestApp::with_max_compose_rows(max_compose_rows);
    app.import_bundle_ok(bundles::vcl_bundle()).await;
    app
}

/// A ValueSet that holds the whole of [`SYS`] (five rows) `n` times.
fn whole_system(n: usize) -> Value {
    json!({
        "resourceType": "ValueSet", "status": "active",
        "compose": { "include": vec![json!({ "system": SYS }); n] }
    })
}

/// `$batch-validate-code` with `principal` as the ValueSet of the batch. There
/// is an item for each of `own`, all for the code `arm`; `Some` is a ValueSet
/// of the item's own. Returns the text of each refused item, or `None` for a code found.
async fn batch(app: &TestApp, principal: Value, own: &[Option<Value>]) -> Vec<Option<String>> {
    let mut parameter = vec![json!({ "name": "tx-resource", "resource": principal })];
    parameter.extend(own.iter().map(|own| {
        let mut item = vec![json!({
            "name": "coding", "valueCoding": { "system": SYS, "code": "arm" }
        })];
        item.extend(
            own.iter()
                .map(|vs| json!({ "name": "valueSet", "resource": vs })),
        );
        json!({
            "name": "validation",
            "resource": { "resourceType": "Parameters", "parameter": item }
        })
    }));
    let body = json!({ "resourceType": "Parameters", "parameter": parameter }).to_string();
    let (status, body) = app.post_fhir("/ValueSet/$batch-validate-code", body).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["parameter"].as_array().unwrap();
    assert_eq!(items.len(), own.len());
    items
        .iter()
        .map(|item| {
            let item = &item["resource"];
            if item["resourceType"] == "OperationOutcome" {
                assert_eq!(item["issue"][0]["code"], "too-costly", "{item}");
                Some(
                    item["issue"][0]["details"]["text"]
                        .as_str()
                        .unwrap()
                        .to_string(),
                )
            } else {
                let parameter = item["parameter"].as_array().unwrap();
                let result = parameter.iter().find(|p| p["name"] == "result").unwrap();
                assert_eq!(result["valueBoolean"], true, "{item}");
                None
            }
        })
        .collect()
}

#[tokio::test]
async fn a_batch_evaluates_its_value_set_once() {
    // A limit of 5 rows allows 50 for the whole batch: ten evaluations.
    let app = app_with_limit(5).await;
    assert_eq!(
        batch(&app, whole_system(1), &vec![None; 40]).await,
        vec![None; 40]
    );

    // Too costly: every item says so, and the one with a value set of its own
    // still has rows left to be answered with.
    let mut own = vec![None; 40];
    own.push(Some(whole_system(1)));
    let mut answers = batch(&app, whole_system(2), &own).await;
    assert_eq!(answers.pop(), Some(None));
    for answer in &answers {
        let text = answer.as_deref().expect("a refused item");
        assert!(text.contains("reads more than 5 codes"), "{text}");
        assert_eq!(answer, &answers[0]);
    }
}

#[tokio::test]
async fn a_batch_reads_a_bounded_number_of_rows_in_total() {
    // Each value set reads six rows and none is like another, so nothing is
    // answered from a cache.
    let own: Vec<Option<Value>> = (0..40)
        .map(|i| {
            let mut vs = whole_system(1);
            vs["compose"]["exclude"] =
                json!([{ "system": SYS, "concept": [{ "code": format!("none-{i}") }] }]);
            Some(vs)
        })
        .collect();
    let app = app_with_limit(6).await;
    let answers = batch(&app, whole_system(1), &own).await;
    assert_eq!(answers[..10], vec![None; 10]);
    for answer in &answers[10..] {
        let text = answer.as_deref().expect("a refused item");
        assert!(text.contains("more than 60 codes in total"), "{text}");
    }
}

#[tokio::test]
async fn a_batch_reads_a_stored_value_set_once() {
    // The stored value set has five rows, and ten times that is the total.
    let app = app_with_limit(5).await;
    let url = "http://hts.test/vs/whole-system";
    let mut stored = whole_system(1);
    stored["url"] = json!(url);
    stored["id"] = json!("whole-system");
    import(&app, stored).await;

    // Different codes, so no answer comes from a cache.
    let codes: Vec<String> = (0..40).map(|i| format!("none-{i}")).collect();
    let request = common::batch_by_url(url, SYS, &codes);
    // The second batch starts with the expansion already stored.
    for _ in 0..2 {
        let (status, body) = app
            .post_fhir("/ValueSet/$batch-validate-code", request.clone())
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for item in body["parameter"].as_array().unwrap() {
            assert_eq!(item["resource"]["resourceType"], "Parameters", "{item}");
        }
    }
}

#[tokio::test]
async fn property_includes_with_a_version_read_that_version() {
    let app = TestApp::new();
    let url = "http://hts.test/cs/two-versions";
    for (version, code) in [("1.0", "old"), ("2.0", "new")] {
        let cs = json!({
            "resourceType": "CodeSystem", "id": code, "url": url, "version": version,
            "name": "TwoVersions", "status": "active", "content": "complete",
            "property": [
                { "code": "region", "type": "code" }, { "code": "side", "type": "code" }
            ],
            "concept": [{ "code": code, "property": [
                { "code": "region", "valueCode": "upper" },
                { "code": "side", "valueCode": "left" }
            ] }]
        });
        import(&app, cs).await;
    }
    let upper = |version: &str| json!({ "system": url, "version": version, "filter": [region_filter("upper")] });
    let left = json!({
        "system": url, "version": "1.0",
        "filter": [{ "property": "side", "op": "=", "value": "left" }]
    });
    for (includes, expected) in [
        (json!([upper("1.0"), upper("2.0")]), vec!["new", "old"]),
        // Both match the same concept, which is listed once.
        (json!([upper("1.0"), left]), vec!["old"]),
    ] {
        let (status, body) = expand(&app, &json!({ "include": includes }), &[]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(codes_of(&body), expected, "{body}");
        assert_eq!(body["expansion"]["total"], expected.len(), "{body}");
    }
}

#[tokio::test]
async fn the_expansion_limit_does_not_depend_on_earlier_requests() {
    let app = TestApp::with_max_expansion_size(2);
    common::assert_the_expansion_limit_ignores_earlier_requests(
        "http://hts.test/cs/limit",
        async |path: &str, body: String| app.post_fhir(path, body).await,
    )
    .await;
}

#[tokio::test]
async fn a_tree_ignores_count_and_not_the_expansion_limit() {
    let limited = TestApp::with_max_expansion_size(2);
    let unlimited = app().await;
    limited.import_bundle_ok(bundles::vcl_bundle()).await;
    unlimited.import_bundle_ok(bundles::vcl_bundle()).await;
    common::assert_a_tree_ignores_count(
        async |path: &str, body: String| limited.post_fhir(path, body).await,
        async |path: &str, body: String| unlimited.post_fhir(path, body).await,
    )
    .await;
}

#[tokio::test]
async fn a_filtered_tree_holds_every_match() {
    let app = app().await;
    common::assert_a_filtered_tree_is_complete(
        "http://hts.test/cs/many",
        common::MANY_MATCHES,
        async |path: &str, body: String| app.post_fhir(path, body).await,
    )
    .await;
}

#[tokio::test]
async fn an_implicit_value_set_can_be_a_tree() {
    let limited = TestApp::with_max_expansion_size(2);
    let unlimited = app().await;
    limited.import_bundle_ok(bundles::vcl_bundle()).await;
    unlimited.import_bundle_ok(bundles::vcl_bundle()).await;
    common::assert_an_implicit_value_set_can_be_a_tree(
        async |path: &str, body: String| limited.post_fhir(path, body).await,
        async |path: &str, body: String| unlimited.post_fhir(path, body).await,
    )
    .await;
}

/// Reading every match counts towards the row budget, as does the implicit
/// value set that a tree is built from.
#[tokio::test]
async fn reading_every_match_spends_the_row_budget() {
    let system = "http://hts.test/cs/many";
    let app = TestApp::with_max_compose_rows(1_000);
    import(&app, common::many_matches(system, common::MANY_MATCHES)).await;
    let is_a = |code: &str| {
        json!({ "system": system,
            "filter": [{ "property": "concept", "op": "is-a", "value": code }] })
    };
    let (is_late, is_top) = (is_a("late"), is_a("top"));
    let inline = |include: Value| {
        json!({ "name": "valueSet", "resource": {
            "resourceType": "ValueSet", "status": "active", "compose": { "include": include }
        }})
    };
    for (value_set, tree) in [
        (inline(json!([is_top])), true),
        (inline(json!([is_top])), false),
        (inline(json!([is_late, { "system": system }])), true),
        (inline(json!([is_late, { "system": system }])), false),
        (
            json!({ "name": "url", "valueUri": format!("{system}?fhir_vs") }),
            true,
        ),
    ] {
        let request = json!({ "resourceType": "Parameters", "parameter": [
            value_set,
            { "name": "hierarchical", "valueBoolean": tree },
            { "name": "filter", "valueString": "term" },
            { "name": "count", "valueInteger": if tree { 1 } else { 0 } }
        ]});
        let (status, body) = app
            .post_fhir("/ValueSet/$expand", request.to_string())
            .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{value_set}: {body}"
        );
        assert_eq!(
            body["issue"][0]["code"], "too-costly",
            "{value_set}: {body}"
        );
    }
}

#[tokio::test]
async fn a_filtered_list_is_complete_or_refused() {
    let limited = TestApp::with_max_expansion_size(100);
    let unlimited = app().await;
    common::assert_a_filtered_list_is_complete(
        "http://hts.test/cs/flat",
        common::MANY_MATCHES,
        async |path: &str, body: String| limited.post_fhir(path, body).await,
        async |path: &str, body: String| unlimited.post_fhir(path, body).await,
    )
    .await;
}

/// The filtered expansion of `include`: its total and its codes in order.
async fn filtered(
    app: &TestApp,
    include: &Value,
    filter: &str,
    page: Option<(usize, usize)>,
) -> (Value, Vec<String>) {
    let mut parameter = vec![
        json!({ "name": "valueSet", "resource": {
            "resourceType": "ValueSet", "status": "active", "compose": { "include": include }
        }}),
        json!({ "name": "excludeNested", "valueBoolean": true }),
        json!({ "name": "filter", "valueString": filter }),
    ];
    if let Some((offset, count)) = page {
        parameter.push(json!({ "name": "offset", "valueInteger": offset }));
        parameter.push(json!({ "name": "count", "valueInteger": count }));
    }
    let request = json!({ "resourceType": "Parameters", "parameter": parameter });
    let (status, body) = app
        .post_fhir("/ValueSet/$expand", request.to_string())
        .await;
    assert_eq!(status, StatusCode::OK, "{include}, {filter}: {body}");
    let expansion = &body["expansion"];
    let codes = common::codes_in_tree(&expansion["contains"]);
    (expansion["total"].clone(), codes)
}

/// However many codes match, the pages of a subtree are cut from one list and
/// state its size, whatever their `count`.
#[tokio::test]
async fn the_pages_of_a_filtered_subtree_come_from_one_list() {
    let system = "http://hts.test/cs/subtree";
    let app = TestApp::with_max_expansion_size(100_000);
    // The best match for "term" is the last code but one, and the longer
    // displays come first in the code system.
    let mut concepts: Vec<Value> = (0..5_100)
        .map(|i| {
            let long = "very ".repeat(3 - i * 3 / 5_100);
            json!({ "code": (10_000 + i).to_string(), "display": format!("A {long}long term {i}") })
        })
        .collect();
    concepts.push(json!({ "code": "99999", "display": "Term" }));
    concepts.push(json!({ "code": "20000", "display": "Rarely", "concept": [
        { "code": "20001", "display": "Rare" }, { "code": "20002", "display": "One term" }
    ]}));
    let matches = 5_102;
    let code_system = json!({
        "resourceType": "CodeSystem", "url": system, "version": "1.0", "status": "active",
        "content": "complete", "hierarchyMeaning": "is-a",
        "concept": [{ "code": "1", "display": "Top", "concept": concepts }]
    });
    import(&app, code_system).await;

    let include = |property: &str, op: &str, value: &str| {
        json!([{ "system": system,
            "filter": [{ "property": property, "op": op, "value": value }] }])
    };
    for include in [
        include("concept", "is-a", "1"),
        include("code", "descendent-of", "1"),
        include("constraint", "=", "<< 1 |Top|"),
    ] {
        let (total, all) = filtered(&app, &include, "Term", None).await;
        assert_eq!((total, all.len()), (json!(matches), matches), "{include}");
        assert_eq!(all[..2], ["99999", "20002"], "{include}");
        for (offset, count) in [
            (0, 1),
            (0, 20),
            (15, 20),
            (0, 1_000),
            (5_090, 50),
            (6_000, 5),
        ] {
            let case = format!("{include}, {offset}+{count}");
            let (total, page) = filtered(&app, &include, "Term", Some((offset, count))).await;
            let expected: Vec<String> = all.iter().skip(offset).take(count).cloned().collect();
            assert_eq!(page, expected, "{case}");
            assert_eq!(total, matches, "{case}");
        }
        let (total, page) = filtered(&app, &include, "rare", Some((0, 1))).await;
        assert_eq!((total, page), (json!(2), vec!["20001".into()]), "{include}");
    }
    // A common word in a small subtree.
    let small = include("concept", "descendent-of", "20000");
    let found = filtered(&app, &small, "term", Some((0, 20))).await;
    assert_eq!(found, (json!(1), vec!["20002".into()]));
}

/// A code system of `version` with the concepts `(code, display, parent)`, each
/// with the property `region` = `upper`.
fn flat_code_system(url: &str, version: &str, concepts: &[(&str, &str, &str)]) -> Value {
    let concepts: Vec<Value> = concepts
        .iter()
        .map(|(code, display, parent)| {
            let mut property = vec![json!({ "code": "region", "valueCode": "upper" })];
            if !parent.is_empty() {
                property.push(json!({ "code": "parent", "valueCode": parent }));
            }
            json!({ "code": code, "display": display, "property": property })
        })
        .collect();
    json!({
        "resourceType": "CodeSystem", "id": format!("cs-{version}"), "url": url,
        "version": version, "name": "Flat", "status": "active", "content": "complete",
        "hierarchyMeaning": "is-a", "concept": concepts,
        "property": [{ "code": "region", "type": "code" }, { "code": "parent", "type": "code" }]
    })
}

/// Ways to select every code below `top`, `top` included, of a code system where
/// that is all there are. Each takes another way through the filtered expansion.
fn whole_by_every_route(system: &str, top: &str) -> Vec<Value> {
    let filter = |property: &str, op: &str, value: &str| json!({ "property": property, "op": op, "value": value });
    let region = filter("region", "=", "upper");
    let below = filter("concept", "is-a", top);
    let any = filter("code", "regex", ".+");
    let filters = [
        json!([]),
        json!([below]),
        json!([filter("constraint", "=", &format!("<< {top}"))]),
        json!([filter("constraint", "=", &format!("<< {top} OR {top}"))]),
        json!([any]),
        json!([region]),
        json!([below, region]),
        json!([below, region, any]),
    ];
    filters
        .into_iter()
        .map(|filters| json!({ "system": system, "filter": filters }))
        .collect()
}

/// A text filter ignores case beyond ASCII too, on every route, and whether or
/// not an earlier request has left the codes in memory.
#[tokio::test]
async fn a_filter_ignores_case_beyond_ascii_on_every_route() {
    let system = "http://hts.test/cs/case";
    let concepts = [
        ("1", "Top", ""),
        ("2", "R\u{c9}A", "1"),
        ("3", "Rea", "1"),
        ("4", "AB\u{130}DE", "1"),
        ("5", "abide", "1"),
        ("6", "\u{10d3}\u{10d4}\u{10d5}\u{10d8}", "1"),
    ];
    let mut routes = whole_by_every_route(system, "1");
    routes.push(json!({ "system": system, "concept": [
        { "code": "2" }, { "code": "3" }, { "code": "4" }, { "code": "5" }, { "code": "6" }
    ]}));
    let cases = [
        ("\u{e9}", vec!["2"]),
        ("\u{e9}a", vec!["2"]),
        ("R\u{e9}a", vec!["2"]),
        ("rea", vec!["3"]),
        // Anywhere in the text, not only at the start of a word.
        ("ea", vec!["3"]),
        ("B", vec!["5", "4"]),
        // `İ` is an `i` with a combining dot in lower case.
        ("\u{130}DE", vec!["4"]),
        ("ab\u{130}", vec!["4"]),
        ("abi", vec!["5", "4"]),
        ("ABID", vec!["5"]),
        ("\u{1c93}\u{1c94}\u{1c95}", vec!["6"]),
    ];
    // The second kind of include puts a whole code system next to another one.
    let other = json!({ "system": SYS, "filter": [
        { "property": "concept", "op": "is-a", "value": "none" }
    ]});
    for route in &routes {
        for include in [json!([route]), json!([route, other])] {
            let app = app().await;
            import(&app, flat_code_system(system, "1.0", &concepts)).await;
            for pass in ["first", "second"] {
                for (filter, expected) in &cases {
                    let (_, codes) = filtered(&app, &include, filter, Some((0, 9))).await;
                    assert_eq!(codes, *expected, "{include}, {filter}, {pass}");
                }
            }
        }
    }

    for url in [
        format!("{system}?fhir_vs"),
        format!("{system}?fhir_vs=isa/1"),
    ] {
        for (filter, expected) in &cases {
            // On a fresh server, as the first request has the set loaded into
            // memory for the ones after it.
            let app = app().await;
            import(&app, flat_code_system(system, "1.0", &concepts)).await;
            let request = json!({ "resourceType": "Parameters", "parameter": [
                { "name": "url", "valueUri": url },
                { "name": "filter", "valueString": filter },
                { "name": "count", "valueInteger": 9 }
            ]});
            let mut expected = expected.clone();
            expected.sort_unstable();
            for wait in [0, 200] {
                tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                let (status, body) = app
                    .post_fhir("/ValueSet/$expand", request.to_string())
                    .await;
                assert_eq!(status, StatusCode::OK, "{url}, {filter}: {body}");
                assert_eq!(codes_of(&body), expected, "{url}, {filter}, {wait}");
            }
        }
    }
}

/// The pages of codes that are kept in memory are cut from the same list as
/// the page that was read from the database.
#[tokio::test]
async fn the_pages_of_a_filtered_expansion_do_not_depend_on_what_is_in_memory() {
    let system = "http://hts.test/cs/pages";
    let displays: Vec<(String, String)> = (0..60)
        .map(|i| (format!("{:03}", i), format!("{} term", "x".repeat(60 - i))))
        .collect();
    let mut concepts: Vec<(&str, &str, &str)> = displays
        .iter()
        .map(|(code, display)| (code.as_str(), display.as_str(), "999"))
        .collect();
    concepts.push(("998", "Term", "999"));
    concepts.push(("999", "Top", ""));
    for route in whole_by_every_route(system, "999") {
        let include = json!([route]);
        let app = app().await;
        import(&app, flat_code_system(system, "1.0", &concepts)).await;
        let mut paged = Vec::new();
        for page in 0..7 {
            let (_, codes) = filtered(&app, &include, "term", Some((page * 10, 10))).await;
            paged.extend(codes);
        }
        let mut expected = vec!["998".to_string()];
        expected.extend((0..60).rev().map(|i| format!("{i:03}")));
        assert_eq!(paged, expected, "{include}");
        let (total, codes) = filtered(&app, &include, "term", None).await;
        assert_eq!((total, codes), (json!(61), expected), "{include}");
    }
}

/// A code that several includes select is listed and counted once.
#[tokio::test]
async fn a_filtered_expansion_lists_a_code_once() {
    let system = "http://hts.test/cs/overlap";
    let concepts = [
        ("1", "Top term", ""),
        ("2", "Term", "1"),
        ("3", "Rare", "1"),
    ];
    let mut routes = whole_by_every_route(system, "1");
    routes.push(json!({ "system": system, "concept": [
        { "code": "2" }, { "code": "1" }, { "code": "2" }
    ]}));
    for first in &routes {
        for second in &routes {
            let app = app().await;
            import(&app, flat_code_system(system, "1.0", &concepts)).await;
            let include = json!([first, second]);
            for page in [Some((0, 9)), Some((0, 9)), None] {
                let found = filtered(&app, &include, "term", page).await;
                let expected = (json!(2), vec!["2".to_string(), "1".to_string()]);
                assert_eq!(found, expected, "{include}, {page:?}");
            }
        }
    }

    // With an exclude, the filter is applied to the finished expansion.
    let app = app().await;
    import(&app, flat_code_system(system, "1.0", &concepts)).await;
    let url = "http://hts.test/vs/overlap";
    let value_set = json!({
        "resourceType": "ValueSet", "id": "overlap", "url": url, "status": "active",
        "compose": { "include": [routes[0]] }
    });
    import(&app, value_set).await;
    let compose = json!({
        "include": [routes[0], routes[1], { "valueSet": [url] }],
        "exclude": [{ "system": system, "concept": [{ "code": "1" }] }]
    });
    let filter = json!({ "name": "filter", "valueString": "term" });
    let (status, body) = expand(&app, &compose, &[filter]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes_of(&body), ["2"], "{body}");
    assert_eq!(body["expansion"]["total"], 1, "{body}");
}

/// A filtered expansion, and a page of a subtree, read the version of the code
/// system that the include or the request names.
#[tokio::test]
async fn a_filtered_expansion_reads_the_version_asked_for() {
    let system = "http://hts.test/cs/versions";
    let (old, new) = ("Old term", "New term");
    let text = [json!({ "name": "filter", "valueString": "term" })];
    let page = [json!({ "name": "count", "valueInteger": 9 })];
    let both = [text.clone(), page.clone()].concat();
    let pin = |name: &str, version: &str| json!({ "name": name, "valueUri": format!("{system}|{version}") });

    for route in whole_by_every_route(system, "1") {
        let app = app().await;
        import(&app, flat_code_system(system, "1.0", &[("1", old, "")])).await;
        import(&app, flat_code_system(system, "2.0", &[("1", new, "")])).await;
        let with_version = |version: &str| {
            let mut include = route.clone();
            include["version"] = version.into();
            include
        };
        let displays = async |include: Value, extra: &[Value]| {
            let (status, body) = expand(&app, &json!({ "include": include }), extra).await;
            assert_eq!(status, StatusCode::OK, "{include}: {body}");
            let contains = body["expansion"]["contains"].as_array().cloned();
            let mut displays: Vec<String> = contains
                .unwrap_or_default()
                .iter()
                .map(|c| c["display"].as_str().unwrap_or_default().to_owned())
                .collect();
            displays.sort_unstable();
            displays
        };
        for extra in [&text[..], &both, &both, &page] {
            let case = format!("{route}, {extra:?}");
            let with = |more: Value| [extra, &[more]].concat();
            assert_eq!(displays(json!([route]), extra).await, [new], "{case}");
            for version in ["1.0", "1.x"] {
                let include = json!([with_version(version)]);
                assert_eq!(displays(include, extra).await, [old], "{case}, {version}");
            }
            let forced = with(pin("force-system-version", "1.0"));
            let include = json!([with_version("2.0")]);
            assert_eq!(displays(include, &forced).await, [old], "{case}, forced");
            let default = with(pin("system-version", "1.0"));
            assert_eq!(
                displays(json!([route]), &default).await,
                [old],
                "{case}, default"
            );
            let include = json!([with_version("2.0")]);
            assert_eq!(displays(include, &default).await, [new], "{case}, own");
            // Each version has a code of its own.
            let include = json!([with_version("1.0"), with_version("2.0")]);
            assert_eq!(displays(include, extra).await, [new, old], "{case}, both");

            let compose = json!({ "include": [with_version("3.0")] });
            let (status, body) = expand(&app, &compose, extra).await;
            assert_ne!(status, StatusCode::OK, "{case}: {body}");
            assert!(
                body.to_string().contains("Valid versions"),
                "{case}: {body}"
            );
        }

        // Of a stored value set.
        let url = "http://hts.test/vs/pinned";
        import(
            &app,
            json!({
                "resourceType": "ValueSet", "id": "pinned", "url": url, "status": "active",
                "compose": { "include": [with_version("1.0")] }
            }),
        )
        .await;
        for (extra, expected) in [
            (both.to_vec(), old),
            (
                [&both[..], &[pin("force-system-version", "2.0")]].concat(),
                new,
            ),
        ] {
            let mut parameter = vec![json!({ "name": "url", "valueUri": url })];
            parameter.extend(extra);
            let request = json!({ "resourceType": "Parameters", "parameter": parameter });
            let (status, body) = app
                .post_fhir("/ValueSet/$expand", request.to_string())
                .await;
            assert_eq!(status, StatusCode::OK, "{route}: {body}");
            assert_eq!(
                body["expansion"]["contains"][0]["display"], expected,
                "{route}"
            );
        }
    }
}

#[tokio::test]
async fn an_expansion_lists_a_code_once() {
    let app = app().await;
    common::assert_an_expansion_lists_a_code_once(async |path: &str, body: String| {
        app.post_fhir(path, body).await
    })
    .await;
}

#[tokio::test]
async fn a_deferred_closure_loses_no_codes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hts.db");
    let app = TestApp::with_database(path.to_str().unwrap());
    common::assert_a_deferred_closure_loses_no_codes(
        async |path: &str, body: String| app.post_fhir(path, body).await,
        async |sql: &str| {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.busy_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            conn.execute(sql, []).unwrap();
        },
    )
    .await;
}

#[tokio::test]
async fn a_translation_reads_a_bounded_number_of_rows_in_total() {
    // A limit of 6 rows allows 60 for the whole request. Every map has a
    // source scope of its own that reads six rows and does not hold `arm`.
    let app = app_with_limit(6).await;
    let target = "http://hts.test/cs/translate-target";
    for i in 0..12 {
        let url = format!("http://hts.test/vs/scope-{i}");
        let mut scope = whole_system(1);
        scope["id"] = json!(format!("scope-{i}"));
        scope["url"] = json!(url);
        scope["compose"]["exclude"] = json!([{ "system": SYS, "concept": [{ "code": "arm" }] }]);
        import(&app, scope).await;
        import(
            &app,
            json!({
                "resourceType": "ConceptMap", "id": format!("map-{i}"),
                "url": format!("http://hts.test/cm/{i}"), "status": "active",
                "sourceUri": url,
                "group": [{
                    "source": SYS, "target": target,
                    "element": [{
                        "code": "arm",
                        "target": [{ "code": "x", "equivalence": "equivalent" }]
                    }]
                }]
            }),
        )
        .await;
    }
    let translate = |url: Option<&str>| {
        let mut parameter = vec![
            json!({ "name": "system", "valueUri": SYS }),
            json!({ "name": "code", "valueCode": "arm" }),
        ];
        parameter.extend(url.map(|url| json!({ "name": "url", "valueUri": url })));
        json!({ "resourceType": "Parameters", "parameter": parameter }).to_string()
    };

    // One map is within the total: its scope is checked and does not hold
    // the code.
    let (status, body) = app
        .post_fhir(
            "/ConceptMap/$translate",
            translate(Some("http://hts.test/cm/0")),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["parameter"][0]["valueBoolean"], false, "{body}");

    // All of them are not. The maps left unchecked must not be applied as if
    // they had no scope.
    let (status, body) = app
        .post_fhir("/ConceptMap/$translate", translate(None))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["issue"][0]["code"], "too-costly", "{body}");
    assert!(body.to_string().contains("codes in total"), "{body}");
}
