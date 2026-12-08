//! `regex` compose filters on the PostgreSQL terminology backend.
//!
//! The filter is matched in Rust with the `regex` crate, so a pattern that
//! needs backtracking (backreferences, lookaround) is refused instead of
//! being handed to PostgreSQL's `~` operator.
//!
//! Run with:
//!   `cargo test -p helios-hts --features postgres --test postgres_regex_filter`

#![cfg(feature = "postgres")]

mod common;

use axum::http::StatusCode;
use common::TestAppPg;
use serde_json::{Value, json};

const CS_URL: &str = "http://pg-3166.example/cs/regex-filter";

async fn app_with_code_system() -> TestAppPg {
    let app = TestAppPg::new_isolated().await;
    let concepts: Vec<Value> = (0..20)
        .map(|n| {
            json!({
                "code": format!("row{n}"),
                "display": format!("{}x{n}", "a".repeat(40)),
            })
        })
        .chain([
            json!({"code": "arm", "display": "Arm"}),
            json!({"code": "leg", "display": "Leg"}),
            json!({"code": "bare"}),
        ])
        .collect();
    let cs = json!({
        "resourceType": "CodeSystem",
        "url": CS_URL,
        "version": "1.0",
        "name": "RegexFilterCS",
        "status": "active",
        "content": "complete",
        "concept": concepts,
    })
    .to_string();
    let (status, body) = app.post_fhir("/CodeSystem", cs).await;
    assert_eq!(status, StatusCode::CREATED, "POST CodeSystem: {body}");
    app
}

async fn expand_regex(app: &TestAppPg, property: &str, value: &str) -> (StatusCode, Value) {
    let request = json!({
        "resourceType": "Parameters",
        "parameter": [{
            "name": "valueSet",
            "resource": {
                "resourceType": "ValueSet",
                "status": "active",
                "compose": {"include": [{
                    "system": CS_URL,
                    "filter": [{"property": property, "op": "regex", "value": value}],
                }]},
            },
        }],
    })
    .to_string();
    app.post_fhir("/ValueSet/$expand", request).await
}

fn codes_of(body: &Value) -> Vec<String> {
    let mut codes: Vec<String> = body["expansion"]["contains"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e["code"].as_str().map(str::to_string))
        .collect();
    codes.sort();
    codes
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backreference_regex_is_refused_without_running_a_statement_to_the_timeout() {
    let app = app_with_code_system().await;
    let pattern = r"a(a*)(a*)(a*)(a*)(a*)\1\2\3\4\5x[0-9]+";

    for property in ["display", "code"] {
        let started = std::time::Instant::now();
        let (status, body) = expand_regex(&app, property, pattern).await;
        let elapsed = started.elapsed();

        assert!(
            status.is_client_error() && status != StatusCode::REQUEST_TIMEOUT,
            "{property}: {status} {body}"
        );
        assert_eq!(body["resourceType"], "OperationOutcome", "{body}");
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "{property}: took {elapsed:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_regex_on_code_matches_the_whole_code() {
    let app = app_with_code_system().await;

    let (status, body) = expand_regex(&app, "code", "a.*").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes_of(&body), ["arm"]);

    let (status, body) = expand_regex(&app, "code", "row1[0-9]?").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        codes_of(&body),
        [
            "row1", "row10", "row11", "row12", "row13", "row14", "row15", "row16", "row17",
            "row18", "row19"
        ]
    );

    let (status, body) = expand_regex(&app, "code", "ar").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(codes_of(&body).is_empty(), "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_regex_on_display_matches_the_whole_display() {
    let app = app_with_code_system().await;

    let (status, body) = expand_regex(&app, "display", "(Arm|Leg)").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes_of(&body), ["arm", "leg"]);

    let (status, body) = expand_regex(&app, "display", "a{40}x1[0-9]").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes_of(&body).len(), 10, "{body}");

    let (status, body) = expand_regex(&app, "display", "Ar").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(codes_of(&body).is_empty(), "{body}");
}
