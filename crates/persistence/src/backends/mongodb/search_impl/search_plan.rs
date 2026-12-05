//! MongoDB search planning: bounded index batches and resource existence checks.
//!
//! FHIR filter translation stays in `search_impl`. Plans preserve each predicate
//! occurrence. Pages and exact totals validate live resources; estimates count
//! indexed matches without live-resource validation.

use super::super::probe_cache::{OffsetPageDecision, ProbeCache, ProbeEstimate, ProbeKey};
use super::super::search_deadline::{self, SearchCommand};
#[cfg(test)]
use super::super::search_index_catalog::{SEARCH_DATE_END_INDEX, SEARCH_DATE_RANGE_INDEX};
use super::collect_documents;
use super::search_access::{
    CandidateSource, CompositeMembership, IndexAccess, PredicateAccess, aggregate_membership,
    discovery_hint_rejected, liveness_hint, matching_index_ids, membership_pipeline,
    with_hint_fallback,
};

use super::{
    DEFAULT_PAGE_SIZE, MongoBackend, SEARCH_COMPOSITE_INDEX, internal_error,
    missing_presence_filter,
};
use crate::error::{QueryErrorExt, StorageResult};
use crate::types::{
    CompartmentMembership, SearchModifier, SearchParamType, SearchParameter, SearchPrefix,
    SearchQuery,
};
use futures::{StreamExt, TryStreamExt, stream::FuturesUnordered};
use mongodb::{
    bson::{Bson, Document, doc},
    options::Hint,
};
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    num::NonZeroUsize,
    task::Poll,
    time::Duration,
};

// Limits bound candidate memory and BSON command size, not returned page size.
const MAX_CANDIDATE_ROWS: u64 = 10_000;
// Pages stop early; counts consume every candidate and amortize round trips.
const PAGE_CANDIDATE_BATCH_ROWS: usize = 256;
const COUNT_CANDIDATE_BATCH_ROWS: usize = 4096;
// Sparse resource-order pages may check this many candidates, including the
// first sample, before trying the capped ID set. Batches remain at most 4096
// rows; this bounds ordered work before trying the ID set. The continuation
// stops sooner once the observed match rate projects the page past this
// budget. If that set is too large, the original ordered scan still resumes.
const RESOURCE_PAGE_SCAN_BUDGET: usize = 100_000;
// Exact counts need no ordering. Overlap two bounded validations without
// creating a task per batch or retaining the complete candidate set.
const COUNT_BATCH_CONCURRENCY: NonZeroUsize = NonZeroUsize::new(2).unwrap();
// A mixed `:missing` total (#2233) runs one command at a time: its id stream
// read, each membership check and the unstamped count never overlap, so it
// holds at most one pooled connection, as the single aggregation it replaces.
const MISSING_CHECK_CONCURRENCY: NonZeroUsize = NonZeroUsize::MIN;
// Deep offsets must not grow the global top-k buffer without bound. They keep
// the streaming page path plus a separate exact count.
const MAX_COMBINED_PAGE_IDS: usize = 10_000;

pub(super) fn combined_page_fits(offset: u32, limit: usize) -> bool {
    (offset as usize)
        .checked_add(limit)
        .is_some_and(|rows| rows <= MAX_COMBINED_PAGE_IDS)
}

fn retained_page_size(offset: u32, limit: usize) -> StorageResult<usize> {
    (offset as usize)
        .checked_add(limit)
        .ok_or_else(|| internal_error("Combined page offset exceeds memory bounds".to_owned()))
}

/// The hint of a candidate count or page whose resource-level filter is
/// `resource_filter`: the liveness index (#2601) only when it is the scope.
/// With any other predicate (`_lastUpdated`, `_id`, a stored version,
/// `missing_params`) the hinted read fetches every candidate document, so
/// MongoDB picks the index, as for `resource_level_ids`.
fn candidate_count_hint(resource_filter: &Document) -> Option<Hint> {
    resource_filter
        .keys()
        .all(|key| matches!(key.as_str(), "tenant_id" | "resource_type" | "is_deleted"))
        .then(liveness_hint)
        .flatten()
}

fn retained_page_limit(offset: u32, limit: usize) -> StorageResult<i64> {
    i64::try_from(retained_page_size(offset, limit)?)
        .map_err(|_| internal_error("Search page limit exceeds BSON range".to_owned()))
}

pub(super) fn parse_total(document: &Document, field: &str) -> StorageResult<u64> {
    document
        .get_i64(field)
        .or_else(|_| document.get_i32(field).map(i64::from))
        .ok()
        .and_then(|total| u64::try_from(total).ok())
        .ok_or_else(|| internal_error(format!("Invalid search total in {field}")))
}

fn facet_total(document: &Document) -> StorageResult<u64> {
    let total = document
        .get_array("total")
        .map_err(|_| internal_error("Missing candidate total".to_owned()))?;
    match total.as_slice() {
        [] => Ok(0),
        [Bson::Document(total)] => parse_total(total, "n"),
        _ => Err(internal_error("Invalid candidate total".to_owned())),
    }
}

#[derive(Default)]
struct IdBounds<'a> {
    lower: Option<&'a str>,
    upper: Option<&'a str>,
}

impl<'a> IdBounds<'a> {
    fn from_boundary(boundary: Option<&'a Document>) -> StorageResult<Self> {
        let Some(boundary) = boundary else {
            return Ok(Self::default());
        };
        let comparisons = boundary
            .get_document("id")
            .map_err(|_| internal_error("Invalid combined ID boundary".to_owned()))?;
        Ok(Self {
            lower: comparisons.get_str("$gt").ok(),
            upper: comparisons.get_str("$lt").ok(),
        })
    }

    fn contains(&self, id: &str) -> bool {
        self.lower.is_none_or(|bound| id > bound) && self.upper.is_none_or(|bound| id < bound)
    }
}

const MAX_CANDIDATE_BYTES: usize = 8 * 1024 * 1024;
// A complete candidate sample with at most this many live matches (1 in 16) selects
// bounded offset execution. Starting value; retune from the 8M/10M results.
const SPARSE_SAMPLE_MAX_LIVE: u64 = 16;
// Cardinality discovery is optional planning work, not part of matching. Bound
// server execution per probe; maxTimeMS does not include all network latency.
pub(crate) const DEFAULT_PROBE_TIMEOUT_MS: u64 = 10;
// Full counts serve a search that reads at least a cap of rows per batch, so
// the refinement may spend this many probe budgets in total.
const CAPPED_TIE_BREAK_BUDGETS: u32 = 50;
// Marks a full count in a request's probe observations; probes carry a limit.
const FULL_COUNT: u64 = 0;
const SELECTIVE_SEARCH_ROW_LIMIT: u64 = 64;

/// Index access for an unbounded predicate. End comparisons benefit most from
/// driving the outer aggregation: a hint cannot be applied inside `$unionWith`.
///
/// For a composite parameter, `filter` is a discovery superset only: it
/// matches the rows of one component per comma value, so it finds every
/// candidate but proves nothing about the other components. `composite` then
/// carries the real membership, which pairs the components by group, and every
/// membership check uses it instead of `filter`.
#[derive(Clone)]
pub(super) struct IndexPredicate {
    filter: Document,
    access: PredicateAccess,
    probe_key: Option<ProbeKey>,
    ordered_page_ready: bool,
    composite: Option<std::sync::Arc<CompositeMembership>>,
}

impl From<Document> for IndexPredicate {
    fn from(filter: Document) -> Self {
        Self {
            filter,
            access: PredicateAccess::default(),
            probe_key: None,
            ordered_page_ready: false,
            composite: None,
        }
    }
}

impl IndexPredicate {
    #[cfg(test)]
    fn new(filter: Document, parameter: &SearchParameter, indexes_ready: bool) -> Self {
        Self::new_with_date_end(filter, parameter, indexes_ready, false)
    }

    fn new_with_date_end(
        filter: Document,
        parameter: &SearchParameter,
        indexes_ready: bool,
        date_end_ready: bool,
    ) -> Self {
        let access =
            PredicateAccess::new_with_date_end(&filter, parameter, indexes_ready, date_end_ready);
        Self {
            filter,
            access,
            probe_key: None,
            ordered_page_ready: indexes_ready,
            composite: None,
        }
    }

    fn hint(&self) -> Option<Hint> {
        self.access.discovery_hint()
    }

    /// `filter` bounded by a cursor frontier. A date predicate left unhinted
    /// over a root `$or` keeps that `$or` at the root, with the frontier in
    /// every arm, so MongoDB still plans each arm separately (#2601).
    fn bounded_filter(&self, boundary: Document) -> Document {
        if self.access.discovery == IndexAccess::DateEndRange
            && self.hint().is_none()
            && let Ok(arms) = self.filter.get_array("$or")
        {
            let mut bounded = self.filter.clone();
            bounded.insert(
                "$or",
                arms.iter()
                    .map(|arm| Bson::Document(doc! { "$and": [arm.clone(), boundary.clone()] }))
                    .collect::<Vec<_>>(),
            );
            return bounded;
        }
        doc! { "$and": [self.filter.clone(), boundary] }
    }

    /// Whether `filter` finds candidates only: membership pairs the
    /// components of a composite, so a row found through `filter` has proven
    /// one component and must still be checked.
    fn pairs_components(&self) -> bool {
        self.composite.is_some()
    }
}

/// Per comma value of a composite parameter: the predicates that can discover
/// candidates, and every component's filter for the pair check.
type CompositeArms = (Vec<Vec<IndexPredicate>>, Vec<Vec<Document>>);

pub(super) struct SearchPipeline {
    pub(super) collection: &'static str,
    pub(super) stages: Vec<Document>,
    pub(super) hint: Option<Hint>,
}

/// Page retrieval can stop early; an exact count must consume all matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SearchFilterPurpose {
    Page,
    Count,
}

/// Observations last for one request, including an inconclusive optional probe.
/// They select execution order only; matching always rereads the candidates.
#[derive(Default)]
pub(super) struct ProbeFacts {
    counts: HashMap<Vec<u8>, Option<u64>>,
    pub(super) requests: u32,
    pub(super) reuses: u32,
}

impl ProbeFacts {
    /// `None` means the probe is not reusable within this request. A probe
    /// without a `probe_timeout` runs untimed.
    fn key(
        db: &mongodb::Database,
        filter: &Document,
        hint: Option<Hint>,
        limit: u64,
        probe_timeout: Option<Duration>,
    ) -> Option<Vec<u8>> {
        let hint = match hint {
            Some(Hint::Name(name)) => Bson::String(name),
            _ => Bson::Null,
        };
        let timeout_ms = match probe_timeout {
            Some(timeout) => Bson::Int64(timeout.as_millis() as i64),
            None => Bson::Null,
        };
        mongodb::bson::to_vec(&doc! {
            "database": db.name(), "filter": filter.clone(),
            "hint": hint, "limit": limit as i64, "timeout_ms": timeout_ms,
        })
        .ok()
    }

    /// Remember an observation independently of whether it required a probe.
    fn remember(&mut self, key: Vec<u8>, count: Option<u64>) {
        self.counts.insert(key, count);
    }

    fn reuse(&mut self, key: &[u8]) -> Option<Option<u64>> {
        let count = self.peek(key);
        if count.is_some() {
            self.reuses += 1;
        }
        count
    }

    pub(super) fn peek(&self, key: &[u8]) -> Option<Option<u64>> {
        self.counts.get(key).copied()
    }

