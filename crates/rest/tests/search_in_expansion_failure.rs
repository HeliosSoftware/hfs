//! #3466: a failed terminology expansion of a search parameter (`:in`, token
//! `:below` / `:above`, and the same on a chained or `_has` terminal) must not
//! silently widen the search.
//!
//! - With `Prefer: handling=strict` the search fails with an OperationOutcome:
//!   `400` when the terminology server does not know the ValueSet (or rejects
//!   the request), `422` when the expansion is too costly, `503` when the
//!   terminology server fails or cannot be reached.
//! - With lenient handling the parameter is dropped as before, but the Bundle
//!   carries a `search.mode = outcome` warning naming it — except under
//!   `_summary=count`, which has no entry list.
//! - An empty expansion still matches nothing, under either handling.
//!
//! The terminology server is a wiremock stub answering `POST /ValueSet/$expand`.

use axum::http::{HeaderValue, StatusCode, header::HeaderName};
use axum_test::TestServer;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use helios_rest::{ServerConfig, create_app_with_config};

const VS: &str = "http://example.org/fhir/ValueSet/vs";

/// A terminology server stub answering every `$expand` with `status` + `body`.
async fn terminology_stub(status: u16, body: Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/ValueSet/$expand"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(&server)
        .await;
    server
}

fn outcome(code: &str) -> Value {
    json!({
        "resourceType": "OperationOutcome",
        "issue": [{"severity": "error", "code": code, "diagnostics": "stub"}]
    })
}

/// A URL nothing listens on: bind an ephemeral port, then release it.
fn unreachable_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}

/// HFS on in-memory SQLite, pointed at `ts_url`, seeded with one female
/// patient and two observations (one of them hers).
async fn hfs(ts_url: &str) -> TestServer {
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
    let config = ServerConfig {
        terminology_server: Some(ts_url.to_string()),
        ..ServerConfig::for_testing()
    };
    let server = TestServer::new(create_app_with_config(backend, config)).unwrap();

    for resource in [
        json!({"resourceType": "Patient", "id": "p1", "gender": "female"}),
        json!({"resourceType": "Observation", "id": "o1", "status": "final",
               "code": {"coding": [{"system": "http://loinc.org", "code": "1234-5"}]},
               "subject": {"reference": "Patient/p1"}}),
        json!({"resourceType": "Observation", "id": "o2", "status": "final",
               "code": {"coding": [{"system": "http://loinc.org", "code": "9999-9"}]}}),
    ] {
        let path = format!(
            "/{}/{}",
            resource["resourceType"].as_str().unwrap(),
            resource["id"].as_str().unwrap()
        );
        assert!(
            server
                .put(&path)
                .json(&resource)
                .await
                .status_code()
                .is_success()
        );
    }
    server
}

/// `GET /{resource_type}?{key}={value}[&extra]`, strict or lenient.
async fn search(
    server: &TestServer,
    resource_type: &str,
    key: &str,
    value: &str,
    extra: Option<(&str, &str)>,
    strict: bool,
) -> (StatusCode, Value) {
    let mut request = server
        .get(&format!("/{resource_type}"))
        .add_query_param(key, value);
    if let Some((k, v)) = extra {
        request = request.add_query_param(k, v);
    }
    if strict {
        request = request.add_header(
            HeaderName::from_static("prefer"),
            HeaderValue::from_static("handling=strict"),
        );
    }
    let response = request.await;
    (response.status_code(), response.json())
}

fn entries_with_mode<'a>(body: &'a Value, mode: &str) -> Vec<&'a Value> {
    body["entry"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter(|e| e["search"]["mode"] == mode)
                .collect()
        })
        .unwrap_or_default()
}

fn outcome_text(entry: &Value) -> String {
    entry["resource"]["issue"].to_string()
}

/// The parameters, on `(resource type, key, value)`, whose expansion each case
/// exercises: a direct `:in`, a direct token `:below`, a chained `:in` and a
/// `_has` `:in`. The last field is how many matches a search without the
/// filter returns.
const PARAMS: [(&str, &str, &str, usize); 4] = [
    ("Observation", "code:in", VS, 2),
    ("Observation", "code:below", "http://loinc.org|1234-5", 2),
    ("Observation", "subject.gender:in", VS, 2),
    ("Patient", "_has:Observation:subject:code:in", VS, 1),
];

