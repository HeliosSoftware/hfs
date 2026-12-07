//! The per-request ceiling on search parameters and values (#3108), end to end
//! through the REST layer on SQLite.
//!
//! A search used to carry any number of parameters and any number of
//! comma-separated values. Past a few hundred of either, SQLite refused the
//! statement the search built and the client got a `500`. Now a request with
//! more than `MAX_SEARCH_PARAMETERS` parameters or `MAX_SEARCH_VALUES` values
//! is a `400` naming the limit, and a request at the limit still runs.

use axum::http::StatusCode;
use axum_test::{TestResponse, TestServer};
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use serde_json::{Value, json};

use helios_rest::extractors::{MAX_SEARCH_PARAMETERS, MAX_SEARCH_VALUES};
use helios_rest::{ServerConfig, create_app_with_config};

/// An in-memory HFS with the spec search parameters loaded, seeded with two
/// Patients (`p-zzz`: family Zzz, female; `p-abc`: family Abc, male) and an
/// Observation about the first.
async fn seeded_server() -> TestServer {
    let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let backend = SqliteBackend::with_config(
        ":memory:",
        SqliteBackendConfig {
            data_dir: Some(data_dir),
            ..Default::default()
        },
    )
    .expect("SQLite in-memory failed");
    backend.init_schema().expect("Schema init failed");
    let server =
        TestServer::new(create_app_with_config(backend, ServerConfig::for_testing())).unwrap();

    for resource in [
        json!({"resourceType": "Patient", "id": "p-zzz",
               "name": [{"family": "Zzz"}], "gender": "female"}),
        json!({"resourceType": "Patient", "id": "p-abc",
               "name": [{"family": "Abc"}], "gender": "male"}),
        json!({"resourceType": "Observation", "id": "o-a", "status": "final",
               "code": {"coding": [{"system": "http://loinc.org", "code": "8480-6"}]},
               "subject": {"reference": "Patient/p-zzz"}}),
    ] {
        let path = format!(
            "/{}/{}",
            resource["resourceType"].as_str().unwrap(),
            resource["id"].as_str().unwrap()
        );
        let response = server.put(&path).json(&resource).await;
        assert!(response.status_code().is_success(), "seeding {path}");
    }
    server
}

