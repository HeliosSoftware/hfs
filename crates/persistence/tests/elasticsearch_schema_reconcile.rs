//! Mapping reconciliation of existing Elasticsearch indices, and `search_count`
//! on a missing index, against a real cluster (#1335).
//!
//! HFS used to send a mapping only when it created an index, so a mapping
//! change (`ignore_malformed` on the date fields, #1314) never reached an index
//! that already existed. These tests build such an index, start a backend on
//! it, and check what the cluster then holds and accepts.
//!
//! The container is the same 7.17.29 image `elasticsearch_tests` uses. Set
//! `HFS_TEST_ES_URL` (e.g. `http://localhost:9200`) to run against a cluster
//! that is already up instead — that is how the suite was run against 8.15.0,
//! the version the Inferno and smoke workflows deploy.
//!
//! Run with:
//! `cargo test -p helios-persistence --features elasticsearch --test elasticsearch_schema_reconcile`

#![cfg(feature = "elasticsearch")]

#[path = "common/elasticsearch_timeout.rs"]
mod elasticsearch_timeout;

use std::path::PathBuf;
use std::sync::Arc;

use elasticsearch::http::response::Response;
use elasticsearch::http::transport::Transport;
use elasticsearch::indices::{
    IndicesCreateParts, IndicesDeleteTemplateParts, IndicesExistsTemplateParts,
    IndicesGetMappingParts, IndicesGetSettingsParts, IndicesPutMappingParts,
    IndicesPutSettingsParts,
};
use elasticsearch::{Elasticsearch, IndexParts, SearchParts};
use helios_fhir::FhirVersion;
use helios_persistence::backends::elasticsearch::{
    ElasticsearchBackend, ElasticsearchConfig, SCHEMA_VERSION, SCHEMA_VERSION_META_KEY,
    WriteRefreshPolicy,
};
use helios_persistence::core::{Backend, ResourceStorage, SearchProvider};
use helios_persistence::search::{SearchParameterLoader, TenantSearchRegistries};
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};
use helios_persistence::types::{
    SearchParamType, SearchParameter, SearchQuery, SearchValue, StoredResource, TotalMode,
};
use serde_json::{Value, json};
use testcontainers::ImageExt;
use testcontainers::runners::AsyncRunner;
use testcontainers_modules::elastic_search::ElasticSearch;
use tokio::sync::OnceCell;

#[path = "common/container_cleanup.rs"]
mod container_cleanup;

/// See `ES_IMAGE_TAG` in `elasticsearch_tests.rs` for why this tag.
const ES_IMAGE_TAG: &str = "7.17.29";
const ES_STARTUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

const DATE_FORMAT: &str = "strict_date_optional_time||epoch_millis||yyyy||yyyy-MM||yyyy-MM-dd";

struct SharedEs {
    url: String,
    /// Kept alive for the duration of the test binary.
    _container: Option<testcontainers::ContainerAsync<ElasticSearch>>,
}

static SHARED_ES: OnceCell<SharedEs> = OnceCell::const_new();

async fn es_url() -> &'static str {
    &SHARED_ES
        .get_or_init(|| async {
            if let Ok(url) = std::env::var("HFS_TEST_ES_URL") {
                return SharedEs {
                    url,
                    _container: None,
                };
            }
            let container = container_cleanup::with_cleanup_label(
                ElasticSearch::default()
                    .with_tag(ES_IMAGE_TAG)
                    .with_env_var("ES_JAVA_OPTS", "-Xms256m -Xmx256m")
                    .with_startup_timeout(ES_STARTUP_TIMEOUT),
            )
            .start()
            .await
            .expect("Failed to start Elasticsearch container");
            let port = container.get_host_port_ipv4(9200).await.expect("port");
            let host = container.get_host().await.expect("host");
            SharedEs {
                url: format!("http://{host}:{port}"),
                _container: Some(container),
            }
        })
        .await
        .url
}

/// A registry loaded from the spec files: with only the embedded parameters
/// `family` indexes nothing and every search below would pass vacuously.
fn search_registry() -> Arc<TenantSearchRegistries> {
    let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let loader = SearchParameterLoader::new(FhirVersion::default());
    let registries = Arc::new(TenantSearchRegistries::base_only());
    {
        let mut registry = registries.base().write();
        for param in loader.load_embedded().expect("embedded params") {
            let _ = registry.register(param);
        }
        for param in loader
            .load_from_spec_file(&data_dir)
            .expect("spec search parameters")
        {
            let _ = registry.register(param);
        }
    }
    registries
}

fn new_prefix() -> String {
    format!("hfs_{}", uuid::Uuid::new_v4().simple())
}

/// A backend on `prefix`, *not yet initialized*.
async fn backend_on(prefix: &str) -> ElasticsearchBackend {
    let config = ElasticsearchConfig {
        nodes: vec![es_url().await.to_string()],
        request_timeout_ms: crate::elasticsearch_timeout::SHARED_NODE_REQUEST_TIMEOUT_MS,
        index_prefix: prefix.to_string(),
        number_of_replicas: 0,
        refresh_interval: "1ms".to_string(),
        write_refresh: WriteRefreshPolicy::WaitFor,
        ..Default::default()
    };
    ElasticsearchBackend::with_shared_registry(config, search_registry())
        .expect("Failed to create ElasticsearchBackend")
}

async fn started_backend_on(prefix: &str) -> ElasticsearchBackend {
    let backend = backend_on(prefix).await;
    backend.initialize().await.expect("initialize");
    backend
}

