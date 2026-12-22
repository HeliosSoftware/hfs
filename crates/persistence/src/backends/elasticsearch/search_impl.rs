//! SearchProvider, TextSearchProvider, IncludeProvider, and RevincludeProvider
//! implementations for the Elasticsearch backend.

use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use elasticsearch::SearchParts;
use serde_json::{Value, json};
use tokio::time::sleep;

use crate::core::ResourceStorage;
use crate::core::search::{
    IncludeProvider, RevincludeProvider, SearchProvider, SearchResult, TextSearchProvider,
};
use crate::error::{BackendError, StorageResult};
use crate::tenant::TenantContext;
use crate::types::{
    CursorDirection, CursorValue, IncludeDirective, Page, PageCursor, PageInfo, Pagination,
    SearchQuery, StoredResource,
};

use super::backend::ElasticsearchBackend;
use super::schema;
use super::search::fts;
use super::search::query_builder::{EsQueryBuilder, HIT_SOURCE_FIELDS, build_count_query};
use super::storage::{aggregation_buckets, send_aggregation_search};

fn internal_error(message: String) -> crate::error::StorageError {
    crate::error::StorageError::Backend(BackendError::Internal {
        backend_name: "elasticsearch".to_string(),
        message,
        source: None,
    })
}

/// The cluster could not be reached (connection refused, DNS, TLS, timeout).
///
/// This is deliberately distinct from [`internal_error`]: "I could not ask" is
/// not "the answer is no". Callers must never turn this into an empty result —
/// see the `SearchAttempt::Unreachable` docs.
///
/// `context` names the operation and is the only text the client sees, beside a
/// fixed "temporarily unavailable; retry" sentence. `detail` (the transport
/// error, which names the host, the index and the query string) goes to the log
/// and never into the client text (#2385).
fn unavailable_error(context: &str, detail: &dyn std::fmt::Display) -> crate::error::StorageError {
    crate::error::StorageError::Backend(crate::error::elasticsearch_unavailable(context, detail))
}

/// Rejects `_id` / `_lastUpdated` modifiers their dedicated query builders
/// cannot honour (#1092). Both are dispatched by name in
/// `build_parameter_clause`, bypassing the generic per-type `:not` handling,
/// so this must run before every path that can reach them. Elasticsearch has no `ConditionalStorage`/`ifNoneExist`
/// path of its own (conditional-create criteria are resolved against the
/// primary backend), so `search` and `search_count` below are the only
/// entry points.
///
/// Every one of those paths must also refuse a date value that is not a date
/// (#1293, #1295), so the shared date gate runs here too: an invalid value is
/// an error, never a query the builder has to make something of.
fn reject_unsupported_metadata_modifier(query: &SearchQuery) -> StorageResult<()> {
    crate::search::reject_unsupported_metadata_modifier(query)?;
    crate::search::validate_date_values(query)?;
    // And a number or quantity value that is not a number (#1319, #1340).
    crate::search::validate_numeric_values(query)?;
    // And a value that is empty, or has an empty alternative: `family=Zzz,`
    // is a prefix match on `""`, which is every family name (#1380).
    crate::search::validate_value_presence(query)?;
    // And a composite value with the wrong number of `$`-separated parts
    // (`code-value-quantity=8302-2`): the builder matched nothing, MongoDB
    // answered 400 (#1236). After the empty-value check, which owns an
    // empty alternative.
    crate::search::validate_composite_values(query)?;
    // And a uri or reference `:above` value whose parents, each looked up by
    // name, would be a list out of proportion to the request (#4000).
    crate::search::validate_uri_above_values(query)
}

/// Maximum retry attempts for transient ES search failures (in addition to the
/// initial attempt). Transient failures observed in CI: shard allocation
/// flapping during recovery/relocation, brief master-node hiccups.
pub(super) const MAX_SEARCH_RETRIES: u32 = 2;

/// Initial backoff before retrying a transient ES error. Doubled per attempt.
pub(super) const RETRY_BASE_DELAY_MS: u64 = 100;

/// The error type of a read that reached an index whose primary shard has no
/// started copy.
const NO_SHARD_AVAILABLE: &str = "no_shard_available_action_exception";

/// Retries for a read answered [`NO_SHARD_AVAILABLE`] (in addition to the
/// initial attempt), in place of [`MAX_SEARCH_RETRIES`] (#1402).
///
/// Unlike the other transient answers this one is *expected*: an index is in
/// the cluster state — so it is not an `index_not_found_exception`, which
/// reads as an empty set — from the moment its creation starts, and its
/// primary shard is started only some time later. The request that creates
/// the index waits for that; a read from anyone else (another request, the
/// composite's asynchronous sync worker indexing behind a write, another HFS
/// instance) does not, and gets a `503` for the whole window. The window is
/// ~100 ms on an idle single node and was seen to pass the general budget's
/// ~300 ms on a loaded one, so the first search after the first write of a
/// resource type failed.
///
/// With [`NO_SHARD_RETRY_MAX_DELAY_MS`] the waits are 100, 200, 400, 800 ms
/// and then four of 1 s: at most [`NO_SHARD_RETRY_BUDGET_MS`] of waiting
/// before the failure is reported. A shard that is genuinely lost (a red
/// index) therefore costs a read that long instead of ~300 ms; the answer is
/// an error either way.
const MAX_NO_SHARD_RETRIES: u32 = 8;

/// Cap on the doubling backoff between [`MAX_NO_SHARD_RETRIES`] attempts.
const NO_SHARD_RETRY_MAX_DELAY_MS: u64 = 1_000;

/// Total waiting the [`NO_SHARD_AVAILABLE`] schedule can add to one read.
#[cfg(test)]
const NO_SHARD_RETRY_BUDGET_MS: u64 = 5_500;

/// How a non-success Elasticsearch response is handled (#1294).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EsFailureClass {
    /// The cluster could not answer right now; the same request may succeed
    /// shortly. Retried with backoff.
    Retryable,
    /// Elasticsearch understood the request and rejected the query itself as
    /// malformed. The search value is the client's, so this is the client's
    /// error: never retried, surfaced as a search-parse error (REST 400).
    BadQuery,
    /// Any other rejection: never retried, surfaced as an internal error
    /// (REST 500). A `401`/`403` is a server misconfiguration, and a `400`
    /// about the request *structure* (`parsing_exception`, a JSON syntax
    /// error) is a defect in the query HFS built, not in what the client sent.
    Permanent,
}

/// Error types that mean the cluster is overloaded or still recovering,
/// whatever status they arrive under: a rejected thread-pool task and a tripped
/// circuit breaker are normally `429`, a shard with no started copy is a `503`
/// that has also been observed in CI under a `500`.
const RETRYABLE_ES_ERROR_TYPES: &[&str] = &[
    "es_rejected_execution_exception",
    "circuit_breaking_exception",
    NO_SHARD_AVAILABLE,
];

/// Error types under which Elasticsearch 7.17 reports a query *value* it could
/// not use, taken from real `400` responses: an unparseable date
/// (`parse_exception` caused by `illegal_argument_exception`), a non-numeric
/// number (`query_shard_exception` caused by `number_format_exception`),
/// malformed `:text-advanced` Lucene syntax or a bad regexp
/// (`query_shard_exception` caused by `parse_exception` /
/// `illegal_argument_exception`), a field value of the wrong JSON shape
/// (`x_content_parse_exception`), and a result window past
/// `index.max_result_window` (`illegal_argument_exception`). All of them
/// arrive wrapped in `search_phase_execution_exception` ("all shards failed"),
/// which says nothing by itself — hence the wrapper is absent from this list.
const BAD_QUERY_ES_ERROR_TYPES: &[&str] = &[
    "parse_exception",
    "x_content_parse_exception",
    "illegal_argument_exception",
    "number_format_exception",
    "query_shard_exception",
];

/// Collects every exception `type` named in an Elasticsearch error body: the
/// top-level error, its `root_cause` entries, the per-shard failure reasons
/// and the `caused_by` chains below each of them.
fn es_error_types(body: &str) -> Vec<String> {
    fn collect(value: &Value, types: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                if let Some(Value::String(t)) = map.get("type") {
                    types.push(t.clone());
                }
                map.values().for_each(|v| collect(v, types));
            }
            Value::Array(items) => items.iter().for_each(|v| collect(v, types)),
            _ => {}
        }
    }

    let mut types = Vec::new();
    if let Ok(parsed) = serde_json::from_str::<Value>(body) {
        if let Some(error) = parsed.get("error") {
            collect(error, &mut types);
        }
    }
    types
}

/// Decides how a non-success Elasticsearch response is handled, from its HTTP
/// status and error body alone.
///
/// - **Retryable:** `429`, `502`, `503`, `504`, and any status carrying one of
///   [`RETRYABLE_ES_ERROR_TYPES`].
/// - **`500` and other 5xx:** retried only when the body is a
///   `search_phase_execution_exception` — every shard failing under a 5xx is
///   what recovery and relocation look like. A bare `500` is how Elasticsearch
///   reports its own bugs (a `null_pointer_exception`, say); repeating the
///   request only repeats the failure, so it is permanent.
/// - **Every other 4xx is permanent.** Elasticsearch answers a 4xx
///   deterministically, so a retry cannot change the answer. It is a
///   [`EsFailureClass::BadQuery`] when the body names one of
///   [`BAD_QUERY_ES_ERROR_TYPES`].
///
/// A `search_phase_execution_exception` wrapper is deliberately not evidence of
/// anything by itself: it used to be matched as a substring and treated as
/// transient, which retried every malformed-query `400` (#1294).
pub(super) fn classify_es_failure(status: u16, body: &str) -> EsFailureClass {
    let types = es_error_types(body);
    let names_any = |wanted: &[&str]| types.iter().any(|t| wanted.contains(&t.as_str()));

    if matches!(status, 429 | 502 | 503 | 504) || names_any(RETRYABLE_ES_ERROR_TYPES) {
        EsFailureClass::Retryable
    } else if (400..500).contains(&status) {
        if names_any(BAD_QUERY_ES_ERROR_TYPES) {
            EsFailureClass::BadQuery
        } else {
            EsFailureClass::Permanent
        }
    } else if names_any(&["search_phase_execution_exception"]) {
        EsFailureClass::Retryable
    } else {
        EsFailureClass::Permanent
    }
}

/// Whether a non-success response says the index does not exist.
///
/// Read from the parsed error — a `404` whose error (or one of its root
/// causes) is an `index_not_found_exception` — not from a substring of the
/// body or from the bare status: a `404` from anything else on the way to the
/// cluster (a proxy, a wrong base path) is not a statement that the data set
/// is empty, and a query value that happens to contain the exception's name is
/// echoed back inside other errors. Substring matching on these bodies is what
/// #1294 was.
pub(super) fn is_index_not_found(status: u16, body: &str) -> bool {
    const INDEX_NOT_FOUND: &str = "index_not_found_exception";
    if status != 404 {
        return false;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let Some(error) = parsed.get("error") else {
        return false;
    };
    let is_not_found = |e: &Value| e.get("type").and_then(Value::as_str) == Some(INDEX_NOT_FOUND);
    is_not_found(error)
        || error
            .get("root_cause")
            .and_then(Value::as_array)
            .is_some_and(|causes| causes.iter().any(is_not_found))
}

/// The error for a query Elasticsearch rejected as malformed.
///
/// REST renders `QueryParseError` as a `400` with the message verbatim, so the
/// message is fixed text: the raw Elasticsearch body names indices, nodes and
/// index field paths. The full body goes to the server log instead.
fn bad_query_error(operation: &str, status: u16, body: &str) -> crate::error::StorageError {
    tracing::warn!(
        status,
        body,
        "Elasticsearch rejected the {operation} query as malformed"
    );
    crate::error::StorageError::Search(crate::error::SearchError::QueryParseError {
        message: bad_query_message(body).to_string(),
    })
}

/// The fixed text for a query Elasticsearch refused: a size limit it names
/// (`index.max_terms_count`, `index.max_result_window`) is reported as that
/// limit, since the client sent nothing malformed; anything else as a value
/// it could not use.
fn bad_query_message(body: &str) -> &'static str {
    if body.contains("Terms Query request has exceeded the allowed maximum") {
        "the search pins more ids than the search index accepts in one query \
         (index.max_terms_count); narrow the search"
    } else if body.contains("Result window is too large") {
        "the requested page lies past the search index's result window \
         (index.max_result_window); follow the Bundle's next link instead of an offset"
    } else {
        "the search index rejected a search value as malformed (for example an \
         unparseable date, number or :text-advanced expression)"
    }
}

