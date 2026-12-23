//! Limits on the work one ValueSet request can cause: large `compose` bodies
//! are answered or refused without a server error, and
//! `$batch-validate-code` takes a bounded number of items (SQLite backend).

#![cfg(feature = "sqlite")]

mod common;

use axum::http::StatusCode;
use common::{TestApp, bundles};
use helios_hts::operations::batch_validate::MAX_BATCH_VALIDATIONS;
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

/// A batch of `n` items that name no code, each answered without a lookup.
fn batch_of(n: usize) -> String {
    let mut parameter = vec![json!({
        "name": "url", "valueUri": bundles::VCL_LIMBS_VS_URL
    })];
    parameter.resize(
        n + 1,
        json!({
            "name": "validation",
            "resource": { "resourceType": "Parameters", "parameter": [] }
        }),
    );
    json!({ "resourceType": "Parameters", "parameter": parameter }).to_string()
}

#[tokio::test]
async fn batch_validate_code_refuses_more_items_than_the_limit() {
    let app = app().await;
    let path = "/ValueSet/$batch-validate-code";

    let (status, body) = app.post_fhir(path, batch_of(MAX_BATCH_VALIDATIONS)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["parameter"].as_array().map(Vec::len),
        Some(MAX_BATCH_VALIDATIONS)
    );

    let (status, body) = app
        .post_fhir(path, batch_of(MAX_BATCH_VALIDATIONS + 1))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["resourceType"], "OperationOutcome", "{body}");
    assert!(
        body.to_string().contains("at most 10000 are accepted"),
        "{body}"
    );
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

/// While a chunked load defers the closure, there is none or an outdated one.
/// A filtered subtree is complete all the same.
#[tokio::test]
async fn a_filtered_subtree_is_complete_while_the_closure_is_not() {
    let system = "http://hts.test/cs/chunked";
    let chunk = |concepts: Value| {
        let code_system = json!({
            "resourceType": "CodeSystem", "url": system, "version": "1.0", "status": "active",
            "content": "complete", "hierarchyMeaning": "is-a",
            "concept": [{ "code": "1", "display": "Top", "concept": concepts }]
        });
        json!({ "resourceType": "Bundle", "type": "collection",
                "entry": [{ "resource": code_system }] })
        .to_string()
    };
    let old = json!({ "code": "2", "display": "Old term" });
    let new = json!({ "code": "3", "display": "New term",
                      "concept": [{ "code": "4", "display": "Newest term" }] });
    let is_a = |value: &str| {
        json!([{ "system": system,
            "filter": [{ "property": "concept", "op": "is-a", "value": value }] }])
    };

    for closure in ["outdated", "missing"] {
        let app = app().await;
        let mut loads = vec![("/import?defer_closure=true", chunk(json!([old, new])))];
        if closure == "outdated" {
            loads.insert(0, ("/import", chunk(json!([old]))));
        }
        for (path, body) in loads {
            let (status, body) = app.post_fhir(path, body).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        for filter in ["term", "te"] {
            for (root, expected) in [("1", 3), ("3", 2)] {
                let (total, codes) = filtered(&app, &is_a(root), filter, Some((0, 9))).await;
                let case = format!("{closure}, {filter}, {root}");
                assert_eq!((total, codes.len()), (json!(expected), expected), "{case}");
            }
        }
    }
}

/// The search index holds sequences of three characters, not of three bytes.
#[tokio::test]
async fn a_two_character_filter_beyond_ascii_finds_its_matches() {
    let system = "http://hts.test/cs/accents";
    let app = app().await;
    let code_system = json!({
        "resourceType": "CodeSystem", "url": system, "version": "1.0", "status": "active",
        "content": "complete", "hierarchyMeaning": "is-a",
        "concept": [{ "code": "1", "display": "Top", "concept": [
            { "code": "2", "display": "R\u{c9}A" }, { "code": "3", "display": "Rea" }
        ]}]
    });
    import(&app, code_system).await;
    for (property, op, value) in [("concept", "is-a", "1"), ("code", "regex", "[0-9]")] {
        let include = json!([{ "system": system,
            "filter": [{ "property": property, "op": op, "value": value }] }]);
        let found = filtered(&app, &include, "\u{e9}a", Some((0, 9))).await;
        assert_eq!(found, (json!(1), vec!["2".into()]), "{include}");
    }
}