async fn raw_client() -> Elasticsearch {
    Elasticsearch::new(Transport::single_node(es_url().await).expect("transport"))
}

/// How long Elasticsearch itself waits on a request of this file that changes
/// the cluster state (index create, `PUT _mapping`, `PUT _settings`, template
/// delete): both for the master to take the task (`master_timeout`) and for
/// the change to be acknowledged (`timeout`). Both default to 30 s, and a
/// longer HTTP client timeout does not change them, so on a slow node these
/// requests came back non-2xx well inside `SHARED_NODE_REQUEST_TIMEOUT_MS`
/// (#3260). Same budget as that constant.
const CLUSTER_STATE_TIMEOUT: &str = "120s";

/// Panics with the HTTP status and the response body unless `response` is a
/// 2xx. `what` names the request.
async fn assert_success(response: Response, what: &str) {
    let status = response.status_code();
    if !status.is_success() {
        let body = response
            .text()
            .await
            .unwrap_or_else(|e| format!("<unreadable body: {e}>"));
        panic!("{what} failed: HTTP {status}: {body}");
    }
}

/// The JSON body of a 2xx `response`; panics with the HTTP status and the body
/// otherwise. `what` names the request.
async fn json_of(response: Response, what: &str) -> Value {
    let status = response.status_code();
    let body = response
        .text()
        .await
        .unwrap_or_else(|e| format!("<unreadable body: {e}>"));
    assert!(status.is_success(), "{what} failed: HTTP {status}: {body}");
    serde_json::from_str(&body).unwrap_or_else(|e| {
        panic!("{what}: HTTP {status} with a body that is not JSON ({e}): {body}")
    })
}

/// Creates `index` with `mappings` and the settings HFS gives an index, the
/// way an older build would have: straight on the cluster, not through the
/// backend.
async fn create_index_with_mapping(index: &str, mappings: &Value) {
    let response = raw_client()
        .await
        .indices()
        .create(IndicesCreateParts::Index(index))
        .master_timeout(CLUSTER_STATE_TIMEOUT)
        .timeout(CLUSTER_STATE_TIMEOUT)
        .body(json!({
            "settings": {
                "number_of_replicas": 0,
                "analysis": { "normalizer": { "lowercase_normalizer": {
                    "type": "custom", "filter": ["lowercase"]
                } } }
            },
            "mappings": mappings
        }))
        .send()
        .await
        .unwrap_or_else(|e| panic!("create {index}: {e}"));
    assert_success(response, &format!("create {index}")).await;
}

fn tenant() -> TenantContext {
    TenantContext::new(TenantId::new("reconcile"), TenantPermissions::full_access())
}

async fn create_patient(backend: &ElasticsearchBackend, id: &str, family: &str) -> StoredResource {
    backend
        .create(
            &tenant(),
            "Patient",
            json!({
                "resourceType": "Patient",
                "id": id,
                "name": [{ "family": family }],
                "birthDate": "1980-05-17"
            }),
            FhirVersion::default(),
        )
        .await
        .expect("create")
}

fn family_query(family: &str) -> SearchQuery {
    SearchQuery::new("Patient").with_parameter(SearchParameter {
        name: "family".to_string(),
        param_type: SearchParamType::String,
        values: vec![SearchValue::parse(family)],
        ..Default::default()
    })
}

async fn found_ids(backend: &ElasticsearchBackend, query: &SearchQuery) -> Vec<String> {
    let mut ids: Vec<String> = backend
        .search(&tenant(), query)
        .await
        .expect("search")
        .resources
        .items
        .iter()
        .map(|r| r.id().to_string())
        .collect();
    ids.sort();
    ids
}

/// The mapping of `index`.
async fn mapping_of(index: &str) -> Value {
    let response = raw_client()
        .await
        .indices()
        .get_mapping(IndicesGetMappingParts::Index(&[index]))
        .send()
        .await
        .expect("get mapping");
    let body = json_of(response, &format!("get mapping of {index}")).await;
    body[index]["mappings"].clone()
}

/// `(search_params.date.value, search_params.composite.date)` of a mapping.
fn date_fields(mapping: &Value) -> (&Value, &Value) {
    let sp = &mapping["properties"]["search_params"]["properties"];
    (
        &sp["date"]["properties"]["value"],
        &sp["composite"]["properties"]["date"],
    )
}

/// Puts `index` back to what HFS created before #1314/#1335: date fields with
/// no `ignore_malformed`, and no schema version. An updatable mapping parameter
/// that is left out of a `PUT _mapping` is reset to its default, and `_meta` is
/// replaced wholesale, so this yields exactly the old mapping — everything else
/// in it is untouched. `meta` is what the old index's `_meta` should hold.
async fn downgrade_to_pre_1335_mapping(index: &str, meta: Value) {
    let date = json!({ "type": "date", "format": DATE_FORMAT });
    let response = raw_client()
        .await
        .indices()
        .put_mapping(IndicesPutMappingParts::Index(&[index]))
        .master_timeout(CLUSTER_STATE_TIMEOUT)
        .timeout(CLUSTER_STATE_TIMEOUT)
        .body(json!({
            "_meta": meta.clone(),
            "properties": { "search_params": { "properties": {
                "date": { "type": "nested", "properties": { "value": date } },
                "composite": { "type": "nested", "properties": { "date": date } }
            } } }
        }))
        .send()
        .await
        .expect("put old mapping");
    assert_success(response, &format!("downgrade of {index}")).await;

    let mapping = mapping_of(index).await;
    let (date, composite_date) = date_fields(&mapping);
    assert_eq!(date["type"], "date");
    assert!(date.get("ignore_malformed").is_none(), "{date}");
    assert!(composite_date.get("ignore_malformed").is_none());
    assert_eq!(mapping.get("_meta").cloned().unwrap_or(json!({})), meta);
}

