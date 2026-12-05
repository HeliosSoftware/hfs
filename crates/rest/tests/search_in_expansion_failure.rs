//! #3466: a failed terminology expansion of a search parameter (`:in`, token
//! `:below` / `:above`, and the same on a chained or `_has` terminal) must not
//! silently widen the search.
//!
//! - With `Prefer: handling=strict` the search fails with an OperationOutcome
//!   naming the parameter as the client wrote it (`subject.gender:in`, not an
//!   internal name), mapped from the terminology server's answer:
//!   - `400` (`invalid`) when it does not know the ValueSet or rejects the
//!     request (`400` / `404` / `410`);
//!   - `422` (`processing`) when the expansion is too costly: a `422`, or an
//!     OperationOutcome with issue code `too-costly` on any status;
//!   - `501` (`not-supported`) when it answers `501`;
//!   - `503` (`transient`) when it fails (`5xx`), refuses us (`401` / `403` /
//!     `429`), cannot be reached, or answers something that is not an
//!     expansion.
//!
//!   Neither the terminology server's response body nor its address reaches
//!   the client.
//! - With lenient handling the parameter is dropped as before, the other
//!   filters still apply, and the Bundle carries one `search.mode = outcome`
//!   warning naming every dropped parameter — except under `_summary=count`,
//!   which has no entry list. Once the terminology server is found
//!   unreachable, the remaining terminology parameters are dropped too and
//!   all are reported.
//! - An empty expansion (`contains: []`, or no `contains` at all) still
//!   matches nothing, under either handling.
//! - The same holds for `POST _search` and for a search entry of a batch
//!   Bundle (strict: the entry fails, the batch does not).
//!
//! The terminology server is a wiremock stub answering `POST /ValueSet/$expand`.

use axum::http::{HeaderValue, StatusCode, header::HeaderName};
use axum_test::TestServer;
use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use serde_json::{Value, json};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use helios_rest::{ServerConfig, create_app_with_config};

const VS: &str = "http://example.org/fhir/ValueSet/vs";

/// A terminology server stub answering every `$expand` with `status` + `body`.
async fn terminology_stub(status: u16, body: Value) -> MockServer {
    terminology_stub_with(ResponseTemplate::new(status).set_body_json(body)).await
}

