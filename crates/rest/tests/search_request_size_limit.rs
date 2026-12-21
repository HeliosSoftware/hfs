//! The per-request ceiling on search parameters and values (#3108), end to end
//! through the REST layer on SQLite.
//!
//! A search used to carry any number of parameters and any number of
//! comma-separated values. Past a few hundred of either, SQLite refused the
//! statement the search built and the client got a `500`. Now a request with
//! more than `MAX_SEARCH_PARAMETERS` parameters or `MAX_SEARCH_VALUES` values
//! is a `400` naming the limit, and a request at the limit still runs.
//!
//! The same holds for how deeply a `_has` key nests (#4002): past
//! `ChainConfig::max_reverse_depth` levels it is a `400`, however deep, rather
//! than a stack overflow that aborts the server.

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

/// The deepest `_has` nesting a search accepts (#4002).
fn max_has_depth() -> usize {
    helios_persistence::types::ChainConfig::default().max_reverse_depth
}

fn has_depth_limit() -> String {
    format!(
        "_has is nested more than the maximum of {} levels",
        max_has_depth()
    )
}

/// A `Patient` `_has` key nested `levels` deep: every level a Provenance
/// targeting the one before, the innermost filtering on `agent`.
fn nested_has_key(levels: usize) -> String {
    format!(
        "_has:Observation:subject:{}agent",
        "_has:Provenance:target:".repeat(levels - 1)
    )
}

/// Levels far past the limit: enough that parsing (or dropping) the key one
/// stack frame per level would overflow a 2 MiB thread stack. Sent in a
/// request body, which the 128 MiB body limit lets through.
const DEEP_LEVELS: usize = 20_000;

/// As deep as a GET can go: the `http` crate refuses a URI past 64 KiB, and a
/// level is ~29 bytes once its colons are percent-encoded.
const GET_LEVELS: usize = 2_000;

/// #4002: a `_has` key nested thousands of levels deep used to be parsed one
/// stack frame per level, overflowing the stack and aborting the server for
/// every tenant. It is now a `400` naming the limit, and the server stays up.
#[tokio::test]
async fn a_deeply_nested_has_key_is_a_400_and_the_server_stays_up() {
    let server = seeded_server().await;
    let key = nested_has_key(DEEP_LEVELS);

    let response = server.post("/Patient/_search").form(&[(&key, "x")]).await;
    assert_limit_outcome(&response, &has_depth_limit(), "POST _search");
    // The error does not echo the whole key back.
    assert!(response.text().len() < 4096, "{}", response.text().len());

    // The `_has=Type:ref:param:value` form, the chain in the value.
    let value = format!("{}:x", &key["_has:".len()..]);
    let response = server
        .post("/Patient/_search")
        .form(&[("_has", &value)])
        .await;
    assert_limit_outcome(&response, &has_depth_limit(), "_has= form");

    // A chain that ends in `_has`.
    let response = server
        .post("/Observation/_search")
        .form(&[(&format!("subject.{key}"), "x")])
        .await;
    assert_limit_outcome(&response, &has_depth_limit(), "chain ending in _has");

    let key = nested_has_key(GET_LEVELS);
    let response = server.get("/Patient").add_query_param(&key, "x").await;
    assert_limit_outcome(&response, &has_depth_limit(), "GET");

    let response = server
        .get("/Patient/p-zzz/Observation")
        .add_query_param(&format!("subject.{key}"), "x")
        .await;
    assert_limit_outcome(&response, &has_depth_limit(), "compartment");

    // Still serving.
    let response = server
        .get("/Patient")
        .add_query_param("family", "Zzz")
        .await;
    assert_eq!(response.status_code(), StatusCode::OK);
    assert_eq!(match_ids(&response.json()), ["p-zzz"]);
}

/// #4002: the path the audit named, a GET entry of a batch Bundle. The deep
/// entry is a `400` and the other entry of the same batch still runs.
#[tokio::test]
async fn a_batch_search_entry_with_a_deeply_nested_has_key_is_a_400() {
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
                    "url": format!("Patient?{}=x", nested_has_key(DEEP_LEVELS)),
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
        body["entry"][1].to_string().contains(&has_depth_limit()),
        "{body}"
    );
}

/// #4002: a key at the limit is still a search; one level past it is a `400`.
#[tokio::test]
async fn a_has_key_at_the_depth_limit_still_runs() {
    let server = seeded_server().await;

    let response = server
        .get("/Patient")
        .add_query_param(&nested_has_key(max_has_depth()), "x")
        .await;
    assert_eq!(
        response.status_code(),
        StatusCode::OK,
        "{}",
        response.text()
    );
    assert!(match_ids(&response.json()).is_empty());

    let response = server
        .get("/Patient")
        .add_query_param(&nested_has_key(max_has_depth() + 1), "x")
        .await;
    assert_limit_outcome(&response, &has_depth_limit(), "one past the limit");
}