/// Result of a single search attempt: either a parsed body, an empty
/// "index does not exist" sentinel, or a (possibly transient) failure.
enum SearchAttempt {
    Body(Value),
    EmptyIndex,
    /// The cluster was unreachable at the transport layer (connection refused,
    /// DNS failure, TLS failure, timeout) — we never got an answer at all.
    ///
    /// This is retried like a transient error (a rolling restart or a
    /// not-yet-ready cluster is a real, recoverable condition), but once the
    /// retries are exhausted it MUST surface as an error. It must never
    /// degrade into an empty result set: a search that reports "no matches"
    /// when it never reached the cluster is indistinguishable from a search
    /// that genuinely found nothing, and for a FHIR query ("does this patient
    /// have any allergies?") those two answers are not interchangeable.
    Unreachable(String),
    Transient {
        status: u16,
        body: String,
    },
    Permanent(crate::error::StorageError),
}

/// The read APIs that share one attempt/retry/classify path, so a count can
/// never again be handled more loosely than the search it belongs to (#1335),
/// nor a storage-side read more loosely than a search-side one (#1364).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadOp<'a> {
    /// `POST {index}/_search`.
    Search,
    /// `POST {index}/_count`.
    Count,
    /// `GET {index}/_doc/{doc_id}`; the request body is not sent.
    Get { doc_id: &'a str },
}

impl ReadOp<'_> {
    /// Lower-case name, as it appears in log lines.
    fn name(self) -> &'static str {
        match self {
            ReadOp::Search => "search",
            ReadOp::Count => "count",
            ReadOp::Get { .. } => "get",
        }
    }

    /// Capitalised name, as it starts an error message.
    fn title(self) -> &'static str {
        match self {
            ReadOp::Search => "Search",
            ReadOp::Count => "Count",
            ReadOp::Get { .. } => "Get",
        }
    }
}

/// Whether a `404` is Elasticsearch saying "this index exists and has no
/// document with that id": the get API answers exactly that with
/// `"found": false`. As with [`is_index_not_found`], the bare status proves
/// nothing — a proxy or a wrong base path answers `404` too, and "this resource
/// does not exist" is a claim only the cluster can make (#1364).
fn is_document_not_found(status: u16, body: &str) -> bool {
    status == 404
        && serde_json::from_str::<Value>(body)
            .is_ok_and(|parsed| parsed.get("found").and_then(Value::as_bool) == Some(false))
}

/// Sends a single ES search (or count, or get) request and classifies the
/// response.
async fn send_search_once(
    backend: &ElasticsearchBackend,
    op: ReadOp<'_>,
    index: &str,
    body: &Value,
) -> SearchAttempt {
    let response = match op {
        ReadOp::Search => {
            backend
                .client()
                .search(SearchParts::Index(&[index]))
                .body(body)
                .send()
                .await
        }
        ReadOp::Count => {
            backend
                .client()
                .count(elasticsearch::CountParts::Index(&[index]))
                .body(body)
                .send()
                .await
        }
        ReadOp::Get { doc_id } => {
            backend
                .client()
                .get(elasticsearch::GetParts::IndexId(index, doc_id))
                .send()
                .await
        }
    };

    let response = match response {
        Ok(r) => r,
        Err(e) => {
            // Transport-level failure: we never reached the cluster, so we do
            // not know whether the index exists or what it contains. Retry it
            // (see `SearchAttempt::Unreachable`), but never report it as an
            // empty index — that would silently turn "Elasticsearch is down"
            // into "this patient has no matching records".
            tracing::warn!(
                "ES {} request failed at the transport layer: {}",
                op.name(),
                e
            );
            return SearchAttempt::Unreachable(e.to_string());
        }
    };

    if response.status_code().is_success() {
        return match response.json::<Value>().await {
            Ok(v) => SearchAttempt::Body(v),
            Err(e) => SearchAttempt::Permanent(internal_error(format!(
                "Failed to parse {} response: {}",
                op.name(),
                e
            ))),
        };
    }

    let status = response.status_code().as_u16();
    let resp_body = response.text().await.unwrap_or_default();

    if is_index_not_found(status, &resp_body) {
        return SearchAttempt::EmptyIndex;
    }
    // For a get, a document missing from an existing index is the same answer
    // as a missing index: nothing is stored there.
    if matches!(op, ReadOp::Get { .. }) && is_document_not_found(status, &resp_body) {
        return SearchAttempt::EmptyIndex;
    }

    match classify_es_failure(status, &resp_body) {
        EsFailureClass::Retryable => SearchAttempt::Transient {
            status,
            body: resp_body,
        },
        EsFailureClass::BadQuery => {
            SearchAttempt::Permanent(bad_query_error(op.name(), status, &resp_body))
        }
        EsFailureClass::Permanent => SearchAttempt::Permanent(internal_error(format!(
            "{} failed (status {status}): {resp_body}",
            op.title()
        ))),
    }
}

/// A retryable failure carried across attempts so the last one can be reported.
enum RetryableFailure {
    /// Cluster never answered (transport failure).
    Unreachable(String),
    /// Cluster answered with a retryable status/body.
    Transient { status: u16, body: String },
}

impl RetryableFailure {
    /// How many times a read that failed this way is sent again, and how long
    /// to wait before resend number `attempt` (0-based): the general schedule,
    /// or the longer one for [`NO_SHARD_AVAILABLE`].
    fn retry_schedule(&self, attempt: u32) -> (u32, u64) {
        let delay_ms = RETRY_BASE_DELAY_MS << attempt.min(16);
        match self {
            RetryableFailure::Transient { body, .. }
                if es_error_types(body).iter().any(|t| t == NO_SHARD_AVAILABLE) =>
            {
                (
                    MAX_NO_SHARD_RETRIES,
                    delay_ms.min(NO_SHARD_RETRY_MAX_DELAY_MS),
                )
            }
            _ => (MAX_SEARCH_RETRIES, delay_ms),
        }
    }
}

/// The result of searching an index that does not exist.
///
/// Indices are created lazily on the first write of a resource type, so a type
/// that has never been stored has no index and Elasticsearch answers with
/// `index_not_found_exception`. That is a factual answer about the data — the
/// set is known to be empty — so the result carries `total = Some(0)`, exactly
/// as `search_count` reports `0` for the same 404. Leaving `total` unset made
/// the REST layer emit `"total": null` (invalid FHIR JSON) for a plain search
/// and fail closed on `_summary=count` (#990).
///
/// The `0` is reported only when the caller wants a total (`_total=accurate`
/// or `estimate`, which `_summary=count` implies); otherwise it is left out,
/// as every other backend does (#2283).
fn empty_index_result(wants_total: bool) -> SearchResult {
    let page_info = PageInfo {
        total: wants_total.then_some(0),
        ..PageInfo::end()
    };
    let result = SearchResult::new(Page::new(vec![], page_info));
    if wants_total {
        result.with_total(0)
    } else {
        result
    }
}

/// Turns a regular search body into an ids-only one: no `_source` (the id is
/// read from the `resource_id` sort tie-breaker, with `_id` as a fallback), no
/// total hit count, and no relevance scores, none of which the id consumers
/// read.
fn ids_only_body(mut body: Value) -> Value {
    body["_source"] = json!(false);
    body["track_total_hits"] = json!(false);
    if let Some(obj) = body.as_object_mut() {
        obj.remove("track_scores");
    }
    body
}

/// Reads a hit's resource id without its `_source`: the trailing sort value
/// (the query builder always appends `resource_id` as the tie-breaker), or the
/// document `_id` (`{resource_type}_{id}`) when the hit carries no sort.
fn hit_resource_id(hit: &Value, resource_type: &str) -> Option<String> {
    if let Some(id) = hit
        .get("sort")
        .and_then(Value::as_array)
        .and_then(|sort| sort.last())
        .and_then(Value::as_str)
    {
        return Some(id.to_string());
    }
    let doc_id = hit.get("_id").and_then(Value::as_str)?;
    let prefix = format!("{resource_type}_");
    Some(
        doc_id
            .strip_prefix(prefix.as_str())
            .unwrap_or(doc_id)
            .to_string(),
    )
}

/// Sends an ES search and retries on transient errors with exponential backoff.
///
/// Returns:
/// - `Ok(Some(value))` — successful response, parsed JSON body
/// - `Ok(None)` — index does not exist (caller returns [`empty_index_result`])
/// - `Err(...)` — non-transient failure, or retries exhausted
///
/// `Ok(None)` is returned ONLY for a genuine `index_not_found_exception`. An
/// unreachable cluster always yields `Err`, never `Ok(None)` — the caller turns
/// `Ok(None)` into an empty result set, and an empty result set is a factual
/// claim about the data that we are in no position to make when we never
/// reached the cluster.
async fn send_search_with_retry(
    backend: &ElasticsearchBackend,
    index: &str,
    body: Value,
) -> StorageResult<Option<Value>> {
    send_read_with_retry(backend, ReadOp::Search, index, body).await
}

/// [`send_search_with_retry`] for any read API; `search_count` is the
/// `ReadOp::Count` caller here, and the storage-side reads in `storage.rs`
/// (`count`, `read`, the `create_or_update` existence check, the
/// `ReindexSource` reads) go through it too (#1364). For `ReadOp::Get`,
/// `Ok(None)` also covers a document that is not in an existing index.
pub(super) async fn send_read_with_retry(
    backend: &ElasticsearchBackend,
    op: ReadOp<'_>,
    index: &str,
    body: Value,
) -> StorageResult<Option<Value>> {
    let mut attempt: u32 = 0;
    let (attempts, last_failure) = loop {
        let failure = match send_search_once(backend, op, index, &body).await {
            SearchAttempt::Body(v) => return Ok(Some(v)),
            SearchAttempt::EmptyIndex => return Ok(None),
            SearchAttempt::Permanent(e) => return Err(e),
            SearchAttempt::Unreachable(message) => RetryableFailure::Unreachable(message),
            SearchAttempt::Transient { status, body } => {
                RetryableFailure::Transient { status, body }
            }
        };

        // The budget is that of the failure just seen, so a read that meets
        // an unstarted shard and then some other transient answer stops as
        // soon as it is past the general budget.
        let (max_retries, delay_ms) = failure.retry_schedule(attempt);
        if attempt >= max_retries {
            break (attempt + 1, failure);
        }
        tracing::warn!(
            attempt = attempt + 1,
            max = max_retries + 1,
            delay_ms,
            index,
            "Retryable ES {} failure, retrying",
            op.name()
        );
        sleep(Duration::from_millis(delay_ms)).await;
        attempt += 1;
    };

    Err(match last_failure {
        RetryableFailure::Unreachable(message) => unavailable_error(
            &format!("{} failed after {attempts} attempts", op.title()),
            &message,
        ),
        RetryableFailure::Transient { status, body } => internal_error(format!(
            "{} failed after {attempts} attempts (status {status}): {body}",
            op.title()
        )),
    })
}