fn assert_reconciled(mapping: &Value) {
    let (date, composite_date) = date_fields(mapping);
    assert_eq!(date["ignore_malformed"], json!(true), "{date}");
    assert_eq!(composite_date["ignore_malformed"], json!(true));
    // Schema version 2 (#1391): the end of the range a date covers.
    let end = &mapping["properties"]["search_params"]["properties"]["date"]["properties"]["end"];
    assert_eq!(end["type"], "date", "{end}");
    assert_eq!(end["ignore_malformed"], json!(true), "{end}");
    assert_eq!(
        mapping["_meta"][SCHEMA_VERSION_META_KEY],
        json!(SCHEMA_VERSION)
    );
}

/// Indexes, straight into `index`, a copy of the seeded patient's document
/// renamed to `id` and given a date Elasticsearch cannot parse — in both date
/// fields. HFS's own writer drops such a value before it is sent (#1314), so
/// going around it is the only way to put the mapping itself to the test.
/// Returns the HTTP status and body.
async fn index_document_with_malformed_dates(index: &str, id: &str) -> (u16, String) {
    let client = raw_client().await;
    let response = client
        .search(SearchParts::Index(&[index]))
        .body(json!({ "query": { "term": { "resource_id": "seed" } } }))
        .send()
        .await
        .expect("find seed");
    let hits = json_of(response, &format!("seed search in {index}")).await;
    let mut doc = hits["hits"]["hits"][0]["_source"].clone();
    assert!(doc.is_object(), "seed document not found: {hits}");

    doc["resource_id"] = json!(id);
    doc["content"]["id"] = json!(id);
    doc["search_params"]["date"] = json!([
        { "name": "birthdate", "value": "not-a-date", "precision": "day" }
    ]);
    doc["search_params"]["composite"] = json!([
        { "name": "some-composite", "group_id": 0, "date": ["31/12/1999"] }
    ]);

    let response = client
        .index(IndexParts::IndexId(index, &format!("Patient_{id}")))
        .refresh(elasticsearch::params::Refresh::WaitFor)
        .body(doc)
        .send()
        .await
        .expect("index request");
    let status = response.status_code().as_u16();
    (status, response.text().await.unwrap_or_default())
}

/// The issue's case. An index with the old mapping rejects a whole document
/// for one malformed date; after a backend starts on it the mapping has
/// `ignore_malformed`, and the same document indexes and is found.
#[tokio::test]
async fn startup_reconciles_an_old_index_and_a_malformed_date_then_indexes() {
    let prefix = new_prefix();
    let first = started_backend_on(&prefix).await;
    create_patient(&first, "seed", "Reconcileseed").await;
    let index = first.index_name("reconcile", "Patient");
    // Positive control: the registry indexes `family`.
    assert_eq!(
        found_ids(&first, &family_query("Reconcileseed")).await,
        ["seed"]
    );

    downgrade_to_pre_1335_mapping(&index, json!({ "owner": "ops" })).await;
    let (status, body) = index_document_with_malformed_dates(&index, "bad-before").await;
    assert_eq!(status, 400, "the old mapping must reject it: {body}");
    assert!(body.contains("search_params.date.value"), "{body}");

    // A new server process starts on the existing index.
    let second = started_backend_on(&prefix).await;
    let mapping = mapping_of(&index).await;
    assert_reconciled(&mapping);
    assert_eq!(
        mapping["_meta"]["owner"], "ops",
        "the rest of `_meta` must survive"
    );

    let (status, body) = index_document_with_malformed_dates(&index, "bad-after").await;
    assert!(
        (200..300).contains(&status),
        "the reconciled mapping must accept it ({status}): {body}"
    );
    assert_eq!(
        found_ids(&second, &family_query("Reconcileseed")).await,
        ["bad-after", "seed"],
        "the document is searchable by its other parameters"
    );
}

/// #1391: an index laid out at schema version 1 has no `search_params.date.end`.
/// A backend starting on it adds the field, and a `Period` indexed afterwards
/// is found by the range comparisons that read it.
#[tokio::test]
async fn startup_adds_the_date_range_end_to_a_version_1_index() {
    // The current mapping without `end`, marked version 1: what a version-1
    // build created. A field cannot be removed from a live index, so it is
    // copied into a fresh one.
    let template = started_backend_on(&new_prefix()).await;
    create_patient(&template, "seed", "Templateseed").await;
    let mut mapping = mapping_of(&template.index_name("reconcile", "Patient")).await;
    let date = &mut mapping["properties"]["search_params"]["properties"]["date"]["properties"];
    assert!(date.as_object_mut().unwrap().remove("end").is_some());
    mapping["_meta"] = json!({ SCHEMA_VERSION_META_KEY: 1 });

    let prefix = new_prefix();
    let index = backend_on(&prefix)
        .await
        .index_name("reconcile", "Encounter");
    create_index_with_mapping(&index, &mapping).await;

    let backend = started_backend_on(&prefix).await;
    assert_reconciled(&mapping_of(&index).await);

    backend
        .create(
            &tenant(),
            "Encounter",
            json!({
                "resourceType": "Encounter",
                "id": "e1",
                "status": "finished",
                "class": { "code": "AMB" },
                "period": { "start": "2020-03-01", "end": "2020-09-30" }
            }),
            FhirVersion::default(),
        )
        .await
        .expect("create");
    let date_query = |value: &str| {
        SearchQuery::new("Encounter").with_parameter(SearchParameter {
            name: "date".to_string(),
            param_type: SearchParamType::Date,
            values: vec![SearchValue::parse(value)],
            ..Default::default()
        })
    };
    assert_eq!(found_ids(&backend, &date_query("2020")).await, ["e1"]);
    assert!(found_ids(&backend, &date_query("2020-03")).await.is_empty());
}