    pub(super) fn record(&self) {
        tracing::Span::current().record("probe_requests", self.requests);
        tracing::Span::current().record("probe_reuses", self.reuses);
        tracing::debug!(target: "helios_mongodb_plan", probe_requests = self.requests,
            probe_reuses = self.reuses, "Completed request planning probes");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PageTotalExecution {
    Separate,
    Accurate,
    Estimated,
    EstimateOnly,
}

#[derive(Clone, Copy)]
pub(super) struct ExecutionFacts {
    pub(super) index_estimate_eligible: bool,
    pub(super) adaptive_offset_enabled: bool,
}

impl ExecutionFacts {
    pub(super) fn count_selection(&self) -> BatchSelection {
        if self.index_estimate_eligible {
            BatchSelection::EstimatedCount
        } else {
            BatchSelection::Count
        }
    }
}

pub(super) struct ExecutionPlan {
    pub(super) page_total: PageTotalExecution,
    pub(super) filter_purpose: SearchFilterPurpose,
    pub(super) page_policy: NoTotalPagePolicy,
}

/// Central query routing. Runtime probes may change the driver or trigger the
/// existing ordered/adaptive fallbacks, but never change total semantics.
pub(super) fn plan_execution(query: &SearchQuery, facts: ExecutionFacts) -> ExecutionPlan {
    use crate::types::{SummaryMode, TotalMode};
    let offset = if query.cursor.is_none() {
        query.offset.unwrap_or(0)
    } else {
        0
    };
    let fits = combined_page_fits(
        offset,
        query.count.unwrap_or(DEFAULT_PAGE_SIZE).max(1) as usize + 1,
    ) && matches!(query.sort.as_slice(), [sort] if sort.parameter == "_id");
    let page_total = if facts.index_estimate_eligible
        && query.summary == Some(SummaryMode::Count)
        && query.includes.is_empty()
    {
        PageTotalExecution::EstimateOnly
    } else if query.total == Some(TotalMode::Accurate) && fits {
        PageTotalExecution::Accurate
    } else if facts.index_estimate_eligible && query.parameters.len() > 1 && fits {
        PageTotalExecution::Estimated
    } else {
        PageTotalExecution::Separate
    };
    let filter_purpose = match page_total {
        PageTotalExecution::Separate => SearchFilterPurpose::Page,
        _ => SearchFilterPurpose::Count,
    };
    let indexed_predicates = query
        .parameters
        .iter()
        .filter(|param| !matches!(param.name.as_str(), "_id" | "_lastUpdated"))
        .count();
    let page_policy = if facts.adaptive_offset_enabled {
        NoTotalPagePolicy::for_query(query, filter_purpose, indexed_predicates)
    } else {
        NoTotalPagePolicy::Streaming
    };
    ExecutionPlan {
        page_total,
        filter_purpose,
        page_policy,
    }
}

impl ExecutionPlan {
    pub(super) fn combines_total(&self) -> bool {
        matches!(
            self.page_total,
            PageTotalExecution::Accurate | PageTotalExecution::Estimated
        )
    }

    pub(super) fn page_selection(
        &self,
        direction: i32,
        offset: u32,
        limit: usize,
        boundary: Option<Document>,
    ) -> BatchSelection {
        match self.page_total {
            PageTotalExecution::Accurate => BatchSelection::PageAndCount {
                direction,
                offset,
                limit,
                boundary,
            },
            PageTotalExecution::Estimated => BatchSelection::EstimatedPageAndCount {
                direction,
                offset,
                limit,
                boundary,
            },
            _ => BatchSelection::Page {
                direction,
                offset,
                limit,
            },
        }
    }

    pub(super) fn record(&self) {
        let total_plan = match self.page_total {
            PageTotalExecution::Separate => "separate",
            PageTotalExecution::Accurate => "accurate",
            PageTotalExecution::Estimated => "estimated",
            PageTotalExecution::EstimateOnly => "estimate_only",
        };
        tracing::Span::current().record("total_plan", total_plan);
        tracing::debug!(target: "helios_mongodb_plan", total_plan,
            page_policy = ?self.page_policy, "Selected search execution plan");
    }
}

pub(super) fn record_total_strategy(strategy: &'static str) {
    tracing::Span::current().record("total_strategy", strategy);
    tracing::debug!(target: "helios_mongodb_plan", total_strategy = strategy, "Executed total strategy");
}

/// Reports which filter plan a page or a separate total selected.
pub(super) fn record_filter_strategy(
    span_field: &'static str,
    plan: Option<&SearchFilterPlan>,
    purpose: SearchFilterPurpose,
) {
    let strategy = match plan {
        None => "resource_filter",
        Some(SearchFilterPlan::CandidateIds(_)) => "bounded_candidates",
        Some(SearchFilterPlan::BatchedIndex(_)) => "batched_index",
        Some(SearchFilterPlan::ResourceBatches(_)) => "resource_batches",
        Some(SearchFilterPlan::IndexIntersection(_)) => "index_intersection",
        Some(SearchFilterPlan::ResourceLookups { .. }) => "resource_lookups",
    };
    tracing::Span::current().record(span_field, strategy);
    tracing::debug!(target: "helios_mongodb_plan", span_field, filter_strategy = strategy, ?purpose,
        "Selected filter execution plan");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NoTotalPagePolicy {
    Streaming,
    SampleSelectivity,
}

#[derive(Clone, Copy)]
struct PageSample {
    candidates: usize,
    live_matches: u64,
}

impl NoTotalPagePolicy {
    fn for_query(
        query: &SearchQuery,
        purpose: SearchFilterPurpose,
        indexed_predicates: usize,
    ) -> Self {
        let offset = query.offset.unwrap_or(0);
        let Some(limit) = (query.count.unwrap_or(DEFAULT_PAGE_SIZE).max(1) as usize).checked_add(1)
        else {
            return Self::Streaming;
        };
        if matches!(purpose, SearchFilterPurpose::Page)
            && indexed_predicates > 1
            && !query.wants_total()
            && query.cursor.is_none()
            && offset > PAGE_CANDIDATE_BATCH_ROWS as u32
            && combined_page_fits(offset, limit)
            && matches!(query.sort.as_slice(), [sort] if sort.parameter == "_id")
        {
            Self::SampleSelectivity
        } else {
            Self::Streaming
        }
    }

    fn use_bounded(self, sample: Option<PageSample>) -> bool {
        let Some(sample) = sample else {
            return false;
        };
        self == Self::SampleSelectivity
            && sample.candidates == PAGE_CANDIDATE_BATCH_ROWS
            && sample.live_matches <= SPARSE_SAMPLE_MAX_LIVE
    }
}

/// A shared matching strategy for pages and exact counts.
/// Positive counts and ID pages stream bounded index batches. Timestamp pages
/// retain their database sort; existence checks preserve absent complements.
pub(super) enum SearchFilterPlan {
    /// Bounded index matches, still validated against live resources.
    CandidateIds(Vec<String>),
    /// Stream one index predicate and intersect bounded batches with the others.
    BatchedIndex(BatchedIndexPlan),
    /// Read an existing resource index in page order and test bounded ID batches.
    ResourceBatches(ResourceBatchPlan),
    /// Intersect positive predicates and live resource IDs before fetching a page.
    IndexIntersection(Vec<IndexPredicate>),
    /// Fetch candidates from one index, or from resources for complement filters.
    ResourceLookups {
        index_filter: Option<IndexPredicate>,
        stages: Vec<Document>,
    },
}

impl SearchFilterPlan {
    /// Whether the plan's cost follows the size of the resource type rather
    /// than the number of matches; see `plan_or_matching_ids`.
    pub(super) fn scans_type(&self) -> bool {
        matches!(
            self,
            Self::IndexIntersection(_) | Self::ResourceLookups { .. }
        )
    }

    pub(super) fn pipeline(
        self,
        resource_filter: Document,
        sort: Option<Document>,
        index_cursor_filter: Option<Document>,
    ) -> StorageResult<SearchPipeline> {
        let missing_hint = super::missing_metadata_hint(&resource_filter);
        let bounded_missing_page =
            missing_hint.is_some() && sort.is_some() && matches!(&self, Self::CandidateIds(_));
        let id_ordered = sort
            .as_ref()
            .is_some_and(|sort| sort.len() == 1 && sort.contains_key("id"));
        let (collection, stages, mut hint) =
            self.pipeline_parts(resource_filter, sort, index_cursor_filter)?;
        if hint.is_none() && collection == MongoBackend::RESOURCES_COLLECTION {
            if id_ordered || bounded_missing_page {
                // Seek known IDs before a bounded sort; broad metadata scans
                // retain their timestamp index order.
                hint = Some(Hint::Name(
                    super::super::schema::RESOURCES_IDENTITY_INDEX.to_owned(),
                ));
            } else {
                hint = missing_hint;
            }
        }
        Ok(SearchPipeline {
            collection,
            stages,
            hint,
        })
    }

    fn pipeline_parts(
        self,
        resource_filter: Document,
        sort: Option<Document>,
        index_cursor_filter: Option<Document>,
    ) -> StorageResult<(&'static str, Vec<Document>, Option<Hint>)> {
        let (index_filter, stages) = match self {
            Self::BatchedIndex(_) | Self::ResourceBatches(_) => {
                return Err(internal_error(
                    "Batched search requires streaming execution".to_owned(),
                ));
            }
            Self::CandidateIds(ids) => {
                let mut pipeline = vec![doc! { "$match": { "$and": [
                    resource_filter, { "id": { "$in": ids } },
                ] } }];
                if let Some(sort) = sort {
                    pipeline.push(doc! { "$sort": sort });
                }
                return Ok((MongoBackend::RESOURCES_COLLECTION, pipeline, None));
            }
            Self::IndexIntersection(filters) => {
                return Ok(Self::intersection_pipeline(filters, resource_filter, sort));
            }
            Self::ResourceLookups {
                index_filter,
                stages,
            } => (index_filter, stages),
        };
        let hint = index_filter.as_ref().and_then(IndexPredicate::hint);
        let (collection, mut pipeline) = if let Some(predicate) = index_filter {
            // Reject IDs outside the page before sorting and fetching resources.
            // In particular, previous-page scans must not look up every ID on
            // the far side of the cursor before reaching the requested page.
            // `bounded_filter` keeps an unhinted date `$or` at the root so
            // each arm is still planned separately.
            let filter = match index_cursor_filter {
                Some(boundary) => predicate.bounded_filter(boundary),
                None => predicate.filter,
            };
            let mut pipeline = vec![
                doc! { "$match": filter },
                doc! { "$group": { "_id": "$resource_id" } },
            ];
            // IDs can be ordered before loading resources. Other sort fields
            // live on resources, and therefore require sorting after the join.
            let id_sort = sort
                .as_ref()
                .filter(|sort| sort.len() == 1)
                .and_then(|sort| sort.get("id"));
            if let Some(direction) = id_sort {
                // Rename the field without reinterpreting the sort value
                // produced by build_sort_document.
                pipeline.push(doc! { "$sort": { "_id": direction.clone() } });
            }
            pipeline.extend([
                doc! { "$lookup": {
                    "from": MongoBackend::RESOURCES_COLLECTION,
                    "let": { "candidate_id": "$_id" },
                    "pipeline": [
                        { "$match": { "$and": [
                            resource_filter,
                            { "$expr": { "$eq": ["$id", "$$candidate_id"] } },
                        ] } },
                        { "$limit": 1 },
                    ],
                    "as": "_hfs_resource",
                } },
                doc! { "$unwind": "$_hfs_resource" },
                doc! { "$replaceWith": "$_hfs_resource" },
            ]);
            if id_sort.is_none() {
                if let Some(sort) = sort {
                    pipeline.push(doc! { "$sort": sort });
                }
            }
            (MongoBackend::SEARCH_INDEX_COLLECTION, pipeline)
        } else {
            let mut pipeline = vec![doc! { "$match": resource_filter }];
            if let Some(sort) = sort {
                pipeline.push(doc! { "$sort": sort });
            }
            (MongoBackend::RESOURCES_COLLECTION, pipeline)
        };
        pipeline.extend(stages);
        Ok((collection, pipeline, hint))
    }

    fn intersection_pipeline(
        filters: Vec<IndexPredicate>,
        resource_filter: Document,
        sort: Option<Document>,
    ) -> (&'static str, Vec<Document>, Option<Hint>) {
        // A resource branch validates tenant/type, deletion state and cursor or
        // resource-local predicates without one cross-shard lookup per candidate.
        // Only IDs and the resource sort timestamp enter the grouping stage.
        let resource_position = filters.len() as i64;
        let driver = filters
            .iter()
            .enumerate()
            .filter(|(_, predicate)| predicate.access.discovery != IndexAccess::Automatic)
            .max_by_key(|(_, predicate)| predicate.access.discovery)
            .map(|(position, _)| position + 1)
            .unwrap_or(0);
        let mut branches = vec![(
            MongoBackend::RESOURCES_COLLECTION,
            vec![
                doc! { "$match": resource_filter },
                doc! { "$project": {
                    "_id": 0, "resource_id": "$id", "last_updated": 1,
                    "_hfs_predicate": { "$literal": resource_position },
                } },
            ],
            None,
        )];
        for (position, predicate) in filters.into_iter().enumerate() {
            let hint = predicate.hint();
            branches.push((
                MongoBackend::SEARCH_INDEX_COLLECTION,
                vec![
                    doc! { "$match": predicate.filter },
                    doc! { "$project": {
                        "_id": 0, "resource_id": 1,
                        "_hfs_predicate": { "$literal": position as i64 },
                    } },
                ],
                hint,
            ));
        }
        let (collection, mut pipeline, hint) = branches.remove(driver);
        for (collection, stages, _) in branches {
            pipeline.push(doc! { "$unionWith": {
                "coll": collection, "pipeline": stages,
            } });
        }
        // Tag by occurrence, not parameter name: ge/lt date bounds must both
        // match. Duplicate rows for a repeating element satisfy a predicate once.
        let required: Vec<Bson> = (0..=resource_position).map(Bson::Int64).collect();
        pipeline.extend([
            doc! { "$group": {
                "_id": "$resource_id",
                "_hfs_predicates": { "$addToSet": "$_hfs_predicate" },
                "last_updated": { "$max": "$last_updated" },
            } },
            doc! { "$match": { "_hfs_predicates": { "$all": required } } },
            doc! { "$project": { "_id": 0, "id": "$_id", "last_updated": 1 } },
        ]);
        if let Some(sort) = sort {
            pipeline.push(doc! { "$sort": sort });
        }
        (collection, pipeline, hint)
    }

    pub(super) fn fetch_page(
        tenant_id: &str,
        resource_type: &str,
        projection: Option<Document>,
    ) -> [Document; 3] {
        let mut inner = vec![doc! { "$match": {
            "tenant_id": tenant_id, "resource_type": resource_type,
            "is_deleted": false,
        } }];
        if let Some(projection) = projection {
            inner.push(doc! { "$project": projection });
        }
        [
            doc! { "$lookup": {
                "from": MongoBackend::RESOURCES_COLLECTION,
                "localField": "id", "foreignField": "id",
                "pipeline": inner,
                "as": "_hfs_resource",
            } },
            doc! { "$unwind": "$_hfs_resource" },
            doc! { "$replaceWith": "$_hfs_resource" },
        ]
    }
}

impl MongoBackend {
    pub(super) fn execution_facts(&self, query: &SearchQuery) -> ExecutionFacts {
        ExecutionFacts {
            index_estimate_eligible: self.can_estimate_index_total(query),
            adaptive_offset_enabled: self.config().adaptive_offset_paging,
        }
    }

    /// Only explicit estimates with entirely index-backed positive conditions
    /// may omit the final live-resource check. Every other query stays exact.
    pub(super) fn can_estimate_index_total(&self, query: &SearchQuery) -> bool {
        query.total == Some(crate::types::TotalMode::Estimate)
            // Index estimates cannot see the stored FHIR version (#2254).
            && query.fhir_version.is_none()
            && self.search_indexes_ready()
            && query.contained == crate::types::ContainedMode::Off
            && query.compartment.is_none()
            && query.list.is_empty()
            && query.reverse_chains.is_empty()
            && !query.parameters.is_empty()
            && !query.parameters.iter().any(crate::search::has_empty_value)
            && query
                .sort
                .iter()
                .all(|sort| matches!(sort.parameter.as_str(), "_id" | "_lastUpdated"))
            && query.parameters.iter().all(|parameter| {
                !matches!(parameter.name.as_str(), "_id" | "_lastUpdated" | "_filter")
                    && parameter.chain.is_empty()
                    && !parameter.values.is_empty()
                    && parameter
                        .values
                        .iter()
                        .all(|value| value.prefix != SearchPrefix::Ne)
                    && !matches!(
                        parameter.param_type,
                        SearchParamType::Composite | SearchParamType::Special
                    )
                    && !matches!(
                        parameter.modifier,
                        Some(SearchModifier::Missing | SearchModifier::Not | SearchModifier::NotIn)
                    )
                    && !(parameter.param_type == SearchParamType::Reference
                        && matches!(parameter.modifier, Some(SearchModifier::Identifier)))
            })
    }

    /// Capture the exact definition and index access used by this predicate.
    /// Serialization failure or oversized scope simply bypasses this cache.
    fn planning_predicate(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        parameter: &SearchParameter,
        filter: Document,
        indexes_ready: bool,
    ) -> IndexPredicate {
        let predicate = IndexPredicate::new_with_date_end(
            filter,
            parameter,
            indexes_ready,
            self.date_end_index_ready(),
        );
        self.with_probe_key(
            db,
            tenant_id,
            resource_type,
            parameter,
            predicate,
            indexes_ready,
        )
    }

    /// `predicate` with the probe-cache key of its filter and hint, as
    /// [`Self::planning_predicate`] keys it.
    fn with_probe_key(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        parameter: &SearchParameter,
        mut predicate: IndexPredicate,
        indexes_ready: bool,
    ) -> IndexPredicate {
        let registry = self.tenant_registry(tenant_id);
        let definition = registry.read().get_param(resource_type, &parameter.name);
        let definition = definition
            .as_ref()
            .map(|definition| mongodb::bson::to_bson(definition.as_ref()))
            .transpose();
        if let Ok(definition) = definition {
            let definition_scope = Bson::Document(doc! {
                "fhir_version": self.config().fhir_version.as_str(),
                "parameter": definition.unwrap_or(Bson::Null),
            });
            predicate.probe_key = ProbeKey::new(
                db.name(),
                MongoBackend::SEARCH_INDEX_COLLECTION,
                tenant_id,
                resource_type,
                &predicate.filter,
                predicate.hint().as_ref(),
                indexes_ready,
                MAX_CANDIDATE_ROWS + 1,
                &definition_scope,
            );
        }
        predicate
    }

    /// Compartment membership as a predicate whose probe is cached like a
    /// parameter's. No `SearchParameter` defines it, so the definition scope is
    /// a fixed marker; the filter itself names the compartment reference and
    /// the member parameters, which keeps one compartment's estimate apart
    /// from another's.
    fn compartment_predicate(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        compartment: &CompartmentMembership,
        indexes_ready: bool,
    ) -> IndexPredicate {
        let mut predicate = IndexPredicate::from(super::compartment_membership_filter(
            tenant_id,
            resource_type,
            compartment,
            self.references_normalized(),
        ));
        let definition_scope = Bson::Document(doc! {
            "fhir_version": self.config().fhir_version.as_str(),
            "compartment_membership": true,
        });
        predicate.probe_key = ProbeKey::new(
            db.name(),
            MongoBackend::SEARCH_INDEX_COLLECTION,
            tenant_id,
            resource_type,
            &predicate.filter,
            predicate.hint().as_ref(),
            indexes_ready,
            MAX_CANDIDATE_ROWS + 1,
            &definition_scope,
        );
        predicate
    }

    /// The discovery arms and the pair-check filters of a composite parameter,
    /// per comma-separated value. An arm is one component of the value whose
    /// filter is bounded by that component's own value; a `ne` component is
    /// bounded only by "the field exists", so it never discovers. The pair check
    /// receives every component, `ne` included. Reads no data.
    ///
    /// A value with only `ne` components has no bounded arm and fails with the
    /// message `composite_driver_probe` gives.
    fn composite_arms(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        parameter: &SearchParameter,
        indexes_ready: bool,
    ) -> StorageResult<CompositeArms> {
        let per_value = self.composite_component_filters(tenant_id, resource_type, parameter)?;
        let mut arms = Vec::with_capacity(per_value.len());
        let mut membership = Vec::with_capacity(per_value.len());
        for components in per_value {
            if components.iter().all(|component| component.negated) {
                return Err(super::all_ne_composite_error(&parameter.name));
            }
            arms.push(
                components
                    .iter()
                    .filter(|component| !component.negated)
                    .map(|component| {
                        self.planning_predicate(
                            db,
                            tenant_id,
                            resource_type,
                            parameter,
                            component.filter.clone(),
                            indexes_ready,
                        )
                    })
                    .collect(),
            );
            membership.push(
                components
                    .into_iter()
                    .map(|component| component.filter)
                    .collect(),
            );
        }
        Ok((arms, membership))
    }

    /// A token+quantity composite with one value, whose token is an equality
    /// on a code, as a plain predicate over the quantity rows' `tuple_code`
    /// (`idx_search_composite_tuple_qty_v2`): the row proves the code and the
    /// value of one group together, so the predicate is exact and needs no
    /// pair validation. Its reads hint the tuple index the flags say is built
    /// ([`PredicateAccess::composite_tuple`]); a rejected hint runs the read
    /// again unhinted and clears that flag. `None` keeps the pair-validation path: another shape
    /// (several values, a `ne` prefix, `|code`), indexes still building, no
    /// tuple index usable (neither `idx_search_composite_tuple_qty_v2` nor
    /// generation 6's `idx_search_composite_tuple_qty` present and built), or a
    /// tenant whose rows may predate `tuple_code`.
    async fn composite_tuple_predicate(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        parameter: &SearchParameter,
        indexes_ready: bool,
    ) -> StorageResult<Option<IndexPredicate>> {
        if !indexes_ready
            || parameter.modifier.is_some()
            || parameter.values.len() != 1
            || !super::super::composite_search::is_token_quantity(parameter)
        {
            return Ok(None);
        }
        let split = crate::search::composite_value::split_composite_value(
            &parameter.values[0].value,
            &parameter.components,
        )?;
        let Some(code) = split
            .first()
            .and_then(|token| super::super::composite_search::tuple_code_condition(&token.value))
        else {
            return Ok(None);
        };
        let quantity = self
            .composite_component_filters(tenant_id, resource_type, parameter)?
            .pop()
            .and_then(|components| components.into_iter().nth(1));
        let Some(quantity) = quantity else {
            return Ok(None);
        };
        // The marker read comes first: it starts the background coverage
        // check, whose own inspection is what notices a tuple index built
        // while the flags say there is none.
        if quantity.negated
            || !self
                .composite_tuple_codes_complete(tenant_id, resource_type)
                .await
            || !self.composite_tuple_search_index_usable()
        {
            return Ok(None);
        }
        // A composite quantity row is a point (a `Range` is skipped there, #2602),
        // so its upper bound equals its value; compare on the value so the tuple
        // index `(tuple_code, value_quantity_value)` serves the range.
        let mut filter = point_quantity_filter(quantity.filter);
        filter.insert(super::super::composite_search::TUPLE_CODE_FIELD, code);
        tuple_index_guard(&mut filter);
        // The hint is read once, here: every read this predicate drives
        // carries the same one, and the probe key below records it.
        let mut predicate = IndexPredicate::from(filter);
        predicate.access =
            PredicateAccess::composite_tuple(self.composite_tuple_index_flags().tuple_hint());
        predicate.ordered_page_ready = true;
        Ok(Some(self.with_probe_key(
            db,
            tenant_id,
            resource_type,
            parameter,
            predicate,
            true,
        )))
    }

    /// A composite as one predicate. Its filter discovers candidates through one
    /// component per comma value, chosen by bounded probes like the drivers of
    /// separate parameters; its membership pairs every component by group, so a
    /// candidate found through one arm is still checked against all of them.
    ///
    /// An arm whose probe does not finish under the cap loses to any that does.
    /// When every arm exceeds the cap and `widen_arms` is set (a batched plan
    /// with no other selective predicate), `widened_arm_probe` recounts them at
    /// growing limits up to the legacy collector's 100,000 rows. Otherwise, or
    /// when none of those finishes, the first component in declaration order
    /// discovers. The plans bound the work of a broad arm, but exact totals and
    /// `_id` pages read and pair-check every row of the arm they discover from.
    async fn composite_predicate(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        resource_type: &str,
        parameter: &SearchParameter,
        widen_arms: bool,
        facts: &mut ProbeFacts,
    ) -> StorageResult<IndexPredicate> {
        let indexes_ready = self.search_indexes_ready();
        let probe_timeout = self.probe_timeout();
        let (arms, values) =
            self.composite_arms(db, tenant_id, resource_type, parameter, indexes_ready)?;
        let mut discovery = Vec::with_capacity(arms.len());
        // Whether every chosen arm was counted within the candidate cap.
        let mut arms_bounded = true;
        for mut value_arms in arms {
            let position = if value_arms.len() == 1 {
                arms_bounded = false;
                0
            } else {
                let counts =
                    probe_candidates(db, &value_arms, &self.probe_cache, facts, probe_timeout)
                        .await?;
                match candidate_driver(&counts) {
                    Some(position) => position,
                    None if !widen_arms => {
                        arms_bounded = false;
                        0
                    }
                    None => {
                        arms_bounded = false;
                        widened_arm_probe(db, &value_arms, &counts, facts, probe_timeout)
                            .await?
                            .unwrap_or(0)
                    }
                }
            };
            discovery.push(value_arms.swap_remove(position).filter);
        }
        let filter = if discovery.len() == 1 {
            discovery.swap_remove(0)
        } else {
            doc! { "$or": Bson::Array(discovery.into_iter().map(Bson::Document).collect()) }
        };
        let mut predicate = self.planning_predicate(
            db,
            tenant_id,
            resource_type,
            parameter,
            filter,
            indexes_ready,
        );
        predicate.composite = Some(std::sync::Arc::new(CompositeMembership { values }));
        // An ordered `_id` page walks `idx_search_composite` in resource order
        // until it finds a full window of arm rows, so a small arm costs a walk
        // over the whole type before the page falls back anyway. Grouping arms
        // counted within the cap is already bounded; keep them on that path.
        if arms_bounded {
            predicate.ordered_page_ready = false;
        }
        Ok(predicate)
    }

    /// Select an index-driven plan for positive counts and ID pages. Timestamp
    /// pages use bounded candidates or resource-order batches. Complement pages
    /// share those batches; other complement paths retain existence checks.
    ///
    /// Composite parameters, reference `:identifier` and compartment membership
    /// are planned as predicates: a composite drives from one probed component
    /// and pair-checks every batch, a resolved identifier is a plain filter and
    /// a compartment is a plain filter that may drive. A composite runs only
    /// on the bounded plans (`CandidateIds`, `BatchedIndex`, `ResourceBatches`);
    /// where only a type-scan plan would apply, the planner returns `None` and
    /// the collector serves it. A resolved identifier and a compartment can
    /// still reach `IndexIntersection` like any plain filter, and
    /// `plan_or_matching_ids` uses that plan only when the collected id set
    /// exceeds `MAX_RESULT_ID_SET`. Complements combined with any of them,
    /// search-parameter sorts and positive `_id` seeds keep the candidate
    /// collector (`matching_resource_ids`).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn resource_filter_plan(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        query: &SearchQuery,
        missing_support: &super::MissingSupport,
        purpose: SearchFilterPurpose,
        page_policy: NoTotalPagePolicy,
        index_cursor_filter: Option<&Document>,
        facts: &mut ProbeFacts,
    ) -> StorageResult<Option<SearchFilterPlan>> {
        // A version-restricted search (#2254) keeps the candidate collector:
        // its page and count both come from one `resources` match that
        // carries the `fhir_version` predicate (`build_resource_filter`), so
        // the predicate applies before every limit. The index-driven arms
        // below page and count from the search index, which records no
        // version. Returning here also keeps such queries out of every probe
        // cache, so a filtered and an unfiltered query never share an entry.
        if query.fhir_version.is_some() {
            return Ok(None);
        }
        // Upstream's candidate executor bounds all sibling predicates to a
        // positive ID seed, including IDs resolved by chains and lists.
        if super::positive_id_seed(query).is_some() {
            return Ok(None);
        }
        if query.parameters.iter().any(crate::search::has_empty_value)
            || query
                .sort
                .iter()
                .any(|sort| !matches!(sort.parameter.as_str(), "_id" | "_lastUpdated"))
        {
            return Ok(None);
        }
        // A compartment that matches nothing is not "no compartment": planning
        // from the remaining parameters alone would answer a wider question.
        // The candidate collector answers it (an empty id set), and the plan
        // stays out of it (#2509).
        if query
            .compartment
            .as_ref()
            .is_some_and(CompartmentMembership::matches_nothing)
        {
            return Ok(None);
        }
        let compartment = query.compartment.as_ref();
        let missing_resource_filter = query
            .parameters
            .iter()
            .any(|param| missing_support.is_resource_parameter(param));
        let indexed: Vec<_> = query
            .parameters
            .iter()
            .filter(|param| !matches!(param.name.as_str(), "_id" | "_lastUpdated"))
            .collect();
        if (indexed.is_empty() && compartment.is_none())
            || indexed.iter().any(|param| {
                // Validation refuses every other composite modifier.
                param.param_type == SearchParamType::Composite
                    && !matches!(param.modifier, None | Some(SearchModifier::Missing))
            })
        {
            return Ok(None);
        }

        // Positive searches share candidate selection for pages and totals.
        // Complements retain existence checks so absent values remain eligible.
        let has_complement = missing_resource_filter
            || indexed.iter().any(|param| {
                matches!(param.modifier, Some(SearchModifier::Not))
                    || (matches!(param.modifier, Some(SearchModifier::Missing))
                        && (param.param_type == SearchParamType::Composite
                            || !missing_support.supports(param)))
            });
        // A complement needs existence checks that a pair-checked composite, a
        // resolved identifier or a compartment cannot share (#1697 keeps its
        // cap on those): the candidate collector serves such a query.
        if has_complement
            && (compartment.is_some()
                || indexed.iter().any(|param| {
                    (param.param_type == SearchParamType::Composite && param.modifier.is_none())
                        || (param.param_type == SearchParamType::Reference
                            && matches!(param.modifier, Some(SearchModifier::Identifier)))
                }))
        {
            return Ok(None);
        }
        if !has_complement {
            let probe_timeout = self.probe_timeout();
            let indexes_ready = self.search_indexes_ready();
            // The same order as `matching_resource_ids`: the legacy-row check
            // of repeated-type composites, then `:identifier` targets, then
            // the filters of each parameter in turn.
            if indexed
                .iter()
                .any(|param| param.param_type == SearchParamType::Composite)
            {
                self.preflight_legacy_composites(
                    db,
                    tenant_id,
                    &query.resource_type,
                    &query.parameters,
                    false,
                    None,
                )
                .await?;
            }
            let search_index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
            let mut identifier_filters: HashMap<usize, Document> = HashMap::new();
            for (position, param) in indexed.iter().enumerate() {
                if param.param_type == SearchParamType::Reference
                    && matches!(param.modifier, Some(SearchModifier::Identifier))
                {
                    match self
                        .resolve_reference_identifier(
                            &search_index,
                            tenant_id,
                            &query.resource_type,
                            param,
                        )
                        .await?
                    {
                        Some(filter) => identifier_filters.insert(position, filter),
                        // No target has the identifier, so nothing matches
                        // (parameters are ANDed). An empty `$in` pages and
                        // counts as empty.
                        None => return Ok(Some(SearchFilterPlan::CandidateIds(Vec::new()))),
                    };
                }
            }
            // Composites are filled in last: whether their arm choice is worth a
            // widened probe depends on the other predicates.
            let mut slots: Vec<Option<IndexPredicate>> =
                Vec::with_capacity(indexed.len() + usize::from(compartment.is_some()));
            for (position, param) in indexed.iter().enumerate() {
                if param.param_type == SearchParamType::Composite {
                    slots.push(
                        self.composite_tuple_predicate(
                            db,
                            tenant_id,
                            &query.resource_type,
                            param,
                            indexes_ready,
                        )
                        .await?,
                    );
                    continue;
                }
                let filter = match identifier_filters.remove(&position) {
                    Some(filter) => filter,
                    None => {
                        self.build_search_index_filter(tenant_id, &query.resource_type, param)?
                    }
                };
                slots.push(Some(self.planning_predicate(
                    db,
                    tenant_id,
                    &query.resource_type,
                    param,
                    filter,
                    indexes_ready,
                )));
            }
            if let Some(compartment) = compartment {
                // The default access hints membership onto the composite index,
                // like the collector's compartment check. A small compartment
                // can drive, where the collector let only a parameter drive.
                slots.push(Some(self.compartment_predicate(
                    db,
                    tenant_id,
                    &query.resource_type,
                    compartment,
                    indexes_ready,
                )));
            }
            let batched = matches!(purpose, SearchFilterPurpose::Count)
                || matches!(query.sort.as_slice(), [directive] if directive.parameter == "_id");
            // Only a batched plan reads every row of the arm a composite drives
            // from, and only when no other predicate is small enough to drive.
            // The other probes are remembered in `facts` for the plan below.
            let widen_arms = batched && slots.iter().any(Option::is_none) && {
                let plain: Vec<IndexPredicate> = slots.iter().flatten().cloned().collect();
                plain.is_empty()
                    || candidate_driver(
                        &probe_candidates(db, &plain, &self.probe_cache, facts, probe_timeout)
                            .await?,
                    )
                    .is_none()
            };
            let mut filters = Vec::with_capacity(slots.len());
            for (position, slot) in slots.into_iter().enumerate() {
                filters.push(match slot {
                    Some(predicate) => predicate,
                    None => {
                        self.composite_predicate(
                            db,
                            tenant_id,
                            &query.resource_type,
                            indexed[position],
                            widen_arms,
                            facts,
                        )
                        .await?
                    }
                });
            }
            // ID pages validate a bounded batch with one query instead of a
            // cross-shard resource lookup for every candidate. The seed still
            // applies cursor bounds before sorting, and pages stop early.
            if matches!(purpose, SearchFilterPurpose::Count)
                || matches!(query.sort.as_slice(), [directive] if directive.parameter == "_id")
            {
                return Ok(Some(SearchFilterPlan::BatchedIndex(
                    BatchedIndexPlan::new(
                        db,
                        filters,
                        &self.probe_cache,
                        page_policy,
                        purpose,
                        facts,
                        probe_timeout,
                    )
                    .await?,
                )));
            }
            if let Some(ids) =
                bounded_candidates(db, &filters, &self.probe_cache, facts, probe_timeout).await?
            {
                return Ok(Some(SearchFilterPlan::CandidateIds(ids)));
            }
            if indexes_ready && ResourceBatchPlan::supports_query(query) {
                return Ok(Some(SearchFilterPlan::ResourceBatches(ResourceBatchPlan {
                    filters,
                    exclusions: Vec::new(),
                    missing: Vec::new(),
                })));
            }
            // Those plans match one filter document per predicate and cannot
            // pair the components of a composite by group.
            if filters.iter().any(IndexPredicate::pairs_components) {
                return Ok(None);
            }
            return Ok(Some(SearchFilterPlan::IndexIntersection(filters)));
        }

        let timestamp_batch_page = matches!(purpose, SearchFilterPurpose::Page)
            && self.search_indexes_ready()
            && ResourceBatchPlan::supports_query(query);
        let id_batch_page = matches!(purpose, SearchFilterPurpose::Page)
            && self.search_indexes_ready()
            && missing_resource_filter
            && matches!(query.sort.as_slice(), [sort] if sort.parameter == "_id")
            && indexed
                .iter()
                .any(|param| !missing_support.is_resource_parameter(param));
        let batch_page = timestamp_batch_page || id_batch_page;
        // Keep selective positive predicates on the index-first path. A
        // bounded count transfers only a scalar; broad searches never collect
        // their full candidate set just to choose a plan.
        let search_index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        let mut driver = None;
        for (position, param) in indexed.iter().enumerate() {
            if missing_support.is_resource_parameter(param) {
                continue;
            }
            if matches!(param.modifier, Some(SearchModifier::Missing))
                && (param.param_type == SearchParamType::Composite
                    || !missing_support.supports(param))
            {
                // Presence is a positive predicate: drive from its typed partial
                // index, rather than enumerating resources with no value.
                if !batch_page
                    && driver.is_none()
                    && param
                        .values
                        .first()
                        .is_some_and(|value| value.value == "false")
                {
                    driver = Some((
                        position,
                        missing_presence_filter(tenant_id, &query.resource_type, param),
                    ));
                }
                continue;
            }
            if matches!(param.modifier, Some(SearchModifier::Not)) {
                continue;
            }
            let filter = self.build_search_index_filter(tenant_id, &query.resource_type, param)?;
            let key = ProbeFacts::key(db, &filter, None, SELECTIVE_SEARCH_ROW_LIMIT + 1, None);
            let reused = key.as_deref().and_then(|key| facts.reuse(key));
            let count = if let Some(Some(count)) = reused {
                count
            } else {
                facts.requests += 1;
                let count = search_index
                    .count_documents(filter.clone())
                    .search_deadline()?
                    .limit(SELECTIVE_SEARCH_ROW_LIMIT + 1)
                    .await
                    .or_query_error("Failed to probe resource-filtered search")?;
                if let Some(key) = key {
                    facts.remember(key, Some(count));
                }
                count
            };
            if count <= SELECTIVE_SEARCH_ROW_LIMIT {
                return Ok(None);
            }
            if !missing_resource_filter && !batch_page && driver.is_none() {
                driver = Some((position, filter));
            }
        }
        if matches!(purpose, SearchFilterPurpose::Count)
            && let Some(plan) = self
                .missing_count_plan(db, tenant_id, query, missing_support, &indexed, facts)
                .await?
        {
            return Ok(Some(SearchFilterPlan::BatchedIndex(plan)));
        }
        let mut filters = Vec::new();
        let mut exclusions = Vec::new();
        let mut missing = Vec::new();
        let mut stages = Vec::new();
        for (position, param) in indexed.into_iter().enumerate() {
            if missing_support.is_resource_parameter(param) {
                let presence = missing_presence_filter(tenant_id, &query.resource_type, param);
                if batch_page {
                    missing.push(presence.clone());
                }
                if !batch_page {
                    stages.extend(super::missing_fallback_stages(presence));
                }
                continue;
            }
            let (filter, exclude) = if matches!(param.modifier, Some(SearchModifier::Missing)) {
                (
                    missing_presence_filter(tenant_id, &query.resource_type, param),
                    param
                        .values
                        .first()
                        .is_some_and(|value| value.value == "true"),
                )
            } else if matches!(param.modifier, Some(SearchModifier::Not)) {
                let mut positive = param.clone();
                positive.modifier = None;
                (
                    self.build_search_index_filter(tenant_id, &query.resource_type, &positive)?,
                    true,
                )
            } else {
                (
                    self.build_search_index_filter(tenant_id, &query.resource_type, param)?,
                    false,
                )
            };
            if batch_page {
                if exclude {
                    exclusions.push(filter.clone().into());
                } else {
                    // Bound ID-page probes and reads together; the cache key
                    // includes this boundary, while fallback and counts stay global.
                    let bounded_filter = match index_cursor_filter.filter(|_| id_batch_page) {
                        Some(boundary) => doc! { "$and": [filter.clone(), boundary.clone()] },
                        None => filter.clone(),
                    };
                    if matches!(param.modifier, Some(SearchModifier::Missing)) {
                        // Typed presence must not inherit a range predicate's hint.
                        filters.push(bounded_filter.into());
                    } else {
                        filters.push(self.planning_predicate(
                            db,
                            tenant_id,
                            &query.resource_type,
                            param,
                            bounded_filter,
                            true,
                        ));
                    }
                }
            }
            if batch_page {
                continue;
            }
            if driver
                .as_ref()
                .is_some_and(|(driver_position, _)| *driver_position == position)
            {
                continue;
            }
            stages.extend(criterion_lookup_stages(filter, exclude));
        }
        if batch_page {
            // Retain selective index-driven pages; exclusion checks need only
            // their candidate IDs, never all IDs that satisfy a negated value.
            if !filters.is_empty()
                && let Some(ids) =
                    bounded_candidates(db, &filters, &self.probe_cache, facts, self.probe_timeout())
                        .await?
            {
                let mut ids = ids.into_iter().collect();
                exclude_candidates(db, &mut ids, &exclusions.iter().collect::<Vec<_>>()).await?;
                filter_missing_candidates(db, &mut ids, &missing, false).await?;
                return Ok(Some(SearchFilterPlan::CandidateIds(
                    ids.into_iter().collect(),
                )));
            }
        }
        if batch_page {
            return Ok(Some(SearchFilterPlan::ResourceBatches(ResourceBatchPlan {
                filters,
                exclusions,
                missing,
            })));
        }
        Ok(Some(SearchFilterPlan::ResourceLookups {
            index_filter: driver.map(|(_, filter)| filter.into()),
            stages,
        }))
    }

    /// Counts that combine positive predicates with metadata-backed
    /// `:missing=true` (#2004). Stream the most selective positive predicate
    /// in bounded batches and check each batch's absence through the identity
    /// index, unless the probed missing population is smaller than that
    /// predicate; then the resource scan over the missing population stays.
    async fn missing_count_plan(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        query: &SearchQuery,
        missing_support: &super::MissingSupport,
        indexed: &[&SearchParameter],
        facts: &mut ProbeFacts,
    ) -> StorageResult<Option<BatchedIndexPlan>> {
        let resource_type = &query.resource_type;
        let mut positive = Vec::new();
        let mut missing = Vec::new();
        for param in indexed {
            if missing_support.is_resource_parameter(param) {
                missing.push(missing_presence_filter(tenant_id, resource_type, param));
            } else if matches!(param.modifier, Some(SearchModifier::Not))
                || matches!(param.modifier, Some(SearchModifier::Missing))
            {
                // Other complements keep their existence-check stages.
                return Ok(None);
            } else {
                positive.push(*param);
            }
        }
        if positive.is_empty() || missing.is_empty() || !self.search_indexes_ready() {
            return Ok(None);
        }
        let probe_timeout = self.probe_timeout();
        let filters = positive
            .iter()
            .map(|param| {
                self.build_search_index_filter(tenant_id, resource_type, param)
                    .map(|filter| {
                        self.planning_predicate(db, tenant_id, resource_type, param, filter, true)
                    })
            })
            .collect::<StorageResult<Vec<_>>>()?;
        let positive_rows = probe_candidates(db, &filters, &self.probe_cache, facts, probe_timeout)
            .await?
            .into_iter()
            .flatten()
            .min();
        if let Some(missing_rows) = self
            .probe_missing_population(db, tenant_id, query, &missing, facts)
            .await?
            && positive_rows.is_none_or(|rows| missing_rows < rows)
        {
            return Ok(None);
        }
        let mut plan = BatchedIndexPlan::new(
            db,
            filters,
            &self.probe_cache,
            NoTotalPagePolicy::Streaming,
            SearchFilterPurpose::Count,
            facts,
            probe_timeout,
        )
        .await?;
        plan.missing = missing;
        Ok(Some(plan))
    }

    /// Live resources that may satisfy every metadata absence, capped like an
    /// index probe. Resources without metadata are included as an upper bound.
    async fn probe_missing_population(
        &self,
        db: &mongodb::Database,
        tenant_id: &str,
        query: &SearchQuery,
        missing: &[Document],
        facts: &mut ProbeFacts,
    ) -> StorageResult<Option<u64>> {
        let mut conditions = vec![doc! {
            "tenant_id": tenant_id,
            "resource_type": &query.resource_type,
            "is_deleted": false,
        }];
        for presence in missing {
            let name = presence
                .get_str("param_name")
                .map_err(|_| internal_error("Missing predicate parameter name".into()))?;
            conditions.push(super::missing_resource_condition(name));
        }
        let filter = doc! { "$and": conditions };
        let hint = Hint::Name(super::super::schema::RESOURCES_MISSING_INDEX.to_owned());
        let probe_timeout = self.probe_timeout();
        let key = ProbeFacts::key(
            db,
            &filter,
            Some(hint.clone()),
            MAX_CANDIDATE_ROWS + 1,
            Some(probe_timeout),
        );
        if let Some(count) = key.as_deref().and_then(|key| facts.reuse(key)) {
            return Ok(count);
        }
        facts.requests += 1;
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let count = with_probe_hint_fallback(
            Some(hint),
            || probe_timeout,
            |hint| {
                let probe = resources
                    .count_documents(filter.clone())
                    .limit(MAX_CANDIDATE_ROWS + 1);
                match hint {
                    Some(hint) => probe.hint(hint),
                    None => probe,
                }
            },
        )
        .await?;
        if let Some(key) = key {
            facts.remember(key, count);
        }
        Ok(count)
    }

    /// Server execution budget for each optional planning probe.
    pub(super) fn probe_timeout(&self) -> Duration {
        Duration::from_millis(self.config().probe_timeout_ms)
    }
}

/// Choose by observed index rows, never by parameter name. Counts at the probe
/// cap are lower bounds; they are not full cardinalities or resource totals.
fn candidate_driver(counts: &[Option<u64>]) -> Option<usize> {
    counts
        .iter()
        .enumerate()
        .filter_map(|(position, count)| count.map(|count| (position, count)))
        .filter(|(_, count)| *count <= MAX_CANDIDATE_ROWS)
        .min_by_key(|(_, count)| *count)
        .map(|(position, _)| position)
}

/// Select a minimum only when every count completed; the first wins a tie.
fn smallest_counted(counts: &[Option<u64>]) -> Option<usize> {
    if counts.iter().any(Option::is_none) {
        return None;
    }
    counts
        .iter()
        .enumerate()
        .min_by_key(|(_, count)| *count)
        .map(|(position, _)| position)
}

/// Refine capped observations within one shared pool of probe budgets. Page-only
/// work uses cached counts only. Incomplete refinement preserves the original
/// plan.
async fn count_capped_predicates(
    db: &mongodb::Database,
    filters: &[IndexPredicate],
    counts: &mut [Option<u64>],
    cache: &ProbeCache,
    facts: &mut ProbeFacts,
    probe_timeout: Duration,
    purpose: SearchFilterPurpose,
) -> StorageResult<Option<usize>> {
    if counts.len() < 2
        || counts
            .iter()
            .any(|count| *count != Some(MAX_CANDIDATE_ROWS + 1))
    {
        return Ok(None);
    }
    search_deadline::check()?;
    let index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
    let budget = probe_timeout.saturating_mul(CAPPED_TIE_BREAK_BUDGETS);
    let started = tokio::time::Instant::now();
    let mut completed = Vec::with_capacity(filters.len());
    // The smallest exact count so far. A later predicate only needs counting
    // up to one row past it: reaching that limit proves it is not smaller, and
    // the first predicate still wins a tie. The choice is the one full counts
    // make, for at most twice the smallest count instead of the sum of all
    // (#2601: 706k keys to pick a 17k-row driver). A count stopped at its
    // limit is a lower bound, kept as `AtLeast` and never as a full count.
    let mut smallest: Option<u64> = None;
    for filter in filters {
        let limit = smallest.map_or(FULL_COUNT, |smallest| smallest + 1);
        // Use the configured budget in the key so observations remain reusable.
        let key = ProbeFacts::key(
            db,
            &filter.filter,
            filter.hint(),
            limit,
            Some(probe_timeout),
        );
        let cache_key = filter.probe_key.as_ref().and_then(ProbeKey::full_count);
        let observed = key.as_deref().and_then(|key| facts.reuse(key)).or_else(|| {
            let estimate = cache_key.as_ref().and_then(|key| cache.get(key))?;
            match estimate {
                ProbeEstimate::Completed(count) => Some(Some(count)),
                ProbeEstimate::Unknown => Some(None),
                // A known lower bound past the smallest count settles it.
                ProbeEstimate::AtLeast(rows) if smallest.is_some_and(|s| rows > s) => {
                    Some(Some(rows))
                }
                ProbeEstimate::AtLeast(_) => None,
            }
        });
        let count = match observed {
            Some(count) => count,
            None => {
                if matches!(purpose, SearchFilterPurpose::Page) {
                    return Ok(None);
                }
                let remaining = budget.saturating_sub(started.elapsed());
                // MongoDB rounds to milliseconds; zero would remove its limit.
                if remaining < Duration::from_millis(1) {
                    return Ok(None);
                }
                facts.requests += 1;
                let operation = |hint| {
                    let mut count = index
                        .count_documents(filter.filter.clone())
                        .max_time(remaining);
                    if limit != FULL_COUNT {
                        count = count.limit(limit);
                    }
                    match hint {
                        Some(hint) => count.hint(hint),
                        None => count,
                    }
                };
                let count = if search_deadline::is_active() {
                    // A configured soft deadline must not cancel a driver
                    // future. Await it and distinguish expiry before caching.
                    with_probe_hint_fallback(
                        filter.hint(),
                        || budget.saturating_sub(started.elapsed()),
                        operation,
                    )
                    .await?
                } else {
                    // Preserve the original hard optional-probe timeout when
                    // no whole-search deadline has been configured.
                    match tokio::time::timeout(
                        remaining,
                        with_hint_fallback(filter.hint(), operation),
                    )
                    .await
                    {
                        Ok(result) => probe_count(result?)?,
                        Err(_) => None,
                    }
                };
                if let Some(cache_key) = cache_key {
                    cache.insert(
                        cache_key,
                        match count {
                            Some(count) if limit != FULL_COUNT && count >= limit => {
                                ProbeEstimate::AtLeast(count)
                            }
                            Some(count) => ProbeEstimate::Completed(count),
                            None => ProbeEstimate::Unknown,
                        },
                    );
                }
                count
            }
        };
        if let Some(key) = key {
            facts.remember(key, count);
        }
        let Some(count) = count else {
            return Ok(None);
        };
        if smallest.is_none_or(|smallest| count < smallest) {
            smallest = Some(count);
        }
        completed.push(Some(count));
    }
    let driver = smallest_counted(&completed);
    counts.copy_from_slice(&completed);
    Ok(driver)
}

fn remaining_filter_order(counts: &[Option<u64>], driver: usize, informative: bool) -> Vec<usize> {
    let mut remaining: Vec<_> = (0..counts.len())
        .filter(|position| *position != driver)
        .collect();
    if informative {
        // Stable sorting preserves each occurrence and tie order.
        remaining.sort_by_key(|position| counts[*position].unwrap_or(u64::MAX));
    }
    remaining
}

/// Only optional planning work may recover from an execution or network timeout.
/// The logged error tells a server budget expiry from a network timeout.
fn optional_probe_timed_out(error: &mongodb::error::Error) -> bool {
    let timed_out = match error.kind.as_ref() {
        mongodb::error::ErrorKind::Command(command) => matches!(command.code, 50 | 89 | 262),
        mongodb::error::ErrorKind::Io(error) => error.kind() == std::io::ErrorKind::TimedOut,
        _ => false,
    };
    if timed_out {
        tracing::debug!(error = %error, "Optional probe timed out");
    }
    timed_out
}

fn probe_count(result: mongodb::error::Result<u64>) -> StorageResult<Option<u64>> {
    search_deadline::check()?;
    match result {
        Err(error) if optional_probe_timed_out(&error) => Ok(None),
        result => result
            .map(Some)
            .or_query_error("Failed to probe search candidates"),
    }
}

/// Optional probes retain their own budget, capped by the shared search
/// deadline. The duration supplier also preserves a shared tie-break budget
/// across a missing-index retry.
///
/// Not an `async fn`, so the command is tagged with the line that called this
/// helper (see `search_access::with_hint_fallback`).
#[track_caller]
fn with_probe_hint_fallback<T, F>(
    mut hint: Option<Hint>,
    probe_timeout: impl Fn() -> Duration,
    operation: impl Fn(Option<Hint>) -> F,
) -> impl Future<Output = StorageResult<Option<T>>>
where
    F: SearchCommand + IntoFuture<Output = mongodb::error::Result<T>>,
{
    let site = std::panic::Location::caller();
    async move {
        loop {
            search_deadline::check()?;
            let remaining = probe_timeout();
            if remaining < Duration::from_millis(1) {
                return Ok(None);
            }
            let (command, budget) =
                operation(hint.clone()).search_probe_deadline_at(remaining, site)?;
            let result = command.await;
            budget.check_timeout(result.as_ref().is_err_and(optional_probe_timed_out))?;
            match result {
                Err(error) if discovery_hint_rejected(&hint, &error) => {
                    tracing::warn!(error = %error, ?hint, "Hinted index is missing; running unhinted");
                    hint = None;
                }
                Err(error) if optional_probe_timed_out(&error) => return Ok(None),
                result => {
                    return result
                        .map(Some)
                        .or_query_error("Failed to probe search candidates");
                }
            }
        }
    }
}

/// Rows a widened composite arm probe may count, matching the legacy
/// collector's `composite_driver_probe` limit.
const COMPOSITE_ARM_PROBE_ROWS: u64 = 100_000;

/// Choose a composite discovery arm when every arm exceeded
/// `MAX_CANDIDATE_ROWS`. Without this the first component discovers, which
/// can be a code arm hundreds of times larger than its value arm; exact totals
/// and `_id` pages then read and pair-check every row of it.
///
/// Saturated arms are recounted at doubling limits up to
/// `COMPOSITE_ARM_PROBE_ROWS`, stopping at the first limit where any arm
/// completes, so no arm reads more than twice the winner's rows. The probes
/// share the capped tie-break budget; an arm that times out loses.
async fn widened_arm_probe(
    db: &mongodb::Database,
    arms: &[IndexPredicate],
    counts: &[Option<u64>],
    facts: &mut ProbeFacts,
    probe_timeout: Duration,
) -> StorageResult<Option<usize>> {
    let index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
    let budget = probe_timeout.saturating_mul(CAPPED_TIE_BREAK_BUDGETS);
    let started = tokio::time::Instant::now();
    let mut open: Vec<usize> = (0..arms.len())
        .filter(|position| counts[*position] == Some(MAX_CANDIDATE_ROWS + 1))
        .collect();
    let mut limit = MAX_CANDIDATE_ROWS * 2;
    while !open.is_empty() {
        let mut best: Option<(usize, u64)> = None;
        let mut saturated = Vec::with_capacity(open.len());
        for &position in &open {
            let arm = &arms[position];
            let key = ProbeFacts::key(db, &arm.filter, arm.hint(), limit, Some(probe_timeout));
            let count = match key.as_deref().and_then(|key| facts.reuse(key)) {
                Some(count) => count,
                None => {
                    facts.requests += 1;
                    let count = with_probe_hint_fallback(
                        arm.hint(),
                        || budget.saturating_sub(started.elapsed()),
                        |hint| {
                            let probe = index.count_documents(arm.filter.clone()).limit(limit);
                            match hint {
                                Some(hint) => probe.hint(hint),
                                None => probe,
                            }
                        },
                    )
                    .await?;
                    if let Some(key) = key {
                        facts.remember(key, count);
                    }
                    count
                }
            };
            match count {
                Some(count) if count < limit => {
                    if best.is_none_or(|(_, smallest)| count < smallest) {
                        best = Some((position, count));
                    }
                }
                Some(_) => saturated.push(position),
                // Timed out: larger than any arm that finished.
                None => {}
            }
        }
        if let Some((position, _)) = best {
            return Ok(Some(position));
        }
        if limit >= COMPOSITE_ARM_PROBE_ROWS {
            return Ok(saturated.first().copied());
        }
        open = saturated;
        limit = (limit * 2).min(COMPOSITE_ARM_PROBE_ROWS);
    }
    Ok(None)
}

async fn probe_candidates(
    db: &mongodb::Database,
    filters: &[IndexPredicate],
    cache: &ProbeCache,
    facts: &mut ProbeFacts,
    probe_timeout: Duration,
) -> StorageResult<Vec<Option<u64>>> {
    let index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
    let mut counts = Vec::with_capacity(filters.len());
    for filter in filters {
        let key = ProbeFacts::key(
            db,
            &filter.filter,
            filter.hint(),
            MAX_CANDIDATE_ROWS + 1,
            Some(probe_timeout),
        );
        if let Some(count) = key.as_deref().and_then(|key| facts.reuse(key)) {
            counts.push(count);
            continue;
        }
        if let Some(estimate) = filter.probe_key.as_ref().and_then(|key| cache.get(key)) {
            // AtLeast stays at the probe cap and cannot qualify as selective.
            let count = estimate.observed_rows();
            if let Some(key) = key {
                facts.remember(key, count);
            }
            counts.push(count);
            continue;
        }
        facts.requests += 1;
        let count = with_probe_hint_fallback(
            filter.hint(),
            || probe_timeout,
            |hint| {
                let probe = index
                    .count_documents(filter.filter.clone())
                    .limit(MAX_CANDIDATE_ROWS + 1);
                match hint {
                    Some(hint) => probe.hint(hint),
                    None => probe,
                }
            },
        )
        .await?;
        if let Some(key) = key {
            facts.remember(key, count);
        }
        if let (Some(key), Some(estimate)) = (
            filter.probe_key.as_ref(),
            match count {
                Some(count) => ProbeEstimate::from_bounded(count, MAX_CANDIDATE_ROWS + 1),
                None => Some(ProbeEstimate::Unknown),
            },
        ) {
            cache.insert(key.clone(), estimate);
        }
        counts.push(count);
    }
    Ok(counts)
}

#[derive(Default)]
struct CandidateIds {
    ids: HashSet<String>,
    bson_bytes: usize,
}

impl CandidateIds {
    fn insert(&mut self, id: &str) -> bool {
        if self.ids.contains(id) {
            return true;
        }
        // Include the BSON string length, terminator and array element key.
        let bytes = self.bson_bytes.saturating_add(id.len().saturating_add(16));
        if self.ids.len() >= MAX_CANDIDATE_ROWS as usize || bytes > MAX_CANDIDATE_BYTES {
            return false;
        }
        self.bson_bytes = bytes;
        self.ids.insert(id.to_owned());
        true
    }
}

/// `None` means use the broad plan; an empty set means no index matches.
/// Probes and the subsequent read are not a snapshot. Recheck both limits
/// during the read so concurrent inserts cannot silently truncate candidates.
async fn bounded_candidates(
    db: &mongodb::Database,
    filters: &[IndexPredicate],
    cache: &ProbeCache,
    facts: &mut ProbeFacts,
    probe_timeout: Duration,
) -> StorageResult<Option<Vec<String>>> {
    let index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
    let counts = probe_candidates(db, filters, cache, facts, probe_timeout).await?;
    let Some(driver) = candidate_driver(&counts) else {
        return Ok(None);
    };
    let mut cursor = with_hint_fallback(filters[driver].hint(), |hint| {
        let seed = index
            .find(filters[driver].filter.clone())
            .projection(doc! { "_id": 0, "resource_id": 1 })
            .limit((MAX_CANDIDATE_ROWS + 1) as i64);
        match hint {
            Some(hint) => seed.hint(hint),
            None => seed,
        }
    })
    .await?
    .or_query_error("Failed to read search candidates")?;
    let mut candidates = CandidateIds::default();
    let mut rows = 0;
    while cursor
        .advance()
        .await
        .or_query_error("Failed to read search candidate row")?
    {
        rows += 1;
        let row = cursor
            .deserialize_current()
            .or_query_error("Invalid search candidate row")?;
        let id = row
            .get_str("resource_id")
            .map_err(|_| internal_error("Search candidate is missing resource_id".to_owned()))?;
        if rows > MAX_CANDIDATE_ROWS || !candidates.insert(id) {
            return Ok(None);
        }
    }

    // Keep each occurrence separate: repeated date bounds can match different
    // indexed values of the same resource, as required by FHIR search semantics.
    let mut remaining: Vec<_> = (0..filters.len())
        .filter(|position| *position != driver)
        .collect();
    remaining.sort_by_key(|position| counts[*position].unwrap_or(u64::MAX));
    let mut remaining: Vec<_> = remaining
        .into_iter()
        .map(|position| &filters[position])
        .collect();
    if filters[driver].pairs_components() {
        // The seed arm proves one component of the composite only.
        remaining.insert(0, &filters[driver]);
    }
    filter_candidates(
        db,
        &mut candidates.ids,
        &remaining,
        CandidateSource::IndexedPredicate,
    )
    .await?;
    let mut ids: Vec<_> = candidates.ids.into_iter().collect();
    ids.sort_unstable();
    Ok(Some(ids))
}

/// Membership checks retain each parameter occurrence, including repeated date
/// bounds that may match different values on the same resource.
async fn filter_candidates(
    db: &mongodb::Database,
    candidates: &mut HashSet<String>,
    filters: &[&IndexPredicate],
    source: CandidateSource,
) -> StorageResult<()> {
    let index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
    for (position, predicate) in filters.iter().enumerate() {
        if candidates.is_empty() {
            break;
        }
        *candidates = match &predicate.composite {
            Some(composite) => composite.matching_ids(&index, candidates).await?,
            None => {
                matching_index_ids(
                    &index,
                    candidates,
                    &predicate.filter,
                    source.membership_hint(predicate.access, position),
                )
                .await?
            }
        };
    }
    Ok(())
}

async fn exclude_candidates(
    db: &mongodb::Database,
    candidates: &mut HashSet<String>,
    filters: &[&IndexPredicate],
) -> StorageResult<()> {
    for predicate in filters {
        if candidates.is_empty() {
            break;
        }
        let excluded = matching_index_ids(
            &db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION),
            candidates,
            &predicate.filter,
            Some(Hint::Name(SEARCH_COMPOSITE_INDEX.to_owned())),
        )
        .await?;
        candidates.retain(|id| !excluded.contains(id));
    }
    Ok(())
}

async fn filter_missing_candidates(
    db: &mongodb::Database,
    candidates: &mut HashSet<String>,
    missing: &[Document],
    resource_scoped: bool,
) -> StorageResult<()> {
    let Some(first) = missing.first() else {
        return Ok(());
    };
    if candidates.is_empty() {
        return Ok(());
    }
    let tenant = first
        .get_str("tenant_id")
        .map_err(|_| internal_error("Missing predicate tenant".into()))?;
    let resource_type = first
        .get_str("resource_type")
        .map_err(|_| internal_error("Missing predicate resource type".into()))?;
    let scope = doc! {
        "tenant_id": tenant, "resource_type": resource_type, "is_deleted": false,
        "id": { "$in": candidates.iter().cloned().collect::<Vec<_>>() },
    };
    let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
    // IDs already bound this work. The metadata index orders timestamps before
    // IDs and can scan the whole missing population for this small batch.
    let hint = Hint::Name(super::super::schema::RESOURCES_IDENTITY_INDEX.to_owned());
    if !resource_scoped {
        let mut conditions = vec![scope.clone()];
        for presence in missing {
            let name = presence
                .get_str("param_name")
                .map_err(|_| internal_error("Missing predicate parameter name".into()))?;
            conditions.push(super::missing_resource_condition(name));
        }
        let cursor = resources
            .find(doc! { "$and": conditions })
            .projection(doc! { "_id": 0, "id": 1 })
            .hint(hint.clone())
            .await
            .or_query_error("Failed to select missing metadata candidates")?;
        *candidates = super::collect_id_set(cursor, "id").await?;
        if candidates.is_empty() {
            return Ok(());
        }
    }
    // Fetch only this batch's metadata; value-presence checks apply to older
    // resources alone, never to resources whose missing metadata is known.
    let cursor = resources
        .find(doc! { "$and": [scope, { "missing_params": { "$exists": false } }] })
        .projection(doc! { "_id": 0, "id": 1 })
        .hint(hint)
        .await
        .or_query_error("Failed to select candidates without missing metadata")?;
    let older = super::collect_id_set(cursor, "id").await?;
    if older.is_empty() {
        return Ok(());
    }
    let mut absent = older.clone();
    let predicates: Vec<IndexPredicate> = missing.iter().cloned().map(Into::into).collect();
    exclude_candidates(db, &mut absent, &predicates.iter().collect::<Vec<_>>()).await?;
    candidates.retain(|id| !older.contains(id) || absent.contains(id));
    Ok(())
}

/// Resource-order pages stop after enough matches in the requested index order.
/// Every indexed condition is checked before a row contributes to the offset.
pub(super) struct ResourceBatchPlan {
    filters: Vec<IndexPredicate>,
    exclusions: Vec<IndexPredicate>,
    missing: Vec<Document>,
}

impl ResourceBatchPlan {
    fn supports_query(query: &SearchQuery) -> bool {
        match query.sort.as_slice() {
            // No sort pages by descending timestamp then descending ID, which
            // `build_sort_document` supplies and the type-scan index serves.
            [] => true,
            [timestamp] => timestamp.parameter == "_lastUpdated",
            [timestamp, id] => timestamp.parameter == "_lastUpdated" && id.parameter == "_id",
            _ => false,
        }
    }

