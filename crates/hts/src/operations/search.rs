//! Handlers for resource-type search endpoints.
//!
//! Implements `GET /CodeSystem`, `GET /ValueSet`, and `GET /ConceptMap` with
//! the five mandatory FHIR search parameters: `url`, `version`, `name`,
//! `title`, and `status`.  Results are returned as a FHIR `Bundle` of type
//! `searchset`.
//!
//! Pagination is controlled by `_count` (page size, default 20) and `_offset`
//! (zero-based start position, default 0).  `Bundle.total` is the number of
//! resources matching the search across all pages, and the Bundle carries
//! `self`, `previous`, and `next` links for navigating the pages.
//! `_summary=count` returns only `total`, with no entries.
//!
//! A page is bounded in bytes as well as in entries
//! (`HTS_MAX_SEARCH_PAGE_BYTES`). A page that would exceed the bound ends
//! early, and its `next` link starts at the first resource it left out.

use axum::{
    Json,
    extract::{OriginalUri, RawQuery, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use helios_persistence::tenant::TenantContext;
use serde_json::{Value, json};

use crate::error::HtsError;
use crate::import::BundleImportBackend;
use crate::state::AppState;
use crate::string_search::FhirStringSearchMode;
use crate::traits::{
    CodeSystemOperations, ConceptMapOperations, TerminologyBackend, ValueSetOperations,
};
use crate::types::ResourceSearchQuery;

fn ctx() -> TenantContext {
    TenantContext::system()
}

fn parse_search_query(raw: Option<&str>) -> Result<ResourceSearchQuery, HtsError> {
    let mut query = ResourceSearchQuery::default();

    for (key, value) in form_urlencoded::parse(raw.unwrap_or_default().as_bytes()) {
        // FHIR requires empty search parameters to be ignored. This check must
        // precede modifier and control validation (for example `url:not=` and
        // `_count=` are both no-ops).
        if value.is_empty() {
            continue;
        }

        let value = value.into_owned();
        let (parameter, modifier) = key
            .split_once(':')
            .map_or((key.as_ref(), None), |(base, modifier)| {
                (base, Some(modifier))
            });

        match parameter {
            "url" => {
                reject_modifier("url", modifier)?;
                set_once(&mut query.url, value, "url")?;
            }
            "version" => {
                reject_modifier("version", modifier)?;
                set_once(&mut query.version, value, "version")?;
            }
            "name" => {
                let mode = string_mode("name", modifier)?;
                set_string_filter(&mut query.name, &mut query.name_mode, value, mode, "name")?;
            }
            "title" => {
                let mode = string_mode("title", modifier)?;
                set_string_filter(
                    &mut query.title,
                    &mut query.title_mode,
                    value,
                    mode,
                    "title",
                )?;
            }
            "status" => {
                reject_modifier("status", modifier)?;
                set_once(&mut query.status, value, "status")?;
            }
            "_count" if modifier.is_none() => {
                let count = parse_u32("_count", &value)?.min(MAX_PAGE_SIZE);
                set_once(&mut query.count, count, "_count")?;
            }
            "_offset" if modifier.is_none() => {
                let offset = parse_u32("_offset", &value)?;
                set_once(&mut query.offset, offset, "_offset")?;
            }
            "_summary" if modifier.is_none() => {
                set_once(&mut query.summary, value, "_summary")?;
            }
            // Unknown parameters remain lenient, matching the existing HTS
            // behavior. Only modifiers on the five announced parameters above
            // are rejected.
            _ => {}
        }
    }

    Ok(query)
}

fn set_once<T>(slot: &mut Option<T>, value: T, parameter: &str) -> Result<(), HtsError> {
    if slot.is_some() {
        return Err(HtsError::InvalidRequest(format!(
            "Search parameter `{parameter}` was supplied more than once"
        )));
    }
    *slot = Some(value);
    Ok(())
}

fn set_string_filter(
    slot: &mut Option<String>,
    mode_slot: &mut FhirStringSearchMode,
    value: String,
    mode: FhirStringSearchMode,
    parameter: &str,
) -> Result<(), HtsError> {
    set_once(slot, value, parameter)?;
    *mode_slot = mode;
    Ok(())
}

fn string_mode(parameter: &str, modifier: Option<&str>) -> Result<FhirStringSearchMode, HtsError> {
    match modifier {
        None => Ok(FhirStringSearchMode::Prefix),
        Some("contains") => Ok(FhirStringSearchMode::Contains),
        Some("exact") => Ok(FhirStringSearchMode::Exact),
        Some(modifier) => Err(unsupported_modifier(parameter, modifier)),
    }
}

fn reject_modifier(parameter: &str, modifier: Option<&str>) -> Result<(), HtsError> {
    match modifier {
        Some(modifier) => Err(unsupported_modifier(parameter, modifier)),
        None => Ok(()),
    }
}

fn unsupported_modifier(parameter: &str, modifier: &str) -> HtsError {
    HtsError::InvalidRequest(format!(
        "Unsupported modifier `:{modifier}` for search parameter `{parameter}`"
    ))
}

fn parse_u32(parameter: &str, value: &str) -> Result<u32, HtsError> {
    value.parse().map_err(|_| {
        HtsError::InvalidRequest(format!(
            "Search parameter `{parameter}` must be an unsigned integer"
        ))
    })
}

/// Default page size when `_count` is absent, matching the backends.
const DEFAULT_PAGE_SIZE: u32 = 20;

/// The largest page a search returns, as HFS caps it by default
/// (`HFS_MAX_PAGE_SIZE`). A larger `_count` is lowered to it, which FHIR
/// allows; the page links carry the lowered value. Without it a client could
/// ask for every stored resource, with its full JSON, in one response.
const MAX_PAGE_SIZE: u32 = 1000;

/// Rows requested from the backend before anything is known about their
/// size. Equal to the default page size, so a default search stays one query.
const FIRST_CHUNK: u32 = DEFAULT_PAGE_SIZE;

/// Bytes a resource occupies in `Bundle.entry` besides its own JSON:
/// `{"resource":` `}` and the separating comma.
const ENTRY_OVERHEAD_BYTES: usize = 14;

/// One page of search results.
struct SearchPage {
    resources: Vec<Value>,
    /// The page stopped before `_count` entries because the next resource
    /// did not fit the byte budget.
    ended_early: bool,
}

/// An `io::Write` sink that only counts the bytes written to it.
struct ByteCount(usize);

impl std::io::Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Bytes `resource` adds to a serialised searchset Bundle.
fn entry_bytes(resource: &Value) -> usize {
    let mut counter = ByteCount(0);
    match serde_json::to_writer(&mut counter, resource) {
        Ok(()) => counter.0.saturating_add(ENTRY_OVERHEAD_BYTES),
        Err(_) => usize::MAX,
    }
}

/// Fetch the page `query` addresses, keeping its entries within `max_bytes`.
///
/// The backend is asked for the page in chunks: the first of at most
/// [`FIRST_CHUNK`] rows, each later one sized from the average entry seen so
/// far and the budget that remains. A resource that would take the page over
/// `max_bytes` ends it, as does a remaining budget smaller than the average
/// entry. The first resource of a page is always kept, whatever its size, so
/// paging makes progress.
async fn fetch_page<SearchFut>(
    query: &ResourceSearchQuery,
    max_bytes: usize,
    search: impl Fn(ResourceSearchQuery) -> SearchFut,
) -> Result<SearchPage, HtsError>
where
    SearchFut: std::future::Future<Output = Result<Vec<Value>, HtsError>>,
{
    let wanted = query.count.unwrap_or(DEFAULT_PAGE_SIZE);
    let start = query.offset.unwrap_or(0);
    let mut page = SearchPage {
        resources: Vec::new(),
        ended_early: false,
    };
    let mut bytes = 0usize;
    let mut chunk = wanted.min(FIRST_CHUNK);

    loop {
        let fetched = u32::try_from(page.resources.len()).unwrap_or(u32::MAX);
        let mut chunk_query = query.clone();
        chunk_query.count = Some(chunk);
        chunk_query.offset = Some(start.saturating_add(fetched));
        let rows = search(chunk_query).await?;
        let returned = u32::try_from(rows.len()).unwrap_or(u32::MAX);

        for resource in rows {
            let size = entry_bytes(&resource);
            if !page.resources.is_empty() && bytes.saturating_add(size) > max_bytes {
                page.ended_early = true;
                return Ok(page);
            }
            bytes = bytes.saturating_add(size);
            page.resources.push(resource);
        }

        let fetched = u32::try_from(page.resources.len()).unwrap_or(u32::MAX);
        if returned < chunk || fetched >= wanted {
            return Ok(page);
        }

        let average = (bytes / page.resources.len().max(1)).max(1);
        let fits = max_bytes.saturating_sub(bytes) / average;
        if fits == 0 {
            page.ended_early = true;
            return Ok(page);
        }
        chunk = u32::try_from(fits)
            .unwrap_or(u32::MAX)
            .min(wanted - fetched);
    }
}

/// Where the search was addressed, used to build `Bundle.link` URLs.
struct SearchLinkBase {
    /// `scheme://host/path` when a `Host` header is present, else the path.
    url: String,
    /// The request's query parameters minus `_count` and `_offset`, which
    /// each link sets for its own page.
    params: Vec<(String, String)>,
}

impl SearchLinkBase {
    fn new(uri: &axum::http::Uri, headers: &HeaderMap, raw_query: Option<&str>) -> Self {
        let path = uri.path();
        let host = headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .filter(|host| !host.is_empty());
        let url = match host {
            Some(host) => {
                let scheme = headers
                    .get("x-forwarded-proto")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.split(',').next())
                    .map(str::trim)
                    .filter(|scheme| matches!(*scheme, "http" | "https"))
                    .unwrap_or("http");
                format!("{scheme}://{host}{path}")
            }
            None => path.to_string(),
        };
        let params = form_urlencoded::parse(raw_query.unwrap_or_default().as_bytes())
            .filter(|(key, _)| key != "_count" && key != "_offset")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        Self { url, params }
    }

    fn page_url(&self, count: u32, offset: u64) -> String {
        let mut query = form_urlencoded::Serializer::new(String::new());
        query.extend_pairs(&self.params);
        query.append_pair("_count", &count.to_string());
        query.append_pair("_offset", &offset.to_string());
        format!("{}?{}", self.url, query.finish())
    }
}

/// Build a FHIR `Bundle` of type `searchset`.
///
/// `total` is the number of matches across all pages. `page` is the
/// current page, or `None` for `_summary=count`, which omits `entry` and
/// paging links. The `next` link of a page that ended early starts right
/// after its last entry instead of `_count` further on.
fn build_searchset_bundle(
    query: &ResourceSearchQuery,
    links: &SearchLinkBase,
    total: u64,
    page: Option<SearchPage>,
) -> Value {
    let count = query.count.unwrap_or(DEFAULT_PAGE_SIZE);
    let offset = u64::from(query.offset.unwrap_or(0));

    let mut link = vec![json!({ "relation": "self", "url": links.page_url(count, offset) })];
    let mut bundle = json!({
        "resourceType": "Bundle",
        "type": "searchset",
        "total": total,
    });

    if let Some(page) = page {
        if count > 0 {
            let step = u64::from(count);
            if offset > 0 {
                let previous = offset.saturating_sub(step);
                link.push(
                    json!({ "relation": "previous", "url": links.page_url(count, previous) }),
                );
            }
            let advance = if page.ended_early {
                page.resources.len() as u64
            } else {
                step
            };
            if offset + advance < total {
                let next = links.page_url(count, offset + advance);
                link.push(json!({ "relation": "next", "url": next }));
            }
        }
        let entries: Vec<Value> = page
            .resources
            .into_iter()
            .map(|resource| json!({ "resource": resource }))
            .collect();
        bundle["entry"] = Value::Array(entries);
    }

    bundle["link"] = Value::Array(link);
    bundle
}

/// Run a parsed search: count the matches, then fetch the page unless the
/// client asked for `_summary=count`. The page's entries stay within
/// `max_page_bytes`; see [`fetch_page`].
async fn searchset_response<CountFut, SearchFut>(
    query: ResourceSearchQuery,
    links: SearchLinkBase,
    max_page_bytes: usize,
    count: impl FnOnce(ResourceSearchQuery) -> CountFut,
    search: impl Fn(ResourceSearchQuery) -> SearchFut,
) -> Response
where
    CountFut: std::future::Future<Output = Result<u64, HtsError>>,
    SearchFut: std::future::Future<Output = Result<Vec<Value>, HtsError>>,
{
    let total = match count(query.clone()).await {
        Ok(total) => total,
        Err(error) => return error.into_response(),
    };
    let page = if query.summary.as_deref() == Some("count") {
        None
    } else {
        match fetch_page(&query, max_page_bytes, search).await {
            Ok(page) => Some(page),
            Err(error) => return error.into_response(),
        }
    };
    let bundle = build_searchset_bundle(&query, &links, total, page);
    (StatusCode::OK, Json(bundle)).into_response()
}

/// `GET /CodeSystem?url=...&name=...&status=...&version=...&title=...`
///
/// Returns a `searchset` Bundle containing matching CodeSystem resources.
pub async fn search_code_systems<B>(
    State(state): State<AppState<B>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> impl IntoResponse
where
    B: TerminologyBackend + BundleImportBackend,
{
    let query = match parse_search_query(raw.as_deref()) {
        Ok(query) => query,
        Err(error) => return error.into_response(),
    };
    let links = SearchLinkBase::new(&uri, &headers, raw.as_deref());
    let backend = state.backend();
    let ctx = ctx();
    searchset_response(
        query,
        links,
        state.max_search_page_bytes,
        |query| CodeSystemOperations::count(backend, &ctx, query),
        |query| CodeSystemOperations::search(backend, &ctx, query),
    )
    .await
}

/// `GET /ValueSet?url=...&name=...&status=...&version=...&title=...`
///
/// Returns a `searchset` Bundle containing matching ValueSet resources.
pub async fn search_value_sets<B>(
    State(state): State<AppState<B>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> impl IntoResponse
where
    B: TerminologyBackend + BundleImportBackend,
{
    let query = match parse_search_query(raw.as_deref()) {
        Ok(query) => query,
        Err(error) => return error.into_response(),
    };
    let links = SearchLinkBase::new(&uri, &headers, raw.as_deref());
    let backend = state.backend();
    let ctx = ctx();
    searchset_response(
        query,
        links,
        state.max_search_page_bytes,
        |query| ValueSetOperations::count(backend, &ctx, query),
        |query| ValueSetOperations::search(backend, &ctx, query),
    )
    .await
}

/// `GET /ConceptMap?url=...&name=...&status=...&version=...&title=...`
///
/// Returns a `searchset` Bundle containing matching ConceptMap resources.
pub async fn search_concept_maps<B>(
    State(state): State<AppState<B>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> impl IntoResponse
where
    B: TerminologyBackend + BundleImportBackend,
{
    let query = match parse_search_query(raw.as_deref()) {
        Ok(query) => query,
        Err(error) => return error.into_response(),
    };
    let links = SearchLinkBase::new(&uri, &headers, raw.as_deref());
    let backend = state.backend();
    let ctx = ctx();
    searchset_response(
        query,
        links,
        state.max_search_page_bytes,
        |query| ConceptMapOperations::count(backend, &ctx, query),
        |query| ConceptMapOperations::search(backend, &ctx, query),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_links_are_absolute_when_host_is_known_and_keep_other_params() {
        let uri: axum::http::Uri = "/ValueSet?name=cafe&_count=5&_offset=5".parse().unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "hts.example.org".parse().unwrap());
        headers.insert("x-forwarded-proto", "https, http".parse().unwrap());

        let links = SearchLinkBase::new(&uri, &headers, uri.query());
        assert_eq!(
            links.page_url(5, 10),
            "https://hts.example.org/ValueSet?name=cafe&_count=5&_offset=10"
        );

        let relative = SearchLinkBase::new(&uri, &HeaderMap::new(), uri.query());
        assert_eq!(
            relative.page_url(5, 0),
            "/ValueSet?name=cafe&_count=5&_offset=0"
        );
    }

    #[test]
    fn bundle_total_is_independent_of_the_page() {
        let query = ResourceSearchQuery {
            count: Some(2),
            offset: Some(2),
            ..ResourceSearchQuery::default()
        };
        let links = SearchLinkBase::new(&"/CodeSystem".parse().unwrap(), &HeaderMap::new(), None);
        let page = SearchPage {
            resources: vec![json!({}), json!({})],
            ended_early: false,
        };
        let bundle = build_searchset_bundle(&query, &links, 7, Some(page));
        assert_eq!(bundle["total"], 7);
        assert_eq!(bundle["entry"].as_array().unwrap().len(), 2);
        let relations: Vec<_> = bundle["link"]
            .as_array()
            .unwrap()
            .iter()
            .map(|link| link["relation"].as_str().unwrap())
            .collect();
        assert_eq!(relations, ["self", "previous", "next"]);

        let count_only = build_searchset_bundle(&query, &links, 7, None);
        assert_eq!(count_only["total"], 7);
        assert!(count_only.get("entry").is_none());
        assert_eq!(count_only["link"].as_array().unwrap().len(), 1);
    }

    fn link_url(bundle: &Value, relation: &str) -> Option<String> {
        bundle["link"]
            .as_array()
            .unwrap()
            .iter()
            .find(|link| link["relation"] == relation)
            .map(|link| link["url"].as_str().unwrap().to_owned())
    }

    #[test]
    fn next_link_of_a_page_that_ended_early_follows_its_last_entry() {
        let query = ResourceSearchQuery {
            count: Some(5),
            offset: Some(10),
            ..ResourceSearchQuery::default()
        };
        let links = SearchLinkBase::new(&"/CodeSystem".parse().unwrap(), &HeaderMap::new(), None);

        let short = SearchPage {
            resources: vec![json!({}), json!({})],
            ended_early: true,
        };
        let bundle = build_searchset_bundle(&query, &links, 13, Some(short));
        assert_eq!(
            link_url(&bundle, "next").as_deref(),
            Some("/CodeSystem?_count=5&_offset=12")
        );

        let last = SearchPage {
            resources: vec![json!({}), json!({}), json!({})],
            ended_early: true,
        };
        let bundle = build_searchset_bundle(&query, &links, 13, Some(last));
        assert_eq!(link_url(&bundle, "next"), None);
    }

    #[test]
    fn entry_bytes_is_the_serialised_length_plus_the_entry_wrapper() {
        let resource = json!({ "resourceType": "CodeSystem", "id": "a" });
        let wrapped = serde_json::to_vec(&json!({ "resource": resource })).unwrap();
        assert_eq!(entry_bytes(&resource), wrapped.len() + 1);
    }

    /// A store of `sizes.len()` resources whose entries take `sizes[i]` bytes,
    /// recording the `(count, offset)` of every query it answers.
    struct FakeStore {
        resources: Vec<Value>,
        calls: std::sync::Mutex<Vec<(u32, u32)>>,
    }

    impl FakeStore {
        fn new(sizes: &[usize]) -> Self {
            let empty = entry_bytes(&json!({ "pad": "" }));
            let resources = sizes
                .iter()
                .map(|size| json!({ "pad": "x".repeat(size - empty) }))
                .collect();
            Self {
                resources,
                calls: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn search(&self, query: ResourceSearchQuery) -> Result<Vec<Value>, HtsError> {
            let count = query.count.unwrap();
            let offset = query.offset.unwrap();
            self.calls.lock().unwrap().push((count, offset));
            Ok(self
                .resources
                .iter()
                .skip(offset as usize)
                .take(count as usize)
                .cloned()
                .collect())
        }

        async fn page(&self, count: u32, offset: u32, max_bytes: usize) -> SearchPage {
            let query = ResourceSearchQuery {
                count: Some(count),
                offset: Some(offset),
                ..ResourceSearchQuery::default()
            };
            fetch_page(&query, max_bytes, |query| async move { self.search(query) })
                .await
                .unwrap()
        }

        fn calls(&self) -> Vec<(u32, u32)> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[tokio::test]
    async fn page_within_the_budget_is_one_query_and_complete() {
        let store = FakeStore::new(&[100; 30]);
        let page = store.page(10, 5, 1_000_000).await;
        assert_eq!(page.resources.len(), 10);
        assert!(!page.ended_early);
        assert_eq!(store.calls(), [(10, 5)]);
    }

    #[tokio::test]
    async fn page_ends_before_the_resource_that_would_exceed_the_budget() {
        let store = FakeStore::new(&[100; 30]);
        let page = store.page(10, 0, 350).await;
        assert_eq!(page.resources.len(), 3);
        assert!(page.ended_early);
        assert_eq!(page.resources, store.resources[..3]);
    }

    #[tokio::test]
    async fn first_resource_is_returned_even_when_it_alone_exceeds_the_budget() {
        let store = FakeStore::new(&[5_000, 100, 100]);
        let page = store.page(10, 0, 1_000).await;
        assert_eq!(page.resources.len(), 1);
        assert!(page.ended_early);

        let zero_budget = store.page(10, 1, 0).await;
        assert_eq!(zero_budget.resources.len(), 1);
        assert!(zero_budget.ended_early);
    }

    #[tokio::test]
    async fn large_page_is_fetched_in_chunks_sized_from_what_was_seen() {
        let store = FakeStore::new(&[100; 500]);
        let page = store.page(200, 0, 10_000).await;
        assert_eq!(page.resources.len(), 100);
        assert!(page.ended_early);
        assert_eq!(store.calls(), [(20, 0), (80, 20)]);

        let roomy = FakeStore::new(&[100; 500]);
        let page = roomy.page(200, 0, 1_000_000).await;
        assert_eq!(page.resources.len(), 200);
        assert!(!page.ended_early);
        assert_eq!(roomy.calls(), [(20, 0), (180, 20)]);
    }

    #[tokio::test]
    async fn page_stops_at_the_end_of_the_matches() {
        let store = FakeStore::new(&[100; 25]);
        let page = store.page(200, 0, 1_000_000).await;
        assert_eq!(page.resources.len(), 25);
        assert!(!page.ended_early);
        assert_eq!(store.calls(), [(20, 0), (180, 20)]);

        let empty = store.page(0, 0, 1_000_000).await;
        assert!(empty.resources.is_empty());
        assert!(!empty.ended_early);
    }
}