/// #1391: an index at schema version 1 that the startup pass has not reached
/// (Elasticsearch down at boot, or created by an older instance) keeps its
/// mapping until its first write. A descending date sort
/// reads `search_params.date.end`, which such an index lacks: the search must
/// still work (it used to be a 400, "No mapping found ... in order to sort").
#[tokio::test]
async fn a_descending_date_sort_works_on_an_index_not_yet_reconciled() {
    let template = started_backend_on(&new_prefix()).await;
    create_patient(&template, "seed", "Templateseed").await;
    let mut mapping = mapping_of(&template.index_name("reconcile", "Patient")).await;
    let date = &mut mapping["properties"]["search_params"]["properties"]["date"]["properties"];
    assert!(date.as_object_mut().unwrap().remove("end").is_some());
    mapping["_meta"] = json!({ SCHEMA_VERSION_META_KEY: 1 });

    let prefix = new_prefix();
    // Not initialized: models an index the startup pass did not reconcile.
    let backend = backend_on(&prefix).await;
    let index = backend.index_name("reconcile", "Encounter");
    create_index_with_mapping(&index, &mapping).await;
    assert_eq!(mapping_version_meta(&index).await, Some(1));

    for direction in [
        helios_persistence::types::SortDirection::Descending,
        helios_persistence::types::SortDirection::Ascending,
    ] {
        let query =
            SearchQuery::new("Encounter").with_sort(helios_persistence::types::SortDirective {
                parameter: "date".to_string(),
                direction,
                param_type: Some(SearchParamType::Date),
            });
        let result = backend.search(&tenant(), &query).await;
        assert!(
            result.is_ok(),
            "a {direction:?} date sort must not fail on an unreconciled index: {:?}",
            result.err()
        );
    }
    // Searching does not reconcile the index.
    assert_eq!(mapping_version_meta(&index).await, Some(1));
}

/// A `Condition` with `onset`, keyed `onset-age` in the quantity index.
async fn create_condition(backend: &ElasticsearchBackend, id: &str, onset: (&str, Value)) {
    let mut resource = json!({
        "resourceType": "Condition",
        "id": id,
        "subject": { "reference": "Patient/p1" }
    });
    resource[onset.0] = onset.1;
    backend
        .create(&tenant(), "Condition", resource, FhirVersion::default())
        .await
        .expect("create condition");
}

fn age(value: f64) -> Value {
    json!({ "value": value, "unit": "a", "system": "http://unitsofmeasure.org", "code": "a" })
}

fn onset_age_sort(direction: helios_persistence::types::SortDirection) -> SearchQuery {
    SearchQuery::new("Condition").with_count(20).with_sort(
        helios_persistence::types::SortDirective {
            parameter: "onset-age".to_string(),
            direction,
            param_type: Some(SearchParamType::Quantity),
        },
    )
}

async fn sorted_ids(backend: &ElasticsearchBackend, query: &SearchQuery) -> Vec<String> {
    backend
        .search(&tenant(), query)
        .await
        .unwrap_or_else(|e| panic!("sort must not fail: {e:?}"))
        .resources
        .items
        .iter()
        .map(|r| r.id().to_string())
        .collect()
}

fn onset_age_query(value: &str) -> SearchQuery {
    SearchQuery::new("Condition").with_parameter(SearchParameter {
        name: "onset-age".to_string(),
        param_type: SearchParamType::Quantity,
        values: vec![SearchValue::parse(value)],
        ..Default::default()
    })
}

