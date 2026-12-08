//! The detail-page lookup pages through the upstream list by its `next`
//! link.
//!
//! HTS ends a search page early when its entries would exceed
//! `HTS_MAX_SEARCH_PAGE_BYTES`: the page holds fewer entries than `_count`
//! and links to the rest. A lookup that took a short page for the last one,
//! or stepped its offset by `_count`, answered "not found" for every
//! resource after the first short page.

use axum::{
    Router,
    extract::{Query, State},
    http::StatusCode,
    routing::get,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use tower::ServiceExt;

/// ConceptMaps the mock upstream holds.
const STORED: usize = 11;

#[derive(Clone)]
struct Upstream {
    /// Entries per list page, whatever `_count` asks for.
    page_size: usize,
    /// Send `Bundle.link`, as HTS has since #1537.
    links: bool,
    /// `_offset` of every list request, in order.
    offsets: Arc<Mutex<Vec<usize>>>,
}

fn concept_map(index: usize) -> Value {
    json!({
        "resourceType": "ConceptMap",
        "id": format!("paged-{index:02}"),
        "url": format!("http://example.org/cm/paged-{index:02}"),
        "version": "1.0.0",
        "name": format!("PagedMap{index:02}"),
        "status": "active"
    })
}

async fn search(
    State(upstream): State<Upstream>,
    Query(params): Query<HashMap<String, String>>,
) -> axum::Json<Value> {
    // Hop 2: the read by canonical url.
    if let Some(url) = params.get("url") {
        let entries: Vec<Value> = (0..STORED)
            .map(concept_map)
            .filter(|resource| resource["url"] == url.as_str())
            .map(|resource| json!({ "resource": resource }))
            .collect();
        return axum::Json(json!({
            "resourceType": "Bundle",
            "type": "searchset",
            "total": entries.len(),
            "entry": entries
        }));
    }

    // Hop 1: the list, cut short the way a byte-bounded page is.
    let count: usize = params["_count"].parse().unwrap();
    let offset: usize = params
        .get("_offset")
        .map(|value| value.parse().unwrap())
        .unwrap_or(0);
    upstream.offsets.lock().await.push(offset);
    let end = STORED.min(offset + count.min(upstream.page_size));
    let entries: Vec<Value> = (offset.min(end)..end)
        .map(|index| json!({ "resource": concept_map(index) }))
        .collect();
    let mut bundle = json!({
        "resourceType": "Bundle",
        "type": "searchset",
        "total": STORED,
        "entry": entries
    });
    if upstream.links {
        let mut link = vec![json!({ "relation": "self", "url": "/ConceptMap" })];
        if end < STORED {
            link.push(json!({
                "relation": "next",
                "url": format!("/ConceptMap?_count={count}&_offset={end}")
            }));
        }
        bundle["link"] = Value::Array(link);
    }
    axum::Json(bundle)
}

/// Start the mock upstream and return the UI router pointed at it.
async fn ui_against(page_size: usize, links: bool) -> (Router, Arc<Mutex<Vec<usize>>>) {
    let offsets = Arc::new(Mutex::new(Vec::new()));
    let upstream = Upstream {
        page_size,
        links,
        offsets: offsets.clone(),
    };
    let router = Router::new()
        .route("/__mock_ready", get(|| async { (StatusCode::OK, "ok") }))
        .route("/ConceptMap", get(search))
        .with_state(upstream);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    let base = format!("http://{addr}");

    let probe = reqwest::Client::builder()
        .timeout(Duration::from_millis(200))
        .build()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        match probe.get(format!("{base}/__mock_ready")).send().await {
            Ok(response) if response.status().is_success() => break,
            _ => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }

    let state = Arc::new(helios_hts_ui::HtsUiState {
        fhir_version: "R4",
        version: "9.9.9-test",
        upstream: helios_hts_ui::UpstreamClient::new_with_timeouts(
            &base,
            Duration::from_secs(5),
            Duration::from_secs(2),
        )
        .unwrap(),
        bundled_data_bytes: None,
        metrics_ring: Default::default(),
    });
    (
        Router::new().nest("/ui", helios_hts_ui::router(state)),
        offsets,
    )
}

async fn detail(app: &Router, id: &str) -> String {
    let response = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/ui/hts/concept-maps/{id}/translate"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "{id}");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn a_resource_after_a_page_that_ended_early_is_found() {
    // Every page holds 3 entries although the lookup asks for 1000.
    let (app, offsets) = ui_against(3, true).await;

    let last = detail(&app, "paged-10").await;
    assert!(
        last.contains("http://example.org/cm/paged-10"),
        "the last ConceptMap's detail page did not render"
    );
    // Each request starts where the previous page ended, not `_count` on.
    assert_eq!(*offsets.lock().await, [0, 3, 6, 9]);
}

#[tokio::test]
async fn the_lookup_stops_at_the_page_with_no_next_link() {
    let (app, offsets) = ui_against(3, true).await;

    let missing = detail(&app, "no-such-map").await;
    assert!(!missing.contains("http://example.org/cm/"), "{missing}");
    // Four pages hold the 11 stored maps; the last one links no further.
    // The page may run the lookup more than once; each run reads all four.
    let offsets = offsets.lock().await;
    assert!(!offsets.is_empty());
    assert!(
        offsets.chunks(4).all(|run| run == [0, 3, 6, 9]),
        "{offsets:?}"
    );
}

#[tokio::test]
async fn an_upstream_without_links_is_read_by_page_length() {
    // An HTS from before #1537 sends no `link`: a short page is its last.
    let (app, offsets) = ui_against(1000, false).await;

    let last = detail(&app, "paged-10").await;
    assert!(last.contains("http://example.org/cm/paged-10"));

    let missing = detail(&app, "no-such-map").await;
    assert!(!missing.contains("http://example.org/cm/"), "{missing}");
    // No request went past the first, short page.
    let offsets = offsets.lock().await;
    assert!(offsets.iter().all(|offset| *offset == 0), "{offsets:?}");
}