/// The sorted ids of a searchset's matches.
fn match_ids(body: &Value) -> Vec<String> {
    let mut ids: Vec<String> = body["entry"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter(|e| e["resource"]["resourceType"] != "OperationOutcome")
                .map(|e| e["resource"]["id"].as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    ids
}

/// `first` followed by filler values that match nothing, `count` in all,
/// comma-separated.
fn or_list(first: &str, count: usize) -> String {
    let mut values = vec![first.to_string()];
    values.extend((1..count).map(|i| format!("nomatch{i}")));
    values.join(",")
}

fn repeated(name: &str, value: &str, count: usize) -> Vec<(String, String)> {
    vec![(name.to_string(), value.to_string()); count]
}

/// A `400` whose OperationOutcome says which limit was passed.
fn assert_limit_outcome(response: &TestResponse, limit: &str, context: &str) {
    assert_eq!(
        response.status_code(),
        StatusCode::BAD_REQUEST,
        "{context}: {}",
        response.text()
    );
    let body: Value = response.json();
    assert_eq!(body["resourceType"], "OperationOutcome", "{context}");
    assert_eq!(body["issue"][0]["severity"], "error", "{context}");
    let text = body["issue"][0]["diagnostics"]
        .as_str()
        .or_else(|| body["issue"][0]["details"]["text"].as_str())
        .unwrap_or_default();
    assert!(
        text.contains(limit),
        "{context}: the outcome should say '{limit}', got {body}"
    );
}

fn parameter_limit() -> String {
    format!("maximum of {MAX_SEARCH_PARAMETERS} parameters")
}

fn value_limit() -> String {
    format!("maximum of {MAX_SEARCH_VALUES} values")
}

#[tokio::test]
async fn a_search_at_the_parameter_limit_runs_and_one_past_it_is_a_400() {
    let server = seeded_server().await;

    let response = server
        .post("/Patient/_search")
        .form(&repeated("family", "Zzz", MAX_SEARCH_PARAMETERS))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{}",
        response.text()
    );
    assert_eq!(match_ids(&response.json()), ["p-zzz"]);

    let response = server
        .post("/Patient/_search")
        .form(&repeated("family", "Zzz", MAX_SEARCH_PARAMETERS + 1))
        .await;
    assert_limit_outcome(&response, &parameter_limit(), "POST _search");

    let mut request = server.get("/Patient");
    for _ in 0..=MAX_SEARCH_PARAMETERS {
        request = request.add_query_param("family", "Zzz");
    }
    assert_limit_outcome(&request.await, &parameter_limit(), "GET");
}

#[tokio::test]
async fn a_search_at_the_value_limit_runs_and_one_past_it_is_a_400() {
    let server = seeded_server().await;

    for (name, first, expected) in [("family", "Zzz", "p-zzz"), ("gender", "male", "p-abc")] {
        let response = server
            .post("/Patient/_search")
            .form(&[(name, or_list(first, MAX_SEARCH_VALUES))])
            .await;
        assert_eq!(
            response.status_code(),
            StatusCode::OK,
            "{name}: {}",
            response.text()
        );
        assert_eq!(match_ids(&response.json()), [expected], "{name}");

        let response = server
            .post("/Patient/_search")
            .form(&[(name, or_list(first, MAX_SEARCH_VALUES + 1))])
            .await;
        assert_limit_outcome(&response, &value_limit(), name);
    }
}

#[tokio::test]
async fn values_are_counted_across_the_parameters_of_a_request() {
    let server = seeded_server().await;
    let half = MAX_SEARCH_VALUES / 2;

    let response = server
        .post("/Patient/_search")
        .form(&[
            ("family", or_list("Zzz", half)),
            ("gender", or_list("female", half)),
        ])
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{}",
        response.text()
    );
    assert_eq!(match_ids(&response.json()), ["p-zzz"]);

    let response = server
        .post("/Patient/_search")
        .form(&[
            ("family", or_list("Zzz", half)),
            ("gender", or_list("female", half + 1)),
        ])
        .await;
    assert_limit_outcome(&response, &value_limit(), "two parameters");

    let response = server
        .post("/Patient/_search")
        .form(&[("_filter", or_list("family eq Zzz", MAX_SEARCH_VALUES + 1))])
        .await;
    assert_limit_outcome(&response, &value_limit(), "_filter");
}

#[tokio::test]
async fn compartment_searches_have_the_same_limits() {
    let server = seeded_server().await;

    let response = server
        .get("/Patient/p-zzz/Observation")
        .add_query_param("code", "8480-6")
        .await;
    assert_eq!(response.status_code(), StatusCode::OK);
    assert_eq!(match_ids(&response.json()), ["o-a"]);

    let response = server
        .get("/Patient/p-zzz/Observation")
        .add_query_param("code", or_list("8480-6", MAX_SEARCH_VALUES + 1))
        .await;
    assert_limit_outcome(&response, &value_limit(), "compartment");

    let response = server
        .get("/Patient/p-zzz/*")
        .add_query_param("_id", or_list("o-a", MAX_SEARCH_VALUES + 1))
        .await;
    assert_limit_outcome(&response, &value_limit(), "compartment/*");
}

#[tokio::test]
async fn a_batch_search_entry_has_the_same_limits() {
    let server = seeded_server().await;

    let response = server
        .post("/")
        .json(&json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [
                {"request": {"method": "GET", "url": "Patient?family=Zzz"}},
                {"request": {
                    "method": "GET",
                    "url": format!("Patient?family={}", or_list("Zzz", MAX_SEARCH_VALUES + 1)),
                }},
            ],
        }))
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{}",
        response.text()
    );
    let body: Value = response.json();
    assert_eq!(
        match_ids(&body["entry"][0]["resource"]),
        ["p-zzz"],
        "{body}"
    );
    let status = body["entry"][1]["response"]["status"]
        .as_str()
        .unwrap_or_default();
    assert!(status.starts_with("400"), "{body}");
    assert!(
        body["entry"][1].to_string().contains(&value_limit()),
        "{body}"
    );
}