/// #2602: a version-3 index holding quantity documents with no `high` and no
/// `sort_name` keeps sorting right with nothing rewritten. Both directions read
/// `value`; a descending one also selects the sort-only entry a new `Range`
/// adds. The sort must not fail on the unreconciled index (a `term` on the
/// unmapped `sort_name` matches nothing), must interleave legacy points with
/// new documents once reconciled, and every prefix still finds a legacy point.
#[tokio::test]
async fn quantity_sort_interleaves_legacy_documents_without_a_rewrite() {
    use helios_persistence::types::SortDirection::{Ascending, Descending};

    // The current Condition mapping without the #2602 fields, marked version 3.
    let template_prefix = new_prefix();
    let template = started_backend_on(&template_prefix).await;
    create_condition(&template, "seed", ("onsetAge", age(1.0))).await;
    let template_index = template.index_name("reconcile", "Condition");
    let mut mapping = mapping_of(&template_index).await;
    let quantity =
        &mut mapping["properties"]["search_params"]["properties"]["quantity"]["properties"];
    for field in [
        "high",
        "canonical_high",
        "range_high",
        "canonical_range_high",
        "sort_name",
    ] {
        assert!(
            quantity.as_object_mut().unwrap().remove(field).is_some(),
            "{field}"
        );
    }
    mapping["_meta"] = json!({ SCHEMA_VERSION_META_KEY: 3 });
    let response = raw_client()
        .await
        .search(SearchParts::Index(&[&template_index]))
        .body(json!({ "query": { "term": { "resource_id": "seed" } } }))
        .send()
        .await
        .expect("find seed");
    let hits = json_of(response, &format!("seed search in {template_index}")).await;
    let seed = hits["hits"]["hits"][0]["_source"].clone();
    assert!(seed.is_object(), "{hits}");

    let prefix = new_prefix();
    // Not initialized: the index is never reconciled until a write.
    let backend = backend_on(&prefix).await;
    let index = backend.index_name("reconcile", "Condition");
    create_index_with_mapping(&index, &mapping).await;
    let client = raw_client().await;

    // Legacy documents: one quantity entry, no `high`, `canonical_high` or
    // `sort_name`, as a version-3 build wrote them.
    for (id, value) in [("l-5", 5.0), ("l-100", 100.0), ("l-500", 500.0)] {
        let mut doc = seed.clone();
        doc["resource_id"] = json!(id);
        doc["content"]["id"] = json!(id);
        let entry = &mut doc["search_params"]["quantity"][0];
        assert_eq!(entry["name"], "onset-age", "{seed}");
        entry["value"] = json!(value);
        // 1 year = canonical value of the seed; scale it with the value.
        let canonical = entry["canonical_value"].as_f64().expect("canonical");
        entry["canonical_value"] = json!(canonical * value);
        let entry = entry.as_object_mut().unwrap();
        for field in [
            "high",
            "canonical_high",
            "range_high",
            "canonical_range_high",
            "sort_name",
        ] {
            entry.remove(field);
        }
        let response = client
            .index(IndexParts::IndexId(&index, &format!("Condition_{id}")))
            .refresh(elasticsearch::params::Refresh::WaitFor)
            .body(doc)
            .send()
            .await
            .expect("index legacy document");
        assert_success(response, &format!("index legacy document {id}")).await;
    }
    assert_eq!(mapping_version_meta(&index).await, Some(3));

    // Not yet reconciled: neither `high` nor `sort_name` is mapped.
    assert_eq!(
        sorted_ids(&backend, &onset_age_sort(Descending)).await,
        ["l-500", "l-100", "l-5"]
    );
    assert_eq!(
        sorted_ids(&backend, &onset_age_sort(Ascending)).await,
        ["l-5", "l-100", "l-500"]
    );
    assert_eq!(mapping_version_meta(&index).await, Some(3));

    // New documents through the backend reconcile the index (no rewrite).
    create_condition(&backend, "n-age", ("onsetAge", age(50.0))).await;
    create_condition(
        &backend,
        "n-range",
        (
            "onsetRange",
            json!({ "low": age(10.0), "high": age(300.0) }),
        ),
    )
    .await;
    assert_eq!(mapping_version_meta(&index).await, Some(SCHEMA_VERSION));
    let mapping = mapping_of(&index).await;
    assert_eq!(
        mapping["properties"]["search_params"]["properties"]["quantity"]["properties"]["sort_name"]
            ["type"],
        "keyword"
    );
    // Only the three legacy documents and the Range's sort-only entry lack
    // `high`: no legacy document was rewritten.
    let legacy: Value = client
        .count(elasticsearch::CountParts::Index(&[&index]))
        .body(json!({ "query": { "nested": {
            "path": "search_params.quantity",
            "query": { "bool": {
                "filter": [{ "exists": { "field": "search_params.quantity.value" } }],
                "must_not": [{ "exists": { "field": "search_params.quantity.high" } }]
            } }
        } } }))
        .send()
        .await
        .expect("count legacy")
        .json()
        .await
        .expect("count json");
    assert_eq!(legacy["count"], 4, "{legacy}");

    assert_eq!(
        sorted_ids(&backend, &onset_age_sort(Descending)).await,
        ["l-500", "n-range", "l-100", "n-age", "l-5"]
    );
    assert_eq!(
        sorted_ids(&backend, &onset_age_sort(Ascending)).await,
        ["l-5", "n-range", "n-age", "l-100", "l-500"]
    );

    // Every prefix still finds the legacy points (filters fall back to `value`
    // for an entry without `high`).
    for (value, found, absent) in [
        ("eq100", "l-100", ""),
        ("ge100", "l-100", ""),
        ("le100", "l-100", ""),
        ("gt100", "l-500", "l-100"),
        ("lt100", "l-5", "l-100"),
        ("ne100", "l-500", "l-100"),
        ("sa100", "l-500", "l-100"),
        ("eb100", "l-5", "l-100"),
        // `ap` reads `value` alone for a point, so it needs neither `high`
        // nor `range_high`.
        ("ap100", "l-100", "l-5"),
        ("ap500", "l-500", "l-100"),
    ] {
        let ids = found_ids(&backend, &onset_age_query(value)).await;
        assert!(ids.iter().any(|i| i == found), "{value}: {ids:?}");
        assert!(!ids.iter().any(|i| i == absent), "{value}: {ids:?}");
    }
}

/// The `hfs_schema_version` in an index's mapping `_meta`, if any.
async fn mapping_version_meta(index: &str) -> Option<u64> {
    mapping_of(index).await["_meta"][SCHEMA_VERSION_META_KEY].as_u64()
}