    /// Scans the whole candidate stream for the page. `start_page` lets the
    /// caller look at the first batch before committing to the scan.
    #[cfg(test)]
    pub(super) async fn execute_page(
        &self,
        db: &mongodb::Database,
        resource_filter: Document,
        cursor_condition: Option<Document>,
        sort: Document,
        offset: u32,
        limit: usize,
    ) -> StorageResult<Vec<String>> {
        self.start_page(db, resource_filter, cursor_condition, sort, offset, limit)
            .await?
            .finish(db)
            .await
    }

    pub(super) async fn start_page(
        &self,
        db: &mongodb::Database,
        resource_filter: Document,
        cursor_condition: Option<Document>,
        sort: Document,
        offset: u32,
        limit: usize,
    ) -> StorageResult<ResourcePageRun<'_>> {
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        // The cursor condition holds the `$or` alternatives; the resource
        // scope joins each of them.
        let resource_filter = match cursor_condition {
            Some(cursor_condition) => {
                constrain_resource_page_filter(&cursor_condition, resource_filter)
            }
            None => resource_filter,
        };
        Ok(ResourcePageRun {
            cursor: ResourcePageCursor::new(resources, resource_filter, sort).await?,
            scan: ResourcePageScan::new(
                &self.filters,
                &self.exclusions,
                &self.missing,
                offset,
                limit,
            ),
            exhausted: false,
        })
    }
}