/// Converts an Elasticsearch hit's `sort` array into cursor values, dropping
/// the trailing tie-breaker (the resource id the query builder appends to
/// every sort for deterministic ordering). The remaining values are mapped
/// to the matching [`CursorValue`] variant so the cursor can be replayed
/// against a future search without re-deriving them from the stored
/// resource.
fn cursor_values_from_sort(sort_values: &[Value]) -> Vec<CursorValue> {
    sort_values
        .iter()
        .take(sort_values.len().saturating_sub(1))
        .map(|v| {
            if let Some(s) = v.as_str() {
                CursorValue::String(s.to_string())
            } else if let Some(n) = v.as_i64() {
                CursorValue::Number(n)
            } else if let Some(b) = v.as_bool() {
                CursorValue::Boolean(b)
            } else if v.is_null() {
                CursorValue::Null
            } else {
                CursorValue::String(v.to_string())
            }
        })
        .collect()
}

/// Builds an opaque page cursor pointing at the resource with `id`, or `None` if the hit
/// carried no `sort` values (e.g. the query had no explicit or default sort
/// applied to it). `direction` selects whether the cursor should be replayed
/// as `Next` (walk forward from this resource) or `Previous` (walk backward
/// from this resource).
fn page_cursor_for(
    id: &str,
    sort_values: Option<&Vec<Value>>,
    direction: CursorDirection,
) -> Option<String> {
    let values = cursor_values_from_sort(sort_values?);
    let cursor = match direction {
        CursorDirection::Next => PageCursor::new(values, id),
        CursorDirection::Previous => PageCursor::previous(values, id),
    };
    Some(cursor.encode())
}

/// Distinct reference values one `terms` partition is sized for. Well under
/// Elasticsearch's default `search.max_buckets` (65,536), which a single
/// answer must stay below.
const REFERENCE_VALUES_PER_PARTITION: u64 = 10_000;
/// Buckets one partition answer may carry; a partition fuller than this is
/// reported as truncated and the read repartitions finer.
const REFERENCE_PARTITION_BUCKET_LIMIT: u64 = 20_000;
/// Upper bound on partitions (about 100M distinct values at the sizing above).
const MAX_REFERENCE_PARTITIONS: u64 = 10_000;

/// The `aggs` chain every reference-value read shares: the nested reference
/// objects, narrowed to the named parameter, then `inner`.
fn reference_aggs(reference_param: &str, inner: Value) -> Value {
    json!({
        "refs": {
            "nested": { "path": "search_params.reference" },
            "aggs": {
                "by_name": {
                    "filter": { "term": { "search_params.reference.name": reference_param } },
                    "aggs": inner
                }
            }
        }
    })
}

/// Approximate count of distinct reference values of `reference_param` over
/// the documents matching `base_query`.
fn reference_cardinality_body(base_query: &Value, reference_param: &str) -> Value {
    json!({
        "size": 0,
        "track_total_hits": false,
        "query": base_query,
        "aggs": reference_aggs(reference_param, json!({
            "distinct": { "cardinality": {
                "field": "search_params.reference.reference",
                "precision_threshold": 40000
            } }
        }))
    })
}

/// One partition of the distinct reference values: `terms` with `include`
/// partitioning keeps each answer under `search.max_buckets` however many
/// distinct values the parameter has.
fn reference_values_body(
    base_query: &Value,
    reference_param: &str,
    partition: u64,
    num_partitions: u64,
) -> Value {
    json!({
        "size": 0,
        "track_total_hits": false,
        "query": base_query,
        "aggs": reference_aggs(reference_param, json!({
            "values": { "terms": {
                "field": "search_params.reference.reference",
                "size": REFERENCE_PARTITION_BUCKET_LIMIT,
                "include": { "partition": partition, "num_partitions": num_partitions }
            } }
        }))
    })
}

fn reference_cardinality(answer: &Value) -> StorageResult<u64> {
    answer
        .pointer("/aggregations/refs/by_name/distinct/value")
        .and_then(Value::as_f64)
        .map(|v| v as u64)
        .ok_or_else(|| {
            internal_error(format!(
                "Reference cardinality answer carries no value: {answer}"
            ))
        })
}

/// Partitions for an estimated `cardinality`, with 1.5x headroom for the
/// estimate's error.
fn reference_partitions(cardinality: u64) -> u64 {
    (cardinality.saturating_mul(3) / 2)
        .div_ceil(REFERENCE_VALUES_PER_PARTITION)
        .clamp(1, MAX_REFERENCE_PARTITIONS)
}