/// The per-index mapping version Elasticsearch keeps in the cluster state; it
/// goes up by one for every mapping update that changed something.
async fn mapping_version(index: &str) -> u64 {
    let response = raw_client()
        .await
        .cluster()
        .state(elasticsearch::cluster::ClusterStateParts::MetricIndex(
            &["metadata"],
            &[index],
        ))
        .master_timeout(CLUSTER_STATE_TIMEOUT)
        .send()
        .await
        .expect("cluster state");
    let body = json_of(response, &format!("cluster state of {index}")).await;
    body["metadata"]["indices"][index]["mapping_version"]
        .as_u64()
        .unwrap_or_else(|| panic!("no mapping_version for {index}: {body}"))
}

/// A second start changes nothing: the marker is already current. (That no
/// `PUT _mapping` is even sent is asserted in `elasticsearch_search_wiremock`.)
#[tokio::test]
async fn reconcile_is_a_no_op_on_the_second_start() {
    let prefix = new_prefix();
    let first = started_backend_on(&prefix).await;
    create_patient(&first, "seed", "Noopseed").await;
    let index = first.index_name("reconcile", "Patient");
    downgrade_to_pre_1335_mapping(&index, json!({})).await;

    let before = mapping_version(&index).await;
    started_backend_on(&prefix).await;
    let reconciled = mapping_version(&index).await;
    assert!(reconciled > before, "the first start updates the mapping");
    let mapping = mapping_of(&index).await;
    assert_reconciled(&mapping);

    started_backend_on(&prefix).await;
    assert_eq!(mapping_version(&index).await, reconciled);
    assert_eq!(mapping_of(&index).await, mapping);
}

/// A brand-new index is born at the current version and is never touched.
#[tokio::test]
async fn a_new_index_carries_the_current_schema_version() {
    let prefix = new_prefix();
    let backend = started_backend_on(&prefix).await;
    create_patient(&backend, "seed", "Newseed").await;
    let index = backend.index_name("reconcile", "Patient");

    assert_reconciled(&mapping_of(&index).await);
    let version = mapping_version(&index).await;
    started_backend_on(&prefix).await;
    assert_eq!(mapping_version(&index).await, version);
}

/// An index that turns stale *after* startup — an older HFS instance creating
/// it during a rolling upgrade — is reconciled by the first write that goes
/// through `ensure_index`, and the write itself succeeds.
#[tokio::test]
async fn ensure_index_reconciles_an_index_the_startup_pass_did_not_see() {
    let prefix = new_prefix();
    let older = started_backend_on(&prefix).await;
    let newer = started_backend_on(&prefix).await;

    // Created after `newer` started, with the old mapping.
    create_patient(&older, "seed", "Rollingseed").await;
    let index = older.index_name("reconcile", "Patient");
    downgrade_to_pre_1335_mapping(&index, json!({})).await;

    create_patient(&newer, "second", "Rollingseed").await;
    assert_reconciled(&mapping_of(&index).await);
    assert_eq!(
        found_ids(&newer, &family_query("Rollingseed")).await,
        ["second", "seed"]
    );
}

/// Records the `WARN`-and-above events this crate logs. `#[traced_test]` is no
/// use in an integration test: it keeps only the test crate's own events. It is
/// installed as the *global* subscriber, once: a per-thread one races with the
/// other tests in this binary over tracing's per-callsite interest cache, and
/// a test would sometimes not see events its own thread logged. Every test
/// therefore reads it by the name of an index of its own.
#[derive(Clone, Default)]
struct WarningLog(Arc<std::sync::Mutex<Vec<String>>>);

struct FieldText(String);

impl tracing::field::Visit for FieldText {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!("{}={value:?} ", field.name()));
    }
}

impl tracing::Subscriber for WarningLog {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if event.metadata().target().starts_with("helios_persistence") {
            let mut text = FieldText(String::new());
            event.record(&mut text);
            self.0.lock().unwrap().push(text.0);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

static WARNINGS: std::sync::OnceLock<WarningLog> = std::sync::OnceLock::new();

impl WarningLog {
    fn install() -> &'static WarningLog {
        WARNINGS.get_or_init(|| {
            let log = WarningLog::default();
            tracing::subscriber::set_global_default(log.clone())
                .expect("no other global subscriber in this test binary");
            log
        })
    }

    /// The warnings about documents indexed before #1391 that name `index`.
    fn reindex_warnings_for(&self, index: &str) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|line| line.contains("before #1391") && line.contains(index))
            .cloned()
            .collect()
    }
}

/// `index.mapping.nested_objects.limit` of `index`: its own value, else the
/// cluster default.
async fn nested_objects_limit(index: &str) -> u64 {
    const SETTING: &str = "index.mapping.nested_objects.limit";
    let response = raw_client()
        .await
        .indices()
        .get_settings(IndicesGetSettingsParts::IndexName(&[index], &[SETTING]))
        .include_defaults(true)
        .flat_settings(true)
        .send()
        .await
        .expect("get settings");
    let body = json_of(response, &format!("get settings of {index}")).await;
    body[index]["settings"][SETTING]
        .as_str()
        .or_else(|| body[index]["defaults"][SETTING].as_str())
        .and_then(|limit| limit.parse().ok())
        .unwrap_or_else(|| panic!("no nested-object limit for {index}: {body}"))
}

