//! A search page is bounded in bytes (`HTS_MAX_SEARCH_PAGE_BYTES`) as well as
//! in entries: a page that would exceed the bound ends early and links to the
//! rest.

#![cfg(feature = "sqlite")]

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use helios_hts::{backends::SqliteTerminologyBackend, config::HtsConfig, state::AppState};
use serde_json::{Value, json};
use tower::ServiceExt;

const RESOURCES: usize = 12;
const DESCRIPTION_BYTES: usize = 2_000;
const PAGE_BYTES: usize = 5_000;

fn bundle() -> String {
    let entries: Vec<Value> = (0..RESOURCES)
        .map(|index| {
            json!({ "resource": {
                "resourceType": "CodeSystem",
                "id": format!("big-{index:02}"),
                "url": format!("http://hts.test/3151/cs/{index:02}"),
                "version": "1.0",
                "name": format!("BigCodeSystem{index:02}"),
                "title": format!("Big code system {index:02}"),
                "status": "active",
                "content": "complete",
                "description": "d".repeat(DESCRIPTION_BYTES),
                "concept": [{ "code": "one", "display": "One" }]
            }})
        })
        .collect();
    json!({ "resourceType": "Bundle", "type": "collection", "entry": entries }).to_string()
}

async fn app_with_page_bytes(max_bytes: Option<usize>) -> Router {
    let backend = SqliteTerminologyBackend::in_memory().unwrap();
    let mut state = AppState::new(backend);
    if let Some(max_bytes) = max_bytes {
        state = state.with_max_search_page_bytes(max_bytes);
    }
    let app = helios_hts::server::create_app(&HtsConfig::default(), state);
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/import")
                .header("content-type", "application/fhir+json")
                .body(Body::from(bundle()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
    app
}

async fn get(app: &Router, path: &str) -> Value {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{path}");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn entries(bundle: &Value) -> &[Value] {
    bundle["entry"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn next_link(bundle: &Value) -> Option<String> {
    bundle["link"]
        .as_array()?
        .iter()
        .find(|link| link["relation"] == "next")
        .map(|link| link["url"].as_str().unwrap().to_owned())
}

/// Follow `next` links from `first`, checking every page against the byte
/// bound, and return the ids of all resources seen, in order.
async fn walk(app: &Router, first: &str) -> (Vec<String>, usize) {
    let mut ids = Vec::new();
    let mut pages = 0;
    let mut path = Some(first.to_owned());
    while let Some(current) = path {
        let page = get(app, &current).await;
        pages += 1;
        assert!(pages <= RESOURCES, "paging does not terminate: {current}");
        assert_eq!(page["total"], RESOURCES, "{current}");

        let page_entries = entries(&page);
        assert!(!page_entries.is_empty(), "empty page at {current}");
        let entry_bytes = serde_json::to_vec(page_entries).unwrap().len();
        assert!(
            entry_bytes <= PAGE_BYTES,
            "{entry_bytes} bytes of entries at {current}"
        );
        for entry in page_entries {
            assert!(
                entry["resource"]["description"].is_string(),
                "expected the stored resource at {current}"
            );
            ids.push(entry["resource"]["id"].as_str().unwrap().to_owned());
        }
        path = next_link(&page);
    }
    (ids, pages)
}

fn assert_every_resource_once(ids: &[String]) {
    let mut unique = ids.to_vec();
    unique.sort();
    unique.dedup();
    assert_eq!(ids.len(), RESOURCES, "{ids:?}");
    assert_eq!(unique.len(), RESOURCES, "{ids:?}");
}

#[tokio::test]
async fn filtered_page_ends_early_and_next_links_reach_every_resource() {
    let app = app_with_page_bytes(Some(PAGE_BYTES)).await;

    let first = get(&app, "/CodeSystem?status=active&_count=10").await;
    let returned = entries(&first).len();
    assert!((1..10).contains(&returned), "{returned} entries");
    let next = next_link(&first).expect("a page that ended early links to the rest");
    assert!(
        next.ends_with(&format!("_count=10&_offset={returned}")),
        "{next}"
    );

    let (ids, pages) = walk(&app, "/CodeSystem?status=active&_count=10").await;
    assert!(pages > 2, "{pages} pages");
    assert_every_resource_once(&ids);
}

#[tokio::test]
async fn string_search_page_ends_early_and_next_links_reach_every_resource() {
    let app = app_with_page_bytes(Some(PAGE_BYTES)).await;

    let (ids, pages) = walk(&app, "/CodeSystem?name=BigCodeSystem&_count=10").await;
    assert!(pages > 2, "{pages} pages");
    assert_every_resource_once(&ids);
}

#[tokio::test]
async fn page_within_the_budget_is_not_shortened() {
    let app = app_with_page_bytes(Some(PAGE_BYTES)).await;

    let summary = get(&app, "/CodeSystem?_count=10").await;
    assert_eq!(entries(&summary).len(), 10, "{summary}");
    assert!(
        next_link(&summary)
            .unwrap()
            .ends_with("_count=10&_offset=10")
    );

    let default_budget = app_with_page_bytes(None).await;
    let full = get(&default_budget, "/CodeSystem?status=active&_count=10").await;
    assert_eq!(entries(&full).len(), 10);
    assert!(next_link(&full).unwrap().ends_with("_count=10&_offset=10"));
}

#[tokio::test]
async fn resource_larger_than_the_budget_is_returned_alone() {
    let app = app_with_page_bytes(Some(100)).await;

    let page = get(&app, "/CodeSystem?status=active&_count=10").await;
    assert_eq!(entries(&page).len(), 1);
    assert!(next_link(&page).unwrap().ends_with("_count=10&_offset=1"));
}