/// The values of one partition answer, and whether the partition overflowed
/// its bucket limit (`sum_other_doc_count > 0`), in which case the values are
/// incomplete.
fn reference_value_buckets(answer: &Value) -> StorageResult<(Vec<String>, bool)> {
    let buckets = aggregation_buckets(answer, "refs/by_name/values")?;
    let truncated = answer
        .pointer("/aggregations/refs/by_name/values/sum_other_doc_count")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        > 0;
    let values = buckets
        .iter()
        .filter_map(|bucket| {
            bucket
                .get("key")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    Ok((values, truncated))
}

#[async_trait]
impl SearchProvider for ElasticsearchBackend {
    /// Refreshes the tenant's index for each named type, so every document
    /// Elasticsearch has acknowledged is searchable now rather than after
    /// the next `refresh_interval` tick (#1047).
    ///
    /// Only when both `write_refresh` and `reindex_refresh` are `wait_for` or
    /// `true` is every acknowledged write searchable by the time it returned,
    /// so there is nothing to do. The bulk paths (the ingest sink, the
    /// deferred rebuild, `$reindex`) never inherit `write_refresh` (#1749), so
    /// with `reindex_refresh` unset a resource they indexed is not visible
    /// until the next refresh, and a conditional create must not miss it.
    /// A type whose index does not exist yet has had no writes to reveal.
    async fn ensure_writes_visible(
        &self,
        tenant: &TenantContext,
        resource_types: &[&str],
    ) -> StorageResult<()> {
        let writes_already_visible =
            self.write_refresh_param().is_some() && self.reindex_refresh_param().is_some();
        if writes_already_visible || resource_types.is_empty() {
            return Ok(());
        }
        let tenant_id = tenant.tenant_id().as_str();
        let mut indices: Vec<String> = resource_types
            .iter()
            .map(|resource_type| self.index_name(tenant_id, resource_type))
            .collect();
        indices.sort_unstable();
        indices.dedup();
        let index_refs: Vec<&str> = indices.iter().map(String::as_str).collect();

        let response = self
            .client()
            .indices()
            .refresh(elasticsearch::indices::IndicesRefreshParts::Index(
                &index_refs,
            ))
            .ignore_unavailable(true)
            .allow_no_indices(true)
            .send()
            .await
            .map_err(|e| {
                internal_error(format!(
                    "Failed to refresh indices [{}]: {}",
                    indices.join(", "),
                    e
                ))
            })?;
        if !response.status_code().is_success() {
            let status = response.status_code();
            let body = response.text().await.unwrap_or_default();
            return Err(internal_error(format!(
                "Refresh of indices [{}] failed with status {}: {}",
                indices.join(", "),
                status,
                body
            )));
        }
        Ok(())
    }

    async fn search_reference_values(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
        reference_param: &str,
    ) -> StorageResult<Option<Vec<String>>> {
        // Only the plain single-type filter the resolver builds; anything else
        // keeps the paged path (same shape SQLite accepts).
        if !query.sort.is_empty()
            || query.offset.is_some()
            || query.cursor.is_some()
            || query.contained != crate::types::ContainedMode::Off
            || !query.includes.is_empty()
            || query.total.is_some()
            || query.summary.is_some()
            || !query.elements.is_empty()
            || query.compartment.is_some()
            || !query.list.is_empty()
            || !query.reverse_chains.is_empty()
        {
            return Ok(None);
        }
        reject_unsupported_metadata_modifier(query)?;

        let tenant_id = tenant.tenant_id().as_str();
        let index = self.index_name(tenant_id, &query.resource_type);
        let mut es_query = EsQueryBuilder::new(tenant_id, &query.resource_type, index.clone())
            .with_max_result_window(self.config().max_result_window)
            .with_max_terms_count(self.config().max_terms_count)
            .build(query)?;
        let base_query = es_query.body["query"].take();

        // How many distinct values: sizes the partitions below.
        let body = reference_cardinality_body(&base_query, reference_param);
        let Some(answer) = send_aggregation_search(self, &index, body).await? else {
            return Ok(Some(Vec::new()));
        };
        let cardinality = reference_cardinality(&answer)?;

        let max_values = crate::search::chain_resolver::max_hop_ids();
        let mut partitions = reference_partitions(cardinality);
        'attempt: loop {
            let mut values = Vec::new();
            // `partitions` is only doubled right before `continue 'attempt`, which
            // rebuilds this range, so the bound is never stale mid-loop.
            #[allow(clippy::mut_range_bound)]
            for partition in 0..partitions {
                let body =
                    reference_values_body(&base_query, reference_param, partition, partitions);
                let Some(answer) = send_aggregation_search(self, &index, body).await? else {
                    return Ok(Some(Vec::new()));
                };
                let (page, truncated) = reference_value_buckets(&answer)?;
                if truncated {
                    // The cardinality estimate was low: a partition holds more
                    // values than one answer carries. Repartition finer rather
                    // than return a partial set.
                    if partitions >= MAX_REFERENCE_PARTITIONS {
                        return Err(internal_error(format!(
                            "Reference parameter {reference_param} has more distinct values \
                             than {MAX_REFERENCE_PARTITIONS} partitions can read"
                        )));
                    }
                    partitions = (partitions * 2).min(MAX_REFERENCE_PARTITIONS);
                    continue 'attempt;
                }
                values.extend(page);
                // The hop's ceiling, held partition by partition: the
                // cardinality above is an estimate, this count is not.
                if values.len() > max_values {
                    return Err(crate::search::chain_resolver::hop_too_large(
                        values.len(),
                        max_values,
                    ));
                }
            }
            return Ok(Some(values));
        }
    }

    async fn search(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<SearchResult> {
        reject_unsupported_metadata_modifier(query)?;

        // `_contained` search post-processes contained-doc hits into containers or
        // contained resources; standard search excludes contained docs via the
        // query builder's `must_not is_contained`. This is the only entry point
        // into that path, so the gate above is not repeated inside
        // `search_contained` itself.
        if query.contained != crate::types::ContainedMode::Off {
            return self.search_contained(tenant, query).await;
        }

        let tenant_id = tenant.tenant_id().as_str();
        let resource_type = &query.resource_type;
        let index = self.index_name(tenant_id, resource_type);

        // Build ES query
        let builder = EsQueryBuilder::new(tenant_id, resource_type, index.clone())
            .with_max_result_window(self.config().max_result_window)
            .with_max_terms_count(self.config().max_terms_count);
        let es_query = builder.build(query)?;
        let over_fetched = es_query.over_fetched;

        // Execute search (with retry on transient shard-availability errors)
        let mut body = match send_search_with_retry(self, &index, es_query.body).await? {
            Some(v) => v,
            None => return Ok(empty_index_result(query.wants_total())),
        };

        // Parse hits: moved out of the response, not copied — each hit carries
        // the full resource `content`.
        let hits = take_hits(&mut body);

        // `hits.total` is only tracked when `_total` asks for one.
        let total = if query.wants_total() {
            body.get("hits")
                .and_then(|h| h.get("total"))
                .and_then(|t| t.get("value"))
                .and_then(|v| v.as_u64())
        } else {
            None
        };

        let count = query.count.unwrap_or(20) as usize;

        let mut hits_with_sort: Vec<(StoredResource, Option<Vec<Value>>)> = Vec::new();
        let mut scores: HashMap<String, f64> = HashMap::new();

        for hit in hits {
            if let Some(ParsedHit {
                stored,
                score,
                sort_values,
            }) = parse_search_hit(hit, tenant)?
            {
                // Capture the relevance score for `Bundle.entry.search.score`.
                if let Some(score) = score {
                    scores.insert(stored.url(), score);
                }
                hits_with_sort.push((stored, sort_values));
            }
        }

        // A `Previous` cursor asks the query builder for the reversed sort order
        // (T1) plus one extra hit (`count + 1`), so `hits_with_sort` here arrives
        // in reverse result order and may be one item longer than the requested
        // page. That extra hit is the farthest one from the cursor — it belongs
        // to the page *before* the one we return, not to this page — so it must
        // be dropped with `truncate` before we `reverse()` back into normal
        // query order. See #1015.
        let backward = query
            .cursor
            .as_deref()
            .and_then(|c| PageCursor::decode(c).ok())
            .is_some_and(|c| c.direction() == CursorDirection::Previous);

        let page_info = if backward {
            let has_previous = if over_fetched {
                hits_with_sort.len() > count
            } else {
                hits_with_sort.len() >= count
            };
            if hits_with_sort.len() > count {
                hits_with_sort.truncate(count);
            }
            hits_with_sort.reverse();

            if hits_with_sort.is_empty() {
                PageInfo {
                    next_cursor: None,
                    previous_cursor: None,
                    total,
                    has_next: false,
                    has_previous: false,
                }
            } else {
                let next_cursor = hits_with_sort
                    .last()
                    .and_then(|(r, s)| page_cursor_for(r.id(), s.as_ref(), CursorDirection::Next));
                let previous_cursor = if has_previous {
                    hits_with_sort.first().and_then(|(r, s)| {
                        page_cursor_for(r.id(), s.as_ref(), CursorDirection::Previous)
                    })
                } else {
                    None
                };
                PageInfo {
                    next_cursor,
                    previous_cursor,
                    total,
                    has_next: true,
                    has_previous,
                }
            }
        } else {
            // Without the extra hit (window boundary) fall back to "page is full" — a possible phantom next beats losing a page.
            let has_next = if over_fetched {
                hits_with_sort.len() > count
            } else {
                hits_with_sort.len() >= count
            };
            if hits_with_sort.len() > count {
                hits_with_sort.truncate(count);
            }
            let has_previous = query.cursor.is_some() || query.offset.unwrap_or(0) > 0;
            let next_cursor = if has_next {
                hits_with_sort
                    .last()
                    .and_then(|(r, s)| page_cursor_for(r.id(), s.as_ref(), CursorDirection::Next))
            } else {
                None
            };
            let previous_cursor = if has_previous {
                hits_with_sort.first().and_then(|(r, s)| {
                    page_cursor_for(r.id(), s.as_ref(), CursorDirection::Previous)
                })
            } else {
                None
            };
            PageInfo {
                next_cursor,
                previous_cursor,
                total,
                has_next,
                has_previous,
            }
        };

        let resources: Vec<StoredResource> = hits_with_sort.into_iter().map(|(r, _)| r).collect();
        let page = Page::new(resources, page_info);
        let mut result = SearchResult::new(page);

        if !scores.is_empty() {
            result = result.with_scores(scores);
        }

        if let Some(t) = total {
            result = result.with_total(t);
        }

        Ok(result)
    }

    async fn search_ids(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<Page<String>> {
        // The resolver issues plain, unsorted single-type searches. Other query
        // shapes keep the full search path rather than duplicating its result
        // shaping here (same gate as the SQLite and PostgreSQL providers).
        let cursor = query
            .cursor
            .as_ref()
            .and_then(|value| PageCursor::decode(value).ok());
        if !query.sort.is_empty()
            || query.offset.is_some()
            || query.contained != crate::types::ContainedMode::Off
            || !query.includes.is_empty()
            || query.total.is_some()
            || query.summary.is_some()
            || !query.elements.is_empty()
            || query.compartment.is_some()
            || !query.list.is_empty()
            || !query.reverse_chains.is_empty()
            || (query.cursor.is_some() && cursor.is_none())
            || cursor
                .as_ref()
                .is_some_and(|value| value.direction() != CursorDirection::Next)
        {
            return Ok(self
                .search(tenant, query)
                .await?
                .resources
                .map(|resource| resource.id().to_string()));
        }

        reject_unsupported_metadata_modifier(query)?;

        let tenant_id = tenant.tenant_id().as_str();
        let resource_type = &query.resource_type;
        let index = self.index_name(tenant_id, resource_type);
        let es_query = EsQueryBuilder::new(tenant_id, resource_type, index.clone())
            .with_max_result_window(self.config().max_result_window)
            .with_max_terms_count(self.config().max_terms_count)
            .build(query)?;
        let over_fetched = es_query.over_fetched;

        let body = match send_search_with_retry(self, &index, ids_only_body(es_query.body)).await? {
            Some(v) => v,
            None => return Ok(Page::new(vec![], PageInfo::end())),
        };

        let count = query.count.unwrap_or(20) as usize;
        let mut hits: Vec<(String, Option<Vec<Value>>)> = body
            .get("hits")
            .and_then(|h| h.get("hits"))
            .and_then(Value::as_array)
            .map(|hits| {
                hits.iter()
                    .filter_map(|hit| {
                        let id = hit_resource_id(hit, resource_type)?;
                        let sort = hit.get("sort").and_then(Value::as_array).cloned();
                        Some((id, sort))
                    })
                    .collect()
            })
            .unwrap_or_default();

        // Without the extra hit (window boundary) fall back to "page is full",
        // exactly as `search` does.
        let has_next = if over_fetched {
            hits.len() > count
        } else {
            hits.len() >= count
        };
        hits.truncate(count);
        let has_previous = query.cursor.is_some();
        let next_cursor = if has_next {
            hits.last()
                .and_then(|(id, s)| page_cursor_for(id, s.as_ref(), CursorDirection::Next))
        } else {
            None
        };
        let previous_cursor = if has_previous {
            hits.first()
                .and_then(|(id, s)| page_cursor_for(id, s.as_ref(), CursorDirection::Previous))
        } else {
            None
        };
        let page_info = PageInfo {
            next_cursor,
            previous_cursor,
            total: None,
            has_next,
            has_previous,
        };
        Ok(Page::new(
            hits.into_iter().map(|(id, _)| id).collect(),
            page_info,
        ))
    }

    async fn search_count(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<u64> {
        reject_unsupported_metadata_modifier(query)?;

        // Under `_contained` the count is of what `search` returns (#1383): a
        // plain document count would count contained documents, not the
        // containers they stand for, and would misread `_id`.
        if query.contained != crate::types::ContainedMode::Off {
            return Ok(self.contained_keys(tenant, query).await?.len() as u64);
        }

        let tenant_id = tenant.tenant_id().as_str();
        let resource_type = &query.resource_type;
        let index = self.index_name(tenant_id, resource_type);

        let count_body = build_count_query(tenant_id, resource_type, query)?;

        // A count of 0 is a factual claim about the data. Only make it when the
        // cluster actually told us so (success), or when the index genuinely
        // does not exist yet (`index_not_found_exception`). Everything else goes
        // the way it does for `search` — retried when transient, then an error,
        // never "zero" (#1335): a failed count fails the whole search response
        // when `_total` was asked for.
        match send_read_with_retry(self, ReadOp::Count, &index, count_body).await? {
            None => Ok(0),
            Some(body) => body
                .get("count")
                .and_then(Value::as_u64)
                .ok_or_else(|| internal_error(format!("Count response carries no count: {body}"))),
        }
    }

    fn search_param_registry(
        &self,
        tenant: &crate::tenant::TenantContext,
    ) -> std::sync::Arc<parking_lot::RwLock<crate::search::SearchParameterRegistry>> {
        self.tenant_registries()
            .for_tenant(tenant.tenant_id().as_str())
    }

    fn supports_contained_search(&self) -> bool {
        true
    }

    fn modifiers_for_param_type(
        &self,
        param_type: crate::types::SearchParamType,
    ) -> Vec<&'static str> {
        Self::modifiers_for_type(param_type)
    }

    /// Every parameter except a `special` one the query builder builds no
    /// clause for, which `search` refuses with `400` rather than widen the
    /// result (#2510): `near`, and from R5 `contains`, `section-text` and
    /// `_filter`. `_text` and `_content` are evaluated, and the builder refuses
    /// a `special` parameter from the same list.
    fn serves_search_param(
        &self,
        _resource_type: &str,
        code: &str,
        param_type: crate::types::SearchParamType,
    ) -> bool {
        param_type != crate::types::SearchParamType::Special
            || super::search::query_builder::EVALUATED_SPECIAL_PARAMETERS.contains(&code)
    }
}

impl ElasticsearchBackend {
    /// Executes a `_contained=true|both` search. The query builder restricts the
    /// hit set (`is_contained=true` for `on`; no restriction for `both`);
    /// [`Self::contained_keys`] turns the hits into the result list — a
    /// contained-doc hit stands for its container (`_containedType=container`,
    /// default) or for the contained resource itself
    /// (`_containedType=contained`), a top-level hit (only present for `both`)
    /// for itself — and this materializes the `_offset`/`_count` window of it
    /// (no keyset cursor). `_total` and `search_count` are the length of that
    /// same list (#1383).
    ///
    /// `_sort` is applied, by the query itself, to each hit's own values — a
    /// contained document carries the contained resource's search values, so
    /// `_sort=date` orders by the *contained* resource's date, across the
    /// top-level and contained hits of `both` alike. A container stands where
    /// its first matching contained resource does. A contained resource has no
    /// `meta.lastUpdated` of its own: its document carries the container's, and
    /// that is what `_sort=_lastUpdated` reads. The SQL backends and MongoDB
    /// refuse `_sort` here instead (#1407).
    async fn search_contained(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<SearchResult> {
        let tenant_id = tenant.tenant_id().as_str();
        let index = self.index_name(tenant_id, &query.resource_type);

        let keys = self.contained_keys(tenant, query).await?;
        let total = query.wants_total().then_some(keys.len() as u64);
        let count = query.count.unwrap_or(100) as usize;
        let offset = query.offset.unwrap_or(0) as usize;
        let window: Vec<&ContainedKey> = keys.iter().skip(offset).take(count).collect();

        // Top-level and contained documents are returned from their own
        // `content`. Keep each materialization request within the index's
        // result window even when the caller asks for a larger page.
        let doc_ids: Vec<&str> = window
            .iter()
            .filter_map(|key| match key {
                ContainedKey::Document { doc_id, .. } => Some(doc_id.as_str()),
                ContainedKey::Container { .. } => None,
            })
            .collect();
        let mut sources: HashMap<String, Value> = HashMap::new();
        for ids in doc_ids.chunks(self.config().max_result_window as usize) {
            let body = contained_docs_body(tenant_id, &query.resource_type, ids);
            if let Some(found) = send_search_with_retry(self, &index, body).await? {
                for hit in found["hits"]["hits"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(source)) =
                        (hit.get("_id").and_then(Value::as_str), hit.get("_source"))
                    {
                        sources.insert(id.to_string(), source.clone());
                    }
                }
            }
        }

        let mut items: Vec<StoredResource> = Vec::new();
        for key in window {
            match key {
                ContainedKey::Container {
                    container_type,
                    container_id,
                } => {
                    if let Some(container) = self.read(tenant, container_type, container_id).await?
                    {
                        items.push(container);
                    }
                }
                ContainedKey::Document { doc_id, local_id } => {
                    let Some(source) = sources.get(doc_id) else {
                        continue;
                    };
                    let Some(stored) = parse_hit_to_stored_resource(source.clone(), tenant)? else {
                        continue;
                    };
                    match local_id {
                        // The contained doc's `content` IS the contained
                        // resource; return it under its local id.
                        Some(local_id) => items.push(StoredResource::from_storage(
                            stored.resource_type().to_string(),
                            local_id.to_string(),
                            stored.version_id().to_string(),
                            tenant.tenant_id().clone(),
                            stored.content().clone(),
                            stored.created_at(),
                            stored.last_modified(),
                            None,
                            stored.fhir_version(),
                        )),
                        None => items.push(stored),
                    }
                }
            }
        }

        let page = Page::new(items, PageInfo::end());
        let mut result = SearchResult::new(page);
        if let Some(t) = total
            && query.total != Some(crate::types::TotalMode::None)
        {
            result = result.with_total(t);
        }
        Ok(result)
    }

    /// The result list of a `_contained=true|both` search, unmaterialized and
    /// de-duplicated, in the query's sort order: every hit, reduced to the
    /// fields that identify what it stands for. Walks all matching hits in
    /// batches bounded by the index's `max_result_window`.
    async fn contained_keys(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<Vec<ContainedKey>> {
        use crate::types::ContainedReturn;

        reject_contained_out_of_band(query)?;

        let tenant_id = tenant.tenant_id().as_str();
        let resource_type = &query.resource_type;
        let index = self.index_name(tenant_id, resource_type);
        let batch_size = self.config().max_result_window as usize;
        if batch_size == 0 {
            return Err(internal_error(
                "_contained search requires a positive max_result_window".to_string(),
            ));
        }

        // `_id` names a contained resource by its local id. The standard
        // clause is a term on `resource_id`, which for a contained document is
        // the synthetic `<container id>#<local id>` and so never matched
        // (#1363). Take those parameters out and filter on the right field
        // per document kind instead.
        let (id_params, parameters): (Vec<_>, Vec<_>) =
            query.parameters.iter().cloned().partition(|p| {
                p.name == "_id"
                    && matches!(p.modifier, None | Some(crate::types::SearchModifier::Not))
            });
        let mut standard_query = query.clone();
        standard_query.parameters = parameters;

        let mut es_query = EsQueryBuilder::new(tenant_id, resource_type, index.clone())
            .with_max_terms_count(self.config().max_terms_count)
            .build(&standard_query)?;
        for param in &id_params {
            let ids: Vec<&str> = param.values.iter().map(|v| v.value.as_str()).collect();
            let matches_id = json!({ "bool": { "should": [
                { "bool": { "filter": [
                    { "term": { "is_contained": true } },
                    { "terms": { "contained_local_id": ids } },
                ]}},
                { "bool": {
                    "must_not": [{ "term": { "is_contained": true } }],
                    "filter": [{ "terms": { "resource_id": ids } }],
                }},
            ], "minimum_should_match": 1 }});
            let occur = if param.modifier.is_some() {
                "must_not"
            } else {
                "filter"
            };
            let clauses = &mut es_query.body["query"]["bool"][occur];
            match clauses.as_array_mut() {
                Some(existing) => existing.push(matches_id),
                None => *clauses = json!([matches_id]),
            }
        }
        if let Some(obj) = es_query.body.as_object_mut() {
            obj.insert("size".to_string(), json!(self.config().max_result_window));
            obj.insert(
                "_source".to_string(),
                json!([
                    "is_deleted",
                    "is_contained",
                    "resource_type",
                    "resource_id",
                    "container_type",
                    "container_id",
                    "contained_local_id",
                ]),
            );
            obj.remove("from");
            obj.remove("search_after");
        }

        let sort_width = es_query.body["sort"].as_array().map_or(0, Vec::len);
        if sort_width == 0 {
            return Err(internal_error(
                "_contained search query carries no sort order".to_string(),
            ));
        }
        let mut request = es_query.body;
        let mut previous_cursor: Option<Value> = None;
        let mut seen_cursors: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut keys: Vec<ContainedKey> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        loop {
            let Some(body) = send_search_with_retry(self, &index, request.clone()).await? else {
                if previous_cursor.is_some() {
                    return Err(internal_error(
                        "_contained search index disappeared during enumeration".to_string(),
                    ));
                }
                return Ok(Vec::new());
            };
            let hits = body
                .pointer("/hits/hits")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    internal_error("_contained search response carries no hits array".to_string())
                })?;
            if hits.len() > batch_size {
                return Err(internal_error(
                    "_contained search response exceeds the requested batch size".to_string(),
                ));
            }
            for hit in hits {
                let sort = hit.get("sort").and_then(Value::as_array).ok_or_else(|| {
                    internal_error("_contained search hit carries no sort values".to_string())
                })?;
                if sort.len() != sort_width
                    || sort.iter().any(Value::is_array)
                    || sort.iter().any(Value::is_object)
                {
                    return Err(internal_error(
                        "_contained search hit carries malformed sort values".to_string(),
                    ));
                }
                if seen_cursors.contains(&Value::Array(sort.clone()).to_string()) {
                    return Err(internal_error(
                        "_contained search cursor did not advance".to_string(),
                    ));
                }
                let (Some(doc_id), Some(source)) =
                    (hit.get("_id").and_then(Value::as_str), hit.get("_source"))
                else {
                    continue;
                };
                let text = |field: &str| source.get(field).and_then(Value::as_str);
                let flag =
                    |field: &str| source.get(field).and_then(Value::as_bool).unwrap_or(false);
                if flag("is_deleted") {
                    continue;
                }

                if !flag("is_contained") {
                    // Top-level hit (only in `both` mode) — stands for itself.
                    let (Some(rtype), Some(rid)) = (text("resource_type"), text("resource_id"))
                    else {
                        continue;
                    };
                    if seen.insert(format!("{rtype}/{rid}")) {
                        keys.push(ContainedKey::Document {
                            doc_id: doc_id.to_string(),
                            local_id: None,
                        });
                    }
                    continue;
                }

                let (Some(container_type), Some(container_id)) =
                    (text("container_type"), text("container_id"))
                else {
                    continue;
                };
                match query.contained_return {
                    ContainedReturn::Container => {
                        if seen.insert(format!("{container_type}/{container_id}")) {
                            keys.push(ContainedKey::Container {
                                container_type: container_type.to_string(),
                                container_id: container_id.to_string(),
                            });
                        }
                    }
                    ContainedReturn::Contained => {
                        let Some(local_id) = text("contained_local_id").or(text("resource_id"))
                        else {
                            continue;
                        };
                        if seen.insert(format!("{container_type}/{container_id}#{local_id}")) {
                            keys.push(ContainedKey::Document {
                                doc_id: doc_id.to_string(),
                                local_id: Some(local_id.to_string()),
                            });
                        }
                    }
                }
            }
            if hits.len() < batch_size {
                break;
            }
            let cursor = hits
                .last()
                .and_then(|hit| hit.get("sort"))
                .cloned()
                .ok_or_else(|| {
                    internal_error("_contained search last hit carries no sort values".to_string())
                })?;
            if !seen_cursors.insert(cursor.to_string()) {
                return Err(internal_error(
                    "_contained search cursor repeated".to_string(),
                ));
            }
            request["search_after"] = cursor.clone();
            previous_cursor = Some(cursor);
        }
        Ok(keys)
    }
}

/// One entry of a `_contained` result list.
enum ContainedKey {
    /// A container, read from storage when its page is materialized.
    Container {
        container_type: String,
        container_id: String,
    },
    /// A document returned from its own `content`: a top-level resource
    /// (`local_id` is `None`) or a contained one, under its local id.
    Document {
        doc_id: String,
        local_id: Option<String>,
    },
}

/// Refuses the `_contained=true|both` constraints that select *top-level*
/// resources — `_has`, `_list`, chained parameters — which a contained
/// resource never is: nothing outside its container can reference it (#1383).
/// They used to be dropped here (`_has`, `_list`) or to match nothing (chains).
fn reject_contained_out_of_band(query: &SearchQuery) -> StorageResult<()> {
    let refused = if !query.reverse_chains.is_empty() {
        Some("_has")
    } else if !query.list.is_empty() {
        Some("_list")
    } else {
        query
            .parameters
            .iter()
            .find(|p| !p.chain.is_empty())
            .map(|p| p.name.as_str())
    };
    match refused {
        Some(name) => Err(crate::error::StorageError::Search(
            crate::error::SearchError::QueryParseError {
                message: format!(
                    "'{name}' cannot be combined with _contained=true or both: it selects \
                     top-level resources, which a contained resource is not"
                ),
            },
        )),
        None => Ok(()),
    }
}

#[async_trait]
impl TextSearchProvider for ElasticsearchBackend {
    async fn search_text(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        text: &str,
        pagination: &Pagination,
    ) -> StorageResult<SearchResult> {
        let tenant_id = tenant.tenant_id().as_str();
        let index = self.index_name(tenant_id, resource_type);

        schema::ensure_index(self, tenant_id, resource_type).await?;

        let body = text_search_body(
            tenant_id,
            resource_type,
            fts::build_narrative_query(text),
            pagination.count,
        );

        execute_text_search(self, &index, body, tenant).await
    }

    async fn search_content(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        content: &str,
        pagination: &Pagination,
    ) -> StorageResult<SearchResult> {
        let tenant_id = tenant.tenant_id().as_str();
        let index = self.index_name(tenant_id, resource_type);

        schema::ensure_index(self, tenant_id, resource_type).await?;

        let body = text_search_body(
            tenant_id,
            resource_type,
            fts::build_content_query(content),
            pagination.count,
        );

        execute_text_search(self, &index, body, tenant).await
    }
}

/// Builds the body of a `_text` / `_content` search: relevance order, live
/// documents of the tenant and resource type only, and only the hit fields the
/// parser reads.
fn text_search_body(
    tenant_id: &str,
    resource_type: &str,
    must: Value,
    count: impl Into<Value>,
) -> Value {
    json!({
        "query": {
            "bool": {
                "must": [must],
                "filter": [
                    { "term": { "tenant_id": tenant_id } },
                    { "term": { "resource_type": resource_type } },
                    { "term": { "is_deleted": false } }
                ]
            }
        },
        "size": count.into(),
        "track_total_hits": true,
        "_source": HIT_SOURCE_FIELDS,
        "sort": [
            { "_score": { "order": "desc" } },
            { "resource_id": { "order": "asc" } }
        ]
    })
}

/// Builds the body that fetches contained-search documents by `_id`, returning
/// only the hit fields the parser reads. The documents are those of the tenant
/// and resource type, whatever index the `_id`s are looked up in.
fn contained_docs_body(tenant_id: &str, resource_type: &str, ids: &[&str]) -> Value {
    json!({
        "query": {
            "bool": {
                "filter": [
                    { "ids": { "values": ids } },
                    { "term": { "tenant_id": tenant_id } },
                    { "term": { "resource_type": resource_type } }
                ]
            }
        },
        "size": ids.len(),
        "_source": HIT_SOURCE_FIELDS,
    })
}

/// Executes a text search query and returns the results.
async fn execute_text_search(
    backend: &ElasticsearchBackend,
    index: &str,
    body: Value,
    tenant: &TenantContext,
) -> StorageResult<SearchResult> {
    let mut body = match send_search_with_retry(backend, index, body).await? {
        Some(v) => v,
        // Text search has no `_total` and always tracks hits.
        None => return Ok(empty_index_result(true)),
    };

    let hits = take_hits(&mut body);

    let total = body
        .get("hits")
        .and_then(|h| h.get("total"))
        .and_then(|t| t.get("value"))
        .and_then(|v| v.as_u64());

    let mut resources = Vec::new();
    for mut hit in hits {
        if let Some(source) = hit.get_mut("_source").map(Value::take) {
            if let Some(stored) = parse_hit_to_stored_resource(source, tenant)? {
                resources.push(stored);
            }
        }
    }

    let page = Page::new(resources, PageInfo::end());
    let mut result = SearchResult::new(page);
    if let Some(t) = total {
        result = result.with_total(t);
    }
    Ok(result)
}

#[async_trait]
impl IncludeProvider for ElasticsearchBackend {
    /// Delegates to the shared, registry-driven resolver so `_include` (and
    /// `:iterate`) follows the same search-parameter definitions (with FHIRPath
    /// expression evaluation) used to build the index, instead of a
    /// backend-specific reference extractor that could disagree with it.
    async fn resolve_includes(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
        includes: &[IncludeDirective],
    ) -> StorageResult<Vec<StoredResource>> {
        crate::core::resolve_includes_iterative(self, tenant, resources, includes).await
    }
}

#[async_trait]
impl RevincludeProvider for ElasticsearchBackend {
    async fn resolve_revincludes(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
        revincludes: &[IncludeDirective],
    ) -> StorageResult<Vec<StoredResource>> {
        let mut result = Vec::new();

        for directive in revincludes {
            let source_type = &directive.source_type;
            if source_type.is_empty() {
                continue;
            }

            for resource in resources {
                let reference_value = format!("{}/{}", resource.resource_type(), resource.id());

                // Search for resources of source_type that reference this resource
                let query =
                    SearchQuery::new(source_type).with_parameter(crate::types::SearchParameter {
                        name: directive.search_param.clone(),
                        param_type: crate::types::SearchParamType::Reference,
                        modifier: None,
                        values: vec![crate::types::SearchValue::eq(&reference_value)],
                        chain: vec![],
                        components: vec![],
                    });

                let search_result = self.search(tenant, &query).await?;

                for stored in search_result.resources.items {
                    if !result.iter().any(|r: &StoredResource| {
                        r.resource_type() == stored.resource_type() && r.id() == stored.id()
                    }) {
                        result.push(stored);
                    }
                }
            }
        }

        Ok(result)
    }
}

/// Moves the `hits.hits` array out of an ES search response, leaving `null`
/// in its place, so the hits (each carrying a full `_source.content`) are not
/// deep-copied. A missing or non-array value yields no hits, as before.
fn take_hits(body: &mut Value) -> Vec<Value> {
    match body
        .get_mut("hits")
        .and_then(|h| h.get_mut("hits"))
        .map(Value::take)
    {
        Some(Value::Array(hits)) => hits,
        _ => Vec::new(),
    }
}

/// One search hit parsed by [`parse_search_hit`].
#[derive(Debug)]
struct ParsedHit {
    stored: StoredResource,
    /// `_score`; `None` when ES returns null (a field sort overrides
    /// relevance scoring) or omits it.
    score: Option<f64>,
    /// The hit's `sort` array, for the page cursor.
    sort_values: Option<Vec<Value>>,
}

/// Parses one entry of `hits.hits`, moving `_source` and `sort` out of the
/// owned hit. Returns `None` for a non-object hit, a hit without `_source`,
/// a deleted resource, or a `_source` the parser rejects.
fn parse_search_hit(hit: Value, tenant: &TenantContext) -> StorageResult<Option<ParsedHit>> {
    let Value::Object(mut hit) = hit else {
        return Ok(None);
    };
    let Some(source) = hit.remove("_source") else {
        return Ok(None);
    };

    // Skip deleted
    if source
        .get("is_deleted")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Ok(None);
    }

    let Some(stored) = parse_hit_to_stored_resource(source, tenant)? else {
        return Ok(None);
    };
    let score = hit.get("_score").and_then(|s| s.as_f64());
    let sort_values = match hit.remove("sort") {
        Some(Value::Array(values)) => Some(values),
        _ => None,
    };
    Ok(Some(ParsedHit {
        stored,
        score,
        sort_values,
    }))
}

/// Parses an ES hit's `_source` into a `StoredResource`, moving `content`
/// out of the owned `_source` instead of copying it.
fn parse_hit_to_stored_resource(
    mut source: Value,
    tenant: &TenantContext,
) -> StorageResult<Option<StoredResource>> {
    let content = source
        .get_mut("content")
        .map(Value::take)
        .unwrap_or_else(|| json!({}));

    let resource_type = match source.get("resource_type").and_then(|v| v.as_str()) {
        Some(rt) => rt,
        None => return Ok(None),
    };

    let resource_id = match source.get("resource_id").and_then(|v| v.as_str()) {
        Some(id) => id,
        None => return Ok(None),
    };

    let version_id = source
        .get("version_id")
        .and_then(|v| v.as_str())
        .unwrap_or("1");

    let fhir_version_str = source
        .get("fhir_version")
        .and_then(|v| v.as_str())
        .unwrap_or("4.0");
    let fhir_version = helios_fhir::FhirVersion::from_mime_param(fhir_version_str)
        .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

    let last_updated = source
        .get("last_updated")
        .and_then(|v| v.as_str())
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .unwrap_or_else(chrono::Utc::now);

    Ok(Some(StoredResource::from_storage(
        resource_type,
        resource_id,
        version_id,
        tenant.tenant_id().clone(),
        content,
        last_updated,
        last_updated,
        None,
        fhir_version,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_search_body_requests_only_parser_fields() {
        let body = text_search_body("acme", "Patient", json!({ "match_all": {} }), 20u32);
        assert_eq!(body["_source"], json!(HIT_SOURCE_FIELDS));
        assert_eq!(body["size"], json!(20));
        assert_eq!(body["track_total_hits"], json!(true));
    }

    #[test]
    fn text_search_body_filters_on_tenant_and_resource_type() {
        let body = text_search_body("acme", "Patient", json!({ "match_all": {} }), 20u32);
        assert_eq!(
            body["query"]["bool"]["filter"],
            json!([
                { "term": { "tenant_id": "acme" } },
                { "term": { "resource_type": "Patient" } },
                { "term": { "is_deleted": false } }
            ])
        );
    }

    #[test]
    fn contained_docs_body_requests_only_parser_fields() {
        let body = contained_docs_body("acme", "Patient", &["a", "b"]);
        assert_eq!(body["_source"], json!(HIT_SOURCE_FIELDS));
        assert_eq!(body["size"], json!(2));
        assert_eq!(
            body["query"]["bool"]["filter"],
            json!([
                { "ids": { "values": ["a", "b"] } },
                { "term": { "tenant_id": "acme" } },
                { "term": { "resource_type": "Patient" } }
            ])
        );
    }

    /// A hit trimmed to `HIT_SOURCE_FIELDS` must parse exactly like the full
    /// document, in both result parsers.
    #[test]
    fn trimmed_source_parses_like_the_full_document() {
        use crate::tenant::{TenantContext, TenantId, TenantPermissions};

        let full = json!({
            "tenant_id": "acme",
            "resource_type": "Patient",
            "resource_id": "p1",
            "version_id": "3",
            "fhir_version": "4.0",
            "last_updated": "2024-05-01T10:00:00Z",
            "is_deleted": false,
            "content": { "resourceType": "Patient", "id": "p1" },
            "content_text": "p1 text",
            "narrative_text": "narrative",
            "search_params": { "string": [{ "name": "family", "value": "x" }] },
        });
        let mut trimmed = serde_json::Map::new();
        for f in HIT_SOURCE_FIELDS {
            trimmed.insert((*f).to_string(), full[*f].clone());
        }
        let trimmed = Value::Object(trimmed);
        let tenant = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        let view = |r: &StoredResource| {
            (
                r.url(),
                r.version_id().to_string(),
                r.content().clone(),
                r.last_modified(),
                format!("{:?}", r.fhir_version()),
            )
        };

        let a = parse_hit_to_stored_resource(full.clone(), &tenant)
            .unwrap()
            .unwrap();
        let b = parse_hit_to_stored_resource(trimmed.clone(), &tenant)
            .unwrap()
            .unwrap();
        assert_eq!(view(&a), view(&b));

        let c = super::super::storage::parse_stored_resource(&full, &tenant)
            .unwrap()
            .unwrap();
        let d = super::super::storage::parse_stored_resource(&trimmed, &tenant)
            .unwrap()
            .unwrap();
        assert_eq!(view(&c), view(&d));
        assert_eq!(view(&a), view(&c));
    }

    /// `take_hits` moves the hit array out and leaves the rest of the
    /// response (`hits.total`) readable; odd shapes yield no hits.
    #[test]
    fn take_hits_moves_the_array_and_keeps_the_total() {
        let mut body = json!({
            "hits": {
                "total": { "value": 7 },
                "hits": [{ "_id": "a", "sort": [1, "a"] }, { "_id": "b" }],
            }
        });
        let hits = take_hits(&mut body);
        assert_eq!(
            hits,
            vec![
                json!({ "_id": "a", "sort": [1, "a"] }),
                json!({ "_id": "b" })
            ]
        );
        assert_eq!(body["hits"]["total"]["value"], json!(7));
        assert!(take_hits(&mut json!({})).is_empty());
        assert!(take_hits(&mut json!({ "hits": { "hits": {} } })).is_empty());
    }

    /// Shapes of `hits` / `hits.hits` that carry no hit array yield no hits
    /// and leave the rest of the response alone.
    #[test]
    fn take_hits_odd_shapes_yield_no_hits() {
        let mut null_hits = json!({ "hits": { "total": { "value": 0 }, "hits": null } });
        assert!(take_hits(&mut null_hits).is_empty());
        assert_eq!(null_hits["hits"]["total"]["value"], json!(0));

        let mut scalar_hits = json!({ "hits": 3 });
        assert!(take_hits(&mut scalar_hits).is_empty());
        assert_eq!(scalar_hits, json!({ "hits": 3 }));

        let mut array_hits = json!({ "hits": [{ "_source": {} }] });
        assert!(take_hits(&mut array_hits).is_empty());
        assert_eq!(array_hits, json!({ "hits": [{ "_source": {} }] }));

        let mut no_hits = json!({ "took": 1 });
        assert!(take_hits(&mut no_hits).is_empty());
        assert_eq!(no_hits, json!({ "took": 1 }));
    }

    fn acme() -> TenantContext {
        use crate::tenant::{TenantId, TenantPermissions};
        TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access())
    }

    fn patient_source(id: &str) -> Value {
        json!({
            "resource_type": "Patient",
            "resource_id": id,
            "version_id": "2",
            "fhir_version": "4.0",
            "last_updated": "2024-05-01T10:00:00Z",
            "content": { "resourceType": "Patient", "id": id },
        })
    }

    /// `content` absent becomes `{}`; `content: null` stays `null`.
    #[test]
    fn parse_hit_content_absent_is_empty_object_and_null_stays_null() {
        let tenant = acme();

        let mut absent = patient_source("p1");
        absent.as_object_mut().unwrap().remove("content");
        let r = parse_hit_to_stored_resource(absent, &tenant)
            .unwrap()
            .unwrap();
        assert_eq!(r.content(), &json!({}));

        let mut null = patient_source("p2");
        null["content"] = Value::Null;
        let r = parse_hit_to_stored_resource(null, &tenant)
            .unwrap()
            .unwrap();
        assert_eq!(r.content(), &Value::Null);
        assert_eq!(r.url(), "Patient/p2");
    }

    /// A `_source` without `resource_type` (or `resource_id`) is not a
    /// resource.
    #[test]
    fn parse_hit_without_resource_type_or_id_is_none() {
        let tenant = acme();

        let mut no_type = patient_source("p1");
        no_type.as_object_mut().unwrap().remove("resource_type");
        assert!(
            parse_hit_to_stored_resource(no_type, &tenant)
                .unwrap()
                .is_none()
        );

        let mut no_id = patient_source("p1");
        no_id.as_object_mut().unwrap().remove("resource_id");
        assert!(
            parse_hit_to_stored_resource(no_id, &tenant)
                .unwrap()
                .is_none()
        );
    }

    /// `_score` and `sort` survive `_source` being moved out of the hit.
    #[test]
    fn parse_search_hit_keeps_score_and_sort() {
        let tenant = acme();
        let hit = json!({
            "_id": "acme_Patient_p1",
            "_score": 1.5,
            "_source": patient_source("p1"),
            "sort": [1714557600000_i64, "Patient/p1"],
        });
        let parsed = parse_search_hit(hit, &tenant).unwrap().unwrap();
        assert_eq!(parsed.stored.url(), "Patient/p1");
        assert_eq!(parsed.stored.version_id(), "2");
        assert_eq!(
            parsed.stored.content(),
            &json!({ "resourceType": "Patient", "id": "p1" })
        );
        assert_eq!(parsed.score, Some(1.5));
        assert_eq!(
            parsed.sort_values,
            Some(vec![json!(1714557600000_i64), json!("Patient/p1")])
        );
    }

    /// A null `_score` (field sort) and a missing or non-array `sort` give
    /// `None`, not an error.
    #[test]
    fn parse_search_hit_null_score_and_non_array_sort_are_none() {
        let tenant = acme();
        let hit = json!({ "_score": null, "_source": patient_source("p1") });
        let parsed = parse_search_hit(hit, &tenant).unwrap().unwrap();
        assert_eq!(parsed.score, None);
        assert_eq!(parsed.sort_values, None);

        let hit = json!({ "_source": patient_source("p1"), "sort": "x" });
        let parsed = parse_search_hit(hit, &tenant).unwrap().unwrap();
        assert_eq!(parsed.score, None);
        assert_eq!(parsed.sort_values, None);
    }

    /// Non-object hits, hits without `_source`, deleted resources and
    /// unparseable `_source` are skipped.
    #[test]
    fn parse_search_hit_skips_unusable_hits() {
        let tenant = acme();
        for hit in [
            json!(null),
            json!("hit"),
            json!(7),
            json!([{ "_source": patient_source("p1") }]),
            json!({ "_id": "x", "_score": 1.0, "sort": [1] }),
            json!({ "_source": null }),
            json!({ "_source": { "resource_id": "p1" } }),
        ] {
            assert!(
                parse_search_hit(hit.clone(), &tenant).unwrap().is_none(),
                "{hit} should be skipped"
            );
        }

        let mut deleted = patient_source("p1");
        deleted["is_deleted"] = json!(true);
        assert!(
            parse_search_hit(json!({ "_source": deleted }), &tenant)
                .unwrap()
                .is_none()
        );

        let mut not_deleted = patient_source("p1");
        not_deleted["is_deleted"] = json!(false);
        assert!(
            parse_search_hit(json!({ "_source": not_deleted }), &tenant)
                .unwrap()
                .is_some()
        );
    }

    use crate::error::{SearchError, StorageError};
    use crate::types::{
        CompositeSearchComponent, SearchParamType, SearchParameter, SearchQuery, SearchValue,
    };

    fn q(v: &str) -> SearchQuery {
        SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: "code-value-quantity".to_string(),
            param_type: SearchParamType::Composite,
            values: vec![SearchValue::eq(v)],
            components: vec![
                CompositeSearchComponent {
                    param_type: SearchParamType::Token,
                    param_name: "code".to_string(),
                },
                CompositeSearchComponent {
                    param_type: SearchParamType::Quantity,
                    param_name: "value-quantity".to_string(),
                },
            ],
            ..Default::default()
        })
    }

    #[test]
    fn a_composite_value_with_the_wrong_number_of_parts_is_refused() {
        let err = reject_unsupported_metadata_modifier(&q("8302-2"))
            .expect_err("one part for two components");
        let StorageError::Search(SearchError::InvalidComposite { message }) = err else {
            panic!("expected InvalidComposite, got {err:?}");
        };
        assert!(message.contains("has 1 component(s)"), "{message}");
        assert!(message.contains("expects 2"), "{message}");

        assert!(reject_unsupported_metadata_modifier(&q("8302-2$gt150")).is_ok());
    }

    /// #4000: every parent of an `:above` value is one term of the query.
    #[test]
    fn an_above_value_past_the_parent_limit_is_refused() {
        let above = |count| {
            SearchQuery::new("ValueSet").with_parameter(SearchParameter {
                name: "url".to_string(),
                param_type: SearchParamType::Uri,
                modifier: Some(crate::types::SearchModifier::Above),
                values: vec![SearchValue::eq(format!(
                    "http://example.org{}",
                    "/a".repeat(count)
                ))],
                ..Default::default()
            })
        };
        let limit = crate::search::MAX_PARENT_URIS;
        assert!(reject_unsupported_metadata_modifier(&above(limit)).is_ok());
        assert!(matches!(
            reject_unsupported_metadata_modifier(&above(limit + 1)),
            Err(StorageError::Search(SearchError::QueryParseError { .. }))
        ));
    }

    /// An error body shaped like Elasticsearch's: `top` as the error type,
    /// `root` as its root cause and `cause` below the per-shard failure.
    fn es_error_body(top: &str, root: &str, cause: Option<&str>) -> String {
        let mut shard_reason = json!({ "type": root, "reason": "...", "index": "hfs_t_patient" });
        if let Some(cause) = cause {
            shard_reason["caused_by"] = json!({ "type": cause, "reason": "..." });
        }
        json!({
            "error": {
                "root_cause": [{ "type": root, "reason": "...", "index": "hfs_t_patient" }],
                "type": top,
                "reason": "all shards failed",
                "failed_shards": [{ "shard": 0, "index": "hfs_t_patient", "reason": shard_reason }]
            }
        })
        .to_string()
    }

    /// #1402: only a shard with no started copy gets the longer schedule, and
    /// what that schedule can cost a read is the documented bound.
    #[test]
    fn only_an_unstarted_shard_gets_the_longer_retry_schedule() {
        const SPEE: &str = "search_phase_execution_exception";
        let transient = |status: u16, body: String| RetryableFailure::Transient { status, body };

        for status in [500, 503] {
            let no_shard = transient(status, es_error_body(SPEE, NO_SHARD_AVAILABLE, None));
            let waits: Vec<u64> = (0..MAX_NO_SHARD_RETRIES)
                .map(|attempt| {
                    let (max_retries, delay_ms) = no_shard.retry_schedule(attempt);
                    assert_eq!(max_retries, MAX_NO_SHARD_RETRIES);
                    delay_ms
                })
                .collect();
            assert_eq!(waits, [100, 200, 400, 800, 1_000, 1_000, 1_000, 1_000]);
            assert_eq!(waits.iter().sum::<u64>(), NO_SHARD_RETRY_BUDGET_MS);
        }

        for other in [
            transient(503, String::new()),
            transient(
                503,
                es_error_body(SPEE, "node_disconnected_exception", None),
            ),
            transient(
                429,
                es_error_body(
                    "es_rejected_execution_exception",
                    "es_rejected_execution_exception",
                    None,
                ),
            ),
            RetryableFailure::Unreachable("connection refused".to_string()),
        ] {
            assert_eq!(other.retry_schedule(0), (MAX_SEARCH_RETRIES, 100));
            assert_eq!(other.retry_schedule(1), (MAX_SEARCH_RETRIES, 200));
        }
    }

    /// #1294: status × error type → retry / client error / server error.
    #[test]
    fn es_failure_classification_table() {
        use EsFailureClass::{BadQuery, Permanent, Retryable};
        const SPEE: &str = "search_phase_execution_exception";

        let cases: Vec<(u16, String, EsFailureClass)> = vec![
            // Retryable by status alone, whatever (or nothing) the body says.
            (429, String::new(), Retryable),
            (502, "<html>Bad Gateway</html>".to_string(), Retryable),
            (503, String::new(), Retryable),
            (504, String::new(), Retryable),
            // Retryable by error type, whatever the status.
            (
                429,
                es_error_body(
                    "es_rejected_execution_exception",
                    "es_rejected_execution_exception",
                    None,
                ),
                Retryable,
            ),
            (
                500,
                es_error_body(SPEE, "es_rejected_execution_exception", None),
                Retryable,
            ),
            (
                429,
                es_error_body(
                    "circuit_breaking_exception",
                    "circuit_breaking_exception",
                    None,
                ),
                Retryable,
            ),
            (
                500,
                es_error_body(
                    "circuit_breaking_exception",
                    "circuit_breaking_exception",
                    None,
                ),
                Retryable,
            ),
            // The CI failure the retry loop was written for.
            (
                500,
                es_error_body(SPEE, "no_shard_available_action_exception", None),
                Retryable,
            ),
            // All shards failing under a 5xx: recovery/relocation.
            (
                500,
                es_error_body(SPEE, "node_disconnected_exception", None),
                Retryable,
            ),
            // A bare 500 is an Elasticsearch defect; retrying repeats it.
            (
                500,
                es_error_body("null_pointer_exception", "null_pointer_exception", None),
                Permanent,
            ),
            (500, String::new(), Permanent),
            // Malformed query values: the shapes of real 7.17 responses.
            (
                400,
                es_error_body(SPEE, "parse_exception", Some("illegal_argument_exception")),
                BadQuery,
            ),
            (
                400,
                es_error_body(
                    SPEE,
                    "query_shard_exception",
                    Some("number_format_exception"),
                ),
                BadQuery,
            ),
            (
                400,
                es_error_body(SPEE, "query_shard_exception", Some("parse_exception")),
                BadQuery,
            ),
            (
                400,
                es_error_body(SPEE, "illegal_argument_exception", None),
                BadQuery,
            ),
            (
                400,
                es_error_body(
                    "x_content_parse_exception",
                    "x_content_parse_exception",
                    None,
                ),
                BadQuery,
            ),
            // Other 4xx: permanent, but a server-side problem.
            (
                400,
                es_error_body("parsing_exception", "parsing_exception", None),
                Permanent,
            ),
            (
                400,
                es_error_body("json_e_o_f_exception", "json_e_o_f_exception", None),
                Permanent,
            ),
            // The wrapper alone proves nothing under a 4xx.
            (
                400,
                es_error_body(SPEE, "some_future_exception", None),
                Permanent,
            ),
            (400, String::new(), Permanent),
            (
                401,
                es_error_body("security_exception", "security_exception", None),
                Permanent,
            ),
            (
                403,
                es_error_body("security_exception", "security_exception", None),
                Permanent,
            ),
            (404, "not json".to_string(), Permanent),
            (409, String::new(), Permanent),
        ];

        for (status, body, expected) in cases {
            assert_eq!(
                classify_es_failure(status, &body),
                expected,
                "status {status}, body {body}"
            );
        }
    }

    /// The regression itself, on the body Elasticsearch 7.17.29 really sends
    /// for malformed `:text-advanced` syntax: the old substring match on
    /// `search_phase_execution_exception` called this transient.
    #[test]
    fn real_malformed_query_body_is_a_bad_query() {
        let body = r#"{"error":{"root_cause":[{"type":"query_shard_exception","reason":"Failed to parse query [Glucose AND (]","index_uuid":"ClDA7x9ETxisY0pzQw7pNQ","index":"hfs_test-tenant_observation"}],"type":"search_phase_execution_exception","reason":"all shards failed","phase":"query","grouped":true,"failed_shards":[{"shard":0,"index":"hfs_test-tenant_observation","node":"h0Q4wuelRaW33P8ZfWU_lg","reason":{"type":"query_shard_exception","reason":"Failed to parse query [Glucose AND (]","index_uuid":"ClDA7x9ETxisY0pzQw7pNQ","index":"hfs_test-tenant_observation","caused_by":{"type":"parse_exception","reason":"Cannot parse 'Glucose AND (': Encountered \"<EOF>\" at line 1, column 13."}}}]},"status":400}"#;
        assert_eq!(classify_es_failure(400, body), EsFailureClass::BadQuery);
    }

    /// An error type is read from the `type` fields only: a search value that
    /// merely spells an exception name, echoed back in a `reason`, must not
    /// change the classification.
    #[test]
    fn error_type_names_inside_reasons_are_ignored() {
        let body = json!({ "error": {
            "type": "parsing_exception",
            "reason": "unknown query [es_rejected_execution_exception parse_exception]"
        }})
        .to_string();
        assert_eq!(classify_es_failure(400, &body), EsFailureClass::Permanent);
    }

    /// #1335: a missing index is recognised from the parsed error, under a
    /// `404` only. The bodies are real 7.17.29 / 8.15.0 responses, trimmed.
    #[test]
    fn index_not_found_is_read_from_the_parsed_error() {
        let missing = r#"{"error":{"root_cause":[{"type":"index_not_found_exception","reason":"no such index [hfs_t_patient]","index":"hfs_t_patient"}],"type":"index_not_found_exception","reason":"no such index [hfs_t_patient]","index":"hfs_t_patient"},"status":404}"#;
        assert!(is_index_not_found(404, missing));

        // Not a 404: whatever the body says, the index was not reported missing.
        assert!(!is_index_not_found(400, missing));
        assert!(!is_index_not_found(503, missing));

        // A 404 that is not Elasticsearch's (a proxy, a wrong base path).
        assert!(!is_index_not_found(404, ""));
        assert!(!is_index_not_found(404, "<html>404 Not Found</html>"));
        assert!(!is_index_not_found(404, r#"{"error":"Not Found"}"#));

        // The exception's name inside a reason (a search value echoed back)
        // is not the exception.
        let echoed = r#"{"error":{"root_cause":[{"type":"resource_not_found_exception","reason":"index_not_found_exception"}],"type":"resource_not_found_exception","reason":"index_not_found_exception"},"status":404}"#;
        assert!(!is_index_not_found(404, echoed));
        let bad_query = r#"{"error":{"root_cause":[{"type":"parse_exception","reason":"failed to parse date field [index_not_found_exception]"}],"type":"search_phase_execution_exception","reason":"all shards failed"},"status":400}"#;
        assert!(!is_index_not_found(400, bad_query));
        assert_eq!(
            classify_es_failure(400, bad_query),
            EsFailureClass::BadQuery
        );
    }

    /// The client-facing error carries none of the Elasticsearch body.
    #[test]
    fn bad_query_error_is_sanitized() {
        let body = es_error_body("search_phase_execution_exception", "parse_exception", None);
        let err = bad_query_error("search", 400, &body);
        let crate::error::StorageError::Search(crate::error::SearchError::QueryParseError {
            message,
        }) = &err
        else {
            panic!("expected QueryParseError, got {err:?}");
        };
        for leak in ["hfs_t_patient", "parse_exception", "root_cause", "shard"] {
            assert!(!message.contains(leak), "leaked {leak:?}: {message}");
        }
    }

    /// A size limit Elasticsearch names is reported as that limit, not as a
    /// malformed value (#1548).
    #[test]
    fn bad_query_error_names_a_size_limit() {
        let terms = r#"{"error":{"root_cause":[{"type":"query_shard_exception","reason":"failed to create query: The number of terms [104656] used in the Terms Query request has exceeded the allowed maximum of [65536]. This maximum can be set by changing the [index.max_terms_count] index level setting.","index":"hfs_t_observation"}],"type":"search_phase_execution_exception"},"status":400}"#;
        let window = r#"{"error":{"root_cause":[{"type":"illegal_argument_exception","reason":"Result window is too large, from + size must be less than or equal to: [10000] but was [10001]."}],"type":"search_phase_execution_exception"},"status":400}"#;
        for (body, limit) in [
            (terms, "index.max_terms_count"),
            (window, "index.max_result_window"),
        ] {
            let err = bad_query_error("search", 400, body);
            let crate::error::StorageError::Search(crate::error::SearchError::QueryParseError {
                message,
            }) = &err
            else {
                panic!("expected QueryParseError, got {err:?}");
            };
            assert!(message.contains(limit), "{message}");
            assert!(
                !message.contains("hfs_t_observation"),
                "leaked the index: {message}"
            );
        }
    }

    #[test]
    fn cursor_values_from_sort_drops_tie_breaker_and_maps_types() {
        let sort_values = vec![
            json!(1700),
            json!("x"),
            json!(true),
            Value::Null,
            json!("p-1"),
        ];

        let cursor_values = cursor_values_from_sort(&sort_values);

        assert_eq!(cursor_values.len(), 4);
        assert!(matches!(cursor_values[0], CursorValue::Number(1700)));
        assert!(matches!(&cursor_values[1], CursorValue::String(s) if s == "x"));
        assert!(matches!(cursor_values[2], CursorValue::Boolean(true)));
        assert!(matches!(cursor_values[3], CursorValue::Null));
    }

    #[test]
    fn ids_only_body_drops_source_total_and_scores_but_keeps_paging() {
        let query = SearchQuery::new("Patient").with_count(5);
        let built = EsQueryBuilder::new("t", "Patient", "hfs_t_patient".to_string())
            .build(&query)
            .unwrap()
            .body;
        let body = ids_only_body(built.clone());

        assert_eq!(body["_source"], json!(false));
        assert_eq!(body["track_total_hits"], json!(false));
        assert!(body.get("track_scores").is_none());
        assert_eq!(body["size"], built["size"]);
        assert_eq!(body["sort"], built["sort"]);
        assert_eq!(body["query"], built["query"]);

        let mut scored = built;
        scored["track_scores"] = json!(true);
        assert!(ids_only_body(scored).get("track_scores").is_none());
    }

    #[test]
    fn hit_resource_id_prefers_the_sort_tie_breaker_then_the_doc_id() {
        let hit = json!({ "_id": "Patient_p-1", "sort": [1_700_000_000_000_i64, "p-1"] });
        assert_eq!(hit_resource_id(&hit, "Patient").as_deref(), Some("p-1"));
        let no_sort = json!({ "_id": "Patient_p-2" });
        assert_eq!(hit_resource_id(&no_sort, "Patient").as_deref(), Some("p-2"));
        assert_eq!(hit_resource_id(&json!({}), "Patient"), None);
    }

    #[test]
    fn default_sort_cursor_round_trips_into_search_after() {
        let resource = StoredResource::new(
            "Patient",
            "p-5",
            crate::tenant::TenantId::new("t"),
            json!({ "resourceType": "Patient", "id": "p-5" }),
            helios_fhir::FhirVersion::default_enabled(),
        );
        let hit_sort = vec![json!(1_700_000_000_000_i64), json!("p-5")];
        let cursor =
            page_cursor_for(resource.id(), Some(&hit_sort), CursorDirection::Next).unwrap();
        let query = SearchQuery::new("Patient")
            .with_count(1000)
            .with_cursor(cursor);
        let builder = EsQueryBuilder::new("t", "Patient", "hfs_t_patient".to_string());
        let body = builder.build(&query).unwrap().body;

        assert_eq!(body["search_after"], json!(hit_sort));
        assert_eq!(body["size"], json!(1001));
        assert!(body.get("from").is_none());
    }
}

#[cfg(test)]
mod reference_values_tests {
    use super::*;

    #[test]
    fn body_nests_the_partitioned_terms_under_the_named_parameter() {
        let q = json!({ "match_all": {} });
        let body = reference_values_body(&q, "subject", 2, 5);
        assert_eq!(body["size"], 0);
        assert_eq!(body["query"], q);
        let agg = &body["aggs"]["refs"];
        assert_eq!(agg["nested"]["path"], "search_params.reference");
        let by_name = &agg["aggs"]["by_name"];
        assert_eq!(
            by_name["filter"]["term"]["search_params.reference.name"],
            "subject"
        );
        let terms = &by_name["aggs"]["values"]["terms"];
        assert_eq!(terms["field"], "search_params.reference.reference");
        assert_eq!(terms["include"]["partition"], 2);
        assert_eq!(terms["include"]["num_partitions"], 5);
    }

    #[test]
    fn partitions_scale_with_cardinality() {
        assert_eq!(reference_partitions(0), 1);
        assert_eq!(reference_partitions(6_000), 1);
        assert_eq!(reference_partitions(11_705), 2);
        assert_eq!(reference_partitions(100_000), 15);
    }

    #[test]
    fn buckets_are_read_and_overflow_is_flagged() {
        let ok = json!({ "aggregations": { "refs": { "by_name": { "values": {
            "sum_other_doc_count": 0,
            "buckets": [ { "key": "Patient/1", "doc_count": 3 }, { "key": "Patient/2", "doc_count": 1 } ]
        } } } } });
        assert_eq!(
            reference_value_buckets(&ok).unwrap(),
            (
                vec!["Patient/1".to_string(), "Patient/2".to_string()],
                false
            )
        );
        let over = json!({ "aggregations": { "refs": { "by_name": { "values": {
            "sum_other_doc_count": 7, "buckets": []
        } } } } });
        assert!(reference_value_buckets(&over).unwrap().1);
        assert!(reference_value_buckets(&json!({})).is_err());
    }

    #[test]
    fn cardinality_is_read_from_the_answer() {
        let a = json!({ "aggregations": { "refs": { "by_name": { "distinct": { "value": 11705.0 } } } } });
        assert_eq!(reference_cardinality(&a).unwrap(), 11705);
        assert!(reference_cardinality(&json!({})).is_err());
    }
}