/// #1506: a template the cluster refuses does not skip the rest of the startup
/// initialization. Elasticsearch validates a template's settings, so a refresh
/// interval it cannot parse gets the template refused; the nested-object limit
/// and the mapping reconcile carry no such setting and still go through. They
/// used to be skipped, leaving a version-1 index stale until its first write.
#[tokio::test]
async fn a_refused_template_does_not_skip_the_rest_of_the_startup() {
    let log = WarningLog::install();
    let prefix = new_prefix();
    let first = started_backend_on(&prefix).await;
    create_patient(&first, "seed", "Refusedseed").await;
    let index = first.index_name("reconcile", "Patient");
    downgrade_to_pre_1335_mapping(&index, json!({ SCHEMA_VERSION_META_KEY: 1 })).await;
    let client = raw_client().await;
    let lowered = client
        .indices()
        .put_settings(IndicesPutSettingsParts::Index(&[&index]))
        .master_timeout(CLUSTER_STATE_TIMEOUT)
        .timeout(CLUSTER_STATE_TIMEOUT)
        .body(json!({ "index.mapping.nested_objects.limit": 10_000 }))
        .send()
        .await
        .expect("lower the nested-object limit");
    assert_success(
        lowered,
        &format!("lowering the nested-object limit of {index}"),
    )
    .await;
    // The template the first start wrote: the next start must write its own.
    // A 404 is fine: a first start whose template request failed (it only
    // warns, and does on a slow node) left none to delete.
    let template = format!("{prefix}_template");
    let deleted = client
        .indices()
        .delete_template(IndicesDeleteTemplateParts::Name(&template))
        // No `timeout` here: Elasticsearch 7.17 refuses it on this request.
        .master_timeout(CLUSTER_STATE_TIMEOUT)
        .send()
        .await
        .expect("delete template");
    if deleted.status_code().as_u16() != 404 {
        assert_success(deleted, &format!("delete of template {template}")).await;
    }

    let config = ElasticsearchConfig {
        nodes: vec![es_url().await.to_string()],
        request_timeout_ms: crate::elasticsearch_timeout::SHARED_NODE_REQUEST_TIMEOUT_MS,
        index_prefix: prefix.clone(),
        number_of_replicas: 0,
        refresh_interval: "not-an-interval".to_string(),
        ..Default::default()
    };
    ElasticsearchBackend::start_with_shared_registry(config, search_registry())
        .await
        .expect("a refused template must not fail the start");

    let template_status = client
        .indices()
        .exists_template(IndicesExistsTemplateParts::Name(&[&template]))
        .send()
        .await
        .expect("template exists?")
        .status_code();
    assert_eq!(
        template_status.as_u16(),
        404,
        "the cluster was expected to refuse the template"
    );
    assert_reconciled(&mapping_of(&index).await);
    assert_eq!(nested_objects_limit(&index).await, 50_000);
    assert_eq!(log.reindex_warnings_for(&index).len(), 1);
}

/// #1391: upgrading an index below schema version 2 that holds documents warns,
/// once, that they have no `search_params.date.end` until `$reindex`; an empty
/// index and one already at version 2 do not. Run on the real cluster so the
/// document count the decision rests on is the one Elasticsearch reports.
#[tokio::test]
async fn upgrading_an_old_index_with_documents_warns_that_reindex_is_needed() {
    let log = WarningLog::install();

    // Version 1 with a document: warned, once, naming the index.
    let prefix = new_prefix();
    let first = started_backend_on(&prefix).await;
    create_patient(&first, "seed", "Warnseed").await;
    let index = first.index_name("reconcile", "Patient");
    downgrade_to_pre_1335_mapping(&index, json!({ SCHEMA_VERSION_META_KEY: 1 })).await;
    assert!(
        log.reindex_warnings_for(&index).is_empty(),
        "nothing to warn about yet"
    );
    started_backend_on(&prefix).await;
    let warnings = log.reindex_warnings_for(&index);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    for needle in [
        "search_params.date.end",
        "$reindex",
        "eq, ne, gt, ge, le, eb or ap",
    ] {
        assert!(
            warnings[0].contains(needle),
            "{needle} missing: {}",
            warnings[0]
        );
    }

    // The second start finds it current: no second warning.
    started_backend_on(&prefix).await;
    assert_eq!(log.reindex_warnings_for(&index).len(), 1);

    // An old index with no document left in it: nothing to reindex.
    let empty_prefix = new_prefix();
    let empty = started_backend_on(&empty_prefix).await;
    create_patient(&empty, "gone", "Emptyseed").await;
    let empty_index = empty.index_name("reconcile", "Patient");
    let deleted = raw_client()
        .await
        .delete(elasticsearch::DeleteParts::IndexId(
            &empty_index,
            "Patient_gone",
        ))
        .refresh(elasticsearch::params::Refresh::True)
        .send()
        .await
        .expect("delete");
    assert_success(deleted, &format!("delete of Patient_gone in {empty_index}")).await;
    downgrade_to_pre_1335_mapping(&empty_index, json!({ SCHEMA_VERSION_META_KEY: 1 })).await;
    started_backend_on(&empty_prefix).await;
    assert_reconciled(&mapping_of(&empty_index).await);
    assert!(log.reindex_warnings_for(&empty_index).is_empty());

    // Already at the current version, documents and all: not touched, no warning.
    let current_prefix = new_prefix();
    let current = started_backend_on(&current_prefix).await;
    create_patient(&current, "seed", "Currentseed").await;
    let current_index = current.index_name("reconcile", "Patient");
    started_backend_on(&current_prefix).await;
    assert!(log.reindex_warnings_for(&current_index).is_empty());

    // The write path reconciles an index the startup pass did not see, and
    // gives the same warning for it.
    let rolling_prefix = new_prefix();
    let older = started_backend_on(&rolling_prefix).await;
    let newer = started_backend_on(&rolling_prefix).await;
    create_patient(&older, "seed", "Rollingwarn").await;
    let rolling_index = older.index_name("reconcile", "Patient");
    downgrade_to_pre_1335_mapping(&rolling_index, json!({ SCHEMA_VERSION_META_KEY: 1 })).await;
    create_patient(&newer, "second", "Rollingwarn").await;
    assert_eq!(log.reindex_warnings_for(&rolling_index).len(), 1);
}