/// What the first batch of a resource-order page showed.
pub(super) enum ResourcePageSample {
    /// The page is complete, or the candidate stream ended.
    Complete(Vec<String>),
    /// At most `SPARSE_SAMPLE_MAX_LIVE` candidates of the first batch matched.
    /// Positive pages get a bounded continuation before considering the ID set.
    Sparse { live_matches: u64 },
    /// Enough matches to keep scanning in batches.
    Dense,
}

/// Whether a query carries a `:missing` or `:not` condition. Their id sets can
/// be as large as the type, so a sparse page of theirs must keep scanning.
pub(super) fn uses_complement_modifiers(query: &SearchQuery) -> bool {
    query.parameters.iter().any(|parameter| {
        matches!(
            parameter.modifier,
            Some(SearchModifier::Missing | SearchModifier::Not)
        )
    })
}

/// Whether an id set can replace a resource-order scan: within the id cap, and
/// within the batch byte budget once written into one `$in` filter.
pub(super) fn id_set_fits_a_page_filter(ids: &HashSet<String>) -> bool {
    let bytes: usize = ids.iter().map(|id| id.len().saturating_add(16)).sum();
    ids.len() <= super::result_id_cap() && bytes <= MAX_CANDIDATE_BYTES
}

/// A resource-order page in progress: the candidate cursor and the matching
/// state, so a caller can sample the first batch and either finish the scan
/// or serve the page another way.
pub(super) struct ResourcePageRun<'a> {
    cursor: ResourcePageCursor,
    scan: ResourcePageScan<'a>,
    exhausted: bool,
}

impl ResourcePageRun<'_> {
    /// Reads and matches the first batch.
    pub(super) async fn sample(
        &mut self,
        db: &mongodb::Database,
    ) -> StorageResult<ResourcePageSample> {
        if self.step(db, usize::MAX).await? {
            return Ok(ResourcePageSample::Complete(std::mem::take(
                &mut self.scan.ids,
            )));
        }
        if self.scan.live_matches <= SPARSE_SAMPLE_MAX_LIVE {
            return Ok(ResourcePageSample::Sparse {
                live_matches: self.scan.live_matches,
            });
        }
        Ok(ResourcePageSample::Dense)
    }

    /// Gives a sparse prefix a bounded chance to fill the page in index order.
    /// The first sample counts against the budget, and the scan stops early
    /// when even an optimistic match rate cannot fill the page within it, so
    /// an empty or near-empty result does not read the whole budget before the
    /// ID set. An incomplete result keeps the cursor, offset and retained IDs
    /// intact so `finish` can resume it.
    pub(super) async fn try_finish_sparse_page(
        &mut self,
        db: &mongodb::Database,
    ) -> StorageResult<Option<Vec<String>>> {
        self.try_finish_page_with_budget(db, RESOURCE_PAGE_SCAN_BUDGET, true)
            .await
    }

    async fn try_finish_page_with_budget(
        &mut self,
        db: &mongodb::Database,
        candidate_budget: usize,
        project: bool,
    ) -> StorageResult<Option<Vec<String>>> {
        while self.scan.candidates_checked < candidate_budget
            && !(project && self.scan.projected_past(candidate_budget))
        {
            let remaining = candidate_budget - self.scan.candidates_checked;
            if self.step(db, remaining).await? {
                return Ok(Some(std::mem::take(&mut self.scan.ids)));
            }
        }
        Ok(None)
    }

    /// Scans until the page is complete or the candidate stream ends.
    pub(super) async fn finish(mut self, db: &mongodb::Database) -> StorageResult<Vec<String>> {
        while !self.step(db, usize::MAX).await? {}
        Ok(self.scan.ids)
    }

    pub(super) fn record_fallback(&self, initial_live_matches: u64, id_set: usize) {
        tracing::debug!(target: "helios_mongodb_plan", resource_page = "id_set",
            candidates_checked = self.scan.candidates_checked,
            live_matches = self.scan.live_matches, initial_live_matches, id_set,
            "Bounded resource-order scan incomplete; paging from the id set");
    }

    /// Reads one batch of candidates and matches it. Returns true when the page
    /// is complete or the stream is exhausted. A smaller row limit truncates
    /// only this step, preserving the ordinary batch growth for a later resume.
    async fn step(&mut self, db: &mongodb::Database, max_batch_rows: usize) -> StorageResult<bool> {
        search_deadline::check()?;
        if self.exhausted {
            return Ok(true);
        }
        loop {
            // A byte-budget flush may already have carried a row into this
            // batch. Match a filled bounded step before reading another row.
            if self.scan.batch.len() >= self.scan.batch_rows.min(max_batch_rows) {
                // A step truncated by the budget keeps the current batch size.
                let grow = self.scan.batch.len() >= self.scan.batch_rows;
                return self.scan.match_full_batch(db, grow).await;
            }
            let Some(row) = self.cursor.next().await? else {
                self.scan.match_batch(db).await?;
                self.exhausted = true;
                return Ok(true);
            };
            let id = row
                .get_str("id")
                .map(str::to_owned)
                .map_err(|_| internal_error("Resource candidate is missing id".to_owned()))?;
            let size = id.len().saturating_add(16);
            if size > MAX_CANDIDATE_BYTES {
                return Err(internal_error(
                    "Resource candidate exceeds the BSON batch budget".to_owned(),
                ));
            }
            // A batch is matched as soon as it is full, before another row is
            // read, so a page that fits in one batch never fetches a second.
            if self.scan.bytes.saturating_add(size) > MAX_CANDIDATE_BYTES {
                let complete = self.scan.match_full_batch(db, true).await?;
                self.scan.batch.push(id);
                self.scan.bytes += size;
                return Ok(complete);
            }
            self.scan.batch.push(id);
            self.scan.bytes += size;
        }
    }
}

/// Matching state of one resource-order page: candidates in index order, the
/// offset still to skip and the retained page IDs.
struct ResourcePageScan<'a> {
    predicates: Vec<&'a IndexPredicate>,
    exclusions: Vec<&'a IndexPredicate>,
    missing: &'a [Document],
    limit: usize,
    skip: u64,
    ids: Vec<String>,
    // Counts checked candidates, including nonmatches and offset-skipped rows.
    candidates_checked: usize,
    // Matches seen so far, whether skipped by the offset or kept.
    live_matches: u64,
    // The first batch stays small so dense pages finish with one check.
    // Batches then grow while matches stay scarce, up to the count size.
    batch_rows: usize,
    batch: Vec<String>,
    bytes: usize,
}

impl<'a> ResourcePageScan<'a> {
    fn new(
        filters: &'a [IndexPredicate],
        exclusions: &'a [IndexPredicate],
        missing: &'a [Document],
        offset: u32,
        limit: usize,
    ) -> Self {
        Self {
            predicates: filters.iter().collect(),
            exclusions: exclusions.iter().collect(),
            missing,
            limit,
            skip: u64::from(offset),
            ids: Vec::new(),
            candidates_checked: 0,
            live_matches: 0,
            batch_rows: PAGE_CANDIDATE_BATCH_ROWS,
            batch: Vec::with_capacity(PAGE_CANDIDATE_BATCH_ROWS),
            bytes: 0,
        }
    }

    async fn match_batch(&mut self, db: &mongodb::Database) -> StorageResult<()> {
        search_deadline::check()?;
        let mut matched = self.batch.iter().cloned().collect();
        filter_candidates(
            db,
            &mut matched,
            &self.predicates,
            CandidateSource::Unfiltered,
        )
        .await?;
        exclude_candidates(db, &mut matched, &self.exclusions).await?;
        filter_missing_candidates(db, &mut matched, self.missing, true).await?;
        self.candidates_checked += self.batch.len();
        for candidate in self.batch.drain(..) {
            if !matched.contains(&candidate) {
                continue;
            }
            self.live_matches += 1;
            if self.skip > 0 {
                self.skip -= 1;
            } else if self.ids.len() < self.limit {
                self.ids.push(candidate);
            }
        }
        self.bytes = 0;
        Ok(())
    }

    async fn match_full_batch(
        &mut self,
        db: &mongodb::Database,
        grow: bool,
    ) -> StorageResult<bool> {
        self.match_batch(db).await?;
        if self.ids.len() == self.limit {
            return Ok(true);
        }
        if grow {
            self.batch_rows = (self.batch_rows * 2).min(COUNT_CANDIDATE_BATCH_ROWS);
        }
        Ok(false)
    }

    /// Whether the page cannot fill within `budget` candidates even if the
    /// candidates checked so far had held one more match: the optimistic rate
    /// lets a page with no matches yet keep scanning for a while.
    fn projected_past(&self, budget: usize) -> bool {
        let checked = self.candidates_checked as u64;
        let needed = self.skip + (self.limit - self.ids.len()) as u64;
        let further = needed.saturating_mul(checked) / (self.live_matches + 1);
        checked.saturating_add(further) > budget as u64
    }
}

/// Adds `condition` inside each top-level `$or` alternative of `alternatives`,
/// or beside a filter that has none. Cursor alternatives stay at the top level
/// so MongoDB can seek and cover each range instead of fetching documents to
/// evaluate a nested OR.
fn constrain_resource_page_filter(alternatives: &Document, condition: Document) -> Document {
    match alternatives.get_array("$or") {
        Ok(branches) => {
            let mut shared = alternatives.clone();
            shared.remove("$or");
            let branches: Vec<_> = branches
                .iter()
                .map(|branch| {
                    let mut conditions = vec![branch.clone(), Bson::Document(condition.clone())];
                    if !shared.is_empty() {
                        conditions.push(Bson::Document(shared.clone()));
                    }
                    doc! { "$and": conditions }
                })
                .collect();
            doc! { "$or": branches }
        }
        Err(_) => doc! { "$and": [alternatives.clone(), condition] },
    }
}

/// Both readers feed the same matching and paging loop. A timestamp equality
/// lets the existing compound index supply either ID direction without sorting.
enum ResourcePageCursor {
    Ordered(mongodb::Cursor<Document>),
    TimestampGroups(TimestampGroupCursor),
}

impl ResourcePageCursor {
    async fn new(
        resources: mongodb::Collection<Document>,
        filter: Document,
        sort: Document,
    ) -> StorageResult<Self> {
        if sort.len() == 1 && sort.get_i32("id").is_ok() {
            return Ok(Self::Ordered(Self::open(&resources, filter, sort).await?));
        }
        let timestamp_direction = sort
            .get_i32("last_updated")
            .map_err(|_| internal_error("Missing timestamp page order".to_owned()))?;
        let id_direction = sort
            .get_i32("id")
            .map_err(|_| internal_error("Missing ID page order".to_owned()))?;
        if timestamp_direction == id_direction {
            Ok(Self::Ordered(Self::open(&resources, filter, sort).await?))
        } else {
            Ok(Self::TimestampGroups(TimestampGroupCursor::new(
                resources,
                filter,
                timestamp_direction,
                id_direction,
            )))
        }
    }

    fn hint(filter: &Document) -> Hint {
        super::missing_metadata_hint(filter).unwrap_or_else(|| {
            Hint::Name(super::super::schema::RESOURCES_TYPE_SCAN_INDEX.to_owned())
        })
    }

    async fn open(
        resources: &mongodb::Collection<Document>,
        filter: Document,
        sort: Document,
    ) -> StorageResult<mongodb::Cursor<Document>> {
        let hint = if sort.len() == 1 && sort.contains_key("id") {
            Hint::Name(super::super::schema::RESOURCES_IDENTITY_INDEX.to_owned())
        } else {
            Self::hint(&filter)
        };
        resources
            .find(filter)
            .search_deadline()?
            .projection(doc! { "_id": 0, "id": 1, "last_updated": 1 })
            .sort(sort)
            .hint(hint)
            .batch_size(PAGE_CANDIDATE_BATCH_ROWS as u32)
            .await
            .or_query_error("Failed to stream resource page candidates")
    }

    async fn next(&mut self) -> StorageResult<Option<Document>> {
        match self {
            Self::Ordered(cursor) => cursor
                .try_next()
                .await
                .or_query_error("Failed to read resource page candidate"),
            Self::TimestampGroups(cursor) => cursor.next().await,
        }
    }
}

/// Timestamp groups up to this size are read from one ordered stream and
/// reversed in memory; a larger group gets its own ID-ordered cursor, so a tie
/// shared by most of a type still streams instead of being buffered.
const TIMESTAMP_GROUP_BUFFER_ROWS: usize = PAGE_CANDIDATE_BATCH_ROWS;

/// Serves a timestamp order whose ID direction differs. One cursor reads the
/// timestamp index in the timestamp direction; each group of equal timestamps
/// is buffered and emitted in the requested ID direction. A group past
/// `TIMESTAMP_GROUP_BUFFER_ROWS` is reread through a per-group cursor and the
/// stream reopens after it, so neither path collects or sorts a large tie.
struct TimestampGroupCursor {
    resources: mongodb::Collection<Document>,
    filter: Document,
    timestamp_direction: i32,
    id_direction: i32,
    /// Every row at or before this timestamp has been emitted or is in `group`
    /// or `current`; a reopened stream starts after it.
    after: Option<mongodb::bson::DateTime>,
    stream: Option<mongodb::Cursor<Document>>,
    stream_done: bool,
    /// The first row of the next group, read while closing the previous one.
    pending: Option<Document>,
    /// The current group in stream order; popped from the end, which reverses it.
    group: Vec<Document>,
    /// An oversized group read in ID direction.
    current: Option<mongodb::Cursor<Document>>,
}

impl TimestampGroupCursor {
    fn new(
        resources: mongodb::Collection<Document>,
        filter: Document,
        timestamp_direction: i32,
        id_direction: i32,
    ) -> Self {
        Self {
            resources,
            filter,
            timestamp_direction,
            id_direction,
            after: None,
            stream: None,
            stream_done: false,
            pending: None,
            group: Vec::new(),
            current: None,
        }
    }

    fn timestamp(row: &Document) -> StorageResult<mongodb::bson::DateTime> {
        row.get_datetime("last_updated")
            .copied()
            .map_err(|_| internal_error("Resource candidate is missing timestamp".to_owned()))
    }

    async fn stream_next(&mut self) -> StorageResult<Option<Document>> {
        if self.stream_done {
            return Ok(None);
        }
        if self.stream.is_none() {
            let filter = match self.after {
                None => self.filter.clone(),
                Some(timestamp) => {
                    let operator = if self.timestamp_direction == 1 {
                        "$gt"
                    } else {
                        "$lt"
                    };
                    constrain_resource_page_filter(
                        &self.filter,
                        doc! { "last_updated": { operator: timestamp } },
                    )
                }
            };
            self.stream = Some(
                ResourcePageCursor::open(
                    &self.resources,
                    filter,
                    doc! {
                        "last_updated": self.timestamp_direction,
                        "id": self.timestamp_direction,
                    },
                )
                .await?,
            );
        }
        let row = match &mut self.stream {
            Some(stream) => stream
                .try_next()
                .await
                .or_query_error("Failed to read timestamp group candidate")?,
            None => None,
        };
        if row.is_none() {
            self.stream = None;
            self.stream_done = true;
        }
        Ok(row)
    }

    async fn next(&mut self) -> StorageResult<Option<Document>> {
        loop {
            if let Some(cursor) = &mut self.current {
                if let Some(row) = cursor
                    .try_next()
                    .await
                    .or_query_error("Failed to read timestamp group candidate")?
                {
                    return Ok(Some(row));
                }
                self.current = None;
            }
            if let Some(row) = self.group.pop() {
                return Ok(Some(row));
            }
            let first = match self.pending.take() {
                Some(row) => row,
                None => match self.stream_next().await? {
                    Some(row) => row,
                    None => return Ok(None),
                },
            };
            let timestamp = Self::timestamp(&first)?;
            self.after = Some(timestamp);
            self.group.push(first);
            while let Some(row) = self.stream_next().await? {
                if Self::timestamp(&row)? != timestamp {
                    self.pending = Some(row);
                    break;
                }
                self.group.push(row);
                if self.group.len() > TIMESTAMP_GROUP_BUFFER_ROWS {
                    // Too large to buffer: reread this group in ID direction
                    // and reopen the stream after it.
                    self.group.clear();
                    self.stream = None;
                    self.current = Some(
                        ResourcePageCursor::open(
                            &self.resources,
                            constrain_resource_page_filter(
                                &self.filter,
                                doc! { "last_updated": timestamp },
                            ),
                            // The timestamp is fixed, but including it lets
                            // MongoDB merge cursor ranges in index order
                            // without a sort stage.
                            doc! { "last_updated": self.id_direction, "id": self.id_direction },
                        )
                        .await?,
                    );
                    break;
                }
            }
        }
    }
}

/// Probe estimates choose a driver; they never change matching or its memory
/// bounds. If every probe is inconclusive, retain the preferred date access.
pub(super) struct BatchedIndexPlan {
    driver: IndexPredicate,
    remaining: Vec<IndexPredicate>,
    page_policy: NoTotalPagePolicy,
    page_cache: Option<(ProbeCache, ProbeKey)>,
    probe_timeout: Duration,
    // Metadata-backed `:missing=true` presence filters. The resource filter
    // checks recorded metadata; each batch checks resources without it.
    missing: Vec<Document>,
}

#[derive(Clone)]
pub(super) enum BatchSelection {
    Count,
    EstimatedCount,
    BoundedPage {
        direction: i32,
        offset: u32,
        limit: usize,
        boundary: Option<Document>,
    },
    EstimatedPageAndCount {
        direction: i32,
        offset: u32,
        limit: usize,
        boundary: Option<Document>,
    },
    PageAndCount {
        direction: i32,
        offset: u32,
        limit: usize,
        // Applied only to page selection; the total always covers all matches.
        boundary: Option<Document>,
    },
    Page {
        direction: i32,
        offset: u32,
        limit: usize,
    },
}

pub(super) struct BatchMatches {
    pub(super) count: u64,
    pub(super) ids: Vec<String>,
}

struct OrderedPageWindow {
    ids: Vec<String>,
    raw_rows: usize,
    may_continue: bool,
}

// A bounded top-k selection over unordered batches. Counts do not need a
// global sort; only the requested page IDs are retained across batches.
struct PageIds {
    ids: BTreeSet<String>,
    direction: i32,
    limit: usize,
}

impl PageIds {
    // Once a full live top-k is known, worse IDs cannot enter the page.
    // This bound may lag concurrent batches; an older bound only does more work.
    fn constrain(&self, selection: &BatchSelection) -> StorageResult<BatchSelection> {
        let mut selection = selection.clone();
        if self.ids.len() < self.limit {
            return Ok(selection);
        }
        if let BatchSelection::PageAndCount { boundary, .. }
        | BatchSelection::BoundedPage { boundary, .. }
        | BatchSelection::EstimatedPageAndCount { boundary, .. } = &mut selection
        {
            let worst = if self.direction == 1 {
                self.ids.last()
            } else {
                self.ids.first()
            }
            .ok_or_else(|| internal_error("Missing full page boundary".to_owned()))?;
            let operator = if self.direction == 1 { "$lt" } else { "$gt" };
            let mut comparisons = match boundary.take() {
                Some(boundary) => boundary
                    .get_document("id")
                    .map_err(|_| internal_error("Invalid combined ID boundary".to_owned()))?
                    .clone(),
                None => Document::new(),
            };
            // Retained IDs already satisfy the cursor, so this always tightens
            // the page bound while leaving the opposing cursor bound intact.
            comparisons.insert(operator, worst.clone());
            *boundary = Some(doc! { "id": comparisons });
        }
        Ok(selection)
    }

    fn extend(&mut self, ids: Vec<String>) {
        for id in ids {
            self.ids.insert(id);
            if self.ids.len() > self.limit {
                if self.direction == 1 {
                    self.ids.pop_last();
                } else {
                    self.ids.pop_first();
                }
            }
        }
    }

    fn into_ids(self) -> Vec<String> {
        if self.direction == 1 {
            self.ids.into_iter().collect()
        } else {
            self.ids.into_iter().rev().collect()
        }
    }
}

/// The existence stages of one criterion of a driverless resource-lookup
/// plan: a resource passes when some `search_index` row matches `filter`, or,
/// with `exclude`, when none does.
pub(super) fn criterion_lookup_stages(filter: Document, exclude: bool) -> Vec<Document> {
    vec![
        doc! { "$lookup": {
            "from": MongoBackend::SEARCH_INDEX_COLLECTION,
            "let": { "candidate_id": "$id" },
            "pipeline": [
                { "$match": { "$and": [
                    filter,
                    { "$expr": { "$eq": ["$resource_id", "$$candidate_id"] } },
                ] } },
                { "$limit": 1 },
                { "$project": { "_id": 1 } },
            ],
            "as": "_hfs_search_match",
        } },
        doc! { "$match": {
            "_hfs_search_match.0": { "$exists": !exclude },
        } },
        doc! { "$unset": "_hfs_search_match" },
    ]
}

