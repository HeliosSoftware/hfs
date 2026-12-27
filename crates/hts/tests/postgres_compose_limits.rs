//! Limits on the rows one ValueSet request can read (PostgreSQL backend).
//!
//! Run with:
//!   `cargo test -p helios-hts --features postgres --test postgres_compose_limits`

#![cfg(feature = "postgres")]

mod common;

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use common::{TestAppPg, bundles};
use serde_json::{Value, json};

/// A code system of three concepts under this URL. All have the property
/// `kind=x`, and `a` has `rare=x` too.
async fn import(app: &TestAppPg, url: &str) {
    let kind = json!({ "code": "kind", "valueString": "x" });
    let rare = json!({ "code": "rare", "valueString": "x" });
    let cs = json!({
        "resourceType": "CodeSystem", "url": url, "version": "1.0",
        "name": "ComposeLimits", "status": "active", "content": "complete",
        "property": [
            { "code": "kind", "type": "string" }, { "code": "rare", "type": "string" }
        ],
        "concept": [
            { "code": "a", "property": [kind, rare] },
            { "code": "b", "property": [kind] },
            { "code": "c", "property": [kind] }
        ]
    });
    let (status, body) = app.post_fhir("/CodeSystem", cs.to_string()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

async fn expand(app: &TestAppPg, include: Value) -> (StatusCode, Value) {
    let body = json!({
        "resourceType": "Parameters",
        "parameter": [{ "name": "valueSet", "resource": {
            "resourceType": "ValueSet", "status": "active",
            "compose": { "include": [include] }
        } }]
    });
    app.post_fhir("/ValueSet/$expand", body.to_string()).await
}

fn filters(filters: &[(&str, &str, &str)]) -> Value {
    filters
        .iter()
        .map(|(p, op, v)| json!({ "property": p, "op": op, "value": v }))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_set_read_for_each_filter_counts_towards_the_limit() {
    let url = "http://pg-3984.example/cs/filters";
    let system = |filter: Value| json!({ "system": url, "filter": filter });
    let kind = ("kind", "=", "x");
    let rare = ("rare", "=", "x");
    let none = ("kind", "=", "y");
    let codes = json!([{ "code": "a" }, { "code": "b" }, { "code": "c" }]);
    // (include, rows it reads, codes it yields)
    let cases = [
        (system(filters(&[kind; 4])), 12, 3),
        (system(filters(&[rare, kind])), 4, 1),
        // Nothing is read once no concept is left.
        (system(filters(&[none, kind, kind, kind, kind, kind])), 1, 0),
        // The codes are looked up in what the filter read, which counts once.
        (
            json!({ "system": url, "concept": codes, "filter": filters(&[kind]) }),
            3,
            3,
        ),
    ];
    import(&TestAppPg::new().await, url).await;
    for (include, reads, yields) in cases {
        let app = TestAppPg::with_max_compose_rows(reads).await;
        let (status, body) = expand(&app, include.clone()).await;
        assert_eq!(status, StatusCode::OK, "{include}: {body}");
        let found = body["expansion"]["contains"].as_array().map_or(0, Vec::len);
        assert_eq!(found, yields, "{include}: {body}");

        if reads > 1 {
            let app = TestAppPg::with_max_compose_rows(reads - 1).await;
            let (status, body) = expand(&app, include.clone()).await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{include}: {body}"
            );
            assert_eq!(body["issue"][0]["code"], "too-costly", "{body}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_filter_is_reported_after_the_result_is_empty() {
    let url = "http://pg-3984.example/cs/invalid";
    let app = TestAppPg::new().await;
    import(&app, url).await;
    let none = ("kind", "=", "y");
    for invalid in [
        ("code", "regex", "("),
        ("kind", "regex", "("),
        ("concept", "is-a", ""),
        ("concept", "child-of", ""),
    ] {
        let include = json!({ "system": url, "filter": filters(&[none, invalid]) });
        let (status, body) = expand(&app, include).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid:?}: {body}");
    }
}

/// The filters after an empty result are only compiled, without a statement
/// that would let the request be dropped. The patterns here take far longer to
/// compile together than the request is given. A later await would also report
/// the timeout, but only once every pattern is compiled, so the time it took is
/// what tells the two apart.
#[tokio::test(flavor = "multi_thread")]
async fn checking_the_filters_of_an_empty_result_can_be_abandoned() {
    let url = "http://pg-3984.example/cs/abandoned";
    let app = TestAppPg::new().await;
    import(&app, url).await;
    let patterns: Vec<String> = (0..2000).map(|i| format!(r"\w{{20}}{i}")).collect();
    let mut all = vec![("kind", "=", "y")];
    all.extend(patterns.iter().map(|p| ("code", "regex", p.as_str())));
    let include = json!({ "system": url, "filter": filters(&all) });

    let started = Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(1), expand(&app, include)).await;
    let took = started.elapsed();

    assert!(outcome.is_err(), "the request ran to its end: {outcome:?}");
    assert!(took < Duration::from_secs(15), "abandoned after {took:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_reference_is_read_once() {
    let url = "http://pg-3984.example/cs/reference";
    import(&TestAppPg::new().await, url).await;
    let body = json!({
        "resourceType": "Parameters",
        "parameter": [{ "name": "valueSet", "resource": {
            "resourceType": "ValueSet", "status": "active",
            "contained": [{
                "resourceType": "ValueSet", "id": "all", "status": "active",
                "compose": { "include": [{ "system": url }] }
            }],
            "compose": {
                "include": [{ "valueSet": ["#all"] }],
                "exclude": [{ "valueSet": ["#all"] }]
            }
        } }]
    })
    .to_string();
    for (limit, expected) in [(3, StatusCode::OK), (2, StatusCode::UNPROCESSABLE_ENTITY)] {
        let app = TestAppPg::with_max_compose_rows(limit).await;
        let (status, body) = app.post_fhir("/ValueSet/$expand", body.clone()).await;
        assert_eq!(status, expected, "limit {limit}: {body}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_reads_a_stored_value_set_once() {
    let system = "http://pg-3984.example/cs/stored";
    let url = "http://pg-3984.example/vs/stored";
    // The value set has three rows, and ten times that is the total.
    let app = TestAppPg::with_max_compose_rows(3).await;
    import(&app, system).await;
    let vs = json!({
        "resourceType": "ValueSet", "url": url, "status": "active",
        "compose": { "include": [{ "system": system }] }
    });
    let (status, body) = app.post_fhir("/ValueSet", vs.to_string()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let codes: Vec<String> = (0..40).map(|i| format!("none-{i}")).collect();
    let request = common::batch_by_url(url, system, &codes);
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

/// A set over the server's expansion limit can still be paged. Its later pages
/// and text filters come from memory, and an unpaged request is refused
/// whether or not the set is in memory.
#[tokio::test(flavor = "multi_thread")]
async fn later_pages_of_a_set_over_the_expansion_limit_are_not_read_again() {
    let url = "http://pg-3984.example/cs/pages";
    let app = TestAppPg::with_max_expansion_size(2).await;
    import(&app, url).await;
    let expand = async |extra: &[Value]| {
        let mut parameter = vec![json!({ "name": "valueSet", "resource": {
            "resourceType": "ValueSet", "status": "active",
            "compose": { "include": [{ "system": url, "filter": filters(&[("kind", "=", "x")]) }] }
        } })];
        parameter.extend_from_slice(extra);
        let body = json!({ "resourceType": "Parameters", "parameter": parameter });
        app.post_fhir("/ValueSet/$expand", body.to_string()).await
    };
    let codes = |(status, body): (StatusCode, Value)| -> Vec<String> {
        assert_eq!(status, StatusCode::OK, "{body}");
        let contains = body["expansion"]["contains"].as_array();
        contains
            .into_iter()
            .flatten()
            .map(|c| c["code"].as_str().unwrap().to_owned())
            .collect()
    };
    let count = json!({ "name": "count", "valueInteger": 1 });
    assert_eq!(codes(expand(std::slice::from_ref(&count)).await), ["a"]);

    // Empty the tables behind the server's back: what it still answers, it
    // has in memory.
    let (client, connection) =
        tokio_postgres::connect(common::pg_http_url().await, tokio_postgres::NoTls)
            .await
            .unwrap();
    tokio::spawn(connection);
    let deleted = client
        .execute(
            "DELETE FROM concepts WHERE system_id IN (SELECT id FROM code_systems WHERE url = $1)",
            &[&url],
        )
        .await
        .unwrap();
    assert_eq!(deleted, 3);

    let offset = json!({ "name": "offset", "valueInteger": 1 });
    assert_eq!(codes(expand(&[count.clone(), offset]).await), ["b"]);
    let filter = json!({ "name": "filter", "valueString": "c" });
    assert_eq!(codes(expand(&[count, filter]).await), ["c"]);

    let (status, body) = expand(&[]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["issue"][0]["code"], "too-costly", "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_expansion_limit_does_not_depend_on_earlier_requests() {
    let app = TestAppPg::with_max_expansion_size(2).await;
    common::assert_the_expansion_limit_ignores_earlier_requests(
        "http://pg-3984.example/cs/limit",
        async |path: &str, body: String| app.post_fhir(path, body).await,
    )
    .await;

    // A server that starts now reads the stored expansion from its table.
    let app = TestAppPg::with_max_expansion_size(2).await;
    for paged_first in [false, true] {
        let url = format!("http://pg-3984.example/cs/limit/stored-{paged_first}/vs");
        let body = json!({ "resourceType": "Parameters", "parameter": [
            { "name": "url", "valueUri": url }
        ]});
        let (status, body) = app.post_fhir("/ValueSet/$expand", body.to_string()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tree_ignores_count_and_not_the_expansion_limit() {
    let limited = TestAppPg::with_max_expansion_size(2).await;
    let unlimited = TestAppPg::new().await;
    limited.import_bundle_ok(bundles::vcl_bundle()).await;
    unlimited.import_bundle_ok(bundles::vcl_bundle()).await;
    common::assert_a_tree_ignores_count(
        async |path: &str, body: String| limited.post_fhir(path, body).await,
        async |path: &str, body: String| unlimited.post_fhir(path, body).await,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_filtered_tree_holds_every_match() {
    let app = TestAppPg::new().await;
    common::assert_a_filtered_tree_is_complete(
        "http://pg-3984.example/cs/many",
        200,
        async |path: &str, body: String| app.post_fhir(path, body).await,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_implicit_value_set_can_be_a_tree() {
    let limited = TestAppPg::with_max_expansion_size(2).await;
    let unlimited = TestAppPg::new().await;
    limited.import_bundle_ok(bundles::vcl_bundle()).await;
    unlimited.import_bundle_ok(bundles::vcl_bundle()).await;
    common::assert_an_implicit_value_set_can_be_a_tree(
        async |path: &str, body: String| limited.post_fhir(path, body).await,
        async |path: &str, body: String| unlimited.post_fhir(path, body).await,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_filtered_list_is_complete_or_refused() {
    let limited = TestAppPg::with_max_expansion_size(100).await;
    let unlimited = TestAppPg::new().await;
    common::assert_a_filtered_list_is_complete(
        "http://pg-3984.example/cs/flat",
        200,
        async |path: &str, body: String| limited.post_fhir(path, body).await,
        async |path: &str, body: String| unlimited.post_fhir(path, body).await,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expansion_lists_a_code_once() {
    let app = TestAppPg::new().await;
    common::assert_an_expansion_lists_a_code_once(async |path: &str, body: String| {
        app.post_fhir(path, body).await
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deferred_closure_loses_no_codes() {
    let (app, url) = TestAppPg::new_isolated_with_url().await;
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    common::assert_a_deferred_closure_loses_no_codes(
        async |path: &str, body: String| app.post_fhir(path, body).await,
        async |sql: &str| {
            client.execute(sql, &[]).await.unwrap();
        },
    )
    .await;
}
