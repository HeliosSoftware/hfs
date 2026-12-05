//! Search-index access shared by ID collectors and batched search plans.
//!
//! Callers choose candidates, ordering and totals. This module chooses indexes,
//! bounds membership to those candidates and applies operation-specific retries.

use super::super::schema::{RESOURCES_IDENTITY_INDEX, RESOURCES_LIVENESS_INDEX};
use super::super::search_deadline::{self, SearchCommand};
use super::super::search_index_builder::TupleIndexFlags;
use super::super::search_index_catalog::{
    COMPOSITE_TUPLE_INDEX, SEARCH_COMPOSITE_INDEX, SEARCH_DATE_END_INDEX, SEARCH_DATE_RANGE_INDEX,
    SUPERSEDED_COMPOSITE_TUPLE_INDEX,
};
use super::internal_error;
use crate::error::{QueryErrorExt, StorageResult};
use crate::types::{SearchModifier, SearchParamType, SearchParameter, SearchPrefix};
use mongodb::{
    bson::{Bson, Document, doc},
    options::Hint,
};
use std::collections::HashSet;

pub(super) const SEARCH_TOKEN_MEMBERSHIP_INDEX: &str = "idx_search_token_v2";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum IndexAccess {
    Automatic,
    DateRange,
    DateEndRange,
}

/// Whether a root `$and` (a cursor frontier around the predicate) holds a
/// `$or` among its terms.
fn wraps_or(filter: &Document) -> bool {
    filter.get_array("$and").is_ok_and(|terms| {
        terms
            .iter()
            .any(|term| term.as_document().is_some_and(|d| d.contains_key("$or")))
    })
}

#[derive(Clone, Copy)]
pub(super) struct PredicateAccess {
    pub(super) discovery: IndexAccess,
    membership: MembershipAccess,
    /// Name of the index hinted for discovery: a date index, or a tuple index
    /// for a composite tuple predicate. `None` leaves the choice to MongoDB,
    /// which plans each arm of a root `$or` separately.
    discovery_index: Option<&'static str>,
}

impl Default for PredicateAccess {
    fn default() -> Self {
        Self {
            discovery: IndexAccess::Automatic,
            membership: MembershipAccess::CandidateIds,
            discovery_index: None,
        }
    }
}

impl PredicateAccess {
    #[cfg(test)]
    pub(super) fn new(filter: &Document, parameter: &SearchParameter, indexes_ready: bool) -> Self {
        Self::new_with_date_end(filter, parameter, indexes_ready, false)
    }

    /// As [`Self::new`], also choosing `idx_search_date_end` for predicates
    /// bounded on the end of the stored range when that index is ready (#2601).
    ///
    /// A hint applies to the whole query, so it is only used for a flat filter
    /// whose single bound is `value_date_end`. A root `$or` (`ge`, `ne`, comma
    /// lists) mixes end-bounded and start-bounded arms and stays unhinted so
    /// MongoDB plans each arm. A root `$and` (a cursor frontier wrapped around
    /// the predicate) is judged by what it wraps: a single end-bounded arm
    /// (`gt`) keeps the end hint, which the extra `resource_id` bound does not
    /// change (59k keys against 997k under v3); a wrapped `$or` (`ge`, `ne`)
    /// stays unhinted. Without the end index every shape keeps the v3 hint.
    pub(super) fn new_with_date_end(
        filter: &Document,
        parameter: &SearchParameter,
        indexes_ready: bool,
        date_end_ready: bool,
    ) -> Self {
        if !indexes_ready {
            return Self::default();
        }
        let discovery = if parameter.param_type != SearchParamType::Date
            || matches!(parameter.modifier, Some(SearchModifier::Missing))
        {
            IndexAccess::Automatic
        } else if parameter.values.iter().any(|value| {
            matches!(
                value.prefix,
                SearchPrefix::Ge | SearchPrefix::Gt | SearchPrefix::Ne
            )
        }) {
            IndexAccess::DateEndRange
        } else {
            IndexAccess::DateRange
        };
        // `ap` bounds the start from above and the end from below. The v3
        // hint seeks the start only and reads every row that starts before the
        // window's end: 27,973 keys where `idx_search_date_end` read 2
        // (#2601). Which side is narrower depends on the value, so once the
        // end index is ready MongoDB chooses.
        let approximate = parameter
            .values
            .iter()
            .all(|value| value.prefix == SearchPrefix::Ap);
        let date_hint = match discovery {
            IndexAccess::Automatic => None,
            IndexAccess::DateRange if approximate && date_end_ready => None,
            IndexAccess::DateRange => Some(SEARCH_DATE_RANGE_INDEX),
            IndexAccess::DateEndRange if !date_end_ready => Some(SEARCH_DATE_RANGE_INDEX),
            IndexAccess::DateEndRange if filter.contains_key("$or") => None,
            // A wrapped `ge`/`ne` keeps its `$or` inside the `$and`: the end
            // hint reads ~1M keys there (#2601), v3 too, so MongoDB plans.
            IndexAccess::DateEndRange if wraps_or(filter) => None,
            IndexAccess::DateEndRange => Some(SEARCH_DATE_END_INDEX),
        };
        Self {
            discovery,
            membership: token_membership_access(filter, parameter),
            discovery_index: date_hint,
        }
    }