/// How one criterion of a mixed `:missing` total reads `search_index`: the
/// resource passes when a row matching the criterion's filter exists
/// (`Require`) or when none does (`Exclude`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RowCheck {
    Require,
    Exclude,
}

#[cfg(test)]
tokio::task_local! {
    static MISSING_CHECK_BATCH_ROWS: usize;
}

/// Ids per membership batch of a mixed `:missing` total: the count batch
/// size, or a smaller one a test installed with
/// `with_missing_check_batch_rows` for the duration of one future.
fn missing_check_batch_rows() -> usize {
    #[cfg(test)]
    if let Ok(rows) = MISSING_CHECK_BATCH_ROWS.try_with(|rows| *rows) {
        return rows;
    }
    COUNT_CANDIDATE_BATCH_ROWS
}

/// Runs `future` with membership batches of `rows` ids, so a test crosses
/// batch boundaries with a handful of resources.
#[cfg(test)]
pub(super) async fn with_missing_check_batch_rows<F: Future>(rows: usize, future: F) -> F::Output {
    MISSING_CHECK_BATCH_ROWS.scope(rows, future).await
}

/// The stamped side of a mixed `:missing` total (#2233): the resources that
/// match `stamped_filter`, read as one stream of ids on `hint`, whose ids pass
/// every check in `checks` (plan order).
///
/// The ids go through [`stream_id_batches`] in batches of
/// [`COUNT_CANDIDATE_BATCH_ROWS`] with [`MISSING_CHECK_CONCURRENCY`]: one
/// command in flight at a time, the next `getMore` included. Each batch is one
/// membership command per check on `search_index` (`filter_candidates` for
/// `Require`, `exclude_candidates` for `Exclude`), the same commands a
/// resource page sends, so no per-resource `$lookup` runs on this side. The
/// deadline is checked before each batch; an error or the deadline ends the
/// count with that error, never a partial number, after the checks in flight
/// finished.
pub(super) async fn count_checked_stamped(
    db: &mongodb::Database,
    stamped_filter: Document,
    hint: Hint,
    checks: &[(Document, RowCheck)],
) -> StorageResult<u64> {
    let checks: Vec<(IndexPredicate, RowCheck)> = checks
        .iter()
        .map(|(filter, check)| (IndexPredicate::from(filter.clone()), *check))
        .collect();
    let batch_rows = missing_check_batch_rows();
    let mut cursor = db
        .collection::<Document>(MongoBackend::RESOURCES_COLLECTION)
        .find(stamped_filter)
        .projection(doc! { "_id": 0, "id": 1 })
        .hint(hint)
        .batch_size(batch_rows as u32)
        .search_deadline()?
        .await
        .or_query_error("Failed to stream stamped resources")?;
    let mut total = 0u64;
    let checks = &checks;
    stream_id_batches(
        &mut cursor,
        "id",
        &IdStreamText {
            read: "Failed to read stamped resources",
            invalid: "Invalid stamped resource",
            missing_id: "Stamped resource has no string id",
        },
        batch_rows,
        MISSING_CHECK_CONCURRENCY,
        &mut total,
        |_, batch| Ok(check_stamped_batch(db, batch, checks)),
        |total, passed| *total += passed,
    )
    .await?;
    Ok(total)
}

/// How many ids of `batch` pass every check.
async fn check_stamped_batch(
    db: &mongodb::Database,
    batch: Vec<String>,
    checks: &[(IndexPredicate, RowCheck)],
) -> StorageResult<u64> {
    search_deadline::check()?;
    let mut ids: HashSet<String> = batch.into_iter().collect();
    for (predicate, check) in checks {
        match check {
            RowCheck::Require => {
                filter_candidates(db, &mut ids, &[predicate], CandidateSource::Unfiltered).await?
            }
            RowCheck::Exclude => exclude_candidates(db, &mut ids, &[predicate]).await?,
        }
    }
    Ok(ids.len() as u64)
}

/// The error texts of one id stream read by [`stream_id_batches`].
pub(super) struct IdStreamText {
    /// The cursor failed to return its next row.
    pub(super) read: &'static str,
    /// A row could not be decoded.
    pub(super) invalid: &'static str,
    /// A row has no string id.
    pub(super) missing_id: &'static str,
}

/// Advances `cursor` by one row while every started batch check keeps being
/// polled, and keeps the outputs of the checks that finish meanwhile in
/// `finished`, in completion order.
///
/// A started check either holds a pooled connection or is queued for one, and
/// the pool hands the next free connection to the oldest waiter even when that
/// waiter is not polled. A `getMore` awaited alone can then wait behind a
/// check that only this loop would ever resume: with a pool of one, every
/// time (#2233). The read is pinned here and polled to completion, so the
/// driver never sees it cancelled.
async fn advance_polling_checks<F: Future>(
    cursor: &mut mongodb::Cursor<Document>,
    started: &mut FuturesUnordered<F>,
    finished: &mut VecDeque<F::Output>,
) -> mongodb::error::Result<bool> {
    let mut read = std::pin::pin!(cursor.advance());
    futures::future::poll_fn(|cx| {
        while let Poll::Ready(Some(output)) = started.poll_next_unpin(cx) {
            finished.push_back(output);
        }
        read.as_mut().poll(cx)
    })
    .await
}

/// Streams the string field `id_field` of every row of `cursor` into batches
/// of at most `batch_rows` ids and [`MAX_CANDIDATE_BYTES`], starts
/// `start(state, batch)` for each with at most `limit` checks started and
/// not yet folded, and folds every check's output into `state` with
/// `finish`.
///
/// A check is started right after a cursor read, and when `limit` checks are
/// then started the stream waits for one before it reads again. Every wait
/// polls every check that has started and not finished, so the stream holds
/// at most `limit` pooled connections at once: `limit - 1` checks and the
/// cursor's `getMore`, or `limit` checks. With a limit of 1 every check
/// finishes before the next read, so one command is in flight at a time.
/// Outputs are folded where a single
/// in-flight queue would fold them (when the limit is reached, and at the
/// end), so `start` sees the same `state` it always did. The first error
/// (the search deadline included) stops the stream; the checks still in
/// flight are polled to completion before it is returned, so on those exits
/// no driver call outlives the caller's admission permit. A caller that drops
/// this future instead (a request timeout, a closed connection) drops the
/// checks with it: the driver closes the connections of their unanswered
/// commands and frees those pool slots, but a command already sent may still
/// run on the server.
#[allow(clippy::too_many_arguments)]
pub(super) async fn stream_id_batches<S, T, F>(
    cursor: &mut mongodb::Cursor<Document>,
    id_field: &str,
    text: &IdStreamText,
    batch_rows: usize,
    limit: NonZeroUsize,
    state: &mut S,
    mut start: impl FnMut(&S, Vec<String>) -> StorageResult<F>,
    mut finish: impl FnMut(&mut S, T),
) -> StorageResult<()>
where
    F: Future<Output = StorageResult<T>>,
{
    let mut started = FuturesUnordered::new();
    let mut finished = VecDeque::new();
    let outcome = async {
        let mut batch = Vec::with_capacity(batch_rows);
        let mut bytes = 0usize;
        loop {
            let read = advance_polling_checks(cursor, &mut started, &mut finished).await;
            // A check that failed while the row was read ends the stream now.
            if let Some(failed) = finished.iter().position(Result::is_err)
                && let Some(Err(error)) = finished.remove(failed)
            {
                return Err(error);
            }
            if !read.or_query_error(text.read)? {
                break;
            }
            let document = cursor.deserialize_current().or_query_error(text.invalid)?;
            let id = document
                .get_str(id_field)
                .map_err(|_| internal_error(text.missing_id.to_owned()))?;
            let size = id.len().saturating_add(16);
            if size > MAX_CANDIDATE_BYTES {
                return Err(internal_error(
                    "Search candidate exceeds the BSON batch budget".to_owned(),
                ));
            }
            if !batch.is_empty()
                && (batch.len() == batch_rows || bytes.saturating_add(size) > MAX_CANDIDATE_BYTES)
            {
                started.push(start(
                    state,
                    std::mem::replace(&mut batch, Vec::with_capacity(batch_rows)),
                )?);
                if started.len() + finished.len() == limit.get() {
                    let output = match finished.pop_front() {
                        Some(output) => Some(output),
                        None => started.next().await,
                    };
                    if let Some(output) = output {
                        finish(state, output?);
                    }
                }
                bytes = 0;
            }
            batch.push(id.to_owned());
            bytes += size;
        }
        if !batch.is_empty() {
            started.push(start(state, batch)?);
        }
        while let Some(output) = finished.pop_front() {
            finish(state, output?);
        }
        while let Some(output) = started.next().await {
            finish(state, output?);
        }
        Ok(())
    }
    .await;
    if outcome.is_err() {
        // Another check may already be inside a driver call. Poll it to
        // completion before releasing the search's admission permit (error
        // and deadline exits; a dropped future drops the checks instead).
        while started.next().await.is_some() {}
    }
    outcome
}

impl BatchedIndexPlan {
    async fn new(
        db: &mongodb::Database,
        mut filters: Vec<IndexPredicate>,
        cache: &ProbeCache,
        page_policy: NoTotalPagePolicy,
        purpose: SearchFilterPurpose,
        facts: &mut ProbeFacts,
        probe_timeout: Duration,
    ) -> StorageResult<Self> {
        if filters.is_empty() {
            return Err(internal_error(
                "Batched search requires an index predicate".to_owned(),
            ));
        }
        // A single predicate has no driver choice, so probing only adds work.
        let mut counts = if filters.len() == 1 {
            vec![None]
        } else {
            probe_candidates(db, &filters, cache, facts, probe_timeout).await?
        };
        let informative_driver = match candidate_driver(&counts) {
            Some(driver) => Some(driver),
            None => {
                count_capped_predicates(
                    db,
                    &filters,
                    &mut counts,
                    cache,
                    facts,
                    probe_timeout,
                    purpose,
                )
                .await?
            }
        };
        let position = informative_driver.unwrap_or_else(|| {
            filters
                .iter()
                .enumerate()
                .max_by_key(|(_, filter)| filter.access.discovery)
                .map(|(position, _)| position)
                .unwrap_or(0)
        });
        let mut remaining: Vec<_> =
            remaining_filter_order(&counts, position, informative_driver.is_some())
                .into_iter()
                .map(|position| filters[position].clone())
                .collect();
        let driver = filters.remove(position);
        if driver.pairs_components() {
            // The seed arm proves one component of the composite only, so the
            // composite is checked again in every batch, ordered windows
            // included (`only_rechecks_driver`).
            remaining.insert(0, driver.clone());
        }
        // A cached page decision is keyed by the discovery filters; the pair
        // check of a composite is not part of that key.
        let page_cache = if page_policy == NoTotalPagePolicy::SampleSelectivity
            && !driver.pairs_components()
            && !remaining.iter().any(IndexPredicate::pairs_components)
        {
            driver.probe_key.as_ref().and_then(|driver_key| {
                let remaining_keys = remaining
                    .iter()
                    .map(|predicate| predicate.probe_key.clone())
                    .collect::<Option<Vec<_>>>()?;
                ProbeKey::offset_page(driver_key, &remaining_keys).map(|key| (cache.clone(), key))
            })
        } else {
            None
        };
        Ok(Self {
            driver,
            remaining,
            page_policy,
            page_cache,
            probe_timeout,
            missing: Vec::new(),
        })
    }

    /// Count an already-filtered single-index driver without transferring or
    /// rereading its IDs. Preserve the shared stream's index-ID shape check.
    async fn count_estimated_seed(&self, db: &mongodb::Database) -> StorageResult<u64> {
        let mut stages = self.seed_pipeline(None, None);
        stages.push(doc! { "$group": {
            "_id": Bson::Null,
            "total": { "$sum": 1 },
            "invalid_id": { "$max": { "$ne": [{ "$type": "$_id" }, "string"] } },
        } });
        let index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        let mut cursor = with_hint_fallback(self.driver.hint(), |hint| {
            let aggregate = index.aggregate(stages.clone()).allow_disk_use(true);
            match hint {
                Some(hint) => aggregate.hint(hint),
                None => aggregate,
            }
        })
        .await?
        .or_query_error("Failed to count estimated index driver")?;
        let Some(document) = cursor
            .try_next()
            .await
            .or_query_error("Failed to read estimated driver count")?
        else {
            return Ok(0);
        };
        if !matches!(document.get_bool("invalid_id"), Ok(false)) {
            return Err(internal_error(
                "Search candidate is missing resource_id".to_owned(),
            ));
        }
        parse_total(&document, "total")
    }

    pub(super) async fn execute(
        &self,
        db: &mongodb::Database,
        resource_filter: Document,
        index_cursor_filter: Option<Document>,
        selection: BatchSelection,
    ) -> StorageResult<BatchMatches> {
        // Index rows cannot show absence, so missing checks always count live resources.
        // A composite's discovery filter finds more rows than it matches, so its
        // estimate would overcount; planning never selects one, and this keeps
        // every direct caller exact.
        let pairs = self.driver.pairs_components()
            || self.remaining.iter().any(IndexPredicate::pairs_components);
        let selection = match selection {
            BatchSelection::EstimatedCount if !self.missing.is_empty() || pairs => {
                BatchSelection::Count
            }
            BatchSelection::EstimatedPageAndCount {
                direction,
                offset,
                limit,
                boundary,
            } if pairs => BatchSelection::PageAndCount {
                direction,
                offset,
                limit,
                boundary,
            },
            selection => selection,
        };
        if matches!(selection, BatchSelection::EstimatedCount) && self.remaining.is_empty() {
            return Ok(BatchMatches {
                count: self.count_estimated_seed(db).await?,
                ids: Vec::new(),
            });
        }
        if let BatchSelection::Page {
            direction,
            offset,
            limit,
        } = selection
        {
            return self
                .execute_page(
                    db,
                    resource_filter,
                    index_cursor_filter,
                    BatchSelection::Page {
                        direction,
                        offset,
                        limit,
                    },
                )
                .await;
        }
        self.execute_batches(db, resource_filter, index_cursor_filter, selection)
            .await
    }

    async fn execute_batches(
        &self,
        db: &mongodb::Database,
        resource_filter: Document,
        index_cursor_filter: Option<Document>,
        selection: BatchSelection,
    ) -> StorageResult<BatchMatches> {
        if matches!(selection, BatchSelection::Page { .. }) {
            return Err(internal_error(
                "Streaming pages require execute_page".to_owned(),
            ));
        }
        let index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        let pipeline = self.seed_pipeline(index_cursor_filter, None);
        let cursor = with_hint_fallback(self.driver.hint(), |hint| {
            let aggregate = index
                .aggregate(pipeline.clone())
                .allow_disk_use(true)
                .batch_size(COUNT_CANDIDATE_BATCH_ROWS as u32);
            match hint {
                Some(hint) => aggregate.hint(hint),
                None => aggregate,
            }
        })
        .await?
        .or_query_error("Failed to stream search candidates")?;
        self.consume_batches(db, &resource_filter, cursor, selection, Vec::new())
            .await
    }

    /// Continue the same bounded stream, including an adaptive sample already
    /// validated by the caller. Only the page buffer is seeded; totals start at zero.
    async fn consume_batches(
        &self,
        db: &mongodb::Database,
        resource_filter: &Document,
        mut cursor: mongodb::Cursor<Document>,
        selection: BatchSelection,
        validated_ids: Vec<String>,
    ) -> StorageResult<BatchMatches> {
        let batch_rows = COUNT_CANDIDATE_BATCH_ROWS;
        let mut result = BatchMatches {
            count: 0,
            ids: Vec::new(),
        };
        let mut page_ids = match &selection {
            BatchSelection::PageAndCount {
                direction,
                offset,
                limit,
                ..
            }
            | BatchSelection::BoundedPage {
                direction,
                offset,
                limit,
                ..
            }
            | BatchSelection::EstimatedPageAndCount {
                direction,
                offset,
                limit,
                ..
            } => Some(PageIds {
                ids: BTreeSet::new(),
                direction: *direction,
                limit: retained_page_size(*offset, *limit)?,
            }),
            _ => None,
        };
        if let Some(page) = &mut page_ids {
            page.extend(validated_ids);
        }
        let mut state = (0u64, page_ids);
        stream_id_batches(
            &mut cursor,
            "_id",
            &IdStreamText {
                read: "Failed to read candidate batch",
                invalid: "Invalid candidate row",
                missing_id: "Search candidate is missing resource_id",
            },
            batch_rows,
            COUNT_BATCH_CONCURRENCY,
            &mut state,
            |(_, page_ids), batch| {
                Ok(self.count_batch(
                    db,
                    resource_filter,
                    match page_ids {
                        Some(page) => page.constrain(&selection)?,
                        None => selection.clone(),
                    },
                    batch,
                ))
            },
            |(count, page_ids), matches: BatchMatches| {
                *count += matches.count;
                if let Some(page) = page_ids {
                    page.extend(matches.ids);
                }
            },
        )
        .await?;
        let (count, page_ids) = state;
        result.count = count;
        if let Some(page) = page_ids {
            let offset = match selection {
                BatchSelection::PageAndCount { offset, .. }
                | BatchSelection::BoundedPage { offset, .. }
                | BatchSelection::EstimatedPageAndCount { offset, .. } => offset as usize,
                _ => 0,
            };
            result.ids = page.into_ids().into_iter().skip(offset).collect();
        }
        Ok(result)
    }

    fn record_page_decision(
        &self,
        decision: OffsetPageDecision,
        sample: Option<PageSample>,
        cached: bool,
    ) {
        let page_strategy = match decision {
            OffsetPageDecision::Bounded => "bounded",
            OffsetPageDecision::Streaming => "streaming",
        };
        tracing::Span::current().record("page_strategy", page_strategy);
        tracing::debug!(target: "helios_mongodb_page", page_strategy,
            cached, sample_complete = sample.is_some(),
            candidates = sample.map_or(0, |sample| sample.candidates),
            live_matches = sample.map_or(0, |sample| sample.live_matches),
            "Selected no-total offset execution");
    }

    async fn execute_adaptive_page(
        &self,
        db: &mongodb::Database,
        resource_filter: &Document,
        direction: i32,
        offset: u32,
        limit: usize,
    ) -> StorageResult<Option<BatchMatches>> {
        if !combined_page_fits(offset, limit) {
            return Err(internal_error(
                "Adaptive page exceeds memory bounds".to_owned(),
            ));
        }
        let selection = BatchSelection::BoundedPage {
            direction,
            offset,
            limit,
            boundary: None,
        };
        if let Some(decision) = self
            .page_cache
            .as_ref()
            .and_then(|(cache, key)| cache.get_page_decision(key))
        {
            self.record_page_decision(decision, None, true);
            return match decision {
                OffsetPageDecision::Streaming => Ok(None),
                OffsetPageDecision::Bounded => self
                    .execute_batches(db, resource_filter.clone(), None, selection)
                    .await
                    .map(Some),
            };
        }
        let index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        let pipeline = self.seed_pipeline(None, None);
        let mut cursor = with_hint_fallback(self.driver.hint(), |hint| {
            let aggregate = index
                .aggregate(pipeline.clone())
                .allow_disk_use(true)
                .batch_size(COUNT_CANDIDATE_BATCH_ROWS as u32);
            match hint {
                Some(hint) => aggregate.hint(hint),
                None => aggregate,
            }
        })
        .await?
        .or_query_error("Failed to open adaptive page candidates")?;
        let mut batch = Vec::with_capacity(PAGE_CANDIDATE_BATCH_ROWS);
        let mut bytes = 0usize;
        while batch.len() < PAGE_CANDIDATE_BATCH_ROWS {
            let Some(row) = cursor
                .try_next()
                .await
                .or_query_error("Failed to read adaptive page sample")?
            else {
                break;
            };
            let id = row
                .get_str("_id")
                .map_err(|_| internal_error("Page sample is missing resource_id".to_owned()))?;
            let size = id.len().saturating_add(16);
            if size > MAX_CANDIDATE_BYTES {
                return Err(internal_error(
                    "Search candidate exceeds the BSON batch budget".to_owned(),
                ));
            }
            bytes = bytes.saturating_add(size);
            if bytes > MAX_CANDIDATE_BYTES {
                self.record_page_decision(OffsetPageDecision::Streaming, None, false);
                return Ok(None);
            }
            batch.push(id.to_owned());
        }
        let mut validated = BatchMatches {
            count: 0,
            ids: Vec::new(),
        };
        self.match_batch(
            db,
            resource_filter,
            &BatchSelection::Page {
                direction,
                offset: 0,
                limit: PAGE_CANDIDATE_BATCH_ROWS + 1,
            },
            &batch,
            &mut validated,
        )
        .await?;
        let sample = PageSample {
            candidates: batch.len(),
            live_matches: validated.count,
        };
        // EOF makes this the complete result, not an estimate of later matches.
        if batch.len() < PAGE_CANDIDATE_BATCH_ROWS {
            self.record_page_decision(OffsetPageDecision::Bounded, Some(sample), false);
            let mut page = PageIds {
                ids: BTreeSet::new(),
                direction,
                limit: retained_page_size(offset, limit)?,
            };
            page.extend(validated.ids);
            return Ok(Some(BatchMatches {
                count: 0,
                ids: page.into_ids().into_iter().skip(offset as usize).collect(),
            }));
        }
        let decision = if self.page_policy.use_bounded(Some(sample)) {
            OffsetPageDecision::Bounded
        } else {
            OffsetPageDecision::Streaming
        };
        if let Some((cache, key)) = &self.page_cache {
            cache.remember_page_decision(key.clone(), decision);
        }
        self.record_page_decision(decision, Some(sample), false);
        if decision == OffsetPageDecision::Streaming {
            // Unordered sample IDs cannot establish an offset or cursor boundary.
            return Ok(None);
        }
        self.consume_batches(db, resource_filter, cursor, selection, validated.ids)
            .await
            .map(Some)
    }

    #[tracing::instrument(skip_all, fields(page_strategy = tracing::field::Empty))]
    async fn execute_page(
        &self,
        db: &mongodb::Database,
        resource_filter: Document,
        mut boundary: Option<Document>,
        selection: BatchSelection,
    ) -> StorageResult<BatchMatches> {
        let BatchSelection::Page {
            direction,
            offset,
            limit,
        } = selection
        else {
            return Err(internal_error(
                "Expected streaming page selection".to_owned(),
            ));
        };
        tracing::Span::current().record("page_strategy", "streaming");
        // A dense single predicate can stream in ID order without grouping
        // every match. An optional bounded read chooses the plan; sparse or
        // timed-out reads retain the original indexed page execution. A
        // composite alone qualifies too: its only remaining predicate is its
        // own pair check, which every window runs before the page is taken.
        if self.driver.ordered_page_ready
            && self.only_rechecks_driver()
            && let Some(result) = self
                .try_ordered_page(db, &resource_filter, boundary.as_ref(), &selection)
                .await?
        {
            tracing::Span::current().record("page_strategy", "ordered_index");
            return Ok(result);
        }
        if self.page_policy == NoTotalPagePolicy::SampleSelectivity
            && let Some(result) = self
                .execute_adaptive_page(db, &resource_filter, direction, offset, limit)
                .await?
        {
            return Ok(result);
        }
        let index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        let mut result = BatchMatches {
            count: 0,
            ids: Vec::new(),
        };
        // A one-batch page benefits from a small top-k sort. Larger offsets or
        // pages use one sorted stream immediately: limiting to their raw ID
        // count can force a second seed scan when even a few IDs fail validation.
        let mut bounded =
            u64::from(offset).saturating_add(limit as u64) <= PAGE_CANDIDATE_BATCH_ROWS as u64;
        loop {
            // Offset applies only after liveness and every remaining predicate
            // have been checked. The small first window has a full validation
            // batch of headroom; sparse results continue in one remaining pass.
            let window = PAGE_CANDIDATE_BATCH_ROWS as u64;
            let mut pipeline = self.seed_pipeline(boundary, Some(direction));
            if bounded {
                pipeline.push(doc! { "$limit": window as i64 });
            }
            let mut cursor = with_hint_fallback(self.driver.hint(), |hint| {
                let aggregate = index
                    .aggregate(pipeline.clone())
                    .allow_disk_use(true)
                    .batch_size(PAGE_CANDIDATE_BATCH_ROWS as u32);
                match hint {
                    Some(hint) => aggregate.hint(hint),
                    None => aggregate,
                }
            })
            .await?
            .or_query_error("Failed to open candidate page window")?;
            let mut batch = Vec::with_capacity(PAGE_CANDIDATE_BATCH_ROWS);
            let mut bytes = 0usize;
            let mut scanned = 0u64;
            let mut last_id = None;
            while cursor
                .advance()
                .await
                .or_query_error("Failed to read candidate page window")?
            {
                let document = cursor
                    .deserialize_current()
                    .or_query_error("Invalid page candidate")?;
                let id = document.get_str("_id").map_err(|_| {
                    internal_error("Search candidate is missing resource_id".to_owned())
                })?;
                let size = id.len().saturating_add(16);
                if size > MAX_CANDIDATE_BYTES {
                    return Err(internal_error(
                        "Search candidate exceeds the BSON batch budget".to_owned(),
                    ));
                }
                if !batch.is_empty()
                    && (batch.len() == PAGE_CANDIDATE_BATCH_ROWS
                        || bytes.saturating_add(size) > MAX_CANDIDATE_BYTES)
                {
                    if self
                        .match_batch(db, &resource_filter, &selection, &batch, &mut result)
                        .await?
                    {
                        return Ok(result);
                    }
                    batch.clear();
                    bytes = 0;
                }
                batch.push(id.to_owned());
                last_id = Some(id.to_owned());
                bytes += size;
                scanned += 1;
            }
            if self
                .match_batch(db, &resource_filter, &selection, &batch, &mut result)
                .await?
                || !bounded
                || scanned < window
            {
                return Ok(result);
            }
            // All scanned IDs have now been checked. Continue strictly past
            // the last seed ID, including when an entire window was stale or
            // failed another predicate. Grouping deduplicates within a window;
            // strict progression prevents duplicates between windows.
            let last_id =
                last_id.ok_or_else(|| internal_error("Missing page window boundary".to_owned()))?;
            let operator = if direction == 1 { "$gt" } else { "$lt" };
            boundary = Some(doc! { "resource_id": { operator: last_id } });
            // A sparse or stale index can exhaust the first window. Stream the
            // remaining range in one pass instead of repeatedly regrouping and
            // sorting that range for every small window.
            bounded = false;
        }
    }

