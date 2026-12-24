//! Search and conditional-operation implementation for MongoDB backend.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use helios_fhir::FhirVersion;
use mongodb::action::Action;
use mongodb::{
    Cursor,
    bson::{self, Bson, DateTime as BsonDateTime, Document, doc},
    options::{Hint, ReadPreference, SelectionCriteria},
};
use regex::escape as regex_escape;
use serde_json::Value;

use crate::core::{
    ConditionalCreateResult, ConditionalDeleteResult, ConditionalStorage, ConditionalUpdateResult,
    IncludeProvider, ResourceStorage, RevincludeProvider, SearchProvider, SearchResult,
};
use crate::error::{BackendError, QueryErrorExt, SearchError, StorageError, StorageResult};
use crate::search::{DatePredicate, FhirDateValue, RangeCondition, StorageResolution};
use crate::tenant::TenantContext;
use crate::types::{
    CompartmentMembership, CursorDirection, CursorValue, IncludeDirective, IncludeType, Page,
    PageCursor, PageInfo, SearchModifier, SearchParamType, SearchParameter, SearchPrefix,
    SearchQuery, SearchValue, StoredResource, strip_reference_version,
};

use super::MongoBackend;
use super::deferred_index::SEARCH_ROWS_PENDING_FIELD;
use super::schema::{RESOURCES_IDENTITY_INDEX, RESOURCES_TYPE_SCAN_INDEX};
use super::search_deadline::{self, SearchCommand};
use super::search_index_catalog::{
    COMPOSITE_SLOT_PROBE_INDEX, CONTAINED_COMPOSITE_SLOT_PROBE_INDEX, QUANTITY_RANGE_HIGH_FIELD,
    SEARCH_COMPOSITE_INDEX, SEARCH_DATE_END_INDEX, SEARCH_QUANTITY_HIGH_INDEX, value_index_led_by,
};

/// Candidate ids per `$in` chunk when the parameter-sort aggregation is
/// bounded to a matched set (#1040). Keeps each aggregate command well under
/// the 16 MB BSON limit (10 000 UUID-length ids ≈ 0.5 MB).
const SORT_ID_CHUNK: usize = 10_000;

/// Page size when the query carries no `_count`.
const DEFAULT_PAGE_SIZE: u32 = 100;

mod search_access;
mod search_plan;
use search_access::{
    CandidateSource, PredicateAccess, liveness_hint, matching_index_ids, with_hint_fallback,
};
pub(super) use search_plan::DEFAULT_PROBE_TIMEOUT_MS;
use search_plan::{
    BatchSelection, NoTotalPagePolicy, PageTotalExecution, ProbeFacts, SearchFilterPlan,
    SearchFilterPurpose, SearchPipeline, plan_execution, record_filter_strategy,
    record_total_strategy,
};

/// Ids per page while draining the matches of a reference-value read.
const REFERENCE_VALUES_PAGE: u32 = 1000;

/// Ids per `$in` filter when reading their reference rows.
const REFERENCE_VALUES_CHUNK: usize = 1000;

/// What a search page reads from each `resources` document.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RowShape {
    /// The whole document, body included.
    Full,
    /// Only what the page cursor and the caller's ids need (#2294).
    IdOnly,
}

impl RowShape {
    fn projection(self) -> Option<Document> {
        match self {
            RowShape::Full => None,
            RowShape::IdOnly => Some(doc! { "_id": 0, "id": 1, "last_updated": 1 }),
        }
    }
}

/// Whether `query` is the plain single-type filter the id-only paths serve:
/// no sort, offset, `_contained`, includes, total, summary, elements,
/// compartment, list or reverse chains. `id_page` additionally admits a
/// forward cursor (a malformed or backward one keeps the full path).
fn id_only_eligible(query: &SearchQuery, id_page: bool) -> bool {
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
    {
        return false;
    }
    match &query.cursor {
        None => true,
        Some(cursor) => {
            id_page
                && PageCursor::decode(cursor)
                    .is_ok_and(|cursor| cursor.direction() == CursorDirection::Next)
        }
    }
}

fn internal_error(message: String) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "mongodb".to_string(),
        message,
        source: None,
    })
}

fn serialization_error(message: String) -> StorageError {
    StorageError::Backend(BackendError::SerializationError { message })
}

fn bson_to_chrono(dt: &BsonDateTime) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp_millis(dt.timestamp_millis()).unwrap_or_else(Utc::now)
}

fn chrono_to_bson(dt: DateTime<Utc>) -> BsonDateTime {
    BsonDateTime::from_millis(dt.timestamp_millis())
}

/// The `search_index` field a date row stores the end of its range in
/// (#1391); `value_date` holds the start.
const VALUE_DATE_END: &str = "value_date_end";
/// Upper end of a quantity row's closed interval (#2602); the lower end is
/// `value_quantity_value`.
const VALUE_QUANTITY_HIGH: &str = "value_quantity_high";
/// Lower end of a stored quantity interval, and the field both value-led
/// quantity indexes are partial on.
const VALUE_QUANTITY_VALUE: &str = "value_quantity_value";

/// Reads a date search value with the grammar every backend shares.
///
/// A value that is not a date is an error here, never a filter. The search
/// gate (`validate_date_values`) reports it first on every ordinary path;
/// this is what the in-transaction conditional paths, which build filters
/// without passing the gate, fall back on.
fn parse_date_search_value(value: &SearchValue, param: &str) -> StorageResult<FhirDateValue> {
    FhirDateValue::parse(&value.value).map_err(|error| {
        StorageError::Search(SearchError::InvalidDateValue {
            param: param.to_string(),
            value: value.value.clone(),
            reason: error.to_string(),
        })
    })
}

/// The date filter document for one search value against a stored *point*
/// in `field` (#519): `_lastUpdated` on the resources collection, and a date
/// component of a composite parameter. A free function so the semantics are
/// unit-testable without a live MongoDB.
///
/// The value is read by [`FhirDateValue`], the grammar and precision range
/// every backend shares. A search value names a *range*, never an instant:
/// `1995` is the whole year, `1995-10-02T08:30` the whole minute,
/// `…T08:30:00Z` the whole second. `eq` on a value with a time used to be
/// `$eq` on its first instant, so a second-precision search missed a stored
/// `…:00.123` that SQLite and Elasticsearch found (#1297). BSON dates hold
/// milliseconds, so the range is clamped to that: a microsecond search value
/// still finds the millisecond-truncated date stored for it.
///
/// `ap` accepts a point inside [`FhirDateValue::approx_window`], the window
/// every backend shares (#1391; it used to be ±12h around the start here).
fn build_date_filter_doc(value: &SearchValue, param: &str, field: &str) -> StorageResult<Document> {
    let parsed = parse_date_search_value(value, param)?;

    let Some(predicate) = parsed.predicate(value.prefix, StorageResolution::Millis) else {
        let (low, high) = parsed.approx_window(StorageResolution::Millis);
        return Ok(doc! { field: { "$gte": chrono_to_bson(low), "$lt": chrono_to_bson(high) } });
    };

    Ok(match predicate {
        DatePredicate::Within { ge, lt } => {
            doc! { field: { "$gte": chrono_to_bson(ge), "$lt": chrono_to_bson(lt) } }
        }
        DatePredicate::Outside { lt, ge } => doc! {
            "$or": [
                { field: { "$lt": chrono_to_bson(lt) } },
                { field: { "$gte": chrono_to_bson(ge) } },
            ]
        },
        DatePredicate::AtOrAfter(bound) => doc! { field: { "$gte": chrono_to_bson(bound) } },
        DatePredicate::Before(bound) => doc! { field: { "$lt": chrono_to_bson(bound) } },
    })
}

/// The date filter document for one search value against the *range* a
/// `search_index` row stores, `[value_date, value_date_end)` (#1391): a
/// `Period` is one row, not two unrelated points, and every prefix follows
/// the FHIR rule for a range target ([`FhirDateValue::range_predicate`]).
///
/// A row indexed before #1391 has no `value_date_end` and fails every
/// condition on the end until it is reindexed (`$reindex`); treating the
/// missing end as open would make it match `gt` for any date.
fn build_date_range_filter_doc(value: &SearchValue, param: &str) -> StorageResult<Document> {
    let parsed = parse_date_search_value(value, param)?;
    let predicate = parsed.range_predicate(value.prefix, StorageResolution::Millis);

    let mut arms: Vec<Document> = predicate
        .any_of
        .iter()
        .map(|group| {
            let mut arm = Document::new();
            let mut bound_on = |field: &str, op: &str, bound| {
                if let Ok(ops) = arm.get_document_mut(field) {
                    ops.insert(op, chrono_to_bson(bound));
                } else {
                    arm.insert(field, doc! { op: chrono_to_bson(bound) });
                }
            };
            for condition in group {
                match *condition {
                    RangeCondition::StartAtOrAfter(bound) => bound_on("value_date", "$gte", bound),
                    RangeCondition::StartBefore(bound) => bound_on("value_date", "$lt", bound),
                    RangeCondition::EndAfter(bound) => bound_on(VALUE_DATE_END, "$gt", bound),
                    RangeCondition::EndAtOrBefore(bound) => {
                        // Implied, since every stored range is at least one
                        // unit wide; it lets `eq` and `eb` seek on
                        // `idx_search_date_v3`, which leads with `value_date`.
                        bound_on("value_date", "$lt", bound);
                        bound_on(VALUE_DATE_END, "$lte", bound);
                    }
                }
            }
            if arm.contains_key("value_date") {
                arm
            } else {
                // `idx_search_date_v3` is partial on `value_date` existing; a
                // filter on the end alone would not imply it and would scan
                // every row of the resource type instead. `$ne: null` rather
                // than `$exists: true`, which the index cannot answer without
                // reading the document.
                let mut with_start = doc! { "value_date": { "$ne": null } };
                with_start.extend(arm);
                with_start
            }
        })
        .collect();

    Ok(if arms.len() == 1 {
        arms.remove(0)
    } else {
        doc! { "$or": arms }
    })
}

/// Flattens the date filters of one parameter's values into a single
/// top-level `$or` whose arms each repeat the `scope` conjuncts (tenant,
/// resource type, parameter name), so that every arm is a plain conjunction
/// the `idx_search_date_v3` index can seek on, covered (#1391).
///
/// A value filter is either one conjunction or `{ "$or": [conjunction, ..] }`
/// (see [`build_date_range_filter_doc`]); comma-separated values are OR'd, so
/// the union of all arms is the same set of rows as the nested form matched.
///
/// A quantity filter (#2602) is the same shape plus sibling conditions on the
/// system and code; those sit beside the `$or`, so they join every arm of it.
fn scoped_date_alternatives(scope: &Document, value_filters: Vec<Document>) -> Document {
    let mut arms: Vec<Bson> = Vec::new();
    for mut value_filter in value_filters {
        let alternatives = match value_filter.remove("$or") {
            Some(Bson::Array(alternatives)) => alternatives,
            _ => Vec::new(),
        };
        if alternatives.is_empty() {
            let mut arm = scope.clone();
            arm.extend(value_filter);
            arms.push(Bson::Document(arm));
            continue;
        }
        for alternative in alternatives {
            if let Bson::Document(conditions) = alternative {
                let mut arm = scope.clone();
                arm.extend(conditions);
                arm.extend(value_filter.clone());
                arms.push(Bson::Document(arm));
            }
        }
    }
    doc! { "$or": arms }
}

/// The reply size that returns every match of an `id: {$in: [..n]}` liveness
/// read at once: one more than `n`, so the reply also closes the cursor.
fn in_reply_rows(n: usize) -> u32 {
    u32::try_from(n.saturating_add(1)).unwrap_or(u32::MAX)
}

/// `:below` on a reference: `base` itself or anything under `base/`.
///
/// The regex alone (`^base(/|$)`) holds an alternation, so MongoDB derives no
/// index bounds from its literal prefix and read every row of the parameter
/// (#2601: 689,081 keys for 394 rows). The range `[base, base0)` (`0` is the
/// character after `/`) holds every string that starts with `base` and goes on
/// with nothing or a character up to `/`, so it bounds the scan to about the
/// matches; the regex stays as the exact test, applied to the keys walked.
fn reference_below_filter(base: &str) -> Document {
    doc! {
        "value_reference": {
            "$gte": base,
            "$lt": format!("{base}0"),
            "$regex": format!("^{}(/|$)", regex_escape(base)),
        }
    }
}

/// Whether the alternatives of a parameter's value filters (each filter, or
/// each arm of its `$or`) test more than one field, so that no single partial
/// value index is implied by their disjunction.
fn alternatives_span_fields(value_filters: &[Document]) -> bool {
    let mut fields: HashSet<&str> = HashSet::new();
    for filter in value_filters {
        match filter.get_array("$or") {
            Ok(arms) => {
                for arm in arms {
                    if let Bson::Document(arm) = arm {
                        fields.extend(arm.keys().map(String::as_str));
                    }
                }
            }
            Err(_) => fields.extend(filter.keys().map(String::as_str)),
        }
    }
    fields.len() > 1
}

/// Joins a parameter's value filters to its `scope` (tenant, resource type,
/// parameter name) in the shape `build_search_index_filter` returns.
fn scope_value_filters(
    mut filter: Document,
    param_type: SearchParamType,
    value_filters: Vec<Document>,
) -> Document {
    // #1391: a date value can be several alternatives of its own (`ge`,
    // `le`, `ne`), and a comma list adds more. MongoDB 5.0 answers an
    // `$or` nested under the shared tenant/type/param conjuncts by
    // reading the documents, not as a covered scan; an `$or` at the top,
    // every arm carrying the scope itself, plans one index scan per arm.
    // The alternatives and their OR are unchanged; only where they sit.
    // #2602: a quantity is an interval, so `ap` and `ne` are alternatives
    // of their own, and the same placement lets each arm seek its index.
    if matches!(
        param_type,
        SearchParamType::Date | SearchParamType::Quantity
    ) && (value_filters.len() > 1 || value_filters.iter().any(|f| f.contains_key("$or")))
    {
        return scoped_date_alternatives(&filter, value_filters);
    }
    // #2601: a bare-id reference on normalized rows is one arm on
    // `value_reference` and one on `value_reference_target`. Nested under
    // the shared scope, the `$or` implies neither partial index, so the
    // planner read every row of the parameter through
    // `idx_search_composite` and fetched it (2.8 M examined for 20 rows).
    // At the top, each arm carries the scope and implies its own index.
    if param_type == SearchParamType::Reference && alternatives_span_fields(&value_filters) {
        return scoped_date_alternatives(&filter, value_filters);
    }

    if value_filters.len() == 1 {
        if let Some(single) = value_filters.into_iter().next() {
            for (key, value) in single {
                filter.insert(key, value);
            }
        }
        return filter;
    }

    // #1062: FHIR comma-separated values are OR for every parameter type
    // (https://build.fhir.org/search.html#combining) — Date and Number
    // used to get `$and` here, which was not merely stricter but wrong
    // in a way that emptied the whole result. This filter is evaluated
    // against a single `search_index` document (one value of one
    // parameter, for one resource), so a disjoint AND can never be
    // satisfied by any row: `distinct_resource_ids` then returns
    // nothing, and `matching_resource_ids`'s empty-set short circuit
    // empties the *entire* search result, not just this parameter. The
    // AND semantics callers actually want is the *repeated*-parameter
    // form (`?date=ge2020&date=le2021`), which arrives as separate
    // `SearchParameter`s and is intersected in `matching_resource_ids` —
    // unaffected by this change. Behavior change: a range-shaped comma
    // list (`?date=ge2020,le2021`) widens from "in 2020-2021" to "any
    // date >= 2020 OR any date <= 2021"; use the repeated form above for
    // a closed range.
    filter.insert(
        "$or",
        Bson::Array(value_filters.into_iter().map(Bson::Document).collect()),
    );

    filter
}

/// Drops the `tenant_id` / `resource_type` scope from a filter built by
/// `build_search_index_filter`: at the top and, for a date filter, in each arm
/// of its top-level `$or` ([`scoped_date_alternatives`]).
fn strip_index_scope(filter: &mut Document, param_type: SearchParamType) {
    filter.remove("tenant_id");
    filter.remove("resource_type");
    if !matches!(
        param_type,
        SearchParamType::Date | SearchParamType::Quantity | SearchParamType::Reference
    ) {
        return;
    }
    if let Ok(arms) = filter.get_array_mut("$or") {
        for arm in arms {
            if let Bson::Document(arm) = arm {
                arm.remove("tenant_id");
                arm.remove("resource_type");
            }
        }
    }
}

/// The error for a number or quantity search value whose number is not one.
///
/// As for dates, such a value is an error here, never a filter — not even one
/// that matches nothing. The search gate (`validate_numeric_values`) reports
/// it first on every ordinary path; this is what the in-transaction
/// conditional paths, which build filters without passing the gate, fall back
/// on. Before the shared grammar this was a `QueryParseError`, and only for
/// what `f64::from_str` refused: `ltinf` was `{"$lt": Infinity}`, which every
/// indexed row satisfies (#1340).
fn invalid_number_value(
    param: &str,
    value: &str,
    error: &crate::search::NumberValueError,
) -> StorageError {
    StorageError::Search(SearchError::InvalidNumberValue {
        param: param.to_string(),
        value: value.to_string(),
        reason: error.to_string(),
    })
}

// MongoDB allows 32 sort fields: each parameter needs a missing flag and
// a value field, followed by the resource-id tie-breaker. Apply the same
// limit to filtered sorts so adding a filter never changes validity.
const MAX_SEARCH_PARAM_SORT_KEYS: usize = 15;

const CANDIDATE_BATCH_SIZE: usize = 512;
const PROBE_ROW_LIMIT: u64 = 100_000;
// 300k × ~45 bytes/UUID ≈ 13.5 MB — safely under the 16 MB BSON document cap.
const MAX_RESULT_ID_SET: usize = 300_000;

#[cfg(test)]
tokio::task_local! {
    static RESULT_ID_CAP_OVERRIDE: usize;
}

/// Rows of one equal-key group, beyond what the window still lacks, that an
/// unfiltered sort walk reads to finish the group it is in (#2601). The walk
/// reads a whole group to order it by id, and a parameter with few distinct
/// values (a `status`, a `gender`) has groups of hundreds of thousands of rows.
/// When a group reaches `UNFILTERED_WALK_TIE_PROBE_ROWS` rows the walk counts
/// it once (`sort_key_rows_upto`); if more than the window's lack plus
/// `max(UNFILTERED_WALK_TIE_ROWS, offset + _count + 1)` of its rows remain,
/// grouping is cheaper and the grouped aggregate answers. Finishing costs at
/// most about 5.6 microseconds a row, below the 8.6 microseconds a window row
/// the grouped path pays (689,080 Observations, mongo:9.0.8). A window inside
/// a long first group is normally read by id before the walk starts
/// (`unfiltered_first_group_window`) and so does not reach this guard, and
/// a group the window ends in that is much longer than the window still
/// needs is read by id when the count shows it
/// (`unfiltered_group_closed_by_id`); the guard applies when those reads do
/// not.
const UNFILTERED_WALK_TIE_ROWS: usize = 16 * CANDIDATE_BATCH_SIZE;

/// Rows of one equal key after which the unfiltered walk asks the server how
/// long the group is: one bounded, covered count (#2601).
const UNFILTERED_WALK_TIE_PROBE_ROWS: usize = CANDIDATE_BATCH_SIZE;

/// [`UNFILTERED_WALK_TIE_PROBE_ROWS`] for a window that already holds every
/// id it needs and only waits for its open tie to close: the rest of that
/// group can only reorder the tie, so the walk asks sooner (#2601), when it
/// reads one stream and so may read the group by id.
const UNFILTERED_WALK_FULL_TIE_PROBE_ROWS: usize = 128;

/// Rows of the group a window ends in, beyond the rows already read and a
/// quarter more than the window still lacks, past which the walk reads the
/// group by id instead of walking it to its end (#2601,
/// `unfiltered_closes_group_by_id`).
const UNFILTERED_WALK_CLOSE_BY_ID_MARGIN: usize = 256;

/// Rows an id-ordered read of one equal-key group asks for when it must
/// yield `lacking` live members: those, a sixteenth more for stale and
/// repeated rows, at least `UNFILTERED_WALK_MIN_BATCH` (#2601). Unlike
/// [`unfiltered_walk_batch`] it is not cut at `SORT_ID_CHUNK`, which would
/// leave no room for a stale row when `lacking` is close to it; the callers
/// bound it.
fn unfiltered_group_read_limit(lacking: usize) -> usize {
    lacking
        .saturating_add(lacking / 16)
        .saturating_add(1)
        .max(UNFILTERED_WALK_MIN_BATCH)
}

/// Whether the equal-key group the window ends in, of `rows` rows (a count
/// bounded above this threshold), is long enough that the walk reads it by
/// id rather than walking its remaining rows: more rows than the `tie_rows`
/// read, the `lacking` ids the window still needs plus a quarter, and
/// `UNFILTERED_WALK_CLOSE_BY_ID_MARGIN` (#2601).
fn unfiltered_closes_group_by_id(rows: u64, tie_rows: usize, lacking: usize) -> bool {
    let threshold = tie_rows
        .saturating_add(lacking)
        .saturating_add(lacking / 4)
        .saturating_add(UNFILTERED_WALK_CLOSE_BY_ID_MARGIN);
    rows > threshold as u64
}

/// Fewest ids the unfiltered walk checks for liveness at a time (#2601).
const UNFILTERED_WALK_MIN_BATCH: usize = 32;

/// Bounds of the unfiltered walk's sort-key cursor batch (#2601): from 128
/// to 2,048 rows per round trip the covered scan costs the same per row
/// (1.35-1.37 microseconds); below 128 it is about 30% dearer. A first batch
/// that opens with at least the minimum of rows of one key is what makes
/// `unfiltered_first_group_window` read that group by id.
const UNFILTERED_WALK_MIN_CURSOR_BATCH: usize = 128;
const UNFILTERED_WALK_MAX_CURSOR_BATCH: usize = 2_048;

/// Ids the unfiltered walk reads and checks for liveness in its next batch
/// when the window still lacks `need` live ids: about what it needs, plus a
/// sixteenth for stale rows, so page 1 checks 32 ids rather than 512 (#2601).
fn unfiltered_walk_batch(need: usize) -> usize {
    need.saturating_add(need / 16)
        .saturating_add(1)
        .clamp(UNFILTERED_WALK_MIN_BATCH, SORT_ID_CHUNK)
}

/// The sort-key cursor batch of an unfiltered walk for a window of `wanted`
/// live ids: its first batch, within the cursor bounds.
fn unfiltered_walk_cursor_batch(wanted: usize) -> usize {
    unfiltered_walk_batch(wanted).clamp(
        UNFILTERED_WALK_MIN_CURSOR_BATCH,
        UNFILTERED_WALK_MAX_CURSOR_BATCH,
    )
}

/// The most rows an equal-key group may have for the unfiltered walk to finish
/// it: the `tie_rows` already read, the `lacking` rows the window still needs,
/// and `max(UNFILTERED_WALK_TIE_ROWS, wanted)` to close the group (#2601).
fn unfiltered_walk_tie_allowance(tie_rows: usize, lacking: usize, wanted: usize) -> usize {
    tie_rows
        .saturating_add(lacking)
        .saturating_add(UNFILTERED_WALK_TIE_ROWS.max(wanted))
}

/// The id-set cap in force: `MAX_RESULT_ID_SET`, or a lower value a test
/// installed with `with_result_id_cap` for the duration of one future.
fn result_id_cap() -> usize {
    #[cfg(test)]
    if let Ok(cap) = RESULT_ID_CAP_OVERRIDE.try_with(|cap| *cap) {
        return cap;
    }
    MAX_RESULT_ID_SET
}

/// Runs `future` with the id-set cap lowered to `cap`, so a test can cross it
/// with a handful of resources.
#[cfg(test)]
async fn with_result_id_cap<F: std::future::Future>(cap: usize, future: F) -> F::Output {
    RESULT_ID_CAP_OVERRIDE.scope(cap, future).await
}

/// Targets a reference `:identifier` search may resolve to (#1408). They
/// travel in one `$in`, two entries each; 10 000 stays near 1 MB, well under
/// the 16 MB BSON limit. Past it the search is refused, never truncated.
const MAX_IDENTIFIER_TARGETS: usize = 10_000;

async fn collect_documents(mut cursor: Cursor<Document>) -> StorageResult<Vec<Document>> {
    search_deadline::check()?;
    let mut docs = Vec::new();
    while cursor
        .advance()
        .await
        .or_query_error("Failed to advance MongoDB cursor")?
    {
        let doc = cursor
            .deserialize_current()
            .or_query_error("Failed to deserialize MongoDB document")?;
        docs.push(doc);
    }
    Ok(docs)
}

/// The candidate set a parameter sort orders: none (the whole type), the
/// matches, or matches over the id-set cap, which are never collected.
enum SortCandidates {
    Type,
    Matched(HashSet<String>),
    OverCap,
}

/// A search's parameters as `retain_matching_candidates` checks them, with
/// its `:identifier` references resolved.
struct SearchChecks<'q> {
    normal: Vec<&'q SearchParameter>,
    missing: Vec<&'q SearchParameter>,
    not_params: Vec<&'q SearchParameter>,
    identifier_filters: HashMap<usize, Document>,
}

/// One index-ordered stream of a sort key's rows: each row's `resource_id`
/// and its key, read a batch at a time.
struct SortRowStream {
    cursor: Cursor<Document>,
    key_field: &'static str,
    /// Rows per batch: the cursor's `batchSize`.
    batch: usize,
    buffered: VecDeque<(String, Bson)>,
    exhausted: bool,
}

impl SortRowStream {
    /// Reads batches until a row is buffered or the cursor is done.
    async fn fill(&mut self) -> StorageResult<()> {
        let key_field = self.key_field;
        while self.buffered.is_empty() && !self.exhausted {
            let batch = read_cursor_batch(&mut self.cursor, self.batch).await?;
            self.exhausted = batch.len() < self.batch;
            self.buffered.extend(batch.into_iter().filter_map(|row| {
                let id = row.get_str("resource_id").ok()?.to_string();
                let key = row
                    .get(key_field)
                    .filter(|key| **key != Bson::Null)?
                    .clone();
                Some((id, key))
            }));
        }
        Ok(())
    }
}

/// The rows of the sort parameter whose key is `key`, and the index the
/// unfiltered walk reads them from (#2601): a descending date selects the rows
/// whose range ends at `key` on `idx_search_date_end`, a descending quantity
/// those whose interval ends at `key` on `idx_search_quantity_high` (#2602),
/// and every other sort the rows of its value field equal to `key` on the
/// index that field leads. Rows without an end (a date written before #1391,
/// a quantity not yet backfilled) are not selected by the descending forms.
fn sort_key_group_filter(
    tenant_id: &str,
    resource_type: &str,
    directive: &crate::types::SortDirective,
    key: &Bson,
) -> StorageResult<(Document, &'static str)> {
    let value_field = sort_value_field(directive);
    let mut filter = doc! {
        "tenant_id": tenant_id,
        "resource_type": resource_type,
        "param_name": &directive.parameter,
    };
    let index = if value_field == "value_date"
        && directive.direction == crate::types::SortDirection::Descending
    {
        filter.insert(value_field, doc! { "$ne": Bson::Null });
        filter.insert(VALUE_DATE_END, key.clone());
        SEARCH_DATE_END_INDEX
    } else if value_field == "value_quantity_value"
        && directive.direction == crate::types::SortDirection::Descending
    {
        // #2602: a descending quantity walks the interval end.
        filter.insert(value_field, doc! { "$ne": Bson::Null });
        filter.insert(VALUE_QUANTITY_HIGH, key.clone());
        SEARCH_QUANTITY_HIGH_INDEX
    } else {
        filter.insert(value_field, key.clone());
        value_index_led_by(value_field).ok_or_else(|| {
            internal_error(format!("no search_index index is led by {value_field}"))
        })?
    };
    Ok((filter, index))
}

/// The next row in key order across `streams`, each already in that order.
async fn next_sort_row(
    streams: &mut [SortRowStream],
    direction: crate::types::SortDirection,
) -> StorageResult<Option<(String, Bson)>> {
    for stream in streams.iter_mut() {
        stream.fill().await?;
    }
    let mut next: Option<usize> = None;
    for (index, stream) in streams.iter().enumerate() {
        let Some((_, key)) = stream.buffered.front() else {
            continue;
        };
        let first = next.is_none_or(|best| {
            let (_, best_key) = streams[best].buffered.front().expect("filled above");
            let ordering = compare_sort_keys(key, best_key);
            match direction {
                crate::types::SortDirection::Ascending => ordering.is_lt(),
                crate::types::SortDirection::Descending => ordering.is_gt(),
            }
        });
        if first {
            next = Some(index);
        }
    }
    Ok(next.and_then(|index| streams[index].buffered.pop_front()))
}

/// Whether reading the next row of `streams` costs a round trip:
/// `next_sort_row` fills every stream that is empty and not exhausted.
fn sort_rows_need_fetch(streams: &[SortRowStream]) -> bool {
    streams
        .iter()
        .any(|stream| stream.buffered.is_empty() && !stream.exhausted)
}

/// A prefix of matching resources in key order. Only the remaining window's
/// best ids are retained within a tie; completed keys and the current tie
/// together hold at most `wanted` ids. The separate first-key deduplication
/// set belongs to the caller.
#[derive(Clone)]
struct ParamSortWindow {
    wanted: usize,
    id_direction: crate::types::SortDirection,
    ordered: Vec<String>,
    key: Option<Bson>,
    tied: BTreeSet<String>,
}

impl ParamSortWindow {
    fn new(wanted: usize, id_direction: crate::types::SortDirection) -> Self {
        Self {
            wanted,
            id_direction,
            ordered: Vec::new(),
            key: None,
            tied: BTreeSet::new(),
        }
    }

    /// Observe every first-key candidate, including rejected ones: a new key
    /// closes the preceding tie. Returns true once the window is complete.
    fn push(&mut self, id: String, key: Bson, matches: bool) -> bool {
        use crate::types::SortDirection;

        if self
            .key
            .as_ref()
            .is_none_or(|previous| compare_sort_keys(previous, &key).is_ne())
        {
            self.finish_key();
            if self.ordered.len() == self.wanted {
                return true;
            }
            self.key = Some(key);
        }
        if matches {
            let remaining = self.wanted - self.ordered.len();
            if self.tied.len() == remaining {
                let replaces = match self.id_direction {
                    SortDirection::Ascending => self.tied.last().is_some_and(|last| &id < last),
                    SortDirection::Descending => self.tied.first().is_some_and(|first| &id > first),
                };
                if !replaces {
                    return false;
                }
                match self.id_direction {
                    SortDirection::Ascending => self.tied.pop_last(),
                    SortDirection::Descending => self.tied.pop_first(),
                };
            }
            self.tied.insert(id);
        }
        false
    }

    /// Whether `push(id, key, true)` could retain `id`. It is false only when
    /// the open tie already holds every id the window still lacks and either
    /// `key` is another key, whose row closes the window when pushed, or `key`
    /// is the tie's and `id` does not displace the tie's worst id in the id
    /// direction: `push` drops such a row, or completes the window on it,
    /// whether it matches or not, so the walk need not check it (#2601).
    /// Later pushes of the tie's key keep the tie full and only make its worst
    /// id better, and the first push of another key completes the window, so
    /// an answer taken before a batch still holds for every row of that batch.
    fn may_keep(&self, id: &str, key: &Bson) -> bool {
        use crate::types::SortDirection;

        let Some(open) = self.key.as_ref() else {
            return true;
        };
        if self.tied.len() < self.wanted.saturating_sub(self.ordered.len()) {
            return true;
        }
        if compare_sort_keys(open, key).is_ne() {
            return false;
        }
        match self.id_direction {
            SortDirection::Ascending => self.tied.last().is_none_or(|last| id < last.as_str()),
            SortDirection::Descending => self.tied.first().is_none_or(|first| id > first.as_str()),
        }
    }

    /// Whether `key` is the key of the open tie.
    fn in_tie(&self, key: &Bson) -> bool {
        self.key
            .as_ref()
            .is_some_and(|open| compare_sort_keys(open, key).is_eq())
    }

    /// The ids ordered before the group of `key`, which follows every key
    /// pushed so far or is the open tie's: the completed keys and, when the
    /// open tie is of an earlier key, that tie in id order. The open tie of
    /// `key` itself is left out. Every key before `key` is complete once a
    /// row of `key` was read.
    fn ordered_before(&self, key: &Bson) -> usize {
        self.ordered.len() + if self.in_tie(key) { 0 } else { self.tied.len() }
    }

    /// The window closed by the group of `key` (see `ordered_before`):
    /// the ids ordered before it, then `members`, its first members in id
    /// order, up to `wanted` ids in all.
    fn closed_with(mut self, key: &Bson, members: Vec<String>) -> Vec<String> {
        if !self.in_tie(key) {
            self.finish_key();
        }
        let lacking = self.wanted - self.ordered.len();
        self.ordered.extend(members.into_iter().take(lacking));
        self.ordered
    }

    /// Ids held so far: completed keys and the retained part of the open tie.
    fn held(&self) -> usize {
        self.ordered.len() + self.tied.len()
    }

    fn finish_key(&mut self) {
        let tied = std::mem::take(&mut self.tied).into_iter();
        match self.id_direction {
            crate::types::SortDirection::Ascending => self.ordered.extend(tied),
            crate::types::SortDirection::Descending => self.ordered.extend(tied.rev()),
        }
    }

    fn finish(mut self) -> Vec<String> {
        self.finish_key();
        self.ordered
    }
}

/// What `unfiltered_first_group_window` made of the first equal-key group of
/// an unfiltered walk (#2601).
enum FirstGroupRead {
    /// The window, read from the group by id.
    Window(Vec<String>),
    /// Not read: the walk runs unchanged.
    Declined,
    /// Not read because the group of this key holds fewer live members than
    /// the window, with its size known and within any allowance the walk
    /// would count it against: the walk need not count it again.
    Short(Bson),
}

/// What `unfiltered_group_closed_by_id` made of the group a window ends in
/// (#2601).
enum GroupClose {
    /// The group's first live members in the id direction, as many as the
    /// window lacks.
    Closed(Vec<String>),
    /// Not closed: the walk goes on as before.
    Open,
    /// The walk's index was rejected: the grouped plan answers.
    IndexGone,
}

/// What the unfiltered walk makes of the bounded count of the equal-key group
/// it reads (#2601, `unfiltered_tie_count`).
enum TieCount {
    /// Within the walk's allowance: the walk finishes the group.
    WalkOn,
    /// Long enough to read by id (`unfiltered_closes_group_by_id`), and
    /// whether it is also past the walk's allowance.
    CloseById(bool),
    /// Past the allowance, or the index was rejected: the grouped plan
    /// answers.
    GiveUp,
}

/// A search's parameters as `retain_matching_candidates` checks them:
/// positive ones, `:missing` and `:not`. `_id` and `_lastUpdated` are
/// resource-level and left out.
fn split_parameters(
    query: &SearchQuery,
) -> (
    Vec<&SearchParameter>,
    Vec<&SearchParameter>,
    Vec<&SearchParameter>,
) {
    let mut normal = Vec::new();
    let mut missing = Vec::new();
    let mut not_params = Vec::new();
    for param in &query.parameters {
        if matches!(param.name.as_str(), "_id" | "_lastUpdated") {
            continue;
        }
        match &param.modifier {
            Some(SearchModifier::Missing) => missing.push(param),
            Some(SearchModifier::Not) => not_params.push(param),
            _ => normal.push(param),
        }
    }
    (normal, missing, not_params)
}

/// Orders `(resource_id, keys)` pairs the way the server's
/// `{ missing0: 1, key0: <order>, missing1: 1, key1: <order>, …, _id: <order> }`
/// sort would: key by key, each in its own direction, a missing key after
/// every present one in either direction, ties on every key broken by id in
/// `id_direction`. `keys` and `directions` are parallel. Returns the ids.
fn order_sort_keys(
    mut keyed: Vec<(String, Vec<Option<Bson>>)>,
    directions: &[crate::types::SortDirection],
    id_direction: crate::types::SortDirection,
) -> Vec<String> {
    use crate::types::SortDirection;
    use std::cmp::Ordering;
    keyed.sort_by(|(id_a, keys_a), (id_b, keys_b)| {
        keys_a
            .iter()
            .zip(keys_b)
            .zip(directions)
            .map(|((key_a, key_b), direction)| match (key_a, key_b) {
                (Some(a), Some(b)) => match direction {
                    SortDirection::Ascending => compare_sort_keys(a, b),
                    SortDirection::Descending => compare_sort_keys(a, b).reverse(),
                },
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            })
            .find(|ordering| ordering.is_ne())
            .unwrap_or(Ordering::Equal)
            .then_with(|| match id_direction {
                SortDirection::Ascending => id_a.cmp(id_b),
                SortDirection::Descending => id_b.cmp(id_a),
            })
    });
    keyed.into_iter().map(|(id, _)| id).collect()
}

/// Total order over the sort-key values the search index writes: dates by
/// instant, strings byte-wise (the server's default, collation-free order),
/// numbers numerically across the integer/double representations, with
/// `-0.0` equal to `0.0` as the server orders and matches them (#2601: a
/// walk that told them apart split a group of zeros and lost its id order).
/// Mixed types within one parameter do not occur (the writer emits one field
/// per parameter type); they fall back to a fixed type rank so the order is
/// still total.
fn compare_sort_keys(a: &Bson, b: &Bson) -> std::cmp::Ordering {
    let unsigned_zero = |value: f64| if value == 0.0 { 0.0 } else { value };
    match (a, b) {
        (Bson::DateTime(x), Bson::DateTime(y)) => x.cmp(y),
        (Bson::String(x), Bson::String(y)) => x.cmp(y),
        _ => match (sort_key_as_f64(a), sort_key_as_f64(b)) {
            (Some(x), Some(y)) => unsigned_zero(x).total_cmp(&unsigned_zero(y)),
            _ => sort_key_type_rank(a)
                .cmp(&sort_key_type_rank(b))
                .then_with(|| a.to_string().cmp(&b.to_string())),
        },
    }
}

fn sort_key_as_f64(value: &Bson) -> Option<f64> {
    match value {
        Bson::Double(d) => Some(*d),
        Bson::Int32(i) => Some(f64::from(*i)),
        Bson::Int64(i) => Some(*i as f64),
        Bson::Decimal128(d) => d.to_string().parse().ok(),
        _ => None,
    }
}

fn sort_key_type_rank(value: &Bson) -> u8 {
    match value {
        Bson::Null => 0,
        Bson::Double(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Decimal128(_) => 1,
        Bson::String(_) => 2,
        Bson::DateTime(_) => 3,
        _ => 4,
    }
}

/// Collects the string `field` of every document a cursor yields. Used instead
/// of `distinct`, whose reply is one BSON document and fails once the ids
/// exceed 16 MB (about 345,000 UUID-length ids), however few rows a request
/// asks for.
async fn collect_id_set(
    mut cursor: Cursor<Document>,
    field: &str,
) -> StorageResult<HashSet<String>> {
    search_deadline::check()?;
    let mut ids = HashSet::new();
    while cursor
        .advance()
        .await
        .or_query_error("Failed to advance an id cursor")?
    {
        let document = cursor
            .deserialize_current()
            .or_query_error("Failed to deserialize an id row")?;
        if let Ok(id) = document.get_str(field) {
            ids.insert(id.to_string());
        }
    }
    Ok(ids)
}

async fn read_cursor_batch(
    cursor: &mut Cursor<Document>,
    limit: usize,
) -> StorageResult<Vec<Document>> {
    search_deadline::check()?;
    let mut docs = Vec::with_capacity(limit);
    while docs.len() < limit {
        if !cursor
            .advance()
            .await
            .or_query_error("Failed to advance cursor")?
        {
            break;
        }
        let doc = cursor
            .deserialize_current()
            .or_query_error("Failed to deserialize cursor document")?;
        docs.push(doc);
    }
    Ok(docs)
}

/// Appends a cursor condition the way `build_resource_filter` does when given
/// the cursor, keeping one `$and` level so command shapes are unchanged.
fn with_cursor_condition(mut filter: Document, condition: Option<Document>) -> Document {
    let Some(condition) = condition else {
        return filter;
    };
    if let Ok(conditions) = filter.get_array_mut("$and") {
        conditions.push(Bson::Document(condition));
        return filter;
    }
    doc! { "$and": [filter, condition] }
}

/// Drops the probe row a cursor page over-fetches (`limit(page_size + 1)`)
/// and, on a backward page, restores the requested sort order. Returns
/// `(has_next, has_previous)`.
///
/// Forward: the probe row is the last one fetched and proves a next page;
/// `has_previous` is not knowable from the rows, so the caller's
/// `forward_has_previous` (cursor present or offset > 0) is passed through.
///
/// Backward: the filter selects rows *newer* than the cursor with the sort
/// flipped, so the driver returns nearest-newer first. The probe row is still
/// the last one fetched, but it is the *farthest* from the cursor — it belongs
/// to page N-2, not to the page being returned — and it proves a previous
/// page. It must be dropped *before* `reverse()` restores the sort order:
/// popping after the reverse discards the wanted adjacent row and keeps the
/// unwanted one, shifting the window by one on every backward hop (#1057).
/// A backward hop always has a next page (the one it came from) as long as it
/// returned any row. Mirrors the SQLite and PostgreSQL backward branches
/// (#1079).
fn trim_probe_row<T>(
    rows: &mut Vec<T>,
    page_size: usize,
    previous_mode: bool,
    forward_has_previous: bool,
) -> (bool, bool) {
    if previous_mode {
        let has_previous = rows.len() > page_size;
        if has_previous {
            rows.pop();
        }
        rows.reverse();
        (!rows.is_empty(), has_previous)
    } else {
        let has_next = rows.len() > page_size;
        if has_next {
            rows.pop();
        }
        (has_next, forward_has_previous)
    }
}

/// Finds the `contained[]` entry with the given local `id` in a container's
/// content.
fn extract_contained_resource(content: &Value, local_id: &str) -> Option<Value> {
    content
        .get("contained")?
        .as_array()?
        .iter()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(local_id))
        .cloned()
}

/// One contained match: the container and, for `_containedType=contained`,
/// the local id of the contained entity.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ContainedKey {
    rtype: String,
    rid: String,
    lid: Option<String>,
}

/// A server-side page of contained matches.
struct ContainedPage {
    keys: Vec<ContainedKey>,
    /// Only when `_total` was requested.
    total: Option<u64>,
}

/// Builds a `StoredResource` for a contained resource, inheriting the
/// container's version/tenant/timestamps. Used for `_containedType=contained`.
fn build_contained_stored(
    container: &StoredResource,
    contained_type: &str,
    local_id: &str,
    content: Value,
) -> StoredResource {
    StoredResource::from_storage(
        contained_type.to_string(),
        local_id.to_string(),
        container.version_id().to_string(),
        container.tenant_id().clone(),
        content,
        container.created_at(),
        container.last_modified(),
        None,
        container.fhir_version(),
    )
}

/// The `search_index` field a parameter type's value lives in. `None` for
/// `Composite`/`Special`, which have no single value field of their own
/// (composite rows carry each sub-parameter's own field; special params like
/// `_id`/`_lastUpdated` are not stored in `search_index` at all).
pub(super) fn value_field_for(param_type: SearchParamType) -> Option<&'static str> {
    match param_type {
        SearchParamType::String => Some("value_string"),
        SearchParamType::Token => Some("value_token_code"),
        SearchParamType::Date => Some("value_date"),
        SearchParamType::Number => Some("value_number"),
        SearchParamType::Quantity => Some("value_quantity_value"),
        SearchParamType::Reference => Some("value_reference"),
        SearchParamType::Uri => Some("value_uri"),
        SearchParamType::Composite | SearchParamType::Special => None,
    }
}

/// What a parameter sort aggregates per resource: the value field, except
/// that a descending date sort reads the end of each stored range (#1391) —
/// a `Period` sorts by where it ends, as the SQL backends' `MAX` over the end
/// column. A row indexed before #1391 has no end and falls back to its start.
fn sort_key_expression(value_field: &str, direction: crate::types::SortDirection) -> Bson {
    if value_field == "value_date" && direction == crate::types::SortDirection::Descending {
        Bson::Document(doc! { "$ifNull": [format!("${VALUE_DATE_END}"), "$value_date"] })
    } else if value_field == "value_quantity_value"
        && direction == crate::types::SortDirection::Descending
    {
        // #2602: a Range sorts descending by where it ends. A row written
        // before the high was backfilled falls back to its value.
        Bson::Document(
            doc! { "$ifNull": [format!("${VALUE_QUANTITY_HIGH}"), "$value_quantity_value"] },
        )
    } else {
        Bson::String(format!("${value_field}"))
    }
}

/// The `search_index` field a sort directive reads. The writer stores
/// quantities in `value_quantity_value`, not `value_number`; mapping them to
/// the latter made every quantity sort degrade silently to id order (#1040).
/// A missing/composite/special param type falls back to `value_string`.
fn sort_value_field(directive: &crate::types::SortDirective) -> &'static str {
    directive
        .param_type
        .and_then(value_field_for)
        .unwrap_or("value_string")
}

/// Narrows a parameter sort's `$match` to the rows that carry a value for
/// one of the sort keys. A single key keeps the plain
/// `{param_name, value_field: {$ne: null}}` form, which lets the planner use
/// that parameter's partial value index.
fn add_sort_key_row_filter(filter: &mut Document, directives: &[crate::types::SortDirective]) {
    let row = |directive: &crate::types::SortDirective| {
        let value_field = sort_value_field(directive);
        doc! {
            "param_name": &directive.parameter,
            value_field: { "$ne": Bson::Null },
        }
    };
    if let [directive] = directives {
        for (name, value) in row(directive) {
            filter.insert(name, value);
        }
    } else {
        let rows: Vec<Document> = directives.iter().map(row).collect();
        filter.insert("$or", rows);
    }
}

/// The `$group` that reduces a resource's search-index rows to one key per
/// sort directive, `key0`, `key1`, …: `$min` for an ascending key and `$max`
/// for a descending one, over that directive's rows only. A resource with no
/// row for a directive gets a null key, since `$min`/`$max` ignore nulls.
/// The parameter name is wrapped in `$literal`: `_sort` names reach the
/// backend unvalidated, and a bare `$`-prefixed string in an aggregation
/// expression is a field path or variable, not a value.
fn sort_key_group(directives: &[crate::types::SortDirective]) -> Document {
    use crate::types::SortDirection;
    let mut group = doc! { "_id": "$resource_id" };
    for (index, directive) in directives.iter().enumerate() {
        let accumulator = match directive.direction {
            SortDirection::Ascending => "$min",
            SortDirection::Descending => "$max",
        };
        let value = sort_key_expression(sort_value_field(directive), directive.direction);
        group.insert(
            format!("key{index}"),
            doc! { accumulator: {
                "$cond": [
                    { "$eq": ["$param_name", { "$literal": &directive.parameter }] },
                    value,
                    Bson::Null,
                ]
            }},
        );
    }
    group
}

/// The envelope filter for a `:missing` presence check
/// (`{tenant_id, resource_type, param_name}`, matching every row `search_index`
/// carries for the parameter regardless of value), plus — when the parameter
/// type has a value field — a `{value_field: {"$ne": null}}` conjunct.
///
/// The extra conjunct is not redundant with the envelope: every generation-2
/// value index (`idx_search_*_v2`) is a *partial* index built with
/// `partialFilterExpression: {value_field: {"$exists": true}}`, so MongoDB
/// only considers it for a query it can prove is a subset of that filter.
/// The bare envelope has no predicate on any value field at all, so no
/// partial index qualifies and the planner falls back to a full scan of the
/// `(tenant_id, resource_type)` slice on `idx_search_composite` — every
/// parameter, every row of the type. Adding the value-field conjunct lets
/// the planner pick that parameter's own partial index and, since
/// `distinct_resource_ids` reads only `resource_id` (the index's trailing
/// key), serves the scan fully covered. Measured on MongoDB 7.0.40.
pub(super) fn missing_presence_filter(
    tenant_id: &str,
    resource_type: &str,
    param: &SearchParameter,
) -> Document {
    let mut filter = doc! {
        "tenant_id": tenant_id,
        "resource_type": resource_type,
        "param_name": &param.name,
    };
    if let Some(value_field) = value_field_for(param.param_type) {
        filter.insert(value_field, doc! { "$ne": Bson::Null });
    }
    filter
}

/// Metadata predicates stay on resources, alongside tenant and deletion scope.
fn missing_metadata_hint(filter: &Document) -> Option<Hint> {
    let has_missing = filter.contains_key("missing_params")
        || filter.get_array("$and").is_ok_and(|conditions| {
            conditions.iter().any(|condition| {
                condition
                    .as_document()
                    .is_some_and(|condition| missing_metadata_hint(condition).is_some())
            })
        })
        || filter.get_array("$or").is_ok_and(|conditions| {
            !conditions.is_empty()
                && conditions.iter().all(|condition| {
                    condition
                        .as_document()
                        .is_some_and(|condition| missing_metadata_hint(condition).is_some())
                })
        });
    has_missing.then(|| Hint::Name(super::schema::RESOURCES_MISSING_INDEX.to_owned()))
}

/// The hint of `resource_level_ids` for `filter`: the liveness index (#2601)
/// only when it checks chosen ids and `filter` is the scope and those ids.
/// The liveness index covers only the scope and the ids. Any other
/// resource-level predicate (`_lastUpdated`, `_id`, a stored version,
/// `missing_params`) would make the hinted read fetch every candidate
/// document, where the planner can answer from another index
/// (`idx_resources_type_scan` for `_lastUpdated`).
fn resource_level_ids_hint(
    filter: &Document,
    matched_ids: Option<&HashSet<String>>,
) -> Option<Hint> {
    let ids_only = filter
        .get_array("$and")
        .is_ok_and(|conditions| conditions.len() == 2);
    matched_ids
        .filter(|_| ids_only)
        .and_then(|_| liveness_hint())
}

/// A resource that lacks `name`: its `missing_params` lists it, or it has no
/// `missing_params` and its rows decide (`missing_fallback_stages`). A resource
/// created by a deferred Bundle has neither until its batch writes both, so it
/// still carries the `search_rows_pending` marker; it is left out rather than
/// listed as missing every parameter, as every row-driven search leaves it out
/// until then (#1975).
pub(super) fn missing_resource_condition(name: &str) -> Document {
    doc! { "$or": [
        { "missing_params": name },
        {
            "missing_params": { "$exists": false },
            SEARCH_ROWS_PENDING_FIELD: { "$exists": false },
        },
    ] }
}

/// Resources without metadata consult the existing value index.
fn missing_fallback_stages(presence: Document) -> Vec<Document> {
    vec![
        doc! { "$lookup": {
            "from": MongoBackend::SEARCH_INDEX_COLLECTION,
            "let": {
                // Indexed resource IDs are strings; false cannot match one and keeps an equality seek.
                "candidate_id": { "$cond": [
                    { "$eq": [{ "$type": "$missing_params" }, "missing"] },
                    "$id",
                    false,
                ] },
            },
            "pipeline": [
                { "$match": { "$and": [presence, {
                    "$expr": { "$eq": ["$resource_id", "$$candidate_id"] },
                }] } },
                { "$limit": 1 },
                { "$project": { "_id": 1 } },
            ],
            "as": "_hfs_missing_present",
        } },
        doc! { "$match": { "_hfs_missing_present.0": { "$exists": false } } },
        doc! { "$unset": "_hfs_missing_present" },
    ]
}

/// The fallback stages of a total that the stamped/unstamped split can
/// answer, or `None` when it cannot and today's single aggregation runs.
///
/// The split applies only when the plan scans the type with no index driver,
/// no id set was materialized, and every search criterion is a
/// metadata-answered `:missing=true` (`_id` and `_lastUpdated` are resource
/// conditions both counts carry). Then the plan's stages are exactly
/// `missing_fallback_stages`, which read only `id` and index rows, so they
/// apply to the unstamped side alone. A `:not`, `:missing=false`, unsupported
/// `:missing` or positive criterion adds lookups the stamped side would need
/// too, so such a query is left to [`split_missing_checks`] or the single
/// aggregation.
fn split_missing_stages<'a>(
    plan: Option<&'a SearchFilterPlan>,
    matched_ids: Option<&HashSet<String>>,
    query: &SearchQuery,
    missing_support: &MissingSupport,
) -> Option<&'a [Document]> {
    let Some(SearchFilterPlan::ResourceLookups {
        index_filter: None,
        stages,
    }) = plan
    else {
        return None;
    };
    if matched_ids.is_some() {
        return None;
    }
    let mut metadata_missing = 0usize;
    for param in &query.parameters {
        if missing_support.is_resource_parameter(param) {
            metadata_missing += 1;
        } else if !matches!(param.name.as_str(), "_id" | "_lastUpdated") {
            return None;
        }
    }
    // The unstamped side runs the plan's stages as-is, so they must be exactly
    // one set of fallback stages per metadata `:missing=true` parameter and
    // nothing else (a `:not` or `:missing=false` stage would be skipped by the
    // stamped count).
    if metadata_missing == 0 {
        return None;
    }
    debug_assert_eq!(
        stages.len(),
        metadata_missing * missing_fallback_stages(Document::new()).len(),
        "split totals expect only missing fallback stages"
    );
    Some(stages.as_slice())
}

/// What an exact total counts: the request's own query, or the unsorted copy
/// that stands in for a `_sort=<search parameter>` query whose matches exceed
/// the id cap (#2588). The caller says which, because the copy no longer
/// carries the sort that distinguishes the two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CountOrigin {
    /// `_summary=count`, `_total` next to a page, or `search_count`.
    Query,
    /// The total behind a parameter sort over the id cap. It keeps the
    /// single aggregation it has always run; the split counts of #2233 are
    /// not taken for it.
    ParamSortOverCap,
}

/// Whether every command a split total issues is read from the primary: the
/// database handle carries no read preference, or `primary`. A split total is
/// several commands; with any other read preference each of them could reach
/// a different member at a different point of replication, so such a
/// deployment keeps today's single command instead (#2233).
fn reads_from_primary(criteria: Option<&SelectionCriteria>) -> bool {
    matches!(
        criteria,
        None | Some(SelectionCriteria::ReadPreference(ReadPreference::Primary))
    )
}

/// The hint both split counts carry: the index is fixed, so neither count can
/// fall back to a full scan. The unstamped count and a single-name stamped
/// count have fixed bounds; with several names the stamped count is bounded
/// on one name and filters the others after the fetch, as the single
/// aggregation did.
fn missing_split_hint() -> Hint {
    Hint::Name(super::schema::RESOURCES_MISSING_INDEX.to_owned())
}

/// `(stamped, unstamped)` count pipelines. The stamped side is a bare
/// `$match` and `$count`; the unstamped side keeps the plan's stages.
fn split_missing_pipelines(
    stamped_filter: Document,
    unstamped_filter: Document,
    fallback_stages: Vec<Document>,
) -> (Vec<Document>, Vec<Document>) {
    let stamped = vec![
        doc! { "$match": stamped_filter },
        doc! { "$count": "total" },
    ];
    (
        stamped,
        unstamped_pipeline(unstamped_filter, fallback_stages),
    )
}

/// The unstamped count: the unstamped `$match`, the plan's `stages` as-is,
/// and `$count`.
fn unstamped_pipeline(unstamped_filter: Document, stages: Vec<Document>) -> Vec<Document> {
    let mut unstamped = vec![doc! { "$match": unstamped_filter }];
    unstamped.extend(stages);
    unstamped.push(doc! { "$count": "total" });
    unstamped
}

/// One split count: `pipeline` on `resources`, hinted onto the missing-params
/// index.
async fn count_split_side(db: &mongodb::Database, pipeline: Vec<Document>) -> StorageResult<u64> {
    let source = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
    let cursor = with_hint_fallback(Some(missing_split_hint()), |hint| {
        let aggregate = source.aggregate(pipeline.clone()).allow_disk_use(true);
        match hint {
            Some(hint) => aggregate.hint(hint),
            None => aggregate,
        }
    })
    .await?
    .or_query_error("Failed to count resource-filtered search results")?;
    let documents = collect_documents(cursor).await?;
    match documents.first() {
        None => Ok(0),
        Some(document) => search_plan::parse_total(document, "total"),
    }
}

/// The count pipeline of the resources a split total watches (#2233): the
/// unstamped side's filter with its unstamped conjunct (no `missing_params`,
/// no pending marker) replaced by `{missing_params: null}`. Tenant, type,
/// `is_deleted: false`, `_id` and `_lastUpdated` stay as the unstamped side
/// has them; the pending marker is dropped, so a pending resource is watched
/// too. `None` when `unstamped_filter` does not carry exactly one unstamped
/// conjunct, and the caller then answers with the single aggregation.
fn unstamped_population_pipeline(unstamped_filter: &Document) -> Option<Vec<Document>> {
    let unstamped = doc! {
        "missing_params": { "$exists": false },
        SEARCH_ROWS_PENDING_FIELD: { "$exists": false },
    };
    let mut replaced = 0usize;
    let conditions: Vec<Bson> = unstamped_filter
        .get_array("$and")
        .ok()?
        .iter()
        .map(|condition| {
            if condition.as_document() == Some(&unstamped) {
                replaced += 1;
                Bson::Document(doc! { "missing_params": Bson::Null })
            } else {
                condition.clone()
            }
        })
        .collect();
    (replaced == 1).then(|| {
        vec![
            doc! { "$match": { "$and": conditions } },
            doc! { "$count": "total" },
        ]
    })
}

/// How many resources in the scope of a split total have no `missing_params`
/// array ([`unstamped_population_pipeline`]), read before its first side,
/// between the two sides and after the second. A resource the split counts
/// twice lost its array between the stamped read and the unstamped read, and
/// one it misses gained it: either moves this number, so a total whose three
/// readings differ is discarded and the single aggregation answers instead.
/// Each reading is one `COUNT_SCAN` on `idx_resources_missing_params` (or an
/// index scan with an `_id` condition) that reads no document. The check
/// cannot see changes that cancel out inside one total: as many resources
/// entering the no-array state (an array removed, an unstamped resource
/// created) as leaving it (an array written, an unstamped resource deleted).
struct UnstampedPopulation {
    pipeline: Vec<Document>,
    first: u64,
}

impl UnstampedPopulation {
    /// The first reading, or `None` when the filter has no unstamped conjunct.
    async fn read(
        db: &mongodb::Database,
        unstamped_filter: &Document,
    ) -> StorageResult<Option<Self>> {
        let Some(pipeline) = unstamped_population_pipeline(unstamped_filter) else {
            debug_assert!(false, "split total without an unstamped conjunct");
            return Ok(None);
        };
        let first = count_split_side(db, pipeline.clone()).await?;
        Ok(Some(Self { pipeline, first }))
    }

    /// Reads the number again: whether it still equals the first reading.
    async fn unchanged(&self, db: &mongodb::Database) -> StorageResult<bool> {
        Ok(count_split_side(db, self.pipeline.clone()).await? == self.first)
    }
}

/// A mixed `:missing` total the split counts can answer (#2233 Stage 2): a
/// metadata `:missing=true` with `:not`, a metadata-supported
/// `:missing=false` or an unsupported `:missing=true`, and no other criterion.
struct MissingChecks {
    /// Each criterion's row filter and check, in plan order, taken from the
    /// plan's own stages.
    checks: Vec<(Document, search_plan::RowCheck)>,
    /// Every stage of the plan, which the unstamped count runs as-is.
    stages: Vec<Document>,
}

/// The criteria of a total the stamped/unstamped split with row checks can
/// answer, or `None` when it cannot and today's single aggregation runs.
///
/// The query must be a driverless resource-lookup plan with no materialized
/// id set, at least one metadata `:missing=true`, at least one other
/// criterion, and every other criterion one of: `:not` (not composite),
/// `:missing=false` that `missing_params` supports (a stage, not a driver),
/// `:missing=true` it does not answer (not composite). `_id` and
/// `_lastUpdated` are resource conditions both sides carry. Anything else
/// (positive criteria, chains, other `_` parameters, a stored-version filter,
/// a compartment, `_has`, `_list`) keeps the single aggregation.
///
/// The plan's stages are then checked to be exactly what the planner builds
/// for these parameters, in query order: [`missing_fallback_stages`] for each
/// metadata `:missing=true` and [`search_plan::criterion_lookup_stages`] for
/// each criterion, with the expected `$exists` direction. The row checks read
/// their filters from those stages, so the stamped side evaluates the
/// planner's own filters. Any difference fails closed.
fn split_missing_checks(
    plan: Option<&SearchFilterPlan>,
    matched_ids: Option<&HashSet<String>>,
    query: &SearchQuery,
    missing_support: &MissingSupport,
) -> Option<MissingChecks> {
    use search_plan::RowCheck;
    let Some(SearchFilterPlan::ResourceLookups {
        index_filter: None,
        stages,
    }) = plan
    else {
        return None;
    };
    if matched_ids.is_some()
        || query.fhir_version.is_some()
        || query.compartment.is_some()
        || !query.reverse_chains.is_empty()
        || !query.list.is_empty()
    {
        return None;
    }
    // Per indexed parameter, in query order: `None` for a metadata
    // `:missing=true`, the check of a criterion otherwise.
    let mut expected = Vec::new();
    for param in &query.parameters {
        if matches!(param.name.as_str(), "_id" | "_lastUpdated") {
            continue;
        }
        if param.name.starts_with('_')
            || !param.chain.is_empty()
            || !param.components.is_empty()
            || matches!(
                param.param_type,
                SearchParamType::Composite | SearchParamType::Special
            )
        {
            return None;
        }
        if missing_support.is_resource_parameter(param) {
            expected.push(None);
            continue;
        }
        let value = match param.values.as_slice() {
            [value] => Some(value.value.as_str()),
            _ => None,
        };
        expected.push(Some(match (&param.modifier, value) {
            (Some(SearchModifier::Not), _) => RowCheck::Exclude,
            (Some(SearchModifier::Missing), Some("false")) if missing_support.supports(param) => {
                RowCheck::Require
            }
            (Some(SearchModifier::Missing), Some("true")) => RowCheck::Exclude,
            _ => return None,
        }));
    }
    if !expected.iter().any(Option::is_none)
        || !expected.iter().any(Option::is_some)
        || stages.len() != expected.len() * 3
    {
        return None;
    }
    let mut checks = Vec::new();
    for (triplet, check) in stages.chunks(3).zip(expected) {
        let filter = triplet[0]
            .get_document("$lookup")
            .ok()?
            .get_array("pipeline")
            .ok()?
            .first()?
            .as_document()?
            .get_document("$match")
            .ok()?
            .get_array("$and")
            .ok()?
            .first()?
            .as_document()?
            .clone();
        match check {
            None => {
                if triplet != missing_fallback_stages(filter).as_slice() {
                    return None;
                }
            }
            Some(check) => {
                let built = search_plan::criterion_lookup_stages(
                    filter.clone(),
                    check == RowCheck::Exclude,
                );
                if triplet != built.as_slice() {
                    return None;
                }
                checks.push((filter, check));
            }
        }
    }
    Some(MissingChecks {
        checks,
        stages: stages.clone(),
    })
}

#[cfg(test)]
mod missing_metadata_hint_tests {
    use super::*;

    #[test]
    fn metadata_hint_requires_absence_in_every_cursor_alternative() {
        let absent = doc! { "missing_params": "status" };
        let scope = doc! { "tenant_id": "a", "resource_type": "Observation", "is_deleted": false };
        assert!(missing_metadata_hint(&scope).is_none());
        assert!(missing_metadata_hint(&doc! { "$and": [scope.clone(), absent.clone()] }).is_some());
        assert!(
            missing_metadata_hint(&doc! { "$or": [
                { "$and": [absent.clone(), { "id": { "$gt": "a" } }] },
                { "$and": [absent.clone(), { "id": { "$lt": "b" } }] },
            ] })
            .is_some()
        );
        assert!(missing_metadata_hint(&doc! { "$or": [absent, scope] }).is_none());
    }
}

/// A positive `_id` filter's implied resource-id universe (#1528): every
/// `_id` search value is itself an id, so a query carrying one already names
/// a finite set to check everything else against — no `search_index` scan
/// can ever need to look past it. Chains, `_has` and `_list` all resolve to
/// a plain `_id` parameter before `search()` ever runs
/// (`search/chain_resolver.rs`, `search/list_resolver.rs`), so this covers
/// those too, not just a literal `?_id=` in the URL — which is also why the
/// resolved set can realistically hold hundreds of thousands of ids, not
/// just the handful a hand-written query would carry.
///
/// Comma-separated values within one `_id` parameter are OR'd (FHIR's
/// standard comma semantics); a *repeated* `_id` parameter — `_id=a&_id=b`
/// — is the AND form and intersects with every other one seen. `_id:not`
/// and `_id:missing` are exclusionary, not a positive set to check against,
/// so a parameter with any modifier is skipped here and is left exactly as
/// today: applied only on `resources`, by `build_resource_filter`.
///
/// Returns `None` when there is no positive `_id` parameter to seed from, so
/// the caller falls back to today's behavior unchanged. A value with a
/// prefix other than `Eq` is not a valid `_id` value at all
/// (`build_resource_id_condition` rejects it with `QueryParseError`); rather
/// than guess at its meaning here, this bails out to `None` for the whole
/// query so that error is still the one the caller ultimately surfaces, from
/// the ordinary resource-level `_id` condition.
fn positive_id_seed(query: &SearchQuery) -> Option<HashSet<String>> {
    let mut seed: Option<HashSet<String>> = None;
    for param in &query.parameters {
        if param.name != "_id" || param.modifier.is_some() {
            continue;
        }
        if param.values.iter().any(|v| v.prefix != SearchPrefix::Eq) {
            return None;
        }
        let values: HashSet<String> = param.values.iter().map(|v| v.value.clone()).collect();
        seed = Some(match seed {
            Some(current) => current.intersection(&values).cloned().collect(),
            None => values,
        });
    }
    seed
}

/// The `search_index` filter naming every row that names `comp.reference` as
/// a member through any of `comp.params` (logical OR) — reference matching is
/// version-agnostic, matching the base reference or a `/_history/<vid>`
/// suffix. Shared by `compartment_resource_ids` (the unbounded compartment
/// population) and the #1528 seed-vs-compartment driver probe in
/// `matching_resource_ids`, which needs the identical shape without a
/// `resource_id` bound.
///
/// With `normalized` (the reference backfill is complete, so stored values
/// carry no `/_history/` suffix) the filter is one exact match and the
/// `_history` regex arm is dropped.
///
/// A membership that [matches nothing](CompartmentMembership::matches_nothing)
/// gets a filter that matches no row (an empty `param_name` `$in`), never one
/// that is looser than the membership: callers decide the empty case before
/// they get here, and this is the backstop (#2509).
fn compartment_membership_filter(
    tenant_id: &str,
    resource_type: &str,
    comp: &CompartmentMembership,
    normalized: bool,
) -> Document {
    let base = strip_reference_version(&comp.reference);
    let params: Vec<Bson> = if comp.matches_nothing() {
        Vec::new()
    } else {
        comp.params.iter().cloned().map(Bson::String).collect()
    };
    let mut filter = doc! {
        "tenant_id": tenant_id,
        "resource_type": resource_type,
        "param_name": { "$in": Bson::Array(params) },
    };
    if normalized {
        filter.insert("value_reference", base);
    } else {
        filter.insert(
            "$or",
            vec![
                doc! { "value_reference": base },
                doc! { "value_reference": { "$regex": format!("^{}/_history/", regex_escape(base)) } },
            ],
        );
    }
    filter
}

/// Rejects the `_contained=true|both` constraints that select *top-level*
/// resources, which a contained resource never is (#1383, #1407).
///
/// Kept as a separate gate from `matching_contained`'s per-parameter refusals
/// because these constraints live outside `query.parameters` and `both` can
/// fill a page without entering `matching_contained`. Supported composites
/// pair their components per contained entity over `search_index_contained`.
fn reject_contained_composite(query: &SearchQuery) -> StorageResult<()> {
    if query.contained == crate::types::ContainedMode::Off {
        return Ok(());
    }
    // `_has` and `_list` live outside `query.parameters` and select
    // *top-level* resources, which a contained resource never is: nothing
    // outside its container can reference it (#1383).
    for (present, name) in [
        (!query.reverse_chains.is_empty(), "_has"),
        (!query.list.is_empty(), "_list"),
    ] {
        if present {
            return Err(StorageError::Search(SearchError::QueryParseError {
                message: format!(
                    "'{name}' cannot be combined with _contained=true or both: it selects \
                     top-level resources, which a contained resource is not"
                ),
            }));
        }
    }
    // `_sort` orders by the *contained* resource's values, which
    // `matching_contained` only matches on: it lists matches by container
    // type, id and local id, after the top-level page for `both`. Refused
    // rather than answered in that order (#1407).
    if !query.sort.is_empty() {
        return Err(StorageError::Search(SearchError::QueryParseError {
            message: "'_sort' cannot be combined with _contained=true or both: sorting \
                      contained matches is not supported on MongoDB"
                .to_string(),
        }));
    }
    // In `both` mode the top-level page can be full, so matching_contained
    // may never run. Refuse composites the contained index cannot interpret
    // before either branch is executed.
    if let Some((param, reason)) = query
        .parameters
        .iter()
        .filter(|param| param.param_type == SearchParamType::Composite)
        .find_map(|param| contained_unsupported_reason(param).map(|reason| (param, reason)))
    {
        return Err(reject_contained_parameter(param, &reason));
    }
    Ok(())
}

/// Why `matching_contained` cannot apply `param`, if it cannot (#1363).
///
/// `search_index_contained` holds what the extractor found in the contained
/// resource itself, one document per value. That answers every ordinary
/// parameter, the `meta`-derived `_`-parameters and — through
/// `contained_local_id` — `_id`. It does not answer:
///
/// - `_lastUpdated`: a contained resource has no `meta.lastUpdated` of its
///   own, and the container's is not on these documents;
/// - `_text`, `_content` and the other `_`-parameters resolved against
///   `resources`, which only knows the container;
/// - chains (composite components are paired per contained entity instead);
/// - `:not` and `:missing`, which the standard path resolves as a complement
///   over *resources* (`matching_resource_ids_complement_only`), never as a
///   `search_index` filter. There is no such complement over contained
///   entities yet.
///
/// Other modifiers on ordinary parameters go to their value filter builder.
/// Composite modifiers are refused because `component_param` removes them
/// before building the typed predicates.
fn contained_unsupported_reason(param: &SearchParameter) -> Option<String> {
    if param.param_type == SearchParamType::Composite {
        if let Some(modifier) = &param.modifier {
            // component_param removes the composite modifier before building
            // typed predicates; no modifier can be honoured on this path.
            return Some(format!("the ':{modifier}' composite modifier is"));
        }
    }
    if !param.chain.is_empty() {
        return Some("chained parameters are".to_string());
    }
    if param.name == "_id" {
        return param
            .modifier
            .as_ref()
            .map(|m| format!("the ':{m}' modifier on _id is"));
    }
    if param.name.starts_with('_')
        && !matches!(
            param.name.as_str(),
            "_tag" | "_profile" | "_security" | "_source" | "_language"
        )
    {
        return Some("this parameter is".to_string());
    }
    match (&param.modifier, param.param_type) {
        (_, SearchParamType::Special) => Some("special parameters are".to_string()),
        (Some(m @ (SearchModifier::Not | SearchModifier::Missing)), _) => {
            Some(format!("the ':{m}' modifier is"))
        }
        _ => None,
    }
}

/// The error for a criterion `_contained` matching cannot apply, naming it:
/// dropping it instead would answer a wider question than the one asked.
fn reject_contained_parameter(param: &SearchParameter, reason: &str) -> StorageError {
    let message = format!(
        "search parameter '{}' cannot be combined with _contained=true or both: {reason} not \
         supported for contained resources on MongoDB",
        param.name
    );
    StorageError::Search(match param.param_type {
        SearchParamType::Composite => SearchError::InvalidComposite { message },
        _ => SearchError::QueryParseError { message },
    })
}

/// The resource-document field a cursor pages over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CursorKeysetField {
    /// `last_updated`, carried in the cursor as an RFC 3339 string.
    LastUpdated,
    /// `id`, carried as is. Unique within a `(tenant, type)` slice of the
    /// resources collection, so it needs no tie-break.
    Id,
}

impl CursorKeysetField {
    fn as_str(self) -> &'static str {
        match self {
            Self::LastUpdated => "last_updated",
            Self::Id => "id",
        }
    }
}

/// The keyset a `_cursor` compares against: the sorted field and its
/// forward direction (#1058). Mirrors the SQLite / PostgreSQL
/// `primary_keyset_key`: the sort itself is re-derived from the request's
/// `_sort` (which the `next` / `previous` links preserve), and the cursor
/// carries only the boundary value of that field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CursorKeyset {
    field: CursorKeysetField,
    direction: crate::types::SortDirection,
}

impl CursorKeyset {
    /// The keyset for `query`, or `None` when its sort cannot be keyset-paged:
    /// more than one directive, or a directive [`Self`] has no field for
    /// (a search parameter, whose key lives in the search index).
    fn for_query(query: &SearchQuery) -> Option<Self> {
        match query.sort.as_slice() {
            [] => Some(Self {
                field: CursorKeysetField::LastUpdated,
                direction: crate::types::SortDirection::Descending,
            }),
            [directive] => {
                let field = match directive.parameter.as_str() {
                    "_lastUpdated" => CursorKeysetField::LastUpdated,
                    "_id" | "id" => CursorKeysetField::Id,
                    _ => return None,
                };
                Some(Self {
                    field,
                    direction: directive.direction,
                })
            }
            _ => None,
        }
    }

    /// `resource`'s value of the keyset field, as the cursor carries it.
    fn value_of(self, resource: &StoredResource) -> CursorValue {
        match self.field {
            CursorKeysetField::LastUpdated => {
                CursorValue::String(resource.last_modified().to_rfc3339())
            }
            CursorKeysetField::Id => CursorValue::String(resource.id().to_string()),
        }
    }
}

#[async_trait]
impl SearchProvider for MongoBackend {
    #[tracing::instrument(skip_all, level = "debug", fields(total_plan = tracing::field::Empty, total_strategy = tracing::field::Empty, filter_strategy = tracing::field::Empty,
        total_filter_strategy = tracing::field::Empty, probe_requests = tracing::field::Empty, probe_reuses = tracing::field::Empty))]
    async fn search(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<SearchResult> {
        self.refresh_missing_metadata_freshness(tenant.tenant_id().as_str(), query)
            .await;
        let Some(timeout) = self
            .config()
            .search_timeout_ms
            .filter(|_| !search_deadline::is_active())
        else {
            return self.search_inner(tenant, query, RowShape::Full).await;
        };
        search_deadline::run(timeout, self.search_inner(tenant, query, RowShape::Full)).await
    }

    async fn search_ids(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<Page<String>> {
        // The resolver issues plain, unsorted single-type searches. Other
        // shapes keep the full search path rather than duplicating its
        // result shaping here.
        if !id_only_eligible(query, true) {
            return Ok(self
                .search(tenant, query)
                .await?
                .resources
                .map(|resource| resource.id().to_string()));
        }
        Ok(self
            .search_rows(tenant, query, RowShape::IdOnly)
            .await?
            .resources
            .map(|resource| resource.id().to_string()))
    }

    async fn search_reference_values(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
        reference_param: &str,
    ) -> StorageResult<Option<Vec<String>>> {
        if self.is_search_offloaded() || query.cursor.is_some() || !id_only_eligible(query, false) {
            return Ok(None);
        }
        let Some(timeout) = self
            .config()
            .search_timeout_ms
            .filter(|_| !search_deadline::is_active())
        else {
            return self
                .reference_values_inner(tenant, query, reference_param)
                .await
                .map(Some);
        };
        search_deadline::run(
            timeout,
            self.reference_values_inner(tenant, query, reference_param),
        )
        .await
        .map(Some)
    }

    async fn search_count(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<u64> {
        self.refresh_missing_metadata_freshness(tenant.tenant_id().as_str(), query)
            .await;
        let Some(timeout) = self
            .config()
            .search_timeout_ms
            .filter(|_| !search_deadline::is_active())
        else {
            return self.search_count_inner(tenant, query).await;
        };
        search_deadline::run(timeout, self.search_count_inner(tenant, query)).await
    }

    fn search_param_registry(
        &self,
        tenant: &crate::tenant::TenantContext,
    ) -> std::sync::Arc<parking_lot::RwLock<crate::search::SearchParameterRegistry>> {
        self.tenant_registry(tenant.tenant_id().as_str())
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

    /// Every parameter except a `special` one: `build_index_value_filter`
    /// refuses each, `_text` and `_content` with `501`
    /// (`TextSearchNotAvailable`) and the rest (`near`, and from R5
    /// `contains`, `section-text` and `_filter`) with `400`.
    fn serves_search_param(
        &self,
        _resource_type: &str,
        _code: &str,
        param_type: crate::types::SearchParamType,
    ) -> bool {
        param_type != crate::types::SearchParamType::Special
    }
}

impl MongoBackend {
    /// `search` with the deadline wrapper, reading rows in `shape`.
    async fn search_rows(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
        shape: RowShape,
    ) -> StorageResult<SearchResult> {
        self.refresh_missing_metadata_freshness(tenant.tenant_id().as_str(), query)
            .await;
        let Some(timeout) = self
            .config()
            .search_timeout_ms
            .filter(|_| !search_deadline::is_active())
        else {
            return self.search_inner(tenant, query, shape).await;
        };
        search_deadline::run(timeout, self.search_inner(tenant, query, shape)).await
    }

    /// [`Self::search_inner_unscoped`] with this backend's tuple-index flags
    /// as the ones a rejected tuple hint clears (#3438).
    ///
    /// The wrapped future is boxed, here and in the two wrappers below: these
    /// futures are large and nest once per chain or `_has` hop, and passing
    /// one by value into the task-local scope copied it on the stack at every
    /// hop, which overflowed a 2 MiB thread stack in unoptimized builds.
    async fn search_inner(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
        shape: RowShape,
    ) -> StorageResult<SearchResult> {
        search_access::with_tuple_index_flags(
            self.composite_tuple_index_flags().clone(),
            Box::pin(self.search_inner_unscoped(tenant, query, shape)),
        )
        .await
    }

    /// [`Self::search_count_inner_unscoped`] under the tuple-index flags, as
    /// [`Self::search_inner`].
    async fn search_count_inner(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<u64> {
        search_access::with_tuple_index_flags(
            self.composite_tuple_index_flags().clone(),
            Box::pin(self.search_count_inner_unscoped(tenant, query)),
        )
        .await
    }

    /// [`Self::reference_values_inner_unscoped`] under the tuple-index flags,
    /// as [`Self::search_inner`].
    async fn reference_values_inner(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
        reference_param: &str,
    ) -> StorageResult<Vec<String>> {
        search_access::with_tuple_index_flags(
            self.composite_tuple_index_flags().clone(),
            Box::pin(self.reference_values_inner_unscoped(tenant, query, reference_param)),
        )
        .await
    }

    /// Every reference value of `reference_param` held by the resources that
    /// match `query`, deduplicated (#2294). Matching ids are drained id-only;
    /// their values come from the reference rows of the search index, except
    /// for resources whose rows are still deferred (#1975), which are read
    /// from their bodies exactly as the resolver would.
    async fn reference_values_inner_unscoped(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
        reference_param: &str,
    ) -> StorageResult<Vec<String>> {
        let tenant_id = tenant.tenant_id().as_str();
        let db = self.get_database().await?;
        let search_index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let extractor = self.tenant_extractor(tenant_id);
        let param_def = {
            let registry = self.tenant_registry(tenant_id);
            let registry = registry.read();
            registry
                .get_param(&query.resource_type, reference_param)
                .or_else(|| registry.get_param("Resource", reference_param))
        };

        let mut page_query = query.clone();
        page_query.offset = None;
        page_query.cursor = None;
        page_query.count = Some(REFERENCE_VALUES_PAGE);
        let mut seen_cursors = HashSet::new();
        let mut values: HashSet<String> = HashSet::new();
        let max_values = crate::search::chain_resolver::max_hop_ids();
        loop {
            let page = self
                .search_rows(tenant, &page_query, RowShape::IdOnly)
                .await?;
            let got = page.resources.items.len();
            let ids: Vec<String> = page
                .resources
                .items
                .iter()
                .map(|resource| resource.id().to_string())
                .collect();
            for chunk in ids.chunks(REFERENCE_VALUES_CHUNK) {
                search_deadline::check()?;
                let mut pending: HashSet<String> = HashSet::new();
                let marked = resources
                    .find(doc! {
                        "tenant_id": tenant_id,
                        "resource_type": &query.resource_type,
                        "id": { "$in": chunk },
                        SEARCH_ROWS_PENDING_FIELD: { "$exists": true },
                    })
                    .projection(doc! { "_id": 0, "id": 1 })
                    .search_deadline()?
                    .await
                    .or_query_error("Failed to read deferred search markers")?;
                for doc in collect_documents(marked).await? {
                    if let Ok(id) = doc.get_str("id") {
                        pending.insert(id.to_string());
                    }
                }

                let indexed: Vec<&str> = chunk
                    .iter()
                    .map(String::as_str)
                    .filter(|id| !pending.contains(*id))
                    .collect();
                if !indexed.is_empty() {
                    let rows = search_index
                        .find(doc! {
                            "tenant_id": tenant_id,
                            "resource_type": &query.resource_type,
                            "resource_id": { "$in": indexed },
                            "param_name": reference_param,
                            "value_reference": { "$exists": true },
                        })
                        .projection(doc! { "_id": 0, "value_reference": 1 })
                        .search_deadline()?
                        .await
                        .or_query_error("Failed to read reference values")?;
                    for doc in collect_documents(rows).await? {
                        if let Ok(reference) = doc.get_str("value_reference") {
                            values.insert(reference.to_string());
                        }
                    }
                }

                if !pending.is_empty() {
                    let bodies = resources
                        .find(doc! {
                            "tenant_id": tenant_id,
                            "resource_type": &query.resource_type,
                            "id": { "$in": pending.iter().collect::<Vec<_>>() },
                            "is_deleted": false,
                        })
                        .search_deadline()?
                        .await
                        .or_query_error("Failed to read deferred resources")?;
                    for doc in collect_documents(bodies).await? {
                        let stored =
                            self.document_to_stored_resource(tenant, &query.resource_type, doc)?;
                        if let Some(param_def) = &param_def {
                            if let Ok(extracted) =
                                extractor.extract_for_param(stored.content(), param_def)
                            {
                                values.extend(extracted.into_iter().filter_map(
                                    |v| match v.value {
                                        crate::search::IndexValue::Reference {
                                            reference, ..
                                        } => Some(reference),
                                        _ => None,
                                    },
                                ));
                            }
                        }
                    }
                }
            }

            // The hop's ceiling, held page by page.
            if values.len() > max_values {
                return Err(crate::search::chain_resolver::hop_too_large(
                    values.len(),
                    max_values,
                ));
            }
            if !page.resources.page_info.has_next {
                break;
            }
            if got == 0 {
                return Err(internal_error(
                    "reference value drain got an empty id page with more results".to_owned(),
                ));
            }
            match page.resources.page_info.next_cursor {
                Some(cursor) if seen_cursors.insert(cursor.clone()) => {
                    page_query.cursor = Some(cursor);
                }
                _ => {
                    return Err(internal_error(
                        "reference value drain did not advance its page cursor".to_owned(),
                    ));
                }
            }
        }
        Ok(values.into_iter().collect())
    }

    async fn search_inner_unscoped(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
        shape: RowShape,
    ) -> StorageResult<SearchResult> {
        search_deadline::check()?;
        reject_contained_composite(query)?;

        // `_contained` search uses a dedicated path (separate index rows and
        // heterogeneous result types); standard search handles `_contained=false`
        // (contained rows carry the container's resource_type, so the standard
        // type-scoped filter naturally excludes them).
        if query.contained != crate::types::ContainedMode::Off {
            return self.search_contained(tenant, query).await;
        }

        self.validate_query_support(query)?;
        let _permit = self.admit_broad_search(query).await?;

        let db = self.get_database().await?;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();
        let missing_support = self.classify_missing(tenant_id, &query.resource_type, query);

        let cursor = if let Some(cursor_str) = &query.cursor {
            Some(PageCursor::decode(cursor_str).map_err(|_| {
                StorageError::Search(SearchError::InvalidCursor {
                    cursor: cursor_str.clone(),
                })
            })?)
        } else {
            None
        };

        // Keyset for cursor pagination (#1058): the default sort or a single
        // `_id` / `_lastUpdated` directive. `None` for multi-field sorts,
        // which page by offset only — no cursor is minted for them below, so
        // an inbound one can only be a client's own construction.
        let keyset = CursorKeyset::for_query(query);
        if cursor.is_some() && keyset.is_none() {
            return Err(StorageError::Search(SearchError::QueryParseError {
                message: "MongoDB cursor pagination supports the default sort or a single \
                          _id / _lastUpdated sort directive"
                    .to_string(),
            }));
        }

        let previous_mode = cursor
            .as_ref()
            .is_some_and(|c| c.direction() == CursorDirection::Previous);

        let mut probe_facts = ProbeFacts::default();
        let facts = self.execution_facts(query);
        let execution = plan_execution(query, facts);
        execution.record();

        // Only eligible estimated count summaries omit the discarded page.
        // Exact summaries retain their existing execution unchanged.
        if execution.page_total == PageTotalExecution::EstimateOnly {
            if let Some((cursor, keyset)) = cursor.as_ref().zip(keyset.as_ref()) {
                self.build_cursor_condition(cursor, keyset)?;
            }
            self.build_sort_document(query, previous_mode)?;
            let total = self
                .count_standard_with_facts(
                    tenant,
                    &db,
                    query,
                    &missing_support,
                    facts.count_selection(),
                    CountOrigin::Query,
                    &mut probe_facts,
                )
                .await?;
            probe_facts.record();
            return Ok(
                SearchResult::new(Page::new(Vec::new(), PageInfo::end().with_total(total)))
                    .with_total(total),
            );
        }

        let combine_total = execution.combines_total();
        let index_cursor_filter =
            self.build_index_cursor_filter(cursor.as_ref().zip(keyset.as_ref()))?;
        let filter_plan = self
            .resource_filter_plan(
                &db,
                tenant_id,
                query,
                &missing_support,
                execution.filter_purpose,
                execution.page_policy,
                index_cursor_filter.as_ref(),
                &mut probe_facts,
            )
            .await?;
        let param_sorted = query
            .sort
            .iter()
            .any(|d| !matches!(d.parameter.as_str(), "_id" | "_lastUpdated" | "_score"));
        // A parameter sort whose matches exceed the id-set cap may still walk
        // its sort index (#2588); it keeps the error in case it cannot.
        let (filter_plan, matched_ids, over_cap) = match self
            .plan_or_matching_ids(&db, tenant_id, query, &missing_support, filter_plan)
            .await
        {
            Err(error @ StorageError::Search(SearchError::TooManyResults { .. }))
                if param_sorted =>
            {
                (None, None, Some(error))
            }
            matched => {
                let (filter_plan, matched_ids) = matched?;
                (filter_plan, matched_ids, None)
            }
        };
        record_filter_strategy(
            "filter_strategy",
            filter_plan.as_ref(),
            execution.filter_purpose,
        );

        // Sorting by indexed search parameters (#881, #1564): the sort keys
        // live in the search index, not on the resource documents, so the
        // ordered id list is computed there and the page fetched by id.
        // Offset-paged; it has no keyset, so a cursor is already rejected above.
        // The resource id is already the last key of that order, so a final
        // `_id` directive only sets its direction. `_lastUpdated`, `_score`, or
        // `_id` anywhere else are not search-index keys and are refused.
        if param_sorted {
            let (directives, id_direction) = match query.sort.split_last() {
                Some((last, rest)) if last.parameter == "_id" => (rest, last.direction),
                _ => (
                    query.sort.as_slice(),
                    crate::types::SortDirection::Ascending,
                ),
            };
            if let Some(other) = directives
                .iter()
                .find(|d| matches!(d.parameter.as_str(), "_id" | "_lastUpdated" | "_score"))
            {
                return Err(StorageError::Search(SearchError::QueryParseError {
                    message: format!(
                        "MongoDB cannot combine _sort={} with a search-parameter sort; \
                         sort by search parameters, optionally followed by _id",
                        other.parameter
                    ),
                }));
            }
            if directives.len() > MAX_SEARCH_PARAM_SORT_KEYS {
                return Err(StorageError::Search(SearchError::QueryParseError {
                    message: format!(
                        "MongoDB supports at most {MAX_SEARCH_PARAM_SORT_KEYS} search-parameter sort keys"
                    ),
                }));
            }
            probe_facts.record();
            return self
                .search_param_sorted(
                    tenant,
                    query,
                    &missing_support,
                    &db,
                    tenant_id,
                    matched_ids,
                    over_cap,
                    directives,
                    id_direction,
                )
                .await;
        }

        // The resource scope and the cursor condition are built once: the
        // resource-order scan takes them apart, every other path takes them
        // joined.
        let scope_filter = self.build_resource_filter(
            tenant_id,
            &query.resource_type,
            query,
            &missing_support,
            matched_ids.as_ref(),
            None,
        )?;
        let cursor_condition = cursor
            .as_ref()
            .zip(keyset.as_ref())
            .map(|(cursor, keyset)| self.build_cursor_condition(cursor, keyset))
            .transpose()?;
        let filter = with_cursor_condition(scope_filter.clone(), cursor_condition.clone());

        let sort = self.build_sort_document(query, previous_mode)?;
        let page_size = query.count.unwrap_or(DEFAULT_PAGE_SIZE).max(1) as usize;

        let offset = if cursor.is_none() {
            query.offset.unwrap_or(0)
        } else {
            0
        };
        let mut combined_total = None;
        let docs = if let Some(SearchFilterPlan::ResourceBatches(plan)) = filter_plan {
            self.resource_order_page(
                &db,
                tenant_id,
                query,
                &missing_support,
                plan,
                scope_filter,
                cursor_condition,
                sort.clone(),
                offset,
                page_size,
                shape,
            )
            .await?
        } else if let Some(SearchFilterPlan::BatchedIndex(plan)) = filter_plan {
            let direction = sort.get_i32("id").map_err(|_| {
                internal_error("Batched page requires an ID sort direction".to_owned())
            })?;
            let match_filter = if combine_total {
                self.build_resource_filter(
                    tenant_id,
                    &query.resource_type,
                    query,
                    &missing_support,
                    None,
                    None,
                )?
            } else {
                filter.clone()
            };
            let matches = plan
                .execute(
                    &db,
                    match_filter,
                    if combine_total {
                        None
                    } else {
                        index_cursor_filter
                    },
                    execution.page_selection(
                        direction,
                        offset,
                        page_size + 1,
                        if combine_total {
                            cursor
                                .as_ref()
                                .zip(keyset.as_ref())
                                .map(|(cursor, keyset)| self.build_cursor_condition(cursor, keyset))
                                .transpose()?
                        } else {
                            None
                        },
                    ),
                )
                .await?;
            if combine_total {
                combined_total = Some(matches.count);
            }
            if matches.ids.is_empty() {
                Vec::new()
            } else {
                collect_documents(
                    resources
                        .find(doc! { "$and": [filter, { "id": { "$in": matches.ids } }] })
                        .optional(shape.projection(), |find, projection| {
                            find.projection(projection)
                        })
                        .search_deadline()?
                        .sort(sort)
                        .await
                        .or_query_error("Failed to fetch matched search page")?,
                )
                .await?
            }
        } else if let Some(plan) = filter_plan {
            let fetch_page = matches!(&plan, SearchFilterPlan::IndexIntersection(_));
            let SearchPipeline {
                collection,
                stages: mut pipeline,
                hint,
            } = plan.pipeline(filter, Some(sort), index_cursor_filter)?;
            if offset > 0 {
                pipeline.push(doc! { "$skip": i64::from(offset) });
            }
            pipeline.push(doc! { "$limit": (page_size + 1) as i64 });
            if fetch_page {
                pipeline.extend(SearchFilterPlan::fetch_page(
                    tenant_id,
                    &query.resource_type,
                    shape.projection(),
                ));
            } else if let Some(projection) = shape.projection() {
                pipeline.push(doc! { "$project": projection });
            }
            let source = db.collection::<Document>(collection);
            let cursor = with_hint_fallback(hint, |hint| {
                let aggregate = source.aggregate(pipeline.clone()).allow_disk_use(true);
                match hint {
                    Some(hint) => aggregate.hint(hint),
                    None => aggregate,
                }
            })
            .await?
            .or_query_error("Failed to page resource-filtered search")?;
            collect_documents(cursor).await?
        } else {
            collect_documents(
                resources
                    .find(filter)
                    .optional(shape.projection(), |find, projection| {
                        find.projection(projection)
                    })
                    .search_deadline()?
                    .sort(sort)
                    .skip(u64::from(offset))
                    .limit((page_size + 1) as i64)
                    .await
                    .or_query_error("Failed to execute MongoDB search")?,
            )
            .await?
        };

        let mut resources = docs
            .into_iter()
            .map(|doc| match shape {
                RowShape::Full => {
                    self.document_to_stored_resource(tenant, &query.resource_type, doc)
                }
                RowShape::IdOnly => self.document_to_id_row(tenant, &query.resource_type, doc),
            })
            .collect::<StorageResult<Vec<_>>>()?;

        let (has_next, has_previous) = trim_probe_row(
            &mut resources,
            page_size,
            previous_mode,
            cursor.is_some() || query.offset.unwrap_or(0) > 0,
        );

        // Cursors carry the value of the field the page is sorted on; a sort
        // with no keyset (multi-field) gets none and pages by offset, which
        // is what the REST layer's `next` link falls back to. Minting one
        // here would advertise a link the entry point above rejects (#1058).
        let next_cursor = match (&keyset, has_next) {
            (Some(k), true) => resources.last().map(|resource| {
                PageCursor::new(vec![k.value_of(resource)], resource.id()).encode()
            }),
            _ => None,
        };

        let previous_cursor = match (&keyset, has_previous) {
            (Some(k), true) => resources.first().map(|resource| {
                PageCursor::previous(vec![k.value_of(resource)], resource.id()).encode()
            }),
            _ => None,
        };

        let total = if let Some(total) = combined_total {
            record_total_strategy(if execution.page_total == PageTotalExecution::Estimated {
                "combined_index_estimate"
            } else {
                "combined_exact"
            });
            Some(total)
        } else if query.wants_total() {
            Some(
                self.count_standard_with_facts(
                    tenant,
                    &db,
                    query,
                    &missing_support,
                    facts.count_selection(),
                    CountOrigin::Query,
                    &mut probe_facts,
                )
                .await?,
            )
        } else {
            record_total_strategy("omitted");
            None
        };

        probe_facts.record();

        let page_info = PageInfo {
            next_cursor,
            previous_cursor,
            total,
            has_next,
            has_previous,
        };

        let page = Page::new(resources, page_info);
        let mut included: Vec<StoredResource> = Vec::new();

        if !query.includes.is_empty() {
            let forward: Vec<IncludeDirective> = query
                .includes
                .iter()
                .filter(|i| i.include_type == IncludeType::Include)
                .cloned()
                .collect();
            if !forward.is_empty() {
                let resolved = self
                    .resolve_forward_includes_capped(tenant, &page.items, &forward)
                    .await?;
                Self::merge_unique(&mut included, resolved);
            }

            let reverse: Vec<IncludeDirective> = query
                .includes
                .iter()
                .filter(|i| i.include_type == IncludeType::Revinclude)
                .cloned()
                .collect();
            if !reverse.is_empty() {
                let resolved = self
                    .resolve_revincludes(tenant, &page.items, &reverse)
                    .await?;
                Self::merge_unique(&mut included, resolved);
            }
        }

        Ok(SearchResult {
            resources: page,
            included,
            total,
            scores: Default::default(),
        })
    }

    async fn search_count_inner_unscoped(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<u64> {
        search_deadline::check()?;
        reject_contained_composite(query)?;
        self.validate_query_support(query)?;

        // Under `_contained` the count is of what `search` returns (#1383),
        // not of the top-level resources matching the same criteria: ask the
        // contained path for its total.
        if query.contained != crate::types::ContainedMode::Off {
            let mut counted = query.clone();
            counted.count = Some(1);
            counted.offset = None;
            counted.total = Some(crate::types::TotalMode::Accurate);
            return self
                .search_contained(tenant, &counted)
                .await?
                .total
                .ok_or_else(|| internal_error("contained search returned no total".to_string()));
        }

        let _permit = self.admit_broad_search_for(query, true).await?;
        self.count_standard(tenant, query, CountOrigin::Query).await
    }
}

#[async_trait]
impl ConditionalStorage for MongoBackend {
    fn supports_conditional(&self, interaction: crate::core::ConditionalInteraction) -> bool {
        // One declaration: the capability list the contract test pins (#1384).
        crate::core::Backend::supports(self, interaction.capability())
    }

    async fn conditional_create(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource: Value,
        search_params: &str,
        fhir_version: FhirVersion,
    ) -> StorageResult<ConditionalCreateResult> {
        let matches = self
            .find_matching_resources(tenant, resource_type, search_params)
            .await?;

        match matches.len() {
            0 => {
                let created = self
                    .create(tenant, resource_type, resource, fhir_version)
                    .await?;
                Ok(ConditionalCreateResult::Created(created))
            }
            1 => Ok(ConditionalCreateResult::Exists(
                matches.into_iter().next().expect("single match must exist"),
            )),
            n => Ok(ConditionalCreateResult::MultipleMatches(n)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn conditional_update(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource: Value,
        search_params: &str,
        upsert: bool,
        fhir_version: FhirVersion,
        if_match: &crate::core::EntityTagPrecondition,
    ) -> StorageResult<ConditionalUpdateResult> {
        let matches = self
            .find_matching_resources(tenant, resource_type, search_params)
            .await?;

        match matches.len() {
            0 => {
                // `If-Match` names a version; nothing matched, so nothing
                // can carry it and the create below must not run (#1381).
                crate::core::conditional_if_match_gate(if_match, resource_type, None)?;
                if upsert {
                    let created = self
                        .create(tenant, resource_type, resource, fhir_version)
                        .await?;
                    Ok(ConditionalUpdateResult::Created(created))
                } else {
                    Ok(ConditionalUpdateResult::NoMatch)
                }
            }
            1 => {
                // `update` compares-and-swaps on `current`'s version, the one
                // `If-Match` is evaluated against here.
                let current = matches.into_iter().next().expect("single match must exist");
                crate::core::conditional_if_match_gate(if_match, resource_type, Some(&current))?;
                let updated = self.update(tenant, &current, resource).await?;
                Ok(ConditionalUpdateResult::Updated(updated))
            }
            n => Ok(ConditionalUpdateResult::MultipleMatches(n)),
        }
    }

    async fn conditional_delete(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        search_params: &str,
        if_match: &crate::core::EntityTagPrecondition,
    ) -> StorageResult<ConditionalDeleteResult> {
        let matches = self
            .find_matching_resources(tenant, resource_type, search_params)
            .await?;

        match matches.len() {
            0 => {
                // A supplied `If-Match` fails against no match, as it does on
                // `DELETE [type]/[id]` for a missing resource.
                crate::core::conditional_if_match_gate(if_match, resource_type, None)?;
                Ok(ConditionalDeleteResult::NoMatch)
            }
            1 => {
                let current = matches.into_iter().next().expect("single match must exist");
                crate::core::conditional_if_match_gate(if_match, resource_type, Some(&current))?;
                crate::core::delete_under_precondition(self, tenant, if_match, &current).await?;
                Ok(ConditionalDeleteResult::Deleted(current))
            }
            n => Ok(ConditionalDeleteResult::MultipleMatches(n)),
        }
    }

    /// The criteria resolver the provided
    /// [`ConditionalStorage::conditional_patch`] is written in terms of
    /// (#1406).
    async fn resolve_conditional_matches(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        search_params: &str,
    ) -> StorageResult<Vec<StoredResource>> {
        self.find_matching_resources(tenant, resource_type, search_params)
            .await
    }
}

/// One composite component's scoped `search_index` filter, plus whether its
/// parsed value used the `Ne` prefix. `negated` components are
/// existence-bounded only (see `MongoBackend::composite_component_filters`),
/// so they must never be probed or chosen as a composite's driver arm —
/// `composite_driver_probe` filters on this; `composite_pair_check` uses
/// `filter` alone, same as before this flag existed.
#[derive(Debug)]
struct ComponentFilter {
    filter: Document,
    negated: bool,
}

/// The error for a composite value whose every component uses the `ne`
/// prefix. Shared by the legacy driver probe and the filter planner, so both
/// report the same message.
fn all_ne_composite_error(param_name: &str) -> StorageError {
    StorageError::Search(SearchError::InvalidComposite {
        message: format!(
            "composite value for parameter '{param_name}' has every component using the \
             'ne' prefix; MongoDB needs at least one non-'ne' component to bound \
             the search (an unbounded 'ne' arm is an existence-bounded index scan \
             with a fetch per row)"
        ),
    })
}

/// Checks a candidate batch against pre-built composite component filters:
/// `values` holds, per comma-separated value, every component's scoped
/// `search_index` filter in declaration order. For each value and component it
/// fetches `(resource_id, composite_group)` pairs bounded to `candidates`,
/// intersects them across components
/// (`composite_search::intersect_component_pairs`) and unions the surviving
/// ids across values. Shared by [`MongoBackend::composite_pair_check`] (the
/// legacy id collector and the ifNoneExist matcher) and the filter planner's
/// composite membership, so every caller sees identical semantics.
///
/// `hint` names an index to force via `Hint::Name`. Every find is bounded by
/// `resource_id: {$in: candidates}`. A rejected hint is an error, never a
/// reason to run the find unhinted.
///
/// Each find streams into its pair set, with or without a session, so memory
/// follows the pairs kept rather than the rows a component returns for up to
/// `MAX_CANDIDATE_ROWS` candidates.
async fn composite_pair_matches(
    search_index: &mongodb::Collection<Document>,
    values: &[Vec<Document>],
    candidates: &HashSet<String>,
    hint: Option<&str>,
    mut session: Option<&mut mongodb::ClientSession>,
) -> StorageResult<HashSet<String>> {
    if candidates.is_empty() {
        return Ok(HashSet::new());
    }

    let candidate_ids: Vec<Bson> = candidates.iter().cloned().map(Bson::String).collect();
    let projection = doc! { "resource_id": 1, "composite_group": 1, "_id": 0 };

    let mut matched: HashSet<String> = HashSet::new();
    for component_filters in values {
        let mut per_component_pairs: Vec<HashSet<(String, i32)>> =
            Vec::with_capacity(component_filters.len());

        for filter in component_filters {
            let bounded = doc! {
                "$and": [
                    filter.clone(),
                    { "resource_id": { "$in": candidate_ids.clone() } }
                ]
            };

            let pairs: HashSet<(String, i32)> = match session.as_deref_mut() {
                Some(s) => {
                    let mut find = search_index
                        .find(bounded)
                        .search_deadline()?
                        .projection(projection.clone());
                    if let Some(name) = hint {
                        find = find.hint(mongodb::options::Hint::Name(name.to_string()));
                    }
                    let mut cursor = find
                        .session(&mut *s)
                        .await
                        .or_query_error("Failed to query composite component rows (session)")?;
                    let mut out = HashSet::new();
                    while cursor
                        .advance(&mut *s)
                        .await
                        .or_query_error("Failed to advance composite component cursor")?
                    {
                        let doc = cursor
                            .deserialize_current()
                            .or_query_error("Failed to deserialize composite component row")?;
                        if let (Ok(rid), Ok(grp)) =
                            (doc.get_str("resource_id"), doc.get_i32("composite_group"))
                        {
                            out.insert((rid.to_string(), grp));
                        }
                    }
                    out
                }
                None => {
                    let mut find = search_index
                        .find(bounded)
                        .search_deadline()?
                        .projection(projection.clone());
                    if let Some(name) = hint {
                        find = find.hint(mongodb::options::Hint::Name(name.to_string()));
                    }
                    let mut cursor = find
                        .await
                        .or_query_error("Failed to query composite component rows")?;
                    search_deadline::check()?;
                    let mut out = HashSet::new();
                    while cursor
                        .advance()
                        .await
                        .or_query_error("Failed to advance composite component cursor")?
                    {
                        let doc = cursor
                            .deserialize_current()
                            .or_query_error("Failed to deserialize composite component row")?;
                        if let (Ok(rid), Ok(grp)) =
                            (doc.get_str("resource_id"), doc.get_i32("composite_group"))
                        {
                            out.insert((rid.to_string(), grp));
                        }
                    }
                    out
                }
            };
            per_component_pairs.push(pairs);
        }

        let value_matches = super::composite_search::intersect_component_pairs(per_component_pairs);
        matched.extend(value_matches);
    }

    Ok(matched)
}

/// One composite component's `search_index_contained` filter, scoped to
/// `(tenant_id, contained_type, param_name)` instead of
/// `(tenant_id, resource_type, param_name)`: contained rows carry the
/// *container's* `resource_type`, so scoping by the searched type would match
/// nothing. Built by [`MongoBackend::contained_composite_component_filters`].
#[derive(Debug)]
struct ContainedComponentFilter {
    filter: Document,
}

/// Builds the aggregation stages matching one composite value's entities over
/// `search_index_contained` (#1407).
///
/// Takes one value's already-scoped component filters (see
/// [`MongoBackend::contained_composite_component_filters`]) and returns the
/// stages matching every contained entity whose rows pair all components
/// within a single `composite_group`: one `$match` arm per component, tagged
/// with its `component_idx`, joined by `$unionWith`, then grouped by
/// `(resource_type, resource_id, contained_local_id, composite_group)` with
/// all component indices required, and finally collapsed to the entity shape
/// `_id = {rtype, rid, lid}` the contained pipeline groups on.
///
/// Each arm keeps its full scoped filter (tenant, contained type, parameter
/// name, typed predicate), so no arm can leak rows across tenants or
/// parameters. `Ne` components need no special casing here: their filter is
/// the same existence-bounded predicate the top-level pair check runs, and
/// these arms only ever feed the grouped pair check, never a driver probe.
/// An empty component list is a closed failure, never a vacuous match.
fn contained_composite_value_stages(
    components: &[ContainedComponentFilter],
) -> StorageResult<Vec<Document>> {
    if components.is_empty() {
        return Err(StorageError::Search(SearchError::InvalidComposite {
            message: "composite value has no components to match".to_string(),
        }));
    }
    let arm = |index: usize, filter: &Document| {
        vec![
            doc! { "$match": filter.clone() },
            doc! { "$addFields": { "component_idx": index as i32 } },
        ]
    };
    let required: Vec<Bson> = (0..components.len())
        .map(|index| Bson::Int32(index as i32))
        .collect();
    let mut first = components
        .first()
        .map(|component| arm(0, &component.filter))
        .unwrap_or_default();
    for (index, component) in components.iter().enumerate().skip(1) {
        first.push(doc! { "$unionWith": {
            "coll": MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION,
            "pipeline": arm(index, &component.filter),
        }});
    }
    first.push(doc! { "$group": {
        "_id": {
            "rtype": "$resource_type",
            "rid": "$resource_id",
            "lid": "$contained_local_id",
            "grp": "$composite_group",
        },
        "components": { "$addToSet": "$component_idx" },
    }});
    first.push(doc! { "$match": { "components": { "$all": required } } });
    first.push(doc! { "$group": {
        "_id": {
            "rtype": "$_id.rtype",
            "rid": "$_id.rid",
            "lid": "$_id.lid",
        },
    }});
    Ok(first)
}

/// Whether `missing_params` records `name` when absent. `_id` and
/// `_lastUpdated` live on every resource document and `:missing` on them
/// never reads the array, so recording them would only add index keys
/// (#2006).
pub(super) fn records_missing_metadata(name: &str) -> bool {
    !matches!(name, "_id" | "_lastUpdated")
}

/// Which `:missing` parameters of one query `missing_params` answers.
///
/// Classified once per query by [`MongoBackend::classify_missing`] and passed
/// through planning and execution, so every stage reads the same answer: one
/// registry read and one extractor per query instead of one per check, and a
/// registry reload mid-query cannot make the planner and the executor
/// disagree (#2007). The set holds the `(name, type)` pairs that pass both
/// the definition check and the pre-search freshness probe for the resource
/// type (#1999).
#[derive(Debug, Clone, Default)]
pub(super) struct MissingSupport {
    indexed: HashSet<(String, SearchParamType)>,
}

/// Which side of the `missing_params` split a resource filter selects for
/// each metadata-answered `:missing=true` parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MissingCondition {
    /// Stamped with the name, or unstamped and not pending: the disjunction
    /// every existing caller uses ([`missing_resource_condition`]).
    Either,
    /// Stamped with the name: `{missing_params: name}`, once per distinct name.
    Stamped,
    /// No `missing_params` array and no pending marker, added once.
    Unstamped,
}

impl MissingSupport {
    /// A support set answering exactly `indexed` from `missing_params`.
    #[cfg(test)]
    pub(super) fn for_tests(indexed: impl IntoIterator<Item = (String, SearchParamType)>) -> Self {
        Self {
            indexed: indexed.into_iter().collect(),
        }
    }

    /// For a query with no `:missing` parameter, or one whose parameters are
    /// all `_id` / `_lastUpdated`: nothing is answered from `missing_params`.
    pub(super) fn none() -> Self {
        Self::default()
    }

    /// Whether `param`'s `:missing` is answered from `missing_params`, for
    /// either value.
    pub(super) fn supports(&self, param: &SearchParameter) -> bool {
        self.indexed
            .contains(&(param.name.clone(), param.param_type))
    }

    /// Whether `param` is a `:missing=true` that `missing_params` answers on
    /// the resource document.
    pub(super) fn is_resource_parameter(&self, param: &SearchParameter) -> bool {
        records_missing_metadata(&param.name)
            && matches!(param.modifier, Some(SearchModifier::Missing))
            && param
                .values
                .first()
                .is_some_and(|value| value.value == "true")
            && self.supports(param)
    }
}

/// True when the query carries a predicate that lives on the resource
/// document rather than in the search index.
fn has_resource_level_params(query: &SearchQuery, missing_support: &MissingSupport) -> bool {
    // The stored FHIR version (#2254) is a field of the resource document.
    query.fhir_version.is_some()
        || query.parameters.iter().any(|p| {
            matches!(p.name.as_str(), "_id" | "_lastUpdated")
                || missing_support.is_resource_parameter(p)
        })
}

impl MongoBackend {
    /// Classifies `query`'s `:missing` parameters against `resource_type` once.
    pub(super) fn classify_missing(
        &self,
        tenant_id: &str,
        resource_type: &str,
        query: &SearchQuery,
    ) -> MissingSupport {
        // Until `idx_resources_missing_params` is built (#2001) every
        // parameter takes the value-index route, as an unsupported one does:
        // same results, no full `resources` scan, and no hint naming an
        // index that does not exist yet.
        if !self.missing_params_index_ready() {
            return MissingSupport::none();
        }
        let params: Vec<&SearchParameter> = query
            .parameters
            .iter()
            .filter(|param| matches!(param.modifier, Some(SearchModifier::Missing)))
            .collect();
        if params.is_empty() {
            return MissingSupport::none();
        }
        let definitions: Vec<_> = {
            let registry = self.tenant_registry(tenant_id);
            let registry = registry.read();
            params
                .into_iter()
                .filter_map(|param| {
                    registry
                        .get_param(resource_type, &param.name)
                        .or_else(|| {
                            helios_fhir::search::ABSTRACT_BASE_TYPES
                                .iter()
                                .find_map(|base| registry.get_param(base, &param.name))
                        })
                        .filter(|definition| definition.param_type == param.param_type)
                        .map(|definition| (param, definition))
                })
                .collect()
        };
        if definitions.is_empty() {
            return MissingSupport::none();
        }
        // Only parameters the pre-search probe found fresh (#1999).
        let Some(freshness) = self.missing_freshness(tenant_id, resource_type) else {
            return MissingSupport::none();
        };
        let extractor = self.tenant_extractor(tenant_id);
        MissingSupport {
            indexed: definitions
                .into_iter()
                .filter(|(param, definition)| {
                    freshness.allows(&param.name)
                        && extractor.supports_missing(resource_type, definition)
                })
                .map(|(param, _)| (param.name.clone(), param.param_type))
                .collect(),
        }
    }

    /// Chooses between `plan` and the candidate id set. `IndexIntersection`
    /// and `ResourceLookups` read every live resource of the type, or run one
    /// `$lookup` per driver row, so their cost follows the size of the type
    /// rather than the number of matches. They are used only when the id set
    /// exceeds `MAX_RESULT_ID_SET` and so cannot serve the search.
    async fn plan_or_matching_ids(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        query: &SearchQuery,
        missing_support: &MissingSupport,
        plan: Option<SearchFilterPlan>,
    ) -> StorageResult<(Option<SearchFilterPlan>, Option<HashSet<String>>)> {
        match plan {
            // Metadata-supported absence predicates already bound the resource
            // executor. Preserve that plan rather than materializing its full
            // ID set; ordinary type scans retain the upstream selection below.
            Some(plan)
                if !plan.scans_type()
                    || query
                        .parameters
                        .iter()
                        .any(|param| missing_support.is_resource_parameter(param)) =>
            {
                Ok((Some(plan), None))
            }
            plan => match self
                .matching_resource_ids(db, tenant_id, &query.resource_type, query, missing_support)
                .await
            {
                Ok(ids) => Ok((None, ids)),
                Err(StorageError::Search(SearchError::TooManyResults { .. })) if plan.is_some() => {
                    Ok((plan, None))
                }
                Err(error) => Err(error),
            },
        }
    }

    /// Serves a resource-order page. Dense pages keep scanning; sparse positive
    /// pages first continue within a fixed candidate budget, then try the capped
    /// ID set if still incomplete. Pages with `:missing` or `:not` keep scanning
    /// because their ID set is uncapped; oversized ID sets also resume the scan.
    #[allow(clippy::too_many_arguments)]
    async fn resource_order_page(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        query: &SearchQuery,
        missing_support: &MissingSupport,
        plan: search_plan::ResourceBatchPlan,
        scope_filter: Document,
        cursor_condition: Option<Document>,
        sort: Document,
        offset: u32,
        page_size: usize,
        shape: RowShape,
    ) -> StorageResult<Vec<Document>> {
        let resources = db.collection::<Document>(Self::RESOURCES_COLLECTION);
        let projection = shape.projection();
        let mut run = plan
            .start_page(
                db,
                scope_filter.clone(),
                cursor_condition.clone(),
                sort.clone(),
                offset,
                page_size + 1,
            )
            .await?;
        let ids = match run.sample(db).await? {
            search_plan::ResourcePageSample::Complete(ids) => ids,
            search_plan::ResourcePageSample::Dense => run.finish(db).await?,
            search_plan::ResourcePageSample::Sparse { .. }
                if search_plan::uses_complement_modifiers(query) =>
            {
                run.finish(db).await?
            }
            search_plan::ResourcePageSample::Sparse { live_matches } => {
                if let Some(ids) = run.try_finish_sparse_page(db).await? {
                    ids
                } else {
                    match self
                        .sparse_page_id_set(db, tenant_id, query, missing_support)
                        .await?
                    {
                        Some(id_set) => {
                            run.record_fallback(live_matches, id_set.len());
                            let filter = with_cursor_condition(
                                self.build_resource_filter(
                                    tenant_id,
                                    &query.resource_type,
                                    query,
                                    missing_support,
                                    Some(&id_set),
                                    None,
                                )?,
                                cursor_condition,
                            );
                            return collect_documents(
                                resources
                                    .find(filter)
                                    .optional(projection.clone(), |find, projection| {
                                        find.projection(projection)
                                    })
                                    .search_deadline()?
                                    .sort(sort)
                                    .skip(u64::from(offset))
                                    .limit((page_size + 1) as i64)
                                    .await
                                    .or_query_error("Failed to fetch resource-filtered page")?,
                            )
                            .await;
                        }
                        None => run.finish(db).await?,
                    }
                }
            }
        };
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let filter = with_cursor_condition(scope_filter, cursor_condition);
        // The ids are chosen, so the identity index answers with one seek per
        // id. Left to itself the planner could walk `idx_resources_type_scan`
        // from the cursor to the end of the type (#2601: 33k-328k keys
        // against 2k), which a sort on that index makes look cheap.
        let limit = ids.len() as i64;
        collect_documents(
            resources
                .find(doc! { "$and": [filter, { "id": { "$in": ids } }] })
                .optional(projection.clone(), |find, projection| {
                    find.projection(projection)
                })
                .search_deadline()?
                .sort(sort)
                .hint(Hint::Name(RESOURCES_IDENTITY_INDEX.to_owned()))
                .limit(limit)
                .await
                .or_query_error("Failed to fetch resource-filtered page")?,
        )
        .await
    }

    /// The matching id set for a sparse resource-order page, or `None` when it
    /// is too large for one filter and the scan should continue instead.
    async fn sparse_page_id_set(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        query: &SearchQuery,
        missing_support: &MissingSupport,
    ) -> StorageResult<Option<HashSet<String>>> {
        match self
            .matching_resource_ids(db, tenant_id, &query.resource_type, query, missing_support)
            .await
        {
            Ok(Some(ids)) if search_plan::id_set_fits_a_page_filter(&ids) => Ok(Some(ids)),
            Ok(_) => Ok(None),
            Err(StorageError::Search(SearchError::TooManyResults { .. })) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Waits for a broad-search permit when a limit is configured and `query`
    /// is potentially broad (#1748); `None` otherwise, without waiting. The
    /// permit is released when it is dropped, so a search that returns, fails
    /// or is cancelled gives it back.
    pub(super) async fn admit_broad_search(
        &self,
        query: &SearchQuery,
    ) -> StorageResult<Option<tokio::sync::SemaphorePermit<'_>>> {
        self.admit_broad_search_for(query, false).await
    }

    async fn admit_broad_search_for(
        &self,
        query: &SearchQuery,
        count_only: bool,
    ) -> StorageResult<Option<tokio::sync::SemaphorePermit<'_>>> {
        let Some(gate) = self.broad_search_gate() else {
            return Ok(None);
        };
        let broad = if count_only {
            super::search_admission::is_potentially_broad_count(query)
        } else {
            super::search_admission::is_potentially_broad(query)
        };
        if !broad {
            return Ok(None);
        }
        search_deadline::wait(gate.acquire())
            .await?
            .map(Some)
            .map_err(|_| internal_error("MongoDB broad search gate closed".to_string()))
    }

    /// Counts a standard (non-`_contained`) search. Callers have already
    /// validated the query and taken any broad-search permit.
    async fn count_standard(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
        origin: CountOrigin,
    ) -> StorageResult<u64> {
        let selection = self.execution_facts(query).count_selection();
        let mut facts = ProbeFacts::default();
        let db = self.get_database().await?;
        let missing_support =
            self.classify_missing(tenant.tenant_id().as_str(), &query.resource_type, query);
        let result = self
            .count_standard_with_facts(
                tenant,
                &db,
                query,
                &missing_support,
                selection,
                origin,
                &mut facts,
            )
            .await;
        facts.record();
        result
    }

    /// `selection` is the batched count the request's execution facts allow;
    /// `origin` says whether the split counts of #2233 may serve it.
    #[allow(clippy::too_many_arguments)]
    async fn count_standard_with_facts(
        &self,
        tenant: &TenantContext,
        db: &mongodb::Database,
        query: &SearchQuery,
        missing_support: &MissingSupport,
        selection: BatchSelection,
        origin: CountOrigin,
        facts: &mut ProbeFacts,
    ) -> StorageResult<u64> {
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let tenant_id = tenant.tenant_id().as_str();

        let filter_plan = self
            .resource_filter_plan(
                db,
                tenant_id,
                query,
                missing_support,
                SearchFilterPurpose::Count,
                NoTotalPagePolicy::Streaming,
                None,
                facts,
            )
            .await?;
        let (filter_plan, matched_ids) = self
            .plan_or_matching_ids(db, tenant_id, query, missing_support, filter_plan)
            .await?;
        record_filter_strategy(
            "total_filter_strategy",
            filter_plan.as_ref(),
            SearchFilterPurpose::Count,
        );

        let filter = self.build_resource_filter(
            tenant_id,
            &query.resource_type,
            query,
            missing_support,
            matched_ids.as_ref(),
            None,
        )?;

        // Estimates share the existing bounded count execution. Only their
        // final batch count uses index matches instead of live resources.
        if let Some(SearchFilterPlan::BatchedIndex(plan)) = filter_plan {
            record_total_strategy(match selection {
                BatchSelection::EstimatedCount => "index_estimate",
                _ => "exact_batches",
            });
            return Ok(plan.execute(db, filter, None, selection).await?.count);
        }
        // The split counts serve only the request's own query, and only when
        // all of their commands read from the primary. A split total whose
        // watched population moved while it ran (`None`) is discarded, and the
        // single aggregation below answers.
        let split = origin == CountOrigin::Query && reads_from_primary(db.selection_criteria());
        let mut split_total = None;
        if split
            && let Some(fallback_stages) = split_missing_stages(
                filter_plan.as_ref(),
                matched_ids.as_ref(),
                query,
                missing_support,
            )
        {
            record_total_strategy("exact_missing_split");
            split_total = Some(
                self.count_missing_split(
                    db,
                    tenant_id,
                    query,
                    missing_support,
                    fallback_stages.to_vec(),
                )
                .await?,
            );
        } else if split
            && let Some(checks) = split_missing_checks(
                filter_plan.as_ref(),
                matched_ids.as_ref(),
                query,
                missing_support,
            )
        {
            record_total_strategy("exact_missing_checks");
            split_total = Some(
                self.count_missing_checks(db, tenant_id, query, missing_support, checks)
                    .await?,
            );
        }
        if let Some(Some(total)) = split_total {
            return Ok(total);
        }
        if let Some(plan) = filter_plan {
            record_total_strategy("exact_aggregation");
            let SearchPipeline {
                collection,
                stages: mut pipeline,
                hint,
            } = plan.pipeline(filter, None, None)?;
            pipeline.push(doc! { "$count": "total" });
            let source = db.collection::<Document>(collection);
            let cursor = with_hint_fallback(hint, |hint| {
                let aggregate = source.aggregate(pipeline.clone()).allow_disk_use(true);
                match hint {
                    Some(hint) => aggregate.hint(hint),
                    None => aggregate,
                }
            })
            .await?
            .or_query_error("Failed to count resource-filtered search results")?;
            let documents = collect_documents(cursor).await?;
            return match documents.first() {
                None => Ok(0),
                Some(document) => search_plan::parse_total(document, "total"),
            };
        }

        record_total_strategy("exact_resources");
        resources
            .count_documents(filter)
            .search_deadline()?
            .await
            .or_query_error("Failed to count MongoDB search results")
    }

    /// Exact total of a pure metadata `:missing=true` search, as two counts
    /// over disjoint sets: resources stamped with every name (equality on
    /// `missing_params`, no per-resource lookup), and resources with no
    /// `missing_params` and no pending marker, which keep today's value-index
    /// check (`fallback_stages`) over the few unstamped resources.
    ///
    /// The two counts are separate commands read one after the other. A
    /// resource that gains or loses `missing_params` between them would be
    /// missed or counted twice, so the resources without an array are counted
    /// before, between and after them ([`UnstampedPopulation`]); when the
    /// three numbers differ the result is `None`, and the caller runs the
    /// single aggregation. It runs only when the database handle reads from
    /// the primary (no read preference, or `primary`), so every command is
    /// read from the primary; any other read preference, `primaryPreferred`
    /// included, keeps the single aggregation. No session is added.
    async fn count_missing_split(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        query: &SearchQuery,
        missing_support: &MissingSupport,
        fallback_stages: Vec<Document>,
    ) -> StorageResult<Option<u64>> {
        let filter_for = |missing| {
            self.build_resource_filter_with(
                tenant_id,
                &query.resource_type,
                query,
                missing_support,
                None,
                None,
                missing,
            )
        };
        let unstamped_filter = filter_for(MissingCondition::Unstamped)?;
        let Some(population) = UnstampedPopulation::read(db, &unstamped_filter).await? else {
            return Ok(None);
        };
        let (stamped, unstamped) = split_missing_pipelines(
            filter_for(MissingCondition::Stamped)?,
            unstamped_filter,
            fallback_stages,
        );
        let mut total = 0u64;
        for pipeline in [stamped, unstamped] {
            total += count_split_side(db, pipeline).await?;
            if !population.unchanged(db).await? {
                return Ok(None);
            }
        }
        Ok(Some(total))
    }

    /// Exact total of a mixed `:missing` search ([`split_missing_checks`]),
    /// over the same two disjoint sets as [`Self::count_missing_split`]:
    ///
    /// * stamped resources are streamed as ids on the `missing_params` index
    ///   and checked in batches against `search_index`, one membership command
    ///   per criterion and batch ([`search_plan::count_checked_stamped`]); the
    ///   fallback stages are not needed there;
    /// * unstamped, not pending resources keep every stage of the plan in one
    ///   aggregation, as the single aggregation ran them.
    ///
    /// The commands are read one after the other and are not a snapshot: a
    /// row that changes between the stream and a check is judged when it is
    /// checked, as the single aggregation judged each lookup when it ran. A
    /// stamp that changes while the total runs is caught as in
    /// [`Self::count_missing_split`]: the resources without an array are
    /// counted before the stream, after its last check and after the
    /// unstamped count, and any difference gives `None` (the caller runs the
    /// single aggregation). Every command, these counts included, runs alone.
    async fn count_missing_checks(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        query: &SearchQuery,
        missing_support: &MissingSupport,
        checks: MissingChecks,
    ) -> StorageResult<Option<u64>> {
        let filter_for = |missing| {
            self.build_resource_filter_with(
                tenant_id,
                &query.resource_type,
                query,
                missing_support,
                None,
                None,
                missing,
            )
        };
        let unstamped_filter = filter_for(MissingCondition::Unstamped)?;
        let Some(population) = UnstampedPopulation::read(db, &unstamped_filter).await? else {
            return Ok(None);
        };
        let stamped = search_plan::count_checked_stamped(
            db,
            filter_for(MissingCondition::Stamped)?,
            missing_split_hint(),
            &checks.checks,
        )
        .await?;
        if !population.unchanged(db).await? {
            return Ok(None);
        }
        let unstamped =
            count_split_side(db, unstamped_pipeline(unstamped_filter, checks.stages)).await?;
        if !population.unchanged(db).await? {
            return Ok(None);
        }
        Ok(Some(stamped + unstamped))
    }

    /// Builds every component's scoped `search_index_contained` filter for a
    /// composite parameter under `_contained` (#1407) — outer index is the
    /// (comma-OR'd) value, inner index is the component, in declaration order.
    ///
    /// Reuses [`Self::composite_component_filters`] so composite value
    /// splitting, per-type prefix handling, quantity/date/number predicates
    /// and the `{value_field: {"$ne": null}}` scoping conjunct stay on one
    /// code path. Each returned filter is then re-scoped from the top-level
    /// `(tenant_id, resource_type)` slice to the contained
    /// `(tenant_id, contained_type)` slice: `resource_type` is removed (a
    /// contained row carries its container's type, never the searched type)
    /// and the composite's own `param_name` is kept, since every component
    /// row shares it.
    /// Modifier and chain validation happens before this builder; unsupported value types are checked by
    /// `composite_component_filters`.
    fn contained_composite_component_filters(
        &self,
        tenant_id: &str,
        contained_type: &str,
        param: &SearchParameter,
    ) -> StorageResult<Vec<Vec<ContainedComponentFilter>>> {
        let per_value = self.composite_component_filters(tenant_id, contained_type, param)?;
        let mut result = Vec::with_capacity(per_value.len());
        for per_component in per_value {
            let mut rescoped = Vec::with_capacity(per_component.len());
            for component in per_component {
                let mut filter = component.filter;
                filter.remove("resource_type");
                filter.insert("tenant_id", tenant_id);
                filter.insert("contained_type", contained_type);
                filter.insert("param_name", param.name.clone());
                rescoped.push(ContainedComponentFilter { filter });
            }
            result.push(rescoped);
        }
        Ok(result)
    }

    /// Builds the aggregation stages matching one composite parameter's entities
    /// over `search_index_contained` (#1407): one value pipeline per
    /// comma-separated value (see `contained_composite_value_stages`), joined
    /// by `$unionWith` and de-duplicated by a final `$group` on `$_id`.
    ///
    /// Comma is OR: an entity matching any value matches the parameter. The
    /// final `$group` collapses entities matched by several values (e.g. an
    /// entity pairing both `A$gt5` and `B$gt5` groups) to one slot, in the
    /// same `_id = {rtype, rid, lid}` shape `matching_contained` groups on.
    /// No values is a closed failure, never a vacuous match.
    fn contained_composite_stages(
        &self,
        tenant_id: &str,
        contained_type: &str,
        param: &SearchParameter,
    ) -> StorageResult<Vec<Document>> {
        let per_value =
            self.contained_composite_component_filters(tenant_id, contained_type, param)?;
        if per_value.is_empty() {
            return Err(StorageError::Search(SearchError::InvalidComposite {
                message: format!("composite search parameter '{}' has no values", param.name),
            }));
        }
        let mut values = per_value.iter();
        let first = values
            .next()
            .map(|value| contained_composite_value_stages(value))
            .transpose()?
            .unwrap_or_default();
        let mut stages = first;
        for value in values {
            let pipeline = contained_composite_value_stages(value)?;
            stages.push(doc! { "$unionWith": {
                "coll": MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION,
                "pipeline": pipeline,
            }});
        }
        stages.push(doc! { "$group": { "_id": "$_id" } });
        Ok(stages)
    }

    /// Executes a `_contained=true|both` search (see the SQLite backend's
    /// `search_contained` for shared semantics). Returns containers (default) or
    /// contained resources (`_containedType=contained`); `both` merges top-level
    /// matches first. Paged on the server over `idx_search_contained` (#1059).
    async fn search_contained(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<SearchResult> {
        use crate::types::{ContainedMode, ContainedReturn, TotalMode};

        let db = self.get_database().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let contained_type = query.resource_type.as_str();
        self.preflight_legacy_composites(
            &db,
            tenant_id,
            contained_type,
            &query.parameters,
            true,
            None,
        )
        .await?;
        let count = query.count.unwrap_or(100).max(1) as usize;
        let offset = query.offset.unwrap_or(0) as usize;
        let want_total = query.wants_total();

        let (mut items, total) = match query.contained {
            ContainedMode::Both => {
                // Top-level matches come first, contained matches second. The
                // standard search is asked for its total so the boundary is
                // known, and each source is paged on the server.
                let mut top_query = query.clone();
                top_query.contained = ContainedMode::Off;
                top_query.contained_return = ContainedReturn::Container;
                top_query.total = Some(TotalMode::Accurate);
                let top = self.search(tenant, &top_query).await?;
                let top_total = top.total.ok_or_else(|| {
                    internal_error(
                        "standard search returned no total for _contained=both".to_string(),
                    )
                })? as usize;
                let mut items = top.resources.items;

                // A container of the searched type can also satisfy the
                // top-level query. Resolve that query's full predicate, not
                // just the current top-level page, so the contained pipeline
                // can discard overlaps before its offset and count stages.
                let top_filter = if query.contained_return == ContainedReturn::Container {
                    let missing_support =
                        self.classify_missing(tenant_id, contained_type, &top_query);
                    let matched_ids = self
                        .matching_resource_ids(
                            &db,
                            tenant_id,
                            contained_type,
                            &top_query,
                            &missing_support,
                        )
                        .await?;
                    Some(self.build_resource_filter(
                        tenant_id,
                        contained_type,
                        &top_query,
                        &missing_support,
                        matched_ids.as_ref(),
                        None,
                    )?)
                } else {
                    None
                };

                let (c_offset, c_limit) = if offset < top_total {
                    (0, count.saturating_sub(items.len()))
                } else {
                    (offset - top_total, count)
                };
                let mut contained_total = None;
                if c_limit > 0 {
                    let page = self
                        .matching_contained(
                            &db,
                            tenant_id,
                            contained_type,
                            query.contained_return,
                            query,
                            c_offset,
                            c_limit,
                            want_total,
                            top_filter.as_ref(),
                        )
                        .await?;
                    contained_total = page.total;
                    let contained = self
                        .materialize_contained(
                            &db,
                            tenant,
                            contained_type,
                            query.contained_return,
                            &page.keys,
                        )
                        .await?;
                    items.extend(contained);
                } else if want_total {
                    // No room left on this page for contained items, but the
                    // caller still wants a total: fetch the count only.
                    let page = self
                        .matching_contained(
                            &db,
                            tenant_id,
                            contained_type,
                            query.contained_return,
                            query,
                            c_offset,
                            1,
                            true,
                            top_filter.as_ref(),
                        )
                        .await?;
                    contained_total = page.total;
                }
                let total = if want_total {
                    Some(top_total as u64 + contained_total.unwrap_or(0))
                } else {
                    None
                };
                (items, total)
            }
            _ => {
                let page = self
                    .matching_contained(
                        &db,
                        tenant_id,
                        contained_type,
                        query.contained_return,
                        query,
                        offset,
                        count,
                        want_total,
                        None,
                    )
                    .await?;
                let items = self
                    .materialize_contained(
                        &db,
                        tenant,
                        contained_type,
                        query.contained_return,
                        &page.keys,
                    )
                    .await?;
                (items, page.total)
            }
        };

        items.truncate(count);
        let page = Page::new(items, PageInfo::end());
        let mut result = SearchResult::new(page);
        if let Some(t) = total {
            result = result.with_total(t);
        }
        Ok(result)
    }

    /// Resolves one server-side page of `_contained` matches over the
    /// `search_index_contained` collection (#1160), via its `idx_search_contained`
    /// index (#1059): `$match` in the index's key order,
    /// then a two-stage grouping (#1059 review N1). The first `$group` is
    /// always per contained *entity* — `{ rtype, rid, lid }` — because a
    /// multi-parameter AND (the `names: $all` `$match` that follows it) must
    /// hold within one contained entity, not across every entity a container
    /// happens to hold: grouping straight to the container would let one
    /// contained Patient matching `name=Smith` and a different contained
    /// Patient matching `gender=male` in the same container satisfy
    /// `name=Smith&gender=male` together, which is wrong. Only for the
    /// default `_containedType=container` is there a second `$group`, which
    /// collapses the surviving per-entity slots down to one slot per
    /// container (dropping `lid`) so a container is one page slot, `_total`
    /// counts containers, and a page cannot straddle a container with
    /// multiple internal matches. Then `$sort` for a stable page order, then
    /// `$skip`/`$limit`, with a `$facet` count alongside when `_total` is
    /// requested.
    ///
    /// The set of matched *names* proves every criterion held only while each
    /// name occurs once. When a name repeats (`date=ge2020&date=le2020`) the
    /// per-entity stage is instead one `$unionWith` arm per occurrence, and an
    /// entity must come back from all of them (#1362). A criterion this path
    /// cannot apply is refused, never skipped (#1363) — see
    /// [`contained_unsupported_reason`]. Composite parameters use their own
    /// grouped component checks, then join this per-occurrence intersection.
    #[allow(clippy::too_many_arguments)]
    async fn matching_contained(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        contained_type: &str,
        contained_return: crate::types::ContainedReturn,
        query: &SearchQuery,
        offset: usize,
        limit: usize,
        want_total: bool,
        exclude_top_level: Option<&Document>,
    ) -> StorageResult<ContainedPage> {
        use crate::types::ContainedReturn;
        let contained_rows =
            db.collection::<Document>(MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION);

        let mut entity_scope = doc! { "tenant_id": tenant_id, "contained_type": contained_type };
        // One entry per parameter *occurrence*; values inside an occurrence
        // are ORed by `build_search_index_filter`.
        let mut branches: Vec<Document> = Vec::new();
        let mut distinct_names: Vec<String> = Vec::new();
        let mut composite_branches: Vec<Vec<Document>> = Vec::new();
        // `_id` is the contained resource's local id, a field of every row.
        let mut id_clauses: Vec<Bson> = Vec::new();
        let mut composite_id_clauses: Vec<Bson> = Vec::new();
        for param in &query.parameters {
            if let Some(reason) = contained_unsupported_reason(param) {
                return Err(reject_contained_parameter(param, &reason));
            }
            if param.name == "_id" {
                let ids: Vec<&str> = param.values.iter().map(|v| v.value.as_str()).collect();
                id_clauses.push(Bson::Document(
                    doc! { "contained_local_id": { "$in": ids.clone() } },
                ));
                composite_id_clauses.push(Bson::Document(doc! { "_id.lid": { "$in": ids } }));
                continue;
            }
            if param.param_type == SearchParamType::Composite {
                composite_branches.push(self.contained_composite_stages(
                    tenant_id,
                    contained_type,
                    param,
                )?);
                continue;
            }
            // Reuse the standard per-param value filter, dropping the tenant /
            // resource_type scoping (handled by the pipeline's top `$match`).
            let mut branch = self.build_search_index_filter("", "", param)?;
            strip_index_scope(&mut branch, param.param_type);
            branches.push(branch);
            if !distinct_names.contains(&param.name) {
                distinct_names.push(param.name.clone());
            }
        }
        // Compartment membership is a criterion on the contained resource like
        // any other: it references the compartment through ANY of the
        // membership parameters (#1383). That one branch spans several
        // parameter names, so it is left out of `distinct_names` — which sends
        // the pipeline down the per-occurrence path below.
        if let Some(comp) = &query.compartment {
            if comp.matches_nothing() {
                // No contained resource is a member of a compartment through no
                // parameter, or of one with no reference. Answered here, after
                // the criteria above had their say on what they refuse, rather
                // than by adding no branch: with no criterion at all every
                // contained resource of the type matches (#2509).
                return Ok(ContainedPage {
                    keys: Vec::new(),
                    total: want_total.then_some(0),
                });
            }
            let base = strip_reference_version(&comp.reference);
            let params: Vec<Bson> = comp.params.iter().cloned().map(Bson::String).collect();
            // `search_index_contained` has no reference index, so only the
            // completion marker (not index readiness) gates the exact form.
            if self.references_marker_set() {
                branches.push(doc! {
                    "param_name": { "$in": Bson::Array(params) },
                    "value_reference": base,
                });
            } else {
                branches.push(doc! {
                    "param_name": { "$in": Bson::Array(params) },
                    "$or": [
                        { "value_reference": base },
                        { "value_reference": {
                            "$regex": format!("^{}/_history/", regex_escape(base))
                        }},
                    ],
                });
            }
        }
        // With no criterion at all, every contained resource of the type
        // matches (#1383): the grouping below lists each of them once.
        if !id_clauses.is_empty() {
            entity_scope.insert("$and", id_clauses);
        }
        let has_plain_branches = !branches.is_empty();

        let entity = doc! {
            "rtype": "$resource_type",
            "rid": "$resource_id",
            "lid": "$contained_local_id",
        };
        let mut pipeline = if distinct_names.len() == branches.len() {
            // Every name occurs once, so the set of names an entity matched
            // proves every branch did.
            let mut first = entity_scope;
            if !branches.is_empty() {
                first.insert(
                    "$or",
                    branches.into_iter().map(Bson::Document).collect::<Vec<_>>(),
                );
            }
            let mut stages = vec![
                doc! { "$match": first },
                // Always per entity: the AND below must hold within one
                // contained resource, not across every entity a container holds.
                doc! { "$group": {
                    "_id": entity,
                    "names": { "$addToSet": "$param_name" },
                }},
            ];
            if distinct_names.len() > 1 {
                stages.push(doc! { "$match": { "names": { "$all": distinct_names } } });
            }
            stages
        } else {
            // A name repeats (`date=ge2020&date=le2020`): one row can satisfy
            // only some of its occurrences, and the names an entity matched no
            // longer tell them apart (#1362). A branch is a query document, not
            // an aggregation expression, so it cannot tag rows in place;
            // instead each occurrence selects its entities in a pipeline of its
            // own, tagged with the occurrence's index, and an entity must come
            // back from every one of them.
            let occurrence = |index: usize, branch: Document| {
                let mut filter = entity_scope.clone();
                filter.extend(branch);
                vec![
                    doc! { "$match": filter },
                    doc! { "$group": { "_id": entity.clone() } },
                    doc! { "$addFields": { "occurrence": index as i32 } },
                ]
            };
            let required: Vec<i32> = (0..branches.len() as i32).collect();
            let mut occurrences = branches.into_iter().enumerate();
            let mut stages = occurrences
                .next()
                .map(|(index, branch)| occurrence(index, branch))
                .unwrap_or_default();
            for (index, branch) in occurrences {
                stages.push(doc! { "$unionWith": {
                    "coll": MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION,
                    "pipeline": occurrence(index, branch),
                }});
            }
            stages.push(doc! { "$group": {
                "_id": "$_id",
                "occurrences": { "$addToSet": "$occurrence" },
            }});
            stages.push(doc! { "$match": { "occurrences": { "$all": required } } });
            stages
        };
        if !composite_branches.is_empty() {
            // Each composite has already paired its components within one
            // contained entity. Intersect those entities with every plain
            // criterion, including repeated names and compartment membership.
            // `_id` is a local contained id and must constrain composite-only
            // searches too; the plain arm applies it in `entity_scope`.
            let mut occurrence_count = 0;
            if has_plain_branches {
                pipeline.push(doc! { "$addFields": { "occurrence": occurrence_count } });
                occurrence_count += 1;
            } else {
                pipeline.clear();
            }
            for mut composite in composite_branches {
                if !composite_id_clauses.is_empty() {
                    composite.push(doc! { "$match": { "$and": composite_id_clauses.clone() } });
                }
                composite.push(doc! { "$addFields": { "occurrence": occurrence_count } });
                if occurrence_count == 0 {
                    pipeline = composite;
                } else {
                    pipeline.push(doc! { "$unionWith": {
                        "coll": MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION,
                        "pipeline": composite,
                    }});
                }
                occurrence_count += 1;
            }
            let required: Vec<i32> = (0..occurrence_count).collect();
            pipeline.push(doc! { "$group": {
                "_id": "$_id",
                "occurrences": { "$addToSet": "$occurrence" },
            }});
            pipeline.push(doc! { "$match": { "occurrences": { "$all": required } } });
        }
        let sort = match contained_return {
            ContainedReturn::Container => {
                // Collapse the surviving per-entity slots to one per
                // container now that the per-entity AND has been applied.
                pipeline.push(doc! { "$group": {
                    "_id": { "rtype": "$_id.rtype", "rid": "$_id.rid" },
                }});
                if let Some(top_filter) = exclude_top_level {
                    // Check every container against the full live top-level
                    // predicate before pagination and the total facet. A
                    // different container type may use the same id, so only
                    // containers of the searched type can be overlaps.
                    pipeline.push(doc! { "$lookup": {
                        "from": MongoBackend::RESOURCES_COLLECTION,
                        "localField": "_id.rid",
                        "foreignField": "id",
                        "pipeline": [
                            { "$match": top_filter.clone() },
                            { "$limit": 1 },
                            { "$project": { "_id": 1 } },
                        ],
                        "as": "top_overlap",
                    }});
                    pipeline.push(doc! { "$match": { "$or": [
                        { "_id.rtype": { "$ne": contained_type } },
                        { "top_overlap": { "$eq": [] } },
                    ] } });
                }
                doc! { "_id.rtype": 1, "_id.rid": 1 }
            }
            ContainedReturn::Contained => doc! { "_id.rtype": 1, "_id.rid": 1, "_id.lid": 1 },
        };
        if let Some(version) = query.stored_fhir_version() {
            // A version-restricted search (#2254) keeps the slots whose live
            // container is stored under that version, before pagination and
            // the total facet. Contained rows record no version of their own:
            // a contained resource is of its container's version.
            pipeline.push(doc! { "$lookup": {
                "from": MongoBackend::RESOURCES_COLLECTION,
                "localField": "_id.rid",
                "foreignField": "id",
                "let": { "rtype": "$_id.rtype" },
                "pipeline": [
                    { "$match": {
                        "tenant_id": tenant_id,
                        "is_deleted": false,
                        "fhir_version": version,
                        "$expr": { "$eq": ["$resource_type", "$$rtype"] },
                    } },
                    { "$limit": 1 },
                    { "$project": { "_id": 1 } },
                ],
                "as": "_hfs_version_match",
            }});
            pipeline.push(doc! { "$match": { "_hfs_version_match": { "$ne": [] } } });
            pipeline.push(doc! { "$project": { "_hfs_version_match": 0 } });
        }
        pipeline.push(doc! { "$sort": sort });
        let page_stages = vec![
            doc! { "$skip": offset as i64 },
            doc! { "$limit": limit as i64 },
        ];
        if want_total {
            pipeline
                .push(doc! { "$facet": { "page": page_stages, "total": [ { "$count": "n" } ] } });
        } else {
            pipeline.extend(page_stages);
        }

        let cursor = contained_rows
            .aggregate(pipeline)
            .search_deadline()?
            .await
            .or_query_error("Failed to aggregate contained search")?;
        let docs = collect_documents(cursor).await?;

        let (page_docs, total): (Vec<Document>, Option<u64>) = if want_total {
            let facet = docs.into_iter().next().unwrap_or_default();
            let page = facet
                .get_array("page")
                .map(|a| a.iter().filter_map(|b| b.as_document().cloned()).collect())
                .unwrap_or_default();
            let n = facet
                .get_array("total")
                .ok()
                .and_then(|a| a.first())
                .and_then(|b| b.as_document())
                .and_then(|d| {
                    d.get_i64("n")
                        .ok()
                        .or_else(|| d.get_i32("n").ok().map(i64::from))
                })
                .unwrap_or(0);
            (page, Some(n.max(0) as u64))
        } else {
            (docs, None)
        };

        let mut keys = Vec::with_capacity(page_docs.len());
        for doc in page_docs {
            let Ok(id) = doc.get_document("_id") else {
                continue;
            };
            let rtype = id.get_str("rtype").unwrap_or_default().to_string();
            let rid = id.get_str("rid").unwrap_or_default().to_string();
            if rtype.is_empty() || rid.is_empty() {
                continue;
            }
            let lid = id.get_str("lid").ok().map(ToString::to_string);
            keys.push(ContainedKey { rtype, rid, lid });
        }
        Ok(ContainedPage { keys, total })
    }

    /// Fetches the containers for `keys` in one `find` on `resources`, in
    /// `keys` order, and shapes them per `contained_return`. Deleted or
    /// missing containers are skipped.
    async fn materialize_contained(
        &self,
        db: &mongodb::Database,
        tenant: &TenantContext,
        contained_type: &str,
        contained_return: crate::types::ContainedReturn,
        keys: &[ContainedKey],
    ) -> StorageResult<Vec<StoredResource>> {
        use crate::types::ContainedReturn;
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);

        let mut pairs: Vec<(String, String)> = keys
            .iter()
            .map(|k| (k.rtype.clone(), k.rid.clone()))
            .collect();
        pairs.sort();
        pairs.dedup();
        let or: Vec<Bson> = pairs
            .iter()
            .map(|(t, i)| Bson::Document(doc! { "resource_type": t, "id": i }))
            .collect();
        let cursor = resources
            .find(doc! {
                "tenant_id": tenant.tenant_id().as_str(),
                "is_deleted": { "$ne": true },
                "$or": or,
            })
            .search_deadline()?
            .hint(mongodb::options::Hint::Name(
                RESOURCES_IDENTITY_INDEX.to_string(),
            ))
            .await
            .or_query_error("Failed to fetch contained-search containers")?;
        let mut by_key: HashMap<(String, String), StoredResource> = HashMap::new();
        for doc in collect_documents(cursor).await? {
            let rtype = doc.get_str("resource_type").unwrap_or_default().to_string();
            let stored = super::storage::document_to_stored_resource(&doc, tenant, &rtype)?;
            by_key.insert(
                (stored.resource_type().to_string(), stored.id().to_string()),
                stored,
            );
        }

        let mut items = Vec::with_capacity(keys.len());
        let mut seen: HashSet<String> = HashSet::new();
        for key in keys {
            let Some(container) = by_key.get(&(key.rtype.clone(), key.rid.clone())) else {
                continue;
            };
            match contained_return {
                ContainedReturn::Container => {
                    if seen.insert(format!("{}/{}", key.rtype, key.rid)) {
                        items.push(container.clone());
                    }
                }
                ContainedReturn::Contained => {
                    let Some(local_id) = &key.lid else {
                        continue;
                    };
                    if !seen.insert(format!("{}/{}#{}", key.rtype, key.rid, local_id)) {
                        continue;
                    }
                    if let Some(c) = extract_contained_resource(container.content(), local_id) {
                        items.push(build_contained_stored(
                            container,
                            contained_type,
                            local_id,
                            c,
                        ));
                    }
                }
            }
        }
        Ok(items)
    }

    fn validate_query_support(&self, query: &SearchQuery) -> StorageResult<()> {
        if query.parameters.iter().any(|param| !param.chain.is_empty()) {
            return Err(StorageError::Search(
                SearchError::ChainedSearchNotSupported {
                    chain: "forward chain".to_string(),
                },
            ));
        }

        if !query.reverse_chains.is_empty() {
            return Err(StorageError::Search(SearchError::ReverseChainNotSupported));
        }

        for param in &query.parameters {
            // `:in`/`:not-in` are unsupported for every parameter type.
            // `:above`/`:below` are served for `uri` by `build_uri_filter`
            // (segment-aware, mirroring SQLite/Elasticsearch, #1002) and for
            // `reference` by `build_reference_filter` (the same URL/path
            // hierarchy on the stored reference, #1408) but stay rejected for
            // token: token `:above`/`:below` need terminology subsumption,
            // which is not implemented here.
            // Every modifier on a composite (#1206) is rejected here except
            // `:missing`: `composite_search::component_param` hardcodes
            // `modifier: None` when building each component's filter, so any
            // other modifier (`:not`, `:exact`, `:above`, ...) would be
            // silently dropped rather than honoured if it reached the
            // composite planner. `:not` specifically also has no defined
            // composite semantics yet — unlike token `:not`, there is no
            // single positive filter whose complement is the right answer.
            // `:missing` is the one exception: `matching_resource_ids` routes
            // it into the separate `missing` list before `normal` params
            // (which is what feeds the composite driver/pair-check planner
            // this function guards) are even considered, so it is handled by
            // `missing_presence_filter` and never reaches this composite
            // guard's concern.
            let modifier_unsupported = matches!(
                param.modifier,
                Some(SearchModifier::In) | Some(SearchModifier::NotIn)
            ) || (matches!(
                param.modifier,
                Some(SearchModifier::Above) | Some(SearchModifier::Below)
            ) && !matches!(
                param.param_type,
                SearchParamType::Uri | SearchParamType::Reference
            )) || (param.param_type == SearchParamType::Composite
                && param
                    .modifier
                    .as_ref()
                    .is_some_and(|m| !matches!(m, SearchModifier::Missing)));
            if modifier_unsupported {
                return Err(StorageError::Search(SearchError::UnsupportedModifier {
                    modifier: param
                        .modifier
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_default(),
                    param_type: param.param_type.to_string(),
                }));
            }

            // `_id`/`_lastUpdated` are lowered outside the generic modifier
            // dispatch (see `build_resource_id_condition` /
            // `build_resource_last_updated_conditions`), which only knows
            // how to honour a narrow set of modifiers on them. Reject
            // anything else explicitly here rather than letting it fall
            // through to a builder that would silently misinterpret it
            // (#1055).
            let metadata_param_honoured = match param.name.as_str() {
                "_id" => matches!(
                    param.modifier,
                    None | Some(SearchModifier::Not) | Some(SearchModifier::Missing)
                ),
                "_lastUpdated" => {
                    matches!(param.modifier, None | Some(SearchModifier::Missing))
                }
                _ => true,
            };
            if !metadata_param_honoured {
                return Err(StorageError::Search(SearchError::UnsupportedModifier {
                    modifier: param
                        .modifier
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_default(),
                    param_type: param.param_type.to_string(),
                }));
            }
        }

        // The shared date gate: the same values are invalid here as on every
        // other backend, reported the same way (#1295).
        crate::search::validate_date_values(query)?;
        // And its numeric sibling (#1340).
        crate::search::validate_numeric_values(query)?;
        // And a value that is empty, or has an empty alternative: `family=Zzz,`
        // is a prefix match on `""`, which is every family name (#1380).
        crate::search::validate_value_presence(query)?;
        // And a composite value with the wrong number of `$`-separated
        // parts, refused here as on every other backend (#1236).
        crate::search::validate_composite_values(query)?;
        // And a uri or reference `:above` value whose parents, each looked up
        // by name, would be a list out of proportion to the request (#4000).
        crate::search::validate_uri_above_values(query)
    }

    /// Search with `_sort` on one or more indexed parameters (#881, #1564):
    /// pages over the id ordering computed in the search index, then fetches
    /// the page by id and restores the order. Offset-paginated; no page
    /// cursors are issued — cursor pagination with a custom sort is rejected
    /// at the entry point.
    ///
    /// The rows, `has_next` and `total` of one page all derive from a single
    /// id sequence: the ordering, narrowed by the search-index matches and by
    /// the resource-level predicates (`_id`, `_lastUpdated`, live-only) that
    /// `resource_level_ids` resolves (#1056).
    #[allow(clippy::too_many_arguments)]
    async fn search_param_sorted(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
        missing_support: &MissingSupport,
        db: &mongodb::Database,
        tenant_id: &str,
        matched_ids: Option<HashSet<String>>,
        over_cap: Option<StorageError>,
        directives: &[crate::types::SortDirective],
        id_direction: crate::types::SortDirection,
    ) -> StorageResult<SearchResult> {
        // Any filtered sort resolves its candidate set through the resources
        // collection: that folds in the resource-level predicates (`_id`,
        // `_lastUpdated`) AND makes the set live-only by construction, so a
        // stale search-index row can never occupy a page slot (#1056/#1040).
        // With no filter at all the ordering is computed over the whole type.
        // Matches over the id-set cap have no set; they walk the sort index
        // when it can serve them, and answer the error otherwise (#2588).
        let candidates = match (over_cap, matched_ids) {
            (Some(error), _) if !self.walks_param_sort(directives) => return Err(error),
            (Some(_), _) => SortCandidates::OverCap,
            (None, Some(set)) if set.is_empty() => SortCandidates::Matched(set),
            (None, Some(set)) => SortCandidates::Matched(
                self.resource_level_ids(
                    db,
                    tenant_id,
                    &query.resource_type,
                    query,
                    missing_support,
                    Some(&set),
                )
                .await?,
            ),
            (None, None) if has_resource_level_params(query, missing_support) => match self
                .resource_level_ids(
                    db,
                    tenant_id,
                    &query.resource_type,
                    query,
                    missing_support,
                    None,
                )
                .await
            {
                Err(StorageError::Search(SearchError::TooManyResults { .. }))
                    if self.walks_param_sort(directives) =>
                {
                    SortCandidates::OverCap
                }
                resolved => SortCandidates::Matched(resolved?),
            },
            (None, None) => SortCandidates::Type,
        };

        let page_size = query.count.unwrap_or(100).max(1) as usize;
        let offset = query.offset.unwrap_or(0) as usize;
        let has_previous = offset > 0;
        let mut total: Option<u64> = None;
        let mut page_ids: Vec<String> = match candidates {
            // No filter at all: these sorts have no cursor, so the offset is
            // the only way to page and it is bounded by the id-set cap
            // (#2285). Only the window is computed, never the whole type.
            SortCandidates::Type => {
                let reach = offset.saturating_add(page_size);
                if reach > result_id_cap() {
                    return Err(StorageError::Search(SearchError::TooManyResults {
                        count: reach,
                        max: result_id_cap(),
                    }));
                }
                if query.wants_total() {
                    total = Some(
                        self.count_live_resources(db, tenant_id, &query.resource_type)
                            .await?,
                    );
                }
                // The covered walk is cheaper than grouping at every offset
                // the cap allows (#2601); it answers `None`, and the grouped
                // aggregate the page, when an equal-key group is too long to
                // finish or its index was dropped while running.
                let walked = if self.walks_unfiltered_param_sort(directives) {
                    self.unfiltered_param_sort_walk(
                        db,
                        tenant_id,
                        query,
                        missing_support,
                        &directives[0],
                        id_direction,
                        offset,
                        page_size + 1,
                    )
                    .await?
                } else {
                    None
                };
                match walked {
                    Some(ids) => ids,
                    None => {
                        self.param_sorted_window(
                            db,
                            tenant_id,
                            &query.resource_type,
                            directives,
                            id_direction,
                            offset,
                            page_size + 1,
                        )
                        .await?
                    }
                }
            }
            // Bounded by the cap like the unfiltered window. The order does
            // not change the count, so the total is the unsorted query's,
            // which a query plan may count without collecting ids.
            SortCandidates::OverCap => {
                let reach = offset.saturating_add(page_size);
                if reach > result_id_cap() {
                    return Err(StorageError::Search(SearchError::TooManyResults {
                        count: reach,
                        max: result_id_cap(),
                    }));
                }
                if query.wants_total() {
                    let mut unsorted = query.clone();
                    unsorted.sort.clear();
                    total = Some(
                        self.count_standard(tenant, &unsorted, CountOrigin::ParamSortOverCap)
                            .await?,
                    );
                }
                self.param_sorted_filtered_window(
                    db,
                    tenant_id,
                    query,
                    missing_support,
                    &directives[0],
                    id_direction,
                    offset,
                    page_size + 1,
                )
                .await?
            }
            SortCandidates::Matched(allowed) => {
                // Nothing can match: skip the ordering aggregation entirely.
                let ordered: Vec<String> = if allowed.is_empty() {
                    Vec::new()
                } else {
                    self.param_sorted_ids(
                        db,
                        tenant_id,
                        &query.resource_type,
                        directives,
                        id_direction,
                        &allowed,
                    )
                    .await?
                };
                // `ordered` is exactly the sequence the page is cut from, so
                // its length is the total by construction.
                if query.wants_total() {
                    total = Some(ordered.len() as u64);
                }
                ordered
                    .into_iter()
                    .skip(offset)
                    .take(page_size + 1)
                    .collect()
            }
        };
        let has_next = page_ids.len() > page_size;
        page_ids.truncate(page_size);

        // Fetch the page's documents and restore the computed order.
        let id_set: HashSet<String> = page_ids.iter().cloned().collect();
        let filter = self.build_resource_filter(
            tenant_id,
            &query.resource_type,
            query,
            missing_support,
            Some(&id_set),
            None,
        )?;
        let resources_coll = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        // An empty page has no bodies to read: skip the round trip (#2601).
        let docs = if id_set.is_empty() {
            Vec::new()
        } else {
            collect_documents(
                resources_coll
                    .find(filter)
                    .search_deadline()?
                    .await
                    .or_query_error("Failed to execute MongoDB search")?,
            )
            .await?
        };
        let mut by_id: std::collections::HashMap<String, StoredResource> = docs
            .into_iter()
            .map(|doc| self.document_to_stored_resource(tenant, &query.resource_type, doc))
            .collect::<StorageResult<Vec<_>>>()?
            .into_iter()
            .map(|r| (r.id().to_string(), r))
            .collect();
        let resources: Vec<StoredResource> =
            page_ids.iter().filter_map(|id| by_id.remove(id)).collect();

        let page_info = PageInfo {
            next_cursor: None,
            previous_cursor: None,
            total,
            has_next,
            has_previous,
        };
        let page = Page::new(resources, page_info);

        let mut included: Vec<StoredResource> = Vec::new();
        if !query.includes.is_empty() {
            let forward: Vec<IncludeDirective> = query
                .includes
                .iter()
                .filter(|i| i.include_type == IncludeType::Include)
                .cloned()
                .collect();
            if !forward.is_empty() {
                let resolved = self
                    .resolve_forward_includes_capped(tenant, &page.items, &forward)
                    .await?;
                Self::merge_unique(&mut included, resolved);
            }
            let reverse: Vec<IncludeDirective> = query
                .includes
                .iter()
                .filter(|i| i.include_type == IncludeType::Revinclude)
                .cloned()
                .collect();
            if !reverse.is_empty() {
                let resolved = self
                    .resolve_revincludes(tenant, &page.items, &reverse)
                    .await?;
                Self::merge_unique(&mut included, resolved);
            }
        }

        Ok(SearchResult {
            resources: page,
            included,
            total,
            scores: Default::default(),
        })
    }

    /// Ids of the live resources that satisfy the resource-level predicates
    /// (`_id`, `_lastUpdated`) within `matched_ids` — also the liveness
    /// filter for every filtered parameter sort. This is the same predicate
    /// `search_count` counts, so a page cut from this set and its `total`
    /// agree by construction (#1056).
    async fn resource_level_ids(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        query: &SearchQuery,
        missing_support: &MissingSupport,
        matched_ids: Option<&HashSet<String>>,
    ) -> StorageResult<HashSet<String>> {
        let filter = self.build_resource_filter(
            tenant_id,
            resource_type,
            query,
            missing_support,
            matched_ids,
            None,
        )?;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        // With ids to check, one reply for the whole `$in` instead of 101 rows
        // and a getMore, read from the keys of the liveness index (#2601).
        let batch = matched_ids.map(|ids| in_reply_rows(ids.len()));
        let hint = resource_level_ids_hint(&filter, matched_ids);
        let cursor = with_hint_fallback(hint, |hint| {
            let mut find = resources
                .find(filter.clone())
                .projection(doc! { "_id": 0, "id": 1 })
                .limit(result_id_cap() as i64 + 1);
            if let Some(batch) = batch {
                find = find.batch_size(batch);
            }
            match hint {
                Some(hint) => find.hint(hint),
                None => find,
            }
        })
        .await?
        .or_query_error("Failed to resolve _id/_lastUpdated filters")?;
        let ids = collect_id_set(cursor, "id").await?;
        if ids.len() > result_id_cap() {
            return Err(StorageError::Search(SearchError::TooManyResults {
                count: ids.len(),
                max: result_id_cap(),
            }));
        }
        Ok(ids)
    }

    /// The number of live resources of the type: the total of an unfiltered
    /// parameter sort, whose ordering is never materialized.
    async fn count_live_resources(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
    ) -> StorageResult<u64> {
        db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION)
            .count_documents(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "is_deleted": false,
            })
            .search_deadline()?
            .hint(Hint::Name(RESOURCES_TYPE_SCAN_INDEX.to_owned()))
            .await
            .or_query_error("Failed to count live resources")
    }

    /// Distinct `resource_id`s in the search index matching `filter`, grouped
    /// by an aggregation and streamed through a cursor (see [`collect_id_set`]).
    async fn distinct_resource_ids(
        &self,
        search_index: &mongodb::Collection<Document>,
        filter: Document,
    ) -> StorageResult<HashSet<String>> {
        let cursor = search_index
            .aggregate(vec![
                doc! { "$match": filter },
                doc! { "$group": { "_id": "$resource_id" } },
            ])
            .search_deadline()?
            .allow_disk_use(true)
            .await
            .or_query_error("Failed to query search_index")?;
        collect_id_set(cursor, "_id").await
    }

    /// Resource ids ordered by one or more indexed search parameters (#881,
    /// #1564), compared key by key in the order the directives give them.
    /// Each key is grouped per resource in the search index, taking the
    /// smallest value for an ascending key and the largest for a descending
    /// one (the SQL backends' MIN/MAX). A resource without a value for a key
    /// sorts after every resource with one, for that key, in either
    /// direction; resources that tie on every key use `id_direction`, including
    /// those with no value for any key, which come last.
    ///
    /// With `allowed` — the ids the query matched — the aggregation is
    /// bounded to that set (`resource_id: {$in: chunk}`, hinted onto
    /// `idx_search_composite`) and the keys are ordered client-side, so the
    /// cost is proportional to the result set rather than to the resource
    /// type (#1040). With no filter at all, `param_sorted_window` serves the
    /// page instead.
    #[allow(clippy::too_many_arguments)]
    async fn param_sorted_ids(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        directives: &[crate::types::SortDirective],
        id_direction: crate::types::SortDirection,
        allowed: &HashSet<String>,
    ) -> StorageResult<Vec<String>> {
        use crate::types::SortDirection;

        let search_index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        let directions: Vec<SortDirection> = directives.iter().map(|d| d.direction).collect();
        let key_names: Vec<String> = (0..directives.len()).map(|i| format!("key{i}")).collect();

        // Bounded path (#1040): one `$match`+`$group` per chunk of the
        // candidate set, then order the keys client-side. Chunks are cut
        // from a sorted view of the set so the sequence of commands is
        // deterministic for a given query.
        let mut candidates: Vec<&String> = allowed.iter().collect();
        candidates.sort();
        let mut keys_by_id: HashMap<String, Vec<Option<Bson>>> =
            HashMap::with_capacity(allowed.len());
        for chunk in candidates.chunks(SORT_ID_CHUNK) {
            let ids: Vec<Bson> = chunk.iter().map(|id| Bson::String((*id).clone())).collect();
            let mut row_filter = doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "resource_id": { "$in": Bson::Array(ids) },
            };
            add_sort_key_row_filter(&mut row_filter, directives);
            let pipeline = vec![
                doc! { "$match": row_filter },
                doc! { "$group": sort_key_group(directives) },
            ];
            let cursor = search_index
                .aggregate(pipeline)
                .search_deadline()?
                .allow_disk_use(true)
                .hint(mongodb::options::Hint::Name(
                    SEARCH_COMPOSITE_INDEX.to_string(),
                ))
                .await
                .or_query_error("Failed to sort by search parameter")?;
            for d in collect_documents(cursor).await? {
                if let Ok(id) = d.get_str("_id") {
                    let keys = key_names
                        .iter()
                        .map(|name| d.get(name).filter(|key| **key != Bson::Null).cloned())
                        .collect();
                    keys_by_id.insert(id.to_string(), keys);
                }
            }
        }
        // A candidate with no row for any key has no value for every
        // key, which orders it last in id order.
        let keyed: Vec<(String, Vec<Option<Bson>>)> = allowed
            .iter()
            .map(|id| {
                let keys = keys_by_id
                    .remove(id)
                    .unwrap_or_else(|| vec![None; directives.len()]);
                (id.clone(), keys)
            })
            .collect();
        // `allowed` is live-only by construction — `search_param_sorted`
        // resolves every filtered candidate set through the resources
        // collection with `is_deleted: false` — so no liveness pass is
        // needed here.
        Ok(order_sort_keys(keyed, &directions, id_direction))
    }

    /// One page window of a parameter sort with no filter at all: the ids at
    /// positions `offset..offset + take` of the sequence `param_sorted_ids`
    /// would produce for the whole type, without building that sequence
    /// (#2285). Resources with a value for some sort key come first, cut
    /// from a server-side top-k; resources with none follow in id order and
    /// are read only when the window reaches them. The caller bounds
    /// `offset + take` by the id-set cap.
    #[allow(clippy::too_many_arguments)]
    async fn param_sorted_window(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        directives: &[crate::types::SortDirective],
        id_direction: crate::types::SortDirection,
        offset: usize,
        take: usize,
    ) -> StorageResult<Vec<String>> {
        let end = offset.saturating_add(take);
        let cap = result_id_cap();
        let mut limit = end.max(1);
        // Keyed ids in sort order, live only, and whether they are all of them.
        let (keyed, keyed_complete) = loop {
            let rows = self
                .top_param_sorted_ids(
                    db,
                    tenant_id,
                    resource_type,
                    directives,
                    id_direction,
                    limit,
                )
                .await?;
            let returned = rows.len();
            let live = self
                .live_ids_among(
                    db,
                    tenant_id,
                    resource_type,
                    &rows.iter().cloned().collect(),
                )
                .await?;
            let live_rows: Vec<String> = rows.into_iter().filter(|id| live.contains(id)).collect();
            let complete = returned < limit;
            if complete || live_rows.len() >= end {
                break (live_rows, complete);
            }
            // Stale search rows (#1056) crowded the top-k: ask for more.
            if limit > cap.saturating_mul(2) {
                return Err(StorageError::Search(SearchError::TooManyResults {
                    count: limit,
                    max: cap,
                }));
            }
            limit = limit.saturating_mul(2);
        };

        let mut window: Vec<String> = keyed.iter().skip(offset).take(take).cloned().collect();
        if window.len() < take && keyed_complete {
            let tail_skip = offset.saturating_sub(keyed.len());
            let tail = self
                .unkeyed_live_ids(
                    db,
                    tenant_id,
                    resource_type,
                    &keyed.iter().cloned().collect(),
                    id_direction,
                    tail_skip,
                    take - window.len(),
                )
                .await?;
            window.extend(tail);
        }
        Ok(window)
    }

    /// The first `limit` resource ids of the whole type that have a value for
    /// some sort key, in sort order. The `$limit` after the `$sort` lets
    /// MongoDB keep only the top `limit` rows. The ids may include resources
    /// that are no longer live; the caller checks them.
    async fn top_param_sorted_ids(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        directives: &[crate::types::SortDirective],
        id_direction: crate::types::SortDirection,
        limit: usize,
    ) -> StorageResult<Vec<String>> {
        use crate::types::SortDirection;

        let search_index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        // `missingN` puts a resource without a value for key N after those
        // with one in either direction; MongoDB would otherwise sort a null
        // key first when ascending.
        let mut row_filter = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
        };
        add_sort_key_row_filter(&mut row_filter, directives);
        let mut missing = Document::new();
        let mut sort = Document::new();
        for (index, directive) in directives.iter().enumerate() {
            let key = format!("key{index}");
            missing.insert(
                format!("missing{index}"),
                doc! { "$cond": [{ "$eq": [format!("${key}"), Bson::Null] }, 1, 0] },
            );
            sort.insert(format!("missing{index}"), 1);
            sort.insert(
                key,
                match directive.direction {
                    SortDirection::Ascending => 1,
                    SortDirection::Descending => -1,
                },
            );
        }
        sort.insert(
            "_id",
            match id_direction {
                SortDirection::Ascending => 1,
                SortDirection::Descending => -1,
            },
        );
        let pipeline = vec![
            doc! { "$match": row_filter },
            doc! { "$group": sort_key_group(directives) },
            doc! { "$addFields": missing },
            doc! { "$sort": sort },
            doc! { "$limit": limit as i64 },
            doc! { "$project": { "_id": 1 } },
        ];
        let cursor = search_index
            .aggregate(pipeline)
            .search_deadline()?
            .allow_disk_use(true)
            .await
            .or_query_error("Failed to sort by search parameter")?;
        let docs = collect_documents(cursor).await?;
        Ok(docs
            .into_iter()
            .filter_map(|d| d.get_str("_id").ok().map(ToString::to_string))
            .collect())
    }

    /// Skips `skip` and then returns up to `take` live resource ids of the
    /// type that have no value for any sort key, in id order (reversed when
    /// `id_direction` is descending). Walks the live resources by id in
    /// batches and drops those in `keyed`, the complete set of live
    /// resources that have a sort key, so no query is made per batch and
    /// memory stays bounded by `skip + take`.
    #[allow(clippy::too_many_arguments)]
    async fn unkeyed_live_ids(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        keyed: &HashSet<String>,
        id_direction: crate::types::SortDirection,
        skip: usize,
        take: usize,
    ) -> StorageResult<Vec<String>> {
        use crate::types::SortDirection;

        let wanted = skip.saturating_add(take);
        // Small windows read one 512-id batch; a deep one reads fewer, larger
        // batches. Setting the cursor's batch size also stops the server from
        // sending most of the type in its first reply.
        let batch_size = wanted.clamp(CANDIDATE_BATCH_SIZE, SORT_ID_CHUNK);
        let mut cursor = db
            .collection::<Document>(MongoBackend::RESOURCES_COLLECTION)
            .find(doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "is_deleted": false,
            })
            .search_deadline()?
            .projection(doc! { "_id": 0, "id": 1 })
            .sort(doc! { "id": match id_direction {
                SortDirection::Ascending => 1,
                SortDirection::Descending => -1,
            } })
            .hint(Hint::Name(RESOURCES_IDENTITY_INDEX.to_owned()))
            .batch_size(batch_size as u32)
            .await
            .or_query_error("Failed to open the unkeyed resource cursor")?;

        let mut unkeyed: Vec<String> = Vec::new();
        loop {
            let batch = read_cursor_batch(&mut cursor, batch_size).await?;
            let docs_read = batch.len();
            if docs_read == 0 {
                break;
            }
            unkeyed.extend(
                batch
                    .iter()
                    .filter_map(|doc| doc.get_str("id").ok())
                    .filter(|id| !keyed.contains(*id))
                    .map(ToString::to_string),
            );
            if unkeyed.len() >= wanted || docs_read < batch_size {
                break;
            }
        }
        Ok(unkeyed.into_iter().skip(skip).take(take).collect())
    }

    /// Reference `:identifier` (#1408) names its targets by their identifier,
    /// which a filter document cannot join on: each such parameter of `normal`
    /// is resolved to its complete filter here, once, keyed by its position.
    /// `None` when one has no target at all, which empties the search
    /// (parameters are ANDed).
    async fn identifier_filters(
        &self,
        search_index: &mongodb::Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        normal: &[&SearchParameter],
    ) -> StorageResult<Option<HashMap<usize, Document>>> {
        let mut filters = HashMap::new();
        for (i, param) in normal.iter().enumerate() {
            if param.param_type == SearchParamType::Reference
                && matches!(param.modifier, Some(SearchModifier::Identifier))
            {
                match self
                    .resolve_reference_identifier(search_index, tenant_id, resource_type, param)
                    .await?
                {
                    Some(filter) => filters.insert(i, filter),
                    None => return Ok(None),
                };
            }
        }
        Ok(Some(filters))
    }

    /// Whether a parameter sort whose matches exceed the id-set cap can walk
    /// its sort index: a single search-parameter key, an index that orders
    /// its rows, and the value indexes built (#2588).
    fn walks_param_sort(&self, directives: &[crate::types::SortDirective]) -> bool {
        self.search_indexes_ready()
            && matches!(directives, [directive]
                if value_index_led_by(sort_value_field(directive)).is_some()
                    && (!matches!(
                        sort_value_field(directive),
                        "value_date" | "value_quantity_value"
                    ) || directive.direction != crate::types::SortDirection::Descending
                        || self.date_end_index_ready()))
    }

    /// One page window of a single-key parameter sort whose matches exceed
    /// the id-set cap: the ids at positions `offset..offset + take` of the
    /// order `param_sorted_ids` gives, without collecting the matches
    /// (#2588). The sort parameter's rows are read in key order, so the first
    /// row read for a resource holds its key. Membership is checked in
    /// bounded batches; equal-key winners retain only the requested prefix
    /// in id order. Matches without a key follow in id order. `take` includes
    /// the extra match for `has_next`, beyond the caller's capped page reach.
    #[allow(clippy::too_many_arguments)]
    async fn param_sorted_filtered_window(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        query: &SearchQuery,
        missing_support: &MissingSupport,
        directive: &crate::types::SortDirective,
        id_direction: crate::types::SortDirection,
        offset: usize,
        take: usize,
    ) -> StorageResult<Vec<String>> {
        let search_index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        let streams = self
            .sort_row_streams(&search_index, tenant_id, &query.resource_type, directive)
            .await?;
        self.param_sorted_filtered_window_over(
            streams,
            db,
            tenant_id,
            query,
            missing_support,
            directive,
            id_direction,
            offset,
            take,
            false,
            None,
        )
        .await?
        .ok_or_else(|| internal_error("a filtered sort walk gave up".to_owned()))
    }

    /// Whether an unfiltered sort can walk its value index instead of
    /// grouping every row of the parameter (#2601): the single-key sorts
    /// `walks_param_sort` serves past the cap, on a parameter with a typed
    /// value field. Every such sort has the same equivalence with the grouped
    /// answer: a resource's first row in key order holds its `$min` (ascending)
    /// or `$max` (descending) key, a descending date reading the range end
    /// with null ends falling back to the start; rows without a key add no
    /// resource, and resources with none follow in id order; ties break by id
    /// in `id_direction`; deleted resources fail the liveness check. Types are
    /// not special-cased: strings, tokens (by code), numbers, quantities
    /// (by `value_quantity_value`), references and URIs all sort by the one
    /// scalar field the grouped `$min`/`$max` reads. A parameter whose type is
    /// unknown (the `value_string` fallback) keeps the grouped path.
    fn walks_unfiltered_param_sort(&self, directives: &[crate::types::SortDirective]) -> bool {
        self.walks_param_sort(directives)
            && matches!(directives, [directive]
                if directive.param_type.and_then(value_field_for).is_some())
    }

    /// The window of an unfiltered single-key sort, read in key order from
    /// the sort's value index (a covered scan) and cut after `offset + take`
    /// live ids. `None` when that index was rejected (dropped after the
    /// readiness check) or the walk met an equal-key group it cannot finish
    /// within `unfiltered_walk_tie_allowance` nor read by id, as a parameter
    /// with few distinct values has: the caller then groups the rows as
    /// before.
    ///
    /// A window that lies inside a long first group is read by
    /// [`Self::unfiltered_first_group_window`] before the walk starts: one
    /// id-ordered read of that group and one liveness check, rather than
    /// walking the group whole or handing it to the grouped aggregate. A
    /// window that ends in a long group after other keys is closed the same
    /// way once the walk reaches it ([`Self::unfiltered_group_closed_by_id`]).
    #[allow(clippy::too_many_arguments)]
    async fn unfiltered_param_sort_walk(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        query: &SearchQuery,
        missing_support: &MissingSupport,
        directive: &crate::types::SortDirective,
        id_direction: crate::types::SortDirection,
        offset: usize,
        take: usize,
    ) -> StorageResult<Option<Vec<String>>> {
        let search_index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        let Some(mut streams) = self
            .open_sort_row_streams(
                &search_index,
                tenant_id,
                &query.resource_type,
                directive,
                unfiltered_walk_cursor_batch(offset.saturating_add(take)),
            )
            .await?
        else {
            tracing::warn!(
                parameter = %directive.parameter,
                "sort index rejected for the unfiltered parameter sort; grouping the rows"
            );
            return Ok(None);
        };
        let counted_group = match self
            .unfiltered_first_group_window(
                db,
                &search_index,
                tenant_id,
                &query.resource_type,
                directive,
                &mut streams,
                id_direction,
                offset,
                take,
            )
            .await?
        {
            FirstGroupRead::Window(window) => return Ok(Some(window)),
            FirstGroupRead::Declined => None,
            FirstGroupRead::Short(key) => Some(key),
        };
        self.param_sorted_filtered_window_over(
            streams,
            db,
            tenant_id,
            query,
            missing_support,
            directive,
            id_direction,
            offset,
            take,
            true,
            counted_group,
        )
        .await
    }

    /// The window of an unfiltered sort when it lies inside the first
    /// equal-key group (#2601), read by id instead of walked. The walk reads a
    /// group whole to order it by id, and gives a long one to the grouped
    /// aggregate: `_sort=status` on a type with one status, or `_sort=-date`
    /// where many ranges share an open end (`9999-12-31`), paid for every row
    /// of the group although the page needs `offset + take` ids.
    ///
    /// The first group's members are exactly the resources with a row of its
    /// key `K`: no resource has a key before it, so `K` is the `$min`
    /// (ascending) or `$max` (descending) of each of them, and the grouped path
    /// orders them by id. So the group's rows are read from the walk's own
    /// index ordered by `resource_id` in `id_direction`, limited to the window
    /// plus a sixteenth (`unfiltered_group_read_limit`, not cut at
    /// `SORT_ID_CHUNK`, so a window close to it keeps room for stale rows),
    /// and checked for liveness in one command; the window is their first
    /// `offset + take` live ids, with a resource's repeated rows (adjacent in
    /// that order) counted once.
    ///
    /// It applies only when all of these hold, and otherwise declines and
    /// leaves the walk to run unchanged (the rows it looked at stay buffered
    /// in `streams`): the first cursor batch, already requested, opens with at
    /// least `UNFILTERED_WALK_MIN_CURSOR_BATCH` rows of one key; a descending
    /// date or quantity has no row without an end (its null-end stream is
    /// empty), since such a row ties by its start, which this read does not
    /// select; it does not show the group ending before `offset + take`
    /// resources; a group that goes on past the batch has at least `offset +
    /// take` rows (one count bounded there, so a group the window crosses
    /// costs a count, not a read and a liveness check); and `offset + take` is
    /// at most `SORT_ID_CHUNK`. It also declines when the group holds fewer
    /// distinct or live ids than the window (a short group, stale rows of
    /// deleted resources) or the index was dropped.
    ///
    /// A group declined for holding fewer members than the window whose size
    /// that showed (it ends in the batch, the count, or a read not cut) is
    /// within `unfiltered_walk_tie_allowance` answers `Short`: the walk then
    /// treats it as counted, so it neither counts it again nor stops its
    /// batches at the probe, and the group, too short to hold the window, is
    /// never read by id there either.
    #[allow(clippy::too_many_arguments)]
    async fn unfiltered_first_group_window(
        &self,
        db: &mongodb::Database,
        search_index: &mongodb::Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        directive: &crate::types::SortDirective,
        streams: &mut [SortRowStream],
        id_direction: crate::types::SortDirection,
        offset: usize,
        take: usize,
    ) -> StorageResult<FirstGroupRead> {
        use crate::types::SortDirection;

        let wanted = offset.saturating_add(take);
        if wanted == 0 || wanted > SORT_ID_CHUNK {
            return Ok(FirstGroupRead::Declined);
        }
        let Some((first, rest)) = streams.split_first_mut() else {
            return Ok(FirstGroupRead::Declined);
        };
        // The first batch, which the walk reads anyway; `fill` keeps it
        // buffered for the walk.
        first.fill().await?;
        let Some(key) = first.buffered.front().map(|(_, key)| key.clone()) else {
            return Ok(FirstGroupRead::Declined);
        };
        let run = first
            .buffered
            .iter()
            .take_while(|(_, other)| compare_sort_keys(other, &key).is_eq())
            .count();
        if run < UNFILTERED_WALK_MIN_CURSOR_BATCH {
            return Ok(FirstGroupRead::Declined);
        }
        // Rows without an end: a descending date's or quantity's second
        // stream, which the walk fills anyway. Any such row disables the read.
        for stream in rest.iter_mut() {
            stream.fill().await?;
            if !stream.buffered.is_empty() {
                return Ok(FirstGroupRead::Declined);
            }
        }
        // A group of `rows` rows with fewer members than the window: the walk
        // need not count it when no allowance it would count it against can
        // be below it.
        let short = |rows: usize| {
            if rows <= unfiltered_walk_tie_allowance(0, 0, wanted) {
                FirstGroupRead::Short(key.clone())
            } else {
                FirstGroupRead::Declined
            }
        };
        let group_ends = run < first.buffered.len() || first.exhausted;
        // A group that ends in the batch has as many members as distinct
        // resources among its rows there.
        if group_ends
            && (run < wanted
                || first
                    .buffered
                    .iter()
                    .take(run)
                    .map(|(id, _)| id.as_str())
                    .collect::<HashSet<&str>>()
                    .len()
                    < wanted)
        {
            return Ok(short(run));
        }
        // A group that goes on past the first batch but has fewer rows than
        // the window has fewer members too: one bounded count declines it
        // before its rows are read and checked.
        if run < wanted && !group_ends {
            match self
                .sort_key_rows_upto(
                    search_index,
                    tenant_id,
                    resource_type,
                    directive,
                    &key,
                    wanted - 1,
                )
                .await?
            {
                Some(rows) if rows >= wanted as u64 => {}
                // Bounded at `wanted`, a smaller count is exact.
                Some(rows) => return Ok(short(rows as usize)),
                None => return Ok(FirstGroupRead::Declined),
            }
        }

        let (filter, index) = sort_key_group_filter(tenant_id, resource_type, directive, &key)?;
        let limit = unfiltered_group_read_limit(wanted);
        let opened = search_index
            .find(filter)
            .search_deadline()?
            .projection(doc! { "_id": 0, "resource_id": 1 })
            .sort(doc! { "resource_id": match id_direction {
                SortDirection::Ascending => 1,
                SortDirection::Descending => -1,
            } })
            .hint(Hint::Name(index.to_owned()))
            .limit(i64::try_from(limit).unwrap_or(i64::MAX))
            .batch_size(u32::try_from(limit).unwrap_or(u32::MAX))
            .await;
        let mut cursor = match opened {
            Err(error) if search_access::hint_rejected(&error) => {
                return Ok(FirstGroupRead::Declined);
            }
            opened => opened.or_query_error("Failed to read the first sort-key group")?,
        };
        let rows = read_cursor_batch(&mut cursor, limit).await?;
        // A read that was not cut holds the whole group.
        let declined = if rows.len() < limit {
            short(rows.len())
        } else {
            FirstGroupRead::Declined
        };
        let mut ids: Vec<String> = Vec::with_capacity(rows.len());
        for row in &rows {
            if let Ok(id) = row.get_str("resource_id")
                && ids.last().is_none_or(|previous| previous != id)
            {
                ids.push(id.to_owned());
            }
        }
        if ids.len() < wanted {
            return Ok(declined);
        }
        let candidates: HashSet<String> = ids.iter().cloned().collect();
        let live = self
            .live_ids_among(db, tenant_id, resource_type, &candidates)
            .await?;
        let live: Vec<String> = ids.into_iter().filter(|id| live.contains(id)).collect();
        if live.len() < wanted {
            return Ok(declined);
        }
        Ok(FirstGroupRead::Window(
            live.into_iter().skip(offset).take(take).collect(),
        ))
    }

    /// The members of the equal-key group of `key` an unfiltered walk's
    /// window ends in, read by id (#2601), instead of walking the group's
    /// remaining rows to order it, or handing a long one to the grouped
    /// aggregate. `window` has every row before the group pushed; `keyed`
    /// maps every resource a row was read for to the ordinal of the group its
    /// first row read is of, `group` is the ordinal of `key`'s, and `fresh` of
    /// the `tie_rows` rows read of it are of resources first met there.
    ///
    /// The ids before the group are the window's (`ordered_before`); it lacks
    /// `lacking` more, which are the group's first live members in the id
    /// direction. The group's members are the resources with a row of `key`
    /// and none before it: every row of an earlier key has been read, so they
    /// are the resources with a row of `key` that are not in `keyed`, or are
    /// keyed in `group`. The rows of `key` are read on the walk's index
    /// ordered by `resource_id` in `id_direction` (a resource's repeated rows
    /// are adjacent and count once), and the members checked for liveness in
    /// one command, up to the `lacking`-th member already known live: one of
    /// `known_live` (the current batch's live ids) or of the open tie of
    /// `key`. That is the grouped answer: members ordered by id after every
    /// earlier key.
    ///
    /// At most two reads. The first is sized by the members the walk met per
    /// row of the group (`lacking * tie_rows / fresh` rows, through
    /// `unfiltered_group_read_limit`), at most `SORT_ID_CHUNK`; when it was
    /// cut before `lacking` live members, the group is read once more with
    /// `SORT_ID_CHUNK` rows, and only the members not checked yet are checked.
    ///
    /// `Open`, with nothing changed, when no member of the group was met
    /// (`fresh` is 0), `unfiltered_group_read_limit(lacking)` passes
    /// `SORT_ID_CHUNK`, or the reads end with fewer live members: the walk
    /// then goes on as before. `IndexGone` when the index was rejected. The
    /// caller applies it only when the walk reads a single stream: a
    /// descending date's or quantity's row without an end ties by its start,
    /// which this read does not select.
    #[allow(clippy::too_many_arguments)]
    async fn unfiltered_group_closed_by_id(
        &self,
        db: &mongodb::Database,
        search_index: &mongodb::Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        directive: &crate::types::SortDirective,
        key: &Bson,
        window: &ParamSortWindow,
        keyed: &HashMap<String, usize>,
        group: usize,
        fresh: usize,
        tie_rows: usize,
        known_live: &HashSet<String>,
    ) -> StorageResult<GroupClose> {
        use crate::types::SortDirection;

        let in_tie = window.in_tie(key);
        let lacking = window.wanted - window.ordered_before(key);
        if lacking == 0 {
            return Ok(GroupClose::Closed(Vec::new()));
        }
        if fresh == 0 || unfiltered_group_read_limit(lacking) > SORT_ID_CHUNK {
            return Ok(GroupClose::Open);
        }
        // Rows of the group that hold `lacking` members at the density the
        // walk met them; `fresh <= tie_rows`, so never fewer than `lacking`.
        let expected_rows = lacking.saturating_mul(tie_rows).div_ceil(fresh);
        let mut limit = unfiltered_group_read_limit(expected_rows).min(SORT_ID_CHUNK);
        let mut live: HashSet<String> = HashSet::new();
        let mut checked: HashSet<String> = HashSet::new();
        loop {
            let (filter, index) = sort_key_group_filter(tenant_id, resource_type, directive, key)?;
            let opened = search_index
                .find(filter)
                .search_deadline()?
                .projection(doc! { "_id": 0, "resource_id": 1 })
                .sort(doc! { "resource_id": match window.id_direction {
                    SortDirection::Ascending => 1,
                    SortDirection::Descending => -1,
                } })
                .hint(Hint::Name(index.to_owned()))
                .limit(i64::try_from(limit).unwrap_or(i64::MAX))
                .batch_size(u32::try_from(limit).unwrap_or(u32::MAX))
                .await;
            let mut cursor = match opened {
                Err(error) if search_access::hint_rejected(&error) => {
                    return Ok(GroupClose::IndexGone);
                }
                opened => opened.or_query_error("Failed to read a sort-key group by id")?,
            };
            let rows = read_cursor_batch(&mut cursor, limit).await?;
            let cut = rows.len() >= limit;
            let mut members: Vec<String> = Vec::with_capacity(rows.len());
            for row in &rows {
                if let Ok(id) = row.get_str("resource_id")
                    && members.last().is_none_or(|previous| previous != id)
                    && keyed.get(id).is_none_or(|first| *first == group)
                {
                    members.push(id.to_owned());
                }
            }
            // Members past the `lacking`-th one known live cannot be among
            // the first `lacking` live ones: they are not checked.
            let mut known = 0usize;
            let mut unchecked: HashSet<String> = HashSet::new();
            for id in &members {
                if live.contains(id)
                    || known_live.contains(id)
                    || (in_tie && window.tied.contains(id))
                {
                    live.insert(id.clone());
                    known += 1;
                    if known == lacking {
                        break;
                    }
                } else if !checked.contains(id) {
                    unchecked.insert(id.clone());
                }
            }
            if !unchecked.is_empty() {
                live.extend(
                    self.live_ids_among(db, tenant_id, resource_type, &unchecked)
                        .await?,
                );
                checked.extend(unchecked);
            }
            let members: Vec<String> = members
                .into_iter()
                .filter(|id| live.contains(id))
                .take(lacking)
                .collect();
            if members.len() == lacking {
                return Ok(GroupClose::Closed(members));
            }
            if !cut || limit >= SORT_ID_CHUNK {
                return Ok(GroupClose::Open);
            }
            limit = SORT_ID_CHUNK;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn param_sorted_filtered_window_over(
        &self,
        mut streams: Vec<SortRowStream>,
        db: &mongodb::Database,
        tenant_id: &str,
        query: &SearchQuery,
        missing_support: &MissingSupport,
        directive: &crate::types::SortDirective,
        id_direction: crate::types::SortDirection,
        offset: usize,
        take: usize,
        unfiltered: bool,
        counted_group: Option<Bson>,
    ) -> StorageResult<Option<Vec<String>>> {
        use crate::types::SortDirection;

        let resource_type = query.resource_type.as_str();
        let search_index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        let (normal, missing, not_params) = split_parameters(query);
        let Some(identifier_filters) = self
            .identifier_filters(&search_index, tenant_id, resource_type, &normal)
            .await?
        else {
            return Ok(Some(Vec::new()));
        };
        let checks = SearchChecks {
            normal,
            missing,
            not_params,
            identifier_filters,
        };

        let wanted = offset.saturating_add(take);
        // The filtered walk (#2588) checks search-index membership 512 ids at
        // a time. The unfiltered walk (#2601) only checks liveness: its
        // batches follow what the window still needs, from 32 ids for page 1
        // up to `SORT_ID_CHUNK`, and it reads by id, or gives up on, an
        // equal-key group it should not walk to its end
        // (`sort_key_rows_upto`); the filtered walk never does.
        let mut target = if unfiltered {
            unfiltered_walk_batch(wanted)
        } else {
            CANDIDATE_BATCH_SIZE
        };
        // The current equal-key group of the unfiltered walk: its key, the
        // rows read of it, whether it was counted and can be finished, its
        // ordinal among the groups met, and how many resources its rows were
        // the first read for. A first group `unfiltered_first_group_window`
        // already sized (`counted_group`) starts counted.
        let mut tie_rows = 0usize;
        let mut tie_counted = counted_group.is_some();
        let mut tie_key: Option<Bson> = counted_group;
        let mut tie_group = 0usize;
        let mut tie_fresh = 0usize;
        // A group is read by id (`unfiltered_group_closed_by_id`) only when
        // the walk reads one stream: a descending date or quantity has its
        // stream of rows without an end empty from the start.
        let mut single_stream = unfiltered;
        if unfiltered {
            for stream in streams.iter_mut().skip(1) {
                stream.fill().await?;
                single_stream &= stream.buffered.is_empty();
            }
        }
        // Every resource a row was read for, matching or not, with the
        // ordinal of the group of its first row: that row held its key, so
        // its later rows are skipped.
        let mut keyed: HashMap<String, usize> = HashMap::new();
        let mut window = ParamSortWindow::new(wanted, id_direction);
        let mut complete = false;
        let mut first_batch = true;
        while !complete {
            let first = std::mem::replace(&mut first_batch, false);
            // Live ids the window still lacks.
            let need = wanted - window.held();
            // A window that holds what it needs only waits for its open tie
            // to close: count that group sooner, when the count can let the
            // walk read it by id.
            let probe_rows = if need == 0 && single_stream {
                UNFILTERED_WALK_FULL_TIE_PROBE_ROWS
            } else {
                UNFILTERED_WALK_TIE_PROBE_ROWS
            };
            let mut batch: Vec<(String, Bson)> = Vec::with_capacity(target);
            // The group the walk reads by id, and whether its count put it
            // past the walk's allowance: `None` when it was not counted, which
            // it then is only if the read leaves it open.
            let mut close_by_id: Option<(Bson, Option<bool>)> = None;
            while batch.len() < target {
                // The next row would cost a round trip, and the batch holds
                // what the window lacks.
                if unfiltered && batch.len() >= need && sort_rows_need_fetch(&streams) {
                    if need > 0 {
                        // The walk's first batch checks the rows in hand
                        // before fetching another cursor batch.
                        if first {
                            break;
                        }
                    } else if single_stream
                        && !tie_counted
                        && let Some(key) = tie_key.as_ref()
                        && window.in_tie(key)
                    {
                        // A full window waits for its open tie: read that
                        // group by id instead of fetching more of it.
                        close_by_id = Some((key.clone(), None));
                        break;
                    }
                }
                match next_sort_row(&mut streams, directive.direction).await? {
                    Some((id, key)) => {
                        if unfiltered {
                            if tie_key
                                .as_ref()
                                .is_some_and(|previous| compare_sort_keys(previous, &key).is_eq())
                            {
                                tie_rows += 1;
                            } else {
                                tie_rows = 1;
                                tie_key = Some(key.clone());
                                tie_counted = false;
                                tie_group += 1;
                                tie_fresh = 0;
                            }
                        }
                        if let std::collections::hash_map::Entry::Vacant(slot) =
                            keyed.entry(id.clone())
                        {
                            slot.insert(tie_group);
                            tie_fresh += 1;
                            // Once the batch holds what the window lacks, a
                            // resource with a new key closes the window: stop
                            // there, so the walk never enters the group that
                            // follows it.
                            let closes = unfiltered
                                && batch.len() >= need
                                && batch
                                    .last()
                                    .map(|(_, previous)| previous)
                                    .or(window.key.as_ref())
                                    .is_some_and(|previous| {
                                        compare_sort_keys(previous, &key).is_ne()
                                    });
                            batch.push((id, key));
                            if closes {
                                break;
                            }
                        }
                        if unfiltered && !tie_counted && tie_rows >= probe_rows {
                            break;
                        }
                    }
                    None => {
                        complete = true;
                        break;
                    }
                }
            }
            // A group that reached the probe is counted, and read by id when
            // the count shows it much longer than the window needs
            // (`unfiltered_closes_group_by_id`).
            let lacking = need.saturating_sub(batch.len());
            if close_by_id.is_none()
                && unfiltered
                && !complete
                && !tie_counted
                && tie_rows >= probe_rows
                && let Some(key) = tie_key.as_ref()
            {
                tie_counted = true;
                match self
                    .unfiltered_tie_count(
                        &search_index,
                        tenant_id,
                        resource_type,
                        directive,
                        key,
                        tie_rows,
                        lacking,
                        wanted,
                        single_stream,
                    )
                    .await?
                {
                    TieCount::CloseById(exceeds) => {
                        close_by_id = Some((key.clone(), Some(exceeds)));
                    }
                    TieCount::GiveUp => return Ok(None),
                    TieCount::WalkOn => {}
                }
            }
            if batch.is_empty() && close_by_id.is_none() {
                if complete {
                    break;
                }
                continue;
            }
            // Rows the window would drop whatever their check says are not
            // checked; the answer is taken before the batch is pushed.
            let ids: Vec<String> = batch
                .iter()
                .filter(|(id, key)| window.may_keep(id, key))
                .map(|(id, _)| id.clone())
                .collect();
            let passing: HashSet<String> = if ids.is_empty() {
                HashSet::new()
            } else {
                self.matching_in_order(
                    db,
                    &search_index,
                    tenant_id,
                    query,
                    missing_support,
                    &checks,
                    ids,
                )
                .await?
                .into_iter()
                .collect()
            };
            let (held, read) = (window.held(), batch.len());
            // Before reading a group by id, push only the rows of earlier
            // keys, which precede it in the batch.
            let before_group = match &close_by_id {
                Some((key, _)) => batch
                    .iter()
                    .position(|(_, other)| compare_sort_keys(other, key).is_eq())
                    .unwrap_or(batch.len()),
                None => batch.len(),
            };
            let mut rows = batch.into_iter();
            for (id, key) in rows.by_ref().take(before_group) {
                let matches = passing.contains(&id);
                if window.push(id, key, matches) {
                    return Ok(Some(
                        window
                            .finish()
                            .into_iter()
                            .skip(offset)
                            .take(take)
                            .collect(),
                    ));
                }
            }
            if let Some((key, counted)) = close_by_id {
                match self
                    .unfiltered_group_closed_by_id(
                        db,
                        &search_index,
                        tenant_id,
                        resource_type,
                        directive,
                        &key,
                        &window,
                        &keyed,
                        tie_group,
                        tie_fresh,
                        tie_rows,
                        &passing,
                    )
                    .await?
                {
                    GroupClose::Closed(members) => {
                        return Ok(Some(
                            window
                                .closed_with(&key, members)
                                .into_iter()
                                .skip(offset)
                                .take(take)
                                .collect(),
                        ));
                    }
                    // The walk's index is gone: so would its cursors be.
                    GroupClose::IndexGone => return Ok(None),
                    // Not read by id: the walk goes on as before, or gives
                    // the group to the grouped aggregate as it would have. A
                    // group read before it was counted is counted now.
                    GroupClose::Open => {
                        let exceeds = match counted {
                            Some(exceeds) => exceeds,
                            None => {
                                tie_counted = true;
                                matches!(
                                    self.unfiltered_tie_count(
                                        &search_index,
                                        tenant_id,
                                        resource_type,
                                        directive,
                                        &key,
                                        tie_rows,
                                        lacking,
                                        wanted,
                                        false,
                                    )
                                    .await?,
                                    TieCount::GiveUp
                                )
                            }
                        };
                        if exceeds {
                            return Ok(None);
                        }
                    }
                }
            }
            for (id, key) in rows {
                let matches = passing.contains(&id);
                if window.push(id, key, matches) {
                    return Ok(Some(
                        window
                            .finish()
                            .into_iter()
                            .skip(offset)
                            .take(take)
                            .collect(),
                    ));
                }
            }
            if unfiltered {
                // A full window waits for its open tie to close, and a batch
                // that gave the window less than half its ids met repeated
                // resources or stale rows: read twice as far each time
                // instead of 32 ids at a time. Otherwise size the next batch
                // to what the window still lacks.
                let need = wanted - window.held();
                target = if need == 0 || (window.held() - held) * 2 < read {
                    target.saturating_mul(2)
                } else {
                    unfiltered_walk_batch(need)
                }
                .clamp(UNFILTERED_WALK_MIN_BATCH, SORT_ID_CHUNK);
            }
        }
        let mut window = window.finish();
        if window.len() == wanted {
            return Ok(Some(window.into_iter().skip(offset).take(take).collect()));
        }

        // Live ids in id order straight from the liveness index's keys
        // (#2601); the identity index fetched each document for `is_deleted`.
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let live_filter = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "is_deleted": false,
        };
        let order = match id_direction {
            SortDirection::Ascending => 1,
            SortDirection::Descending => -1,
        };
        let mut cursor = with_hint_fallback(liveness_hint(), |hint| {
            let find = resources
                .find(live_filter.clone())
                .projection(doc! { "_id": 0, "id": 1 })
                .sort(doc! { "id": order })
                .batch_size(CANDIDATE_BATCH_SIZE as u32);
            match hint {
                Some(hint) => find.hint(hint),
                None => find,
            }
        })
        .await?
        .or_query_error("Failed to open the unkeyed resource cursor")?;
        loop {
            let batch = read_cursor_batch(&mut cursor, CANDIDATE_BATCH_SIZE).await?;
            let docs_read = batch.len();
            let unkeyed: Vec<String> = batch
                .iter()
                .filter_map(|doc| doc.get_str("id").ok())
                .filter(|id| !keyed.contains_key(*id))
                .map(ToString::to_string)
                .collect();
            if !unkeyed.is_empty() {
                let remaining = wanted - window.len();
                window.extend(
                    self.matching_in_order(
                        db,
                        &search_index,
                        tenant_id,
                        query,
                        missing_support,
                        &checks,
                        unkeyed,
                    )
                    .await?
                    .into_iter()
                    .take(remaining),
                );
            }
            if window.len() >= wanted || docs_read < CANDIDATE_BATCH_SIZE {
                break;
            }
        }
        Ok(Some(window.into_iter().skip(offset).take(take).collect()))
    }

    /// The ids of `ids` that satisfy the search, in the order given: its
    /// search-index conditions, then its resource-level ones and liveness.
    #[allow(clippy::too_many_arguments)]
    async fn matching_in_order(
        &self,
        db: &mongodb::Database,
        search_index: &mongodb::Collection<Document>,
        tenant_id: &str,
        query: &SearchQuery,
        missing_support: &MissingSupport,
        checks: &SearchChecks<'_>,
        ids: Vec<String>,
    ) -> StorageResult<Vec<String>> {
        // Both keyed and keyless callers bound ids before any `$in` is built:
        // `CANDIDATE_BATCH_SIZE` for a search with conditions, `SORT_ID_CHUNK`
        // for the unfiltered walk, which only checks liveness.
        debug_assert!(
            ids.len() <= CANDIDATE_BATCH_SIZE
                || (ids.len() <= SORT_ID_CHUNK
                    && checks.normal.is_empty()
                    && checks.missing.is_empty()
                    && checks.not_params.is_empty()
                    && query.compartment.is_none())
        );
        let candidates = self
            .retain_matching_candidates(
                db,
                search_index,
                tenant_id,
                &query.resource_type,
                &checks.normal,
                &checks.identifier_filters,
                &checks.missing,
                &checks.not_params,
                missing_support,
                query.compartment.as_ref(),
                None,
                ids.iter().cloned().collect(),
            )
            .await?;
        // `build_resource_filter` refuses an id set over the cap, which a
        // lowered test cap puts below one batch.
        let candidates: Vec<String> = candidates.into_iter().collect();
        let mut passing = HashSet::new();
        for chunk in candidates.chunks(result_id_cap().max(1)) {
            let chunk: HashSet<String> = chunk.iter().cloned().collect();
            passing.extend(
                self.resource_level_ids(
                    db,
                    tenant_id,
                    &query.resource_type,
                    query,
                    missing_support,
                    Some(&chunk),
                )
                .await?,
            );
        }
        Ok(ids.into_iter().filter(|id| passing.contains(id)).collect())
    }

    /// The cursors that read a single sort key's rows in key order, each
    /// hinted onto the index that orders them. A descending date sorts by the
    /// end of each range (`sort_key_expression`): rows with an end come from
    /// `idx_search_date_end`, and rows written before #1391, which have none
    /// and sort by their start, from the null-end keys of the same index.
    async fn sort_row_streams(
        &self,
        search_index: &mongodb::Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        directive: &crate::types::SortDirective,
    ) -> StorageResult<Vec<SortRowStream>> {
        self.open_sort_row_streams(
            search_index,
            tenant_id,
            resource_type,
            directive,
            CANDIDATE_BATCH_SIZE,
        )
        .await?
        .ok_or_else(|| {
            internal_error(format!(
                "the sort index for {} is missing",
                directive.parameter
            ))
        })
    }

    /// [`Self::sort_row_streams`], answering `None` when a hinted index does
    /// not exist rather than failing. Each cursor reads `batch` rows per round
    /// trip.
    ///
    /// The rows are selected with `<value_field>: {$ne: null}` alone (#2601).
    /// It excludes a missing field as well as a null one and proves the
    /// partial index's `$exists: true`, and it can be answered from the index
    /// key, so the scan is covered (`PROJECTION_COVERED`, no document
    /// examined). `$exists: true` cannot be answered from a key and made every
    /// row a fetch of its `search_index` document: on 689,080 Observations,
    /// 100,021 rows of `-date` took 4.5-9 s fetched and 45-55 ms covered. The
    /// null-end stream of a descending date (rows written before #1391, with
    /// no `value_date_end`) still fetches: `value_date_end: null` cannot be
    /// told from a missing end by the key. It is empty once the date rows
    /// are reindexed.
    async fn open_sort_row_streams(
        &self,
        search_index: &mongodb::Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        directive: &crate::types::SortDirective,
        batch: usize,
    ) -> StorageResult<Option<Vec<SortRowStream>>> {
        use crate::types::SortDirection;

        let order = match directive.direction {
            SortDirection::Ascending => 1,
            SortDirection::Descending => -1,
        };
        let value_field = sort_value_field(directive);
        let rows = |value_field: &str| {
            doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "param_name": &directive.parameter,
                value_field: { "$ne": Bson::Null },
            }
        };
        let plans: Vec<(Document, Document, &'static str, &'static str)> = if value_field
            == "value_quantity_value"
            && directive.direction == SortDirection::Descending
        {
            // #2602: a descending quantity sorts by the interval end. Rows with
            // a high come from `idx_search_quantity_high`, and rows not yet
            // backfilled, which sort by their value, from its null-high keys.
            let mut ended = rows(value_field);
            ended.insert(VALUE_QUANTITY_HIGH, doc! { "$ne": Bson::Null });
            let mut open = rows(value_field);
            open.insert(VALUE_QUANTITY_HIGH, Bson::Null);
            vec![
                (
                    ended,
                    doc! { VALUE_QUANTITY_HIGH: order },
                    SEARCH_QUANTITY_HIGH_INDEX,
                    VALUE_QUANTITY_HIGH,
                ),
                (
                    open,
                    doc! { VALUE_QUANTITY_HIGH: order, "value_quantity_value": order },
                    SEARCH_QUANTITY_HIGH_INDEX,
                    "value_quantity_value",
                ),
            ]
        } else if value_field == "value_date" && directive.direction == SortDirection::Descending {
            let mut ended = rows(value_field);
            ended.insert(VALUE_DATE_END, doc! { "$ne": Bson::Null });
            let mut open = rows(value_field);
            open.insert(VALUE_DATE_END, Bson::Null);
            vec![
                (
                    ended,
                    doc! { VALUE_DATE_END: order },
                    SEARCH_DATE_END_INDEX,
                    VALUE_DATE_END,
                ),
                (
                    open,
                    doc! { VALUE_DATE_END: order, "value_date": order },
                    SEARCH_DATE_END_INDEX,
                    "value_date",
                ),
            ]
        } else {
            let index = value_index_led_by(value_field).ok_or_else(|| {
                internal_error(format!("no search_index index is led by {value_field}"))
            })?;
            vec![(
                rows(value_field),
                doc! { value_field: order },
                index,
                value_field,
            )]
        };
        let mut streams = Vec::with_capacity(plans.len());
        for (filter, sort, index, key_field) in plans {
            let opened = search_index
                .find(filter)
                .search_deadline()?
                .projection(doc! { "_id": 0, "resource_id": 1, key_field: 1 })
                .sort(sort)
                .hint(Hint::Name(index.to_owned()))
                .batch_size(u32::try_from(batch).unwrap_or(u32::MAX))
                .await;
            let cursor = match opened {
                Err(error) if search_access::hint_rejected(&error) => return Ok(None),
                opened => opened.or_query_error("Failed to open a sort-key cursor")?,
            };
            streams.push(SortRowStream {
                cursor,
                key_field,
                batch,
                buffered: VecDeque::new(),
                exhausted: false,
            });
        }
        Ok(Some(streams))
    }

    /// How many rows of the sort parameter carry `key`, counted up to
    /// `allowed + 1`: one covered count on the index the walk reads, bounded
    /// at `allowed + 1` keys (#2601; 0.13 microseconds a key), so a result
    /// above `allowed` means "more than `allowed`". A descending date counts
    /// the rows whose range (or, for a quantity, interval) ends at `key`; rows
    /// without an end that start at `key` tie with them but are not counted,
    /// so the answer is a lower bound there, which can only let the walk
    /// finish a group, never change the page. `None` when the index was
    /// dropped while running: the caller gives the sort to the grouped
    /// aggregate or declines its shortcut.
    async fn sort_key_rows_upto(
        &self,
        search_index: &mongodb::Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        directive: &crate::types::SortDirective,
        key: &Bson,
        allowed: usize,
    ) -> StorageResult<Option<u64>> {
        let (filter, index) = sort_key_group_filter(tenant_id, resource_type, directive, key)?;
        let counted = search_index
            .count_documents(filter)
            .search_deadline()?
            .hint(Hint::Name(index.to_owned()))
            .limit((allowed as u64).saturating_add(1))
            .await;
        match counted {
            Err(error) if search_access::hint_rejected(&error) => Ok(None),
            counted => Ok(Some(
                counted.or_query_error("Failed to count an equal-key sort group")?,
            )),
        }
    }

    /// The unfiltered walk's bounded count of the equal-key group of `key`
    /// it reads (#2601): `tie_rows` rows read of it, `lacking` ids the window
    /// still needs after the batch, `wanted` in all. Counted up to
    /// `unfiltered_walk_tie_allowance`, which is above the by-id threshold, so
    /// the bounded count decides both exactly: `CloseById` when `closable`,
    /// the group is long enough to read by id and the read could hold what
    /// the window lacks (`unfiltered_group_read_limit(lacking)` at most
    /// `SORT_ID_CHUNK`), else `GiveUp` past the allowance (or when the index
    /// was rejected), else `WalkOn`.
    #[allow(clippy::too_many_arguments)]
    async fn unfiltered_tie_count(
        &self,
        search_index: &mongodb::Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        directive: &crate::types::SortDirective,
        key: &Bson,
        tie_rows: usize,
        lacking: usize,
        wanted: usize,
        closable: bool,
    ) -> StorageResult<TieCount> {
        let allowed = unfiltered_walk_tie_allowance(tie_rows, lacking, wanted);
        let Some(rows) = self
            .sort_key_rows_upto(
                search_index,
                tenant_id,
                resource_type,
                directive,
                key,
                allowed,
            )
            .await?
        else {
            return Ok(TieCount::GiveUp);
        };
        let exceeds = rows > allowed as u64;
        Ok(
            if closable
                && unfiltered_closes_group_by_id(rows, tie_rows, lacking)
                && unfiltered_group_read_limit(lacking) <= SORT_ID_CHUNK
            {
                TieCount::CloseById(exceeds)
            } else if exceeds {
                TieCount::GiveUp
            } else {
                TieCount::WalkOn
            },
        )
    }

    async fn matching_resource_ids(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        query: &SearchQuery,
        missing_support: &MissingSupport,
    ) -> StorageResult<Option<HashSet<String>>> {
        let search_index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);

        // Defence in depth behind `validate_value_presence` (#1380): an empty
        // value is a prefix of every string, so a parameter carrying one
        // matches nothing — and with it the search, parameters being ANDed —
        // rather than whatever the filters below would make of it (`:not`
        // included: "nothing" negates into "everything").
        if query.parameters.iter().any(crate::search::has_empty_value) {
            return Ok(Some(HashSet::new()));
        }

        self.preflight_legacy_composites(
            db,
            tenant_id,
            resource_type,
            &query.parameters,
            false,
            None,
        )
        .await?;

        let (normal, missing, not_params) = split_parameters(query);

        // A compartment that matches nothing makes the overall AND certainly
        // match nothing, exactly like an empty `_id` seed below, and is answered
        // the same way. It is never read as "no compartment", which would
        // widen the search to every resource of the type (#2509). Past that
        // early return, a `Some` compartment is a real membership.
        let compartment = query.compartment.as_ref();
        let has_compartment = compartment.is_some();
        let membership_matches_nothing =
            compartment.is_some_and(CompartmentMembership::matches_nothing);

        // #1528: a positive `_id` parameter names a finite candidate universe
        // — chains, `_has` and `_list` all resolve to one before `search()`
        // ever runs (`search/chain_resolver.rs`, `search/list_resolver.rs`),
        // so this is not just a literal `?_id=` in the URL and can realistically
        // hold hundreds of thousands of ids. `None` here means "no positive
        // `_id`", and every branch below falls back to today's behavior
        // unchanged in that case.
        let id_seed = positive_id_seed(query);
        if membership_matches_nothing || id_seed.as_ref().is_some_and(HashSet::is_empty) {
            // #1528: an empty seed (e.g. disjoint
            // repeated `_id` params) does make the overall AND certainly
            // match nothing, but short-circuiting here — before any sibling
            // parameter's filter gets built — would silently drop the
            // `QueryParseError` a malformed sibling value raises today
            // (`_id=a&_id=b&date=<bad-date>` returning empty instead of
            // rejecting the bad date). Build (and discard) every plain
            // normal filter first so that still surfaces. Composites and
            // `:identifier` references are left alone: the former has its
            // own preflight above, and the latter needs a database round
            // trip to validate, which isn't worth paying for a query this
            // narrow (an unsatisfiable `_id` AND an unresolvable target is
            // "no results" either way).
            //
            // The same holds for a membership that matches nothing (#2509): what
            // is validated later, past this return, is not reached — the
            // composite checks of `composite_driver_probe` (an all-`ne`
            // `InvalidComposite`), and the `:identifier` resolution. Such a
            // query answers empty rather than 400, exactly as it does beside an
            // empty `_id` seed.
            for param in &normal {
                if param.param_type != SearchParamType::Composite
                    && !matches!(param.modifier, Some(SearchModifier::Identifier))
                {
                    self.build_search_index_filter(tenant_id, resource_type, param)?;
                }
            }
            // #1528 review round 2 finding 4: `:not` needs the same
            // validation, built the same way `retain_matching_candidates`
            // builds it (a clone with `modifier` cleared, since the filter
            // builder itself doesn't know `:not` semantics) — otherwise
            // `_id=a&_id=b&date:not=<bad-date>` would silently return empty
            // instead of surfacing the bad date, the same gap this whole
            // block exists to close for plain parameters.
            for param in &not_params {
                let mut positive = (**param).clone();
                positive.modifier = None;
                self.build_search_index_filter(tenant_id, resource_type, &positive)?;
            }
            return Ok(Some(HashSet::new()));
        }

        if normal.is_empty() && missing.is_empty() && not_params.is_empty() && !has_compartment {
            return Ok(None);
        }

        // :missing=true and :not require complementing against the full resource
        // universe. When no normal params exist to drive paging, fall back to the
        // complement-only path, which walks the universe in bounded batches and
        // stops at the id-set cap (#2285) — unless a positive `_id` seed already
        // names a finite universe: driving from it instead is cheaper still (#1528).
        if normal.is_empty() {
            if let Some(seed) = id_seed {
                // #1528 review finding 4: a compartment's own membership is
                // usually a small, natural population (patient/123 has a few
                // hundred encounters) — unrelated to the size of a resolved
                // `_id` seed, which a chain/`_has`/`_list` can make far
                // larger. Walking the *seed* in 512-id chunks against a
                // membership filter that would have answered in one query is
                // a real regression (e.g. ~196 hinted finds against a
                // 100,000-id seed instead of the one `distinct` compartment
                // membership already used to cost). Probe it first, bounded
                // to `|seed|+1`, and only take that cheaper route when
                // `:missing`/`:not` aren't also in play (their complement
                // semantics need the full seed-driven per-batch checks).
                if missing.is_empty()
                    && not_params.is_empty()
                    && let Some(comp) = compartment
                {
                    let probe_filter = compartment_membership_filter(
                        tenant_id,
                        resource_type,
                        comp,
                        self.references_normalized(),
                    );
                    let count = search_index
                        .count_documents(probe_filter)
                        .search_deadline()?
                        .limit(seed.len() as u64 + 1)
                        .await
                        .or_query_error(
                            "Failed to probe compartment membership against the _id seed",
                        )?;
                    if count < seed.len() as u64 {
                        let members = self
                            .compartment_resource_ids(&search_index, tenant_id, resource_type, comp)
                            .await?;
                        let confirmed: HashSet<String> =
                            members.into_iter().filter(|id| seed.contains(id)).collect();
                        if confirmed.len() > result_id_cap() {
                            return Err(StorageError::Search(SearchError::TooManyResults {
                                count: confirmed.len(),
                                max: result_id_cap(),
                            }));
                        }
                        return Ok(Some(confirmed));
                    }
                }
                return self
                    .seeded_matching_resource_ids(
                        db,
                        &search_index,
                        tenant_id,
                        resource_type,
                        &[],
                        &HashMap::new(),
                        &missing,
                        &not_params,
                        missing_support,
                        compartment,
                        seed,
                    )
                    .await
                    .map(Some);
            }
            return self
                .matching_resource_ids_complement_only(
                    db,
                    &search_index,
                    tenant_id,
                    resource_type,
                    &missing,
                    &not_params,
                    missing_support,
                    query,
                )
                .await;
        }

        let Some(identifier_filters) = self
            .identifier_filters(&search_index, tenant_id, resource_type, &normal)
            .await?
        else {
            return Ok(Some(HashSet::new()));
        };
        let normal_predicate = |i: usize| -> StorageResult<(Document, PredicateAccess)> {
            let filter = match identifier_filters.get(&i) {
                Some(filter) => filter.clone(),
                None => self.build_search_index_filter(tenant_id, resource_type, normal[i])?,
            };
            let access = PredicateAccess::new_with_date_end(
                &filter,
                normal[i],
                self.search_indexes_ready(),
                self.date_end_index_ready(),
            );
            Ok((filter, access))
        };

        // #1206: a composite's probe must run over its component filters
        // regardless of how many normal params there are — unlike a plain
        // param, its own filter isn't a single document to count, and the
        // most-selective-arm choice inside the composite still matters even
        // when it is the only normal param. Probes are cached here so the
        // composite driver, if chosen, doesn't re-run them below.
        let mut composite_probes: HashMap<usize, (Document, u64)> = HashMap::new();

        // #1528: which candidate set drives the search — a normal parameter
        // (as today), or the `_id` seed itself. `Copy` so it can be read out
        // of `best` without fighting the borrow checker across the loop.
        #[derive(Clone, Copy)]
        enum Driver {
            Param(usize),
            Seed,
        }

        let single_plain_normal =
            normal.len() == 1 && normal[0].param_type != SearchParamType::Composite;

        let driver = match (&id_seed, single_plain_normal) {
            (None, true) => Driver::Param(0),
            // #1528 review round 2 finding 1: a seed that already fits in one
            // `CANDIDATE_BATCH_SIZE` chunk costs exactly one hinted, bounded
            // find to drive from — never more than the probe below costs on
            // its own, and the probe can be expensive in its own right (a
            // case-insensitive or unanchored regex parameter, e.g.
            // `:contains`/`:text`, walks its whole key range to find a rare
            // match). Skip the probe entirely rather than pay for it and then
            // read the same range again from the driver cursor.
            (Some(seed), true) if seed.len() <= CANDIDATE_BATCH_SIZE => Driver::Seed,
            // A seed competing against exactly one plain parameter needs no
            // probe loop: a single cheap `count_documents(...).limit(|seed|+1)`
            // — at most `|seed|+1` keys examined — decides which side is
            // smaller (#1528: driving from the seed unconditionally would
            // turn a chain-resolved seed of hundreds of thousands of ids into
            // one query per 512-id chunk even when the sibling parameter is
            // far more selective).
            (Some(seed), true) => {
                let (filter, access) = normal_predicate(0)?;
                let count = with_hint_fallback(access.discovery_hint(), |hint| {
                    let probe = search_index
                        .count_documents(filter.clone())
                        .limit(seed.len() as u64 + 1);
                    match hint {
                        Some(hint) => probe.hint(hint),
                        None => probe,
                    }
                })
                .await?
                .or_query_error("Failed to probe search_index against the _id seed")?;
                if count == 0 {
                    return Ok(Some(HashSet::new()));
                }
                if count < seed.len() as u64 {
                    Driver::Param(0)
                } else {
                    Driver::Seed
                }
            }
            (_, false) => {
                // Two or more normal parameters, or a single composite: the
                // existing probe loop already computes every candidate's
                // count (composites via `composite_driver_probe`, which also
                // raises `InvalidComposite` for an all-`ne` value — #1528
                // relies on that still running here unconditionally, whether
                // or not the seed ends up winning). The seed, when present,
                // just enters the same race at its known size, for free.
                //
                // #1528 review finding 2: cap each probe's budget to the
                // seed's own size, not the flat `PROBE_ROW_LIMIT` — a small
                // seed has no reason to pay up to 100,000 keys per sibling
                // parameter just to lose to it (mirrors the single-parameter
                // arm above). A probe that still *saturates* at that capped
                // budget only proves "count >= probe_limit", not an exact
                // count below the seed's, so it must not be allowed to win
                // the race off that alone — only an unsaturated probe (a real
                // count) can beat the incumbent.
                let probe_limit = id_seed.as_ref().map_or(PROBE_ROW_LIMIT, |seed| {
                    PROBE_ROW_LIMIT.min(seed.len() as u64 + 1)
                });
                let mut best: Option<(Driver, u64)> = id_seed
                    .as_ref()
                    .map(|seed| (Driver::Seed, seed.len() as u64));
                // #1528 review round 2 finding 1 (optional): a seed that
                // already fits in one `CANDIDATE_BATCH_SIZE` chunk is never
                // more expensive to drive from than probing a plain
                // parameter would be (same reasoning as the single-parameter
                // arm above), so skip that probe entirely rather than pay
                // for one just to lose the race. `composite_driver_probe`
                // still runs unconditionally for composites: it is the only
                // thing that raises `InvalidComposite` for an all-`ne` value,
                // and that must not depend on how the driver race turns out.
                let seed_fits_one_batch = id_seed
                    .as_ref()
                    .is_some_and(|seed| seed.len() <= CANDIDATE_BATCH_SIZE);
                for (i, param) in normal.iter().enumerate() {
                    if seed_fits_one_batch && param.param_type != SearchParamType::Composite {
                        continue;
                    }
                    let count = if param.param_type == SearchParamType::Composite {
                        match self
                            .composite_driver_probe(
                                &search_index,
                                tenant_id,
                                resource_type,
                                param,
                                probe_limit,
                                None,
                            )
                            .await?
                        {
                            None => return Ok(Some(HashSet::new())),
                            Some((filter, count)) => {
                                composite_probes.insert(i, (filter, count));
                                count
                            }
                        }
                    } else {
                        let (filter, access) = normal_predicate(i)?;
                        let count = with_hint_fallback(access.discovery_hint(), |hint| {
                            let probe = search_index
                                .count_documents(filter.clone())
                                .limit(probe_limit);
                            match hint {
                                Some(hint) => probe.hint(hint),
                                None => probe,
                            }
                        })
                        .await?
                        .or_query_error("Failed to probe search_index for driver selection")?;
                        if count == 0 {
                            return Ok(Some(HashSet::new()));
                        }
                        count
                    };
                    let inconclusive_against_seed = id_seed.is_some() && count >= probe_limit;
                    if !inconclusive_against_seed && best.is_none_or(|(_, prev)| count < prev) {
                        best = Some((Driver::Param(i), count));
                    }
                }
                best.map(|(d, _)| d)
                    .expect("normal is non-empty in this arm")
            }
        };

        let driver_idx = match driver {
            Driver::Param(i) => i,
            Driver::Seed => {
                let seed = id_seed.expect("Driver::Seed implies a positive _id seed");
                return self
                    .seeded_matching_resource_ids(
                        db,
                        &search_index,
                        tenant_id,
                        resource_type,
                        &normal,
                        &identifier_filters,
                        &missing,
                        &not_params,
                        missing_support,
                        compartment,
                        seed,
                    )
                    .await
                    .map(Some);
            }
        };

        // Every composite index visited by the loop above has its probe
        // result cached, so `driver_idx` pointing at a composite always finds
        // an entry here; a plain param never has one and falls through to
        // the ordinary per-value filter builder.
        let (driver_filter, access) =
            if let Some((filter, _)) = composite_probes.remove(&driver_idx) {
                (filter, PredicateAccess::default())
            } else {
                normal_predicate(driver_idx)?
            };

        let mut driver_cursor = with_hint_fallback(access.discovery_hint(), |hint| {
            let find = search_index
                .find(driver_filter.clone())
                .projection(doc! { "resource_id": 1, "_id": 0 });
            match hint {
                Some(hint) => find.hint(hint),
                None => find,
            }
        })
        .await?
        .or_query_error("Failed to open driver cursor")?;

        let mut confirmed: HashSet<String> = HashSet::new();

        loop {
            let batch_docs = read_cursor_batch(&mut driver_cursor, CANDIDATE_BATCH_SIZE).await?;
            let docs_read = batch_docs.len();

            if docs_read == 0 {
                break;
            }

            let mut candidates: HashSet<String> = HashSet::new();
            for doc in &batch_docs {
                if let Ok(rid) = doc.get_str("resource_id") {
                    candidates.insert(rid.to_string());
                }
            }

            // #1528 stage 1: free, in-memory bound to the positive `_id` seed
            // — so `confirmed` stays a subset of it even here, where a normal
            // parameter (not the seed) won the driver race above. This alone
            // is what keeps a broad sibling parameter from ever re-tripping
            // the id-set cap when the true intersection with `_id` is small.
            if let Some(seed) = &id_seed {
                candidates.retain(|id| seed.contains(id));
            }

            let candidates = self
                .retain_matching_candidates(
                    db,
                    &search_index,
                    tenant_id,
                    resource_type,
                    &normal,
                    &identifier_filters,
                    &missing,
                    &not_params,
                    missing_support,
                    compartment,
                    Some(driver_idx),
                    candidates,
                )
                .await?;

            confirmed.extend(candidates);

            if confirmed.len() > result_id_cap() {
                return Err(StorageError::Search(SearchError::TooManyResults {
                    count: confirmed.len(),
                    max: result_id_cap(),
                }));
            }

            if docs_read < CANDIDATE_BATCH_SIZE {
                break;
            }
        }

        Ok(Some(confirmed))
    }

    /// Checks a bounded batch using the same membership access as batched plans.
    /// An explicit `_id` seed takes the conservative first-predicate path.
    /// The plain driver is already proven; a composite driver still needs its
    /// grouped pair check because its cursor proves only one component.
    #[allow(clippy::too_many_arguments)]
    async fn retain_matching_candidates(
        &self,
        db: &mongodb::Database,
        search_index: &mongodb::Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        normal: &[&SearchParameter],
        identifier_filters: &HashMap<usize, Document>,
        missing: &[&SearchParameter],
        not_params: &[&SearchParameter],
        missing_support: &MissingSupport,
        compartment: Option<&CompartmentMembership>,
        skip_idx: Option<usize>,
        mut candidates: HashSet<String>,
    ) -> StorageResult<HashSet<String>> {
        search_deadline::check()?;
        let source = if skip_idx.is_some() {
            CandidateSource::IndexedPredicate
        } else {
            CandidateSource::Unfiltered
        };
        for (i, param) in normal.iter().enumerate() {
            if candidates.is_empty() {
                break;
            }
            if param.param_type == SearchParamType::Composite {
                let passing = self
                    .composite_pair_check(
                        search_index,
                        tenant_id,
                        resource_type,
                        param,
                        &candidates,
                        Some(SEARCH_COMPOSITE_INDEX),
                        None,
                    )
                    .await?;
                candidates.retain(|id| passing.contains(id));
                continue;
            }
            if Some(i) == skip_idx {
                continue;
            }
            let filter = match identifier_filters.get(&i) {
                Some(filter) => filter.clone(),
                None => self.build_search_index_filter(tenant_id, resource_type, param)?,
            };
            let access = PredicateAccess::new_with_date_end(
                &filter,
                param,
                self.search_indexes_ready(),
                self.date_end_index_ready(),
            );
            let passing = matching_index_ids(
                search_index,
                &candidates,
                &filter,
                source.membership_hint(access, i),
            )
            .await?;
            candidates.retain(|id| passing.contains(id));
        }

        for param in missing {
            if candidates.is_empty() {
                break;
            }
            if missing_support.is_resource_parameter(param) {
                candidates = self
                    .metadata_missing_ids(
                        db,
                        tenant_id,
                        resource_type,
                        param,
                        Some(&candidates),
                        None,
                    )
                    .await?;
                continue;
            }
            let wants_missing = param
                .values
                .first()
                .is_some_and(|value| value.value == "true");
            let with_entry = matching_index_ids(
                search_index,
                &candidates,
                &missing_presence_filter(tenant_id, resource_type, param),
                Some(Hint::Name(SEARCH_COMPOSITE_INDEX.to_owned())),
            )
            .await?;
            candidates.retain(|id| with_entry.contains(id) != wants_missing);
        }

        // :not includes resources with no value for the parameter.
        for param in not_params {
            if candidates.is_empty() {
                break;
            }
            let mut positive = (*param).clone();
            positive.modifier = None;
            let filter = self.build_search_index_filter(tenant_id, resource_type, &positive)?;
            let matching = matching_index_ids(
                search_index,
                &candidates,
                &filter,
                Some(Hint::Name(SEARCH_COMPOSITE_INDEX.to_owned())),
            )
            .await?;
            candidates.retain(|id| !matching.contains(id));
        }

        if let Some(comp) = compartment
            && !candidates.is_empty()
        {
            let filter = compartment_membership_filter(
                tenant_id,
                resource_type,
                comp,
                self.references_normalized(),
            );
            let in_comp = matching_index_ids(
                search_index,
                &candidates,
                &filter,
                Some(Hint::Name(SEARCH_COMPOSITE_INDEX.to_owned())),
            )
            .await?;
            candidates.retain(|id| in_comp.contains(id));
        }

        Ok(candidates)
    }

    /// #1528: drives entirely from a positive `_id` seed — used both when no
    /// normal parameter competes with it (`_id=X&status:not=…`,
    /// `_id=X&code:missing=true`, a compartment-only query — `normal` is
    /// `&[]` there) and when the driver competition in `matching_resource_ids`
    /// picks it over every normal parameter's own probe. Every check runs in
    /// chunks of `CANDIDATE_BATCH_SIZE`. The first predicate uses candidate-ID
    /// access; later eligible tokens share the batched planner's value-index
    /// policy. Every check stays bounded to that chunk, even for a large seed
    /// resolved by a chain, `_has` or `_list`.
    #[allow(clippy::too_many_arguments)]
    async fn seeded_matching_resource_ids(
        &self,
        db: &mongodb::Database,
        search_index: &mongodb::Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        normal: &[&SearchParameter],
        identifier_filters: &HashMap<usize, Document>,
        missing: &[&SearchParameter],
        not_params: &[&SearchParameter],
        missing_support: &MissingSupport,
        compartment: Option<&CompartmentMembership>,
        seed: HashSet<String>,
    ) -> StorageResult<HashSet<String>> {
        let mut sorted: Vec<&String> = seed.iter().collect();
        sorted.sort();

        let mut confirmed: HashSet<String> = HashSet::new();
        for chunk in sorted.chunks(CANDIDATE_BATCH_SIZE) {
            let candidates: HashSet<String> = chunk.iter().map(|id| (*id).clone()).collect();
            let candidates = self
                .retain_matching_candidates(
                    db,
                    search_index,
                    tenant_id,
                    resource_type,
                    normal,
                    identifier_filters,
                    missing,
                    not_params,
                    missing_support,
                    compartment,
                    None,
                    candidates,
                )
                .await?;

            confirmed.extend(candidates);

            if confirmed.len() > result_id_cap() {
                return Err(StorageError::Search(SearchError::TooManyResults {
                    count: confirmed.len(),
                    max: result_id_cap(),
                }));
            }
        }

        Ok(confirmed)
    }

    /// Resolves a query made only of `:missing`, `:not` and an optional
    /// compartment (no positive parameter to drive from). It walks a driver
    /// cursor in `CANDIDATE_BATCH_SIZE` batches and filters each batch with
    /// `retain_matching_candidates`, so memory is bounded by the id-set cap
    /// plus one batch however large the type is (#2285). Past the cap it
    /// returns `TooManyResults`, which `plan_or_matching_ids` turns into a
    /// plan when one exists.
    ///
    /// The driver is, in order of preference: the compartment's membership
    /// rows, the presence rows of a `:missing=false` parameter, or a covered
    /// scan of the live resources of the type. The first two can name
    /// deleted or stale resources, so their batches are checked for liveness.
    #[allow(clippy::too_many_arguments)]
    async fn matching_resource_ids_complement_only(
        &self,
        db: &mongodb::Database,
        search_index: &mongodb::Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        missing: &[&SearchParameter],
        not_params: &[&SearchParameter],
        missing_support: &MissingSupport,
        query: &SearchQuery,
    ) -> StorageResult<Option<HashSet<String>>> {
        let compartment = query.compartment.as_ref();
        // `matching_resource_ids` answers a membership that matches nothing
        // before it gets here; this is the backstop for any other caller. The
        // membership rows would be none, and the walk below would otherwise
        // fall through to every live resource of the type (#2509).
        if compartment.is_some_and(CompartmentMembership::matches_nothing) {
            return Ok(Some(HashSet::new()));
        }
        let presence_driver = missing.iter().find(|param| {
            !missing_support.is_resource_parameter(param)
                && !param
                    .values
                    .first()
                    .is_some_and(|value| value.value == "true")
        });
        let rows_filter = match (compartment, presence_driver) {
            (Some(comp), _) => Some(compartment_membership_filter(
                tenant_id,
                resource_type,
                comp,
                self.references_normalized(),
            )),
            (None, Some(param)) => Some(missing_presence_filter(tenant_id, resource_type, param)),
            (None, None) => None,
        };
        let (mut cursor, id_field) = match &rows_filter {
            Some(filter) => (
                search_index
                    .find(filter.clone())
                    .search_deadline()?
                    .projection(doc! { "resource_id": 1, "_id": 0 })
                    .batch_size(CANDIDATE_BATCH_SIZE as u32)
                    .await
                    .or_query_error("Failed to open complement driver cursor")?,
                "resource_id",
            ),
            None => (
                db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION)
                    .find(doc! {
                        "tenant_id": tenant_id,
                        "resource_type": resource_type,
                        "is_deleted": false,
                    })
                    .search_deadline()?
                    .projection(doc! { "id": 1, "_id": 0 })
                    .hint(Hint::Name(RESOURCES_TYPE_SCAN_INDEX.to_owned()))
                    .batch_size(CANDIDATE_BATCH_SIZE as u32)
                    .await
                    .or_query_error("Failed to open complement driver cursor")?,
                "id",
            ),
        };

        let mut confirmed: HashSet<String> = HashSet::new();
        loop {
            let batch = read_cursor_batch(&mut cursor, CANDIDATE_BATCH_SIZE).await?;
            let docs_read = batch.len();
            if docs_read == 0 {
                break;
            }
            let mut candidates: HashSet<String> = batch
                .iter()
                .filter_map(|doc| doc.get_str(id_field).ok().map(ToString::to_string))
                .collect();
            if rows_filter.is_some() {
                candidates = self
                    .live_ids_among(db, tenant_id, resource_type, &candidates)
                    .await?;
            }
            if !candidates.is_empty() {
                let kept = self
                    .retain_matching_candidates(
                        db,
                        search_index,
                        tenant_id,
                        resource_type,
                        &[],
                        &HashMap::new(),
                        missing,
                        not_params,
                        missing_support,
                        compartment,
                        None,
                        candidates,
                    )
                    .await?;
                confirmed.extend(kept);
            }
            if confirmed.len() > result_id_cap() {
                return Err(StorageError::Search(SearchError::TooManyResults {
                    count: confirmed.len(),
                    max: result_id_cap(),
                }));
            }
            if docs_read < CANDIDATE_BATCH_SIZE {
                break;
            }
        }
        Ok(Some(confirmed))
    }

    /// The subset of `candidates` that is live in the resources collection.
    async fn live_ids_among(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        candidates: &HashSet<String>,
    ) -> StorageResult<HashSet<String>> {
        if candidates.is_empty() {
            return Ok(HashSet::new());
        }
        let mut sorted: Vec<&String> = candidates.iter().collect();
        sorted.sort();
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let mut live = HashSet::new();
        for chunk in sorted.chunks(SORT_ID_CHUNK) {
            let ids: Vec<Bson> = chunk.iter().map(|id| Bson::String((*id).clone())).collect();
            let filter = doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "is_deleted": false,
                "id": { "$in": Bson::Array(ids) },
            };
            let cursor = with_hint_fallback(liveness_hint(), |hint| {
                let find = resources
                    .find(filter.clone())
                    .projection(doc! { "_id": 0, "id": 1 })
                    .batch_size(in_reply_rows(chunk.len()));
                match hint {
                    Some(hint) => find.hint(hint),
                    None => find,
                }
            })
            .await?
            .or_query_error("Failed to check candidate liveness")?;
            live.extend(collect_id_set(cursor, "id").await?);
        }
        Ok(live)
    }

    /// Returns the resource IDs that are members of the compartment described by
    /// `comp`: resources that reference `comp.reference` through ANY of the
    /// membership params (logical OR). Reference matching is version-agnostic
    /// (mirrors the reference handler): the stored reference must equal the base
    /// reference or carry a `/_history/<vid>` suffix.
    ///
    /// A `comp` that [matches nothing](CompartmentMembership::matches_nothing)
    /// has no members, so the answer is the empty set: never "no restriction",
    /// which a caller would apply by keeping every resource (#2509).
    async fn compartment_resource_ids(
        &self,
        search_index: &mongodb::Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        comp: &CompartmentMembership,
    ) -> StorageResult<HashSet<String>> {
        if comp.matches_nothing() {
            return Ok(HashSet::new());
        }

        let filter = compartment_membership_filter(
            tenant_id,
            resource_type,
            comp,
            self.references_normalized(),
        );
        self.distinct_resource_ids(search_index, filter).await
    }

    pub(super) async fn metadata_missing_ids(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        param: &SearchParameter,
        candidates: Option<&HashSet<String>>,
        session: Option<&mut mongodb::ClientSession>,
    ) -> StorageResult<HashSet<String>> {
        let mut scope =
            doc! { "tenant_id": tenant_id, "resource_type": resource_type, "is_deleted": false };
        if let Some(ids) = candidates {
            scope.insert(
                "id",
                doc! { "$in": ids.iter().cloned().collect::<Vec<_>>() },
            );
        }
        let mut stages =
            vec![doc! { "$match": { "$and": [scope, missing_resource_condition(&param.name)] } }];
        stages.extend(missing_fallback_stages(missing_presence_filter(
            tenant_id,
            resource_type,
            param,
        )));
        stages.push(doc! { "$project": { "_id": 0, "id": 1 } });
        let collection = db.collection::<Document>(Self::RESOURCES_COLLECTION);
        // A bounded candidate set is a few identity seeks; left to itself the
        // planner may walk the shared `missing_params` index instead, reading
        // every absent key of the type for each batch (#2233).
        let options = mongodb::options::AggregateOptions::builder()
            .hint(
                candidates
                    .is_some()
                    .then(|| Hint::Name(RESOURCES_IDENTITY_INDEX.to_owned())),
            )
            .build();
        match session {
            Some(session) => {
                let mut cursor = collection
                    .aggregate(stages)
                    .with_options(options)
                    .session(&mut *session)
                    .await
                    .or_query_error("Failed to check missing resource metadata")?;
                let mut ids = HashSet::new();
                while cursor
                    .advance(&mut *session)
                    .await
                    .or_query_error("Failed to advance missing metadata cursor")?
                {
                    let doc = cursor.deserialize_current().map_err(|e| {
                        internal_error(format!("Failed to deserialize missing metadata: {e}"))
                    })?;
                    if let Ok(id) = doc.get_str("id") {
                        ids.insert(id.to_string());
                    }
                }
                Ok(ids)
            }
            None => {
                let cursor = collection
                    .aggregate(stages)
                    .with_options(options)
                    .await
                    .or_query_error("Failed to check missing resource metadata")?;
                collect_id_set(cursor, "id").await
            }
        }
    }

    pub(super) fn build_search_index_filter(
        &self,
        tenant_id: &str,
        resource_type: &str,
        param: &SearchParameter,
    ) -> StorageResult<Document> {
        if param.param_type == SearchParamType::Composite {
            return Err(internal_error(format!(
                "build_search_index_filter must never be called with a composite parameter \
                 ('{}'); composite parameters are planned by composite_component_filters/ \
                 composite_driver_probe/composite_pair_check instead",
                param.name
            )));
        }

        if param.values.is_empty() {
            return Err(StorageError::Search(SearchError::QueryParseError {
                message: format!("Search parameter '{}' has no values", param.name),
            }));
        }

        if matches!(param.modifier, Some(SearchModifier::Missing)) {
            if param
                .values
                .first()
                .is_some_and(|value| value.value == "true")
            {
                // Absence cannot drive a positive value-index scan. Search
                // handles it against resources; transactional callers must not invert it.
                return Err(StorageError::Search(SearchError::UnsupportedModifier {
                    modifier: "missing=true".to_owned(),
                    param_type: param.param_type.to_string(),
                }));
            }
            return Ok(missing_presence_filter(tenant_id, resource_type, param));
        }

        let filter = doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "param_name": &param.name,
        };

        // #1083: resolve the parameter's declared reference target types once,
        // up front, so `build_reference_filter` can emit index-bounded `$in`/
        // anchored-regex arms for the bare-id form instead of an unanchored
        // scan. Only the bare-id branch (no modifier) needs this — every other
        // reference modifier (`:contains`, `:text`, ...) never reaches it. The
        // read lock is dropped here (the `Vec` is owned) before the value loop.
        let targets: Vec<String> =
            if param.param_type == SearchParamType::Reference && param.modifier.is_none() {
                let registry = self.tenant_registry(tenant_id);
                let registry = registry.read();
                crate::search::resolve_param_targets(&registry, resource_type, &param.name)
            } else {
                Vec::new()
            };

        let value_filters = param
            .values
            .iter()
            .map(|value| self.build_index_value_filter(param, value, &targets))
            .collect::<StorageResult<Vec<_>>>()?;

        Ok(scope_value_filters(filter, param.param_type, value_filters))
    }

    /// Builds every component's scoped `search_index` filter for a composite
    /// parameter (#1206) — outer index is the (comma-OR'd) value, inner index
    /// is the component, in declaration order.
    ///
    /// Each returned document is a *full* filter (`tenant_id`,
    /// `resource_type`, `param_name` = the composite's own name, plus the
    /// component's typed predicate) — every row for every component of a
    /// composite shares `param_name` with the composite itself. Repeated
    /// component types also require their declared `composite_slot`.
    ///
    /// Every predicate is additionally ANDed with `{value_field: {"$ne":
    /// null}}` for the component's own value field (review finding: an
    /// absence-shaped predicate like `Ne` — `build_quantity_filter`/
    /// `build_number_filter` emit `{field: {"$not": {...}}}`,
    /// `build_date_filter_doc` emits `{field: {"$ne": start}}` for an
    /// instant — is satisfied by a document where `field` does not exist at
    /// all. Unlike a plain parameter (where `param_name` alone already
    /// scopes a filter to rows of one value type, see
    /// `ne_filter_stays_scoped_to_tenant_resource_and_param`), every
    /// component of a composite shares the *same* `param_name`, so without
    /// this conjunct a `ne` component filter would also be satisfied by a
    /// sibling component's row in the same `composite_group` — e.g.
    /// `code-value-quantity=http://loinc.org|8302-2$ne150` would match the
    /// token row for a resource whose value IS 150, because that token row
    /// has no `value_quantity_value` field to fail the `$not`. `$ne: null`
    /// (not `$exists`) is required: it is what the generation-2 partial
    /// value indexes are built to cover, and applying it uniformly (not only
    /// for `Ne`) keeps every component type on one code path. A component
    /// type with no indexed value field (`Composite`, `Special` — neither
    /// occurs today, since the registry does not nest composites and
    /// `Special` cannot be a composite's declared sub-parameter type) is
    /// rejected explicitly rather than silently skipping the conjunct.
    ///
    /// Errors from the typed builders (e.g. a malformed quantity component)
    /// propagate: a malformed composite value is a 400, same as a malformed
    /// plain value.
    ///
    /// Also returns, per component, whether its parsed value used the `Ne`
    /// prefix (`negated`) — quantity/number `Ne` builds `{field: {"$not":
    /// ...}}` and date `Ne` builds `{field: {"$ne": ...}}`, both of which are
    /// bounded only by "field exists", not by the value itself. Callers use
    /// this to keep an unbounded `ne` arm out of the driver-probe role; see
    /// `composite_driver_probe`.
    fn composite_component_filters(
        &self,
        tenant_id: &str,
        resource_type: &str,
        param: &SearchParameter,
    ) -> StorageResult<Vec<Vec<ComponentFilter>>> {
        if param.values.is_empty() {
            return Err(StorageError::Search(SearchError::QueryParseError {
                message: format!("Search parameter '{}' has no values", param.name),
            }));
        }

        let mut result = Vec::with_capacity(param.values.len());
        // Match the extractor's per-type, declaration-order slot numbering.
        // A unique type does not need a slot predicate, so old rows for
        // composites with distinct component types remain searchable.
        let mut counts = HashMap::<SearchParamType, usize>::new();
        for component in &param.components {
            *counts.entry(component.param_type).or_default() += 1;
        }
        for value in &param.values {
            let component_values = crate::search::composite_value::split_composite_value(
                &value.value,
                &param.components,
            )?;

            let mut per_component = Vec::with_capacity(param.components.len());
            let mut seen = HashMap::<SearchParamType, i32>::new();
            for (component, component_value) in param.components.iter().zip(component_values) {
                let negated = component_value.prefix == SearchPrefix::Ne;
                let value_field = value_field_for(component.param_type).ok_or_else(|| {
                    StorageError::Search(SearchError::InvalidComposite {
                        message: format!(
                            "composite component '{}' of parameter '{}' has type {:?}, which \
                             has no indexed value field and cannot be scoped as a composite \
                             predicate",
                            component.param_name, param.name, component.param_type
                        ),
                    })
                })?;

                let targets: Vec<String> = if component.param_type == SearchParamType::Reference {
                    let registry = self.tenant_registry(tenant_id);
                    let registry = registry.read();
                    crate::search::resolve_param_targets(
                        &registry,
                        resource_type,
                        &component.param_name,
                    )
                } else {
                    Vec::new()
                };

                let synthetic = super::composite_search::component_param(
                    param,
                    component,
                    component_value.clone(),
                );
                // A composite's date component is compared as a point on
                // `value_date`, as on every backend: only a standalone date
                // parameter is range-aware (#1391).
                let predicate = if component.param_type == SearchParamType::Date {
                    self.build_date_filter(&component_value, &synthetic.name, "value_date")?
                } else {
                    self.build_index_value_filter(&synthetic, &component_value, &targets)?
                };

                let mut scoped = doc! {
                    "tenant_id": tenant_id,
                    "resource_type": resource_type,
                    "param_name": &param.name,
                };
                let slot = seen.entry(component.param_type).or_default();
                *slot += 1;
                if counts[&component.param_type] > 1 {
                    scoped.insert("composite_slot", *slot);
                }
                scoped.insert(
                    "$and",
                    vec![
                        Bson::Document(doc! { value_field: { "$ne": Bson::Null } }),
                        Bson::Document(predicate),
                    ],
                );
                per_component.push(ComponentFilter {
                    filter: scoped,
                    negated,
                });
            }
            result.push(per_component);
        }
        Ok(result)
    }

    /// Reject a repeated-type composite if an older matching component row
    /// lacks its slot. Without this probe a slot-constrained query can report
    /// a false negative until the tenant's index is rebuilt with `$reindex`.
    pub(super) async fn preflight_legacy_composites(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        parameters: &[SearchParameter],
        contained: bool,
        mut session: Option<&mut mongodb::ClientSession>,
    ) -> StorageResult<()> {
        let collection = db.collection::<Document>(if contained {
            MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION
        } else {
            MongoBackend::SEARCH_INDEX_COLLECTION
        });
        let probe_index = if contained {
            CONTAINED_COMPOSITE_SLOT_PROBE_INDEX
        } else {
            COMPOSITE_SLOT_PROBE_INDEX
        };
        for param in parameters
            .iter()
            .filter(|p| p.param_type == SearchParamType::Composite && p.modifier.is_none())
        {
            let mut seen = HashSet::new();
            if !param
                .components
                .iter()
                .any(|component| !seen.insert(component.param_type))
            {
                continue;
            }
            let normal_filters =
                self.composite_component_filters(tenant_id, resource_type, param)?;
            if !contained
                && normal_filters
                    .iter()
                    .any(|value| value.iter().all(|c| c.negated))
            {
                // The driver planner's existing all-ne error takes precedence.
                continue;
            }
            let filters = if contained {
                self.contained_composite_component_filters(tenant_id, resource_type, param)?
                    .into_iter()
                    .map(|value| value.into_iter().map(|c| c.filter).collect::<Vec<_>>())
                    .collect::<Vec<_>>()
            } else {
                normal_filters
                    .into_iter()
                    .map(|value| value.into_iter().map(|c| c.filter).collect::<Vec<_>>())
                    .collect::<Vec<_>>()
            };
            for value in filters {
                for mut filter in value {
                    if filter.remove("composite_slot").is_none() {
                        continue;
                    }
                    // Keep the typed value predicate: a row for another
                    // candidate value does not require this query to fail.
                    let legacy = doc! { "$and": [
                        filter,
                        { "composite_slot": { "$exists": false } },
                        { "composite_group": { "$exists": true } },
                    ] };
                    let found = match session.as_deref_mut() {
                        Some(s) => {
                            collection
                                .find_one(legacy)
                                .search_deadline()?
                                .hint(mongodb::options::Hint::Name(probe_index.to_string()))
                                .session(s)
                                .await
                        }
                        None => {
                            collection
                                .find_one(legacy)
                                .search_deadline()?
                                .hint(mongodb::options::Hint::Name(probe_index.to_string()))
                                .await
                        }
                    }
                    .or_query_error("Failed to probe legacy MongoDB composite rows")?;
                    if found.is_some() {
                        return Err(StorageError::Search(SearchError::InvalidComposite {
                            message: format!(
                                "composite search parameter '{}' has rows without component slots; run $reindex for this tenant",
                                param.name
                            ),
                        }));
                    }
                }
            }
        }
        Ok(())
    }

    /// Counts documents matching `filter`, bounded by `limit`, using
    /// `count_documents` outside a transaction or an aggregate
    /// `$match/$limit/$group/$count` probe inside one — MongoDB's `count`
    /// command cannot run inside a multi-document transaction, which is
    /// exactly why the ifNoneExist matcher in `storage.rs` already uses the
    /// aggregate form when it has a session.
    ///
    /// The two branches count different things and are NOT interchangeable:
    /// the session branch `$group`s by `$resource_id` before `$count`, so it
    /// counts distinct *resource ids* — matching what the ifNoneExist
    /// matcher's own probe (`storage.rs`, same `$group`/`$count` shape)
    /// compares against; the no-session branch's `count_documents` counts
    /// `search_index` *rows*, matching what `matching_resource_ids`'s plain
    /// per-param probe (`search_index.count_documents(filter)`, no
    /// grouping) compares against. A composite's driver-arm probe can
    /// return more rows than resources (a composite_group's several
    /// component rows share one resource_id), so each caller must compare
    /// this count only against its own kind of probe, never mix the two.
    async fn probe_count(
        &self,
        search_index: &mongodb::Collection<Document>,
        filter: Document,
        limit: u64,
        session: Option<&mut mongodb::ClientSession>,
    ) -> StorageResult<u64> {
        match session {
            Some(s) => {
                let pipeline = vec![
                    doc! { "$match": filter },
                    doc! { "$limit": limit as i64 },
                    doc! { "$group": { "_id": "$resource_id" } },
                    doc! { "$count": "n" },
                ];
                let cursor = search_index
                    .aggregate(pipeline)
                    .search_deadline()?
                    .session(&mut *s)
                    .await
                    .or_query_error(
                        "Failed to probe search_index for composite driver (session)",
                    )?;
                let docs = super::storage::collect_session_documents(cursor, s).await?;
                Ok(docs
                    .first()
                    .and_then(|d| d.get_i32("n").ok())
                    .map(|n| n as u64)
                    .unwrap_or(0))
            }
            None => search_index
                .count_documents(filter)
                .search_deadline()?
                .limit(limit)
                .await
                .or_query_error("Failed to probe search_index for composite driver"),
        }
    }

    /// Selects the most selective *non-`ne`* component filter for each value
    /// of a composite parameter and returns the combined driver filter plus
    /// its total probe count — or `Ok(None)` when every value has at least
    /// one zero-count component, meaning the composite can match nothing at
    /// all.
    ///
    /// Only non-negated (`prefix != Ne`) components are probed and eligible
    /// as a value's driver arm. Measured on a 228M-row corpus: an unbounded
    /// `ne` component predicate is index-bounded only by "field exists" and
    /// needs a FETCH per row, so scanning it as a driver arm (or even just
    /// probing it with a limit) took 18.7 minutes over 5.9M keys/docs; the
    /// same predicate costs 11ms once bounded to a batch of candidate ids in
    /// `composite_pair_check`. A value's driver arm is otherwise its
    /// lowest-count eligible component filter: if that minimum is zero, no
    /// `composite_group` can satisfy every component of that value (one
    /// component never occurs at all), so the value contributes nothing and
    /// is dropped. If a value has no non-negated component at all (every
    /// component of it uses `Ne`, e.g. `ne5$ne7` on a number+number
    /// composite), there is no bounded arm to drive from and this returns
    /// `SearchError::InvalidComposite`. The composite's overall driver filter
    /// is the `$or` of the surviving values' arms (or the single arm when
    /// there is one); the returned count is the sum of their probe counts,
    /// used only to compete with other parameters for the driver slot in
    /// `matching_resource_ids`.
    pub(super) async fn composite_driver_probe(
        &self,
        search_index: &mongodb::Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        param: &SearchParameter,
        probe_limit: u64,
        mut session: Option<&mut mongodb::ClientSession>,
    ) -> StorageResult<Option<(Document, u64)>> {
        let per_value_filters =
            self.composite_component_filters(tenant_id, resource_type, param)?;

        let mut arms: Vec<Document> = Vec::new();
        let mut total: u64 = 0;
        for component_filters in per_value_filters {
            let mut best: Option<(Document, u64)> = None;
            let mut has_driver_candidate = false;
            for component_filter in component_filters {
                if component_filter.negated {
                    continue;
                }
                has_driver_candidate = true;
                let count = self
                    .probe_count(
                        search_index,
                        component_filter.filter.clone(),
                        probe_limit,
                        session.as_deref_mut(),
                    )
                    .await?;
                if best.as_ref().is_none_or(|(_, prev)| count < *prev) {
                    best = Some((component_filter.filter, count));
                }
            }
            if !has_driver_candidate {
                return Err(all_ne_composite_error(&param.name));
            }
            if let Some((filter_doc, count)) = best {
                if count > 0 {
                    arms.push(filter_doc);
                    total += count;
                }
            }
        }

        if arms.is_empty() {
            return Ok(None);
        }

        let filter = if arms.len() == 1 {
            arms.into_iter().next().expect("checked non-empty above")
        } else {
            doc! { "$or": Bson::Array(arms.into_iter().map(Bson::Document).collect()) }
        };
        Ok(Some((filter, total)))
    }

    /// Checks a candidate batch against a composite parameter: for each
    /// value, for each component, fetches `(resource_id, composite_group)`
    /// pairs bounded to the batch, intersects them across components
    /// (`composite_search::intersect_component_pairs`), and unions the
    /// surviving ids across values (comma is OR). Every component is used
    /// here regardless of its `negated` flag — unlike `composite_driver_probe`,
    /// which must never probe or drive off an unbounded `ne` arm, this
    /// function only ever queries a component's filter ANDed with
    /// `resource_id: {"$in": candidates}`, so even a `ne` component's
    /// existence-bounded predicate is cheap: measured at 11ms bounded to a
    /// batch, versus 18.7 minutes unbounded on a 228M-row corpus.
    ///
    /// `candidates` bounds every query issued here — this is the per-batch
    /// check reused by both `matching_resource_ids` (no session) and the
    /// ifNoneExist matcher in `storage.rs` (with a transaction session).
    ///
    /// `hint` (#1528 review finding 5) names an index to force via
    /// `Hint::Name`. Candidate membership uses `idx_search_composite` to
    /// seek through the bounded IDs; transactional conditional matching
    /// retains its own access selection.
    ///
    /// The queries themselves live in [`composite_pair_matches`], which the
    /// filter planner's composite membership (`search_plan`) calls with the
    /// same hint, so both paths share one implementation.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn composite_pair_check(
        &self,
        search_index: &mongodb::Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        param: &SearchParameter,
        candidates: &HashSet<String>,
        hint: Option<&str>,
        session: Option<&mut mongodb::ClientSession>,
    ) -> StorageResult<HashSet<String>> {
        if candidates.is_empty() {
            return Ok(HashSet::new());
        }

        let values: Vec<Vec<Document>> = self
            .composite_component_filters(tenant_id, resource_type, param)?
            .into_iter()
            .map(|value| value.into_iter().map(|c| c.filter).collect())
            .collect();
        composite_pair_matches(search_index, &values, candidates, hint, session).await
    }

    fn build_index_value_filter(
        &self,
        param: &SearchParameter,
        value: &SearchValue,
        reference_targets: &[String],
    ) -> StorageResult<Document> {
        match param.name.as_str() {
            "_text" | "_content" => {
                return Err(StorageError::Search(SearchError::TextSearchNotAvailable));
            }
            "_id" | "_lastUpdated" => {
                return Err(StorageError::Search(SearchError::QueryParseError {
                    message: format!(
                        "Special parameter '{}' should be resolved against resources, not search_index",
                        param.name
                    ),
                }));
            }
            _ => {}
        }

        match param.param_type {
            SearchParamType::String => self.build_string_filter(param, value),
            SearchParamType::Token => self.build_token_filter(param, value),
            SearchParamType::Date => build_date_range_filter_doc(value, &param.name),
            SearchParamType::Number => self.build_number_filter(&param.name, value),
            SearchParamType::Reference => {
                self.build_reference_filter(param, value, reference_targets)
            }
            SearchParamType::Uri => self.build_uri_filter(param, value),
            SearchParamType::Quantity => self.build_quantity_filter(&param.name, value),
            SearchParamType::Composite => {
                // Composite parameters are planned by `composite_component_filters`
                // (each component gets its own scoped filter document) and never
                // flow through the per-value dispatcher: there is no single
                // "composite value" predicate to build here. Reaching this arm
                // means a composite parameter escaped that planning path (e.g.
                // via `build_search_index_filter`, which now guards against it
                // too) — #1206. This is a genuine internal error (a bug in this
                // backend, not a bad request), so it maps to 500 like the guard
                // in `build_search_index_filter`, not `InvalidComposite` (400).
                Err(internal_error(format!(
                    "composite parameter '{}' reached the per-value filter dispatcher; it must \
                     be planned via composite_component_filters",
                    param.name
                )))
            }
            SearchParamType::Special => Err(StorageError::Search(
                SearchError::UnsupportedParameterType {
                    param_type: format!("special parameter {}", param.name),
                },
            )),
        }
    }

    fn build_string_filter(
        &self,
        param: &SearchParameter,
        value: &SearchValue,
    ) -> StorageResult<Document> {
        if value.prefix != SearchPrefix::Eq {
            return Err(StorageError::Search(SearchError::QueryParseError {
                message: format!(
                    "Unsupported prefix '{}' for string parameter '{}'",
                    value.prefix, param.name
                ),
            }));
        }

        // `value_string` holds the value as written, so the insensitive
        // variants ask Mongo for a case-insensitive regex (`$options: "i"`)
        // rather than relying on a pre-lowercased index. `:exact` compares the
        // raw value, which is what makes it case-sensitive per the spec.
        match param.modifier.as_ref() {
            None => Ok(doc! {
                "value_string": {
                    "$regex": format!("^{}", regex_escape(&value.value)),
                    "$options": "i"
                }
            }),
            Some(SearchModifier::Exact) => Ok(doc! { "value_string": value.value.as_str() }),
            // `:text` on a string is a case-insensitive partial match,
            // implemented here as a substring match (same as `:contains`).
            Some(SearchModifier::Contains | SearchModifier::Text) => Ok(doc! {
                "value_string": {
                    "$regex": regex_escape(&value.value),
                    "$options": "i"
                }
            }),
            Some(other) => Err(StorageError::Search(SearchError::UnsupportedModifier {
                modifier: other.to_string(),
                param_type: "string".to_string(),
            })),
        }
    }

    fn build_token_filter(
        &self,
        param: &SearchParameter,
        value: &SearchValue,
    ) -> StorageResult<Document> {
        if value.prefix != SearchPrefix::Eq {
            return Err(StorageError::Search(SearchError::QueryParseError {
                message: format!(
                    "Unsupported prefix '{}' for token parameter '{}'",
                    value.prefix, param.name
                ),
            }));
        }

        match param.modifier.as_ref() {
            None => {}
            // `:text` (contains) and `:code-text` (starts-with) match the
            // token's display text (Coding.display / CodeableConcept.text).
            Some(m @ (SearchModifier::Text | SearchModifier::CodeText)) => {
                let escaped = regex_escape(&value.value);
                let regex = if *m == SearchModifier::CodeText {
                    format!("^{}", escaped)
                } else {
                    escaped
                };
                return Ok(doc! {
                    "value_token_display": { "$regex": regex, "$options": "i" }
                });
            }
            Some(SearchModifier::OfType) => return Ok(Self::build_of_type_filter(&value.value)),
            Some(other) => {
                return Err(StorageError::Search(SearchError::UnsupportedModifier {
                    modifier: other.to_string(),
                    param_type: "token".to_string(),
                }));
            }
        }

        if let Some((system, code)) = value.value.split_once('|') {
            if system.is_empty() {
                // |code - match code with no system (#1388). An absent field
                // matches `null`; a `code` element has no system property
                // either, and its row carries the marker (#1379).
                Ok(doc! {
                    "value_token_system": {
                        "$in": [
                            Bson::Null,
                            Bson::String(String::new()),
                            crate::search::IMPLICIT_TOKEN_SYSTEM,
                        ]
                    },
                    "value_token_code": code,
                })
            } else if code.is_empty() {
                Ok(doc! { "value_token_system": system })
            } else {
                // The named system, or a `code` element, whose system is
                // implicit and not verifiable here (#1379).
                Ok(doc! {
                    "value_token_system": {
                        "$in": crate::search::implicit_system_candidates(system).to_vec()
                    },
                    "value_token_code": code,
                })
            }
        } else {
            Ok(doc! { "value_token_code": &value.value })
        }
    }

    /// Builds the `:of-type` predicate (#1408): `type-system|type-code|value`
    /// against the identifier row's `value_identifier_type_system` /
    /// `value_identifier_type_code` / `value_token_code`.
    ///
    /// An empty part is not compared, as on SQLite and PostgreSQL
    /// (`|MR|12345` is "typed MR, in any system"). Anything but three parts
    /// matches nothing, as on PostgreSQL and Elasticsearch: the spec requires
    /// all three, and guessing which one is absent would over-match. A row
    /// written without the type fields — an identifier with no `type`, or one
    /// indexed before they were stored — simply fails the equality.
    fn build_of_type_filter(value: &str) -> Document {
        let parts: Vec<&str> = value.splitn(3, '|').collect();
        let [type_system, type_code, identifier_value] = parts[..] else {
            return Self::match_nothing();
        };

        let mut filter = Document::new();
        if !identifier_value.is_empty() {
            filter.insert("value_token_code", identifier_value);
        }
        if !type_system.is_empty() {
            filter.insert("value_identifier_type_system", type_system);
        }
        if !type_code.is_empty() {
            filter.insert("value_identifier_type_code", type_code);
        }
        if filter.is_empty() {
            return Self::match_nothing();
        }
        filter
    }

    /// A `search_index` predicate no row satisfies.
    fn match_nothing() -> Document {
        doc! { "resource_id": { "$in": Bson::Array(Vec::new()) } }
    }

    /// The `Type/id` (or absolute URL) a `:[type]` reference search names, or
    /// `None` when the value names another type (`subject:Patient=Group/1`),
    /// which no reference can satisfy.
    fn typed_reference(type_name: &str, value: &str) -> Option<String> {
        let base = strip_reference_version(value);
        if !base.contains('/') {
            return Some(format!("{type_name}/{base}"));
        }
        let mut segments = base.rsplit('/');
        let _id = segments.next();
        (segments.next() == Some(type_name)).then(|| base.to_string())
    }

    /// The identifier-row predicate of one `:identifier` value, in the token
    /// grammar SQLite and PostgreSQL use for it: `system|value`, `system|`,
    /// `|value` (no system) or a bare value.
    fn identifier_predicate(value: &str) -> Document {
        match value.split_once('|') {
            Some(("", code)) => doc! {
                "value_token_system": { "$in": [Bson::Null, Bson::String(String::new())] },
                "value_token_code": code,
            },
            Some((system, "")) => doc! { "value_token_system": system },
            Some((system, code)) => doc! {
                "value_token_system": system,
                "value_token_code": code,
            },
            None => doc! { "value_token_code": value },
        }
    }

    /// Resolves a reference `:identifier` parameter (#1408) into its complete
    /// `search_index` filter, or `None` when no resource carries the
    /// identifier — and so nothing can match.
    ///
    /// Same meaning as SQLite and PostgreSQL give it: the reference's *target*
    /// has the identifier. Those backends express it as a sub-select on the
    /// target's `identifier` rows; MongoDB has no join a filter document can
    /// carry, so the targets are read first and the parameter becomes one
    /// `$in` over their `Type/id` — each with an anchored `_history` regex, so
    /// a versioned reference matches too and every entry stays index-bounded.
    ///
    /// The lookup is scoped to the tenant, which is load-bearing (another
    /// tenant's identifiers must not decide this tenant's matches), and to the
    /// parameter's declared target types, which is what lets it use the token
    /// index: every value index leads with `resource_type`.
    async fn resolve_reference_identifier(
        &self,
        search_index: &mongodb::Collection<Document>,
        tenant_id: &str,
        resource_type: &str,
        param: &SearchParameter,
    ) -> StorageResult<Option<Document>> {
        let predicates: Vec<Bson> = param
            .values
            .iter()
            .map(|value| Bson::Document(Self::identifier_predicate(&value.value)))
            .collect();

        let targets: Vec<String> = {
            let registry = self.tenant_registry(tenant_id);
            let registry = registry.read();
            crate::search::resolve_param_targets(&registry, resource_type, &param.name)
        };

        let mut lookup = doc! { "tenant_id": tenant_id };
        if !targets.is_empty() {
            lookup.insert("resource_type", doc! { "$in": targets });
        }
        lookup.insert("param_name", "identifier");
        lookup.insert("$or", Bson::Array(predicates));

        let mut cursor = search_index
            .find(lookup)
            .search_deadline()?
            .projection(doc! { "resource_type": 1, "resource_id": 1, "_id": 0 })
            .await
            .or_query_error("Failed to resolve :identifier targets")?;

        let mut found: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        loop {
            let batch = read_cursor_batch(&mut cursor, CANDIDATE_BATCH_SIZE).await?;
            let read = batch.len();
            for row in &batch {
                if let (Ok(target_type), Ok(target_id)) =
                    (row.get_str("resource_type"), row.get_str("resource_id"))
                {
                    found.insert(format!("{target_type}/{target_id}"));
                }
            }
            if found.len() > MAX_IDENTIFIER_TARGETS {
                return Err(StorageError::Search(SearchError::TooManyResults {
                    count: found.len(),
                    max: MAX_IDENTIFIER_TARGETS,
                }));
            }
            if read < CANDIDATE_BATCH_SIZE {
                break;
            }
        }
        if found.is_empty() {
            return Ok(None);
        }

        Ok(Some(Self::identifier_targets_filter(
            tenant_id,
            resource_type,
            &param.name,
            found,
            self.references_normalized(),
        )))
    }

    /// The filter a resolved `:identifier` parameter becomes: the referencing
    /// rows whose `value_reference` is one of `targets`, at any version.
    fn identifier_targets_filter(
        tenant_id: &str,
        resource_type: &str,
        param_name: &str,
        targets: impl IntoIterator<Item = String>,
        normalized: bool,
    ) -> Document {
        let mut references: Vec<Bson> = Vec::new();
        for target in targets {
            if !normalized {
                references.push(Bson::RegularExpression(bson::Regex {
                    pattern: format!("^{}/_history/", regex_escape(&target)),
                    options: String::new(),
                }));
            }
            references.push(Bson::String(target));
        }
        doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "param_name": param_name,
            "value_reference": { "$in": references },
        }
    }

    /// Builds the `search_index` filter for a `Reference`-typed parameter.
    ///
    /// #1083: bare-id search (`subject=123`) used to emit a single
    /// unanchored `$regex: "/123$"`, forcing MongoDB to scan every key in
    /// the index. When the registry declares target types
    /// (`reference_targets`, resolved once by the caller), this builds an
    /// index-bounded `$or` instead: an `$in` of the bare id plus each
    /// `Target/id`; one anchored `^Target/id/_history/` regex per target;
    /// and anchored `^https?://.*/id$` / `^https?://.*/id/_history/`
    /// regexes for absolute-URL references. Every branch must stay
    /// bounded, or MongoDB abandons the index for the whole `$or`
    /// (measured: 827,985 keys+docs / 263s with one unanchored arm vs. 53
    /// keys / 11ms with all bounded). With no declared targets, this falls
    /// back to today's unchanged two-branch filter. The qualified form
    /// (`subject=Patient/123`) also grows an anchored `_history` arm.
    ///
    /// Divergence from SQLite: SQLite's bare form matches any `Type/id`;
    /// Mongo's matches only declared target types, by design, since an
    /// unbounded per-any-type arm can't be index-bounded.
    fn build_reference_filter(
        &self,
        param: &SearchParameter,
        value: &SearchValue,
        reference_targets: &[String],
    ) -> StorageResult<Document> {
        self.build_reference_filter_for(
            param,
            value,
            reference_targets,
            self.references_normalized(),
        )
    }

    /// [`Self::build_reference_filter`] with the storage shape made explicit:
    /// `normalized` means stored `value_reference` values carry no version
    /// suffix and absolute URLs are indexed under `value_reference_target`.
    fn build_reference_filter_for(
        &self,
        param: &SearchParameter,
        value: &SearchValue,
        reference_targets: &[String],
        normalized: bool,
    ) -> StorageResult<Document> {
        if value.prefix != SearchPrefix::Eq {
            return Err(StorageError::Search(SearchError::QueryParseError {
                message: format!(
                    "Unsupported prefix '{}' for reference parameter '{}'",
                    value.prefix, param.name
                ),
            }));
        }

        // :contains - case-insensitive substring match on the stored reference.
        if matches!(param.modifier.as_ref(), Some(SearchModifier::Contains)) {
            return Ok(doc! {
                "value_reference": {
                    "$regex": regex_escape(&value.value),
                    "$options": "i"
                }
            });
        }

        // :text (contains) / :code-text (starts-with) match Reference.display.
        if matches!(
            param.modifier.as_ref(),
            Some(SearchModifier::Text | SearchModifier::CodeText)
        ) {
            let escaped = regex_escape(&value.value);
            let regex = if matches!(param.modifier.as_ref(), Some(SearchModifier::CodeText)) {
                format!("^{}", escaped)
            } else {
                escaped
            };
            return Ok(doc! {
                "value_reference_display": { "$regex": regex, "$options": "i" }
            });
        }

        // `:below` / `:above` - URL/path hierarchy on the stored reference,
        // the shapes `build_uri_filter` uses (#1408). Canonical `|version`
        // comparison is not implemented, as on the other backends.
        if matches!(param.modifier.as_ref(), Some(SearchModifier::Below)) {
            return Ok(reference_below_filter(value.value.trim_end_matches('/')));
        }
        if matches!(param.modifier.as_ref(), Some(SearchModifier::Above)) {
            let parents = crate::search::compute_parent_uris(&value.value)
                .ok_or_else(|| crate::search::uri::above_value_too_large(&param.name))?;
            return Ok(doc! { "value_reference": { "$in": parents } });
        }

        // `:[type]` (#1408): `subject:Patient=123` is `subject=Patient/123`,
        // so it takes the qualified branch below and can never match
        // `Group/123`.
        let typed;
        let reference = match param.modifier.as_ref() {
            None => value.value.as_str(),
            Some(SearchModifier::Type(type_name)) => {
                match Self::typed_reference(type_name, &value.value) {
                    Some(reference) => {
                        typed = reference;
                        typed.as_str()
                    }
                    None => return Ok(Self::match_nothing()),
                }
            }
            // `:identifier` is resolved by `resolve_reference_identifier`
            // before any filter is built; a path that does not do that has
            // no way to honour it.
            Some(modifier) => {
                return Err(StorageError::Search(SearchError::UnsupportedModifier {
                    modifier: modifier.to_string(),
                    param_type: "reference".to_string(),
                }));
            }
        };

        if reference.contains('/') {
            // Version-agnostic, like every other backend: a versioned search
            // value names the resource, not one version of it.
            let base = strip_reference_version(reference);
            if normalized {
                return Ok(doc! { "value_reference": base });
            }
            return Ok(doc! {
                "$or": [
                    { "value_reference": base },
                    {
                        "value_reference": {
                            "$regex": format!("^{}/_history/", regex_escape(base))
                        }
                    }
                ]
            });
        }

        if reference_targets.is_empty() {
            return Ok(doc! {
                "$or": [
                    { "value_reference": &value.value },
                    {
                        "value_reference": {
                            "$regex": format!("/{}$", regex_escape(&value.value))
                        }
                    }
                ]
            });
        }

        if normalized {
            // Exact point lookups only: `Target/id` (and the bare id) on
            // `value_reference`, plus the same `Target/id` on the side field
            // that absolute URLs are reduced to.
            let mut in_values: Vec<Bson> = vec![Bson::String(value.value.clone())];
            let mut target_values: Vec<Bson> = Vec::new();
            let mut seen: HashSet<&str> = HashSet::new();
            for target in reference_targets {
                if !seen.insert(target.as_str()) {
                    continue;
                }
                let qualified = format!("{target}/{}", value.value);
                in_values.push(Bson::String(qualified.clone()));
                target_values.push(Bson::String(qualified));
            }
            return Ok(doc! { "$or": [
                { "value_reference": { "$in": in_values } },
                { "value_reference_target": { "$in": target_values } },
            ] });
        }

        let escaped_id = regex_escape(&value.value);
        let mut in_values: Vec<Bson> = vec![Bson::String(value.value.clone())];
        let mut history_arms: Vec<Bson> = Vec::new();
        let mut seen_targets: HashSet<&str> = HashSet::new();
        for target in reference_targets {
            if !seen_targets.insert(target.as_str()) {
                continue;
            }
            in_values.push(Bson::String(format!("{target}/{}", value.value)));
            history_arms.push(Bson::Document(doc! {
                "value_reference": {
                    "$regex": format!("^{}/{escaped_id}/_history/", regex_escape(target))
                }
            }));
        }

        let mut or_arms: Vec<Bson> = vec![Bson::Document(doc! {
            "value_reference": { "$in": in_values }
        })];
        or_arms.extend(history_arms);
        // Anchored absolute-URL arms: still match `http://.../Patient/123`
        // and its `_history` versions, which the bounded `Target/id` arms
        // above cannot express. The `^https?://` prefix keeps both branches
        // index-bounded (see the doc comment above).
        or_arms.push(Bson::Document(doc! {
            "value_reference": { "$regex": format!("^https?://.*/{escaped_id}$") }
        }));
        or_arms.push(Bson::Document(doc! {
            "value_reference": { "$regex": format!("^https?://.*/{escaped_id}/_history/") }
        }));

        Ok(doc! { "$or": or_arms })
    }

    fn build_uri_filter(
        &self,
        param: &SearchParameter,
        value: &SearchValue,
    ) -> StorageResult<Document> {
        if value.prefix != SearchPrefix::Eq {
            return Err(StorageError::Search(SearchError::QueryParseError {
                message: format!(
                    "Unsupported prefix '{}' for uri parameter '{}'",
                    value.prefix, param.name
                ),
            }));
        }

        match param.modifier.as_ref() {
            None | Some(SearchModifier::Exact) => Ok(doc! { "value_uri": &value.value }),
            Some(SearchModifier::Contains) => Ok(doc! {
                "value_uri": {
                    "$regex": regex_escape(&value.value)
                }
            }),
            // `:below`: the value itself or anything under `value/`. One
            // anchored regex, no `$or`: MongoDB takes the literal prefix
            // for the index bounds on idx_search_uri_v2 and applies the
            // `(/|$)` tail as a filter on the keys it walks (#1002).
            Some(SearchModifier::Below) => Ok(doc! {
                "value_uri": {
                    "$regex": format!(
                        "^{}(/|$)",
                        regex_escape(value.value.trim_end_matches('/'))
                    )
                }
            }),
            // `:above`: the value or any path-segment parent of it, as a
            // point lookup per candidate (#1002).
            Some(SearchModifier::Above) => {
                let parents = crate::search::compute_parent_uris(&value.value)
                    .ok_or_else(|| crate::search::uri::above_value_too_large(&param.name))?;
                Ok(doc! { "value_uri": { "$in": parents } })
            }
            Some(other) => Err(StorageError::Search(SearchError::UnsupportedModifier {
                modifier: other.to_string(),
                param_type: "uri".to_string(),
            })),
        }
    }

    fn build_date_filter(
        &self,
        value: &SearchValue,
        param: &str,
        field: &str,
    ) -> StorageResult<Document> {
        build_date_filter_doc(value, param, field)
    }

    /// Builds a MongoDB filter for a quantity parameter.
    ///
    /// Value form: `[prefix]number[|system|code]` (or the `number|code` shorthand),
    /// read by the grammar every backend shares
    /// ([`FhirQuantityValue`](crate::search::FhirQuantityValue)): only an
    /// unescaped `|` separates. The comparison runs on `value_quantity_value`;
    /// an optional system/code further constrain `value_quantity_system` /
    /// `value_quantity_unit` (the extractor stores the quantity code under the
    /// unit field). Per the FHIR number search spec (see
    /// `crate::search::range`), `eq`/`ne` match the implicit-precision range
    /// derived from the number's textual form (`60` ⇒ `[59.5, 60.5)`), while
    /// `gt`/`lt`/`ge`/`le`/`sa`/`eb` compare against the exact value.
    ///
    /// A number part that is not a number is an error here, never a filter —
    /// see [`invalid_number_value`].
    fn build_quantity_filter(&self, param: &str, value: &SearchValue) -> StorageResult<Document> {
        let quantity = crate::search::FhirQuantityValue::parse(&value.value)
            .map_err(|error| invalid_number_value(param, &value.value, &error))?;

        // #2602: a row is the closed interval `[value_quantity_value,
        // value_quantity_high]`; a point row is the case `low = high`.
        let mut filter =
            Self::quantity_interval_filter(&quantity.number.interval_predicate(value.prefix));
        if let Some(system) = quantity.system {
            filter.insert("value_quantity_system", system);
        }
        if let Some(code) = quantity.code {
            filter.insert("value_quantity_unit", code);
        }

        Ok(filter)
    }

    /// The filter a [`QuantityIntervalPredicate`] makes on the stored interval:
    /// one group is a flat document (one condition per bound, bounds on the
    /// same field merged), several groups an `$or` of such documents.
    ///
    /// A group with no bound on the lower end (`gt`, `ge`, `eb`, the upper arm
    /// of `ne`) also gets `value_quantity_value: {$ne: null}` (#2730).
    /// `idx_search_quantity_v2` and `idx_search_quantity_high` are partial on
    /// that field existing, and a condition on `value_quantity_high` alone
    /// does not imply it, so without the guard the planner may use neither
    /// and reads every row of the resource type. Every quantity row stores
    /// its lower end (an open one as a finite sentinel), so the guard never
    /// changes the result. `$ne: null` rather than `$exists`, as the date
    /// filter does: the planner accepts it as implying the partial filter.
    fn quantity_interval_filter(predicate: &crate::search::QuantityIntervalPredicate) -> Document {
        use crate::search::{Cmp, QuantityBound};
        let group_doc = |group: &[QuantityBound]| {
            let mut doc = Document::new();
            let high_field = if group.contains(&QuantityBound::RangeOnly) {
                QUANTITY_RANGE_HIGH_FIELD
            } else {
                VALUE_QUANTITY_HIGH
            };
            for bound in group {
                let (field, cmp, v) = match *bound {
                    QuantityBound::Low(c, v) => (VALUE_QUANTITY_VALUE, c, v),
                    QuantityBound::High(c, v) => (high_field, c, v),
                    // A proper Range (low < high) is the one that carries the
                    // sparse `value_quantity_range_high`, so the shared
                    // predicate's `[Low(Lt,a), High(Ge,a), RangeOnly]` group
                    // is `value < a AND range_high >= a`: its `High` bound
                    // moves to that field (a `$gte` also implies it exists,
                    // which is `RangeOnly`) and serves
                    // `idx_search_quantity_range` with no hint.
                    QuantityBound::RangeOnly => continue,
                };
                let op = match cmp {
                    Cmp::Lt => "$lt",
                    Cmp::Le => "$lte",
                    Cmp::Gt => "$gt",
                    Cmp::Ge => "$gte",
                };
                match doc.get_document_mut(field) {
                    Ok(existing) => {
                        existing.insert(op, v);
                    }
                    Err(_) => {
                        doc.insert(field, doc! { op: v });
                    }
                }
            }
            // Decided from the bounds, not from the built document. A
            // `RangeOnly` group always has a lower bound and is served by the
            // range index, which is partial on its own field.
            let bounds_low = group
                .iter()
                .any(|b| matches!(b, QuantityBound::Low(..) | QuantityBound::RangeOnly));
            if !bounds_low {
                doc.insert(VALUE_QUANTITY_VALUE, doc! { "$ne": Bson::Null });
            }
            doc
        };
        match predicate.any_of.as_slice() {
            [only] => group_doc(only),
            groups => {
                let arms: Vec<Bson> = groups
                    .iter()
                    .map(|g| Bson::Document(group_doc(g)))
                    .collect();
                doc! { "$or": arms }
            }
        }
    }

    /// Builds a MongoDB filter for a number parameter, comparing against
    /// `value_number`. Per the FHIR number search spec (see
    /// `crate::search::range`), `eq`/`ne` match the implicit-precision range
    /// derived from the number's textual form (`60` ⇒ `[59.5, 60.5)`, `60.0`
    /// ⇒ `[59.95, 60.05)`), while `gt`/`lt`/`ge`/`le`/`sa`/`eb` compare
    /// against the exact value.
    ///
    /// A value that is not a number is an error here, never a filter — see
    /// [`invalid_number_value`].
    fn build_number_filter(&self, param: &str, value: &SearchValue) -> StorageResult<Document> {
        let number = crate::search::FhirNumberValue::parse(&value.value)
            .map_err(|error| invalid_number_value(param, &value.value, &error))?;
        Ok(doc! { "value_number": Self::numeric_condition(value.prefix, &number)? })
    }

    /// The comparison `prefix` makes against a numeric field, shared by the
    /// number and quantity filters.
    fn numeric_condition(
        prefix: SearchPrefix,
        number: &crate::search::FhirNumberValue,
    ) -> StorageResult<Document> {
        let parsed = number.value;
        Ok(match prefix {
            SearchPrefix::Ap => {
                let (lo, hi) = number.approx_range();
                doc! { "$gte": lo, "$lte": hi }
            }
            SearchPrefix::Eq => {
                let (lo, hi) = number.implicit_range();
                doc! { "$gte": lo, "$lt": hi }
            }
            SearchPrefix::Ne => {
                let (lo, hi) = number.implicit_range();
                doc! { "$not": { "$gte": lo, "$lt": hi } }
            }
            _ => {
                let op = Self::prefix_to_mongo_operator(prefix)?;
                doc! { op: parsed }
            }
        })
    }

    /// Maps a comparator prefix to its MongoDB query operator. The number and
    /// quantity filters only route `gt`/`lt`/`ge`/`le`/`sa`/`eb` through here:
    /// `eq`/`ne` build the implicit-precision range and `ap` its delta range
    /// directly in `build_number_filter` / `build_quantity_filter`.
    fn prefix_to_mongo_operator(prefix: SearchPrefix) -> StorageResult<&'static str> {
        match prefix {
            SearchPrefix::Eq => Ok("$eq"),
            SearchPrefix::Ne => Ok("$ne"),
            SearchPrefix::Gt | SearchPrefix::Sa => Ok("$gt"),
            SearchPrefix::Lt | SearchPrefix::Eb => Ok("$lt"),
            SearchPrefix::Ge => Ok("$gte"),
            SearchPrefix::Le => Ok("$lte"),
            SearchPrefix::Ap => Err(internal_error(
                "`ap` has no single MongoDB operator; numeric_condition builds its range"
                    .to_string(),
            )),
        }
    }

    pub(super) fn build_resource_filter(
        &self,
        tenant_id: &str,
        resource_type: &str,
        query: &SearchQuery,
        missing_support: &MissingSupport,
        matched_ids: Option<&HashSet<String>>,
        cursor: Option<(&PageCursor, &CursorKeyset)>,
    ) -> StorageResult<Document> {
        self.build_resource_filter_with(
            tenant_id,
            resource_type,
            query,
            missing_support,
            matched_ids,
            cursor,
            MissingCondition::Either,
        )
    }

    /// [`Self::build_resource_filter`] with the `:missing=true` condition
    /// chosen by the caller. `MissingCondition::Either` is what every page,
    /// cursor and candidate check uses and yields the same document as before
    /// this parameter existed.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn build_resource_filter_with(
        &self,
        tenant_id: &str,
        resource_type: &str,
        query: &SearchQuery,
        missing_support: &MissingSupport,
        matched_ids: Option<&HashSet<String>>,
        cursor: Option<(&PageCursor, &CursorKeyset)>,
        missing: MissingCondition,
    ) -> StorageResult<Document> {
        let mut stamped_seen: HashSet<&str> = HashSet::new();
        let mut unstamped_pushed = false;
        let mut conditions = vec![doc! {
            "tenant_id": tenant_id,
            "resource_type": resource_type,
            "is_deleted": false,
        }];

        // A version-restricted search (#2254) matches only resources stored
        // under that version. Such queries never reach the planner's
        // index-driven arms (`resource_filter_plan` returns `None` for them),
        // so every page and count built from this filter applies the
        // predicate before its limit.
        if let Some(version) = query.stored_fhir_version() {
            conditions.push(doc! { "fhir_version": version });
        }

        if let Some(ids) = matched_ids {
            if ids.len() > result_id_cap() {
                return Err(StorageError::Search(SearchError::TooManyResults {
                    count: ids.len(),
                    max: result_id_cap(),
                }));
            }
            let id_values = ids.iter().cloned().map(Bson::String).collect::<Vec<_>>();
            conditions.push(doc! {
                "id": { "$in": Bson::Array(id_values) }
            });
        }

        for param in &query.parameters {
            if missing_support.is_resource_parameter(param) {
                match missing {
                    MissingCondition::Either => {
                        conditions.push(missing_resource_condition(&param.name));
                    }
                    MissingCondition::Stamped => {
                        if stamped_seen.insert(param.name.as_str()) {
                            conditions.push(doc! { "missing_params": param.name.as_str() });
                        }
                    }
                    MissingCondition::Unstamped => {
                        if !unstamped_pushed {
                            unstamped_pushed = true;
                            conditions.push(doc! {
                                "missing_params": { "$exists": false },
                                SEARCH_ROWS_PENDING_FIELD: { "$exists": false },
                            });
                        }
                    }
                }
                continue;
            }
            match param.name.as_str() {
                "_id" => {
                    conditions.push(self.build_resource_id_condition(param)?);
                }
                "_lastUpdated" => {
                    conditions.extend(self.build_resource_last_updated_conditions(param)?);
                }
                _ => {}
            }
        }

        if let Some((cursor, keyset)) = cursor {
            conditions.push(self.build_cursor_condition(cursor, keyset)?);
        }

        if conditions.len() == 1 {
            return Ok(conditions.remove(0));
        }

        Ok(doc! {
            "$and": Bson::Array(conditions.into_iter().map(Bson::Document).collect())
        })
    }

    fn build_resource_id_condition(&self, param: &SearchParameter) -> StorageResult<Document> {
        // `:missing` is a presence test on `id`, not a value to compare
        // against it — resolved before the values loop so the boolean
        // literal ("true"/"false") is never consumed as an id (#1055).
        if matches!(param.modifier, Some(SearchModifier::Missing)) {
            let wants_missing = param
                .values
                .first()
                .map(|v| v.value == "true")
                .unwrap_or(false);
            return Ok(if wants_missing {
                doc! { "id": Bson::Null }
            } else {
                doc! { "id": { "$ne": Bson::Null } }
            });
        }

        let negated = match &param.modifier {
            None => false,
            Some(SearchModifier::Not) => true,
            Some(other) => {
                return Err(StorageError::Search(SearchError::UnsupportedModifier {
                    modifier: other.to_string(),
                    param_type: param.param_type.to_string(),
                }));
            }
        };

        let mut ids = Vec::new();
        for value in &param.values {
            if value.prefix != SearchPrefix::Eq {
                return Err(StorageError::Search(SearchError::QueryParseError {
                    message: format!("Unsupported prefix '{}' for _id parameter", value.prefix),
                }));
            }
            ids.push(value.value.clone());
        }

        Ok(match (ids.len(), negated) {
            (1, false) => doc! { "id": ids.remove(0) },
            (1, true) => doc! { "id": { "$ne": ids.remove(0) } },
            (_, false) => doc! {
                "id": { "$in": Bson::Array(ids.into_iter().map(Bson::String).collect()) }
            },
            (_, true) => doc! {
                "id": { "$nin": Bson::Array(ids.into_iter().map(Bson::String).collect()) }
            },
        })
    }

    fn build_resource_last_updated_conditions(
        &self,
        param: &SearchParameter,
    ) -> StorageResult<Vec<Document>> {
        match &param.modifier {
            None => {
                let mut conditions = param
                    .values
                    .iter()
                    .map(|value| self.build_date_filter(value, &param.name, "last_updated"))
                    .collect::<StorageResult<Vec<_>>>()?;

                // #1062: comma-separated `_lastUpdated` values are OR, the
                // same defect and fix as `build_search_index_filter` above
                // (see the comment there). Returning a single combined
                // document - instead of one document per value - keeps
                // `build_resource_filter` unchanged: it still `extend`s
                // whatever comes back into the top-level `$and`, so two
                // *separate* `_lastUpdated` parameters (the repeated form)
                // still AND.
                if conditions.len() <= 1 {
                    return Ok(conditions);
                }
                Ok(vec![doc! {
                    "$or": Bson::Array(conditions.drain(..).map(Bson::Document).collect()),
                }])
            }
            // Presence test on `last_updated`, mirroring `_id:missing` above.
            // Every live resource carries a `last_updated`, so `:missing=true`
            // is trivially empty and `:missing=false` trivially everything -
            // but the boolean literal must never reach `build_date_filter`
            // (#1055: it previously 400'd there as an unparseable date).
            Some(SearchModifier::Missing) => {
                let wants_missing = param
                    .values
                    .first()
                    .map(|v| v.value == "true")
                    .unwrap_or(false);
                Ok(vec![if wants_missing {
                    doc! { "last_updated": Bson::Null }
                } else {
                    doc! { "last_updated": { "$ne": Bson::Null } }
                }])
            }
            Some(other) => Err(StorageError::Search(SearchError::UnsupportedModifier {
                modifier: other.to_string(),
                param_type: param.param_type.to_string(),
            })),
        }
    }

    /// The keyset predicate for `cursor` over `keyset`'s field, in the
    /// order [`Self::build_sort_document`] produces for the same query:
    /// the sorted field first, then `id` in the same direction as the sorted
    /// field (mirrored in previous mode) as the tie-break when the field is
    /// not `id` itself.
    fn build_cursor_condition(
        &self,
        cursor: &PageCursor,
        keyset: &CursorKeyset,
    ) -> StorageResult<Document> {
        self.build_cursor_condition_on_field(cursor, keyset, keyset.field.as_str())
    }

    /// Only ID cursors can be evaluated against search-index rows. Timestamp
    /// cursors depend on resource metadata and must retain their existing path.
    fn build_index_cursor_filter(
        &self,
        cursor: Option<(&PageCursor, &CursorKeyset)>,
    ) -> StorageResult<Option<Document>> {
        match cursor {
            Some((cursor, keyset)) if keyset.field == CursorKeysetField::Id => self
                .build_cursor_condition_on_field(cursor, keyset, "resource_id")
                .map(Some),
            _ => Ok(None),
        }
    }

    fn build_cursor_condition_on_field(
        &self,
        cursor: &PageCursor,
        keyset: &CursorKeyset,
        field: &str,
    ) -> StorageResult<Document> {
        let invalid = || {
            StorageError::Search(SearchError::InvalidCursor {
                cursor: cursor.encode(),
            })
        };
        let boundary = match (keyset.field, cursor.sort_values().first()) {
            (CursorKeysetField::LastUpdated, Some(CursorValue::String(value))) => {
                let timestamp = DateTime::parse_from_rfc3339(value)
                    .map_err(|_| invalid())?
                    .with_timezone(&Utc);
                Bson::DateTime(chrono_to_bson(timestamp))
            }
            (CursorKeysetField::Id, Some(CursorValue::String(value))) => {
                Bson::String(value.clone())
            }
            _ => return Err(invalid()),
        };

        let previous = cursor.direction() == CursorDirection::Previous;
        // Rows strictly after the boundary in page order: past it along the
        // sort direction, flipped when walking back to the previous page.
        let ascending = (keyset.direction == crate::types::SortDirection::Ascending) != previous;
        let field_op = if ascending { "$gt" } else { "$lt" };
        // `id` follows the direction of the sorted field (see
        // `build_sort_document`), so the tie-break uses the same operator.
        let id_op = field_op;

        let id = cursor.resource_id().to_string();

        if keyset.field == CursorKeysetField::Id {
            return Ok(doc! { field: { field_op: boundary } });
        }

        // The `$or` alone is only a filter: MongoDB then starts the index walk
        // at the first row of the type and discards everything before the
        // cursor, so a deep page reads every row ahead of it. The redundant
        // inclusive bound on the sorted field (every row the `$or` accepts
        // satisfies it) gives the planner a range to seek to on
        // `RESOURCES_TYPE_SCAN_INDEX`.
        let inclusive_op = if ascending { "$gte" } else { "$lte" };
        Ok(doc! {
            field: { inclusive_op: boundary.clone() },
            "$or": [
                { field: { field_op: boundary.clone() } },
                { field: boundary, "id": { id_op: id } }
            ]
        })
    }

    fn build_sort_document(
        &self,
        query: &SearchQuery,
        previous_mode: bool,
    ) -> StorageResult<Document> {
        if query.sort.is_empty() {
            return Ok(if previous_mode {
                doc! { "last_updated": 1_i32, "id": 1_i32 }
            } else {
                doc! { "last_updated": -1_i32, "id": -1_i32 }
            });
        }

        let mut sort = Document::new();

        for directive in &query.sort {
            let field = match directive.parameter.as_str() {
                "_lastUpdated" => "last_updated",
                "_id" | "id" => "id",
                other => {
                    return Err(StorageError::Search(
                        SearchError::UnsupportedParameterType {
                            param_type: format!("sort parameter '{}'", other),
                        },
                    ));
                }
            };

            let mut dir = if directive.direction == crate::types::SortDirection::Descending {
                -1_i32
            } else {
                1_i32
            };

            if previous_mode {
                dir = -dir;
            }

            sort.insert(field, dir);
        }

        // The tie-break follows the direction of `last_updated` (already
        // negated in previous mode) so the order is one that
        // `RESOURCES_TYPE_SCAN_INDEX` serves forward or backward.
        if !sort.contains_key("id") {
            let id_dir =
                sort.get_i32("last_updated")
                    .unwrap_or(if previous_mode { 1_i32 } else { -1_i32 });
            sort.insert("id", id_dir);
        }

        Ok(sort)
    }

    /// A body-less row for id-only reads: the id and `last_updated` the page
    /// cursor needs, with `Null` content. Never leaves the id-only paths.
    fn document_to_id_row(
        &self,
        tenant: &TenantContext,
        fallback_resource_type: &str,
        doc: Document,
    ) -> StorageResult<StoredResource> {
        let id = doc
            .get_str("id")
            .map_err(|e| internal_error(format!("Missing resource id in search result: {}", e)))?
            .to_string();
        let last_updated = doc
            .get_datetime("last_updated")
            .map(bson_to_chrono)
            .unwrap_or_else(|_| Utc::now());
        Ok(StoredResource::from_storage(
            fallback_resource_type,
            id,
            String::new(),
            tenant.tenant_id().clone(),
            Value::Null,
            last_updated,
            last_updated,
            None,
            FhirVersion::default_enabled(),
        ))
    }

    fn document_to_stored_resource(
        &self,
        tenant: &TenantContext,
        fallback_resource_type: &str,
        doc: Document,
    ) -> StorageResult<StoredResource> {
        let resource_type = doc
            .get_str("resource_type")
            .ok()
            .unwrap_or(fallback_resource_type)
            .to_string();

        let id = doc
            .get_str("id")
            .map_err(|e| internal_error(format!("Missing resource id in search result: {}", e)))?
            .to_string();

        let version_id = doc
            .get_str("version_id")
            .map_err(|e| internal_error(format!("Missing version_id in search result: {}", e)))?
            .to_string();

        let payload = doc.get_document("data").map_err(|e| {
            internal_error(format!("Missing resource payload in search result: {}", e))
        })?;

        let content = bson::from_bson::<Value>(Bson::Document(payload.clone())).map_err(|e| {
            serialization_error(format!("Failed to deserialize resource payload: {}", e))
        })?;

        let now = Utc::now();
        let created_at = doc
            .get_datetime("created_at")
            .map(bson_to_chrono)
            .unwrap_or(now);

        let last_updated = doc
            .get_datetime("last_updated")
            .map(bson_to_chrono)
            .unwrap_or(created_at);

        let deleted_at = match doc.get("deleted_at") {
            Some(Bson::DateTime(value)) => Some(bson_to_chrono(value)),
            _ => None,
        };

        let fhir_version = doc
            .get_str("fhir_version")
            .ok()
            .and_then(FhirVersion::from_storage)
            .unwrap_or_else(FhirVersion::default_enabled);

        Ok(StoredResource::from_storage(
            resource_type,
            id,
            version_id,
            tenant.tenant_id().clone(),
            content,
            created_at,
            last_updated,
            deleted_at,
            fhir_version,
        ))
    }

    async fn find_matching_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        search_params_str: &str,
    ) -> StorageResult<Vec<StoredResource>> {
        let Some(query) = self.conditional_query(tenant, resource_type, search_params_str)? else {
            return Ok(Vec::new());
        };

        let result = <Self as SearchProvider>::search(self, tenant, &query).await?;
        Ok(result.resources.items)
    }

    /// Builds the search a conditional interaction's criteria describe, or
    /// `None` when they select nothing. The parsing is
    /// [`crate::search::build_conditional_query`], shared by every backend so
    /// criteria mean what they mean as a direct search (#1312).
    fn conditional_query(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        criteria: &str,
    ) -> StorageResult<Option<SearchQuery>> {
        let registry_arc = self.tenant_registry(tenant.tenant_id().as_str());
        let registry = registry_arc.read();
        crate::search::build_conditional_query(
            &registry,
            resource_type,
            criteria,
            crate::search::ResourceTypeScope::version(self.config().fhir_version),
        )
    }

    /// Types already-split criteria pairs, for the in-transaction
    /// `ifNoneExist` resolver, which drives the `search_index` collection
    /// parameter by parameter instead of running a [`SearchQuery`].
    ///
    /// Through [`crate::search::build_conditional_query_from_pairs`], not the
    /// bare parameter builder, so criteria made only of result parameters
    /// (`_count=1`) are refused as on every other conditional path rather
    /// than typed to nothing and read as "no match" — which would create
    /// (#1542).
    pub(super) fn build_search_parameters(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        params: &[(String, String)],
    ) -> StorageResult<Vec<SearchParameter>> {
        let registry_arc = self.tenant_registry(tenant.tenant_id().as_str());
        let registry = registry_arc.read();
        let query = crate::search::build_conditional_query_from_pairs(
            &registry,
            resource_type,
            params,
            crate::search::ResourceTypeScope::version(self.config().fhir_version),
        )?;
        Ok(query.map(|query| query.parameters).unwrap_or_default())
    }

    fn merge_unique(target: &mut Vec<StoredResource>, additions: Vec<StoredResource>) {
        let mut seen: HashSet<String> = target
            .iter()
            .map(|r| format!("{}/{}", r.resource_type(), r.id()))
            .collect();
        for resource in additions {
            let key = format!("{}/{}", resource.resource_type(), resource.id());
            if seen.insert(key) {
                target.push(resource);
            }
        }
    }

    /// Resolves forward `_include` directives for `search()`/`search_param_sorted()`,
    /// one directive at a time, capped at `self.config().max_included_resources`
    /// per directive.
    ///
    /// `search()` only resolves hop 1 of `_include` inline — `:iterate`
    /// continuation is the REST layer's job against
    /// [`crate::core::resolve_includes_iterate_continuation`] (#1063), so each
    /// directive is copied with `iterate: false` before delegating to
    /// [`IncludeProvider::resolve_includes`] and only its own hop-1 result is
    /// counted against the cap. The cap is applied per directive rather than as
    /// one shared budget so that an earlier directive exhausting its cap cannot
    /// starve a later, unrelated one (#1061) — this mirrors the per-directive
    /// cap the previous inline extractor enforced, and lives here (a `search()`
    /// contract) rather than on the `IncludeProvider` trait itself, which has no
    /// concept of a resource-count budget.
    async fn resolve_forward_includes_capped(
        &self,
        tenant: &TenantContext,
        matches: &[StoredResource],
        forward: &[IncludeDirective],
    ) -> StorageResult<Vec<StoredResource>> {
        let limit = self.config().max_included_resources.max(1);

        let mut included: Vec<StoredResource> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut truncated_labels: Vec<String> = Vec::new();

        for directive in forward {
            let hop1 = IncludeDirective {
                iterate: false,
                ..directive.clone()
            };
            let resolved = self
                .resolve_includes(tenant, matches, std::slice::from_ref(&hop1))
                .await?;

            let mut directive_count = 0usize;
            for resource in resolved {
                let key = format!("{}/{}", resource.resource_type(), resource.id());
                if seen.contains(&key) {
                    continue;
                }
                if directive_count >= limit {
                    truncated_labels.push(format!(
                        "_include={}:{}",
                        directive.source_type, directive.search_param
                    ));
                    break;
                }
                seen.insert(key);
                directive_count += 1;
                included.push(resource);
            }
        }

        if !truncated_labels.is_empty() {
            included.push(crate::core::include_truncation_outcome(
                tenant,
                matches
                    .first()
                    .map(|r| r.fhir_version())
                    .unwrap_or_else(FhirVersion::default_enabled),
                limit,
                &truncated_labels.join(","),
                "increase HFS_MONGODB_MAX_INCLUDED_RESOURCES to raise the limit",
            ));
        }

        Ok(included)
    }

    /// Streams the `resource_id`s in `search_index` matching `filter`, capped
    /// at `limit` distinct ids.
    ///
    /// Replaces an unbounded `Collection::distinct("resource_id", ..)`: a
    /// `distinct` reply is a single BSON document capped at 16 MiB by mongod,
    /// which a wide reverse-reference set can exceed (error 17217, ~372k
    /// 36-char ids) — reachable on realistic corpora (#1061). A driver-paged
    /// `find` cursor can be abandoned as soon as `limit` distinct ids are
    /// seen, so neither the wire reply nor our memory scales with the
    /// referring set's true size.
    ///
    /// No `sort`: `resource_id` is not a prefix of `idx_search_reference`
    /// (`tenant_id`, `resource_type`, `param_name`, `value_reference`), so an
    /// in-memory sort would itself risk MongoDB's 32 MiB sort limit. Ids come
    /// back in index order, so which ids survive a given truncation is stable
    /// for a fixed index state (not otherwise meaningful or API-specified).
    async fn referring_resource_ids(
        search_index: &mongodb::Collection<Document>,
        filter: Document,
        limit: usize,
    ) -> StorageResult<(Vec<String>, bool)> {
        let mut cursor = search_index
            .find(filter)
            .search_deadline()?
            .projection(doc! { "resource_id": 1_i32, "_id": 0_i32 })
            .batch_size(1000)
            .await
            .or_query_error("Failed to query search_index for revinclude")?;

        let mut seen: HashSet<String> = HashSet::new();
        let mut ids: Vec<String> = Vec::new();
        let mut truncated = false;

        while cursor
            .advance()
            .await
            .or_query_error("Failed to advance search_index cursor")?
        {
            let doc = cursor
                .deserialize_current()
                .or_query_error("Failed to deserialize search_index document")?;
            let Ok(resource_id) = doc.get_str("resource_id") else {
                continue;
            };
            if !seen.insert(resource_id.to_string()) {
                continue;
            }
            if ids.len() >= limit {
                truncated = true;
                break;
            }
            ids.push(resource_id.to_string());
        }

        Ok((ids, truncated))
    }
}

#[async_trait]
impl IncludeProvider for MongoBackend {
    /// Delegates to the shared, registry-driven resolver so `_include` (and
    /// `:iterate`) follows the same search-parameter definitions (with
    /// FHIRPath expression evaluation) used to build the index, instead of a
    /// backend-specific reference extractor that looked the search parameter
    /// up as a literal JSON field name and disagreed with it whenever the
    /// parameter name differed from the element (e.g.
    /// `Encounter:service-provider` -> `serviceProvider`).
    async fn resolve_includes(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
        includes: &[IncludeDirective],
    ) -> StorageResult<Vec<StoredResource>> {
        crate::core::resolve_includes_iterative(self, tenant, resources, includes).await
    }
}

/// Upper bound on one absolute-reference regex pattern, in bytes. Larger id
/// sets are split across several patterns, one `$or` arm each.
const REVINCLUDE_ABSOLUTE_PATTERN_MAX_BYTES: usize = 16 * 1024;

/// The `$or` predicate over `value_reference` that a `_revinclude` directive
/// matches for a page of `(resource_type, id)` targets.
///
/// Stored references keep whatever form the resource carried, so each target
/// can appear as:
/// - `Type/id` or a bare `id` (exact strings), and `Type/id/_history/N` (one
///   anchored prefix regex per target) — together the first arm's `$in`;
/// - `http(s)://host/.../Type/id[/_history/N]` — one arm per chunk of ids:
///   `$and` of the anchored `^https?://` prefix and a type-qualified
///   alternation over the page's ids (split when the pattern would exceed
///   [`REVINCLUDE_ABSOLUTE_PATTERN_MAX_BYTES`]).
///
/// The alternation lives in a separate `$and` clause on purpose: MongoDB drops
/// index bounds for any regex containing `|`, so inside one `$in` it scans the
/// whole `(tenant, type, param)` key range. As the second clause it is only a
/// filter over the keys the prefix clause bounds to the absolute-reference
/// range (measured: 50k keys instead of 200k, ~12x faster at 500 ids). The
/// type is part of the pattern so `http://x/Practitioner/1` does not match a
/// `Patient/1` target (#1083, #2296).
///
/// With `normalized` (version suffixes stripped at write time, absolute URLs
/// reduced to `value_reference_target`) the filter is two exact `$in` arms and
/// no regex at all.
fn revinclude_reference_filter<'a>(
    targets: impl IntoIterator<Item = (&'a str, &'a str)>,
    normalized: bool,
) -> Document {
    use std::collections::{BTreeMap, BTreeSet};

    let mut by_type: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (resource_type, id) in targets {
        by_type.entry(resource_type).or_default().insert(id);
    }

    let mut exact: BTreeSet<String> = BTreeSet::new();
    for (resource_type, ids) in &by_type {
        for id in ids {
            exact.insert(format!("{resource_type}/{id}"));
            exact.insert((*id).to_string());
        }
    }
    if normalized {
        let qualified: Vec<Bson> = by_type
            .iter()
            .flat_map(|(resource_type, ids)| {
                ids.iter()
                    .map(move |id| Bson::String(format!("{resource_type}/{id}")))
            })
            .collect();
        let in_values: Vec<Bson> = exact.into_iter().map(Bson::String).collect();
        return doc! { "$or": [
            { "value_reference": { "$in": in_values } },
            { "value_reference_target": { "$in": qualified } },
        ] };
    }
    let mut in_values: Vec<Bson> = exact.into_iter().map(Bson::String).collect();
    for (resource_type, ids) in &by_type {
        for id in ids {
            in_values.push(Bson::RegularExpression(bson::Regex {
                pattern: format!(
                    "^{}/{}/_history/",
                    regex_escape(resource_type),
                    regex_escape(id)
                ),
                options: String::new(),
            }));
        }
    }
    let mut arms: Vec<Document> =
        vec![doc! { "value_reference": { "$in": Bson::Array(in_values) } }];

    const SUFFIX: &str = ")(?:/_history/[^/]*)?$";
    let absolute_arm = |pattern: String| {
        doc! { "$and": [
            { "value_reference": Bson::RegularExpression(bson::Regex {
                pattern: "^https?://".to_string(),
                options: String::new(),
            }) },
            { "value_reference": Bson::RegularExpression(bson::Regex {
                pattern,
                options: String::new(),
            }) },
        ] }
    };
    for (resource_type, ids) in &by_type {
        let prefix = format!("^https?://.*/{}/(?:", regex_escape(resource_type));
        let mut alternation = String::new();
        for id in ids {
            let escaped = regex_escape(id);
            if !alternation.is_empty()
                && prefix.len() + alternation.len() + escaped.len() + SUFFIX.len() + 1
                    > REVINCLUDE_ABSOLUTE_PATTERN_MAX_BYTES
            {
                arms.push(absolute_arm(format!("{prefix}{alternation}{SUFFIX}")));
                alternation.clear();
            }
            if !alternation.is_empty() {
                alternation.push('|');
            }
            alternation.push_str(&escaped);
        }
        if !alternation.is_empty() {
            arms.push(absolute_arm(format!("{prefix}{alternation}{SUFFIX}")));
        }
    }

    doc! { "$or": arms }
}

/// Splits the normalized two-field `$or` of [`revinclude_reference_filter`]
/// into one filter per field (each merged with `base`); any other shape stays
/// a single filter.
fn split_revinclude_queries(base: &Document, reference_filter: Document) -> Vec<Document> {
    let normalized_arms = match reference_filter.get_array("$or") {
        Ok(arms)
            if arms.len() == 2
                && arms.iter().all(|arm| {
                    arm.as_document().is_some_and(|d| {
                        d.contains_key("value_reference")
                            || d.contains_key("value_reference_target")
                    })
                })
                && arms[1]
                    .as_document()
                    .is_some_and(|d| d.contains_key("value_reference_target")) =>
        {
            Some(arms.clone())
        }
        _ => None,
    };
    match normalized_arms {
        Some(arms) => arms
            .into_iter()
            .filter_map(|arm| arm.as_document().cloned())
            .map(|arm| {
                let mut query = base.clone();
                query.extend(arm);
                query
            })
            .collect(),
        None => {
            let mut query = base.clone();
            query.extend(reference_filter);
            vec![query]
        }
    }
}

#[async_trait]
impl RevincludeProvider for MongoBackend {
    async fn resolve_revincludes(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
        revincludes: &[IncludeDirective],
    ) -> StorageResult<Vec<StoredResource>> {
        if resources.is_empty() || revincludes.is_empty() {
            return Ok(Vec::new());
        }

        let db = self.get_database().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let search_index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        let resources_collection = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        // See the matching comment in `resolve_includes`: per directive, not shared.
        let limit = self.config().max_included_resources.max(1);

        let mut included: Vec<StoredResource> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut truncated_labels: Vec<String> = Vec::new();

        for revinclude in revincludes {
            if revinclude.source_type.is_empty() {
                continue;
            }

            let index_filter = doc! {
                "tenant_id": tenant_id,
                "resource_type": &revinclude.source_type,
                "param_name": &revinclude.search_param,
            };
            let reference_filter = revinclude_reference_filter(
                resources
                    .iter()
                    .map(|resource| (resource.resource_type(), resource.id())),
                self.references_normalized(),
            );

            // Bounded, streamed id resolution (#1061) — see
            // `referring_resource_ids`. `reference_values` above is already
            // bounded by the page; this is what previously was not.
            //
            // Normalized mode: one query per field instead of a two-field
            // `$or`. On a real server the `$or` made the planner pick
            // `idx_search_composite` and scan every `subject` row of the type
            // (1500 documents examined for 4 matches), while each arm alone
            // uses its own value index. Ids are merged and capped here.
            let queries = split_revinclude_queries(&index_filter, reference_filter);
            let mut matching_ids: Vec<String> = Vec::new();
            let mut index_truncated = false;
            for query in queries {
                let (ids, truncated) =
                    Self::referring_resource_ids(&search_index, query, limit).await?;
                index_truncated |= truncated;
                for id in ids {
                    if matching_ids.contains(&id) {
                        continue;
                    }
                    if matching_ids.len() >= limit {
                        index_truncated = true;
                        break;
                    }
                    matching_ids.push(id);
                }
            }

            if matching_ids.is_empty() {
                continue;
            }

            let id_bson: Vec<Bson> = matching_ids.into_iter().map(Bson::String).collect();
            let resource_filter = doc! {
                "tenant_id": tenant_id,
                "resource_type": &revinclude.source_type,
                "is_deleted": false,
                "id": { "$in": Bson::Array(id_bson) },
            };

            let docs = collect_documents(
                resources_collection
                    .find(resource_filter)
                    .search_deadline()?
                    .await
                    .or_query_error("Failed to fetch revinclude resources")?,
            )
            .await?;

            let mut directive_count = 0usize;
            let mut directive_truncated = index_truncated;
            for doc in docs {
                let stored =
                    self.document_to_stored_resource(tenant, &revinclude.source_type, doc)?;
                let key = format!("{}/{}", stored.resource_type(), stored.id());
                if seen.contains(&key) {
                    continue;
                }
                if directive_count >= limit {
                    directive_truncated = true;
                    break;
                }
                seen.insert(key);
                directive_count += 1;
                included.push(stored);
            }

            if directive_truncated {
                truncated_labels.push(format!(
                    "_revinclude={}:{}",
                    revinclude.source_type, revinclude.search_param
                ));
            }
        }

        if !truncated_labels.is_empty() {
            included.push(crate::core::include_truncation_outcome(
                tenant,
                resources
                    .first()
                    .map(|r| r.fhir_version())
                    .unwrap_or_else(FhirVersion::default_enabled),
                limit,
                &truncated_labels.join(","),
                "increase HFS_MONGODB_MAX_INCLUDED_RESOURCES to raise the limit",
            ));
        }

        Ok(included)
    }
}

#[cfg(test)]
mod date_filter_tests {
    use super::*;

    fn filter(raw: &str) -> Document {
        build_date_filter_doc(&SearchValue::parse(raw), "date", "value_date").expect("valid date")
    }

    fn bounds(d: &Document) -> &Document {
        d.get_document("value_date").expect("field doc")
    }

    fn at(rfc3339: &str) -> BsonDateTime {
        chrono_to_bson(
            DateTime::parse_from_rfc3339(rfc3339)
                .expect("test instant")
                .with_timezone(&Utc),
        )
    }

    /// The two arms of an `ne` filter: before the range, or at/after its end.
    fn ne_bounds(d: &Document) -> (BsonDateTime, BsonDateTime) {
        let arms = d.get_array("$or").expect("$or");
        assert_eq!(arms.len(), 2);
        let arm = |i: usize, op: &str| {
            *arms[i]
                .as_document()
                .and_then(|a| a.get_document("value_date").ok())
                .and_then(|b| b.get_datetime(op).ok())
                .unwrap_or_else(|| panic!("arm {i} has no {op}: {d}"))
        };
        (arm(0, "$lt"), arm(1, "$gte"))
    }

    /// #519: every prefix arm over the period a partial date names, pinned
    /// without a live MongoDB. `1995-10` spans [1995-10-01, 1995-11-01).
    #[test]
    fn partial_dates_compare_as_periods() {
        let oct = at("1995-10-01T00:00:00Z");
        let nov = at("1995-11-01T00:00:00Z");

        let eq = filter("1995-10");
        assert_eq!(bounds(&eq).get_datetime("$gte").unwrap(), &oct);
        assert_eq!(bounds(&eq).get_datetime("$lt").unwrap(), &nov);

        // ne: outside the period, either side.
        assert_eq!(ne_bounds(&filter("ne1995-10")), (oct, nov));

        // gt/sa start at the period's end; le runs to it.
        assert_eq!(
            bounds(&filter("gt1995-10")).get_datetime("$gte").unwrap(),
            &nov
        );
        assert_eq!(
            bounds(&filter("sa1995-10")).get_datetime("$gte").unwrap(),
            &nov
        );
        assert_eq!(
            bounds(&filter("le1995-10")).get_datetime("$lt").unwrap(),
            &nov
        );

        // lt/eb and ge compare against the start.
        assert_eq!(
            bounds(&filter("lt1995-10")).get_datetime("$lt").unwrap(),
            &oct
        );
        assert_eq!(
            bounds(&filter("eb1995-10")).get_datetime("$lt").unwrap(),
            &oct
        );
        assert_eq!(
            bounds(&filter("ge1995-10")).get_datetime("$gte").unwrap(),
            &oct
        );
    }

    /// Every precision derives its own range end — a value with a time
    /// included. It used to be an instant compared with `$eq`/`$ne`/`$gt`/
    /// `$lte`, so `eq…T08:30:00Z` missed a stored `…T08:30:00.123Z` (#1297).
    #[test]
    fn precision_decides_the_period_end() {
        assert_eq!(
            bounds(&filter("1995")).get_datetime("$lt").unwrap(),
            &at("1996-01-01T00:00:00Z")
        );
        assert_eq!(
            bounds(&filter("1995-10-02")).get_datetime("$lt").unwrap(),
            &at("1995-10-03T00:00:00Z")
        );

        let second = at("1995-10-02T08:30:00Z");
        let next_second = at("1995-10-02T08:30:01Z");

        let eq = filter("eq1995-10-02T08:30:00Z");
        assert_eq!(bounds(&eq).get_datetime("$gte").unwrap(), &second);
        assert_eq!(bounds(&eq).get_datetime("$lt").unwrap(), &next_second);

        assert_eq!(
            ne_bounds(&filter("ne1995-10-02T08:30:00Z")),
            (second, next_second)
        );
        // gt is strictly after the whole second; le runs to its end.
        assert_eq!(
            bounds(&filter("gt1995-10-02T08:30:00Z"))
                .get_datetime("$gte")
                .unwrap(),
            &next_second
        );
        assert_eq!(
            bounds(&filter("le1995-10-02T08:30:00Z"))
                .get_datetime("$lt")
                .unwrap(),
            &next_second
        );
        assert_eq!(
            bounds(&filter("lt1995-10-02T08:30:00Z"))
                .get_datetime("$lt")
                .unwrap(),
            &second
        );
        assert_eq!(
            bounds(&filter("ge1995-10-02T08:30:00Z"))
                .get_datetime("$gte")
                .unwrap(),
            &second
        );
    }

    /// Minute precision is valid in FHIR search and used to be a 400 here.
    #[test]
    fn minute_precision_is_a_one_minute_range() {
        let eq = filter("2013-04-05T09:20-04:00");
        assert_eq!(
            bounds(&eq).get_datetime("$gte").unwrap(),
            &at("2013-04-05T13:20:00Z")
        );
        assert_eq!(
            bounds(&eq).get_datetime("$lt").unwrap(),
            &at("2013-04-05T13:21:00Z")
        );
    }

    /// BSON holds milliseconds. A finer search value is the millisecond it
    /// falls in, so a client echoing microseconds still finds the stored date.
    #[test]
    fn fractions_are_clamped_to_the_millisecond() {
        let eq = filter("2021-11-10T16:48:57.246958-08:00");
        assert_eq!(
            bounds(&eq).get_datetime("$gte").unwrap(),
            &at("2021-11-11T00:48:57.246Z")
        );
        assert_eq!(
            bounds(&eq).get_datetime("$lt").unwrap(),
            &at("2021-11-11T00:48:57.247Z")
        );
    }

    /// #1296: a `+` offset that form decoding turned into a space.
    #[test]
    fn a_decoded_plus_is_the_same_instant() {
        assert_eq!(
            filter("2013-04-05T18:50:00 05:30"),
            filter("2013-04-05T18:50:00+05:30")
        );
        assert_eq!(
            bounds(&filter("2013-04-05T18:50:00 05:30"))
                .get_datetime("$gte")
                .unwrap(),
            &at("2013-04-05T13:20:00Z")
        );
    }

    /// ap on a point: the shared window, the range widened by one unit of a
    /// date-only precision on each side (#1391; it was ±12h around the start).
    #[test]
    fn ap_on_a_point_uses_the_shared_window() {
        let ap = filter("ap1995-10-02");
        assert_eq!(
            bounds(&ap).get_datetime("$gte").unwrap(),
            &at("1995-10-01T00:00:00Z")
        );
        assert_eq!(
            bounds(&ap).get_datetime("$lt").unwrap(),
            &at("1995-10-04T00:00:00Z")
        );
    }

    fn range_filter(raw: &str) -> Document {
        build_date_range_filter_doc(&SearchValue::parse(raw), "date").expect("valid date")
    }

    /// #1391: a standalone date parameter compares the stored range
    /// `[value_date, value_date_end)` per the FHIR rules for a range target.
    /// `2020` spans [2020-01-01, 2021-01-01).
    #[test]
    fn range_prefixes_compare_both_ends_of_the_stored_range() {
        let (s, e) = (at("2020-01-01T00:00:00Z"), at("2021-01-01T00:00:00Z"));
        let contained = doc! {
            "value_date": { "$gte": s, "$lt": e },
            "value_date_end": { "$lte": e },
        };
        let end_after = doc! {
            "value_date": { "$ne": null },
            "value_date_end": { "$gt": e },
        };
        assert_eq!(range_filter("2020"), contained);
        assert_eq!(
            range_filter("ne2020"),
            doc! { "$or": [ { "value_date": { "$lt": s } }, end_after.clone() ] }
        );
        assert_eq!(range_filter("gt2020"), end_after);
        assert_eq!(range_filter("lt2020"), doc! { "value_date": { "$lt": s } });
        assert_eq!(
            range_filter("ge2020"),
            doc! { "$or": [ end_after.clone(), contained.clone() ] }
        );
        assert_eq!(
            range_filter("le2020"),
            doc! { "$or": [ { "value_date": { "$lt": s } }, contained.clone() ] }
        );
        assert_eq!(range_filter("sa2020"), doc! { "value_date": { "$gte": e } });
        assert_eq!(
            range_filter("eb2020"),
            doc! {
                "value_date": { "$lt": s },
                "value_date_end": { "$lte": s },
            }
        );
        assert_eq!(
            range_filter("ap2020"),
            doc! {
                "value_date": { "$lt": at("2022-01-01T00:00:00Z") },
                "value_date_end": { "$gt": at("2019-01-01T00:00:00Z") },
            }
        );
    }

    /// The filters agree with the shared predicate on the cases #1391 is
    /// about: a Period straddling the search range, and open ends.
    #[test]
    fn range_filters_decide_the_issue_cases() {
        let matches = |raw: &str, ts: &str, te: &str| {
            let parsed = FhirDateValue::parse(&SearchValue::parse(raw).value).unwrap();
            parsed
                .range_predicate(SearchValue::parse(raw).prefix, StorageResolution::Millis)
                .matches(bson_to_chrono(&at(ts)), bson_to_chrono(&at(te)))
        };
        let open_end = crate::search::open_end(StorageResolution::Millis).to_rfc3339();
        let open_start = crate::search::open_start().to_rfc3339();
        // A Period from 2019-06 to the end of 2020-03 is not "in" 2020.
        assert!(!matches(
            "2020",
            "2019-06-01T00:00:00Z",
            "2020-04-01T00:00:00Z"
        ));
        // One that only ends in 2021 does not start after 2020.
        assert!(!matches(
            "sa2020",
            "2020-06-01T00:00:00Z",
            "2021-06-01T00:00:00Z"
        ));
        // Open ends are unbounded.
        assert!(matches("gt2030", "2019-01-01T00:00:00Z", &open_end));
        assert!(matches("lt1900", &open_start, "2020-01-01T00:00:00Z"));
        // Every prefix yields a filter.
        for prefix in ["", "ne", "gt", "lt", "ge", "le", "sa", "eb", "ap"] {
            range_filter(&format!("{prefix}2020-06-15T10:00Z"));
        }
    }

    /// Descending date sorts read the end of the stored range; everything
    /// else, and ascending date sorts, read the value field itself.
    #[test]
    fn descending_date_sort_reads_the_range_end() {
        use crate::types::SortDirection;
        assert_eq!(
            sort_key_expression("value_date", SortDirection::Descending),
            Bson::Document(doc! { "$ifNull": ["$value_date_end", "$value_date"] })
        );
        assert_eq!(
            sort_key_expression("value_date", SortDirection::Ascending),
            Bson::String("$value_date".to_string())
        );
        assert_eq!(
            sort_key_expression("value_string", SortDirection::Descending),
            Bson::String("$value_string".to_string())
        );
    }

    /// #2602: every prefix of a quantity search is a condition on the stored
    /// closed interval, and a point row (`high = low`) behaves as before.
    #[test]
    fn quantity_prefixes_compare_the_stored_interval() {
        let backend =
            MongoBackend::new(crate::backends::mongodb::MongoBackendConfig::default()).unwrap();
        let filter = |raw: &str| {
            backend
                .build_quantity_filter("onset-age", &SearchValue::parse(raw))
                .unwrap()
        };
        let high = |raw: &str| {
            filter(raw)
                .get_document("value_quantity_high")
                .unwrap()
                .clone()
        };
        let low = |raw: &str| {
            filter(raw)
                .get_document("value_quantity_value")
                .unwrap()
                .clone()
        };
        assert_eq!(high("gt45"), doc! { "$gt": 45.0 });
        assert_eq!(high("ge45"), doc! { "$gte": 45.0 });
        assert_eq!(high("eb45"), doc! { "$lt": 45.0 });
        assert_eq!(low("lt45"), doc! { "$lt": 45.0 });
        assert_eq!(low("le45"), doc! { "$lte": 45.0 });
        assert_eq!(low("sa45"), doc! { "$gt": 45.0 });
        // `ap`: a point in the window, or a proper Range that starts below it
        // and reaches it; the second arm is on the sparse range-high field.
        let ap = filter("ap45");
        let arms = ap.get_array("$or").unwrap();
        assert_eq!(arms.len(), 2);
        let (lo, hi) = crate::search::FhirNumberValue::parse("45")
            .unwrap()
            .approx_range();
        assert_eq!(
            arms[0].as_document().unwrap(),
            &doc! { "value_quantity_value": { "$gte": lo, "$lte": hi } }
        );
        assert_eq!(
            arms[1].as_document().unwrap(),
            &doc! {
                "value_quantity_value": { "$lt": lo },
                "value_quantity_range_high": { "$gte": lo },
            }
        );
        let ne = filter("ne45");
        assert_eq!(ne.get_array("$or").unwrap().len(), 2);
    }

    /// #2602: `ap` reaches the index as a top-level `$or` whose arms each repeat
    /// the scope and the system/code, so each arm seeks its own index: the
    /// point window `idx_search_quantity_v2`, the Range-only arm
    /// `idx_search_quantity_range` (with no hint).
    #[test]
    fn ap_is_a_scoped_top_level_or_with_the_range_arm_on_the_sparse_field() {
        let backend =
            MongoBackend::new(crate::backends::mongodb::MongoBackendConfig::default()).unwrap();
        let param = SearchParameter {
            name: "onset-age".to_string(),
            param_type: SearchParamType::Quantity,
            modifier: None,
            values: vec![SearchValue::parse("ap45|http://unitsofmeasure.org|a")],
            chain: vec![],
            components: vec![],
        };
        let filter = backend
            .build_search_index_filter("t1", "Condition", &param)
            .unwrap();
        assert_eq!(filter.keys().collect::<Vec<_>>(), vec!["$or"], "{filter:?}");
        let (lo, hi) = crate::search::FhirNumberValue::parse("45")
            .unwrap()
            .approx_range();
        let scope = |arm: Document| {
            let mut full = doc! {
                "tenant_id": "t1", "resource_type": "Condition", "param_name": "onset-age",
            };
            full.extend(arm);
            full.insert("value_quantity_system", "http://unitsofmeasure.org");
            full.insert("value_quantity_unit", "a");
            Bson::Document(full)
        };
        assert_eq!(
            filter.get_array("$or").unwrap(),
            &vec![
                scope(doc! { "value_quantity_value": { "$gte": lo, "$lte": hi } }),
                scope(doc! {
                    "value_quantity_value": { "$lt": lo },
                    "value_quantity_range_high": { "$gte": lo },
                }),
            ]
        );
    }

    /// A Range (low 40, high 50) is found by the filter the way the shared
    /// predicate says, for every prefix: evaluates the produced documents.
    #[test]
    fn quantity_filter_agrees_with_the_shared_interval_predicate() {
        let eval = |doc: &Document, low: f64, high: f64| -> bool {
            let group = |d: &Document| {
                d.iter().all(|(field, cond)| {
                    let stored = match field.as_str() {
                        "value_quantity_high" => high,
                        // Sparse: present only on a proper Range, and a
                        // condition on an absent field matches nothing.
                        "value_quantity_range_high" if low < high => high,
                        "value_quantity_range_high" => return false,
                        _ => low,
                    };
                    cond.as_document().unwrap().iter().all(|(op, v)| {
                        // The partial-index guard: every stored row has its
                        // lower end, so it holds for all of them.
                        if op == "$ne" && *v == Bson::Null {
                            assert_eq!(field, "value_quantity_value");
                            return true;
                        }
                        let v = v.as_f64().unwrap();
                        match op.as_str() {
                            "$lt" => stored < v,
                            "$lte" => stored <= v,
                            "$gt" => stored > v,
                            "$gte" => stored >= v,
                            other => panic!("{other}"),
                        }
                    })
                })
            };
            match doc.get_array("$or") {
                Ok(arms) => arms.iter().any(|a| group(a.as_document().unwrap())),
                Err(_) => group(doc),
            }
        };
        let backend =
            MongoBackend::new(crate::backends::mongodb::MongoBackendConfig::default()).unwrap();
        for prefix in ["eq", "ne", "gt", "lt", "ge", "le", "sa", "eb", "ap"] {
            for text in ["35", "40", "45", "50", "55"] {
                let raw = format!("{prefix}{text}");
                let filter = backend
                    .build_quantity_filter("onset-age", &SearchValue::parse(&raw))
                    .unwrap();
                let value = SearchValue::parse(&raw);
                let number = crate::search::FhirQuantityValue::parse(&value.value)
                    .unwrap()
                    .number;
                let expected = number.interval_predicate(value.prefix);
                for (l, h) in [
                    (40.0, 50.0),
                    (45.0, 45.0),
                    (40.0, 40.0),
                    (f64::MIN, 10.0),
                    (60.0, f64::MAX),
                ] {
                    assert_eq!(
                        eval(&filter, l, h),
                        expected.matches(l, h),
                        "{raw} [{l},{h}]"
                    );
                }
            }
        }
    }

    /// #2602: a descending quantity sort reads the interval end.
    #[test]
    fn descending_quantity_sort_reads_the_interval_end() {
        use crate::types::SortDirection;
        assert_eq!(
            sort_key_expression("value_quantity_value", SortDirection::Descending),
            Bson::Document(doc! { "$ifNull": ["$value_quantity_high", "$value_quantity_value"] })
        );
        assert_eq!(
            sort_key_expression("value_quantity_value", SortDirection::Ascending),
            Bson::String("$value_quantity_value".to_string())
        );
    }

    /// Garbage stays an error, not a silent full scan — under every prefix,
    /// and now for values chrono used to be the judge of.
    #[test]
    fn invalid_dates_error() {
        for raw in [
            "not-a-date",
            "ltnot-a-date",
            "ne2024-13-45",
            "lt2024-02-30",
            "2013-04-05T10",
            "2013-04-05T09:20:00z",
            "",
        ] {
            let error = build_date_filter_doc(&SearchValue::parse(raw), "date", "value_date")
                .expect_err(raw);
            assert!(
                matches!(
                    &error,
                    StorageError::Search(SearchError::InvalidDateValue { param, .. })
                        if param == "date"
                ),
                "{raw}: {error:?}"
            );
            let error =
                build_date_range_filter_doc(&SearchValue::parse(raw), "date").expect_err(raw);
            assert!(
                matches!(
                    &error,
                    StorageError::Search(SearchError::InvalidDateValue { .. })
                ),
                "{raw} (range): {error:?}"
            );
        }
    }

    /// The numeric sibling (#1340). `f64::from_str` used to be the judge, and
    /// took `inf` and `nan`: `ltinf` was `{"$lt": Infinity}`, which every
    /// indexed row satisfies, and `nenan` matched them all too.
    #[test]
    fn invalid_numbers_error() {
        let backend =
            MongoBackend::new(crate::backends::mongodb::MongoBackendConfig::default()).unwrap();
        for raw in [
            "abc",
            "gtabc",
            "",
            "gt",
            "1e",
            "inf",
            "lt-inf",
            "ltInfinity",
            "nenan",
            "NaN",
            "lt1e999",
            "0x10",
        ] {
            let value = SearchValue::parse(raw);
            for error in [
                backend
                    .build_number_filter("probability", &value)
                    .expect_err(raw),
                backend
                    .build_quantity_filter("probability", &value)
                    .expect_err(raw),
            ] {
                assert!(
                    matches!(
                        &error,
                        StorageError::Search(SearchError::InvalidNumberValue { param, .. })
                            if param == "probability"
                    ),
                    "{raw}: {error:?}"
                );
            }
        }
        for raw in ["||mg", "abc|http://unitsofmeasure.org|mg", "ltinf||mg"] {
            let error = backend
                .build_quantity_filter("value-quantity", &SearchValue::parse(raw))
                .expect_err(raw);
            assert!(
                matches!(
                    &error,
                    StorageError::Search(SearchError::InvalidNumberValue { .. })
                ),
                "{raw}: {error:?}"
            );
        }
    }

    /// A quantity's system and code are split on unescaped pipes only.
    #[test]
    fn quantity_filter_unescapes_pipes() {
        let backend =
            MongoBackend::new(crate::backends::mongodb::MongoBackendConfig::default()).unwrap();
        let filter = backend
            .build_quantity_filter(
                "value-quantity",
                &SearchValue::parse("gt5.4|http://example.org|a\\|b"),
            )
            .unwrap();
        assert_eq!(
            filter.get_str("value_quantity_system"),
            Ok("http://example.org")
        );
        assert_eq!(filter.get_str("value_quantity_unit"), Ok("a|b"));
        // `gt` on a closed interval bounds the high end (#2602).
        assert_eq!(
            filter.get_document("value_quantity_high").unwrap(),
            &doc! { "$gt": 5.4 }
        );
        // ... and names the lower end only through the guard that keeps the
        // partial quantity indexes usable (#2730).
        assert_eq!(
            filter.get_document("value_quantity_value").unwrap(),
            &doc! { "$ne": Bson::Null }
        );
    }

    /// #2730: the rendered filter for each prefix. A group with no bound on
    /// the lower end carries the non-null guard on `value_quantity_value`, so
    /// the partial quantity indexes stay eligible; a group that bounds the
    /// lower end does not get it.
    #[test]
    fn quantity_filter_guards_groups_without_a_low_bound() {
        let backend =
            MongoBackend::new(crate::backends::mongodb::MongoBackendConfig::default()).unwrap();
        let filter = |raw: &str| {
            backend
                .build_quantity_filter("value-quantity", &SearchValue::parse(raw))
                .unwrap()
        };
        let guard = doc! { "$ne": Bson::Null };

        assert_eq!(
            filter("gt5"),
            doc! { "value_quantity_high": { "$gt": 5.0 }, "value_quantity_value": guard.clone() }
        );
        assert_eq!(
            filter("ge5"),
            doc! { "value_quantity_high": { "$gte": 5.0 }, "value_quantity_value": guard.clone() }
        );
        assert_eq!(
            filter("eb5"),
            doc! { "value_quantity_high": { "$lt": 5.0 }, "value_quantity_value": guard.clone() }
        );
        // `ne`: the low arm is already a bound on the field; only the high
        // arm needs the guard.
        assert_eq!(
            filter("ne5"),
            doc! { "$or": [
                { "value_quantity_value": { "$lt": 4.5 } },
                { "value_quantity_high": { "$gte": 5.5 }, "value_quantity_value": guard.clone() },
            ]}
        );
        // `eq` keeps both ends bounded on both sides, with no guard.
        assert_eq!(
            filter("5"),
            doc! {
                "value_quantity_value": { "$gte": 4.5, "$lt": 5.5 },
                "value_quantity_high": { "$lt": 5.5, "$gte": 4.5 },
            }
        );
        // Low-bounded prefixes and both arms of `ap` are unchanged.
        assert_eq!(
            filter("lt5"),
            doc! { "value_quantity_value": { "$lt": 5.0 } }
        );
        assert_eq!(
            filter("le5"),
            doc! { "value_quantity_value": { "$lte": 5.0 } }
        );
        assert_eq!(
            filter("sa5"),
            doc! { "value_quantity_value": { "$gt": 5.0 } }
        );
        let ap = filter("ap5");
        for arm in ap.get_array("$or").unwrap() {
            let low = arm
                .as_document()
                .unwrap()
                .get_document("value_quantity_value");
            assert!(!low.unwrap().contains_key("$ne"), "{ap:?}");
        }
    }
}

#[cfg(test)]
mod query_support_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;
    use crate::types::CompositeSearchComponent;

    /// `birthdate:missing=true` carries the value `true`, which is not a
    /// date — `:missing` must be accepted as presence-only (#881) rather
    /// than falling through to type-specific value parsing.
    #[test]
    fn missing_is_supported_without_type_specific_value_parsing() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
            name: "birthdate".to_string(),
            param_type: SearchParamType::Date,
            modifier: Some(SearchModifier::Missing),
            values: vec![SearchValue::eq("true")],
            chain: vec![],
            components: vec![],
        });

        assert!(backend.validate_query_support(&query).is_ok());
    }

    /// `serves_search_param`, which `/metadata` reads, answers `false` for each
    /// `special` parameter `build_index_value_filter` refuses (#2593): every one
    /// the enabled specs register, and `_text` and `_content`, which answer
    /// `501`.
    #[test]
    fn serves_search_param_is_false_for_each_special_parameter_the_filter_refuses() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        for code in crate::core::search::special_search_param_codes() {
            let served = backend.serves_search_param("Location", &code, SearchParamType::Special);
            assert!(!served, "{code}");
            let param = SearchParameter {
                name: code.clone(),
                param_type: SearchParamType::Special,
                values: vec![SearchValue::eq("x")],
                ..Default::default()
            };
            let refused = backend
                .build_index_value_filter(&param, &param.values[0], &[])
                .unwrap_err();
            let expected_501 = matches!(code.as_str(), "_text" | "_content");
            assert!(
                matches!(
                    (&refused, expected_501),
                    (
                        StorageError::Search(SearchError::TextSearchNotAvailable),
                        true
                    ) | (
                        StorageError::Search(SearchError::UnsupportedParameterType { .. }),
                        false
                    )
                ),
                "{code}: {refused:?}"
            );
        }
        for param_type in [
            SearchParamType::String,
            SearchParamType::Token,
            SearchParamType::Reference,
            SearchParamType::Composite,
        ] {
            assert!(backend.serves_search_param("Patient", "x", param_type));
        }
    }

    #[test]
    fn below_is_still_rejected() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
            name: "identifier".to_string(),
            param_type: SearchParamType::Token,
            modifier: Some(SearchModifier::Below),
            values: vec![SearchValue::eq("http://example.org|abc")],
            chain: vec![],
            components: vec![],
        });

        let error = backend.validate_query_support(&query).unwrap_err();
        assert!(matches!(
            error,
            StorageError::Search(SearchError::UnsupportedModifier {
                ref modifier,
                ..
            }) if modifier == "below"
        ));
    }

    #[test]
    fn uri_below_and_above_pass_the_gate() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        for modifier in [SearchModifier::Below, SearchModifier::Above] {
            let query = SearchQuery::new("ValueSet").with_parameter(SearchParameter {
                name: "url".to_string(),
                param_type: SearchParamType::Uri,
                modifier: Some(modifier),
                values: vec![SearchValue::eq("http://example.org/fhir")],
                chain: vec![],
                components: vec![],
            });
            assert!(backend.validate_query_support(&query).is_ok());
        }
    }

    /// #4000: the gate refuses an `:above` value with too many parents, and so
    /// does each filter builder behind it, rather than shorten the `$in` list.
    #[test]
    fn above_past_the_parent_limit_is_refused() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        let limit = crate::search::MAX_PARENT_URIS;
        let param = |param_type, count| SearchParameter {
            name: "url".to_string(),
            param_type,
            modifier: Some(SearchModifier::Above),
            values: vec![SearchValue::eq(format!(
                "http://example.org{}",
                "/a".repeat(count)
            ))],
            ..Default::default()
        };
        let gate = |param| {
            backend.validate_query_support(&SearchQuery::new("ValueSet").with_parameter(param))
        };
        let refused = |error: StorageError| {
            assert!(
                matches!(
                    error,
                    StorageError::Search(SearchError::QueryParseError { ref message })
                        if message.contains("'url:above' is too large")
                ),
                "{error:?}"
            );
        };

        for param_type in [SearchParamType::Uri, SearchParamType::Reference] {
            assert!(gate(param(param_type, limit)).is_ok());
            refused(gate(param(param_type, limit + 1)).unwrap_err());
        }

        let uri = param(SearchParamType::Uri, limit);
        assert!(backend.build_uri_filter(&uri, &uri.values[0]).is_ok());
        let uri = param(SearchParamType::Uri, limit + 1);
        refused(backend.build_uri_filter(&uri, &uri.values[0]).unwrap_err());
        let reference = param(SearchParamType::Reference, limit + 1);
        refused(
            backend
                .build_reference_filter(&reference, &reference.values[0], &[])
                .unwrap_err(),
        );
    }

    #[test]
    fn uri_below_is_one_anchored_regex() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        let param = SearchParameter {
            name: "url".to_string(),
            param_type: SearchParamType::Uri,
            modifier: Some(SearchModifier::Below),
            values: vec![SearchValue::eq("http://example.org/fhir")],
            chain: vec![],
            components: vec![],
        };
        let filter = backend.build_uri_filter(&param, &param.values[0]).unwrap();
        assert_eq!(
            filter,
            doc! { "value_uri": { "$regex": "^http://example\\.org/fhir(/|$)" } }
        );
    }

    #[test]
    fn uri_above_is_a_point_lookup_over_the_parents() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        let param = SearchParameter {
            name: "url".to_string(),
            param_type: SearchParamType::Uri,
            modifier: Some(SearchModifier::Above),
            values: vec![SearchValue::eq("http://example.org/fhir/ValueSet/a")],
            chain: vec![],
            components: vec![],
        };
        let filter = backend.build_uri_filter(&param, &param.values[0]).unwrap();
        assert_eq!(
            filter,
            doc! { "value_uri": { "$in": [
                "http://example.org/fhir/ValueSet/a",
                "http://example.org/fhir/ValueSet",
                "http://example.org/fhir",
                "http://example.org",
            ] } }
        );
    }

    fn composite_param(modifier: Option<SearchModifier>) -> SearchParameter {
        SearchParameter {
            name: "code-value-quantity".to_string(),
            param_type: SearchParamType::Composite,
            modifier,
            values: vec![SearchValue::eq("http://loinc.org|8302-2$gt150")],
            chain: vec![],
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
        }
    }

    /// #1206 widened gate: `composite_search::component_param` hardcodes
    /// `modifier: None` for each component filter, so *any* modifier other
    /// than `:missing` on a composite would be silently dropped rather than
    /// honoured if it reached the composite planner. `:exact` stands in for
    /// the broader class (`:not` already has its own dedicated test).
    #[test]
    fn exact_on_a_composite_is_rejected() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        let query = SearchQuery::new("Observation")
            .with_parameter(composite_param(Some(SearchModifier::Exact)));

        let error = backend.validate_query_support(&query).unwrap_err();
        assert!(
            matches!(
                error,
                StorageError::Search(SearchError::UnsupportedModifier { .. })
            ),
            "expected UnsupportedModifier, got {error:?}"
        );
    }

    /// `:missing` on a composite is the one modifier the gate still lets
    /// through: `matching_resource_ids` routes it into the separate
    /// `missing` list before `normal` params reach the composite
    /// driver/pair-check planner, so it never hits
    /// `composite_search::component_param`'s hardcoded `modifier: None` and
    /// is instead served by `missing_presence_filter`.
    #[test]
    fn missing_on_a_composite_passes_the_gate() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        let query = SearchQuery::new("Observation")
            .with_parameter(composite_param(Some(SearchModifier::Missing)));

        assert!(backend.validate_query_support(&query).is_ok());
    }
}

/// Controller finding: a `:missing` presence filter with no value-field
/// conjunct is served by a full scan of the `(tenant, type)` slice, because
/// no generation-2 partial index has a `{tenant_id, resource_type,
/// param_name}` prefix without a value predicate. See `missing_presence_filter`.
#[cfg(test)]
mod missing_presence_filter_tests {
    use super::*;

    /// Every `SearchParamType` variant, via a `match` that is exhaustive
    /// over the enum: adding a new variant fails this test to compile
    /// (rather than silently falling through `value_field_for`'s own
    /// `Composite | Special => None` arm) until it is added here too.
    #[test]
    fn value_field_for_covers_every_variant() {
        let variants = [
            SearchParamType::String,
            SearchParamType::Uri,
            SearchParamType::Number,
            SearchParamType::Date,
            SearchParamType::Quantity,
            SearchParamType::Token,
            SearchParamType::Reference,
            SearchParamType::Composite,
            SearchParamType::Special,
        ];
        for variant in variants {
            let expected = match variant {
                SearchParamType::String => Some("value_string"),
                SearchParamType::Token => Some("value_token_code"),
                SearchParamType::Date => Some("value_date"),
                SearchParamType::Number => Some("value_number"),
                SearchParamType::Quantity => Some("value_quantity_value"),
                SearchParamType::Reference => Some("value_reference"),
                SearchParamType::Uri => Some("value_uri"),
                SearchParamType::Composite | SearchParamType::Special => None,
            };
            assert_eq!(value_field_for(variant), expected, "{variant:?}");
        }
    }

    fn param(name: &str, param_type: SearchParamType) -> SearchParameter {
        SearchParameter {
            name: name.to_string(),
            param_type,
            modifier: Some(SearchModifier::Missing),
            values: vec![SearchValue::eq("false")],
            chain: vec![],
            components: vec![],
        }
    }

    #[test]
    fn missing_presence_filter_adds_value_field_conjunct_for_token() {
        let filter = missing_presence_filter(
            "tenant-1",
            "Patient",
            &param("gender", SearchParamType::Token),
        );
        assert_eq!(
            filter,
            doc! {
                "tenant_id": "tenant-1",
                "resource_type": "Patient",
                "param_name": "gender",
                "value_token_code": { "$ne": Bson::Null },
            }
        );
    }

    #[test]
    fn missing_presence_filter_is_the_bare_envelope_for_composite() {
        let filter = missing_presence_filter(
            "tenant-1",
            "Patient",
            &param("some-composite", SearchParamType::Composite),
        );
        assert_eq!(
            filter,
            doc! {
                "tenant_id": "tenant-1",
                "resource_type": "Patient",
                "param_name": "some-composite",
            }
        );
    }
}

/// #1062: comma-separated search values are OR per FHIR
/// (https://build.fhir.org/search.html#combining), for every parameter
/// type. These pins target the exact filter document `build_search_index_filter`
/// sends to `distinct_resource_ids` (:832), because *where* the predicate is
/// evaluated is what made the old `$and` catastrophic rather than merely
/// strict: a `search_index` document holds one value of one parameter for
/// one resource, so a disjoint `$and` can never be satisfied by any single
/// row. `distinct` then returns empty, `matching_resource_ids`'s empty-set
/// short circuit fires, and the *entire* search result is emptied — not
/// just the one parameter.
///
/// This is unrelated to the repeated-parameter form
/// (`?birthdate=ge1980-01-01&birthdate=lt1990-01-01`), which arrives as two
/// separate `SearchParameter` entries and is intersected across parameters
/// in `matching_resource_ids`; that AND is correct per spec and is guarded
/// here too, so a change that widens the comma-list join cannot silently
/// widen the repeated form as well.
#[cfg(test)]
mod value_list_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;

    fn backend() -> MongoBackend {
        MongoBackend::new(MongoBackendConfig::default()).unwrap()
    }

    #[test]
    fn comma_separated_date_values_are_ored() {
        let backend = backend();
        let param = SearchParameter {
            name: "birthdate".to_string(),
            param_type: SearchParamType::Date,
            modifier: None,
            values: vec![SearchValue::parse("2019"), SearchValue::parse("2021")],
            chain: vec![],
            components: vec![],
        };

        let filter = backend
            .build_search_index_filter("t1", "Patient", &param)
            .expect("valid filter");

        assert!(
            filter.get("$and").is_none(),
            "date value list must not be ANDed: {filter:?}"
        );
        let arms = filter.get_array("$or").expect("$or array");
        assert_eq!(arms.len(), 2);
        for arm in arms {
            let doc = arm.as_document().expect("$or arm is a document");
            assert!(
                doc.contains_key("value_date"),
                "each $or arm constrains value_date: {doc:?}"
            );
        }
    }

    fn date_param(values: &[&str]) -> SearchParameter {
        SearchParameter {
            name: "date".to_string(),
            param_type: SearchParamType::Date,
            modifier: None,
            values: values.iter().map(|v| SearchValue::parse(v)).collect(),
            chain: vec![],
            components: vec![],
        }
    }

    fn at_date(rfc3339: &str) -> BsonDateTime {
        chrono_to_bson(
            DateTime::parse_from_rfc3339(rfc3339)
                .expect("test instant")
                .with_timezone(&Utc),
        )
    }

    /// The arms of a date filter's top-level `$or`, as documents.
    fn top_level_arms(filter: &Document) -> Vec<Document> {
        assert_eq!(filter.len(), 1, "only the $or at the top: {filter:?}");
        filter
            .get_array("$or")
            .expect("top-level $or")
            .iter()
            .map(|arm| arm.as_document().expect("arm").clone())
            .collect()
    }

    /// #1391: a date value with alternatives (`ge`, `le`, `ne`) puts its `$or`
    /// at the top, each arm repeating tenant/type/param, so MongoDB plans one
    /// covered `idx_search_date_v3` scan per arm; nested under the shared
    /// conjuncts it reads the documents instead.
    #[test]
    fn two_branch_date_prefixes_scope_every_arm() {
        let backend = backend();
        let (s, e) = (
            at_date("2020-01-01T00:00:00Z"),
            at_date("2021-01-01T00:00:00Z"),
        );
        let scope = doc! { "tenant_id": "t1", "resource_type": "Patient", "param_name": "date" };
        let expect = |arm: Document| {
            let mut scoped = scope.clone();
            scoped.extend(arm);
            Bson::Document(scoped)
        };
        let end_after = doc! { "value_date": { "$ne": null }, "value_date_end": { "$gt": e } };
        let contained = doc! {
            "value_date": { "$gte": s, "$lt": e },
            "value_date_end": { "$lte": e },
        };
        let before = doc! { "value_date": { "$lt": s } };

        let cases = [
            ("ge2020", vec![end_after.clone(), contained.clone()]),
            ("le2020", vec![before.clone(), contained.clone()]),
            ("ne2020", vec![before.clone(), end_after.clone()]),
        ];
        for (raw, arms) in cases {
            let filter = backend
                .build_search_index_filter("t1", "Patient", &date_param(&[raw]))
                .expect(raw);
            let expected = doc! { "$or": arms.into_iter().map(expect).collect::<Vec<_>>() };
            assert_eq!(filter, expected, "date={raw}");
        }
    }

    /// One-condition and both-end prefixes keep the flat shape: the
    /// conjuncts and the value condition side by side, no `$or` at all.
    #[test]
    fn single_branch_date_prefixes_stay_flat() {
        let backend = backend();
        for raw in ["gt2020", "lt2020", "sa2020", "eb2020", "2020", "ap2020"] {
            let filter = backend
                .build_search_index_filter("t1", "Patient", &date_param(&[raw]))
                .expect(raw);
            assert!(!filter.contains_key("$or"), "date={raw}: {filter:?}");
            assert_eq!(filter.get_str("tenant_id"), Ok("t1"), "date={raw}");
            assert_eq!(filter.get_str("resource_type"), Ok("Patient"), "date={raw}");
            assert_eq!(filter.get_str("param_name"), Ok("date"), "date={raw}");
        }
    }

    /// A comma list is the OR of its values' alternatives, every one a
    /// self-contained scoped arm at the top: `ge2020,lt2019` is
    /// `[ge-end-arm, ge-contained-arm, lt-arm]`, not an `$or` of an `$or`.
    #[test]
    fn comma_list_of_date_values_flattens_into_one_top_level_or() {
        let backend = backend();
        let filter = backend
            .build_search_index_filter("t1", "Patient", &date_param(&["ge2020", "lt2019"]))
            .expect("filter");
        let arms = top_level_arms(&filter);
        assert_eq!(arms.len(), 3, "{arms:?}");
        for arm in &arms {
            assert_eq!(arm.get_str("tenant_id"), Ok("t1"), "{arm:?}");
            assert_eq!(arm.get_str("resource_type"), Ok("Patient"), "{arm:?}");
            assert_eq!(arm.get_str("param_name"), Ok("date"), "{arm:?}");
            assert!(!arm.contains_key("$or"), "no nested $or: {arm:?}");
            assert!(arm.contains_key("value_date"), "{arm:?}");
        }
        // The same alternatives, in the same order, as the values alone.
        let alone: Vec<Document> = ["ge2020", "lt2019"]
            .iter()
            .flat_map(|raw| {
                let one = backend
                    .build_search_index_filter("t1", "Patient", &date_param(&[raw]))
                    .unwrap();
                if one.contains_key("$or") {
                    top_level_arms(&one)
                } else {
                    vec![one]
                }
            })
            .collect();
        assert_eq!(arms, alone);
    }

    /// A repeated parameter (`date=ge2020&date=le2021`) is still two separate
    /// filters, one per occurrence; nothing is merged across them.
    #[test]
    fn repeated_date_parameters_stay_separate_filters() {
        let backend = backend();
        let first = backend
            .build_search_index_filter("t1", "Patient", &date_param(&["ge2020"]))
            .unwrap();
        let second = backend
            .build_search_index_filter("t1", "Patient", &date_param(&["le2021"]))
            .unwrap();
        assert_eq!(top_level_arms(&first).len(), 2);
        assert_eq!(top_level_arms(&second).len(), 2);
        assert_ne!(first, second);
    }

    /// The contained-resource search reuses the filter under its own scope:
    /// tenant and type come off every arm, the parameter name stays.
    #[test]
    fn stripping_the_scope_reaches_into_date_arms() {
        let backend = backend();
        let mut filter = backend
            .build_search_index_filter("", "", &date_param(&["ge2020"]))
            .unwrap();
        strip_index_scope(&mut filter, SearchParamType::Date);
        for arm in top_level_arms(&filter) {
            assert!(!arm.contains_key("tenant_id"), "{arm:?}");
            assert!(!arm.contains_key("resource_type"), "{arm:?}");
            assert_eq!(arm.get_str("param_name"), Ok("date"), "{arm:?}");
        }
    }

    /// A regression a partial fix could pass: dropping only `Date` from the
    /// old `matches!` would leave `Number` ANDed and this test red.
    #[test]
    fn comma_separated_number_values_are_ored() {
        let backend = backend();
        let param = SearchParameter {
            name: "factor-override".to_string(),
            param_type: SearchParamType::Number,
            modifier: None,
            values: vec![SearchValue::parse("0.25"), SearchValue::parse("1.5")],
            chain: vec![],
            components: vec![],
        };

        let filter = backend
            .build_search_index_filter("t1", "ChargeItem", &param)
            .expect("valid filter");

        assert!(
            filter.get("$and").is_none(),
            "number value list must not be ANDed: {filter:?}"
        );
        let arms = filter.get_array("$or").expect("$or array");
        assert_eq!(arms.len(), 2);
        for arm in arms {
            let doc = arm.as_document().expect("$or arm is a document");
            assert!(
                doc.contains_key("value_number"),
                "each $or arm constrains value_number: {doc:?}"
            );
        }
    }

    /// Quantity was never in the AND list. Confirmed here rather than
    /// assumed, so this module pins the join for every parameter type in
    /// one place.
    #[test]
    fn comma_separated_quantity_values_stay_ored() {
        let backend = backend();
        let param = SearchParameter {
            name: "value-quantity".to_string(),
            param_type: SearchParamType::Quantity,
            modifier: None,
            values: vec![SearchValue::parse("5"), SearchValue::parse("10")],
            chain: vec![],
            components: vec![],
        };

        let filter = backend
            .build_search_index_filter("t1", "Observation", &param)
            .expect("valid filter");

        assert!(filter.get("$and").is_none());
        assert_eq!(filter.get_array("$or").expect("$or array").len(), 2);
    }

    /// Second site, same defect, one function away:
    /// `build_resource_last_updated_conditions` (:1508) is the `_lastUpdated`
    /// equivalent of `build_search_index_filter`, resolved against the
    /// resource document instead of `search_index`. A disjoint comma list
    /// must OR into a single combined condition.
    #[test]
    fn comma_separated_last_updated_values_are_ored() {
        let backend = backend();
        let query = SearchQuery::new("Patient").with_parameter(SearchParameter {
            name: "_lastUpdated".to_string(),
            param_type: SearchParamType::Date,
            modifier: None,
            values: vec![SearchValue::parse("2019"), SearchValue::parse("2021")],
            chain: vec![],
            components: vec![],
        });

        let filter = backend
            .build_resource_filter("t1", "Patient", &query, &MissingSupport::none(), None, None)
            .expect("valid filter");

        let and_arms = filter.get_array("$and").expect("$and array");
        assert_eq!(
            and_arms.len(),
            2,
            "base document plus one combined last_updated condition: {filter:?}"
        );
        let combined = and_arms[1].as_document().expect("condition is a document");
        let or_arms = combined.get_array("$or").expect("$or array");
        assert_eq!(or_arms.len(), 2);
        for arm in or_arms {
            let doc = arm.as_document().expect("$or arm is a document");
            assert!(doc.contains_key("last_updated"));
        }
    }

    /// Guard: the repeated-parameter form is a different mechanism (two
    /// separate `SearchParameter` entries, not one with two values) and
    /// must keep ANDing exactly as before — MANUAL_TESTING_MATRIX row 4.3
    /// depends on it. Must stay green before and after the fix.
    #[test]
    fn repeated_last_updated_parameters_still_and() {
        let backend = backend();
        let query = SearchQuery::new("Patient")
            .with_parameter(SearchParameter {
                name: "_lastUpdated".to_string(),
                param_type: SearchParamType::Date,
                modifier: None,
                values: vec![SearchValue::parse("ge2019")],
                chain: vec![],
                components: vec![],
            })
            .with_parameter(SearchParameter {
                name: "_lastUpdated".to_string(),
                param_type: SearchParamType::Date,
                modifier: None,
                values: vec![SearchValue::parse("le2021")],
                chain: vec![],
                components: vec![],
            });

        let filter = backend
            .build_resource_filter("t1", "Patient", &query, &MissingSupport::none(), None, None)
            .expect("valid filter");

        let and_arms = filter.get_array("$and").expect("$and array");
        assert_eq!(
            and_arms.len(),
            3,
            "base document plus one condition per repeated parameter: {filter:?}"
        );
        for arm in &and_arms[1..] {
            let doc = arm.as_document().expect("condition is a document");
            assert!(doc.contains_key("last_updated"));
            assert!(
                doc.get("$or").is_none(),
                "a single-value condition stays flat, not wrapped in $or"
            );
        }
    }
}

/// #1011: `eq`/`ne` on number/quantity match the implicit-precision range
/// derived from the value's textual form, per `crate::search::range`, while
/// every other comparator prefix compares against the exact value.
#[cfg(test)]
mod number_quantity_precision_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;

    fn backend() -> MongoBackend {
        MongoBackend::new(MongoBackendConfig::default()).unwrap()
    }

    fn number_bounds(raw: &str) -> Document {
        let backend = backend();
        let param = SearchParameter {
            name: "value-number".to_string(),
            param_type: SearchParamType::Number,
            modifier: None,
            values: vec![SearchValue::parse(raw)],
            chain: vec![],
            components: vec![],
        };
        let filter = backend
            .build_search_index_filter("t1", "Observation", &param)
            .expect("valid filter");
        filter
            .get_document("value_number")
            .expect("value_number condition")
            .clone()
    }

    #[test]
    fn number_eq_uses_text_precision_range() {
        let bounds = number_bounds("60");
        assert!((bounds.get_f64("$gte").unwrap() - 59.5).abs() < 1e-9);
        assert!((bounds.get_f64("$lt").unwrap() - 60.5).abs() < 1e-9);

        // A trailing zero narrows the implicit precision: "60.0" carries one
        // more significant figure than "60", so the range is ten times
        // tighter around the same center.
        let bounds = number_bounds("60.0");
        assert!((bounds.get_f64("$gte").unwrap() - 59.95).abs() < 1e-9);
        assert!((bounds.get_f64("$lt").unwrap() - 60.05).abs() < 1e-9);
    }

    #[test]
    fn number_ne_excludes_text_precision_range() {
        let bounds = number_bounds("ne60");
        let not_doc = bounds.get_document("$not").expect("$not condition");
        assert!((not_doc.get_f64("$gte").unwrap() - 59.5).abs() < 1e-9);
        assert!((not_doc.get_f64("$lt").unwrap() - 60.5).abs() < 1e-9);
    }

    #[test]
    fn quantity_eq_uses_text_precision_range() {
        let backend = backend();
        let param = SearchParameter {
            name: "value-quantity".to_string(),
            param_type: SearchParamType::Quantity,
            modifier: None,
            values: vec![SearchValue::parse("60.0|http://unitsofmeasure.org|kg")],
            chain: vec![],
            components: vec![],
        };
        let filter = backend
            .build_search_index_filter("t1", "Observation", &param)
            .expect("valid filter");

        // `eq`: the stored interval lies inside the implicit-precision range:
        // `s <= low` and `high < e` (#2602).
        let low = filter
            .get_document("value_quantity_value")
            .expect("value_quantity_value condition");
        assert!((low.get_f64("$gte").unwrap() - 59.95).abs() < 1e-9);
        let high = filter
            .get_document("value_quantity_high")
            .expect("value_quantity_high condition");
        assert!((high.get_f64("$lt").unwrap() - 60.05).abs() < 1e-9);
        assert_eq!(filter.get_str("value_quantity_unit").unwrap(), "kg");
    }

    #[test]
    fn number_comparators_stay_exact() {
        let gt = number_bounds("gt60");
        assert_eq!(gt.get_f64("$gt").unwrap(), 60.0);

        let le = number_bounds("le60");
        assert_eq!(le.get_f64("$lte").unwrap(), 60.0);
    }

    /// #1011 finding 1: MongoDB's `$not` also matches documents where the
    /// field is missing, so an unscoped `ne` filter could over-match. But
    /// `build_search_index_filter` always ANDs the value condition with
    /// `tenant_id`/`resource_type`/`param_name` in the same top-level
    /// document (:1560), and a given `param_name` is indexed with exactly
    /// one `IndexValue` variant per parameter (`storage.rs`'s
    /// `index_value_to_document`, e.g. `IndexValue::Number` always inserts
    /// `value_number`). So every `search_index` document that matches this
    /// filter's `tenant_id`/`resource_type`/`param_name` already carries
    /// `value_number`, and no `search_index` document for a *different*
    /// parameter or resource type can match — `$not` never reaches into
    /// another parameter's rows or missing-field rows. No `$exists` guard is
    /// needed; this pins the sibling keys are present alongside `$not`.
    #[test]
    fn ne_filter_stays_scoped_to_tenant_resource_and_param() {
        let backend = backend();
        let param = SearchParameter {
            name: "value-number".to_string(),
            param_type: SearchParamType::Number,
            modifier: None,
            values: vec![SearchValue::parse("ne60")],
            chain: vec![],
            components: vec![],
        };
        let filter = backend
            .build_search_index_filter("t1", "Observation", &param)
            .expect("valid filter");

        assert_eq!(filter.get_str("tenant_id").unwrap(), "t1");
        assert_eq!(filter.get_str("resource_type").unwrap(), "Observation");
        assert_eq!(filter.get_str("param_name").unwrap(), "value-number");
        assert!(
            filter
                .get_document("value_number")
                .expect("value_number condition")
                .contains_key("$not"),
            "ne is a value_number-scoped $not, sitting alongside the tenant/resource/param keys: {filter:?}"
        );
    }
}

/// #1206 review finding 1: every component's scoped filter must exclude
/// rows where its own value field is absent — otherwise a `ne`-shaped
/// predicate (satisfied by absence, not merely by a not-equal value) is
/// wrongly satisfied by a *sibling* component's row, since every component
/// of a composite shares the same `param_name`. These pin the exact
/// document `composite_component_filters` builds for a token component and
/// for a quantity `ne` component.
#[cfg(test)]
mod composite_component_filter_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;
    use crate::types::CompositeSearchComponent;

    fn backend() -> MongoBackend {
        MongoBackend::new(MongoBackendConfig::default()).unwrap()
    }

    fn code_value_quantity_param(value: &str) -> SearchParameter {
        SearchParameter {
            name: "code-value-quantity".to_string(),
            param_type: SearchParamType::Composite,
            modifier: None,
            values: vec![SearchValue::eq(value)],
            chain: vec![],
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
        }
    }

    #[test]
    fn the_gate_refuses_a_composite_with_the_wrong_number_of_parts() {
        let backend = backend();
        let query =
            |v: &str| SearchQuery::new("Observation").with_parameter(code_value_quantity_param(v));
        match backend.validate_query_support(&query("8302-2")) {
            Err(StorageError::Search(SearchError::InvalidComposite { message })) => {
                assert!(
                    message.contains("has 1 component(s)") && message.contains("expects 2"),
                    "{message}"
                );
            }
            other => panic!("expected InvalidComposite, got {other:?}"),
        }
        assert!(backend.validate_query_support(&query("8302-2$150")).is_ok());
    }

    #[test]
    fn token_component_filter_scoped_to_tenant_resource_param_and_not_null() {
        let backend = backend();
        let param = code_value_quantity_param("8302-2$150");
        let per_value = backend
            .composite_component_filters("t1", "Observation", &param)
            .expect("valid composite filters");
        assert_eq!(per_value.len(), 1, "one composite value");
        let components = &per_value[0];
        assert_eq!(components.len(), 2, "two declared components");

        assert!(
            !components[0].negated,
            "an Eq token component must not be flagged negated"
        );
        let token_filter = &components[0].filter;
        assert_eq!(token_filter.get_str("tenant_id").unwrap(), "t1");
        assert_eq!(
            token_filter.get_str("resource_type").unwrap(),
            "Observation"
        );
        // Every component's row shares `param_name` with the composite
        // itself. This distinct-type composite can also use historical rows.
        assert_eq!(
            token_filter.get_str("param_name").unwrap(),
            "code-value-quantity"
        );
        assert!(!token_filter.contains_key("composite_slot"));
        let and_arms = token_filter.get_array("$and").expect("$and conjunction");
        assert_eq!(and_arms.len(), 2, "not-null guard + typed predicate");
        let not_null = and_arms[0].as_document().expect("not-null arm");
        assert_eq!(
            not_null
                .get_document("value_token_code")
                .expect("value_token_code not-null guard")
                .get("$ne"),
            Some(&Bson::Null),
            "the not-null guard must be Bson::Null, not $exists: {not_null:?}"
        );
        let predicate = and_arms[1].as_document().expect("typed predicate arm");
        assert_eq!(predicate.get_str("value_token_code").unwrap(), "8302-2");
    }

    #[test]
    fn quantity_ne_component_filter_excludes_absent_value_field() {
        let backend = backend();
        let param = code_value_quantity_param("8302-2$ne150");
        let per_value = backend
            .composite_component_filters("t1", "Observation", &param)
            .expect("valid composite filters");
        assert!(
            per_value[0][1].negated,
            "an ne quantity component must be flagged negated"
        );
        let quantity_filter = &per_value[0][1].filter;

        assert_eq!(
            quantity_filter.get_str("param_name").unwrap(),
            "code-value-quantity"
        );
        let and_arms = quantity_filter.get_array("$and").expect("$and conjunction");
        assert_eq!(and_arms.len(), 2);

        let not_null = and_arms[0].as_document().expect("not-null arm");
        assert_eq!(
            not_null
                .get_document("value_quantity_value")
                .expect("value_quantity_value not-null guard")
                .get("$ne"),
            Some(&Bson::Null),
            "the not-null guard must be Bson::Null, not $exists: {not_null:?}"
        );

        // The typed predicate is quantity's `Ne` shape: a `$not` wrapping the
        // implicit-precision range. Without the not-null guard above, a
        // sibling row lacking `value_quantity_value` entirely would also
        // satisfy this `$not` -- this pins that the guard is present
        // alongside it, not merged into a single top-level key that a
        // sibling absence could still slip past.
        // #2602: `ne` on the interval is `low < s OR high >= e`, an `$or`
        // whose arms each name a quantity field, so a sibling row that lacks
        // both matches neither arm.
        let predicate = and_arms[1].as_document().expect("typed predicate arm");
        let arms = predicate.get_array("$or").expect("ne is an $or of bounds");
        assert_eq!(arms.len(), 2, "{predicate:?}");
        assert!(
            arms[0]
                .as_document()
                .unwrap()
                .contains_key("value_quantity_value")
        );
        assert!(
            arms[1]
                .as_document()
                .unwrap()
                .contains_key("value_quantity_high")
        );
    }

    /// #1206 follow-up: `composite_driver_probe` must never probe or drive
    /// off an unbounded `ne` component arm, so `composite_component_filters`
    /// must report, per component, whether its parsed prefix was `Ne`.
    #[test]
    fn negated_flag_marks_only_the_ne_component() {
        let backend = backend();

        let ne_param = code_value_quantity_param("8302-2$ne150");
        let per_value = backend
            .composite_component_filters("t1", "Observation", &ne_param)
            .expect("valid composite filters");
        assert!(
            !per_value[0][0].negated,
            "the token component (code=8302-2) is not 'ne'"
        );
        assert!(
            per_value[0][1].negated,
            "the quantity component (ne150) is 'ne'"
        );

        let gt_param = code_value_quantity_param("8302-2$gt150");
        let per_value = backend
            .composite_component_filters("t1", "Observation", &gt_param)
            .expect("valid composite filters");
        assert!(
            !per_value[0][0].negated,
            "the token component (code=8302-2) is not 'ne'"
        );
        assert!(
            !per_value[0][1].negated,
            "'gt' is not 'ne', so the quantity component must not be flagged negated"
        );
    }

    #[test]
    fn composite_with_empty_values_errors_like_plain_param() {
        let backend = backend();
        let param = SearchParameter {
            values: vec![],
            ..code_value_quantity_param("unused")
        };
        let err = backend
            .composite_component_filters("t1", "Observation", &param)
            .expect_err("empty values must error");
        assert!(
            matches!(
                err,
                StorageError::Search(SearchError::QueryParseError { .. })
            ),
            "expected QueryParseError like build_search_index_filter's own empty-values guard, \
             got {err:?}"
        );
    }

    #[test]
    fn repeated_type_components_are_scoped_by_declared_slot() {
        let backend = backend();
        let param = SearchParameter {
            name: "code-value-concept".to_string(),
            param_type: SearchParamType::Composite,
            modifier: None,
            values: vec![SearchValue::eq("A$B")],
            chain: vec![],
            components: vec![
                CompositeSearchComponent {
                    param_type: SearchParamType::Token,
                    param_name: "code".to_string(),
                },
                CompositeSearchComponent {
                    param_type: SearchParamType::Token,
                    param_name: "value-concept".to_string(),
                },
            ],
        };
        let filters = backend
            .composite_component_filters("t1", "Observation", &param)
            .unwrap();
        assert_eq!(filters[0][0].filter.get_i32("composite_slot"), Ok(1));
        assert_eq!(filters[0][1].filter.get_i32("composite_slot"), Ok(2));
    }
}

/// #1083: bare-id reference search must be index-bounded, and the qualified
/// form must keep matching its own `_history` versions (parity with SQLite's
/// `test_search_by_reference_does_not_match_extended_sibling_ids`). These
/// pins target the exact filter document `build_search_index_filter` sends
/// to `distinct_resource_ids`, the same way `value_list_tests` above does.
///
/// The `backend()` helper's registry (embedded fallback params only — the
/// spec bundle at `<workspace root>/data` is not reachable from this crate's
/// `./data`-relative default `data_dir` under `cargo test`) has no declared
/// targets for `Observation.subject`, so tests that need targets seed the
/// base registry explicitly via `SearchParameterDefinition::with_targets`,
/// the same builder `resolve_param_targets_returns_declared_targets` in
/// `helios_fhir::search::registry` uses.
#[cfg(test)]
mod reference_filter_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;
    use crate::search::SearchParameterDefinition;

    fn backend() -> MongoBackend {
        MongoBackend::new(MongoBackendConfig::default()).unwrap()
    }

    /// A backend whose base registry declares `Observation.subject` targets
    /// `["Patient", "Group"]`, registry order preserved.
    fn backend_with_subject_targets() -> MongoBackend {
        let backend = backend();
        backend
            .tenant_registries()
            .base()
            .write()
            .register(
                SearchParameterDefinition::new(
                    "http://hl7.org/fhir/SearchParameter/Observation-subject",
                    "subject",
                    SearchParamType::Reference,
                    "Observation.subject",
                )
                .with_base(vec!["Observation"])
                .with_targets(vec!["Patient", "Group"]),
            )
            .expect("registering Observation.subject must not collide with a fallback param");
        backend
    }

    fn subject_param(value: &str) -> SearchParameter {
        SearchParameter {
            name: "subject".to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![SearchValue::eq(value)],
            chain: vec![],
            components: vec![],
        }
    }

    #[test]
    fn normalized_reference_filters_use_exact_arms_only() {
        let backend = backend_with_subject_targets();
        let param = subject_param("123");
        let value = &param.values[0];
        let targets = vec!["Patient".to_string(), "Group".to_string()];
        assert_eq!(
            backend
                .build_reference_filter_for(&param, value, &targets, true)
                .unwrap(),
            doc! { "$or": [
                { "value_reference": { "$in": ["123", "Patient/123", "Group/123"] } },
                { "value_reference_target": { "$in": ["Patient/123", "Group/123"] } },
            ] }
        );
        let qualified = subject_param("Patient/123/_history/2");
        assert_eq!(
            backend
                .build_reference_filter_for(&qualified, &qualified.values[0], &[], true)
                .unwrap(),
            doc! { "value_reference": "Patient/123" }
        );
    }

    /// #2601: the two fields of a normalized bare id go to a root `$or`, each
    /// arm scoped, so each arm implies its own partial value index; one field
    /// keeps today's nested shape. Comma lists flatten the same way.
    #[test]
    fn normalized_bare_id_filters_put_each_field_in_a_scoped_root_arm() {
        let backend = backend_with_subject_targets();
        let targets = vec!["Patient".to_string(), "Group".to_string()];
        let scope =
            doc! { "tenant_id": "t1", "resource_type": "Observation", "param_name": "subject" };
        let values = |param: &SearchParameter, normalized: bool| -> Vec<Document> {
            param
                .values
                .iter()
                .map(|value| {
                    backend
                        .build_reference_filter_for(param, value, &targets, normalized)
                        .unwrap()
                })
                .collect()
        };
        let scoped = |param: &SearchParameter, normalized: bool| {
            scope_value_filters(
                scope.clone(),
                SearchParamType::Reference,
                values(param, normalized),
            )
        };
        let arm = |condition: Document| {
            let mut arm = scope.clone();
            arm.extend(condition);
            Bson::Document(arm)
        };
        assert_eq!(
            scoped(&subject_param("123"), true),
            doc! { "$or": [
                arm(doc! { "value_reference": { "$in": ["123", "Patient/123", "Group/123"] } }),
                arm(doc! { "value_reference_target": { "$in": ["Patient/123", "Group/123"] } }),
            ] }
        );

        let mut list = subject_param("123");
        list.values.push(SearchValue::eq("Patient/456"));
        assert_eq!(
            scoped(&list, true),
            doc! { "$or": [
                arm(doc! { "value_reference": { "$in": ["123", "Patient/123", "Group/123"] } }),
                arm(doc! { "value_reference_target": { "$in": ["Patient/123", "Group/123"] } }),
                arm(doc! { "value_reference": "Patient/456" }),
            ] }
        );

        let mut stripped = scope_value_filters(
            doc! { "tenant_id": "", "resource_type": "", "param_name": "subject" },
            SearchParamType::Reference,
            values(&subject_param("123"), true),
        );
        strip_index_scope(&mut stripped, SearchParamType::Reference);
        for arm in or_arms(&stripped) {
            assert!(!arm.contains_key("tenant_id") && !arm.contains_key("resource_type"));
            assert_eq!(arm.get_str("param_name"), Ok("subject"));
        }

        // One field: the scope stays at the top, as before.
        let mut expected = scope.clone();
        expected.insert("value_reference", "Patient/123");
        assert_eq!(scoped(&subject_param("Patient/123"), true), expected);
        let legacy = scoped(&subject_param("123"), false);
        assert_eq!(legacy.get_str("param_name"), Ok("subject"));
        assert!(legacy.contains_key("$or"));
        // The registry-driven builder still returns the legacy shape here.
        assert_eq!(
            backend
                .build_search_index_filter("t1", "Observation", &subject_param("123"))
                .unwrap(),
            legacy
        );
    }

    /// #2601: the `:below` range admits every string the regex matches, so
    /// adding it changes the index bounds and never the matches.
    #[test]
    fn reference_below_range_admits_every_regex_match() {
        let base = "Patient/1.5";
        let filter = reference_below_filter(base);
        let condition = filter.get_document("value_reference").unwrap();
        let (low, high) = (
            condition.get_str("$gte").unwrap(),
            condition.get_str("$lt").unwrap(),
        );
        let regex = regex::Regex::new(condition.get_str("$regex").unwrap()).unwrap();
        for candidate in [
            "Patient/1.5",
            "Patient/1.5/",
            "Patient/1.5/_history/2",
            "Patient/1.5\n",
            "Patient/1.5-a",
            "Patient/1.5.6",
            "Patient/1.50",
            "Patient/1.5a",
            "Patient/1x5",
            "Patient/1",
            "Patient/1.5/\u{e9}",
            "Patient/1.4",
            "Patient/1.6",
        ] {
            if regex.is_match(candidate) {
                assert!(
                    low <= candidate && candidate < high,
                    "{candidate:?} matches the regex but not [{low}, {high})"
                );
            }
        }
        assert!(regex.is_match("Patient/1.5") && regex.is_match("Patient/1.5/_history/2"));
        assert!(!regex.is_match("Patient/1.5-a") && !regex.is_match("Patient/1x5"));
    }

    fn or_arms(filter: &Document) -> Vec<Document> {
        filter
            .get_array("$or")
            .expect("$or array")
            .iter()
            .map(|b| b.as_document().expect("$or arm is a document").clone())
            .collect()
    }

    fn arm_regex(arm: &Document) -> &str {
        arm.get_document("value_reference")
            .expect("value_reference field")
            .get_str("$regex")
            .expect("$regex field")
    }

    /// Bare `subject=123`: `$in` first (bare id + `Target/123` per declared
    /// target, registry order, deduplicated), one anchored `_history` regex
    /// per target, and an anchored `^https?://.*/123$` absolute-URL regex
    /// last — every branch index-bounded, per #1083 (a plain unanchored
    /// `/123$` last arm makes MongoDB abandon the index for the whole `$or`).
    #[test]
    fn bare_id_with_registry_targets_is_index_bounded() {
        let backend = backend_with_subject_targets();
        let filter = backend
            .build_search_index_filter("t1", "Observation", &subject_param("123"))
            .expect("valid filter");

        let arms = or_arms(&filter);
        // $in arm + one history-regex arm per target ["Patient", "Group"] +
        // the trailing absolute-URL regex + the trailing absolute-URL
        // _history regex.
        assert_eq!(arms.len(), 5, "unexpected arm count: {arms:?}");

        let in_values: Vec<&str> = arms[0]
            .get_document("value_reference")
            .expect("value_reference field")
            .get_array("$in")
            .expect("$in array")
            .iter()
            .map(|b| b.as_str().expect("$in entry is a string"))
            .collect();
        assert_eq!(in_values, vec!["123", "Patient/123", "Group/123"]);

        assert_eq!(arm_regex(&arms[1]), "^Patient/123/_history/");
        assert_eq!(arm_regex(&arms[2]), "^Group/123/_history/");

        // Anchored absolute-URL arms, last.
        assert_eq!(arm_regex(&arms[3]), "^https?://.*/123$");
        assert_eq!(arm_regex(&arms[4]), "^https?://.*/123/_history/");
    }

    /// No declared targets (unknown parameter): the bare form is byte-for-byte
    /// today's two-branch `$or` — the match set must not shrink or grow.
    #[test]
    fn bare_id_without_registry_targets_is_unchanged() {
        let backend = backend();
        let param = SearchParameter {
            name: "nonexistent-ref".to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![SearchValue::eq("123")],
            chain: vec![],
            components: vec![],
        };

        let filter = backend
            .build_search_index_filter("t1", "Observation", &param)
            .expect("valid filter");

        let arms = or_arms(&filter);
        assert_eq!(
            arms.len(),
            2,
            "today's filter has exactly two arms: {arms:?}"
        );
        assert_eq!(
            arms[0].get_str("value_reference").expect("exact-match arm"),
            "123"
        );
        assert_eq!(arm_regex(&arms[1]), "/123$");
    }

    /// Qualified `subject=Patient/123`: exact match plus an anchored
    /// `_history` regex, so `Patient/123/_history/2` keeps matching
    /// (parity with SQLite).
    #[test]
    fn qualified_reference_matches_its_own_history() {
        let backend = backend();
        let filter = backend
            .build_search_index_filter("t1", "Observation", &subject_param("Patient/123"))
            .expect("valid filter");

        let arms = or_arms(&filter);
        assert_eq!(arms.len(), 2);
        assert_eq!(
            arms[0].get_str("value_reference").expect("exact-match arm"),
            "Patient/123"
        );
        assert_eq!(arm_regex(&arms[1]), "^Patient/123/_history/");
    }

    /// Regex metacharacters in the id (`.`) must be escaped in every arm:
    /// the qualified form's `_history` regex, each target's `_history`
    /// regex in the bare form, and both trailing absolute-URL regexes.
    #[test]
    fn regex_metacharacters_are_escaped_in_every_arm() {
        let backend = backend_with_subject_targets();

        let qualified = backend
            .build_search_index_filter("t1", "Observation", &subject_param("Patient/123.5"))
            .expect("valid filter");
        let arms = or_arms(&qualified);
        assert_eq!(arm_regex(&arms[1]), "^Patient/123\\.5/_history/");

        let bare = backend
            .build_search_index_filter("t1", "Observation", &subject_param("123.5"))
            .expect("valid filter");
        let arms = or_arms(&bare);
        assert_eq!(arms.len(), 5);
        assert_eq!(arm_regex(&arms[1]), "^Patient/123\\.5/_history/");
        assert_eq!(arm_regex(&arms[2]), "^Group/123\\.5/_history/");
        assert_eq!(arm_regex(&arms[3]), "^https?://.*/123\\.5$");
        assert_eq!(arm_regex(&arms[4]), "^https?://.*/123\\.5/_history/");
    }
}

/// #1055: `_id`/`_lastUpdated` are lowered outside the generic modifier
/// dispatch (`matching_resource_ids` skips them and hands them to
/// `build_resource_id_condition` / `build_resource_last_updated_conditions`
/// instead), so these two builders must honour `param.modifier` themselves.
/// Pinned at the filter-shape level, without a live MongoDB, because the
/// integration test cannot fully discriminate `_id:missing=true` (an
/// accidental pass either way — see the sibling integration test).
#[cfg(test)]
mod metadata_param_modifier_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;

    fn backend() -> MongoBackend {
        MongoBackend::new(MongoBackendConfig::default()).unwrap()
    }

    fn id_param(modifier: Option<SearchModifier>, values: &[&str]) -> SearchParameter {
        SearchParameter {
            name: "_id".to_string(),
            param_type: SearchParamType::Token,
            modifier,
            values: values.iter().map(|v| SearchValue::eq(*v)).collect(),
            chain: vec![],
            components: vec![],
        }
    }

    fn last_updated_param(modifier: Option<SearchModifier>, value: &str) -> SearchParameter {
        SearchParameter {
            name: "_lastUpdated".to_string(),
            param_type: SearchParamType::Date,
            modifier,
            values: vec![SearchValue::eq(value)],
            chain: vec![],
            components: vec![],
        }
    }

    /// The metadata-param condition alone: `build_resource_filter`'s first
    /// `$and` arm is always the tenant/resource_type/is_deleted seed, so with
    /// a single parameter and no matched-id set the second arm is the
    /// condition under test.
    fn condition(backend: &MongoBackend, param: SearchParameter) -> Document {
        let query = SearchQuery::new("Patient").with_parameter(param);
        let filter = backend
            .build_resource_filter("t", "Patient", &query, &MissingSupport::none(), None, None)
            .expect("filter should build");
        filter.get_array("$and").expect("$and array")[1]
            .as_document()
            .expect("condition document")
            .clone()
    }

    #[test]
    fn plain_id_match_is_unchanged() {
        let backend = backend();
        let cond = condition(&backend, id_param(None, &["pat-a"]));
        assert_eq!(cond.get_str("id").unwrap(), "pat-a");
    }

    #[test]
    fn id_not_negates_instead_of_matching() {
        let backend = backend();

        let single = condition(&backend, id_param(Some(SearchModifier::Not), &["pat-a"]));
        assert_eq!(
            single.get_document("id").unwrap().get_str("$ne").unwrap(),
            "pat-a"
        );

        let multi = condition(
            &backend,
            id_param(Some(SearchModifier::Not), &["pat-a", "pat-b"]),
        );
        let nin = multi.get_document("id").unwrap().get_array("$nin").unwrap();
        let values: Vec<&str> = nin.iter().map(|b| b.as_str().unwrap()).collect();
        assert_eq!(values, vec!["pat-a", "pat-b"]);
    }

    #[test]
    fn id_missing_is_a_presence_test_on_the_id_field() {
        let backend = backend();

        let missing_true = condition(&backend, id_param(Some(SearchModifier::Missing), &["true"]));
        assert!(matches!(missing_true.get("id"), Some(Bson::Null)));

        let missing_false = condition(
            &backend,
            id_param(Some(SearchModifier::Missing), &["false"]),
        );
        assert!(matches!(
            missing_false.get_document("id").unwrap().get("$ne"),
            Some(Bson::Null)
        ));
    }

    /// Control for #519: the refactor of `build_resource_last_updated_conditions`
    /// into a modifier match must leave the no-modifier (period-comparison) arm
    /// byte-identical.
    #[test]
    fn last_updated_no_modifier_control_still_builds_a_date_range() {
        let backend = backend();
        let cond = condition(&backend, last_updated_param(None, "2024"));
        let bounds = cond.get_document("last_updated").expect("field doc");
        assert!(bounds.get_datetime("$gte").is_ok());
        assert!(bounds.get_datetime("$lt").is_ok());
    }

    #[test]
    fn last_updated_missing_does_not_parse_the_boolean_as_a_date() {
        let backend = backend();

        let missing_true = condition(
            &backend,
            last_updated_param(Some(SearchModifier::Missing), "true"),
        );
        assert!(matches!(missing_true.get("last_updated"), Some(Bson::Null)));

        let missing_false = condition(
            &backend,
            last_updated_param(Some(SearchModifier::Missing), "false"),
        );
        assert!(matches!(
            missing_false
                .get_document("last_updated")
                .unwrap()
                .get("$ne"),
            Some(Bson::Null)
        ));
    }

    #[test]
    fn unhonoured_modifiers_on_metadata_params_are_rejected() {
        let backend = backend();

        let id_text = SearchQuery::new("Patient")
            .with_parameter(id_param(Some(SearchModifier::Text), &["abc"]));
        let err = backend.validate_query_support(&id_text).unwrap_err();
        assert!(matches!(
            err,
            StorageError::Search(SearchError::UnsupportedModifier { ref modifier, .. })
                if modifier == "text"
        ));

        let last_updated_not = SearchQuery::new("Patient")
            .with_parameter(last_updated_param(Some(SearchModifier::Not), "2024"));
        let err = backend
            .validate_query_support(&last_updated_not)
            .unwrap_err();
        assert!(matches!(
            err,
            StorageError::Search(SearchError::UnsupportedModifier { ref modifier, .. })
                if modifier == "not"
        ));

        // The three honoured combinations must not be rejected.
        assert!(
            backend
                .validate_query_support(
                    &SearchQuery::new("Patient")
                        .with_parameter(id_param(Some(SearchModifier::Not), &["pat-a"]))
                )
                .is_ok()
        );
        assert!(
            backend
                .validate_query_support(
                    &SearchQuery::new("Patient")
                        .with_parameter(id_param(Some(SearchModifier::Missing), &["true"]))
                )
                .is_ok()
        );
        assert!(
            backend
                .validate_query_support(
                    &SearchQuery::new("Patient")
                        .with_parameter(last_updated_param(Some(SearchModifier::Missing), "true"))
                )
                .is_ok()
        );
    }
}

/// #1528: `positive_id_seed`'s AND/OR/skip semantics, pinned without a live
/// MongoDB — the same reasoning as `metadata_param_modifier_tests` above.
#[cfg(test)]
mod id_seed_tests {
    use super::*;

    fn id_param(modifier: Option<SearchModifier>, values: &[&str]) -> SearchParameter {
        SearchParameter {
            name: "_id".to_string(),
            param_type: SearchParamType::Token,
            modifier,
            values: values.iter().map(|v| SearchValue::eq(*v)).collect(),
            chain: vec![],
            components: vec![],
        }
    }

    fn last_updated_param(value: &str) -> SearchParameter {
        SearchParameter {
            name: "_lastUpdated".to_string(),
            param_type: SearchParamType::Date,
            modifier: None,
            values: vec![SearchValue::eq(value)],
            chain: vec![],
            components: vec![],
        }
    }

    fn ids(values: &[&str]) -> HashSet<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn no_parameters_gives_none() {
        let query = SearchQuery::new("Patient");
        assert_eq!(positive_id_seed(&query), None);
    }

    #[test]
    fn only_last_updated_gives_none() {
        let query = SearchQuery::new("Patient").with_parameter(last_updated_param("2020"));
        assert_eq!(positive_id_seed(&query), None);
    }

    #[test]
    fn single_id_value_seeds_that_one_id() {
        let query = SearchQuery::new("Patient").with_parameter(id_param(None, &["a"]));
        assert_eq!(positive_id_seed(&query), Some(ids(&["a"])));
    }

    #[test]
    fn comma_separated_values_are_ored() {
        let query = SearchQuery::new("Patient").with_parameter(id_param(None, &["a", "b"]));
        assert_eq!(positive_id_seed(&query), Some(ids(&["a", "b"])));
    }

    #[test]
    fn repeated_id_parameters_are_anded() {
        let query = SearchQuery::new("Patient")
            .with_parameter(id_param(None, &["a", "b"]))
            .with_parameter(id_param(None, &["b", "c"]));
        assert_eq!(positive_id_seed(&query), Some(ids(&["b"])));
    }

    #[test]
    fn disjoint_repeated_id_parameters_seed_the_empty_set() {
        // Empty, not None: an empty seed means the query can never match
        // anything, not "no seed to drive from".
        let query = SearchQuery::new("Patient")
            .with_parameter(id_param(None, &["a"]))
            .with_parameter(id_param(None, &["b"]));
        assert_eq!(positive_id_seed(&query), Some(HashSet::new()));
    }

    #[test]
    fn id_not_never_seeds() {
        let query =
            SearchQuery::new("Patient").with_parameter(id_param(Some(SearchModifier::Not), &["a"]));
        assert_eq!(positive_id_seed(&query), None);
    }

    #[test]
    fn id_missing_never_seeds() {
        let query = SearchQuery::new("Patient")
            .with_parameter(id_param(Some(SearchModifier::Missing), &["true"]));
        assert_eq!(positive_id_seed(&query), None);
    }

    #[test]
    fn id_not_is_skipped_but_a_sibling_positive_id_still_seeds() {
        let query = SearchQuery::new("Patient")
            .with_parameter(id_param(Some(SearchModifier::Not), &["a"]))
            .with_parameter(id_param(None, &["b"]));
        assert_eq!(positive_id_seed(&query), Some(ids(&["b"])));
    }

    #[test]
    fn a_non_eq_prefix_bails_out_to_none() {
        let mut param = id_param(None, &["a"]);
        param.values[0].prefix = SearchPrefix::Gt;
        let query = SearchQuery::new("Patient").with_parameter(param);
        assert_eq!(positive_id_seed(&query), None);
    }
}

/// #1040: `order_sort_keys` must reproduce the server's `{ key: <order>,
/// _id: 1 }` sort — including the tie-break — now that the bounded path
/// orders the keyed candidates client-side instead of server-side.
#[cfg(test)]
mod sort_key_order_tests {
    use super::*;
    use crate::types::SortDirection;

    fn dt(millis: i64) -> Bson {
        Bson::DateTime(mongodb::bson::DateTime::from_millis(millis))
    }

    fn one_key(keyed: Vec<(String, Bson)>) -> Vec<(String, Vec<Option<Bson>>)> {
        keyed
            .into_iter()
            .map(|(id, key)| (id, vec![Some(key)]))
            .collect()
    }

    fn keys(id: &str, keys: &[Option<Bson>]) -> (String, Vec<Option<Bson>>) {
        (id.to_string(), keys.to_vec())
    }

    fn s(value: &str) -> Option<Bson> {
        Some(Bson::String(value.to_string()))
    }

    #[test]
    fn dates_ascending_order_by_instant() {
        let keyed = vec![
            ("c".to_string(), dt(300)),
            ("a".to_string(), dt(100)),
            ("b".to_string(), dt(200)),
        ];
        assert_eq!(
            order_sort_keys(
                one_key(keyed),
                &[SortDirection::Ascending],
                SortDirection::Ascending
            ),
            vec!["a", "b", "c"]
        );
    }

    #[test]
    fn dates_descending_reverses_by_instant_with_id_ascending_ties() {
        let keyed = vec![
            ("c".to_string(), dt(300)),
            ("a".to_string(), dt(100)),
            ("b".to_string(), dt(200)),
        ];
        assert_eq!(
            order_sort_keys(
                one_key(keyed.clone()),
                &[SortDirection::Descending],
                SortDirection::Ascending
            ),
            vec!["c", "b", "a"]
        );

        // Equal keys keep id-ascending order in BOTH directions — this is
        // the server's `{key: -1, _id: 1}` semantics.
        let tied = vec![("z".to_string(), dt(100)), ("y".to_string(), dt(100))];
        assert_eq!(
            order_sort_keys(
                one_key(tied.clone()),
                &[SortDirection::Ascending],
                SortDirection::Ascending
            ),
            vec!["y", "z"]
        );
        assert_eq!(
            order_sort_keys(
                one_key(tied),
                &[SortDirection::Descending],
                SortDirection::Ascending
            ),
            vec!["y", "z"]
        );
    }

    /// A trailing `_id` directive sets the tie-break direction; it never
    /// overrides a key, and a missing key still sorts after present ones.
    #[test]
    fn ties_break_by_id_in_the_requested_direction() {
        let keyed = vec![
            keys("b", &[Some(dt(100))]),
            keys("c", &[Some(dt(100))]),
            keys("a", &[Some(dt(200))]),
            keys("y", &[None]),
            keys("z", &[None]),
        ];
        for (key_direction, id_direction, expected) in [
            (
                SortDirection::Ascending,
                SortDirection::Descending,
                ["c", "b", "a", "z", "y"],
            ),
            (
                SortDirection::Descending,
                SortDirection::Descending,
                ["a", "c", "b", "z", "y"],
            ),
            (
                SortDirection::Descending,
                SortDirection::Ascending,
                ["a", "b", "c", "y", "z"],
            ),
        ] {
            assert_eq!(
                order_sort_keys(keyed.clone(), &[key_direction], id_direction),
                expected,
                "{key_direction:?} then id {id_direction:?}"
            );
        }
    }

    #[test]
    fn strings_order_byte_wise() {
        let keyed = vec![
            ("id-c".to_string(), Bson::String("c".to_string())),
            ("id-ba".to_string(), Bson::String("ba".to_string())),
            ("id-b".to_string(), Bson::String("b".to_string())),
        ];
        assert_eq!(
            order_sort_keys(
                one_key(keyed),
                &[SortDirection::Ascending],
                SortDirection::Ascending
            ),
            vec!["id-b", "id-ba", "id-c"]
        );

        let case_sensitive = vec![
            ("id-a".to_string(), Bson::String("a".to_string())),
            ("id-B".to_string(), Bson::String("B".to_string())),
        ];
        assert_eq!(
            order_sort_keys(
                one_key(case_sensitive),
                &[SortDirection::Ascending],
                SortDirection::Ascending
            ),
            vec!["id-B", "id-a"]
        );
    }

    #[test]
    fn numbers_order_numerically_across_representations() {
        let keyed = vec![
            ("id-7".to_string(), Bson::Int32(7)),
            ("id-6.5".to_string(), Bson::Double(6.5)),
            ("id-8".to_string(), Bson::Int64(8)),
        ];
        assert_eq!(
            order_sort_keys(
                one_key(keyed),
                &[SortDirection::Ascending],
                SortDirection::Ascending
            ),
            vec!["id-6.5", "id-7", "id-8"]
        );
    }

    #[test]
    fn a_second_key_orders_resources_that_tie_on_the_first() {
        let keyed = vec![
            keys("sort-a", &[Some(dt(200)), s("Brown")]),
            keys("sort-b", &[Some(dt(200)), s("Adams")]),
            keys("sort-c", &[Some(dt(100)), s("Clark")]),
        ];
        assert_eq!(
            order_sort_keys(
                keyed.clone(),
                &[SortDirection::Ascending, SortDirection::Ascending],
                SortDirection::Ascending
            ),
            vec!["sort-c", "sort-b", "sort-a"]
        );
        // Each key keeps its own direction.
        assert_eq!(
            order_sort_keys(
                keyed.clone(),
                &[SortDirection::Ascending, SortDirection::Descending],
                SortDirection::Ascending
            ),
            vec!["sort-c", "sort-a", "sort-b"]
        );
        assert_eq!(
            order_sort_keys(
                keyed,
                &[SortDirection::Descending, SortDirection::Ascending],
                SortDirection::Ascending
            ),
            vec!["sort-b", "sort-a", "sort-c"]
        );
    }

    #[test]
    fn a_missing_key_sorts_after_present_ones_in_either_direction() {
        let keyed = vec![
            keys("no-second", &[Some(dt(200)), None]),
            keys("both", &[Some(dt(200)), s("Adams")]),
            keys("z-no-first", &[None, s("Aaron")]),
            keys("a-no-first", &[None, s("Zulu")]),
            keys("neither", &[None, None]),
            keys("also-neither", &[None, None]),
        ];
        for (directions, missing_first) in [
            (
                [SortDirection::Ascending, SortDirection::Ascending],
                ["z-no-first", "a-no-first"],
            ),
            (
                [SortDirection::Descending, SortDirection::Descending],
                ["a-no-first", "z-no-first"],
            ),
        ] {
            let expected = vec![
                "both",
                "no-second",
                missing_first[0],
                missing_first[1],
                "also-neither",
                "neither",
            ];
            assert_eq!(
                order_sort_keys(keyed.clone(), &directions, SortDirection::Ascending),
                expected,
                "{directions:?}"
            );
        }
    }
}

/// #1057: the probe row of a cursor page is dropped in driver order, before a
/// backward page is reversed back into sort order.
#[cfg(test)]
mod trim_probe_row_tests {
    use super::trim_probe_row;

    // Sort order is `last_updated desc, id desc`, so the listing is
    // 7,6,5,4,3,2,1 and a page holds 3 rows.

    #[test]
    fn forward_drops_the_trailing_probe_and_reports_next() {
        let mut rows = vec![7, 6, 5, 4];
        assert_eq!(trim_probe_row(&mut rows, 3, false, false), (true, false));
        assert_eq!(rows, vec![7, 6, 5]);
    }

    #[test]
    fn forward_without_probe_has_no_next_and_passes_previous_through() {
        let mut rows = vec![4, 3, 2];
        assert_eq!(trim_probe_row(&mut rows, 3, false, true), (false, true));
        assert_eq!(rows, vec![4, 3, 2]);
    }

    #[test]
    fn backward_drops_the_farthest_row_before_restoring_order() {
        // Back from page 3 (cursor at row 1): the driver returns the
        // nearest-newer rows first, plus the probe row 5 from page 1.
        let mut rows = vec![2, 3, 4, 5];
        assert_eq!(trim_probe_row(&mut rows, 3, true, true), (true, true));
        // Page 2 exactly — not [5, 4, 3], which is what popping after the
        // reverse produced.
        assert_eq!(rows, vec![4, 3, 2]);
    }

    #[test]
    fn backward_without_probe_has_no_previous_but_still_has_next() {
        // Back from page 2 (cursor at row 4): rows 5..7 are all that exist.
        let mut rows = vec![5, 6, 7];
        assert_eq!(trim_probe_row(&mut rows, 3, true, true), (true, false));
        assert_eq!(rows, vec![7, 6, 5]);
    }

    #[test]
    fn backward_with_no_rows_has_neither_link() {
        let mut rows: Vec<i32> = Vec::new();
        assert_eq!(trim_probe_row(&mut rows, 3, true, true), (false, false));
        assert!(rows.is_empty());
    }
}

/// #1206 review: `build_search_parameters` must resolve the parameter type
/// from the *parsed* value for anything the registry doesn't declare as
/// Composite, so the registry-miss fallback still sees a stripped
/// comparator prefix, exactly as it did before the composite path existed.
#[cfg(test)]
mod build_search_parameters_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;
    use crate::tenant::{TenantId, TenantPermissions};

    fn tenant() -> TenantContext {
        TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access())
    }

    /// A parameter the registry has never heard of is refused: conditional
    /// criteria guard a write, so an unknown name is neither searched for
    /// literally nor ignored (#1323). With the default (embedded-only)
    /// registry, `foo` is unregistered; `_lastUpdated` is a date, read with
    /// prefix `Gt` and value `2020-01-01`.
    #[test]
    fn unregistered_parameter_is_refused_and_a_date_keeps_its_prefix() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        backend
            .build_search_parameters(
                &tenant(),
                "Patient",
                &[("foo".to_string(), "gt2020-01-01".to_string())],
            )
            .expect_err("an unregistered criterion must be refused");

        let params = backend
            .build_search_parameters(
                &tenant(),
                "Patient",
                &[("_lastUpdated".to_string(), "gt2020-01-01".to_string())],
            )
            .expect("criteria build");

        assert_eq!(params.len(), 1);
        let param = &params[0];
        assert_eq!(param.param_type, SearchParamType::Date);
        assert!(param.components.is_empty());
        assert_eq!(param.values.len(), 1);
        assert_eq!(param.values[0].prefix, SearchPrefix::Gt);
        assert_eq!(param.values[0].value, "2020-01-01");
    }

    /// With the full R4 registry loaded, a registry-declared composite
    /// parameter is the one case that keeps the raw `$`-joined string
    /// (`parse` would strip a prefix off the whole composite when its
    /// first component is itself ordered) and populates `components` from
    /// the registry's declared sub-parameters.
    #[test]
    fn registered_composite_parameter_keeps_the_raw_value_and_components() {
        let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.join("data"))
            .expect("workspace data dir");
        let backend = MongoBackend::new(MongoBackendConfig {
            data_dir: Some(data_dir),
            ..Default::default()
        })
        .unwrap();

        let params = backend
            .build_search_parameters(
                &tenant(),
                "Observation",
                &[(
                    "code-value-quantity".to_string(),
                    "http://loinc.org|8302-2$gt150".to_string(),
                )],
            )
            .expect("criteria build");

        assert_eq!(params.len(), 1);
        let param = &params[0];
        assert_eq!(param.param_type, SearchParamType::Composite);
        assert_eq!(param.values.len(), 1);
        assert_eq!(param.values[0].prefix, SearchPrefix::Eq);
        assert_eq!(param.values[0].value, "http://loinc.org|8302-2$gt150");

        assert_eq!(param.components.len(), 2);
        assert_eq!(param.components[0].param_type, SearchParamType::Token);
        assert_eq!(param.components[0].param_name, "code");
        assert_eq!(param.components[1].param_type, SearchParamType::Quantity);
        assert_eq!(param.components[1].param_name, "value-quantity");
    }
}

/// #1058: the cursor a page mints must be one the same query accepts, and
/// its predicate must compare the field the page was sorted on.
#[cfg(test)]
mod cursor_keyset_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;
    use crate::types::{SortDirection, SortDirective};

    fn backend() -> MongoBackend {
        MongoBackend::new(MongoBackendConfig::default()).unwrap()
    }

    fn keyset(sorts: &[&str]) -> Option<CursorKeyset> {
        let mut query = SearchQuery::new("Patient");
        for sort in sorts {
            query = query.with_sort(SortDirective::parse(sort));
        }
        CursorKeyset::for_query(&query)
    }

    #[test]
    fn default_sort_pages_over_last_updated_descending() {
        assert_eq!(
            keyset(&[]),
            Some(CursorKeyset {
                field: CursorKeysetField::LastUpdated,
                direction: SortDirection::Descending,
            })
        );
    }

    #[test]
    fn single_id_or_last_updated_sorts_have_a_keyset() {
        assert_eq!(
            keyset(&["_id"]),
            Some(CursorKeyset {
                field: CursorKeysetField::Id,
                direction: SortDirection::Ascending,
            })
        );
        assert_eq!(
            keyset(&["-_id"]),
            Some(CursorKeyset {
                field: CursorKeysetField::Id,
                direction: SortDirection::Descending,
            })
        );
        assert_eq!(
            keyset(&["-_lastUpdated"]),
            Some(CursorKeyset {
                field: CursorKeysetField::LastUpdated,
                direction: SortDirection::Descending,
            })
        );
        assert_eq!(
            keyset(&["_lastUpdated"]),
            Some(CursorKeyset {
                field: CursorKeysetField::LastUpdated,
                direction: SortDirection::Ascending,
            })
        );
    }

    /// Multi-field sorts and parameter sorts page by offset only: no keyset,
    /// so no cursor is minted and an inbound one is rejected.
    #[test]
    fn multi_field_and_parameter_sorts_have_no_keyset() {
        assert_eq!(keyset(&["_lastUpdated", "_id"]), None);
        assert_eq!(keyset(&["birthdate"]), None);
        assert_eq!(keyset(&["_id", "birthdate"]), None);
    }

    fn resource(id: &str, last_updated: &str) -> StoredResource {
        let ts = DateTime::parse_from_rfc3339(last_updated)
            .unwrap()
            .with_timezone(&Utc);
        StoredResource::from_storage(
            "Patient".to_string(),
            id.to_string(),
            "1".to_string(),
            crate::tenant::TenantId::new("t"),
            serde_json::json!({"resourceType": "Patient", "id": id}),
            ts,
            ts,
            None,
            FhirVersion::default(),
        )
    }

    /// The minted value is the sorted field's, and decoding it back through
    /// `build_cursor_condition` yields a predicate over that same field.
    #[test]
    fn id_sort_cursor_compares_id() {
        let k = keyset(&["_id"]).unwrap();
        let r = resource("p-5", "2026-01-02T03:04:05Z");
        let cursor =
            PageCursor::decode(&PageCursor::new(vec![k.value_of(&r)], r.id()).encode()).unwrap();
        assert!(matches!(
            cursor.sort_values().first(),
            Some(CursorValue::String(v)) if v == "p-5"
        ));

        let next = backend().build_cursor_condition(&cursor, &k).unwrap();
        assert_eq!(next, doc! { "id": { "$gt": "p-5" } });

        let prev = PageCursor::decode(&PageCursor::previous(vec![k.value_of(&r)], r.id()).encode())
            .unwrap();
        let previous = backend().build_cursor_condition(&prev, &k).unwrap();
        assert_eq!(previous, doc! { "id": { "$lt": "p-5" } });

        let desc = keyset(&["-_id"]).unwrap();
        let next_desc = backend().build_cursor_condition(&cursor, &desc).unwrap();
        assert_eq!(next_desc, doc! { "id": { "$lt": "p-5" } });
    }

    #[test]
    fn id_cursor_bounds_candidates_before_resource_lookups() {
        let backend = backend();
        let next = PageCursor::new(vec![CursorValue::String("p-5".into())], "p-5");
        let previous = PageCursor::previous(vec![CursorValue::String("p-5".into())], "p-5");
        let filter = doc! {"tenant_id": "t", "resource_type": "Patient", "param_name": "gender"};
        for (sort, cursor, operator) in [
            ("_id", &next, "$gt"),
            ("_id", &previous, "$lt"),
            ("-_id", &next, "$lt"),
            ("-_id", &previous, "$gt"),
        ] {
            let keyset = keyset(&[sort]).unwrap();
            let boundary = backend
                .build_index_cursor_filter(Some((cursor, &keyset)))
                .unwrap();
            assert_eq!(boundary, Some(doc! {"resource_id": {operator: "p-5"}}));
            let live = doc! {"tenant_id": "t", "resource_type": "Patient", "is_deleted": false};
            let resource_filter = doc! {"$and": [
                live, backend.build_cursor_condition(cursor, &keyset).unwrap(),
            ]};
            let query =
                SearchQuery::new("Patient").with_sort(crate::types::SortDirective::parse(sort));
            let sort_document = backend
                .build_sort_document(&query, cursor.direction() == CursorDirection::Previous)
                .unwrap();
            let SearchPipeline {
                stages: pipeline, ..
            } = SearchFilterPlan::ResourceLookups {
                index_filter: Some(filter.clone().into()),
                stages: Vec::new(),
            }
            .pipeline(
                resource_filter.clone(),
                Some(sort_document),
                boundary.clone(),
            )
            .unwrap();
            assert_eq!(
                pipeline[0],
                doc! {"$match": {"$and": [filter.clone(), boundary.unwrap()]}}
            );
            assert!(pipeline[1].contains_key("$group"));
            assert!(pipeline[2].contains_key("$sort"));
            let lookup = pipeline[3].get_document("$lookup").unwrap();
            let checks = lookup.get_array("pipeline").unwrap()[0]
                .as_document()
                .unwrap();
            assert_eq!(
                checks,
                &doc! {"$match": {"$and": [
                    resource_filter, {"$expr": {"$eq": ["$id", "$$candidate_id"]}},
                ]}}
            );
        }
    }

    /// #2603: the `id` tie-break follows the direction of `last_updated`
    /// (mirrored for previous pages), so every order is one
    /// `RESOURCES_TYPE_SCAN_INDEX` serves forward or backward.
    #[test]
    fn last_updated_sort_document_id_follows_the_sort_direction() {
        for (sort, previous, expected) in [
            (
                "_lastUpdated",
                false,
                doc! { "last_updated": 1_i32, "id": 1_i32 },
            ),
            (
                "_lastUpdated",
                true,
                doc! { "last_updated": -1_i32, "id": -1_i32 },
            ),
            (
                "-_lastUpdated",
                false,
                doc! { "last_updated": -1_i32, "id": -1_i32 },
            ),
            (
                "-_lastUpdated",
                true,
                doc! { "last_updated": 1_i32, "id": 1_i32 },
            ),
        ] {
            let query =
                SearchQuery::new("Patient").with_sort(crate::types::SortDirective::parse(sort));
            assert_eq!(
                backend().build_sort_document(&query, previous).unwrap(),
                expected,
                "{sort} previous={previous}"
            );
        }
    }

    #[test]
    fn index_cursor_filter_excludes_timestamp_cursors_and_first_pages() {
        let backend = backend();
        assert_eq!(backend.build_index_cursor_filter(None).unwrap(), None);
        let cursor = PageCursor::new(
            vec![CursorValue::String("2026-01-02T03:04:05Z".into())],
            "p-5",
        );
        for sort in ["_lastUpdated", "-_lastUpdated"] {
            let keyset = keyset(&[sort]).unwrap();
            assert_eq!(
                backend
                    .build_index_cursor_filter(Some((&cursor, &keyset)))
                    .unwrap(),
                None
            );
        }
    }

    /// `_lastUpdated` uses `id` as the tie-break, in the same direction as
    /// the sort, for both explicit directions and the default sort.
    #[test]
    fn last_updated_sort_cursor_compares_last_updated_then_id() {
        let r = resource("p-5", "2026-01-02T03:04:05Z");
        let ts = Bson::DateTime(chrono_to_bson(r.last_modified()));

        let default = keyset(&[]).unwrap();
        let cursor =
            PageCursor::decode(&PageCursor::new(vec![default.value_of(&r)], r.id()).encode())
                .unwrap();
        assert!(matches!(
            cursor.sort_values().first(),
            Some(CursorValue::String(v)) if v == "2026-01-02T03:04:05+00:00"
        ));
        assert_eq!(
            backend().build_cursor_condition(&cursor, &default).unwrap(),
            doc! { "last_updated": { "$lte": ts.clone() }, "$or": [
                { "last_updated": { "$lt": ts.clone() } },
                { "last_updated": ts.clone(), "id": { "$lt": "p-5" } }
            ]}
        );

        let explicit_desc = keyset(&["-_lastUpdated"]).unwrap();
        assert_eq!(
            backend()
                .build_cursor_condition(&cursor, &explicit_desc)
                .unwrap(),
            backend().build_cursor_condition(&cursor, &default).unwrap()
        );

        let asc = keyset(&["_lastUpdated"]).unwrap();
        assert_eq!(
            backend().build_cursor_condition(&cursor, &asc).unwrap(),
            doc! { "last_updated": { "$gte": ts.clone() }, "$or": [
                { "last_updated": { "$gt": ts.clone() } },
                { "last_updated": ts.clone(), "id": { "$gt": "p-5" } }
            ]}
        );

        let prev =
            PageCursor::decode(&PageCursor::previous(vec![asc.value_of(&r)], r.id()).encode())
                .unwrap();
        assert_eq!(
            backend().build_cursor_condition(&prev, &asc).unwrap(),
            doc! { "last_updated": { "$lte": ts.clone() }, "$or": [
                { "last_updated": { "$lt": ts.clone() } },
                { "last_updated": ts, "id": { "$lt": "p-5" } }
            ]}
        );
    }

    /// A cursor whose value is not a timestamp is invalid for a
    /// `_lastUpdated` keyset — e.g. an `_id`-sort cursor replayed against a
    /// query whose `_sort` was changed by hand.
    #[test]
    fn cursor_value_must_match_the_keyset_field() {
        let cursor = PageCursor::new(vec![CursorValue::String("p-5".into())], "p-5");
        let err = backend()
            .build_cursor_condition(&cursor, &keyset(&[]).unwrap())
            .unwrap_err();
        assert!(matches!(
            err,
            StorageError::Search(SearchError::InvalidCursor { .. })
        ));

        let numeric = PageCursor::new(vec![CursorValue::Number(5)], "p-5");
        let err = backend()
            .build_cursor_condition(&numeric, &keyset(&["_id"]).unwrap())
            .unwrap_err();
        assert!(matches!(
            err,
            StorageError::Search(SearchError::InvalidCursor { .. })
        ));
    }
}

/// #1408: token `:of-type`, reference `:[type]`, `:identifier`, `:above` and
/// `:below` — refused as unsupported modifiers before.
#[cfg(test)]
mod modifier_parity_filter_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;

    const V2_0203: &str = "http://terminology.hl7.org/CodeSystem/v2-0203";

    fn backend() -> MongoBackend {
        MongoBackend::new(MongoBackendConfig::default()).unwrap()
    }

    fn param(
        name: &str,
        param_type: SearchParamType,
        modifier: SearchModifier,
        values: &[&str],
    ) -> SearchParameter {
        SearchParameter {
            name: name.to_string(),
            param_type,
            modifier: Some(modifier),
            values: values.iter().map(|v| SearchValue::eq(*v)).collect(),
            chain: vec![],
            components: vec![],
        }
    }

    fn filter(param: &SearchParameter) -> Document {
        backend()
            .build_search_index_filter("t1", "Observation", param)
            .unwrap()
    }

    fn subject(modifier: SearchModifier, value: &str) -> Document {
        filter(&param(
            "subject",
            SearchParamType::Reference,
            modifier,
            &[value],
        ))
    }

    fn patient() -> SearchModifier {
        SearchModifier::Type("Patient".to_string())
    }

    /// The envelope every filter carries, so a predicate is never evaluated
    /// against another tenant's, type's or parameter's rows.
    fn envelope(name: &str) -> Document {
        doc! { "tenant_id": "t1", "resource_type": "Observation", "param_name": name }
    }

    fn with(mut envelope: Document, predicate: Document) -> Document {
        envelope.extend(predicate);
        envelope
    }

    #[test]
    fn the_gate_admits_the_new_modifiers_and_still_refuses_terminology() {
        let backend = backend();
        let admitted = [
            param(
                "identifier",
                SearchParamType::Token,
                SearchModifier::OfType,
                &["s|c|v"],
            ),
            param("subject", SearchParamType::Reference, patient(), &["1"]),
            param(
                "subject",
                SearchParamType::Reference,
                SearchModifier::Identifier,
                &["s|v"],
            ),
            param(
                "subject",
                SearchParamType::Reference,
                SearchModifier::Above,
                &["http://example.org/fhir/Patient/1"],
            ),
            param(
                "subject",
                SearchParamType::Reference,
                SearchModifier::Below,
                &["http://example.org/fhir"],
            ),
        ];
        for param in admitted {
            let shown = format!("{param:?}");
            let query = SearchQuery::new("Observation").with_parameter(param);
            assert!(backend.validate_query_support(&query).is_ok(), "{shown}");
        }

        for modifier in [
            SearchModifier::In,
            SearchModifier::NotIn,
            SearchModifier::Above,
            SearchModifier::Below,
        ] {
            let query = SearchQuery::new("Observation").with_parameter(param(
                "code",
                SearchParamType::Token,
                modifier.clone(),
                &["http://loinc.org|1234-5"],
            ));
            assert!(
                matches!(
                    backend.validate_query_support(&query),
                    Err(StorageError::Search(
                        SearchError::UnsupportedModifier { .. }
                    ))
                ),
                "token :{modifier} must stay refused"
            );
        }
    }

    #[test]
    fn of_type_compares_type_system_type_code_and_value() {
        let of_type = |value: &str| {
            filter(&param(
                "identifier",
                SearchParamType::Token,
                SearchModifier::OfType,
                &[value],
            ))
        };

        assert_eq!(
            of_type(&format!("{V2_0203}|MR|12345")),
            with(
                envelope("identifier"),
                doc! {
                    "value_token_code": "12345",
                    "value_identifier_type_system": V2_0203,
                    "value_identifier_type_code": "MR",
                }
            )
        );
        // An empty part is not compared.
        assert_eq!(
            of_type("|MR|12345"),
            with(
                envelope("identifier"),
                doc! { "value_token_code": "12345", "value_identifier_type_code": "MR" }
            )
        );
        // The identifier value may itself contain a pipe.
        assert_eq!(
            of_type("|MR|a|b"),
            with(
                envelope("identifier"),
                doc! { "value_token_code": "a|b", "value_identifier_type_code": "MR" }
            )
        );
    }

    /// Fewer than three parts — or three empty ones — must match nothing:
    /// dropping the condition instead would return every resource of the type.
    #[test]
    fn a_malformed_of_type_value_matches_nothing() {
        for value in ["12345", "MR|12345", "||"] {
            let built = filter(&param(
                "identifier",
                SearchParamType::Token,
                SearchModifier::OfType,
                &[value],
            ));
            assert_eq!(
                built,
                with(envelope("identifier"), MongoBackend::match_nothing()),
                "{value}"
            );
        }
    }

    #[test]
    fn of_type_values_are_ored() {
        let built = filter(&param(
            "identifier",
            SearchParamType::Token,
            SearchModifier::OfType,
            &["|MR|1", "|SS|2"],
        ));
        assert_eq!(
            built.get_array("$or").unwrap(),
            &vec![
                Bson::Document(
                    doc! { "value_token_code": "1", "value_identifier_type_code": "MR" }
                ),
                Bson::Document(
                    doc! { "value_token_code": "2", "value_identifier_type_code": "SS" }
                ),
            ]
        );
    }

    /// `subject:Patient=123` is `subject=Patient/123`: the same filter, and so
    /// never `Group/123`.
    #[test]
    fn type_modifier_is_the_qualified_reference() {
        let plain = filter(&SearchParameter {
            name: "subject".to_string(),
            param_type: SearchParamType::Reference,
            modifier: None,
            values: vec![SearchValue::eq("Patient/123")],
            chain: vec![],
            components: vec![],
        });
        assert_eq!(
            plain,
            with(
                envelope("subject"),
                doc! { "$or": [
                    { "value_reference": "Patient/123" },
                    { "value_reference": { "$regex": "^Patient/123/_history/" } },
                ]}
            )
        );
        assert_eq!(subject(patient(), "123"), plain);
        assert_eq!(subject(patient(), "Patient/123"), plain);
        // Version-agnostic, with or without the modifier.
        assert_eq!(subject(patient(), "123/_history/2"), plain);
        assert_eq!(subject(patient(), "Patient/123/_history/2"), plain);
        assert_eq!(
            filter(&SearchParameter {
                name: "subject".to_string(),
                param_type: SearchParamType::Reference,
                modifier: None,
                values: vec![SearchValue::eq("Patient/123/_history/2")],
                chain: vec![],
                components: vec![],
            }),
            plain
        );
    }

    #[test]
    fn type_modifier_keeps_an_absolute_url_of_that_type() {
        assert_eq!(
            subject(patient(), "http://example.org/fhir/Patient/123"),
            with(
                envelope("subject"),
                doc! { "$or": [
                    { "value_reference": "http://example.org/fhir/Patient/123" },
                    { "value_reference": {
                        "$regex": "^http://example\\.org/fhir/Patient/123/_history/"
                    } },
                ]}
            )
        );
    }

    #[test]
    fn type_modifier_and_a_value_of_another_type_match_nothing() {
        for value in ["Group/123", "http://example.org/fhir/Group/123"] {
            assert_eq!(
                subject(patient(), value),
                with(envelope("subject"), MongoBackend::match_nothing()),
                "{value}"
            );
        }
    }

    #[test]
    fn type_modifier_escapes_regex_metacharacters() {
        let built = subject(patient(), "1.5");
        let arms = built.get_array("$or").unwrap();
        assert_eq!(
            arms[1].as_document().unwrap(),
            &doc! { "value_reference": { "$regex": "^Patient/1\\.5/_history/" } }
        );
    }

    #[test]
    fn reference_below_and_above_mirror_the_uri_shapes() {
        assert_eq!(
            subject(SearchModifier::Below, "http://example.org/fhir/"),
            with(
                envelope("subject"),
                doc! { "value_reference": {
                    "$gte": "http://example.org/fhir",
                    "$lt": "http://example.org/fhir0",
                    "$regex": "^http://example\\.org/fhir(/|$)",
                } }
            )
        );
        let above = subject(SearchModifier::Above, "http://example.org/fhir/Patient/1");
        let parents = above
            .get_document("value_reference")
            .unwrap()
            .get_array("$in")
            .unwrap();
        assert!(parents.contains(&Bson::String(
            "http://example.org/fhir/Patient/1".to_string()
        )));
        assert!(parents.contains(&Bson::String("http://example.org/fhir".to_string())));
    }

    /// `:identifier` needs the database; a path that did not resolve it must
    /// refuse rather than treat the identifier as a reference.
    #[test]
    fn an_unresolved_identifier_modifier_is_refused_by_the_builder() {
        let error = backend()
            .build_search_index_filter(
                "t1",
                "Observation",
                &param(
                    "subject",
                    SearchParamType::Reference,
                    SearchModifier::Identifier,
                    &["http://example.org/mrn|12345"],
                ),
            )
            .unwrap_err();
        assert!(matches!(
            error,
            StorageError::Search(SearchError::UnsupportedModifier { ref modifier, .. })
                if modifier == "identifier"
        ));
    }

    #[test]
    fn identifier_predicates_follow_the_token_grammar() {
        assert_eq!(
            MongoBackend::identifier_predicate("http://example.org/mrn|12345"),
            doc! { "value_token_system": "http://example.org/mrn", "value_token_code": "12345" }
        );
        assert_eq!(
            MongoBackend::identifier_predicate("http://example.org/mrn|"),
            doc! { "value_token_system": "http://example.org/mrn" }
        );
        assert_eq!(
            MongoBackend::identifier_predicate("12345"),
            doc! { "value_token_code": "12345" }
        );
        assert_eq!(
            MongoBackend::identifier_predicate("|12345"),
            doc! {
                "value_token_system": { "$in": [Bson::Null, Bson::String(String::new())] },
                "value_token_code": "12345",
            }
        );
    }

    /// `|code` means "no system" (#1388): absent, empty, or the implicit
    /// marker of a `code` element — never any system, as a bare `code` does.
    #[test]
    fn token_without_system_matches_only_rows_without_one() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        let param = SearchParameter {
            name: "code".to_string(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![],
            chain: vec![],
            components: vec![],
        };
        assert_eq!(
            backend
                .build_token_filter(&param, &SearchValue::eq("|1234-5"))
                .unwrap(),
            doc! {
                "value_token_system": {
                    "$in": [
                        Bson::Null,
                        Bson::String(String::new()),
                        crate::search::IMPLICIT_TOKEN_SYSTEM,
                    ]
                },
                "value_token_code": "1234-5",
            }
        );
        assert_eq!(
            backend
                .build_token_filter(&param, &SearchValue::eq("1234-5"))
                .unwrap(),
            doc! { "value_token_code": "1234-5" }
        );
    }

    #[test]
    fn normalized_identifier_targets_are_an_exact_in() {
        let built = MongoBackend::identifier_targets_filter(
            "t1",
            "Observation",
            "subject",
            vec!["Patient/p.1".to_string()],
            true,
        );
        assert_eq!(
            built,
            doc! {
                "tenant_id": "t1",
                "resource_type": "Observation",
                "param_name": "subject",
                "value_reference": { "$in": ["Patient/p.1"] },
            }
        );
    }

    #[test]
    fn normalized_compartment_filter_has_no_regex() {
        let comp = CompartmentMembership {
            reference: "Patient/p1/_history/2".to_string(),
            params: vec!["subject".to_string()],
        };
        assert_eq!(
            compartment_membership_filter("t1", "Observation", &comp, true),
            doc! {
                "tenant_id": "t1",
                "resource_type": "Observation",
                "param_name": { "$in": ["subject"] },
                "value_reference": "Patient/p1",
            }
        );
        assert!(
            compartment_membership_filter("t1", "Observation", &comp, false).contains_key("$or")
        );
    }

    /// #2509: the filter of a membership that matches nothing names no
    /// parameter, so no row satisfies it — in both reference forms. An empty
    /// reference with real parameters would otherwise be an exact match on
    /// `""`, and no parameters would depend on `$in: []` being what the caller
    /// built.
    #[test]
    fn compartment_filter_of_an_empty_membership_matches_no_row() {
        for (label, comp) in [
            (
                "no params",
                CompartmentMembership {
                    params: vec![],
                    reference: "Patient/p1".to_string(),
                },
            ),
            (
                "empty reference",
                CompartmentMembership {
                    params: vec!["subject".to_string(), "performer".to_string()],
                    reference: String::new(),
                },
            ),
            // The reference every backend matches on is the stripped one: this
            // one names nothing, and would otherwise be an exact match on `""`.
            (
                "version-only reference",
                CompartmentMembership {
                    params: vec!["subject".to_string(), "performer".to_string()],
                    reference: "/_history/1".to_string(),
                },
            ),
            ("neither", CompartmentMembership::default()),
        ] {
            for normalized in [true, false] {
                let filter = compartment_membership_filter("t1", "Observation", &comp, normalized);
                assert_eq!(
                    filter.get_document("param_name").unwrap(),
                    &doc! { "$in": Bson::Array(Vec::new()) },
                    "{label} (normalized: {normalized})"
                );
            }
        }
    }

    /// Each resolved target is matched exactly or at any version — never as a
    /// prefix of another id (`Patient/p1` must not admit `Patient/p10`).
    #[test]
    fn resolved_identifier_targets_are_one_bounded_in() {
        let built = MongoBackend::identifier_targets_filter(
            "t1",
            "Observation",
            "subject",
            vec!["Patient/p.1".to_string()],
            false,
        );
        assert_eq!(
            built,
            with(
                envelope("subject"),
                doc! { "value_reference": { "$in": [
                    Bson::RegularExpression(bson::Regex {
                        pattern: "^Patient/p\\.1/_history/".to_string(),
                        options: String::new(),
                    }),
                    Bson::String("Patient/p.1".to_string()),
                ]}}
            )
        );
    }
}

/// The broad search gate on the backend; how a query is classified is tested
/// beside the classifier in `search_admission`.
#[cfg(test)]
mod search_admission_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;
    use crate::types::TotalMode;

    #[tokio::test]
    async fn broad_searches_wait_but_plain_pages_do_not() {
        let backend = MongoBackend::new(MongoBackendConfig {
            broad_search_concurrency: Some(1),
            ..Default::default()
        })
        .unwrap();
        let mut broad = SearchQuery::new("Patient");
        broad.total = Some(TotalMode::Accurate);
        let held = backend.admit_broad_search(&broad).await.unwrap();
        let waiting = backend.admit_broad_search(&broad);
        tokio::pin!(waiting);
        assert!(futures::poll!(&mut waiting).is_pending());
        assert!(
            backend
                .admit_broad_search(&SearchQuery::new("Patient"))
                .await
                .unwrap()
                .is_none()
        );
        let other = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        assert!(other.admit_broad_search(&broad).await.unwrap().is_none());
        drop(held);
        assert!(waiting.await.unwrap().is_some());
    }

    #[tokio::test]
    async fn permit_returns_on_error_and_cancellation() {
        let backend = MongoBackend::new(MongoBackendConfig {
            broad_search_concurrency: Some(1),
            ..Default::default()
        })
        .unwrap();
        let mut query = SearchQuery::new("Patient");
        query.total = Some(TotalMode::Accurate);
        let result: Result<(), ()> = async {
            let _permit = backend.admit_broad_search(&query).await.unwrap();
            Err(())
        }
        .await;
        assert!(result.is_err());
        assert_eq!(backend.broad_search_gate().unwrap().available_permits(), 1);
        let result = tokio::time::timeout(std::time::Duration::from_millis(10), async {
            let _permit = backend.admit_broad_search(&query).await.unwrap();
            std::future::pending::<()>().await;
        })
        .await;
        assert!(result.is_err());
        assert_eq!(backend.broad_search_gate().unwrap().available_permits(), 1);
        let held = backend.admit_broad_search(&query).await.unwrap();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(10),
                backend.admit_broad_search(&query)
            )
            .await
            .is_err()
        );
        drop(held);
        assert!(backend.admit_broad_search(&query).await.unwrap().is_some());
    }
}

#[cfg(test)]
mod revinclude_reference_filter_tests {
    use super::*;

    fn arms(filter: &Document) -> Vec<Document> {
        filter
            .get_array("$or")
            .unwrap()
            .iter()
            .map(|b| b.as_document().unwrap().clone())
            .collect()
    }

    fn in_values(arm: &Document) -> Vec<Bson> {
        arm.get_document("value_reference")
            .unwrap()
            .get_array("$in")
            .unwrap()
            .clone()
    }

    fn strings(values: &[Bson]) -> Vec<String> {
        values
            .iter()
            .filter_map(|v| match v {
                Bson::String(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    fn history_patterns(values: &[Bson]) -> Vec<String> {
        values
            .iter()
            .filter_map(|v| match v {
                Bson::RegularExpression(r) => Some(r.pattern.clone()),
                _ => None,
            })
            .collect()
    }

    /// `(prefix pattern, alternation pattern)` of one absolute arm.
    fn absolute(arm: &Document) -> (String, String) {
        let and = arm.get_array("$and").unwrap();
        let pattern = |i: usize| match and[i]
            .as_document()
            .unwrap()
            .get("value_reference")
            .unwrap()
        {
            Bson::RegularExpression(r) => {
                assert!(r.options.is_empty());
                r.pattern.clone()
            }
            other => panic!("expected a regex, got {other:?}"),
        };
        (pattern(0), pattern(1))
    }

    #[test]
    fn normalized_revinclude_filter_is_two_exact_in_arms() {
        let filter = revinclude_reference_filter([("Patient", "p1"), ("Patient", "p2")], true);
        assert_eq!(
            filter,
            doc! { "$or": [
                { "value_reference": { "$in": ["Patient/p1", "Patient/p2", "p1", "p2"] } },
                { "value_reference_target": { "$in": ["Patient/p1", "Patient/p2"] } },
            ] }
        );
    }

    #[test]
    fn single_target_yields_exact_history_and_absolute_arms() {
        let filter = revinclude_reference_filter([("Patient", "p1")], false);
        let arms = arms(&filter);
        assert_eq!(arms.len(), 2);
        let values = in_values(&arms[0]);
        assert_eq!(strings(&values), vec!["Patient/p1", "p1"]);
        assert_eq!(
            history_patterns(&values),
            vec!["^Patient/p1/_history/".to_string()]
        );
        assert_eq!(
            absolute(&arms[1]),
            (
                "^https?://".to_string(),
                "^https?://.*/Patient/(?:p1)(?:/_history/[^/]*)?$".to_string()
            )
        );
    }

    #[test]
    fn duplicates_collapse_and_types_stay_separate() {
        let filter = revinclude_reference_filter(
            [
                ("Patient", "p1"),
                ("Patient", "p1"),
                ("Patient", "p2"),
                ("Practitioner", "p1"),
            ],
            false,
        );
        let arms = arms(&filter);
        assert_eq!(
            strings(&in_values(&arms[0])),
            vec!["Patient/p1", "Patient/p2", "Practitioner/p1", "p1", "p2"]
        );
        let alternations: Vec<String> = arms[1..].iter().map(|a| absolute(a).1).collect();
        assert_eq!(
            alternations,
            vec![
                "^https?://.*/Patient/(?:p1|p2)(?:/_history/[^/]*)?$".to_string(),
                "^https?://.*/Practitioner/(?:p1)(?:/_history/[^/]*)?$".to_string(),
            ]
        );
    }

    #[test]
    fn alternation_never_sits_in_the_in_list() {
        // A regex containing `|` inside `$in` loses its index bounds.
        let filter = revinclude_reference_filter([("Patient", "a"), ("Patient", "b")], false);
        let arms = arms(&filter);
        assert!(
            history_patterns(&in_values(&arms[0]))
                .iter()
                .all(|p| !p.contains('|'))
        );
    }

    #[test]
    fn regex_metacharacters_in_ids_are_escaped() {
        let filter = revinclude_reference_filter([("Patient", "p.1(a)")], false);
        let arms = arms(&filter);
        assert_eq!(
            history_patterns(&in_values(&arms[0])),
            vec![r"^Patient/p\.1\(a\)/_history/".to_string()]
        );
        assert!(absolute(&arms[1]).1.contains(r"(?:p\.1\(a\))"));
    }

    #[test]
    fn large_pages_split_absolute_pattern_below_the_cap() {
        let ids: Vec<String> = (0..4000).map(|i| format!("patient-{i:06}")).collect();
        let filter =
            revinclude_reference_filter(ids.iter().map(|id| ("Patient", id.as_str())), false);
        let arms = arms(&filter);
        let alternations: Vec<String> = arms[1..].iter().map(|a| absolute(a).1).collect();
        assert!(alternations.len() > 1, "expected the pattern to be chunked");
        assert!(
            alternations
                .iter()
                .all(|p| p.len() <= REVINCLUDE_ABSOLUTE_PATTERN_MAX_BYTES)
        );
        for id in &ids {
            let escaped = regex_escape(id);
            assert_eq!(
                alternations
                    .iter()
                    .filter(|p| p.contains(escaped.as_str()))
                    .count(),
                1,
                "{id} must appear in exactly one chunk"
            );
        }
    }
}

#[cfg(test)]
mod build_resource_filter_identity_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;
    use crate::types::CursorValue;

    fn backend() -> MongoBackend {
        MongoBackend::new(MongoBackendConfig::default()).unwrap()
    }

    fn support() -> MissingSupport {
        MissingSupport::for_tests(
            ["specimen", "value-quantity", "value-concept"]
                .map(|n| (n.to_string(), SearchParamType::Reference)),
        )
    }

    fn missing_param(name: &str) -> SearchParameter {
        plain(
            name,
            SearchParamType::Reference,
            Some(SearchModifier::Missing),
            &["true"],
        )
    }

    fn plain(
        name: &str,
        ty: SearchParamType,
        modifier: Option<SearchModifier>,
        values: &[&str],
    ) -> SearchParameter {
        SearchParameter {
            name: name.to_string(),
            param_type: ty,
            modifier,
            values: values.iter().map(|v| SearchValue::parse(v)).collect(),
            chain: vec![],
            components: vec![],
        }
    }

    fn either(name: &str) -> Document {
        doc! { "$or": [
            { "missing_params": name },
            { "missing_params": { "$exists": false }, "search_rows_pending": { "$exists": false } },
        ] }
    }

    fn scope() -> Document {
        doc! { "tenant_id": "t", "resource_type": "Observation", "is_deleted": false }
    }

    fn and(conditions: Vec<Document>) -> Document {
        doc! { "$and": Bson::Array(conditions.into_iter().map(Bson::Document).collect()) }
    }

    fn build(query: &SearchQuery, ids: Option<&HashSet<String>>) -> Document {
        backend()
            .build_resource_filter("t", "Observation", query, &support(), ids, None)
            .expect("filter builds")
    }

    /// `build_resource_filter` is pinned to literal BSON for the shapes every
    /// existing caller produces, so the `MissingCondition` refactor cannot
    /// change a page, cursor or candidate-check filter.
    #[test]
    fn wrapper_output_is_byte_identical() {
        let mut q = SearchQuery::new("Observation");
        assert_eq!(build(&q, None), scope());

        q = q.with_parameter(missing_param("specimen"));
        assert_eq!(build(&q, None), and(vec![scope(), either("specimen")]));

        q = q.with_parameter(missing_param("value-quantity"));
        q = q.with_parameter(missing_param("value-concept"));
        assert_eq!(
            build(&q, None),
            and(vec![
                scope(),
                either("specimen"),
                either("value-quantity"),
                either("value-concept")
            ])
        );

        // Repeated names stay repeated.
        let rep = SearchQuery::new("Observation")
            .with_parameter(missing_param("specimen"))
            .with_parameter(missing_param("specimen"));
        assert_eq!(
            build(&rep, None),
            and(vec![scope(), either("specimen"), either("specimen")])
        );

        // `_id`: :not with one and several values, plain, :missing both ways.
        let tok = SearchParamType::Token;
        let ids = SearchQuery::new("Observation")
            .with_parameter(plain("_id", tok, Some(SearchModifier::Not), &["a"]))
            .with_parameter(plain("_id", tok, Some(SearchModifier::Not), &["a", "b"]))
            .with_parameter(plain("_id", tok, None, &["c"]))
            .with_parameter(plain("_id", tok, Some(SearchModifier::Missing), &["true"]))
            .with_parameter(plain("_id", tok, Some(SearchModifier::Missing), &["false"]));
        assert_eq!(
            build(&ids, None),
            and(vec![
                scope(),
                doc! { "id": { "$ne": "a" } },
                doc! { "id": { "$nin": ["a", "b"] } },
                doc! { "id": "c" },
                doc! { "id": Bson::Null },
                doc! { "id": { "$ne": Bson::Null } },
            ])
        );

        // `_lastUpdated`: range and list, mixed with a missing parameter.
        let date = SearchParamType::Date;
        let lu = SearchQuery::new("Observation")
            .with_parameter(missing_param("specimen"))
            .with_parameter(plain("_lastUpdated", date, None, &["ge2019"]))
            .with_parameter(plain("_lastUpdated", date, None, &["2019", "2021"]));
        let b = backend();
        let mut expected = vec![scope(), either("specimen")];
        for p in &lu.parameters[1..] {
            expected.extend(b.build_resource_last_updated_conditions(p).unwrap());
        }
        assert_eq!(expected.len(), 4);
        assert!(expected[3].contains_key("$or"));
        assert_eq!(build(&lu, None), and(expected));

        // Matched ids sit right after the scope, before the parameters.
        let set: HashSet<String> = ["x".to_string()].into();
        let with_ids = SearchQuery::new("Observation").with_parameter(missing_param("specimen"));
        assert_eq!(
            build(&with_ids, Some(&set)),
            and(vec![
                scope(),
                doc! { "id": { "$in": ["x"] } },
                either("specimen")
            ])
        );
    }

    #[test]
    fn wrapper_output_with_cursor_is_byte_identical() {
        let query = SearchQuery::new("Observation").with_parameter(missing_param("specimen"));
        let keyset = CursorKeyset::for_query(
            &SearchQuery::new("Observation").with_sort(crate::types::SortDirective::parse("_id")),
        )
        .unwrap();
        let cursor = PageCursor::new(vec![CursorValue::String("p-5".to_string())], "p-5");
        let filter = backend()
            .build_resource_filter(
                "t",
                "Observation",
                &query,
                &support(),
                None,
                Some((&cursor, &keyset)),
            )
            .unwrap();
        assert_eq!(
            filter,
            and(vec![
                scope(),
                either("specimen"),
                doc! { "id": { "$gt": "p-5" } }
            ])
        );
    }

    /// The new variants differ from `Either` only in the missing condition.
    #[test]
    fn stamped_and_unstamped_variants() {
        let q = SearchQuery::new("Observation")
            .with_parameter(missing_param("specimen"))
            .with_parameter(missing_param("value-quantity"))
            .with_parameter(missing_param("specimen"))
            .with_parameter(plain(
                "_id",
                SearchParamType::Token,
                Some(SearchModifier::Not),
                &["a"],
            ));
        let with = |m| {
            backend()
                .build_resource_filter_with("t", "Observation", &q, &support(), None, None, m)
                .unwrap()
        };
        assert_eq!(
            with(MissingCondition::Stamped),
            and(vec![
                scope(),
                doc! { "missing_params": "specimen" },
                doc! { "missing_params": "value-quantity" },
                doc! { "id": { "$ne": "a" } },
            ])
        );
        assert_eq!(
            with(MissingCondition::Unstamped),
            and(vec![
                scope(),
                doc! { "missing_params": { "$exists": false }, "search_rows_pending": { "$exists": false } },
                doc! { "id": { "$ne": "a" } },
            ])
        );
        assert_eq!(with(MissingCondition::Either), build(&q, None));
    }

    fn lookups(stages: Vec<Document>) -> SearchFilterPlan {
        SearchFilterPlan::ResourceLookups {
            index_filter: None,
            stages,
        }
    }

    fn fallback() -> Vec<Document> {
        missing_fallback_stages(doc! { "param_name": "specimen" })
    }

    #[test]
    fn missing_split_gate_accepts_only_pure_metadata_missing_true() {
        let sup = support();
        let tok = SearchParamType::Token;
        let pure = SearchQuery::new("Observation")
            .with_parameter(missing_param("specimen"))
            .with_parameter(plain(
                "_lastUpdated",
                SearchParamType::Date,
                None,
                &["ge2019"],
            ))
            .with_parameter(plain("_id", tok, Some(SearchModifier::Not), &["a"]));
        let plan = lookups(fallback());
        assert_eq!(
            split_missing_stages(Some(&plan), None, &pure, &sup),
            Some(fallback().as_slice())
        );

        // No metadata `:missing=true` at all.
        let none = SearchQuery::new("Observation");
        assert!(split_missing_stages(Some(&plan), None, &none, &sup).is_none());

        // Mixed criteria keep the single aggregation.
        let not =
            pure.clone()
                .with_parameter(plain("code", tok, Some(SearchModifier::Not), &["c1"]));
        assert!(split_missing_stages(Some(&plan), None, &not, &sup).is_none());
        let absent_false = pure.clone().with_parameter(plain(
            "value-quantity",
            SearchParamType::Reference,
            Some(SearchModifier::Missing),
            &["false"],
        ));
        assert!(split_missing_stages(Some(&plan), None, &absent_false, &sup).is_none());
        let unsupported = pure.clone().with_parameter(plain(
            "encounter",
            SearchParamType::Reference,
            Some(SearchModifier::Missing),
            &["true"],
        ));
        assert!(split_missing_stages(Some(&plan), None, &unsupported, &sup).is_none());

        // Other plans, a driver, or a materialized id set.
        assert!(split_missing_stages(None, None, &pure, &sup).is_none());
        let ids_plan = SearchFilterPlan::CandidateIds(vec!["a".into()]);
        assert!(split_missing_stages(Some(&ids_plan), None, &pure, &sup).is_none());
        let set: HashSet<String> = ["x".to_string()].into();
        assert!(split_missing_stages(Some(&plan), Some(&set), &pure, &sup).is_none());
    }

    #[test]
    fn missing_split_pipelines_have_the_two_shapes() {
        let q = SearchQuery::new("Observation")
            .with_parameter(missing_param("specimen"))
            .with_parameter(missing_param("specimen"));
        let with = |m| {
            backend()
                .build_resource_filter_with("t", "Observation", &q, &support(), None, None, m)
                .unwrap()
        };
        let (stamped, unstamped) = split_missing_pipelines(
            with(MissingCondition::Stamped),
            with(MissingCondition::Unstamped),
            fallback(),
        );

        // Stamped: bare match and count; equality once, no `$or`, no pending
        // marker, no lookup.
        assert_eq!(
            stamped,
            vec![
                doc! { "$match": and(vec![scope(), doc! { "missing_params": "specimen" }]) },
                doc! { "$count": "total" },
            ]
        );
        let text = format!("{stamped:?}");
        assert!(!text.contains("$or") && !text.contains("search_rows_pending"));
        assert!(!text.contains("$lookup"));

        // Unstamped: absence and no pending marker, the plan's stages
        // unchanged, then the count.
        let mut expected = vec![doc! { "$match": and(vec![scope(), doc! {
            "missing_params": { "$exists": false },
            "search_rows_pending": { "$exists": false },
        }]) }];
        expected.extend(fallback());
        expected.push(doc! { "$count": "total" });
        assert_eq!(unstamped, expected);
    }

    /// The population the split totals watch is the unstamped side's filter
    /// with exactly its unstamped conjunct replaced by `missing_params: null`:
    /// scope, `_id` and `_lastUpdated` kept, no pending marker, no `$or`, no
    /// lookup. A filter without that conjunct (or with two) has none.
    #[test]
    fn unstamped_population_is_the_unstamped_filter_without_the_marker() {
        let q = SearchQuery::new("Observation")
            .with_parameter(missing_param("specimen"))
            .with_parameter(missing_param("value-quantity"))
            .with_parameter(plain(
                "_lastUpdated",
                SearchParamType::Date,
                None,
                &["lt2020"],
            ))
            .with_parameter(plain(
                "_id",
                SearchParamType::Token,
                Some(SearchModifier::Not),
                &["a"],
            ));
        let with = |m| {
            backend()
                .build_resource_filter_with("t", "Observation", &q, &support(), None, None, m)
                .unwrap()
        };
        let unstamped = with(MissingCondition::Unstamped);
        let mut conditions = unstamped.get_array("$and").unwrap().clone();
        assert_eq!(
            conditions[1],
            Bson::Document(doc! {
                "missing_params": { "$exists": false },
                "search_rows_pending": { "$exists": false },
            })
        );
        conditions[1] = Bson::Document(doc! { "missing_params": Bson::Null });
        assert!(conditions.len() >= 4, "{conditions:?}");
        assert_eq!(
            unstamped_population_pipeline(&unstamped),
            Some(vec![
                doc! { "$match": { "$and": conditions } },
                doc! { "$count": "total" },
            ])
        );
        let text = format!("{:?}", unstamped_population_pipeline(&unstamped));
        assert!(!text.contains("search_rows_pending") && !text.contains("$lookup"));
        assert!(!text.contains("$or"));

        assert_eq!(
            unstamped_population_pipeline(&with(MissingCondition::Stamped)),
            None
        );
        assert_eq!(
            unstamped_population_pipeline(&with(MissingCondition::Either)),
            None
        );
        let mut doubled = unstamped.clone();
        let extra = doubled.get_array("$and").unwrap()[1].clone();
        doubled.get_array_mut("$and").unwrap().push(extra);
        assert_eq!(unstamped_population_pipeline(&doubled), None);
    }

    /// Stage 2: the gate accepts a metadata `:missing=true` with `:not`, a
    /// supported `:missing=false` and an unsupported `:missing=true`, reads
    /// each criterion's filter from the planner's own stages in query order,
    /// and fails closed on any other parameter or any stage it does not
    /// recognise.
    #[test]
    fn missing_checks_gate_parses_only_the_planner_stages() {
        use search_plan::{RowCheck, criterion_lookup_stages};
        let sup = support();
        let tok = SearchParamType::Token;
        let reference = SearchParamType::Reference;
        let not_code = plain("code", tok, Some(SearchModifier::Not), &["c1"]);
        let present = plain(
            "value-quantity",
            reference,
            Some(SearchModifier::Missing),
            &["false"],
        );
        let unsupported = plain(
            "encounter",
            reference,
            Some(SearchModifier::Missing),
            &["true"],
        );
        let not_filter = doc! { "param_name": "code", "value_token_code": "c1" };
        let present_filter = doc! { "param_name": "value-quantity" };
        let unsupported_filter = doc! { "param_name": "encounter" };
        let query = SearchQuery::new("Observation")
            .with_parameter(missing_param("specimen"))
            .with_parameter(not_code.clone())
            .with_parameter(plain(
                "_lastUpdated",
                SearchParamType::Date,
                None,
                &["ge2019"],
            ))
            .with_parameter(present.clone())
            .with_parameter(unsupported.clone());
        let mut stages = fallback();
        stages.extend(criterion_lookup_stages(not_filter.clone(), true));
        stages.extend(criterion_lookup_stages(present_filter.clone(), false));
        stages.extend(criterion_lookup_stages(unsupported_filter.clone(), true));
        let parsed = split_missing_checks(Some(&lookups(stages.clone())), None, &query, &sup)
            .expect("mixed total accepted");
        assert_eq!(
            parsed.checks,
            vec![
                (not_filter.clone(), RowCheck::Exclude),
                (present_filter.clone(), RowCheck::Require),
                (unsupported_filter.clone(), RowCheck::Exclude),
            ]
        );
        assert_eq!(parsed.stages, stages);
        let accepted = |query: &SearchQuery, stages: Vec<Document>| {
            split_missing_checks(Some(&lookups(stages)), None, query, &sup).is_some()
        };
        let mixed = |param: SearchParameter| {
            SearchQuery::new("Observation")
                .with_parameter(missing_param("specimen"))
                .with_parameter(param)
        };
        let with = |filter: &Document, exclude: bool| {
            let mut stages = fallback();
            stages.extend(criterion_lookup_stages(filter.clone(), exclude));
            stages
        };
        assert!(accepted(&mixed(not_code.clone()), with(&not_filter, true)));

        // Pure Stage 1 shape, and criteria without a metadata `:missing=true`.
        let pure = SearchQuery::new("Observation").with_parameter(missing_param("specimen"));
        assert!(!accepted(&pure, fallback()));
        let only_not = SearchQuery::new("Observation").with_parameter(not_code.clone());
        assert!(!accepted(
            &only_not,
            criterion_lookup_stages(not_filter.clone(), true)
        ));
        // Other parameters keep the single aggregation.
        let positive = plain("code", tok, None, &["c1"]);
        assert!(!accepted(&mixed(positive), with(&not_filter, false)));
        let mut composite = plain(
            "code-value-quantity",
            SearchParamType::Composite,
            Some(SearchModifier::Missing),
            &["true"],
        );
        assert!(!accepted(
            &mixed(composite.clone()),
            with(&not_filter, true)
        ));
        composite.modifier = Some(SearchModifier::Not);
        assert!(!accepted(&mixed(composite), with(&not_filter, true)));
        let mut chained = not_code.clone();
        chained.chain = vec![crate::types::ChainedParameter {
            reference_param: "subject".into(),
            target_type: None,
            target_param: "name".into(),
            has: None,
        }];
        assert!(!accepted(&mixed(chained), with(&not_filter, true)));
        let tag = plain("_tag", tok, Some(SearchModifier::Not), &["c1"]);
        assert!(!accepted(&mixed(tag), with(&not_filter, true)));
        let two_values = plain(
            "value-quantity",
            reference,
            Some(SearchModifier::Missing),
            &["false", "true"],
        );
        assert!(!accepted(&mixed(two_values), with(&present_filter, false)));
        let mut versioned = mixed(not_code.clone());
        versioned.fhir_version = Some(helios_fhir::FhirVersion::default());
        assert!(!accepted(&versioned, with(&not_filter, true)));
        // A driver, a materialized id set.
        let driven = SearchFilterPlan::ResourceLookups {
            index_filter: Some(not_filter.clone().into()),
            stages: with(&not_filter, true),
        };
        assert!(
            split_missing_checks(Some(&driven), None, &mixed(not_code.clone()), &sup).is_none()
        );
        let set: HashSet<String> = ["x".to_string()].into();
        assert!(
            split_missing_checks(
                Some(&lookups(with(&not_filter, true))),
                Some(&set),
                &mixed(not_code.clone()),
                &sup
            )
            .is_none()
        );
        // Stages that are not exactly the planner's, in query order.
        assert!(!accepted(
            &mixed(not_code.clone()),
            with(&not_filter, false)
        ));
        assert!(!accepted(&mixed(not_code.clone()), fallback()));
        let mut reordered = criterion_lookup_stages(not_filter.clone(), true);
        reordered.extend(fallback());
        assert!(!accepted(&mixed(not_code.clone()), reordered));
        let mut extra = with(&not_filter, true);
        extra[3]
            .get_document_mut("$lookup")
            .unwrap()
            .insert("localField", "id");
        assert!(!accepted(&mixed(not_code.clone()), extra));
        let mut doubled = with(&not_filter, true);
        doubled.extend(criterion_lookup_stages(not_filter.clone(), true));
        assert!(!accepted(&mixed(not_code), doubled));
    }

    /// Both counts carry the hint, and it is the missing-params index.
    #[test]
    fn missing_split_hint_is_the_missing_params_index() {
        assert!(matches!(
            missing_split_hint(),
            Hint::Name(name) if name == "idx_resources_missing_params"
        ));
    }

    /// The split counts read only from the primary: no read preference or
    /// `primary` splits; every other mode (with or without options) and a
    /// predicate keep the single command.
    #[test]
    fn split_counts_read_only_from_the_primary() {
        use mongodb::options::ReadPreferenceOptions;
        let options = || {
            Some(
                ReadPreferenceOptions::builder()
                    .max_staleness(std::time::Duration::from_secs(90))
                    .build(),
            )
        };
        let read = |preference| Some(SelectionCriteria::ReadPreference(preference));
        assert!(reads_from_primary(None));
        assert!(reads_from_primary(read(ReadPreference::Primary).as_ref()));
        for (label, criteria) in [
            (
                "primaryPreferred",
                read(ReadPreference::PrimaryPreferred { options: None }),
            ),
            (
                "primaryPreferred+options",
                read(ReadPreference::PrimaryPreferred { options: options() }),
            ),
            (
                "secondary",
                read(ReadPreference::Secondary { options: None }),
            ),
            (
                "secondary+options",
                read(ReadPreference::Secondary { options: options() }),
            ),
            (
                "secondaryPreferred",
                read(ReadPreference::SecondaryPreferred { options: None }),
            ),
            (
                "secondaryPreferred+options",
                read(ReadPreference::SecondaryPreferred { options: options() }),
            ),
            ("nearest", read(ReadPreference::Nearest { options: None })),
            (
                "nearest+options",
                read(ReadPreference::Nearest { options: options() }),
            ),
            (
                "predicate",
                Some(SelectionCriteria::Predicate(std::sync::Arc::new(|_| true))),
            ),
        ] {
            assert!(!reads_from_primary(criteria.as_ref()), "{label}");
        }
    }
}

/// #2601: `resource_level_ids` hints `idx_resources_live_id` only for a filter
/// that is the scope and the chosen ids. With another resource-level
/// predicate the hinted read fetched every candidate document to test it
/// (`code=X&_lastUpdated=gt..&_sort=-date`: 0 to 119,746 documents), where
/// the planner answers from another index. Pinned on the filters
/// `build_resource_filter` builds, without a live MongoDB.
#[cfg(test)]
mod resource_level_ids_hint_tests {
    use super::*;
    use crate::backends::mongodb::MongoBackendConfig;

    fn param(
        name: &str,
        param_type: SearchParamType,
        modifier: Option<SearchModifier>,
        value: &str,
    ) -> SearchParameter {
        SearchParameter {
            name: name.to_string(),
            param_type,
            modifier,
            values: vec![SearchValue::parse(value)],
            chain: vec![],
            components: vec![],
        }
    }

    fn code() -> SearchParameter {
        param("code", SearchParamType::Token, None, "8867-4")
    }

    fn value_concept_missing(value: &str) -> SearchParameter {
        param(
            "value-concept",
            SearchParamType::Token,
            Some(SearchModifier::Missing),
            value,
        )
    }

    /// The hint for `query`, with the ids `ids` to check.
    fn hint(query: &SearchQuery, ids: Option<&HashSet<String>>) -> Option<Hint> {
        let missing_support = MissingSupport {
            indexed: HashSet::from([("value-concept".to_string(), SearchParamType::Token)]),
        };
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        let filter = backend
            .build_resource_filter("t", "Observation", query, &missing_support, ids, None)
            .expect("filter should build");
        resource_level_ids_hint(&filter, ids)
    }

    #[test]
    fn scope_and_ids_take_the_liveness_index() {
        let ids = HashSet::from(["a".to_string(), "b".to_string()]);
        let none = HashSet::new();
        for (label, query) in [
            ("no parameters", SearchQuery::new("Observation")),
            // Search-index parameters add nothing to the resources filter.
            (
                "search-index parameter",
                SearchQuery::new("Observation").with_parameter(code()),
            ),
            // `:missing=false` is answered from the search index too.
            (
                ":missing=false",
                SearchQuery::new("Observation").with_parameter(value_concept_missing("false")),
            ),
        ] {
            assert_eq!(hint(&query, Some(&ids)), liveness_hint(), "{label}");
            assert_eq!(
                hint(&query, Some(&none)),
                liveness_hint(),
                "{label}, no ids"
            );
        }
    }

    #[test]
    fn another_resource_level_predicate_leaves_the_index_to_mongodb() {
        let ids = HashSet::from(["a".to_string(), "b".to_string()]);
        let with = |extra: SearchParameter| {
            SearchQuery::new("Observation")
                .with_parameter(code())
                .with_parameter(extra)
        };
        for (label, query) in [
            (
                "_lastUpdated",
                with(param(
                    "_lastUpdated",
                    SearchParamType::Date,
                    None,
                    "gt2026-11-25",
                )),
            ),
            (
                "_lastUpdated range",
                with(param(
                    "_lastUpdated",
                    SearchParamType::Date,
                    None,
                    "ge2026-11-20",
                ))
                .with_parameter(param(
                    "_lastUpdated",
                    SearchParamType::Date,
                    None,
                    "lt2026-11-25",
                )),
            ),
            ("_id", with(param("_id", SearchParamType::Token, None, "a"))),
            (
                "_id:missing",
                with(param(
                    "_id",
                    SearchParamType::Token,
                    Some(SearchModifier::Missing),
                    "false",
                )),
            ),
            (
                "stored version",
                SearchQuery::new("Observation")
                    .with_parameter(code())
                    .with_fhir_version(FhirVersion::R4),
            ),
            (":missing=true", with(value_concept_missing("true"))),
        ] {
            assert_eq!(hint(&query, Some(&ids)), None, "{label}");
        }
    }

    /// Without ids there is nothing to check: no hint, although scope and
    /// one `_lastUpdated` condition are also a two-clause `$and`.
    #[test]
    fn no_ids_take_no_hint() {
        for query in [
            SearchQuery::new("Observation"),
            SearchQuery::new("Observation").with_parameter(param(
                "_lastUpdated",
                SearchParamType::Date,
                None,
                "gt2026-11-25",
            )),
        ] {
            assert_eq!(hint(&query, None), None, "{query:?}");
        }
    }
}
