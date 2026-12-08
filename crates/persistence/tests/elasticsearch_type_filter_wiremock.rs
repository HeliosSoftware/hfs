//! The Elasticsearch read side names the resource type in the query body, not
//! only in the index it is sent to (#3223), against an in-process HTTP stub.
//!
//! A search is confined to one type by its index name. If the index expression
//! ever reaches more than one index, the `resource_type` term in the body is
//! what keeps the answer to the type that was asked for. These tests need **no
//! Docker**: the backend is pointed at a `wiremock` server that plays the
//! cluster, and each test asserts on the request bodies the backend sent.
//!
//! Run with:
//! `cargo test -p helios-persistence --features elasticsearch --test elasticsearch_type_filter_wiremock`

#![cfg(feature = "elasticsearch")]

use std::sync::Arc;
use std::sync::Mutex;

use helios_persistence::backends::elasticsearch::{ElasticsearchBackend, ElasticsearchConfig};
use helios_persistence::core::SearchProvider;
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_persistence::types::{
    SearchParamType, SearchParameter, SearchQuery, SearchValue, TotalMode,
};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const COUNT_PATH: &str = "/hfs_type-stub_observation/_count";
const SEARCH_PATH: &str = "/hfs_type-stub_observation/_search";

fn tenant() -> TenantContext {
    TenantContext::new(TenantId::new("type-stub"), TenantPermissions::full_access())
}

fn backend(server: &MockServer) -> ElasticsearchBackend {
    let config = ElasticsearchConfig {
        nodes: vec![server.uri()],
        request_timeout_ms: 2_000,
        ..Default::default()
    };
    ElasticsearchBackend::new(config).expect("client construction is lazy")
}

/// Answers `POST {url_path}` with `answer`, recording every request body sent.
async fn record_posts(
    server: &MockServer,
    url_path: &str,
    answer: Value,
) -> Arc<Mutex<Vec<Value>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    Mock::given(method("POST"))
        .and(path(url_path))
        .respond_with(move |request: &Request| {
            record
                .lock()
                .unwrap()
                .push(serde_json::from_slice(&request.body).unwrap_or(Value::Null));
            ResponseTemplate::new(200).set_body_json(answer.clone())
        })
        .mount(server)
        .await;
    seen
}

fn no_hits() -> Value {
    json!({ "hits": { "total": { "value": 0, "relation": "eq" }, "hits": [] } })
}

fn filters_of(sent: &Value) -> Vec<Value> {
    sent.pointer("/query/bool/filter")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn assert_scoped_to_observation(sent: &Value) {
    let filters = filters_of(sent);
    assert!(
        filters.contains(&json!({ "term": { "resource_type": "Observation" } })),
        "the body names the resource type: {sent}"
    );
    assert!(
        filters.contains(&json!({ "term": { "tenant_id": "type-stub" } })),
        "the body names the tenant: {sent}"
    );
}

fn subject_query() -> SearchQuery {
    SearchQuery::new("Observation").with_parameter(SearchParameter {
        name: "subject".to_string(),
        param_type: SearchParamType::Reference,
        modifier: None,
        values: vec![SearchValue::eq("Patient/p1")],
        chain: vec![],
        components: vec![],
    })
}

#[tokio::test]
async fn search_and_search_ids_filter_on_the_resource_type() {
    let server = MockServer::start().await;
    let sent = record_posts(&server, SEARCH_PATH, no_hits()).await;
    let es = backend(&server);

    es.search(&tenant(), &SearchQuery::new("Observation"))
        .await
        .expect("search");
    es.search(&tenant(), &subject_query())
        .await
        .expect("search with a parameter");
    es.search_ids(&tenant(), &SearchQuery::new("Observation"))
        .await
        .expect("search_ids");

    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 3);
    for body in sent.iter() {
        assert_scoped_to_observation(body);
    }
}

#[tokio::test]
async fn count_filters_on_the_resource_type() {
    let server = MockServer::start().await;
    let sent = record_posts(&server, COUNT_PATH, json!({ "count": 7 })).await;
    let es = backend(&server);

    let mut query = subject_query();
    query.total = Some(TotalMode::Accurate);
    let count = es.search_count(&tenant(), &query).await.expect("count");

    assert_eq!(count, 7);
    let sent = sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_scoped_to_observation(&sent[0]);
}