    /// Whether nothing but the driver itself is left to check: no remaining
    /// predicate, or only the pair check of a composite driver, which `new`
    /// puts first in `remaining`.
    fn only_rechecks_driver(&self) -> bool {
        match self.remaining.as_slice() {
            [] => true,
            [recheck] => {
                self.driver.pairs_components()
                    && recheck.pairs_components()
                    && recheck.filter == self.driver.filter
            }
            _ => false,
        }
    }

    async fn read_ordered_page_window(
        &self,
        db: &mongodb::Database,
        boundary: Option<&Document>,
        direction: i32,
    ) -> StorageResult<Option<OrderedPageWindow>> {
        let filter = match boundary {
            Some(boundary) => doc! { "$and": [self.driver.filter.clone(), boundary.clone()] },
            None => self.driver.filter.clone(),
        };
        let index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        let budget = search_deadline::ProbeBudget::new(self.probe_timeout)?;
        let opened = index
            .find(filter)
            .search_deadline()?
            .projection(doc! { "_id": 0, "resource_id": 1 })
            .sort(doc! { "resource_id": direction })
            .hint(Hint::Name(SEARCH_COMPOSITE_INDEX.to_owned()))
            .limit(PAGE_CANDIDATE_BATCH_ROWS as i64)
            .batch_size(PAGE_CANDIDATE_BATCH_ROWS as u32)
            .max_time(budget.duration())
            .await;
        budget.check_timeout(opened.as_ref().is_err_and(optional_probe_timed_out))?;
        let mut cursor = match opened {
            Err(error) if optional_probe_timed_out(&error) => {
                return Ok(None);
            }
            result => result.or_query_error("Failed to open ordered page probe")?,
        };
        let mut window = OrderedPageWindow {
            ids: Vec::new(),
            raw_rows: 0,
            may_continue: false,
        };
        let mut bytes = 0usize;
        loop {
            let read = cursor.try_next().await;
            if let Err(error) = &read {
                budget.check_timeout(optional_probe_timed_out(error))?;
            }
            let row = match read {
                Err(error) if optional_probe_timed_out(&error) => {
                    return Ok(None);
                }
                result => result.or_query_error("Failed to read ordered page probe")?,
            };
            let Some(row) = row else { break };
            window.raw_rows += 1;
            let id = row.get_str("resource_id").map_err(|_| {
                internal_error("Search candidate is missing resource_id".to_owned())
            })?;
            // Equal IDs are adjacent in MongoDB's globally merged ID order.
            if window.ids.last().is_some_and(|last| last == id) {
                continue;
            }
            let size = id.len().saturating_add(16);
            if size > MAX_CANDIDATE_BYTES {
                return Err(internal_error(
                    "Search candidate exceeds the BSON batch budget".to_owned(),
                ));
            }
            if bytes.saturating_add(size) > MAX_CANDIDATE_BYTES {
                window.may_continue = true;
                return Ok(Some(window));
            }
            bytes += size;
            window.ids.push(id.to_owned());
        }
        window.may_continue = window.raw_rows == PAGE_CANDIDATE_BATCH_ROWS;
        Ok(Some(window))
    }

    async fn try_ordered_page(
        &self,
        db: &mongodb::Database,
        resource_filter: &Document,
        initial_boundary: Option<&Document>,
        selection: &BatchSelection,
    ) -> StorageResult<Option<BatchMatches>> {
        let BatchSelection::Page { direction, .. } = selection else {
            return Err(internal_error("Expected ordered page selection".to_owned()));
        };
        let Some(mut window) = self
            .read_ordered_page_window(db, initial_boundary, *direction)
            .await?
        else {
            return Ok(None);
        };
        // No observed cardinality proves emptiness. Only a full distinct window
        // selects this plan; all other probes run the existing page path.
        if window.ids.len() != PAGE_CANDIDATE_BATCH_ROWS {
            return Ok(None);
        }
        let mut result = BatchMatches {
            count: 0,
            ids: Vec::new(),
        };
        loop {
            let live_before = result.count;
            if self
                .match_batch(db, resource_filter, selection, &window.ids, &mut result)
                .await?
            {
                return Ok(Some(result));
            }
            // A dense index may contain stale IDs. Keep the existing fallback
            // when live matches become sparse; this observation chooses work,
            // never an empty result or a count.
            if window.may_continue
                && result.count.saturating_sub(live_before).saturating_mul(2)
                    < window.ids.len() as u64
            {
                return Ok(None);
            }
            if !window.may_continue {
                return Ok(Some(result));
            }
            let last = window
                .ids
                .last()
                .ok_or_else(|| internal_error("Missing ordered page boundary".to_owned()))?;
            let operator = if *direction == 1 { "$gt" } else { "$lt" };
            let boundary = doc! { "resource_id": { operator: last.clone() } };
            let Some(next) = self
                .read_ordered_page_window(db, Some(&boundary), *direction)
                .await?
            else {
                // Discard any partial page and replay the original query. A
                // timeout or density change never truncates or invents results.
                return Ok(None);
            };
            window = next;
        }
    }

    async fn count_batch(
        &self,
        db: &mongodb::Database,
        resource_filter: &Document,
        selection: BatchSelection,
        batch: Vec<String>,
    ) -> StorageResult<BatchMatches> {
        let mut result = BatchMatches {
            count: 0,
            ids: Vec::new(),
        };
        self.match_batch(db, resource_filter, &selection, &batch, &mut result)
            .await?;
        Ok(result)
    }

    fn seed_pipeline(&self, boundary: Option<Document>, direction: Option<i32>) -> Vec<Document> {
        let filter = match boundary {
            Some(boundary) => self.driver.bounded_filter(boundary),
            None => self.driver.filter.clone(),
        };
        // Group before streaming so duplicate index rows cannot cross batches.
        // Only one predicate's IDs are grouped; resources and other predicates
        // no longer enter a whole-type union or shared blocking group.
        let mut pipeline = vec![
            doc! { "$match": filter },
            doc! { "$group": { "_id": "$resource_id" } },
        ];
        // Pages need a deterministic stream; a total does not. Avoid another
        // blocking stage and its sort memory for exact counts.
        if let Some(direction) = direction {
            pipeline.push(doc! { "$sort": { "_id": direction } });
        }
        pipeline
    }

    async fn remaining_candidates(
        db: &mongodb::Database,
        batch: &[String],
        predicates: &[IndexPredicate],
    ) -> StorageResult<Vec<String>> {
        let mut candidates: HashSet<_> = batch.iter().cloned().collect();
        let predicates: Vec<_> = predicates.iter().collect();
        filter_candidates(
            db,
            &mut candidates,
            &predicates,
            CandidateSource::IndexedPredicate,
        )
        .await?;
        Ok(candidates.into_iter().collect())
    }

    /// Leave the last indexed predicate in MongoDB so estimates can return a
    /// scalar count or a combined count/ID facet without a second matching pass.
    async fn estimated_batch_pipeline(
        &self,
        db: &mongodb::Database,
        batch: &[String],
    ) -> StorageResult<Option<(Vec<Document>, Option<Hint>)>> {
        // A single-predicate estimated page has no remaining predicate; its
        // batches rematch the driver so the facet can still count and page.
        let (last, preceding) = self.remaining.split_last().unwrap_or((&self.driver, &[]));
        let ids = Self::remaining_candidates(db, batch, preceding).await?;
        if ids.is_empty() {
            return Ok(None);
        }
        let source = if self.remaining.is_empty() {
            CandidateSource::Unfiltered
        } else {
            CandidateSource::IndexedPredicate
        };
        let hint = source.membership_hint(last.access, 0);
        Ok(Some((membership_pipeline(&last.filter, &ids), hint)))
    }