/// Strict: every parameter fails the search with `expected` and an
/// OperationOutcome. Lenient: the search succeeds without the filter and an
/// outcome entry names the dropped parameter.
async fn assert_failure(ts_url: &str, expected: StatusCode) {
    let server = hfs(ts_url).await;
    for (resource_type, key, value, unfiltered) in PARAMS {
        let (status, body) = search(&server, resource_type, key, value, None, true).await;
        assert_eq!(status, expected, "strict {key}: {body}");
        assert_eq!(body["resourceType"], "OperationOutcome", "strict {key}");
        assert_eq!(body["issue"][0]["severity"], "error", "strict {key}");

        let (status, body) = search(&server, resource_type, key, value, None, false).await;
        assert_eq!(status, StatusCode::OK, "lenient {key}: {body}");
        assert_eq!(
            entries_with_mode(&body, "match").len(),
            unfiltered,
            "lenient {key}: {body}"
        );
        let outcomes = entries_with_mode(&body, "outcome");
        assert_eq!(outcomes.len(), 1, "lenient {key}: {body}");
        let text = outcome_text(outcomes[0]);
        assert!(text.contains("\"incomplete\""), "lenient {key}: {text}");
        assert!(text.contains(value), "lenient {key}: {text}");
    }
}

#[tokio::test]
async fn unknown_value_set_is_400_under_strict() {
    let ts = terminology_stub(404, outcome("not-found")).await;
    assert_failure(&ts.uri(), StatusCode::BAD_REQUEST).await;
}

#[tokio::test]
async fn too_costly_expansion_is_422_under_strict() {
    let ts = terminology_stub(422, outcome("too-costly")).await;
    assert_failure(&ts.uri(), StatusCode::UNPROCESSABLE_ENTITY).await;
}

#[tokio::test]
async fn terminology_server_error_is_503_under_strict() {
    let ts = terminology_stub(500, outcome("exception")).await;
    assert_failure(&ts.uri(), StatusCode::SERVICE_UNAVAILABLE).await;
}

#[tokio::test]
async fn unreachable_terminology_server_is_503_under_strict() {
    assert_failure(&unreachable_url(), StatusCode::SERVICE_UNAVAILABLE).await;
}

/// The client's error message names the parameter, and does not echo the
/// terminology server's response body.
#[tokio::test]
async fn strict_error_names_the_parameter() {
    let ts = terminology_stub(
        500,
        json!({"resourceType": "OperationOutcome", "issue": [
            {"severity": "error", "code": "exception", "diagnostics": "internal-detail-xyz"}
        ]}),
    )
    .await;
    let server = hfs(&ts.uri()).await;
    let (status, body) = search(&server, "Observation", "code:in", VS, None, true).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let text = body["issue"].to_string();
    assert!(text.contains("code:in"), "{text}");
    assert!(!text.contains("internal-detail-xyz"), "{text}");
}

/// `_summary=count` has no entry list for the outcome: the lenient search
/// still answers, counting without the dropped filter.
#[tokio::test]
async fn lenient_summary_count_has_no_outcome_entry() {
    let ts = terminology_stub(404, outcome("not-found")).await;
    let server = hfs(&ts.uri()).await;
    let (status, body) = search(
        &server,
        "Observation",
        "code:in",
        VS,
        Some(("_summary", "count")),
        false,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 2, "{body}");
    assert!(entries_with_mode(&body, "outcome").is_empty(), "{body}");

    // Strict: the count is refused, not wider.
    let (status, _) = search(
        &server,
        "Observation",
        "code:in",
        VS,
        Some(("_summary", "count")),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// An empty expansion is not a failure: it matches nothing, under either
/// handling, with no outcome entry.
#[tokio::test]
async fn empty_expansion_matches_nothing() {
    let ts = terminology_stub(
        200,
        json!({"resourceType": "ValueSet", "expansion": {"total": 0, "contains": []}}),
    )
    .await;
    let server = hfs(&ts.uri()).await;
    for (resource_type, key, value, _) in PARAMS {
        for strict in [false, true] {
            let (status, body) = search(&server, resource_type, key, value, None, strict).await;
            assert_eq!(status, StatusCode::OK, "{key} strict={strict}: {body}");
            assert!(
                body["entry"].as_array().is_none_or(Vec::is_empty),
                "{key} strict={strict}: {body}"
            );
        }
    }
}

/// A successful expansion still filters, under strict handling too.
#[tokio::test]
async fn successful_expansion_filters_under_strict() {
    let ts = terminology_stub(
        200,
        json!({"resourceType": "ValueSet", "expansion": {"total": 1, "contains": [
            {"system": "http://loinc.org", "code": "1234-5"}
        ]}}),
    )
    .await;
    let server = hfs(&ts.uri()).await;
    let (status, body) = search(&server, "Observation", "code:in", VS, None, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let matches = entries_with_mode(&body, "match");
    assert_eq!(matches.len(), 1, "{body}");
    assert_eq!(matches[0]["resource"]["id"], "o1");
    assert!(entries_with_mode(&body, "outcome").is_empty(), "{body}");
}