    /// A composite token+quantity predicate over `tuple_code`. Every read
    /// the predicate drives (pages, totals, probes, ordered windows) hints
    /// `tuple_index`, the tuple index the flags say is built
    /// ([`TupleIndexFlags::tuple_hint`]): left to itself, the planner can
    /// pick `idx_search_composite`, which walks every row of the type (CI run
    /// 47335388397, #3438). `None` (no tuple index known built) leaves the
    /// choice to MongoDB. Membership against known candidates stays unhinted.
    ///
    /// Discovery stays [`IndexAccess::Automatic`], so the predicate never
    /// becomes the hinted driver of an index intersection over a date
    /// predicate, and its hint is never applied to another predicate's read.
    pub(super) fn composite_tuple(tuple_index: Option<&'static str>) -> Self {
        Self {
            discovery: IndexAccess::Automatic,
            membership: MembershipAccess::Automatic,
            discovery_index: tuple_index,
        }
    }

    pub(super) fn discovery_hint(self) -> Option<Hint> {
        self.discovery_index.map(|name| Hint::Name(name.to_owned()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MembershipAccess {
    CandidateIds,
    Automatic,
    TokenEquality,
}

/// A code-only token leaves the system key unbounded, so MongoDB chooses
/// between covered value reads and candidate-ID seeks. Constrained systems
/// allow the value index to seek through every key preceding resource_id.
fn token_membership_access(filter: &Document, parameter: &SearchParameter) -> MembershipAccess {
    if parameter.param_type != SearchParamType::Token
        || parameter.modifier.is_some()
        || !parameter.chain.is_empty()
        || parameter.values.len() != 1
        || !parameter
            .values
            .iter()
            .all(|value| value.prefix == SearchPrefix::Eq)
        || ![
            "tenant_id",
            "resource_type",
            "param_name",
            "value_token_code",
        ]
        .iter()
        .all(|field| filter.get_str(*field).is_ok_and(|value| !value.is_empty()))
        || !filter.keys().all(|field| {
            matches!(
                field.as_str(),
                "tenant_id"
                    | "resource_type"
                    | "param_name"
                    | "value_token_code"
                    | "value_token_system"
            )
        })
    {
        return MembershipAccess::CandidateIds;
    }
    match filter.get("value_token_system") {
        None => MembershipAccess::Automatic,
        Some(Bson::String(system)) if !system.is_empty() => MembershipAccess::TokenEquality,
        Some(Bson::Document(condition))
            if condition.len() == 1
                && condition.get_array("$in").is_ok_and(|systems| {
                    // One named system expands to itself and the implicit-system marker.
                    matches!(systems.len(), 1 | 2)
                        && systems
                            .iter()
                            .all(|system| system.as_str().is_some_and(|system| !system.is_empty()))
                }) =>
        {
            MembershipAccess::TokenEquality
        }
        _ => MembershipAccess::CandidateIds,
    }
}

#[derive(Clone, Copy)]
pub(super) enum CandidateSource {
    Unfiltered,
    IndexedPredicate,
}

impl CandidateSource {
    pub(super) fn membership_hint(self, access: PredicateAccess, position: usize) -> Option<Hint> {
        // Resource-order candidates and explicit ID seeds have not passed an
        // indexed predicate. Keep their first check on candidate IDs.
        let access = if matches!(self, Self::IndexedPredicate) || position > 0 {
            access.membership
        } else {
            MembershipAccess::CandidateIds
        };
        match access {
            MembershipAccess::CandidateIds => Some(Hint::Name(SEARCH_COMPOSITE_INDEX.to_owned())),
            MembershipAccess::Automatic => None,
            MembershipAccess::TokenEquality => {
                Some(Hint::Name(SEARCH_TOKEN_MEMBERSHIP_INDEX.to_owned()))
            }
        }
    }
}

/// Preserve the entire scoped predicate, including date alternatives and
/// cursor bounds. Each parameter occurrence is checked separately, because
/// repeated bounds may match different values on the same resource.
pub(super) fn membership_pipeline(predicate: &Document, ids: &[String]) -> Vec<Document> {
    vec![
        doc! { "$match": { "$and": [
            predicate.clone(), { "resource_id": { "$in": ids } },
        ] } },
        doc! { "$group": { "_id": "$resource_id" } },
    ]
}

pub(super) fn date_hint_rejected(hint: &Option<Hint>, error: &mongodb::error::Error) -> bool {
    [SEARCH_DATE_RANGE_INDEX, SEARCH_DATE_END_INDEX]
        .iter()
        .any(|name| *hint == Some(Hint::Name((*name).to_owned())))
        && hint_rejected(error)
}

tokio::task_local! {
    /// The tuple-index flags of the backend running the current search, so a
    /// rejected tuple hint, noticed deep in a read helper, clears them.
    static TUPLE_INDEX_FLAGS: TupleIndexFlags;
}

/// Runs `work` (one search, count or reference-value read) with `flags` as the
/// flags a rejected tuple hint clears ([`tuple_hint_rejected`]).
pub(super) async fn with_tuple_index_flags<T>(
    flags: TupleIndexFlags,
    work: impl Future<Output = T>,
) -> T {
    TUPLE_INDEX_FLAGS.scope(flags, work).await
}

/// Whether the server rejected `hint` because it names a tuple index that
/// is gone or hidden since the last inspection (#3438). When it does, the
/// index's readiness flag is cleared for the backend running the search, so
/// later tuple searches stop hinting it until an inspection publishes it
/// again; the caller runs the read once more unhinted.
pub(super) fn tuple_hint_rejected(hint: &Option<Hint>, error: &mongodb::error::Error) -> bool {
    let Some(Hint::Name(name)) = hint else {
        return false;
    };
    if (name != COMPOSITE_TUPLE_INDEX && name != SUPERSEDED_COMPOSITE_TUPLE_INDEX)
        || !hint_rejected(error)
    {
        return false;
    }
    let cleared = TUPLE_INDEX_FLAGS
        .try_with(|flags| flags.clear_rejected(name))
        .unwrap_or(false);
    tracing::warn!(
        index = %name,
        cleared,
        "the server rejected the tuple search's hint: the index is missing or hidden; \
         marked it not ready and running the read unhinted"
    );
    true
}

/// A rejected discovery hint (a date index or a tuple index) whose read runs
/// once more unhinted.
pub(super) fn discovery_hint_rejected(hint: &Option<Hint>, error: &mongodb::error::Error) -> bool {
    date_hint_rejected(hint, error) || tuple_hint_rejected(hint, error)
}

/// The liveness index, hinted by every read that asks which candidate ids
/// are live (#2601).
pub(super) fn liveness_hint() -> Option<Hint> {
    Some(Hint::Name(RESOURCES_LIVENESS_INDEX.to_owned()))
}

/// The hint to run again with when the server rejects `hint` because its
/// index is missing, or `None` when the rejection must propagate: no hint
/// for a date or tuple index, the required identity index for the liveness
/// index.
fn fallback_for_rejected(
    hint: &Option<Hint>,
    error: &mongodb::error::Error,
) -> Option<Option<Hint>> {
    if discovery_hint_rejected(hint, error) {
        return Some(None);
    }
    (*hint == liveness_hint() && hint_rejected(error))
        .then(|| Some(Hint::Name(RESOURCES_IDENTITY_INDEX.to_owned())))
}

/// Runs `operation` with `hint`. When the hint names a date index and
/// the server rejects it because the index is gone, which happens on a node
/// still hinting a superseded value index that a newer node has dropped
/// (rolling upgrade), runs the operation once more without it; so does a
/// rejected tuple-index hint, which also clears that index's readiness flag
/// ([`tuple_hint_rejected`]). A rejected
/// liveness hint (an index dropped by hand, or a store that has not booted
/// this build) runs once more on the identity index, which reads the same
/// ids with a fetch. The identity index is required, so a rejection of that
/// hint propagates.
///
/// Not an `async fn`: `#[track_caller]` has no effect on one, and the command
/// is tagged with the line that called this helper, not with a line in here.
#[track_caller]
pub(super) fn with_hint_fallback<T, F>(
    mut hint: Option<Hint>,
    operation: impl Fn(Option<Hint>) -> F,
) -> impl Future<Output = StorageResult<mongodb::error::Result<T>>>
where
    F: SearchCommand + IntoFuture<Output = mongodb::error::Result<T>>,
{
    let site = std::panic::Location::caller();
    async move {
        loop {
            // Build a fresh command budget for the unhinted retry as well.
            let result = operation(hint.clone()).search_deadline_at(site)?.await;
            if let Err(error) = &result
                && let Some(fallback) = fallback_for_rejected(&hint, error)
            {
                search_deadline::check()?;
                tracing::warn!(error = %error, ?hint, ?fallback, "Hinted index is missing; running again");
                hint = fallback;
                continue;
            }
            return Ok(result);
        }
    }
}

/// MongoDB answers a hint naming a missing index with `BadValue` (code 2).
pub(super) fn hint_rejected(error: &mongodb::error::Error) -> bool {
    match error.kind.as_ref() {
        mongodb::error::ErrorKind::Command(command) => {
            command.code == 2
                && command
                    .message
                    .contains("hint provided does not correspond to an existing index")
        }
        _ => false,
    }
}

/// Read distinct membership only within the current bounded candidate set.
pub(super) async fn matching_index_ids(
    index: &mongodb::Collection<Document>,
    candidates: &HashSet<String>,
    predicate: &Document,
    hint: Option<Hint>,
) -> StorageResult<HashSet<String>> {
    let ids: Vec<_> = candidates.iter().cloned().collect();
    let mut cursor = aggregate_membership(
        index,
        membership_pipeline(predicate, &ids),
        hint,
        "Failed to filter search candidates",
    )
    .await?;
    let mut matched = HashSet::new();
    while cursor
        .advance()
        .await
        .or_query_error("Failed to read filtered candidate")?
    {
        let row = cursor
            .deserialize_current()
            .or_query_error("Invalid filtered candidate")?;
        let id = row
            .get_str("_id")
            .map_err(|_| internal_error("Search candidate is missing resource_id".to_owned()))?;
        if candidates.contains(id) {
            matched.insert(id.to_owned());
        }
    }
    Ok(matched)
}

/// Membership of a composite parameter: per comma-separated value, every
/// component's scoped filter, in declaration order. A resource matches when one
/// `composite_group` has a row for every component of some value. The rows of
/// different components are paired by group, so no single filter document can
/// express this and the check always reads one find per component.
#[derive(Debug)]
pub(super) struct CompositeMembership {
    pub(super) values: Vec<Vec<Document>>,
}

impl CompositeMembership {
    /// The members of `candidates`, read through `idx_search_composite`, like
    /// every other bounded pair check. A missing index fails the search.
    pub(super) async fn matching_ids(
        &self,
        index: &mongodb::Collection<Document>,
        candidates: &HashSet<String>,
    ) -> StorageResult<HashSet<String>> {
        super::composite_pair_matches(
            index,
            &self.values,
            candidates,
            Some(SEARCH_COMPOSITE_INDEX),
            None,
        )
        .await
    }
}

fn membership_hint_rejected(hint: &Option<Hint>, error: &mongodb::error::Error) -> bool {
    matches!(hint, Some(Hint::Name(name)) if name == SEARCH_TOKEN_MEMBERSHIP_INDEX)
        && hint_rejected(error)
}

/// A background index can disappear after readiness. Retry only that rejected
/// hint through the existing identity-led index, preserving every predicate.
pub(super) async fn aggregate_membership(
    index: &mongodb::Collection<Document>,
    pipeline: Vec<Document>,
    hint: Option<Hint>,
    context: &str,
) -> StorageResult<mongodb::Cursor<Document>> {
    if !matches!(&hint, Some(Hint::Name(name)) if name == SEARCH_TOKEN_MEMBERSHIP_INDEX) {
        let mut command = index.aggregate(pipeline).search_deadline()?;
        if let Some(hint) = hint {
            command = command.hint(hint);
        }
        return command.await.or_query_error(context);
    }
    let opened = index
        .aggregate(pipeline.clone())
        .search_deadline()?
        .hint(Hint::Name(SEARCH_TOKEN_MEMBERSHIP_INDEX.to_owned()))
        .await;
    match opened {
        Err(error) if membership_hint_rejected(&hint, &error) => {
            search_deadline::check()?;
            tracing::warn!(
                error = %error,
                ?hint,
                "Hinted index is missing; retrying through the composite index"
            );
            index
                .aggregate(pipeline)
                .search_deadline()?
                .hint(Hint::Name(SEARCH_COMPOSITE_INDEX.to_owned()))
                .await
                .or_query_error(context)
        }
        result => result.or_query_error(context),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::mongodb::{MongoBackend, MongoBackendConfig};
    use crate::types::SearchValue;
    use MembershipAccess::{Automatic, CandidateIds, TokenEquality};
    #[test]
    fn token_membership_access_requires_bounded_equality_shapes() {
        let backend = MongoBackend::new(MongoBackendConfig::default()).unwrap();
        for (name, modifier, values, access) in [
            ("code only", None, vec!["final"], Automatic),
            (
                "named system",
                None,
                vec!["urn:status|final"],
                TokenEquality,
            ),
            ("no system", None, vec!["|final"], CandidateIds),
            ("system only", None, vec!["urn:status|"], CandidateIds),
            (
                "alternatives",
                None,
                vec!["final", "preliminary"],
                CandidateIds,
            ),
            ("empty code", None, vec![""], CandidateIds),
            (
                "display regex",
                Some(SearchModifier::Text),
                vec!["final"],
                CandidateIds,
            ),
            (
                "presence",
                Some(SearchModifier::Missing),
                vec!["false"],
                CandidateIds,
            ),
        ] {
            let parameter = SearchParameter {
                name: "status".to_owned(),
                param_type: SearchParamType::Token,
                modifier,
                values: values.into_iter().map(SearchValue::eq).collect(),
                chain: vec![],
                components: vec![],
            };
            let filter = backend
                .build_search_index_filter("tenant", "Observation", &parameter)
                .unwrap();
            assert_eq!(
                token_membership_access(&filter, &parameter),
                access,
                "{name}: {filter:?}"
            );
        }
    }

    #[test]
    fn membership_hints_preserve_driver_first_predicate_and_not_ready_paths() {
        let parameter = SearchParameter {
            name: "status".to_owned(),
            param_type: SearchParamType::Token,
            modifier: None,
            values: vec![SearchValue::eq("final")],
            chain: vec![],
            components: vec![],
        };
        let filter = doc! { "tenant_id": "tenant", "resource_type": "Observation",
        "param_name": "status", "value_token_code": "final" };
        let mut empty = parameter.clone();
        empty.values.clear();
        assert_eq!(
            token_membership_access(&filter, &empty),
            MembershipAccess::CandidateIds
        );
        let ready = PredicateAccess::new(&filter, &parameter, true);
        let unready = PredicateAccess::new(&filter, &parameter, false);
        let old_hint = Some(Hint::Name(SEARCH_COMPOSITE_INDEX.to_owned()));
        assert_eq!(
            ready.discovery_hint(),
            None,
            "driver and probes must remain unchanged"
        );
        assert_eq!(
            CandidateSource::Unfiltered.membership_hint(ready, 0),
            old_hint
        );
        for position in [1, 2, 3] {
            assert_eq!(
                CandidateSource::Unfiltered.membership_hint(ready, position),
                None
            );
        }
        for position in [0, 1, 2] {
            assert_eq!(
                CandidateSource::IndexedPredicate.membership_hint(ready, position),
                None
            );
            assert_eq!(
                CandidateSource::IndexedPredicate.membership_hint(unready, position),
                old_hint
            );
        }
        for (extra, expected) in [
            (
                doc! {"value_token_system": "urn:status"},
                MembershipAccess::TokenEquality,
            ),
            (
                doc! {"value_token_system": {"$in": ["urn:status", "urn:other"]}},
                MembershipAccess::TokenEquality,
            ),
            (
                doc! {"value_token_system": Bson::Null},
                MembershipAccess::CandidateIds,
            ),
            (
                doc! {"value_token_system": ""},
                MembershipAccess::CandidateIds,
            ),
            (
                doc! {"value_token_system": {"$in": []}},
                MembershipAccess::CandidateIds,
            ),
            (
                doc! {"value_token_system": {"$in": ["urn:a", "urn:b", "urn:c"]}},
                MembershipAccess::CandidateIds,
            ),
            (
                doc! {"value_token_system": {"$in": ["urn:status", Bson::Null]}},
                MembershipAccess::CandidateIds,
            ),
            (
                doc! {"value_token_system": {"$in": ["urn:status"], "$ne": "urn:other"}},
                MembershipAccess::CandidateIds,
            ),
            (
                doc! {"value_token_code": {"$regex": "final"}},
                MembershipAccess::CandidateIds,
            ),
            (
                doc! {"resource_id": {"$gt": "cursor"}},
                MembershipAccess::CandidateIds,
            ),
            (doc! {"composite_group": 1}, MembershipAccess::CandidateIds),
        ] {
            let mut constrained = filter.clone();
            constrained.extend(extra.clone());
            let predicate = PredicateAccess::new(&constrained, &parameter, true);
            assert_eq!(predicate.membership, expected, "{extra:?}");
            assert_eq!(
                CandidateSource::Unfiltered.membership_hint(predicate, 0),
                old_hint
            );
            assert_eq!(
                CandidateSource::IndexedPredicate.membership_hint(predicate, 0),
                Some(Hint::Name(
                    if expected == MembershipAccess::TokenEquality {
                        SEARCH_TOKEN_MEMBERSHIP_INDEX
                    } else {
                        SEARCH_COMPOSITE_INDEX
                    }
                    .to_owned()
                ))
            );
        }
    }

    #[test]
    fn date_end_hint_needs_a_ready_index_and_a_flat_filter() {
        let parameter = |raw: &str| SearchParameter {
            name: "date".to_owned(),
            param_type: SearchParamType::Date,
            modifier: None,
            values: vec![SearchValue::parse(raw)],
            chain: vec![],
            components: vec![],
        };
        let flat = doc! { "param_name": "date", "value_date": { "$ne": null },
        "value_date_end": { "$gt": 1 } };
        let rooted_or = doc! { "$or": [flat.clone(), { "value_date": { "$gte": 1 } }] };
        let wrapped = doc! { "$and": [flat.clone(), { "resource_id": { "$gt": "c" } }] };
        let wrapped_or = doc! { "$and": [rooted_or.clone(), { "resource_id": { "$gt": "c" } }] };
        let v3 = Some(Hint::Name(SEARCH_DATE_RANGE_INDEX.to_owned()));
        let end = Some(Hint::Name(SEARCH_DATE_END_INDEX.to_owned()));
        let gt = parameter("gt2024-01-01");
        let ge = parameter("ge2024-01-01");
        // (filter, parameter, indexes_ready, date_end_ready, expected hint)
        for (filter, parameter, indexes, end_ready, expected) in [
            (&flat, &gt, true, true, end.clone()),
            (&flat, &gt, true, false, v3.clone()),
            (&flat, &gt, false, true, None),
            (&flat, &gt, false, false, None),
            (&rooted_or, &ge, true, true, None),
            (&rooted_or, &ge, true, false, v3.clone()),
            (&wrapped, &gt, true, true, end.clone()),
            (&wrapped, &gt, true, false, v3.clone()),
            (&wrapped_or, &ge, true, true, None),
            (&wrapped_or, &ge, true, false, v3.clone()),
        ] {
            let access = PredicateAccess::new_with_date_end(filter, parameter, indexes, end_ready);
            assert_eq!(
                access.discovery_hint(),
                expected,
                "{filter:?} indexes={indexes} end={end_ready}"
            );
        }
        // The three-argument constructor never knows the end index is ready.
        assert_eq!(PredicateAccess::new(&flat, &gt, true).discovery_hint(), v3);
    }

    #[test]
    fn date_hint_rejection_covers_both_date_indexes() {
        let command_error = |code, message| {
            let command: mongodb::error::CommandError =
                mongodb::bson::from_document(doc! {"code": code, "errmsg": message}).unwrap();
            mongodb::error::Error::from(mongodb::error::ErrorKind::Command(command))
        };
        let missing = "hint provided does not correspond to an existing index";
        for name in [SEARCH_DATE_RANGE_INDEX, SEARCH_DATE_END_INDEX] {
            let hint = Some(Hint::Name(name.to_owned()));
            assert!(date_hint_rejected(&hint, &command_error(2, missing)));
            assert!(!date_hint_rejected(
                &hint,
                &command_error(2, "invalid query")
            ));
        }
        for hint in [None, Some(Hint::Name(SEARCH_COMPOSITE_INDEX.to_owned()))] {
            assert!(!date_hint_rejected(&hint, &command_error(2, missing)));
        }
    }

    /// #2601: a rejected liveness hint runs again on the identity index, a
    /// rejected date hint unhinted; any other rejection propagates.
    #[test]
    fn rejected_hints_fall_back_by_index() {
        let command_error = |code, message| {
            let command: mongodb::error::CommandError =
                mongodb::bson::from_document(doc! {"code": code, "errmsg": message}).unwrap();
            mongodb::error::Error::from(mongodb::error::ErrorKind::Command(command))
        };
        let missing = command_error(2, "hint provided does not correspond to an existing index");
        let identity = Some(Hint::Name(RESOURCES_IDENTITY_INDEX.to_owned()));
        assert_eq!(
            fallback_for_rejected(&liveness_hint(), &missing),
            Some(identity.clone())
        );
        assert_eq!(
            fallback_for_rejected(
                &Some(Hint::Name(SEARCH_DATE_END_INDEX.to_owned())),
                &missing
            ),
            Some(None)
        );
        for hint in [
            identity,
            None,
            Some(Hint::Name(SEARCH_COMPOSITE_INDEX.to_owned())),
        ] {
            assert_eq!(fallback_for_rejected(&hint, &missing), None, "{hint:?}");
        }
        assert_eq!(
            fallback_for_rejected(&liveness_hint(), &command_error(2, "invalid query")),
            None
        );
    }

    /// #3438: the composite tuple predicate hints the tuple index it was
    /// given for discovery only, and none when no tuple index is known built.
    #[test]
    fn the_composite_tuple_access_hints_its_tuple_index_for_discovery_only() {
        for index in [COMPOSITE_TUPLE_INDEX, SUPERSEDED_COMPOSITE_TUPLE_INDEX] {
            let access = PredicateAccess::composite_tuple(Some(index));
            assert_eq!(access.discovery, IndexAccess::Automatic);
            assert_eq!(access.discovery_hint(), Some(Hint::Name(index.to_owned())));
            for source in [
                CandidateSource::Unfiltered,
                CandidateSource::IndexedPredicate,
            ] {
                assert_eq!(source.membership_hint(access, 1), None, "{index}");
            }
        }
        assert_eq!(
            PredicateAccess::composite_tuple(None).discovery_hint(),
            None
        );
    }

    /// #3438: a rejected tuple hint runs again unhinted and clears the flag of
    /// the index it named for the backend whose search it is; outside a
    /// search scope it still runs again unhinted.
    #[test]
    fn a_rejected_tuple_hint_runs_unhinted_and_clears_its_flag() {
        use super::super::super::search_index_builder::TupleIndexReadiness;
        let command_error = |code, message| {
            let command: mongodb::error::CommandError =
                mongodb::bson::from_document(doc! {"code": code, "errmsg": message}).unwrap();
            mongodb::error::Error::from(mongodb::error::ErrorKind::Command(command))
        };
        let missing = command_error(2, "hint provided does not correspond to an existing index");
        let v2 = Some(Hint::Name(COMPOSITE_TUPLE_INDEX.to_owned()));
        let v1 = Some(Hint::Name(SUPERSEDED_COMPOSITE_TUPLE_INDEX.to_owned()));
        let flags = TupleIndexFlags::default();
        flags.publish(TupleIndexReadiness {
            hint_ready: true,
            superseded_ready: true,
            usable: true,
        });
        assert_eq!(fallback_for_rejected(&v2, &missing), Some(None));
        assert!(flags.hint_ready(), "no search scope: nothing to clear");
        assert_eq!(
            fallback_for_rejected(&v2, &command_error(2, "invalid query")),
            None
        );
        TUPLE_INDEX_FLAGS.sync_scope(flags.clone(), || {
            assert_eq!(
                fallback_for_rejected(&v2, &command_error(50, "time limit")),
                None
            );
            assert!(flags.hint_ready());
            assert_eq!(fallback_for_rejected(&v2, &missing), Some(None));
        });
        assert!(!flags.hint_ready() && flags.superseded_ready() && flags.usable());
        TUPLE_INDEX_FLAGS.sync_scope(flags.clone(), || {
            assert!(discovery_hint_rejected(&v1, &missing));
        });
        assert!(!flags.superseded_ready() && flags.usable());
        assert_eq!(flags.tuple_hint(), None);
    }

    #[test]
    fn membership_fallback_requires_its_own_missing_value_index() {
        let command_error = |code, message| {
            let command: mongodb::error::CommandError =
                mongodb::bson::from_document(doc! {"code": code, "errmsg": message}).unwrap();
            mongodb::error::Error::from(mongodb::error::ErrorKind::Command(command))
        };
        let missing = "hint provided does not correspond to an existing index";
        let covered = Some(Hint::Name(SEARCH_TOKEN_MEMBERSHIP_INDEX.to_owned()));
        assert!(membership_hint_rejected(
            &covered,
            &command_error(2, missing)
        ));
        assert!(!membership_hint_rejected(&None, &command_error(2, missing)));
        for hint in [
            SEARCH_COMPOSITE_INDEX,
            SEARCH_DATE_RANGE_INDEX,
            "another_index",
        ] {
            assert!(!membership_hint_rejected(
                &Some(Hint::Name(hint.to_owned())),
                &command_error(2, missing)
            ));
        }
        for (code, message) in [
            (2, "invalid query"),
            (13, missing),
            (50, missing),
            (262, missing),
            (91, missing),
        ] {
            assert!(!membership_hint_rejected(
                &covered,
                &command_error(code, message)
            ));
        }
        let network =
            mongodb::error::Error::from(std::io::Error::new(std::io::ErrorKind::TimedOut, missing));
        assert!(!membership_hint_rejected(&covered, &network));
    }
}