    /// Count a bounded batch using the same predicate order and membership
    /// checks as exact counts. The final indexed predicate returns a scalar
    /// instead of IDs; there is no live-resource check or per-ID lookup.
    async fn count_estimated_batch(
        &self,
        db: &mongodb::Database,
        batch: &[String],
    ) -> StorageResult<u64> {
        let Some((mut pipeline, hint)) = self.estimated_batch_pipeline(db, batch).await? else {
            return Ok(0);
        };
        pipeline.push(doc! { "$count": "total" });
        let mut cursor = aggregate_membership(
            &db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION),
            pipeline,
            hint,
            "Failed to count indexed candidate batch",
        )
        .await?;
        match cursor
            .try_next()
            .await
            .or_query_error("Failed to read indexed batch count")?
        {
            None => Ok(0),
            Some(document) => parse_total(&document, "total"),
        }
    }

    /// Match once for an estimated total and a live page. The index facet
    /// counts the complete batch; cursor/top-k bounds restrict only page IDs.
    async fn match_estimated_page_batch(
        &self,
        db: &mongodb::Database,
        resource_filter: &Document,
        selection: &BatchSelection,
        batch: &[String],
        result: &mut BatchMatches,
    ) -> StorageResult<bool> {
        let BatchSelection::EstimatedPageAndCount {
            direction,
            offset,
            limit,
            boundary,
        } = selection
        else {
            return Err(internal_error(
                "Expected estimated page/count selection".to_owned(),
            ));
        };
        let Some((mut pipeline, hint)) = self.estimated_batch_pipeline(db, batch).await? else {
            return Ok(false);
        };
        pipeline.push(doc! { "$facet": {
            "total": [{ "$count": "n" }],
            "ids": [{ "$project": { "_id": 1 } }],
        } });
        let mut cursor = aggregate_membership(
            &db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION),
            pipeline,
            hint,
            "Failed to count and match indexed page candidates",
        )
        .await?;
        let facet = cursor
            .try_next()
            .await
            .or_query_error("Failed to read indexed page/count batch")?
            .ok_or_else(|| internal_error("Missing indexed page/count batch".to_owned()))?;
        result.count = facet_total(&facet)?;
        let mut ids = facet
            .get_array("ids")
            .map_err(|_| internal_error("Missing indexed candidate IDs".to_owned()))?
            .iter()
            .map(|row| {
                row.as_document()
                    .and_then(|doc| doc.get_str("_id").ok())
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        internal_error("Search candidate is missing resource_id".to_owned())
                    })
            })
            .collect::<StorageResult<Vec<_>>>()?;
        let bounds = IdBounds::from_boundary(boundary.as_ref())?;
        ids.retain(|id| bounds.contains(id));
        result.ids =
            Self::select_live_page(db, resource_filter, ids, *direction, *offset, *limit, None)
                .await?;
        Ok(false)
    }

    /// Select a live top-k after indexed matching. Bounds restrict pages only.
    async fn select_live_page(
        db: &mongodb::Database,
        resource_filter: &Document,
        ids: Vec<String>,
        direction: i32,
        offset: u32,
        limit: usize,
        boundary: Option<&Document>,
    ) -> StorageResult<Vec<String>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut filters = vec![resource_filter.clone(), doc! { "id": { "$in": ids } }];
        if let Some(boundary) = boundary {
            filters.push(boundary.clone());
        }
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        collect_documents(
            resources
                .find(doc! { "$and": filters })
                .search_deadline()?
                .projection(doc! { "_id": 0, "id": 1 })
                .sort(doc! { "id": direction })
                .limit(retained_page_limit(offset, limit)?)
                .await
                .or_query_error("Failed to select live page candidates")?,
        )
        .await?
        .into_iter()
        .map(|document| {
            document
                .get_str("id")
                .map(str::to_owned)
                .map_err(|_| internal_error("Live candidate is missing id".to_owned()))
        })
        .collect()
    }

    async fn match_batch(
        &self,
        db: &mongodb::Database,
        resource_filter: &Document,
        selection: &BatchSelection,
        batch: &[String],
        result: &mut BatchMatches,
    ) -> StorageResult<bool> {
        search_deadline::check()?;
        if batch.is_empty() {
            return Ok(false);
        }
        if matches!(selection, BatchSelection::EstimatedCount) {
            result.count += self.count_estimated_batch(db, batch).await?;
            return Ok(false);
        }
        if matches!(selection, BatchSelection::EstimatedPageAndCount { .. }) {
            return self
                .match_estimated_page_batch(db, resource_filter, selection, batch, result)
                .await;
        }
        let mut ids = Self::remaining_candidates(db, batch, &self.remaining).await?;
        if !self.missing.is_empty() {
            let mut candidates = ids.into_iter().collect();
            filter_missing_candidates(db, &mut candidates, &self.missing, true).await?;
            ids = candidates.into_iter().collect();
        }
        if ids.is_empty() {
            return Ok(false);
        }
        if let BatchSelection::BoundedPage {
            direction,
            offset,
            limit,
            boundary,
        } = selection
        {
            result.ids = Self::select_live_page(
                db,
                resource_filter,
                ids,
                *direction,
                *offset,
                *limit,
                boundary.as_ref(),
            )
            .await?;
            return Ok(false);
        }
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let count_only = match selection {
            BatchSelection::Count => true,
            BatchSelection::PageAndCount {
                boundary: Some(boundary),
                ..
            } => {
                // A batch outside the page bounds still contributes its full live count.
                let bounds = IdBounds::from_boundary(Some(boundary))?;
                !ids.iter().any(|id| bounds.contains(id))
            }
            _ => false,
        };
        let candidates = ids.len();
        let live_filter = doc! { "$and": [resource_filter.clone(), { "id": { "$in": ids } }] };
        // The batch bounds `id`, so an id-led index answers with one seek per
        // candidate. Left to itself the planner can choose the type-scan
        // index, whose `last_updated` key sits before `id`, and walk every
        // live row of the type to find a batch of old resources; it did so in
        // 329 of 467 unhinted counts and pages (#2601). The liveness index
        // holds `is_deleted` before `id`, so the check reads no document;
        // a rejected hint runs again on the identity index. A count or a
        // counted page takes it only for a scope-only `resource_filter`.
        if count_only {
            // Seed IDs are globally deduplicated and resource identity is
            // unique within tenant/type. Count live matches server-side;
            // returning their IDs would add transfer without new information.
            result.count += with_hint_fallback(candidate_count_hint(resource_filter), |hint| {
                let count = resources.count_documents(live_filter.clone());
                match hint {
                    Some(hint) => count.hint(hint),
                    None => count,
                }
            })
            .await?
            .or_query_error("Failed to count live candidates")?;
            return Ok(false);
        }
        if let BatchSelection::PageAndCount {
            direction,
            offset,
            limit,
            boundary,
        } = selection
        {
            // Count every live match, but transfer only the batch's best page
            // IDs. An ID outside a batch's top k cannot enter the global top k.
            // Project before the facet so it never buffers resource bodies;
            // its input is bounded by the candidate row and BSON budgets.
            let limit = retained_page_limit(*offset, *limit)?;
            let mut page_stages = Vec::new();
            if let Some(boundary) = boundary {
                page_stages.push(doc! { "$match": boundary.clone() });
            }
            page_stages.extend([
                doc! { "$sort": { "id": *direction } },
                doc! { "$limit": limit },
            ]);
            let pipeline = vec![
                doc! { "$match": live_filter },
                doc! { "$project": { "_id": 0, "id": 1 } },
                doc! { "$facet": {
                    "total": [{ "$count": "n" }],
                    "page": page_stages,
                } },
            ];
            let mut cursor = with_hint_fallback(candidate_count_hint(resource_filter), |hint| {
                let aggregate = resources.aggregate(pipeline.clone());
                match hint {
                    Some(hint) => aggregate.hint(hint),
                    None => aggregate,
                }
            })
            .await?
            .or_query_error("Failed to count and select live candidates")?;
            let facet = cursor
                .try_next()
                .await
                .or_query_error("Failed to read counted candidate page")?
                .ok_or_else(|| internal_error("Missing counted candidate page".to_owned()))?;
            result.count = facet_total(&facet)?;
            result.ids = facet
                .get_array("page")
                .map_err(|_| internal_error("Missing candidate page".to_owned()))?
                .iter()
                .map(|row| {
                    row.as_document()
                        .and_then(|doc| doc.get_str("id").ok())
                        .map(str::to_owned)
                        .ok_or_else(|| internal_error("Live candidate is missing id".to_owned()))
                })
                .collect::<StorageResult<Vec<_>>>()?;
            return Ok(false);
        }
        let mut cursor = with_hint_fallback(liveness_hint(), |hint| {
            let find = resources
                .find(live_filter.clone())
                .projection(doc! { "_id": 0, "id": 1 })
                .batch_size(super::in_reply_rows(candidates));
            match hint {
                Some(hint) => find.hint(hint),
                None => find,
            }
        })
        .await?
        .or_query_error("Failed to validate live candidates")?;
        let mut live = HashSet::new();
        while cursor
            .advance()
            .await
            .or_query_error("Failed to read live candidate")?
        {
            let document = cursor
                .deserialize_current()
                .or_query_error("Invalid live candidate")?;
            let id = document
                .get_str("id")
                .map_err(|_| internal_error("Live candidate is missing id".to_owned()))?;
            live.insert(id.to_owned());
        }
        // Finds need not preserve order. Follow the deduplicated seed stream.
        for id in batch.iter().filter(|id| live.contains(id.as_str())) {
            result.count += 1;
            if let BatchSelection::Page { offset, limit, .. } = selection {
                if result.count > u64::from(*offset) {
                    result.ids.push(id.clone());
                }
                if result.ids.len() >= *limit {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
use super::search_access::hint_rejected;

#[cfg(test)]
mod candidate_tests {
    use super::*;

    #[test]
    fn resource_pipeline_hints_preserve_id_order_with_missing_metadata() {
        use super::super::super::schema::{RESOURCES_IDENTITY_INDEX, RESOURCES_MISSING_INDEX};

        let scope = doc! {
            "tenant_id": "tenant", "resource_type": "Observation", "is_deleted": false,
        };
        for (name, condition, metadata_hint) in [
            ("ordinary", doc! {}, false),
            (
                "recorded missing",
                doc! { "missing_params": "method" },
                true,
            ),
            (
                "old resource",
                doc! { "missing_params": { "$exists": false } },
                true,
            ),
            (
                "backward compatible missing",
                doc! { "$or": [
                    { "missing_params": "method" },
                    { "missing_params": { "$exists": false } },
                ] },
                true,
            ),
        ] {
            let filter = doc! { "$and": [scope.clone(), condition] };
            for (sort, expected_hint) in [
                (Some(doc! { "id": 1 }), Some(RESOURCES_IDENTITY_INDEX)),
                (Some(doc! { "id": -1 }), Some(RESOURCES_IDENTITY_INDEX)),
                (
                    Some(doc! { "last_updated": 1, "id": 1 }),
                    metadata_hint.then_some(RESOURCES_MISSING_INDEX),
                ),
                (
                    Some(doc! { "last_updated": -1, "id": -1 }),
                    metadata_hint.then_some(RESOURCES_MISSING_INDEX),
                ),
                (None, metadata_hint.then_some(RESOURCES_MISSING_INDEX)),
            ] {
                let pipeline = SearchFilterPlan::ResourceLookups {
                    index_filter: None,
                    stages: Vec::new(),
                }
                .pipeline(filter.clone(), sort.clone(), None)
                .unwrap();
                assert_eq!(pipeline.collection, MongoBackend::RESOURCES_COLLECTION);
                assert_eq!(
                    pipeline.hint,
                    expected_hint.map(|name| Hint::Name(name.to_owned())),
                    "{name}, sort={sort:?}",
                );
                assert_eq!(pipeline.stages[0], doc! { "$match": filter.clone() });
                if let Some(sort) = sort {
                    assert_eq!(pipeline.stages[1], doc! { "$sort": sort });
                }
            }
        }
    }

    #[test]
    fn totals_accept_nonnegative_bson_integers_and_reject_malformed_results() {
        for value in [Bson::Int32(0), Bson::Int32(17), Bson::Int64(i64::MAX)] {
            let expected = match value {
                Bson::Int32(value) => value as u64,
                Bson::Int64(value) => value as u64,
                _ => unreachable!(),
            };
            assert_eq!(
                parse_total(&doc! { "n": value.clone() }, "n").unwrap(),
                expected
            );
            assert_eq!(
                facet_total(&doc! { "total": [{ "n": value }] }).unwrap(),
                expected
            );
        }
        assert_eq!(facet_total(&doc! { "total": [] }).unwrap(), 0);
        for value in [
            Bson::Int32(-1),
            Bson::Int64(-1),
            Bson::Double(1.0),
            Bson::String("1".into()),
            Bson::Null,
        ] {
            assert!(parse_total(&doc! { "n": value.clone() }, "n").is_err());
            assert!(facet_total(&doc! { "total": [{ "n": value }] }).is_err());
        }
        assert!(parse_total(&doc! {}, "n").is_err());
        for document in [
            doc! {},
            doc! { "total": 0 },
            doc! { "total": [0] },
            doc! { "total": [{}] },
            doc! { "total": [{"n": 1}, {"n": 2}] },
        ] {
            assert!(facet_total(&document).is_err(), "{document:?}");
        }
    }

    #[test]
    fn candidate_counts_take_the_liveness_index_only_for_the_scope() {
        let scope = doc! {
            "tenant_id": "tenant", "resource_type": "Observation", "is_deleted": false,
        };
        assert_eq!(candidate_count_hint(&scope), liveness_hint());

        for extra in [
            doc! { "last_updated": { "$gt": "2026-01-01" } },
            doc! { "id": "a" },
            doc! { "fhir_version": "R4" },
            doc! { "missing_params": "method" },
        ] {
            let filter = doc! { "$and": [scope.clone(), extra] };
            assert_eq!(candidate_count_hint(&filter), None, "{filter:?}");
        }
    }

    #[test]
    fn retained_page_limits_check_arithmetic_and_bson_range() {
        assert_eq!(retained_page_size(4097, 21).unwrap(), 4118);
        assert_eq!(retained_page_limit(4097, 21).unwrap(), 4118);
        assert!(retained_page_size(1, usize::MAX).is_err());
        assert!(retained_page_limit(1, usize::MAX).is_err());
        if usize::BITS == 64 {
            assert!(retained_page_limit(0, usize::MAX).is_err());
        }
    }

    #[test]
    fn page_bounds_keep_both_strict_cursor_limits() {
        let boundary = doc! { "id": { "$gt": "b", "$lt": "d" } };
        let bounds = IdBounds::from_boundary(Some(&boundary)).unwrap();
        for (id, expected) in [
            ("a", false),
            ("b", false),
            ("c", true),
            ("d", false),
            ("e", false),
        ] {
            assert_eq!(bounds.contains(id), expected, "{id}");
        }
        assert!(IdBounds::from_boundary(None).unwrap().contains("anything"));
        assert!(IdBounds::from_boundary(Some(&doc! { "id": "invalid" })).is_err());
    }

    #[test]
    fn execution_plan_total_decision_table() {
        use crate::types::{SearchValue, SortDirective, TotalMode};
        use PageTotalExecution::{Accurate, Estimated, Separate};
        let cases = [
            (
                "exact first",
                TotalMode::Accurate,
                false,
                "_id",
                0,
                20,
                false,
                Accurate,
            ),
            (
                "exact low offset",
                TotalMode::Accurate,
                false,
                "_id",
                20,
                20,
                false,
                Accurate,
            ),
            (
                "exact memory edge",
                TotalMode::Accurate,
                false,
                "_id",
                9979,
                20,
                false,
                Accurate,
            ),
            (
                "exact past edge",
                TotalMode::Accurate,
                false,
                "_id",
                9980,
                20,
                false,
                Separate,
            ),
            (
                "cursor overrides deep offset",
                TotalMode::Accurate,
                false,
                "-_id",
                40097,
                20,
                true,
                Accurate,
            ),
            (
                "default sort",
                TotalMode::Accurate,
                false,
                "",
                0,
                20,
                false,
                Separate,
            ),
            (
                "timestamp sort",
                TotalMode::Accurate,
                false,
                "_lastUpdated",
                0,
                20,
                false,
                Separate,
            ),
            (
                "parameter sort",
                TotalMode::Accurate,
                false,
                "date",
                0,
                20,
                false,
                Separate,
            ),
            (
                "estimate combined",
                TotalMode::Estimate,
                true,
                "_id",
                4097,
                20,
                false,
                Estimated,
            ),
            (
                "estimate deep",
                TotalMode::Estimate,
                true,
                "_id",
                10000,
                20,
                false,
                Separate,
            ),
            (
                "estimate fallback",
                TotalMode::Estimate,
                false,
                "_id",
                0,
                20,
                false,
                Separate,
            ),
            (
                "none",
                TotalMode::None,
                false,
                "_id",
                0,
                20,
                false,
                Separate,
            ),
            (
                "zero count",
                TotalMode::Accurate,
                false,
                "_id",
                9998,
                0,
                false,
                Accurate,
            ),
            (
                "large count",
                TotalMode::Accurate,
                false,
                "_id",
                0,
                u32::MAX,
                false,
                Separate,
            ),
        ];
        for (name, total, eligible, sort, offset, count, cursor, expected) in cases {
            let mut query = SearchQuery::new("Observation").with_count(count);
            query.total = Some(total);
            query.offset = Some(offset);
            if !sort.is_empty() {
                query.sort.push(SortDirective::parse(sort));
            }
            if cursor {
                query.cursor = Some("validated-cursor".into());
            }
            query.parameters = ["code", "status"]
                .into_iter()
                .map(|name| SearchParameter {
                    name: name.into(),
                    param_type: SearchParamType::Token,
                    modifier: None,
                    values: vec![SearchValue::eq("value")],
                    chain: vec![],
                    components: vec![],
                })
                .collect();
            let facts = ExecutionFacts {
                index_estimate_eligible: eligible,
                adaptive_offset_enabled: true,
            };
            let plan = plan_execution(&query, facts);
            assert_eq!(plan.page_total, expected, "{name}");
            assert_eq!(
                plan.filter_purpose,
                if expected == Separate {
                    SearchFilterPurpose::Page
                } else {
                    SearchFilterPurpose::Count
                },
                "{name}"
            );
            assert!(
                matches!(facts.count_selection(), BatchSelection::EstimatedCount) == eligible,
                "{name}"
            );
            let boundary = Some(doc! {"id":{"$gt":"m"}});
            match (
                expected,
                plan.page_selection(-1, offset, 21, boundary.clone()),
            ) {
                (
                    Accurate,
                    BatchSelection::PageAndCount {
                        direction,
                        offset: got_offset,
                        limit,
                        boundary: got_boundary,
                    },
                )
                | (
                    Estimated,
                    BatchSelection::EstimatedPageAndCount {
                        direction,
                        offset: got_offset,
                        limit,
                        boundary: got_boundary,
                    },
                ) => {
                    assert_eq!(
                        (direction, got_offset, limit, got_boundary),
                        (-1, offset, 21, boundary),
                        "{name}"
                    );
                }
                (
                    Separate,
                    BatchSelection::Page {
                        direction,
                        offset: got_offset,
                        limit,
                    },
                ) => {
                    assert_eq!((direction, got_offset, limit), (-1, offset, 21), "{name}");
                }
                _ => panic!("{name}: wrong batch selection"),
            }
        }
    }

    #[test]
    fn estimate_summary_and_single_filter_keep_their_existing_execution() {
        use crate::types::{IncludeDirective, SearchValue, SortDirective, SummaryMode, TotalMode};
        let mut query = SearchQuery::new("Observation")
            .with_sort(SortDirective::parse("_id"))
            .with_parameter(SearchParameter {
                name: "status".into(),
                param_type: SearchParamType::Token,
                modifier: None,
                values: vec![SearchValue::eq("final")],
                chain: vec![],
                components: vec![],
            });
        query.total = Some(TotalMode::Estimate);
        let facts = || ExecutionFacts {
            index_estimate_eligible: true,
            adaptive_offset_enabled: true,
        };
        assert_eq!(
            plan_execution(&query, facts()).page_total,
            PageTotalExecution::Separate
        );
        query.summary = Some(SummaryMode::Count);
        assert_eq!(
            plan_execution(&query, facts()).page_total,
            PageTotalExecution::EstimateOnly
        );
        query.includes.push(IncludeDirective {
            include_type: crate::types::IncludeType::Include,
            source_type: "Observation".into(),
            search_param: "subject".into(),
            target_type: None,
            iterate: false,
        });
        assert_eq!(
            plan_execution(&query, facts()).page_total,
            PageTotalExecution::Separate
        );
        query.includes.clear();
        assert_eq!(
            plan_execution(
                &query,
                ExecutionFacts {
                    index_estimate_eligible: false,
                    adaptive_offset_enabled: true
                }
            )
            .page_total,
            PageTotalExecution::Separate
        );
    }

    #[test]
    fn no_total_page_policy_has_explicit_query_boundaries() {
        use crate::types::{SortDirective, TotalMode};
        use NoTotalPagePolicy::{SampleSelectivity, Streaming};

        #[derive(Clone, Copy)]
        struct Case {
            name: &'static str,
            offset: u32,
            count: Option<u32>,
            sort: &'static str,
            total: Option<TotalMode>,
            cursor: bool,
            expected: NoTotalPagePolicy,
        }
        let base = Case {
            name: "regression offset",
            offset: 4097,
            count: Some(20),
            sort: "_id",
            total: None,
            cursor: false,
            expected: SampleSelectivity,
        };
        let cases = [
            base,
            Case {
                name: "first",
                offset: 0,
                expected: Streaming,
                ..base
            },
            Case {
                name: "low offset",
                offset: 20,
                expected: Streaming,
                ..base
            },
            Case {
                name: "window edge",
                offset: 256,
                expected: Streaming,
                ..base
            },
            Case {
                name: "eligible offset",
                offset: 257,
                ..base
            },
            Case {
                name: "descending",
                sort: "-_id",
                ..base
            },
            Case {
                name: "explicit no total",
                total: Some(TotalMode::None),
                ..base
            },
            Case {
                name: "exact",
                total: Some(TotalMode::Accurate),
                expected: Streaming,
                ..base
            },
            Case {
                name: "estimate",
                total: Some(TotalMode::Estimate),
                expected: Streaming,
                ..base
            },
            Case {
                name: "cursor overrides offset",
                cursor: true,
                expected: Streaming,
                ..base
            },
            Case {
                name: "default sort",
                sort: "",
                expected: Streaming,
                ..base
            },
            Case {
                name: "timestamp sort",
                sort: "_lastUpdated",
                expected: Streaming,
                ..base
            },
            Case {
                name: "parameter sort",
                sort: "date",
                expected: Streaming,
                ..base
            },
            Case {
                name: "memory edge",
                offset: 9979,
                ..base
            },
            Case {
                name: "over memory edge",
                offset: 9980,
                expected: Streaming,
                ..base
            },
            Case {
                name: "deep offset",
                offset: 10000,
                expected: Streaming,
                ..base
            },
            Case {
                name: "maximum offset",
                offset: u32::MAX,
                expected: Streaming,
                ..base
            },
            Case {
                name: "maximum count",
                count: Some(u32::MAX),
                expected: Streaming,
                ..base
            },
            Case {
                name: "default count fits",
                offset: 9899,
                count: None,
                ..base
            },
            Case {
                name: "default count exceeds",
                offset: 9900,
                count: None,
                expected: Streaming,
                ..base
            },
            Case {
                name: "zero count normalizes",
                offset: 9998,
                count: Some(0),
                ..base
            },
        ];
        for case in cases {
            let mut query = SearchQuery::new("Observation");
            query.offset = Some(case.offset);
            query.count = case.count;
            query.total = case.total;
            if !case.sort.is_empty() {
                query.sort.push(SortDirective::parse(case.sort));
            }
            if case.cursor {
                query.cursor = Some("fixture-cursor".to_string());
            }
            assert_eq!(
                NoTotalPagePolicy::for_query(&query, SearchFilterPurpose::Page, 2),
                case.expected,
                "{}",
                case.name
            );
            assert_eq!(
                NoTotalPagePolicy::for_query(&query, SearchFilterPurpose::Count, 2),
                Streaming,
                "count execution must stay unchanged: {}",
                case.name
            );
        }
        let mut query = SearchQuery::new("Observation").with_count(20);
        query.offset = Some(4097);
        query.sort.push(SortDirective::parse("_id"));
        for indexed_predicates in [0, 1] {
            assert_eq!(
                NoTotalPagePolicy::for_query(&query, SearchFilterPurpose::Page, indexed_predicates),
                Streaming,
                "single-filter ordered reads must stay unchanged"
            );
        }
        query.sort.push(SortDirective::parse("_lastUpdated"));
        assert_eq!(
            NoTotalPagePolicy::for_query(&query, SearchFilterPurpose::Page, 2),
            Streaming,
            "compound sorting must stay unchanged"
        );
    }

    #[test]
    fn no_total_page_policy_requires_a_complete_sparse_live_sample() {
        for (name, sample, bounded) in [
            ("unknown", None, false),
            (
                "dense date range",
                Some(PageSample {
                    candidates: 256,
                    live_matches: 256,
                }),
                false,
            ),
            (
                "dense status and date",
                Some(PageSample {
                    candidates: 256,
                    live_matches: 240,
                }),
                false,
            ),
            (
                "moderate intersection",
                Some(PageSample {
                    candidates: 256,
                    live_matches: 64,
                }),
                false,
            ),
            (
                "sparse boundary",
                Some(PageSample {
                    candidates: 256,
                    live_matches: 16,
                }),
                true,
            ),
            (
                "above sparse boundary",
                Some(PageSample {
                    candidates: 256,
                    live_matches: 17,
                }),
                false,
            ),
            (
                "empty sample is only a planning fact",
                Some(PageSample {
                    candidates: 256,
                    live_matches: 0,
                }),
                true,
            ),
            (
                "incomplete sample",
                Some(PageSample {
                    candidates: 255,
                    live_matches: 0,
                }),
                false,
            ),
            (
                "invalid oversized sample",
                Some(PageSample {
                    candidates: 257,
                    live_matches: 0,
                }),
                false,
            ),
            (
                "invalid match count",
                Some(PageSample {
                    candidates: 256,
                    live_matches: u64::MAX,
                }),
                false,
            ),
        ] {
            assert_eq!(
                NoTotalPagePolicy::SampleSelectivity.use_bounded(sample),
                bounded,
                "{name}"
            );
            assert!(
                !NoTotalPagePolicy::Streaming.use_bounded(sample),
                "ineligible query: {name}"
            );
        }
    }

    #[tokio::test]
    async fn misleading_samples_and_cached_decisions_preserve_live_offset_pages() {
        use crate::backends::mongodb::MongoBackendConfig;
        use testcontainers::ImageExt;
        use testcontainers::runners::AsyncRunner;
        // Standalone is enough: this test performs no transactions.
        let (uri, _container) = match std::env::var("HFS_TEST_MONGODB_URL") {
            Ok(uri) => (uri, None),
            Err(_) => match testcontainers_modules::mongo::Mongo::default()
                .with_tag("9.0.8")
                .with_env_var("MONGO_TCMALLOC_PER_CPU_CACHE_SIZE_BYTES", "10485760")
                .start()
                .await
            {
                Ok(container) => {
                    let host = container.get_host().await.unwrap();
                    let port = container.get_host_port_ipv4(27017).await.unwrap();
                    (format!("mongodb://{host}:{port}"), Some(container))
                }
                Err(error) => {
                    super::execution_tests::skip_or_fail(
                        "sample-bias test",
                        &format!("no HFS_TEST_MONGODB_URL or Docker ({error})"),
                    );
                    return;
                }
            },
        };
        let backend = MongoBackend::new(MongoBackendConfig {
            connection_string: uri,
            database_name: format!("hfs_adaptive_bias_{}", uuid::Uuid::new_v4().simple()),
            ..Default::default()
        })
        .unwrap();
        backend.init_schema().await.unwrap();
        backend.wait_for_search_index_build().await;
        let db = backend.get_database().await.unwrap();
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let index = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        const ROWS: usize = 12_000;
        const DELETED_PREFIX: usize = 256;
        let index_row = |id: &str, parameter: &str, value: &str| {
            doc! {
                "tenant_id":"bias", "resource_type":"Observation", "resource_id":id,
                "param_name":parameter,"value_token_code":value,
            }
        };
        for start in (0..ROWS).step_by(500) {
            let mut bodies = Vec::new();
            let mut indexes = Vec::new();
            for number in start..(start + 500).min(ROWS) {
                let id = format!("r{number:05}");
                bodies.push(doc! {"tenant_id":"bias", "resource_type":"Observation",
                "id":&id, "is_deleted":number<DELETED_PREFIX});
                indexes.push(index_row(&id, "code", "base"));
                indexes.push(index_row(&id, "status", "final"));
            }
            resources.insert_many(bodies).await.unwrap();
            index.insert_many(indexes).await.unwrap();
        }
        resources.insert_many([
            doc! {"tenant_id":"other", "resource_type":"Observation", "id":"foreign", "is_deleted":false},
            doc! {"tenant_id":"bias", "resource_type":"Patient", "id":"wrongtype", "is_deleted":false},
        ]).await.unwrap();
        for id in ["foreign", "missing", "wrongtype", "r00000"] {
            index
                .insert_many([
                    index_row(id, "code", "base"),
                    index_row(id, "status", "final"),
                ])
                .await
                .unwrap();
        }
        let driver = doc! {"tenant_id":"bias","resource_type":"Observation","param_name":"code","value_token_code":"base"};
        let remaining = doc! {"tenant_id":"bias","resource_type":"Observation","param_name":"status","value_token_code":"final"};
        let resource_filter =
            doc! {"tenant_id":"bias","resource_type":"Observation","is_deleted":false};
        let key_for = |filter: &Document| {
            ProbeKey::new(
                db.name(),
                "search_index",
                "bias",
                "Observation",
                filter,
                None,
                true,
                10_001,
                &Bson::Null,
            )
            .unwrap()
        };
        let cache_key = ProbeKey::offset_page(&key_for(&driver), &[key_for(&remaining)]).unwrap();
        let cache = ProbeCache::default();
        let plan = BatchedIndexPlan {
            driver: driver.into(),
            remaining: vec![remaining.into()],
            page_policy: NoTotalPagePolicy::SampleSelectivity,
            page_cache: Some((cache.clone(), cache_key.clone())),
            probe_timeout: Duration::from_millis(DEFAULT_PROBE_TIMEOUT_MS),
            missing: Vec::new(),
        };
        for direction in [1, -1] {
            let mut ordered: Vec<_> = (DELETED_PREFIX..ROWS).map(|n| format!("r{n:05}")).collect();
            if direction == -1 {
                ordered.reverse();
            }
            let expected: Vec<_> = ordered.iter().skip(4097).take(21).cloned().collect();
            // Only the fixture is sorted, to guarantee a misleading first sample.
            // Production sampling uses the unsorted grouped cursor.
            let mut stages = plan.seed_pipeline(None, None);
            stages.push(doc! {"$sort":{"_id":1}});
            let mut cursor = index.aggregate(stages).batch_size(4096).await.unwrap();
            let mut sample = Vec::new();
            for _ in 0..PAGE_CANDIDATE_BATCH_ROWS {
                let row = cursor.try_next().await.unwrap().unwrap();
                sample.push(row.get_str("_id").unwrap().to_string());
            }
            let mut validated = BatchMatches {
                count: 0,
                ids: Vec::new(),
            };
            plan.match_batch(
                &db,
                &resource_filter,
                &BatchSelection::Page {
                    direction,
                    offset: 0,
                    limit: 257,
                },
                &sample,
                &mut validated,
            )
            .await
            .unwrap();
            assert_eq!(validated.count, 0, "the sample must actually be misleading");
            assert!(plan.page_policy.use_bounded(Some(PageSample {
                candidates: 256,
                live_matches: 0
            })));
            let result = plan
                .consume_batches(
                    &db,
                    &resource_filter,
                    cursor,
                    BatchSelection::BoundedPage {
                        direction,
                        offset: 4097,
                        limit: 21,
                        boundary: None,
                    },
                    validated.ids,
                )
                .await
                .unwrap();
            assert_eq!(
                result.ids, expected,
                "zero sample must continue the cursor, direction={direction}"
            );
            for decision in [OffsetPageDecision::Bounded, OffsetPageDecision::Streaming] {
                cache.remember_page_decision(cache_key.clone(), decision);
                let result = plan
                    .execute(
                        &db,
                        resource_filter.clone(),
                        None,
                        BatchSelection::Page {
                            direction,
                            offset: 4097,
                            limit: 21,
                        },
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    result.ids, expected,
                    "cached {decision:?}, direction={direction}"
                );
            }
        }
        let total = plan
            .execute(&db, resource_filter, None, BatchSelection::Count)
            .await
            .unwrap();
        assert_eq!(total.count, (ROWS - DELETED_PREFIX) as u64);
        db.drop().await.unwrap();
    }

    #[test]
    fn remaining_order_uses_informative_probes_and_keeps_inconclusive_fallback() {
        let counts = [None, Some(37), Some(10_001), Some(3), Some(37)];
        assert_eq!(candidate_driver(&counts), Some(3));
        assert_eq!(remaining_filter_order(&counts, 3, true), vec![1, 4, 2, 0]);
        let counts = [Some(10_001), None, Some(10_001), None];
        assert_eq!(candidate_driver(&counts), None);
        assert_eq!(remaining_filter_order(&counts, 2, false), vec![0, 1, 3]);
        assert_eq!(
            remaining_filter_order(&[None], 0, false),
            Vec::<usize>::new()
        );
    }

    #[test]
    fn tightening_page_bounds_preserves_global_cursor_pages() {
        let all: Vec<_> = (0..1400)
            .filter(|n| n % 7 != 0)
            .map(|n| format!("r{n:04}"))
            .collect();
        for direction in [1, -1] {
            for cursor_operator in ["$gt", "$lt"] {
                for retained in [1, 21, 301, 1500] {
                    let original = BatchSelection::PageAndCount {
                        direction,
                        offset: 0,
                        limit: retained,
                        boundary: Some(doc! { "id": { cursor_operator: "r0700" } }),
                    };
                    let mut page = PageIds {
                        ids: BTreeSet::new(),
                        direction,
                        limit: retained,
                    };
                    for batch in all.chunks(37).rev() {
                        let constrained = page.constrain(&original).unwrap();
                        let BatchSelection::PageAndCount {
                            boundary: Some(boundary),
                            ..
                        } = constrained
                        else {
                            panic!("combined cursor boundary must be preserved");
                        };
                        let bounds = boundary.get_document("id").unwrap();
                        let mut eligible: Vec<_> = batch
                            .iter()
                            .filter(|id| {
                                bounds
                                    .get_str("$gt")
                                    .ok()
                                    .is_none_or(|bound| id.as_str() > bound)
                                    && bounds
                                        .get_str("$lt")
                                        .ok()
                                        .is_none_or(|bound| id.as_str() < bound)
                            })
                            .cloned()
                            .collect();
                        eligible.sort();
                        if direction == -1 {
                            eligible.reverse();
                        }
                        eligible.truncate(retained);
                        page.extend(eligible);
                    }
                    let mut expected: Vec<_> = all
                        .iter()
                        .filter(|id| {
                            if cursor_operator == "$gt" {
                                id.as_str() > "r0700"
                            } else {
                                id.as_str() < "r0700"
                            }
                        })
                        .cloned()
                        .collect();
                    if direction == -1 {
                        expected.reverse();
                    }
                    expected.truncate(retained);
                    assert_eq!(page.into_ids(), expected);
                }
            }
        }
    }

    #[test]
    fn combined_page_retains_only_the_requested_extreme_ids() {
        for direction in [1, -1] {
            let mut page = PageIds {
                ids: BTreeSet::new(),
                direction,
                limit: 3,
            };
            for ids in [vec!["d", "a"], vec!["g", "b", "f"], vec!["c", "e", "a"]] {
                page.extend(ids.into_iter().map(str::to_owned).collect());
                assert!(page.ids.len() <= 3);
            }
            assert_eq!(
                page.into_ids(),
                if direction == 1 {
                    vec!["a", "b", "c"]
                } else {
                    vec!["g", "f", "e"]
                }
            );
        }
    }

    #[test]
    fn combined_pages_bound_offset_memory() {
        assert!(combined_page_fits(0, 21));
        assert!(combined_page_fits(257, 38));
        assert!(combined_page_fits(9_979, 21));
        assert!(!combined_page_fits(9_980, 21));
        assert!(!combined_page_fits(u32::MAX, 21));
        assert!(!combined_page_fits(1, usize::MAX));
    }

    #[test]
    fn combined_page_is_bounded_across_unordered_batches() {
        let count = COUNT_CANDIDATE_BATCH_ROWS * 3 + 1;
        let ids: Vec<_> = (0..count)
            .step_by(2)
            .chain((1..count).step_by(2))
            .map(|number| format!("r{number:05}"))
            .collect();
        for direction in [1, -1] {
            for limit in [1, 20, 100, 1000, count + 1] {
                let mut page = PageIds {
                    ids: BTreeSet::new(),
                    direction,
                    limit,
                };
                for batch in ids.chunks(COUNT_CANDIDATE_BATCH_ROWS).rev() {
                    // The server returns only each batch's top k IDs.
                    let mut batch_page = batch.to_vec();
                    batch_page.sort();
                    if direction == -1 {
                        batch_page.reverse();
                    }
                    batch_page.truncate(limit);
                    page.extend(batch_page);
                    assert!(page.ids.len() <= limit);
                }
                let mut expected = ids.clone();
                expected.sort();
                if direction == -1 {
                    expected.reverse();
                }
                expected.truncate(limit);
                assert_eq!(page.into_ids(), expected);
            }
        }
    }

    #[test]
    fn batched_plan_cannot_silently_execute_as_a_database_pipeline() {
        let plan = SearchFilterPlan::BatchedIndex(BatchedIndexPlan {
            driver: doc! { "param_name": "code" }.into(),
            remaining: Vec::new(),
            page_policy: NoTotalPagePolicy::Streaming,
            page_cache: None,
            probe_timeout: Duration::from_millis(DEFAULT_PROBE_TIMEOUT_MS),
            missing: Vec::new(),
        });
        assert!(
            plan.pipeline(doc! { "is_deleted": false }, None, None)
                .is_err()
        );
    }

    #[test]
    fn batch_seed_deduplicates_before_streaming_in_cursor_order() {
        let predicate =
            doc! { "tenant_id": "tenant", "resource_type": "Observation", "param_name": "code" };
        let plan = BatchedIndexPlan {
            driver: predicate.clone().into(),
            remaining: Vec::new(),
            page_policy: NoTotalPagePolicy::Streaming,
            page_cache: None,
            probe_timeout: Duration::from_millis(DEFAULT_PROBE_TIMEOUT_MS),
            missing: Vec::new(),
        };
        for (direction, operator) in [(1, "$gt"), (-1, "$lt")] {
            let boundary = doc! { "resource_id": { operator: "o0256" } };
            let stages = plan.seed_pipeline(Some(boundary.clone()), Some(direction));
            assert_eq!(
                stages,
                vec![
                    doc! { "$match": { "$and": [predicate.clone(), boundary] } },
                    doc! { "$group": { "_id": "$resource_id" } },
                    doc! { "$sort": { "_id": direction } },
                ]
            );
        }
        assert_eq!(
            plan.seed_pipeline(None, Some(1))[0],
            doc! { "$match": predicate }
        );
    }

    #[test]
    fn count_seed_deduplicates_without_sorting() {
        let predicate = doc! { "param_name": "status" };
        let plan = BatchedIndexPlan {
            driver: predicate.clone().into(),
            remaining: Vec::new(),
            page_policy: NoTotalPagePolicy::Streaming,
            page_cache: None,
            probe_timeout: Duration::from_millis(DEFAULT_PROBE_TIMEOUT_MS),
            missing: Vec::new(),
        };
        assert_eq!(
            plan.seed_pipeline(None, None),
            vec![
                doc! { "$match": predicate },
                doc! { "$group": { "_id": "$resource_id" } },
            ]
        );
    }

    #[test]
    fn driver_uses_smallest_bounded_probe_regardless_of_parameter_order() {
        assert_eq!(
            candidate_driver(&[Some(10_001), Some(3_260), Some(8_000)]),
            Some(1)
        );
        assert_eq!(
            candidate_driver(&[Some(3_260), Some(100), Some(10_001)]),
            Some(1)
        );
        assert_eq!(candidate_driver(&[Some(10_001), Some(10_001)]), None);
        assert_eq!(candidate_driver(&[Some(10_000)]), Some(0));
        assert_eq!(candidate_driver(&[]), None);
    }

    #[test]
    fn capped_predicates_drive_by_their_full_count() {
        assert_eq!(smallest_counted(&[Some(300_001), Some(60_001)]), Some(1));
        assert_eq!(smallest_counted(&[Some(60_001), Some(300_001)]), Some(0));
        assert_eq!(smallest_counted(&[None, Some(300_001), None]), None);
        assert_eq!(smallest_counted(&[Some(7), Some(7)]), Some(0));
        assert_eq!(smallest_counted(&[None, None]), None);
        assert_eq!(smallest_counted(&[]), None);
    }

    #[test]
    fn unknown_probes_do_not_hide_a_completed_selective_probe() {
        assert_eq!(candidate_driver(&[None, Some(3260), None]), Some(1));
        assert_eq!(candidate_driver(&[Some(3260), None]), Some(0));
        assert_eq!(candidate_driver(&[None, Some(10001)]), None);
        assert_eq!(candidate_driver(&[None, None]), None);
    }

    #[test]
    fn only_optional_probe_timeouts_are_treated_as_unknown() {
        let command_error = |code| {
            let command: mongodb::error::CommandError =
                mongodb::bson::from_document(doc! { "code": code, "errmsg": "test" }).unwrap();
            mongodb::error::Error::from(mongodb::error::ErrorKind::Command(command))
        };
        for code in [50, 89, 262] {
            assert_eq!(probe_count(Err(command_error(code))).unwrap(), None);
        }
        assert_eq!(probe_count(Ok(0)).unwrap(), Some(0));
        assert_eq!(probe_count(Ok(3260)).unwrap(), Some(3260));
        assert!(probe_count(Err(command_error(13))).is_err());
        assert!(probe_count(Err(command_error(91))).is_err());
        assert_eq!(
            probe_count(Err(mongodb::error::Error::from(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "network timeout"
            ))))
            .unwrap(),
            None
        );
        for kind in [
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::ConnectionRefused,
            std::io::ErrorKind::UnexpectedEof,
        ] {
            assert!(
                probe_count(Err(mongodb::error::Error::from(std::io::Error::new(
                    kind,
                    "not a timeout"
                ))))
                .is_err()
            );
        }
    }

    #[test]
    fn candidate_budget_deduplicates_and_refuses_excess_without_truncation() {
        let mut candidates = CandidateIds::default();
        assert!(candidates.insert("same"));
        let bytes = candidates.bson_bytes;
        assert!(candidates.insert("same"));
        assert_eq!(candidates.bson_bytes, bytes);
        for i in 1..MAX_CANDIDATE_ROWS {
            assert!(candidates.insert(&i.to_string()));
        }
        assert!(!candidates.insert("overflow"));
        assert_eq!(candidates.ids.len(), MAX_CANDIDATE_ROWS as usize);
    }

    #[test]
    fn candidate_budget_also_bounds_bson_size() {
        let mut candidates = CandidateIds::default();
        assert!(candidates.insert(&"x".repeat(MAX_CANDIDATE_BYTES - 16)));
        assert!(!candidates.insert("y"));
    }

    #[test]
    fn candidate_pages_and_counts_preserve_resource_and_cursor_constraints() {
        let live = doc! { "tenant_id": "t", "resource_type": "Observation",
        "is_deleted": false, "id": { "$gt": "p0" } };
        for ids in [vec!["p1".to_owned()], vec![]] {
            for sort in [None, Some(doc! { "id": -1 })] {
                let SearchPipeline {
                    collection, stages, ..
                } = SearchFilterPlan::CandidateIds(ids.clone())
                    .pipeline(live.clone(), sort.clone(), None)
                    .unwrap();
                assert_eq!(collection, MongoBackend::RESOURCES_COLLECTION);
                assert_eq!(
                    stages[0],
                    doc! { "$match": { "$and": [
                        live.clone(), { "id": { "$in": &ids } },
                    ] } }
                );
                assert_eq!(stages.len(), if sort.is_some() { 2 } else { 1 });
                if let Some(sort) = sort {
                    assert_eq!(stages[1], doc! { "$sort": sort });
                }
            }
        }
    }
}

#[cfg(test)]
mod index_intersection_tests {
    use super::*;

    fn date_predicate(raw: &str) -> IndexPredicate {
        date_predicate_with(raw, true)
    }

    fn date_predicate_with(raw: &str, date_end_ready: bool) -> IndexPredicate {
        let parameter = SearchParameter {
            name: "date".to_owned(),
            param_type: SearchParamType::Date,
            modifier: None,
            values: vec![crate::types::SearchValue::parse(raw)],
            chain: vec![],
            components: vec![],
        };
        let mut filter =
            doc! { "tenant_id": "t", "resource_type": "Observation", "param_name": "date" };
        filter.extend(
            super::super::build_date_range_filter_doc(&parameter.values[0], "date").unwrap(),
        );
        IndexPredicate::new_with_date_end(filter, &parameter, true, date_end_ready)
    }

    #[test]
    fn end_bound_drives_date_intersection_without_dropping_other_occurrences_or_live_checks() {
        let ge = date_predicate("ge2024-11-01");
        let lt = date_predicate("lt2026-09-05");
        let patient: IndexPredicate =
            doc! { "param_name": "patient", "value_reference": "Patient/p0" }.into();
        let live = doc! { "tenant_id": "t", "resource_type": "Observation", "is_deleted": false, "id": { "$gt": "previous" } };
        for predicates in [
            vec![patient.clone(), ge.clone(), lt.clone()],
            vec![lt.clone(), patient, ge.clone()],
        ] {
            let ge_position = predicates
                .iter()
                .position(|p| p.access.discovery == IndexAccess::DateEndRange)
                .unwrap();
            let plan = SearchFilterPlan::IndexIntersection(predicates)
                .pipeline(live.clone(), Some(doc! {"id": 1}), None)
                .unwrap();
            assert_eq!(plan.collection, MongoBackend::SEARCH_INDEX_COLLECTION);
            // A root `$or` mixes end- and start-bounded arms: MongoDB plans each.
            assert_eq!(plan.hint, None);
            assert_eq!(plan.stages[0], doc! { "$match": ge.filter.clone() });
            assert_eq!(
                plan.stages[1]
                    .get_document("$project")
                    .unwrap()
                    .get_document("_hfs_predicate")
                    .unwrap()
                    .get_i64("$literal")
                    .unwrap(),
                ge_position as i64
            );
            let branches: Vec<_> = plan
                .stages
                .iter()
                .filter_map(|s| s.get_document("$unionWith").ok())
                .collect();
            assert_eq!(branches.len(), 3);
            let resources = branches
                .iter()
                .find(|b| b.get_str("coll").unwrap() == MongoBackend::RESOURCES_COLLECTION)
                .unwrap();
            assert_eq!(
                resources.get_array("pipeline").unwrap()[0],
                mongodb::bson::to_bson(&doc! { "$match": live.clone() }).unwrap()
            );
            assert!(plan.stages.contains(
                &doc! { "$match": { "_hfs_predicates": { "$all": [0_i64, 1_i64, 2_i64, 3_i64] } } }
            ));
            assert!(branches.iter().any(|b| b.get_array("pipeline").unwrap()[0]
                == mongodb::bson::to_bson(&doc! { "$match": lt.filter.clone() }).unwrap()));
        }
    }

    #[test]
    fn resource_lookup_bounds_each_arm_of_an_unhinted_date_or_and_wraps_the_rest() {
        let boundary = doc! { "resource_id": { "$lt": "next" } };
        let v3 = Some(Hint::Name(SEARCH_DATE_RANGE_INDEX.to_owned()));
        let end = Some(Hint::Name(SEARCH_DATE_END_INDEX.to_owned()));
        let plain: IndexPredicate = doc! { "param_name": "patient" }.into();
        for resource_filter in [
            doc! { "is_deleted": false },
            doc! { "is_deleted": false, "$or": [
                { "missing_params": "method" },
                { "missing_params": { "$exists": false } },
            ] },
        ] {
            let lookup = |predicate: &IndexPredicate| {
                SearchFilterPlan::ResourceLookups {
                    index_filter: Some(predicate.clone()),
                    stages: Vec::new(),
                }
                .pipeline(
                    resource_filter.clone(),
                    Some(doc! { "id": -1 }),
                    Some(boundary.clone()),
                )
                .unwrap()
            };
            assert_eq!(
                lookup(&plain).stages[0],
                doc! { "$match": { "$and": [plain.filter.clone(), boundary.clone()] } }
            );
            // Unhinted `ge` (end index ready): the frontier goes in every arm
            // and the `$or` stays at the root.
            let ge = date_predicate("ge2024-11-01");
            let plan = lookup(&ge);
            assert_eq!(plan.collection, MongoBackend::SEARCH_INDEX_COLLECTION);
            assert_eq!(plan.hint, None);
            assert_eq!(
                plan.stages[0],
                doc! { "$match": ge.bounded_filter(boundary.clone()) }
            );
            assert!(
                plan.stages[0]
                    .get_document("$match")
                    .unwrap()
                    .contains_key("$or")
            );
            // Hinted predicates keep their hint and wrap the whole filter.
            for (predicate, hint) in [
                (date_predicate("gt2024-11-01"), end.clone()),
                (date_predicate_with("ge2024-11-01", false), v3.clone()),
                (date_predicate("le2024-11-01"), v3.clone()),
            ] {
                let plan = lookup(&predicate);
                assert_eq!(plan.hint, hint);
                assert_eq!(
                    plan.stages[0],
                    doc! { "$match": { "$and": [predicate.filter.clone(), boundary.clone()] } }
                );
            }
        }
    }

    #[test]
    fn not_ready_date_end_index_keeps_the_v3_hint_for_ge() {
        let v3 = Some(Hint::Name(SEARCH_DATE_RANGE_INDEX.to_owned()));
        let ge = date_predicate_with("ge2024-11-01", false);
        assert_eq!(ge.access.discovery, IndexAccess::DateEndRange);
        assert_eq!(ge.hint(), v3);
        let plan = SearchFilterPlan::IndexIntersection(vec![ge.clone()])
            .pipeline(
                doc! { "tenant_id": "t", "is_deleted": false },
                Some(doc! {"id": 1}),
                None,
            )
            .unwrap();
        assert_eq!(plan.hint, v3);
        let lookup = SearchFilterPlan::ResourceLookups {
            index_filter: Some(ge),
            stages: Vec::new(),
        }
        .pipeline(
            doc! { "is_deleted": false },
            Some(doc! { "id": -1 }),
            Some(doc! { "resource_id": { "$lt": "next" } }),
        )
        .unwrap();
        assert_eq!(lookup.hint, v3);
    }

    #[test]
    fn frontier_wrapped_date_filters_keep_the_end_hint_or_go_unhinted() {
        let v3 = Some(Hint::Name(SEARCH_DATE_RANGE_INDEX.to_owned()));
        let end = Some(Hint::Name(SEARCH_DATE_END_INDEX.to_owned()));
        let boundary = doc! { "resource_id": { "$gt": "cursor" } };
        // The `_id` batch path wraps the filter before the access is chosen.
        let wrapped = |raw: &str, ready: bool| {
            let plain = date_predicate_with(raw, ready);
            let parameter = SearchParameter {
                name: "date".to_owned(),
                param_type: SearchParamType::Date,
                modifier: None,
                values: vec![crate::types::SearchValue::parse(raw)],
                chain: vec![],
                components: vec![],
            };
            let filter = doc! { "$and": [plain.filter, boundary.clone()] };
            IndexPredicate::new_with_date_end(filter, &parameter, true, ready).hint()
        };
        assert_eq!(wrapped("gt2024-11-01", true), end);
        assert_eq!(wrapped("ge2024-11-01", true), None);
        assert_eq!(wrapped("ne2024-11-01", true), None);
        assert_eq!(wrapped("eq2024-11-01", true), v3);
        for raw in ["gt2024-11-01", "ge2024-11-01", "ne2024-11-01"] {
            assert_eq!(wrapped(raw, false), v3, "{raw}");
        }
    }

    #[test]
    fn date_prefixes_choose_their_discovery_hint() {
        let v3 = Some(Hint::Name(SEARCH_DATE_RANGE_INDEX.to_owned()));
        let end = Some(Hint::Name(SEARCH_DATE_END_INDEX.to_owned()));
        // `gt` is a flat filter bounded only on the range end.
        let gt = date_predicate("gt2024-11-01");
        assert_eq!(gt.access.discovery, IndexAccess::DateEndRange);
        assert!(!gt.filter.contains_key("$or"));
        assert_eq!(gt.hint(), end);
        assert_eq!(date_predicate_with("gt2024-11-01", false).hint(), v3);
        // Prefixes with a root `$or` leave the arms to the planner.
        for raw in ["ge2024-11-01", "ne2024-11-01"] {
            assert_eq!(date_predicate(raw).hint(), None, "{raw}");
            assert_eq!(date_predicate_with(raw, false).hint(), v3, "{raw}");
        }
        // `ap` bounds both sides: once the end index is ready MongoDB picks
        // the narrower one (#2601); before that it keeps the v3 hint.
        let ap = date_predicate_with("ap2024-11-01", true);
        assert_eq!(ap.access.discovery, IndexAccess::DateRange);
        assert_eq!(ap.hint(), None);
        assert_eq!(date_predicate_with("ap2024-11-01", false).hint(), v3);
        // Start-bounded prefixes keep the v3 hint whatever the end index does.
        for raw in [
            "eq2024-11-01",
            "lt2024-11-01",
            "le2024-11-01",
            "sa2024-11-01",
            "eb2024-11-01",
        ] {
            for ready in [true, false] {
                let predicate = date_predicate_with(raw, ready);
                assert_eq!(predicate.access.discovery, IndexAccess::DateRange, "{raw}");
                assert_eq!(predicate.hint(), v3, "{raw} ready={ready}");
            }
        }
    }

    #[test]
    fn seed_boundary_stays_inside_each_arm_of_an_unhinted_or() {
        let boundary = doc! { "resource_id": { "$gt": "cursor" } };
        let ge = date_predicate("ge2024-11-01");
        let arms = ge.filter.get_array("$or").unwrap().len();
        let bounded = ge.bounded_filter(boundary.clone());
        assert!(!bounded.contains_key("$and"));
        let bounded_arms = bounded.get_array("$or").unwrap();
        assert_eq!(bounded_arms.len(), arms);
        for arm in bounded_arms {
            assert_eq!(
                arm.as_document().unwrap().get_array("$and").unwrap().len(),
                2
            );
        }
        // A hinted predicate wraps the whole filter, as before.
        let gt = date_predicate("gt2024-11-01");
        assert_eq!(
            gt.bounded_filter(boundary.clone()),
            doc! { "$and": [gt.filter.clone(), boundary.clone()] }
        );
        let unready = date_predicate_with("ge2024-11-01", false);
        assert_eq!(
            unready.bounded_filter(boundary.clone()),
            doc! { "$and": [unready.filter.clone(), boundary] }
        );
    }

    #[test]
    fn counting_intersects_predicate_occurrences_and_live_resources_without_lookups() {
        let filters = vec![
            doc! {"param_name": "patient", "value_reference": "Patient/p0"},
            doc! {"param_name": "date", "value_date": {"$gte": 1}},
            doc! {"param_name": "date", "value_date": {"$lt": 2}},
        ];
        let live = doc! {"tenant_id": "t", "resource_type": "Observation", "is_deleted": false};
        let SearchPipeline {
            collection,
            stages: pipeline,
            ..
        } = SearchFilterPlan::IndexIntersection(filters.into_iter().map(Into::into).collect())
            .pipeline(live.clone(), None, None)
            .unwrap();
        assert_eq!(collection, MongoBackend::RESOURCES_COLLECTION);
        assert_eq!(pipeline[0], doc! {"$match": live});
        assert!(!pipeline.iter().any(|stage| stage.contains_key("$lookup")));
        let tags: Vec<_> = pipeline
            .iter()
            .filter_map(|stage| stage.get_document("$unionWith").ok())
            .map(|branch| {
                branch.get_array("pipeline").unwrap()[1]
                    .as_document()
                    .unwrap()
                    .get_document("$project")
                    .unwrap()
                    .get_document("_hfs_predicate")
                    .unwrap()
                    .get_i64("$literal")
                    .unwrap()
            })
            .collect();
        assert_eq!(tags, vec![0, 1, 2]);
        assert!(pipeline.contains(
            &doc! {"$match": {"_hfs_predicates": {"$all": [0_i64, 1_i64, 2_i64, 3_i64]}}}
        ));
    }
}

#[cfg(test)]
mod execution_tests;

/// Rewrites a quantity interval filter (#2602) for rows that are points:
/// every condition on `value_quantity_high` moves onto `value_quantity_value`,
/// merging with the conditions already there, in the filter and in each arm of
/// its `$or`/`$and`. An arm that tests the sparse `value_quantity_range_high`
/// is about proper Ranges (the second group of `ap`) and a point row has none,
/// so such an `$or` arm is dropped, leaving exactly the point semantics
/// (`ap` is `value BETWEEN a AND b`).
fn point_quantity_filter(mut filter: mongodb::bson::Document) -> mongodb::bson::Document {
    use mongodb::bson::Bson;
    if let Ok(arms) = filter.get_array_mut("$or") {
        arms.retain(|arm| {
            !matches!(arm, Bson::Document(d)
                if d.contains_key(super::super::search_index_catalog::QUANTITY_RANGE_HIGH_FIELD))
        });
    }
    for key in ["$or", "$and"] {
        if let Ok(arms) = filter.get_array_mut(key) {
            for arm in arms.iter_mut() {
                if let Bson::Document(d) = arm {
                    *d = point_quantity_filter(std::mem::take(d));
                }
            }
        }
    }
    if let Some(Bson::Document(high)) = filter.remove("value_quantity_high") {
        match filter.get_document_mut("value_quantity_value") {
            Ok(low) => {
                low.extend(high);
                // The partial-index guard of a group that bounded only the
                // high end (#2730) is implied by the comparison that just
                // moved onto the field.
                if low.len() > 1 && low.get("$ne") == Some(&Bson::Null) {
                    low.remove("$ne");
                }
            }
            Err(_) => {
                filter.insert("value_quantity_value", high);
            }
        }
    }
    filter
}

/// Adds `composite_group: {$exists: true}` to a tuple predicate, so the
/// planner can prove the partial filter of `idx_search_composite_tuple_qty_v2`
/// (#3438): `{composite_group: {$exists: true}, value_quantity_value:
/// {$exists: true}}`. Every quantity row carrying `tuple_code` is a composite
/// row, so the guard changes no result. The value clause needs no guard: every
/// prefix the tuple path takes compares `value_quantity_value` (after
/// [`point_quantity_filter`]: `eq`/`ap` a closed or half-open range, `lt`/`le`/
/// `eb` an upper bound, `gt`/`ge`/`sa` a lower bound; `ne` is excluded), and a
/// comparison never matches a missing field. A redundant `$exists` there would
/// cost a fetch of every matching row (the index cannot tell a missing value
/// from a null one). Measured on MongoDB 9.0.8: with the guard the read is the
/// same covered scan as on the generation-6 index (1,000 keys, no document);
/// without it MongoDB cannot use the index at all.
fn tuple_index_guard(filter: &mut mongodb::bson::Document) {
    if filter.contains_key("composite_group") {
        // Never in a quantity filter; keep any condition already there and
        // add the guard beside it.
        let existing = filter.remove("composite_group").unwrap_or_default();
        let mut and = filter
            .remove("$and")
            .and_then(|arms| match arms {
                mongodb::bson::Bson::Array(arms) => Some(arms),
                _ => None,
            })
            .unwrap_or_default();
        and.push(mongodb::bson::Bson::Document(
            mongodb::bson::doc! { "composite_group": existing },
        ));
        filter.insert("$and", and);
    }
    filter.insert("composite_group", mongodb::bson::doc! { "$exists": true });
}

#[cfg(test)]
mod tuple_index_guard_tests {
    use super::{point_quantity_filter, tuple_index_guard};
    use mongodb::bson::doc;

    /// Every comparison the tuple path builds keeps its value conditions and
    /// gains only the `composite_group` guard: no `$exists` on the value.
    #[test]
    fn the_guard_adds_only_composite_group() {
        for quantity in [
            doc! { "value_quantity_value": { "$gt": 160.0 } },
            doc! { "value_quantity_value": { "$gte": 1.0, "$lt": 2.0 } },
            doc! { "$or": [{ "value_quantity_value": { "$gte": 40.0, "$lte": 50.0 } }] },
        ] {
            let mut filter = point_quantity_filter(quantity.clone());
            filter.insert("tuple_code", "c:8302-2");
            tuple_index_guard(&mut filter);
            let mut expected = quantity;
            expected.insert("tuple_code", "c:8302-2");
            expected.insert("composite_group", doc! { "$exists": true });
            assert_eq!(filter, expected);
        }
    }

    #[test]
    fn a_composite_group_condition_already_there_moves_into_and() {
        let mut filter = doc! {
            "composite_group": 3,
            "$and": [{ "value_quantity_value": { "$gt": 1.0 } }],
        };
        tuple_index_guard(&mut filter);
        assert_eq!(
            filter,
            doc! {
                "$and": [
                    { "value_quantity_value": { "$gt": 1.0 } },
                    { "composite_group": 3 },
                ],
                "composite_group": { "$exists": true },
            }
        );
    }
}

#[cfg(test)]
mod point_quantity_filter_tests {
    use super::point_quantity_filter;
    use mongodb::bson::doc;

    /// `ap` is `[value BETWEEN a AND b]` or `[value < a AND range_high >= a]`;
    /// the tuple rows are points, so only the first survives, unchanged.
    #[test]
    fn ap_keeps_only_the_point_arm() {
        let f = point_quantity_filter(doc! { "$or": [
            { "value_quantity_value": { "$gte": 40.0, "$lte": 50.0 } },
            { "value_quantity_value": { "$lt": 40.0 },
              "value_quantity_range_high": { "$gte": 40.0 } },
        ]});
        assert_eq!(
            f,
            doc! { "$or": [
                { "value_quantity_value": { "$gte": 40.0, "$lte": 50.0 } },
            ]}
        );
    }

    #[test]
    fn high_conditions_move_onto_the_value_and_merge() {
        let f = point_quantity_filter(doc! { "value_quantity_high": { "$gt": 160.0 } });
        assert_eq!(f, doc! { "value_quantity_value": { "$gt": 160.0 } });
        let f = point_quantity_filter(doc! {
            "value_quantity_value": { "$gte": 1.0 },
            "value_quantity_high": { "$lt": 2.0 },
        });
        assert_eq!(
            f,
            doc! { "value_quantity_value": { "$gte": 1.0, "$lt": 2.0 } }
        );
        // The guard a high-only group carries (#2730) is dropped once the
        // comparison is on the field itself.
        let f = point_quantity_filter(doc! {
            "value_quantity_high": { "$gt": 160.0 },
            "value_quantity_value": { "$ne": mongodb::bson::Bson::Null },
        });
        assert_eq!(f, doc! { "value_quantity_value": { "$gt": 160.0 } });
        let f = point_quantity_filter(doc! { "$or": [
            { "value_quantity_high": { "$lt": 1.0 } },
            { "value_quantity_value": { "$gt": 3.0 } },
        ]});
        assert_eq!(
            f,
            doc! { "$or": [
                { "value_quantity_value": { "$lt": 1.0 } },
                { "value_quantity_value": { "$gt": 3.0 } },
            ]}
        );
    }
}