/// The `hfs` startup path: `start_with_shared_registry` reconciles a version-1
/// index holding documents before the first request, with one warning, and the
/// first write afterwards neither reconciles again nor warns again.
#[tokio::test]
async fn the_startup_constructor_reconciles_a_version_1_index_before_the_first_request() {
    let log = WarningLog::install();
    let prefix = new_prefix();
    let first = started_backend_on(&prefix).await;
    create_patient(&first, "seed", "Startupseed").await;
    let index = first.index_name("reconcile", "Patient");
    downgrade_to_pre_1335_mapping(&index, json!({ SCHEMA_VERSION_META_KEY: 1 })).await;

    let config = ElasticsearchConfig {
        nodes: vec![es_url().await.to_string()],
        request_timeout_ms: crate::elasticsearch_timeout::SHARED_NODE_REQUEST_TIMEOUT_MS,
        index_prefix: prefix.clone(),
        number_of_replicas: 0,
        refresh_interval: "1ms".to_string(),
        write_refresh: WriteRefreshPolicy::WaitFor,
        ..Default::default()
    };
    let backend = ElasticsearchBackend::start_with_shared_registry(config, search_registry())
        .await
        .expect("start");
    assert_reconciled(&mapping_of(&index).await);
    assert_eq!(log.reindex_warnings_for(&index).len(), 1);

    create_patient(&backend, "second", "Startupseed").await;
    assert_eq!(log.reindex_warnings_for(&index).len(), 1);
}

/// An index a newer build has already taken past this version is left alone:
/// re-applying this build's mapping could reset a parameter the newer one set.
#[tokio::test]
async fn an_index_at_a_newer_schema_version_is_not_downgraded() {
    let prefix = new_prefix();
    let first = started_backend_on(&prefix).await;
    create_patient(&first, "seed", "Newerseed").await;
    let index = first.index_name("reconcile", "Patient");
    downgrade_to_pre_1335_mapping(
        &index,
        json!({ SCHEMA_VERSION_META_KEY: SCHEMA_VERSION + 1 }),
    )
    .await;

    let version = mapping_version(&index).await;
    let second = started_backend_on(&prefix).await;
    create_patient(&second, "second", "Newerseed").await;
    assert_eq!(mapping_version(&index).await, version);
    assert_eq!(
        mapping_of(&index).await["_meta"][SCHEMA_VERSION_META_KEY],
        json!(SCHEMA_VERSION + 1)
    );
}

/// Several HFS instances starting at once on the same stale indices all start,
/// and every index ends up reconciled.
#[tokio::test]
async fn concurrent_startups_reconcile_the_same_indices_safely() {
    let prefix = new_prefix();
    let first = started_backend_on(&prefix).await;
    let mut indices = Vec::new();
    for n in 0..6 {
        let tenant_id = format!("concurrent-{n}");
        let ctx = TenantContext::new(TenantId::new(&tenant_id), TenantPermissions::full_access());
        first
            .create(
                &ctx,
                "Patient",
                json!({ "resourceType": "Patient", "id": "seed", "name": [{ "family": "C" }] }),
                FhirVersion::default(),
            )
            .await
            .expect("create");
        let index = first.index_name(&tenant_id, "Patient");
        downgrade_to_pre_1335_mapping(&index, json!({})).await;
        indices.push(index);
    }

    let mut backends = Vec::new();
    for _ in 0..5 {
        backends.push(backend_on(&prefix).await);
    }
    let results = futures::future::join_all(backends.iter().map(|b| b.initialize())).await;
    for result in results {
        result.expect("every concurrent startup must succeed");
    }
    for index in &indices {
        assert_reconciled(&mapping_of(index).await);
    }
}

/// A count on a type that was never written — no index yet — is 0, and a count
/// on one that was is not (positive control). A plain search of that type
/// reports no total unless `_total` asks for one (#2283).
#[tokio::test]
async fn count_on_a_missing_index_is_zero() {
    let backend = started_backend_on(&new_prefix()).await;
    create_patient(&backend, "seed", "Countseed").await;

    assert_eq!(
        backend
            .search_count(&tenant(), &SearchQuery::new("Patient"))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        backend
            .search_count(&tenant(), &family_query("Countseed"))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        backend
            .search_count(&tenant(), &SearchQuery::new("Observation"))
            .await
            .unwrap(),
        0
    );
    let empty = backend
        .search(&tenant(), &SearchQuery::new("Observation"))
        .await
        .unwrap();
    assert!(empty.resources.items.is_empty());
    assert_eq!(empty.total, None);
    let mut accurate = SearchQuery::new("Observation");
    accurate.total = Some(TotalMode::Accurate);
    let counted = backend.search(&tenant(), &accurate).await.unwrap();
    assert!(counted.resources.items.is_empty());
    assert_eq!(counted.total, Some(0));
}