/// A terminology server stub answering every `$expand` with `response`.
async fn terminology_stub_with(response: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/ValueSet/$expand"))
        .respond_with(response)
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

/// An expansion containing only LOINC `1234-5` (observation `o1`'s code).
fn expansion_1234_5() -> Value {
    json!({"resourceType": "ValueSet", "expansion": {"total": 1, "contains": [
        {"system": "http://loinc.org", "code": "1234-5"}
    ]}})
}

/// A URL nothing listens on. Port 1 (tcpmux) is privileged and unused, so no
/// sibling test's ephemeral-port MockServer can ever take it.
const UNREACHABLE_URL: &str = "http://127.0.0.1:1";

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

fn prefer_strict() -> (HeaderName, HeaderValue) {
    (
        HeaderName::from_static("prefer"),
        HeaderValue::from_static("handling=strict"),
    )
}

/// `GET /{resource_type}?{pairs}`, strict or lenient.
async fn search_pairs(
    server: &TestServer,
    resource_type: &str,
    pairs: &[(&str, &str)],
    strict: bool,
) -> (StatusCode, Value) {
    let mut request = server.get(&format!("/{resource_type}"));
    for (k, v) in pairs {
        request = request.add_query_param(k, v);
    }
    if strict {
        let (name, value) = prefer_strict();
        request = request.add_header(name, value);
    }
    let response = request.await;
    (response.status_code(), response.json())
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
    let mut pairs = vec![(key, value)];
    pairs.extend(extra);
    search_pairs(server, resource_type, &pairs, strict).await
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

fn match_ids(body: &Value) -> Vec<String> {
    let mut ids: Vec<String> = entries_with_mode(body, "match")
        .iter()
        .map(|e| e["resource"]["id"].as_str().unwrap().to_string())
        .collect();
    ids.sort();
    ids
}

fn outcome_text(entry: &Value) -> String {
    entry["resource"]["issue"].to_string()
}

/// The single lenient outcome entry of `body`, as text; fails unless there is
/// exactly one and it is an `incomplete` warning.
fn single_outcome_text(body: &Value, context: &str) -> String {
    let outcomes = entries_with_mode(body, "outcome");
    assert_eq!(outcomes.len(), 1, "{context}: {body}");
    let text = outcome_text(outcomes[0]);
    assert!(text.contains("\"incomplete\""), "{context}: {text}");
    text
}

/// The OperationOutcome issue code each strict status renders with
/// (`RestError::client_response`).
fn issue_code_for(status: StatusCode) -> &'static str {
    match status.as_u16() {
        400 => "invalid",
        422 => "processing",
        501 => "not-supported",
        503 => "transient",
        other => panic!("no strict expansion failure maps to {other}"),
    }
}

/// The parameters, on `(resource type, key, value)`, whose expansion each case
/// exercises: a direct `:in`, direct token `:below` / `:above`, a chained
/// `:in`, and `_has` `:in` / `:below`. The last field is how many matches a
/// search without the filter returns.
const PARAMS: [(&str, &str, &str, usize); 6] = [
    ("Observation", "code:in", VS, 2),
    ("Observation", "code:below", "http://loinc.org|1234-5", 2),
    ("Observation", "code:above", "http://loinc.org|1234-5", 2),
    ("Observation", "subject.gender:in", VS, 2),
    ("Patient", "_has:Observation:subject:code:in", VS, 1),
    (
        "Patient",
        "_has:Observation:subject:code:below",
        "http://loinc.org|1234-5",
        1,
    ),
];

/// Strict: every parameter fails the search with `expected`, an
/// OperationOutcome with the matching issue code, naming the parameter.
/// Lenient: the search succeeds without the filter and an outcome entry names
/// the dropped parameter. Neither leaks the terminology server's address.
async fn assert_failure(ts_url: &str, expected: StatusCode) {
    let server = hfs(ts_url).await;
    let ts_host = ts_url.trim_start_matches("http://");
    for (resource_type, key, value, unfiltered) in PARAMS {
        let (status, body) = search(&server, resource_type, key, value, None, true).await;
        assert_eq!(status, expected, "strict {key}: {body}");
        assert_eq!(body["resourceType"], "OperationOutcome", "strict {key}");
        assert_eq!(body["issue"][0]["severity"], "error", "strict {key}");
        assert_eq!(
            body["issue"][0]["code"],
            issue_code_for(expected),
            "strict {key}: {body}"
        );
        let text = body["issue"].to_string();
        assert!(text.contains(key), "strict {key}: {text}");
        assert!(!text.contains("terminal:"), "strict {key}: {text}");
        assert!(!text.contains(ts_host), "strict {key}: {text}");

        let (status, body) = search(&server, resource_type, key, value, None, false).await;
        assert_eq!(status, StatusCode::OK, "lenient {key}: {body}");
        assert_eq!(
            entries_with_mode(&body, "match").len(),
            unfiltered,
            "lenient {key}: {body}"
        );
        let text = single_outcome_text(&body, &format!("lenient {key}"));
        assert!(text.contains(key), "lenient {key}: {text}");
        assert!(text.contains(value), "lenient {key}: {text}");
        assert!(!text.contains(ts_host), "lenient {key}: {text}");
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

/// `too-costly` is read from the OperationOutcome's issue code, whatever the
/// HTTP status.
#[tokio::test]
async fn too_costly_outcome_on_400_is_422_under_strict() {
    let ts = terminology_stub(400, outcome("too-costly")).await;
    assert_failure(&ts.uri(), StatusCode::UNPROCESSABLE_ENTITY).await;
}

/// The text `too-costly` elsewhere in the body (here, the ValueSet URL echoed
/// in the diagnostics) does not make a `not-found` a `too-costly`.
#[tokio::test]
async fn too_costly_in_diagnostics_only_is_not_too_costly() {
    let vs = "http://x/too-costly-vs";
    let ts = terminology_stub(
        404,
        json!({"resourceType": "OperationOutcome", "issue": [{
            "severity": "error", "code": "not-found",
            "diagnostics": format!("ValueSet {vs} not found")
        }]}),
    )
    .await;
    let server = hfs(&ts.uri()).await;
    let (status, body) = search(&server, "Observation", "code:in", vs, None, true).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["issue"][0]["code"], "invalid", "{body}");
}

#[tokio::test]
async fn terminology_server_error_is_503_under_strict() {
    let ts = terminology_stub(500, outcome("exception")).await;
    assert_failure(&ts.uri(), StatusCode::SERVICE_UNAVAILABLE).await;
}

/// Every other status the terminology server may answer, mapped.
#[tokio::test]
async fn terminology_status_mapping_under_strict() {
    for (stub_status, expected) in [
        (400, StatusCode::BAD_REQUEST),
        (410, StatusCode::BAD_REQUEST),
        (401, StatusCode::SERVICE_UNAVAILABLE),
        (403, StatusCode::SERVICE_UNAVAILABLE),
        (429, StatusCode::SERVICE_UNAVAILABLE),
        (501, StatusCode::NOT_IMPLEMENTED),
        (502, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let ts = terminology_stub(stub_status, outcome("exception")).await;
        assert_failure(&ts.uri(), expected).await;
    }
}

#[tokio::test]
async fn unreachable_terminology_server_is_503_under_strict() {
    assert_failure(UNREACHABLE_URL, StatusCode::SERVICE_UNAVAILABLE).await;
}

/// A `200` that is not an expansion is a terminology server failure: `503`.
#[tokio::test]
async fn unparsable_expansion_is_503_under_strict() {
    let ts = terminology_stub(200, json!({"resourceType": "ValueSet"})).await;
    assert_failure(&ts.uri(), StatusCode::SERVICE_UNAVAILABLE).await;

    let ts = terminology_stub_with(
        ResponseTemplate::new(200)
            .insert_header("content-type", "application/fhir+json")
            .set_body_string("this is not json"),
    )
    .await;
    assert_failure(&ts.uri(), StatusCode::SERVICE_UNAVAILABLE).await;
}

/// The client's error message names the parameter as the client wrote it,
/// chained and `_has` included, and does not echo the terminology server's
/// response body.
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
    for (resource_type, key) in [
        ("Observation", "code:in"),
        ("Observation", "subject.gender:in"),
        ("Patient", "_has:Observation:subject:code:in"),
    ] {
        let (status, body) = search(&server, resource_type, key, VS, None, true).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{key}: {body}");
        let text = body["issue"].to_string();
        assert!(text.contains(key), "{key}: {text}");
        assert!(!text.contains("terminal:"), "{key}: {text}");
        assert!(!text.contains("internal-detail-xyz"), "{key}: {text}");
    }
}

/// Lenient handling drops only the failed parameter: the other filters of the
/// query still apply.
#[tokio::test]
async fn lenient_drop_keeps_the_other_filters() {
    let ts = terminology_stub(404, outcome("not-found")).await;
    let server = hfs(&ts.uri()).await;
    for key in ["code:in", "subject.gender:in"] {
        let (status, body) =
            search(&server, "Observation", key, VS, Some(("_id", "o2")), false).await;
        assert_eq!(status, StatusCode::OK, "{key}: {body}");
        assert_eq!(match_ids(&body), ["o2"], "{key}: {body}");
        let text = single_outcome_text(&body, key);
        assert!(text.contains(key), "{key}: {text}");
    }
}

/// One expansion succeeds, another fails: lenient handling applies the good
/// filter and reports only the bad parameter; strict handling fails.
#[tokio::test]
async fn mixed_good_and_failed_expansions() {
    let good = "http://x/good-vs";
    let bad = "http://x/bad-vs";
    let ts = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/ValueSet/$expand"))
        .and(body_string_contains(good))
        .respond_with(ResponseTemplate::new(200).set_body_json(expansion_1234_5()))
        .mount(&ts)
        .await;
    Mock::given(method("POST"))
        .and(path("/ValueSet/$expand"))
        .and(body_string_contains(bad))
        .respond_with(ResponseTemplate::new(404).set_body_json(outcome("not-found")))
        .mount(&ts)
        .await;
    let server = hfs(&ts.uri()).await;

    for bad_key in ["code:in", "subject.gender:in"] {
        let pairs = [("code:in", good), (bad_key, bad)];
        let (status, body) = search_pairs(&server, "Observation", &pairs, false).await;
        assert_eq!(status, StatusCode::OK, "{bad_key}: {body}");
        // Without the good filter both observations would match.
        assert_eq!(match_ids(&body), ["o1"], "{bad_key}: {body}");
        let text = single_outcome_text(&body, bad_key);
        assert!(text.contains(&format!("{bad_key}={bad}")), "{text}");
        assert!(!text.contains(good), "{text}");

        let (status, body) = search_pairs(&server, "Observation", &pairs, true).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad_key}: {body}");
        assert_eq!(body["issue"][0]["code"], "invalid", "{bad_key}: {body}");
        assert!(body["issue"].to_string().contains(bad_key), "{body}");
    }
}

/// Two failed parameters, one direct and one chained: one outcome entry names
/// both.
#[tokio::test]
async fn lenient_reports_every_dropped_parameter_in_one_entry() {
    let ts = terminology_stub(404, outcome("not-found")).await;
    let server = hfs(&ts.uri()).await;
    let other = "http://example.org/fhir/ValueSet/other";
    let pairs = [("code:in", VS), ("subject.gender:in", other)];
    let (status, body) = search_pairs(&server, "Observation", &pairs, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(match_ids(&body), ["o1", "o2"], "{body}");
    let text = single_outcome_text(&body, "two dropped");
    assert!(text.contains(&format!("code:in={VS}")), "{text}");
    assert!(
        text.contains(&format!("subject.gender:in={other}")),
        "{text}"
    );
}

/// Once the terminology server is found unreachable, the remaining
/// terminology parameters are dropped too, and every one is reported.
#[tokio::test]
async fn lenient_unreachable_reports_every_parameter() {
    let server = hfs(UNREACHABLE_URL).await;
    let other = "http://example.org/fhir/ValueSet/other";
    let third = "http://example.org/fhir/ValueSet/third";
    let pairs = [
        ("code:in", VS),
        ("code:in", other),
        ("subject.gender:in", third),
    ];
    let (status, body) = search_pairs(&server, "Observation", &pairs, false).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(match_ids(&body), ["o1", "o2"], "{body}");
    let text = single_outcome_text(&body, "unreachable");
    assert!(text.contains(&format!("code:in={VS}")), "{text}");
    assert!(text.contains(&format!("code:in={other}")), "{text}");
    assert!(
        text.contains(&format!("subject.gender:in={third}")),
        "{text}"
    );
    assert!(!text.contains("127.0.0.1:1"), "{text}");
}

/// `POST _search` follows the same policy as `GET`.
#[tokio::test]
async fn post_search_follows_the_policy() {
    let ts = terminology_stub(404, outcome("not-found")).await;
    let server = hfs(&ts.uri()).await;
    let form = "code%3Ain=http%3A%2F%2Fexample.org%2Ffhir%2FValueSet%2Fvs";

    let (name, value) = prefer_strict();
    let response = server
        .post("/Observation/_search")
        .add_header(name, value)
        .text(form)
        .content_type("application/x-www-form-urlencoded")
        .await;
    let body: Value = response.json();
    assert_eq!(response.status_code(), StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["resourceType"], "OperationOutcome", "{body}");
    assert_eq!(body["issue"][0]["code"], "invalid", "{body}");
    assert!(body["issue"].to_string().contains("code:in"), "{body}");

    let response = server
        .post("/Observation/_search")
        .text(form)
        .content_type("application/x-www-form-urlencoded")
        .await;
    let body: Value = response.json();
    assert_eq!(response.status_code(), StatusCode::OK, "{body}");
    assert_eq!(match_ids(&body), ["o1", "o2"], "{body}");
    let text = single_outcome_text(&body, "POST _search");
    assert!(text.contains(VS), "{text}");
}

/// A search entry of a batch: under strict handling the entry fails (the
/// batch itself succeeds); under lenient handling it is a searchset carrying
/// the outcome entry.
#[tokio::test]
async fn batch_search_entry_follows_the_policy() {
    let ts = terminology_stub(404, outcome("not-found")).await;
    let server = hfs(&ts.uri()).await;
    let bundle = json!({
        "resourceType": "Bundle",
        "type": "batch",
        "entry": [
            {"request": {"method": "GET", "url": format!("Observation?code:in={VS}")}},
        ],
    });

    let (name, value) = prefer_strict();
    let response = server.post("/").add_header(name, value).json(&bundle).await;
    let body: Value = response.json();
    assert_eq!(response.status_code(), StatusCode::OK, "{body}");
    let entry = &body["entry"][0];
    let entry_status = entry["response"]["status"].as_str().unwrap_or_default();
    assert!(entry_status.starts_with("400"), "{entry}");
    let outcome = &entry["response"]["outcome"];
    assert_eq!(outcome["resourceType"], "OperationOutcome", "{entry}");
    assert_eq!(outcome["issue"][0]["code"], "invalid", "{entry}");
    assert!(outcome["issue"].to_string().contains("code:in"), "{entry}");
    assert_ne!(entry["resource"]["type"], "searchset", "{entry}");

    let response = server.post("/").json(&bundle).await;
    let body: Value = response.json();
    assert_eq!(response.status_code(), StatusCode::OK, "{body}");
    let entry = &body["entry"][0];
    assert!(
        entry["response"]["status"]
            .as_str()
            .unwrap_or_default()
            .starts_with("200"),
        "{entry}"
    );
    let searchset = &entry["resource"];
    assert_eq!(searchset["type"], "searchset", "{entry}");
    assert_eq!(match_ids(searchset), ["o1", "o2"], "{entry}");
    let text = single_outcome_text(searchset, "batch lenient");
    assert!(text.contains(VS), "{text}");
}

/// `_summary=count` has no entry list for the outcome: the lenient search
/// still answers, counting without the dropped filter.
#[tokio::test]
async fn lenient_summary_count_has_no_outcome_entry() {
    let ts = terminology_stub(404, outcome("not-found")).await;
    let server = hfs(&ts.uri()).await;
    for key in ["code:in", "subject.gender:in"] {
        let (status, body) = search(
            &server,
            "Observation",
            key,
            VS,
            Some(("_summary", "count")),
            false,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{key}: {body}");
        assert_eq!(body["total"], 2, "{key}: {body}");
        assert!(
            entries_with_mode(&body, "outcome").is_empty(),
            "{key}: {body}"
        );

        // Strict: the count is refused, not wider.
        let (status, body) = search(
            &server,
            "Observation",
            key,
            VS,
            Some(("_summary", "count")),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{key}: {body}");
        assert_eq!(body["resourceType"], "OperationOutcome", "{key}: {body}");
        assert_eq!(body["issue"][0]["code"], "invalid", "{key}: {body}");
        assert!(body["issue"].to_string().contains(key), "{key}: {body}");
    }
}

/// An empty expansion is not a failure: it matches nothing, under either
/// handling, with no outcome entry — whether `contains` is an empty list or
/// absent.
#[tokio::test]
async fn empty_expansion_matches_nothing() {
    for expansion in [
        json!({"resourceType": "ValueSet", "expansion": {"total": 0, "contains": []}}),
        json!({"resourceType": "ValueSet", "expansion": {"total": 0}}),
    ] {
        let ts = terminology_stub(200, expansion.clone()).await;
        let server = hfs(&ts.uri()).await;
        for (resource_type, key, value, _) in PARAMS {
            for strict in [false, true] {
                let (status, body) = search(&server, resource_type, key, value, None, strict).await;
                assert_eq!(
                    status,
                    StatusCode::OK,
                    "{expansion} {key} strict={strict}: {body}"
                );
                assert!(
                    body["entry"].as_array().is_none_or(Vec::is_empty),
                    "{expansion} {key} strict={strict}: {body}"
                );
            }
        }
    }
}

/// A successful expansion still filters, under strict handling too.
#[tokio::test]
async fn successful_expansion_filters_under_strict() {
    let ts = terminology_stub(200, expansion_1234_5()).await;
    let server = hfs(&ts.uri()).await;
    let (status, body) = search(&server, "Observation", "code:in", VS, None, true).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let matches = entries_with_mode(&body, "match");
    assert_eq!(matches.len(), 1, "{body}");
    assert_eq!(matches[0]["resource"]["id"], "o1");
    assert!(entries_with_mode(&body, "outcome").is_empty(), "{body}");
}
