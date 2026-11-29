//! #2285: the `:not` / `:missing` complement and the unfiltered parameter
//! `_sort` are bounded by the id cap and the page, not by the size of the type.
//! The cap is lowered with `with_result_id_cap` so a few hundred rows cross it.
//! #2588: a filtered single-key parameter `_sort` over the cap walks the sort
//! index and gives the page the collected path gives.

use super::super::super::{
    CANDIDATE_BATCH_SIZE, ParamSortWindow, SEARCH_DATE_END_INDEX, SORT_ID_CHUNK,
    UNFILTERED_WALK_FULL_TIE_PROBE_ROWS, UNFILTERED_WALK_MIN_BATCH,
    UNFILTERED_WALK_MIN_CURSOR_BATCH, UNFILTERED_WALK_TIE_PROBE_ROWS, UNFILTERED_WALK_TIE_ROWS,
    unfiltered_closes_group_by_id, unfiltered_group_read_limit, unfiltered_walk_batch,
    unfiltered_walk_cursor_batch, unfiltered_walk_tie_allowance, with_result_id_cap,
};
use super::*;
use crate::error::StorageError;
use chrono::Datelike;

const CAP: usize = 50;

fn not_status(value: &str) -> SearchParameter {
    let mut param = parameter("status", value);
    param.modifier = Some(SearchModifier::Not);
    param
}

fn missing_method(value: &str) -> SearchParameter {
    let mut param = parameter("method", value);
    param.modifier = Some(SearchModifier::Missing);
    param
}

fn page_ids(result: &crate::core::SearchResult) -> Vec<String> {
    result
        .resources
        .items
        .iter()
        .map(|resource| resource.id().to_owned())
        .collect()
}

fn too_many(error: &StorageError) -> bool {
    matches!(
        error,
        StorageError::Search(crate::error::SearchError::TooManyResults { .. })
    )
}

async fn matching(
    fixture: &Fixture,
    query: &SearchQuery,
) -> StorageResult<Option<HashSet<String>>> {
    let support = fixture
        .backend
        .classify_missing(PLAN_TENANT, &query.resource_type, query);
    fixture
        .backend
        .matching_resource_ids(
            &fixture.db,
            PLAN_TENANT,
            &query.resource_type,
            query,
            &support,
        )
        .await
}

/// Documents returned by every command on `resources` and `search_index`,
/// as the profiler recorded them: what the server handed to the process.
async fn documents_returned(db: &mongodb::Database) -> i64 {
    let rows = collect_documents(
        db.collection::<Document>("system.profile")
            .find(doc! { "ns": { "$in": [
                format!("{}.resources", db.name()),
                format!("{}.search_index", db.name()),
            ] } })
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    rows.iter()
        .map(|row| {
            row.get_i64("nreturned")
                .or_else(|_| row.get_i32("nreturned").map(i64::from))
                .unwrap_or(0)
        })
        .sum()
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

#[tokio::test]
async fn not_only_complement_stops_reading_at_the_cap() {
    let rows = CANDIDATE_BATCH_SIZE * 3;
    let Some(fixture) = Fixture::new("complement-cap-read", rows).await else {
        return;
    };
    // 3 in 4 rows are `preliminary`, so the complement of `final` is far over
    // the cap, and the whole type is 3 batches.
    let query = SearchQuery::new("Observation").with_parameter(not_status("final"));
    restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
    let outcome = with_result_id_cap(CAP, matching(&fixture, &query)).await;
    fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
    let error = outcome.expect_err("a complement over the cap must be refused");
    assert!(too_many(&error), "unexpected error: {error:?}");
    let returned = documents_returned(&fixture.db).await;
    assert!(
        returned <= 2 * CANDIDATE_BATCH_SIZE as i64,
        "read {returned} documents for a type of {rows}; the scan must stop after the batch that crosses the cap"
    );
    fixture.close().await;
}

#[tokio::test]
async fn not_only_complement_within_the_cap_excludes_deleted_ids() {
    let Some(mut fixture) = Fixture::new("complement-parity-not", 200).await else {
        return;
    };
    fixture.mark_deleted(1, 9).await;
    // `final` rows are every 4th; row 0 is deleted from the start.
    let query = SearchQuery::new("Observation").with_parameter(not_status("preliminary"));
    let ids = with_result_id_cap(CAP, matching(&fixture, &query))
        .await
        .unwrap()
        .unwrap();
    let expected: HashSet<String> = fixture
        .rows
        .iter()
        .filter(|row| !row.deleted && row.status == "final")
        .map(|row| row.id.clone())
        .collect();
    assert!(!expected.is_empty() && expected.len() <= CAP);
    assert_eq!(ids, expected);
    fixture.close().await;
}

#[tokio::test]
async fn missing_true_complement_matches_live_ids_and_honours_the_cap() {
    let Some(mut fixture) = Fixture::new("complement-parity-missing", 120).await else {
        return;
    };
    fixture.mark_deleted(1, 5).await;
    // No row carries `method`, so every live resource is missing it.
    let query = SearchQuery::new("Observation").with_parameter(missing_method("true"));
    let live: HashSet<String> = fixture
        .rows
        .iter()
        .filter(|row| !row.deleted)
        .map(|row| row.id.clone())
        .collect();
    let ids = with_result_id_cap(1_000, matching(&fixture, &query))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ids, live);
    let error = with_result_id_cap(CAP, matching(&fixture, &query))
        .await
        .expect_err("115 live ids are over the cap");
    assert!(too_many(&error), "unexpected error: {error:?}");
    fixture.close().await;
}

#[tokio::test]
async fn not_only_page_answers_or_refuses_without_changing_results() {
    let Some(fixture) = Fixture::new("complement-page", 300).await else {
        return;
    };
    let mut query = SearchQuery::new("Observation")
        .with_parameter(not_status("final"))
        .with_count(10);
    query.total = Some(TotalMode::None);
    // With a cap that covers the complement the page is the one from before.
    let wide = with_result_id_cap(1_000, fixture.backend.search(&fixture.tenant, &query))
        .await
        .unwrap();
    // Every row shares one `last_updated`, so the default order is id descending.
    let mut expected: Vec<String> = sorted(
        fixture
            .rows
            .iter()
            .filter(|row| !row.deleted && row.status != "final")
            .map(|row| row.id.clone())
            .collect(),
    );
    expected.reverse();
    expected.truncate(10);
    assert_eq!(page_ids(&wide), expected);
    // Lowering the cap may move the page to another executor, never change it.
    match with_result_id_cap(CAP, fixture.backend.search(&fixture.tenant, &query)).await {
        Ok(narrow) => assert_eq!(page_ids(&narrow), expected),
        Err(error) => assert!(too_many(&error), "unexpected error: {error:?}"),
    }
    fixture.close().await;
}

fn status_sort(direction: &str) -> SortDirective {
    SortDirective::parse(&format!("{direction}status"))
        .with_param_type(Some(SearchParamType::Token))
}

fn method_sort() -> SortDirective {
    SortDirective::parse("method").with_param_type(Some(SearchParamType::Token))
}

fn paged(sort: SortDirective, count: u32, offset: u32) -> SearchQuery {
    let mut query = SearchQuery::new("Observation")
        .with_sort(sort)
        .with_count(count);
    query.offset = Some(offset);
    query
}

#[tokio::test]
async fn unfiltered_param_sort_first_page_reads_a_bounded_window() {
    // The walk reads one 512-row batch of the index and of `resources`, so the
    // type must be several batches long for a bounded read to show. The keys
    // are all different, descending with the id: an equal-key group is read
    // whole (see the fallback test below).
    let rows = CANDIDATE_BATCH_SIZE * 8;
    let Some(fixture) = Fixture::new("sort-bounded-read", rows).await else {
        return;
    };
    let keys: Vec<Document> = (0..rows)
        .map(|number| {
            doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
            "resource_id":format!("r{number:05}"), "param_name":"family",
            "value_string":format!("u{:05}", rows - number) }
        })
        .collect();
    fixture
        .db
        .collection::<Document>("search_index")
        .insert_many(keys)
        .await
        .unwrap();
    let query = paged(sort_by("family", SearchParamType::String), 10, 0);
    restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
    let result = with_result_id_cap(CAP, fixture.backend.search(&fixture.tenant, &query))
        .await
        .unwrap();
    fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
    let expected: Vec<String> = (rows - 10..rows)
        .rev()
        .map(|number| format!("r{number:05}"))
        .collect();
    assert_eq!(page_ids(&result), expected);
    assert!(result.resources.page_info.has_next);
    let returned = documents_returned(&fixture.db).await;
    assert!(
        returned < (rows / 2) as i64,
        "read {returned} documents for a page of 10 in a type of {rows}"
    );
    // Page 1 checks the liveness of about the window's ids, not of a fixed
    // batch of 512 (#2601).
    let largest = resource_memberships(&fixture.db).await;
    assert!(
        largest > 0 && largest <= unfiltered_walk_batch(11),
        "page 1 checked {largest} ids at once for a window of 11"
    );
    fixture.close().await;
}

/// The largest `$in` of any profiled command on `resources`.
async fn resource_memberships(db: &mongodb::Database) -> usize {
    collect_documents(
        db.collection::<Document>("system.profile")
            .find(doc! { "ns": format!("{}.resources", db.name()) })
            .await
            .unwrap(),
    )
    .await
    .unwrap()
    .iter()
    .filter_map(|operation| operation.get_document("command").ok())
    .map(|command| largest_membership(&Bson::Document(command.clone())))
    .max()
    .unwrap_or(0)
}

/// A parameter with few distinct values has equal-key groups far larger than
/// the window. When such a group is the first in key order, as both heads of
/// this `status` are, the window lies inside it and is read from the group in
/// id order (`unfiltered_first_group_window`): neither direction groups now,
/// although the descending head (3/4 of the type) is past
/// `unfiltered_walk_tie_allowance`, which used to hand it to the grouped
/// aggregate. A long group the walk reaches after other keys is read by id
/// too when the window ends in it, and grouped only when it cannot be
/// (`unfiltered_param_sort_gives_up_on_a_tie_past_its_allowance`).
#[tokio::test]
async fn unfiltered_param_sort_on_a_huge_head_tie_group_reads_it_by_id() {
    let rows = 2 * UNFILTERED_WALK_TIE_ROWS;
    let Some(fixture) = Fixture::new("sort-tie-budget", rows).await else {
        return;
    };
    let grouped = grouped_backend(&fixture);
    // 3 in 4 are `preliminary`, so the descending head is a tie of 3/4 of the
    // type, past the walk's allowance; the ascending head, `final`, is 1/4 and
    // within it. Both are first groups, read by id; the page is ordered by id
    // inside the tie either way.
    for (spec, groups) in [("-status", false), ("status", false)] {
        let query = paged(sort_by(spec, SearchParamType::Token), 10, 0);
        restart_profiling(&fixture.db, 64 * 1024 * 1024).await;
        let walked = answer(&fixture.backend, &fixture, &query).await;
        fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
        assert_eq!(
            !sort_key_group_commands(&fixture.db).await.is_empty(),
            groups,
            "_sort={spec}: a first group is read by id, never grouped"
        );
        assert_eq!(
            walked,
            answer(&grouped, &fixture, &query).await,
            "_sort={spec}"
        );
    }
    fixture.close().await;
}

#[tokio::test]
async fn unfiltered_param_sort_refills_the_page_past_stale_index_rows() {
    let Some(mut fixture) = Fixture::new("sort-stale-refill", 300).await else {
        return;
    };
    // Deleted resources keep their index rows (#1056); the 10 first `final`
    // ids are among them, so the first window of keys is mostly dead.
    fixture.mark_deleted(1, 41).await;
    let result = with_result_id_cap(
        CAP,
        fixture
            .backend
            .search(&fixture.tenant, &paged(status_sort(""), 10, 0)),
    )
    .await
    .unwrap();
    let expected: Vec<String> = sorted(
        fixture
            .rows
            .iter()
            .filter(|row| !row.deleted && row.status == "final")
            .map(|row| row.id.clone())
            .collect(),
    )
    .into_iter()
    .take(10)
    .collect();
    assert_eq!(expected.len(), 10);
    assert_eq!(page_ids(&result), expected);
    assert!(result.resources.page_info.has_next);
    fixture.close().await;
}

#[tokio::test]
async fn unfiltered_param_sort_orders_the_keyless_tail_by_id() {
    let Some(mut fixture) = Fixture::new("sort-keyless-tail", 60).await else {
        return;
    };
    fixture.mark_deleted(1, 4).await;
    let live = sorted(
        fixture
            .rows
            .iter()
            .filter(|row| !row.deleted)
            .map(|row| row.id.clone())
            .collect(),
    );
    // No row carries `method`: every resource is keyless and the order is id.
    for (offset, count) in [(0u32, 10u32), (10, 10), (40, 10)] {
        let result = with_result_id_cap(
            CAP,
            fixture
                .backend
                .search(&fixture.tenant, &paged(method_sort(), count, offset)),
        )
        .await
        .unwrap();
        let expected: Vec<String> = live
            .iter()
            .skip(offset as usize)
            .take(count as usize)
            .cloned()
            .collect();
        assert_eq!(page_ids(&result), expected, "offset {offset}");
        assert_eq!(
            result.resources.page_info.has_next,
            offset as usize + (count as usize) < live.len(),
            "offset {offset}"
        );
    }
    // The keyless tail follows the id tie-break direction, not the direction of
    // the parameter: `-method` alone still lists it in ascending id order.
    let result = with_result_id_cap(
        CAP,
        fixture.backend.search(
            &fixture.tenant,
            &paged(
                SortDirective::parse("-method").with_param_type(Some(SearchParamType::Token)),
                5,
                0,
            ),
        ),
    )
    .await
    .unwrap();
    let expected: Vec<String> = live.iter().take(5).cloned().collect();
    assert_eq!(page_ids(&result), expected);
    fixture.close().await;
}

#[tokio::test]
async fn unfiltered_param_sort_beyond_the_cap_answers_too_many_results() {
    let Some(fixture) = Fixture::new("sort-over-cap", 120).await else {
        return;
    };
    let within = with_result_id_cap(
        CAP,
        fixture
            .backend
            .search(&fixture.tenant, &paged(status_sort(""), 10, 40)),
    )
    .await
    .unwrap();
    assert_eq!(within.resources.items.len(), 10);
    let error = with_result_id_cap(
        CAP,
        fixture
            .backend
            .search(&fixture.tenant, &paged(status_sort(""), 10, 41)),
    )
    .await
    .expect_err("offset + count over the cap must be refused");
    assert!(too_many(&error), "unexpected error: {error:?}");
    fixture.close().await;
}

// #2588: a filtered parameter sort whose matches exceed the cap walks the
// sort parameter's rows in order. Each page must be the one the collected
// path gives when the cap covers the matches.

const WIDE: usize = 1_000;
const DAY_MS: i64 = 86_400_000;
const BASE_MS: i64 = 1_577_836_800_000; // 2020-01-01T00:00:00Z

fn at(ms: i64) -> DateTime {
    DateTime::from_millis(ms)
}

/// The first instant of the month `ms` falls in, and of the next one.
fn month_of(ms: i64) -> (DateTime, DateTime) {
    let day = chrono::DateTime::from_timestamp_millis(ms)
        .unwrap()
        .date_naive();
    let first = day.with_day(1).unwrap();
    let next = first.checked_add_months(chrono::Months::new(1)).unwrap();
    let millis = |date: chrono::NaiveDate| {
        date.and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis()
    };
    (at(millis(first)), at(millis(next)))
}

/// `date` rows of mixed precision (instants, days, months, some written
/// before #1391 without an end), many equal keys, a second value on some
/// resources and none on others; `value-quantity` rows on half of them.
async fn add_sort_rows(fixture: &Fixture) {
    let mut rows = Vec::new();
    for (number, row) in fixture.rows.iter().enumerate() {
        let number = number as i64;
        let day = BASE_MS + (number / 3) * DAY_MS;
        if number % 7 != 3 {
            let (start, end) = match number % 3 {
                0 => (at(day + 36_000_000), at(day + 36_000_001)),
                1 => (at(day), at(day + DAY_MS)),
                _ => month_of(day),
            };
            let mut date = doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
            "resource_id":&row.id, "param_name":"date", "value_date":start };
            if number % 10 != 5 {
                date.insert("value_date_end", end);
            }
            rows.push(date);
        }
        if number % 4 == 1 {
            rows.push(
                doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
                "resource_id":&row.id, "param_name":"date",
                "value_date":at(day + 40 * DAY_MS), "value_date_end":at(day + 41 * DAY_MS) },
            );
        }
        if number % 2 == 0 {
            let value = if number % 3 == 0 {
                Bson::Int32((number % 13) as i32)
            } else {
                Bson::Double((number % 13) as f64 + 0.5)
            };
            rows.push(
                doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
                "resource_id":&row.id, "param_name":"value-quantity",
                "value_quantity_value":value.clone(), "value_quantity_high":value },
            );
        }
    }
    fixture
        .db
        .collection::<Document>("search_index")
        .insert_many(rows)
        .await
        .unwrap();
}

/// Rows returned by the cursors hinted onto `idx_search_date_end`, their
/// `getMore`s included, as the profiler recorded them.
async fn sort_key_rows_returned(db: &mongodb::Database) -> i64 {
    let rows = collect_documents(
        db.collection::<Document>("system.profile")
            .find(doc! {})
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let returned = |row: &Document| {
        row.get_i64("nreturned")
            .or_else(|_| row.get_i32("nreturned").map(i64::from))
            .unwrap_or(0)
    };
    let walks = |row: &Document| {
        row.get_document("command")
            .is_ok_and(|command| command.get_str("hint") == Ok(SEARCH_DATE_END_INDEX))
    };
    let cursors: HashSet<i64> = rows
        .iter()
        .filter(|row| walks(row))
        .filter_map(|row| row.get_i64("cursorid").ok())
        .collect();
    rows.iter()
        .filter(|row| {
            walks(row)
                || (row.get_str("op") == Ok("getmore")
                    && row
                        .get_i64("cursorid")
                        .is_ok_and(|cursor| cursors.contains(&cursor)))
        })
        .map(returned)
        .sum()
}

fn sort_by(spec: &str, param_type: SearchParamType) -> SortDirective {
    SortDirective::parse(spec).with_param_type(Some(param_type))
}

fn filtered(params: Vec<SearchParameter>, sort: SortDirective, offset: u32) -> SearchQuery {
    let mut query = SearchQuery::new("Observation")
        .with_sort(sort)
        .with_count(10);
    query.parameters = params;
    query.offset = Some(offset);
    query.total = Some(TotalMode::Accurate);
    query
}

/// The query served with the cap covering its matches and with the cap
/// lowered below them: pages, `has_next` and totals must agree.
async fn assert_same_page(fixture: &Fixture, query: &SearchQuery, label: &str) {
    assert_same_page_on(&fixture.backend, &fixture.tenant, query, label).await;
}

async fn assert_same_page_on(
    backend: &MongoBackend,
    tenant: &TenantContext,
    query: &SearchQuery,
    label: &str,
) {
    let collected = with_result_id_cap(WIDE, backend.search(tenant, query))
        .await
        .unwrap_or_else(|error| panic!("{label}: collected path failed: {error:?}"));
    let walked = with_result_id_cap(CAP, backend.search(tenant, query))
        .await
        .unwrap_or_else(|error| panic!("{label}: walked path failed: {error:?}"));
    assert_eq!(page_ids(&walked), page_ids(&collected), "{label}: page");
    assert_eq!(
        walked.resources.page_info.has_next, collected.resources.page_info.has_next,
        "{label}: has_next"
    );
    assert_eq!(walked.total, collected.total, "{label}: total");
}

fn not_final() -> SearchParameter {
    not_status("final")
}

#[tokio::test]
async fn over_cap_param_sort_pages_match_the_collected_order() {
    let Some(mut fixture) = Fixture::new("sort-walk-parity", 300).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    // Deleted resources keep their search rows; some carry the first keys.
    fixture.mark_deleted(1, 12).await;
    fixture.mark_deleted(150, 160).await;
    let filters: Vec<(&str, Vec<SearchParameter>)> = vec![
        ("code", vec![parameter("code", "base")]),
        ("status", vec![parameter("status", "preliminary")]),
        ("not", vec![parameter("code", "base"), not_final()]),
        (
            "missing",
            vec![parameter("code", "base"), missing_method("true")],
        ),
    ];
    let sorts = [
        ("date", SearchParamType::Date),
        ("-date", SearchParamType::Date),
        ("status", SearchParamType::Token),
        ("-status", SearchParamType::Token),
        ("value-quantity", SearchParamType::Quantity),
        ("-value-quantity", SearchParamType::Quantity),
    ];
    for (filter_label, params) in &filters {
        for (spec, param_type) in sorts {
            for offset in [0u32, 10, 40] {
                let query = filtered(params.clone(), sort_by(spec, param_type), offset);
                let label = format!("{filter_label} _sort={spec} offset {offset}");
                assert_same_page(&fixture, &query, &label).await;
            }
        }
    }
    fixture.close().await;
}

#[tokio::test]
async fn over_cap_param_sort_reaches_the_keyless_tail_in_id_order() {
    let Some(fixture) = Fixture::new("sort-walk-tail", 120).await else {
        return;
    };
    // Only 10 resources carry `date`: every page past them is keyless.
    let rows: Vec<Document> = fixture.rows[..10]
        .iter()
        .enumerate()
        .map(|(number, row)| {
            doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
            "resource_id":&row.id, "param_name":"date",
            "value_date":at(BASE_MS + number as i64 * DAY_MS),
            "value_date_end":at(BASE_MS + (number as i64 + 1) * DAY_MS) }
        })
        .collect();
    fixture
        .db
        .collection::<Document>("search_index")
        .insert_many(rows)
        .await
        .unwrap();
    for spec in ["date", "-date"] {
        for offset in [0u32, 5, 30, 40] {
            let query = filtered(
                vec![parameter("code", "base")],
                sort_by(spec, SearchParamType::Date),
                offset,
            );
            assert_same_page(&fixture, &query, &format!("_sort={spec} offset {offset}")).await;
        }
    }
    fixture.close().await;
}

#[tokio::test]
async fn over_cap_param_sort_with_only_resource_level_filters_walks() {
    let Some(fixture) = Fixture::new("sort-walk-resource-level", 200).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    let mut updated = parameter("_lastUpdated", "gt2000-01-01");
    updated.param_type = SearchParamType::Date;
    updated.values = vec![SearchValue::parse("gt2000-01-01")];
    for spec in ["date", "-date"] {
        let query = filtered(
            vec![updated.clone()],
            sort_by(spec, SearchParamType::Date),
            10,
        );
        assert_same_page(&fixture, &query, &format!("_lastUpdated _sort={spec}")).await;
    }
    fixture.close().await;
}

#[tokio::test]
async fn over_cap_param_sort_first_page_reads_a_bounded_window() {
    let rows = CANDIDATE_BATCH_SIZE * 4;
    let Some(fixture) = Fixture::new("sort-walk-bounded-read", rows).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    let mut query = filtered(
        vec![parameter("code", "base")],
        sort_by("-date", SearchParamType::Date),
        0,
    );
    query.total = Some(TotalMode::None);
    restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
    let walked = with_result_id_cap(CAP, fixture.backend.search(&fixture.tenant, &query))
        .await
        .unwrap();
    fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
    assert_eq!(walked.resources.items.len(), 10);
    assert!(walked.resources.page_info.has_next);
    // The failed collection before the walk is not part of it, so only the
    // rows the sort-key cursors returned are counted.
    let returned = sort_key_rows_returned(&fixture.db).await;
    assert!(
        returned < rows as i64,
        "the walk read {returned} sort-key rows for a page of 10 over {rows} matches"
    );
    let collected = with_result_id_cap(WIDE * 4, fixture.backend.search(&fixture.tenant, &query))
        .await
        .unwrap();
    assert_eq!(page_ids(&walked), page_ids(&collected));
    fixture.close().await;
}

/// A second backend on the fixture's database after `idx_search_date_end` is
/// dropped, booted with automatic builds off, as a node upgraded before the
/// index is pre-built: the existing indexes are verified, date-end is not.
async fn boot_without_date_end(fixture: &Fixture) -> MongoBackend {
    fixture
        .db
        .collection::<Document>("search_index")
        .drop_index(SEARCH_DATE_END_INDEX)
        .await
        .unwrap();
    let mut config = fixture.backend.config().clone();
    config.index_build = IndexBuildMode::Off;
    let backend = MongoBackend::new(config).unwrap();
    backend.init_schema().await.unwrap();
    assert_eq!(
        backend.wait_for_search_index_build().await,
        Some(crate::backends::mongodb::BuildOutcome::Skipped {
            missing: vec![SEARCH_DATE_END_INDEX.into()],
        })
    );
    assert!(backend.search_indexes_ready());
    assert!(!backend.date_end_index_ready());
    backend
}

/// Whether any profiled command hinted `index`.
async fn hinted(db: &mongodb::Database, index: &str) -> bool {
    !collect_documents(
        db.collection::<Document>("system.profile")
            .find(doc! { "command.hint": index })
            .await
            .unwrap(),
    )
    .await
    .unwrap()
    .is_empty()
}

#[tokio::test]
async fn over_cap_descending_date_sort_waits_for_the_date_end_index() {
    let Some(fixture) = Fixture::new("sort-walk-date-end-missing", 300).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    let backend = boot_without_date_end(&fixture).await;
    let mut descending = filtered(
        vec![parameter("code", "base")],
        sort_by("-date", SearchParamType::Date),
        0,
    );
    descending.total = Some(TotalMode::None);
    restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
    let outcome = with_result_id_cap(CAP, backend.search(&fixture.tenant, &descending)).await;
    fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
    let error = outcome.expect_err("-date over the cap must wait for idx_search_date_end");
    assert!(too_many(&error), "unexpected error: {error:?}");
    assert!(!hinted(&fixture.db, SEARCH_DATE_END_INDEX).await);
    // The verified existing indexes still serve the other walks: answering
    // past the cap at all means the walk served the page.
    for (spec, param_type) in [
        ("date", SearchParamType::Date),
        ("status", SearchParamType::Token),
        ("-status", SearchParamType::Token),
    ] {
        for offset in [0u32, 40] {
            let query = filtered(
                vec![parameter("code", "base")],
                sort_by(spec, param_type),
                offset,
            );
            let label = format!("date-end missing _sort={spec} offset {offset}");
            assert_same_page_on(&backend, &fixture.tenant, &query, &label).await;
        }
    }
    fixture.close().await;
}

#[tokio::test]
async fn over_cap_param_sort_beyond_the_cap_or_on_two_keys_answers_too_many_results() {
    let Some(fixture) = Fixture::new("sort-walk-refusals", 120).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    let deep = filtered(
        vec![parameter("code", "base")],
        sort_by("date", SearchParamType::Date),
        41,
    );
    let error = with_result_id_cap(CAP, fixture.backend.search(&fixture.tenant, &deep))
        .await
        .expect_err("offset + count over the cap must be refused");
    assert!(too_many(&error), "unexpected error: {error:?}");
    let mut two_keys = filtered(
        vec![parameter("code", "base")],
        sort_by("date", SearchParamType::Date),
        0,
    );
    two_keys
        .sort
        .push(sort_by("status", SearchParamType::Token));
    let error = with_result_id_cap(CAP, fixture.backend.search(&fixture.tenant, &two_keys))
        .await
        .expect_err("a two-key sort over the cap keeps the collected path");
    assert!(too_many(&error), "unexpected error: {error:?}");
    fixture.close().await;
}

#[test]
fn param_sort_window_bounds_large_ties_in_both_id_directions() {
    use crate::types::SortDirection;

    for direction in [SortDirection::Ascending, SortDirection::Descending] {
        let wanted = 11; // The page prefix includes its extra has-next match.
        let mut window = ParamSortWindow::new(wanted, direction);
        let mut expected = Vec::new();
        for number in (0..4096).map(|number| number * 7919 % 4096) {
            let id = format!("{number:064}");
            let matches = number % 3 != 0;
            if matches {
                expected.push(id.clone());
            }
            assert!(!window.push(id, Bson::String("same".into()), matches));
            assert!(window.ordered.len() + window.tied.len() <= wanted);
        }
        expected.sort();
        if direction == SortDirection::Descending {
            expected.reverse();
        }
        expected.truncate(wanted);
        // End of input must emit the final tie even without a following key.
        assert_eq!(window.finish(), expected);
    }
}

#[test]
fn param_sort_window_bounds_completed_keys_and_closes_ties_on_rejected_rows() {
    use crate::types::SortDirection;

    for direction in [SortDirection::Ascending, SortDirection::Descending] {
        let wanted = 7;
        let mut window = ParamSortWindow::new(wanted, direction);
        for id in ["b", "c", "a"] {
            assert!(!window.push(id.into(), Bson::Int32(1), true));
        }
        let mut tied = Vec::new();
        for number in (0..2048).rev() {
            let id = format!("tie-{number:04}");
            let matches = number % 2 == 1;
            if matches {
                tied.push(id.clone());
            }
            assert!(!window.push(id, Bson::Int32(2), matches));
            assert_eq!(window.ordered.len(), 3);
            assert!(window.ordered.len() + window.tied.len() <= wanted);
        }
        // The next key completes the window even though its resource fails
        // membership. It cannot enter the result or keep the prior tie open.
        assert!(window.push("rejected".into(), Bson::Int32(3), false));
        assert_eq!(window.ordered.len(), wanted);
        assert!(window.tied.is_empty());
        let mut expected: Vec<String> = ["a", "b", "c"].map(str::to_owned).into();
        tied.sort();
        if direction == SortDirection::Descending {
            expected.reverse();
            tied.reverse();
        }
        expected.extend(tied.into_iter().take(wanted - expected.len()));
        assert_eq!(window.finish(), expected);
    }
}

#[test]
fn param_sort_window_returns_a_short_final_window() {
    use crate::types::SortDirection;

    let mut window = ParamSortWindow::new(4, SortDirection::Ascending);
    assert!(!window.push("rejected".into(), Bson::Int32(0), false));
    assert!(!window.push("b".into(), Bson::Int32(1), true));
    assert!(!window.push("a".into(), Bson::Int32(1), true));
    assert!(!window.push("c".into(), Bson::Int32(2), true));
    assert_eq!(window.finish(), ["a", "b", "c"]);
}

/// Inspect every nested `$in`, including membership predicates inside an
/// aggregation's `$and`. Looking only at returned rows misses oversized
/// commands that a small requested page can issue.
fn largest_membership(value: &Bson) -> usize {
    match value {
        Bson::Document(document) => document
            .iter()
            .map(|(key, value)| {
                let own = if key == "$in" {
                    value.as_array().map_or(0, Vec::len)
                } else {
                    0
                };
                own.max(largest_membership(value))
            })
            .max()
            .unwrap_or(0),
        Bson::Array(values) => values.iter().map(largest_membership).max().unwrap_or(0),
        _ => 0,
    }
}

async fn assert_sort_membership_commands_are_bounded(db: &mongodb::Database) {
    let operations = collect_documents(
        db.collection::<Document>("system.profile")
            .find(doc! {})
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let mut largest = 0;
    for operation in operations {
        let Ok(command) = operation.get_document("command") else {
            continue;
        };
        let count = largest_membership(&Bson::Document(command.clone()));
        largest = largest.max(count);
        assert!(
            count <= CANDIDATE_BATCH_SIZE,
            "oversized membership: {command:?}"
        );
        assert!(
            mongodb::bson::to_vec(command).unwrap().len() < 128 * 1024,
            "a bounded membership command with 64-character ids should fit in 128 KiB"
        );
    }
    assert_eq!(
        largest, CANDIDATE_BATCH_SIZE,
        "must observe a full membership batch"
    );
}

#[tokio::test]
async fn over_cap_param_sort_bounds_large_ties_and_matches_collected_pages() {
    let rows = CANDIDATE_BATCH_SIZE * 3;
    let Some(mut fixture) = Fixture::new("sort-walk-large-tie", rows).await else {
        return;
    };
    // Use the full FHIR id length in actual membership commands. Keep ids in
    // resources, bodies and search rows consistent with the fixture oracle.
    let suffix = "x".repeat(58);
    fixture
        .db
        .collection::<Document>("resources")
        .update_many(
            doc! {},
            vec![doc! { "$set": {
                "id": { "$concat": ["$id", &suffix] },
                "data.id": { "$concat": ["$id", &suffix] },
            } }],
        )
        .await
        .unwrap();
    fixture
        .db
        .collection::<Document>("search_index")
        .update_many(
            doc! {},
            vec![doc! { "$set": { "resource_id": { "$concat": ["$resource_id", &suffix] } } }],
        )
        .await
        .unwrap();
    for row in &mut fixture.rows {
        row.id.push_str(&suffix);
    }
    fixture.mark_deleted(1, 12).await;
    fixture.mark_deleted(700, 710).await;
    let mut sort_rows = Vec::new();
    for (number, row) in fixture.rows.iter().enumerate() {
        sort_rows.push(index_row(&row.id, "method", "same"));
        if number % 17 == 0 {
            sort_rows.push(index_row(&row.id, "method", "same"));
        }
        // A second key on matching resources checks first-key deduplication
        // in both directions, with the large tie still needed for each page.
        if number == 17 || number == 21 {
            let value = if number == 17 { "a" } else { "z" };
            sort_rows.push(index_row(&row.id, "method", value));
        }
    }
    fixture
        .db
        .collection::<Document>("search_index")
        .insert_many(sort_rows)
        .await
        .unwrap();

    for spec in ["method", "-method"] {
        for id_spec in ["_id", "-_id"] {
            let mut expected: Vec<_> = fixture
                .rows
                .iter()
                .enumerate()
                .filter(|(_, row)| !row.deleted && row.status != "final")
                .map(|(number, row)| {
                    let key = match (spec, number) {
                        ("method", 17) => "a",
                        ("-method", 21) => "z",
                        _ => "same",
                    };
                    (key, row.id.clone())
                })
                .collect();
            expected.sort_by(|(a_key, a_id), (b_key, b_id)| {
                let order = if spec == "method" {
                    a_key.cmp(b_key)
                } else {
                    b_key.cmp(a_key)
                };
                order.then_with(|| {
                    if id_spec == "_id" {
                        a_id.cmp(b_id)
                    } else {
                        b_id.cmp(a_id)
                    }
                })
            });
            for offset in [0, 40] {
                let mut query = filtered(
                    vec![parameter("code", "base"), not_final()],
                    sort_by(spec, SearchParamType::Token),
                    offset,
                );
                query.sort.push(SortDirective::parse(id_spec));
                query.total = Some(TotalMode::None);
                let collected =
                    with_result_id_cap(rows * 2, fixture.backend.search(&fixture.tenant, &query))
                        .await
                        .unwrap();
                restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
                let walked =
                    with_result_id_cap(CAP, fixture.backend.search(&fixture.tenant, &query))
                        .await
                        .unwrap();
                fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
                let label = format!("{spec},{id_spec} offset {offset}");
                let expected_page: Vec<_> = expected
                    .iter()
                    .skip(offset as usize)
                    .take(10)
                    .map(|(_, id)| id.clone())
                    .collect();
                assert_eq!(
                    page_ids(&walked),
                    expected_page,
                    "{label}: independent order"
                );
                assert_eq!(page_ids(&walked), page_ids(&collected), "{label}: parity");
                assert!(walked.resources.page_info.has_next, "{label}: extra match");
                assert_eq!(
                    walked.resources.page_info.has_next, collected.resources.page_info.has_next,
                    "{label}: has_next parity"
                );
                assert_sort_membership_commands_are_bounded(&fixture.db).await;
            }
        }
    }
    fixture.close().await;
}

#[cfg(feature = "R4")]
#[tokio::test]
async fn over_cap_version_filtered_sort_keeps_the_documented_total_boundary() {
    let Some(fixture) = Fixture::new("sort-walk-version-total", 200).await else {
        return;
    };
    let other_version: Vec<_> = fixture.rows[..30]
        .iter()
        .map(|row| row.id.clone())
        .collect();
    fixture
        .db
        .collection::<Document>("resources")
        .update_many(
            doc! { "id": { "$in": &other_version } },
            doc! { "$set": { "fhir_version": "5.0" } },
        )
        .await
        .unwrap();
    let mut query = filtered(vec![parameter("code", "base")], status_sort(""), 0)
        .with_fhir_version(helios_fhir::FhirVersion::R4);
    let collected = with_result_id_cap(WIDE, fixture.backend.search(&fixture.tenant, &query))
        .await
        .unwrap();
    assert_eq!(collected.total, Some(170));
    let error = with_result_id_cap(CAP, fixture.backend.search(&fixture.tenant, &query))
        .await
        .expect_err("version-restricted accurate totals retain the collected-path cap");
    assert!(too_many(&error), "unexpected error: {error:?}");

    query.total = Some(TotalMode::None);
    let walked = with_result_id_cap(CAP, fixture.backend.search(&fixture.tenant, &query))
        .await
        .unwrap();
    assert_eq!(page_ids(&walked), page_ids(&collected));
    assert!(
        page_ids(&walked)
            .iter()
            .all(|id| !other_version.contains(id))
    );
    assert!(walked.resources.page_info.has_next);
    assert_eq!(walked.total, None);
    fixture.close().await;
}

/// The `$count` aggregations on `resources` the profiler recorded: one for
/// the single exact-total aggregation, two for the split counts of #2233.
async fn resource_counts(db: &mongodb::Database) -> Vec<Document> {
    db.run_command(doc! { "profile": 0 }).await.unwrap();
    let rows = collect_documents(
        db.collection::<Document>("system.profile")
            .find(doc! { "command.aggregate": "resources" })
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    rows.into_iter()
        .filter_map(|row| row.get_document("command").ok().cloned())
        .filter(|command| {
            command.get_array("pipeline").is_ok_and(|pipeline| {
                pipeline
                    .last()
                    .and_then(Bson::as_document)
                    .is_some_and(|stage| stage.contains_key("$count"))
            })
        })
        .collect()
}

/// #2233: behind a `_sort=<parameter>` over the cap, the total is the
/// unsorted query's and keeps the single aggregation, for a pure metadata
/// `:missing=true` and for a mixed one; `search_count` of the same pure
/// query takes the split counts. Every total equals the collected path's
/// and the rows'.
#[tokio::test]
async fn over_cap_param_sort_missing_total_keeps_the_single_aggregation() {
    let Some(mut fixture) = Fixture::new("sort-walk-missing-total", 300).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    fixture.mark_deleted(1, 12).await;
    // Every tenth resource stays unstamped (no `method` row: missing); every
    // fourth other one is stamped as having `method`; the rest are stamped
    // as missing it.
    let unstamped = |n: usize| n % 10 == 3;
    let stamped_present = |n: usize| !unstamped(n) && n % 4 == 1;
    let resources = fixture.db.collection::<Document>("resources");
    for (names, missing) in [(vec!["method"], true), (vec![], false)] {
        let ids: Vec<String> = (0..fixture.rows.len())
            .filter(|n| !unstamped(*n) && stamped_present(*n) != missing)
            .map(|n| fixture.rows[n].id.clone())
            .collect();
        resources
            .update_many(
                doc! { "tenant_id": PLAN_TENANT, "id": { "$in": ids } },
                doc! { "$set": { "missing_params": names } },
            )
            .await
            .unwrap();
    }
    trust_missing_metadata(&fixture.backend, &fixture.db).await;
    let lacks_method = |n: usize| !fixture.rows[n].deleted && !stamped_present(n);
    let pure = (0..fixture.rows.len()).filter(|n| lacks_method(*n)).count() as u64;
    let shapes: [(&str, Vec<SearchParameter>, u64); 2] = [
        ("pure", vec![missing_method("true")], pure),
        (
            "mixed",
            vec![missing_method("true"), not_final()],
            (0..fixture.rows.len())
                .filter(|n| lacks_method(*n) && fixture.rows[*n].status != "final")
                .count() as u64,
        ),
    ];
    for (label, params, expected) in shapes {
        assert!(
            expected as usize > CAP,
            "{label}: the cell must cross the cap"
        );
        let query = filtered(params.clone(), status_sort(""), 0);
        let collected = with_result_id_cap(WIDE, fixture.backend.search(&fixture.tenant, &query))
            .await
            .unwrap_or_else(|error| panic!("{label}: collected path failed: {error:?}"));
        restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
        let walked = with_result_id_cap(CAP, fixture.backend.search(&fixture.tenant, &query))
            .await
            .unwrap_or_else(|error| panic!("{label}: walked path failed: {error:?}"));
        let counts = resource_counts(&fixture.db).await;
        assert_eq!(walked.total, Some(expected), "{label}: total over the cap");
        assert_eq!(collected.total, Some(expected), "{label}: collected total");
        assert_eq!(page_ids(&walked), page_ids(&collected), "{label}: page");
        assert_eq!(
            counts.len(),
            1,
            "{label}: the total over the cap is one aggregation: {counts:?}"
        );
        assert!(
            format!("{:?}", counts[0]).contains("search_rows_pending")
                && format!("{:?}", counts[0]).contains("$or"),
            "{label}: the single aggregation's `$or` of stamped and unstamped: {counts:?}"
        );
    }
    // Positive control: the same pure total, not behind the sort, splits.
    let mut query = SearchQuery::new("Observation").with_parameter(missing_method("true"));
    query.total = Some(TotalMode::Accurate);
    restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
    let total = fixture
        .backend
        .search_count(&fixture.tenant, &query)
        .await
        .unwrap();
    let counts = resource_counts(&fixture.db).await;
    assert_eq!(total, pure);
    // The two split counts, with the guard's population count (no
    // `missing_params` array, `missing_params: null`) before, between and
    // after them.
    let kinds: Vec<&str> = counts
        .iter()
        .map(|count| {
            let text = format!("{count:?}");
            if text.contains("$or") {
                "single"
            } else if text.contains("\"missing_params\": Null") {
                "population"
            } else if text.contains("search_rows_pending") {
                "unstamped"
            } else {
                "stamped"
            }
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "population",
            "stamped",
            "population",
            "unstamped",
            "population"
        ],
        "search_count splits: {counts:?}"
    );
    fixture.close().await;
}

// #2601: an unfiltered descending date sort walks `idx_search_date_end`
// instead of grouping every row of the parameter.

fn unfiltered_desc_date(offset: u32) -> SearchQuery {
    let mut query = paged(sort_by("-date", SearchParamType::Date), 10, offset);
    query.total = Some(TotalMode::Accurate);
    query
}

#[tokio::test]
async fn unfiltered_descending_date_sort_walk_matches_the_grouped_pages() {
    let Some(mut fixture) = Fixture::new("sort-unfiltered-date-walk", 300).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    // Stale index rows of deleted resources must not take page slots.
    fixture.mark_deleted(1, 20).await;
    let mut walked = Vec::new();
    for offset in [0u32, 10, 40, 200] {
        let result = with_result_id_cap(
            WIDE,
            fixture
                .backend
                .search(&fixture.tenant, &unfiltered_desc_date(offset)),
        )
        .await
        .unwrap();
        walked.push((
            page_ids(&result),
            result.resources.page_info.has_next,
            result.total,
        ));
    }
    // Same pages without the index: the grouped aggregate answers.
    let grouped_backend = boot_without_date_end(&fixture).await;
    for (offset, walked) in [0u32, 10, 40, 200].into_iter().zip(walked) {
        let result = with_result_id_cap(
            WIDE,
            grouped_backend.search(&fixture.tenant, &unfiltered_desc_date(offset)),
        )
        .await
        .unwrap();
        assert_eq!(walked.0, page_ids(&result), "offset {offset}: page");
        assert_eq!(
            walked.1, result.resources.page_info.has_next,
            "offset {offset}: has_next"
        );
        assert_eq!(walked.2, result.total, "offset {offset}: total");
    }
    fixture.close().await;
}

#[tokio::test]
async fn unfiltered_descending_date_sort_does_not_group_the_parameter() {
    let Some(fixture) = Fixture::new("sort-unfiltered-date-no-group", 300).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
    with_result_id_cap(
        WIDE,
        fixture
            .backend
            .search(&fixture.tenant, &unfiltered_desc_date(0)),
    )
    .await
    .unwrap();
    fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
    assert!(hinted(&fixture.db, SEARCH_DATE_END_INDEX).await);
    let grouped = collect_documents(
        fixture
            .db
            .collection::<Document>("system.profile")
            .find(doc! { "command.pipeline.$group.key0": { "$exists": true } })
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert!(
        grouped.is_empty(),
        "the sort-key $group ran for the unfiltered walk: {grouped:?}"
    );
    fixture.close().await;
}

/// The unfiltered `-date` answer with the walk (`idx_search_date_end` present)
/// and with the grouped aggregate (it is missing) agree page by page at the
/// edges of the keyed prefix and of the live set, with and without a total.
#[tokio::test]
async fn unfiltered_descending_date_sort_matches_at_the_keyed_keyless_boundary() {
    let Some(mut fixture) = Fixture::new("sort-unfiltered-date-boundary", 300).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    fixture.mark_deleted(1, 20).await;
    // Resources with a date row come first; the rest follow in id order.
    let live = fixture.rows.iter().filter(|row| !row.deleted).count();
    let keyed = fixture
        .rows
        .iter()
        .enumerate()
        .filter(|(number, row)| !row.deleted && (number % 7 != 3 || number % 4 == 1))
        .count();
    assert!(keyed < live, "the fixture needs a keyless tail");
    let mut offsets = vec![
        keyed - 10,
        keyed - 9,
        keyed - 1,
        keyed,
        keyed + 1,
        live - 10,
        live - 9,
        live,
        live + 1,
    ];
    offsets.sort_unstable();
    offsets.dedup();
    let query = |offset: usize, total: TotalMode| {
        let mut query = paged(sort_by("-date", SearchParamType::Date), 10, offset as u32);
        query.total = Some(total);
        query
    };
    let mut walked = Vec::new();
    for total in [TotalMode::None, TotalMode::Accurate] {
        for &offset in &offsets {
            let result = with_result_id_cap(
                WIDE,
                fixture
                    .backend
                    .search(&fixture.tenant, &query(offset, total)),
            )
            .await
            .unwrap();
            walked.push((
                (offset, total),
                page_ids(&result),
                result.resources.page_info.has_next,
                result.total,
            ));
        }
    }
    let grouped_backend = boot_without_date_end(&fixture).await;
    for ((offset, total), ids, has_next, count) in walked {
        let result = with_result_id_cap(
            WIDE,
            grouped_backend.search(&fixture.tenant, &query(offset, total)),
        )
        .await
        .unwrap();
        let label = format!("offset {offset} total {total:?}");
        assert_eq!(ids, page_ids(&result), "{label}: page");
        assert_eq!(
            has_next, result.resources.page_info.has_next,
            "{label}: has_next"
        );
        assert_eq!(count, result.total, "{label}: total");
        assert_eq!(
            has_next,
            offset + ids.len() < live,
            "{label}: has_next against the live count"
        );
    }
    fixture.close().await;
}

/// With `idx_search_date_end` missing the unfiltered `-date` sort never
/// hints it and the grouped aggregate (the old path) runs: the positive control for the
/// `$group.key0` check of the walk.
#[tokio::test]
async fn unfiltered_descending_date_sort_groups_the_parameter_without_the_end_index() {
    let Some(fixture) = Fixture::new("sort-unfiltered-date-grouped", 300).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    let backend = boot_without_date_end(&fixture).await;
    restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
    with_result_id_cap(
        WIDE,
        backend.search(&fixture.tenant, &unfiltered_desc_date(0)),
    )
    .await
    .unwrap();
    fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
    assert!(!hinted(&fixture.db, SEARCH_DATE_END_INDEX).await);
    let grouped = collect_documents(
        fixture
            .db
            .collection::<Document>("system.profile")
            .find(doc! { "command.pipeline.$group.key0": { "$exists": true } })
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert!(
        !grouped.is_empty(),
        "the sort-key $group must run on the grouped path"
    );
    fixture.close().await;
}

#[tokio::test]
async fn unfiltered_descending_date_sort_falls_back_when_the_index_is_dropped_hot() {
    let Some(fixture) = Fixture::new("sort-unfiltered-date-hot-drop", 300).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    let expected = with_result_id_cap(
        WIDE,
        fixture
            .backend
            .search(&fixture.tenant, &unfiltered_desc_date(0)),
    )
    .await
    .unwrap();
    // The running backend still believes the index is built.
    fixture
        .db
        .collection::<Document>("search_index")
        .drop_index(SEARCH_DATE_END_INDEX)
        .await
        .unwrap();
    assert!(fixture.backend.date_end_index_ready());
    let result = with_result_id_cap(
        WIDE,
        fixture
            .backend
            .search(&fixture.tenant, &unfiltered_desc_date(0)),
    )
    .await
    .expect("a missing date end index must not fail the sort");
    assert_eq!(page_ids(&result), page_ids(&expected));
    assert_eq!(result.total, expected.total);
    fixture.close().await;
}

// #2601: every typed single-key unfiltered sort walks its value index
// instead of grouping every row of the parameter, ascending and descending.

/// The sorts the walk serves, with the type the server resolves them to.
fn walked_sorts() -> Vec<(&'static str, SearchParamType)> {
    vec![
        ("date", SearchParamType::Date),
        ("status", SearchParamType::Token),
        ("value-quantity", SearchParamType::Quantity),
        ("family", SearchParamType::String),
        ("probability", SearchParamType::Number),
        ("focus", SearchParamType::Reference),
        ("url", SearchParamType::Uri),
    ]
}

/// Adds the rows `walked_sorts` need beyond `add_sort_rows`: a string, a
/// number, a reference and a uri, each with many equal keys, a second value
/// on some resources (the first in key order must win) and none on others.
async fn add_typed_sort_rows(fixture: &Fixture) {
    let mut rows = Vec::new();
    for (number, row) in fixture.rows.iter().enumerate() {
        let bucket = (number * 7) % 23;
        let mut push = |name: &str, field: &str, value: Bson| {
            rows.push(
                doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
                "resource_id":&row.id, "param_name":name, field:value },
            );
        };
        if number % 5 != 2 {
            push(
                "family",
                "value_string",
                Bson::String(format!("f{bucket:02}")),
            );
            push("probability", "value_number", {
                if number % 2 == 0 {
                    Bson::Int32(bucket as i32)
                } else {
                    Bson::Double(bucket as f64 + 0.25)
                }
            });
            push(
                "focus",
                "value_reference",
                Bson::String(format!("Patient/p{bucket:02}")),
            );
            push(
                "url",
                "value_uri",
                Bson::String(format!("urn:u:{bucket:02}")),
            );
        }
        if number % 6 == 0 {
            let other = (number * 11) % 29;
            push(
                "family",
                "value_string",
                Bson::String(format!("f{other:02}")),
            );
            push(
                "probability",
                "value_number",
                Bson::Double(other as f64 + 0.5),
            );
            push(
                "focus",
                "value_reference",
                Bson::String(format!("Patient/p{other:02}")),
            );
            push(
                "url",
                "value_uri",
                Bson::String(format!("urn:u:{other:02}")),
            );
            // A second `status` value in key order on top of the fixture's.
            push(
                "status",
                "value_token_code",
                Bson::String(format!("s{other:02}")),
            );
        }
    }
    fixture
        .db
        .collection::<Document>("search_index")
        .insert_many(rows)
        .await
        .unwrap();
}

/// A backend on the fixture's database that never verified its indexes, so
/// every parameter sort groups the rows (the oracle of the walk).
fn grouped_backend(fixture: &Fixture) -> MongoBackend {
    let mut config = fixture.backend.config().clone();
    config.index_build = IndexBuildMode::Off;
    let backend = MongoBackend::new(config).unwrap();
    assert!(!backend.search_indexes_ready());
    backend
}

fn unfiltered_sort(spec: &str, param_type: SearchParamType, offset: u32) -> SearchQuery {
    let mut query = paged(sort_by(spec, param_type), 10, offset);
    query.total = Some(TotalMode::Accurate);
    query
}

/// What a search answered: its page, `has_next` and total.
async fn answer(
    backend: &MongoBackend,
    fixture: &Fixture,
    query: &SearchQuery,
) -> (Vec<String>, bool, Option<u64>) {
    answer_capped(backend, fixture, query, WIDE).await
}

/// [`answer`] under the id-set cap `cap`, for windows deeper than `WIDE`.
async fn answer_capped(
    backend: &MongoBackend,
    fixture: &Fixture,
    query: &SearchQuery,
    cap: usize,
) -> (Vec<String>, bool, Option<u64>) {
    let result = with_result_id_cap(cap, backend.search(&fixture.tenant, query))
        .await
        .unwrap();
    (
        page_ids(&result),
        result.resources.page_info.has_next,
        result.total,
    )
}

fn both_directions() -> Vec<(String, SearchParamType)> {
    walked_sorts()
        .into_iter()
        .flat_map(|(name, param_type)| {
            [
                (name.to_owned(), param_type),
                (format!("-{name}"), param_type),
            ]
        })
        .collect()
}

#[tokio::test]
async fn unfiltered_param_sorts_walk_and_match_the_grouped_pages() {
    let Some(mut fixture) = Fixture::new("sort-unfiltered-walk-parity", 300).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    add_typed_sort_rows(&fixture).await;
    // Stale index rows of deleted resources must not take page slots.
    fixture.mark_deleted(1, 20).await;
    let grouped = grouped_backend(&fixture);
    for (spec, param_type) in both_directions() {
        for offset in [0u32, 10, 40, 200] {
            let query = unfiltered_sort(&spec, param_type, offset);
            let label = format!("_sort={spec} offset {offset}");
            let walked = answer(&fixture.backend, &fixture, &query).await;
            let expected = answer(&grouped, &fixture, &query).await;
            assert_eq!(walked.0, expected.0, "{label}: page");
            assert_eq!(walked.1, expected.1, "{label}: has_next");
            assert_eq!(walked.2, expected.2, "{label}: total");
        }
    }
    fixture.close().await;
}

/// Pages around the end of the keyed prefix and of the live set agree, with
/// and without a total, for every walked sort.
#[tokio::test]
async fn unfiltered_param_sorts_match_at_the_keyed_keyless_boundary() {
    let Some(mut fixture) = Fixture::new("sort-unfiltered-walk-boundary", 300).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    add_typed_sort_rows(&fixture).await;
    fixture.mark_deleted(1, 20).await;
    let live_ids: HashSet<String> = fixture
        .rows
        .iter()
        .filter(|row| !row.deleted)
        .map(|row| row.id.clone())
        .collect();
    let live = live_ids.len();
    let grouped = grouped_backend(&fixture);
    for (spec, param_type) in both_directions() {
        let name = spec.trim_start_matches('-');
        let keyed: HashSet<String> = fixture
            .db
            .collection::<Document>("search_index")
            .distinct("resource_id", doc! { "param_name": name })
            .await
            .unwrap()
            .into_iter()
            .filter_map(|id| id.as_str().map(ToOwned::to_owned))
            .filter(|id| live_ids.contains(id))
            .collect();
        let keyed = keyed.len();
        // `status` is on every resource: it has no keyless tail, its keyed
        // prefix ends where the live set does.
        assert!(
            keyed < live || name == "status",
            "_sort={spec}: the fixture needs a keyless tail"
        );
        let mut offsets = vec![live - 10, live - 9, live, live + 1];
        if keyed < live {
            offsets.extend([keyed - 10, keyed - 9, keyed - 1, keyed, keyed + 1]);
        }
        offsets.sort_unstable();
        offsets.dedup();
        for total in [TotalMode::None, TotalMode::Accurate] {
            for &offset in &offsets {
                let mut query = unfiltered_sort(&spec, param_type, offset as u32);
                query.total = Some(total);
                let label = format!("_sort={spec} offset {offset} total {total:?}");
                let walked = answer(&fixture.backend, &fixture, &query).await;
                let expected = answer(&grouped, &fixture, &query).await;
                assert_eq!(walked.0, expected.0, "{label}: page");
                assert_eq!(walked.1, expected.1, "{label}: has_next");
                assert_eq!(walked.2, expected.2, "{label}: total");
                assert_eq!(
                    walked.1,
                    offset + walked.0.len() < live,
                    "{label}: has_next against the live count"
                );
            }
        }
    }
    fixture.close().await;
}

async fn sort_key_group_commands(db: &mongodb::Database) -> Vec<Document> {
    collect_documents(
        db.collection::<Document>("system.profile")
            .find(doc! { "command.pipeline.$group.key0": { "$exists": true } })
            .await
            .unwrap(),
    )
    .await
    .unwrap()
}

/// The index an unfiltered or over-cap sort walk reads: a descending date
/// reads the end index and a descending quantity the interval-end index
/// (#2602); everything else reads the index led by its value field.
fn walk_index(spec: &str, param_type: SearchParamType) -> &'static str {
    use crate::backends::mongodb::search_index_catalog::{
        SEARCH_DATE_END_INDEX as DATE_END, SEARCH_QUANTITY_HIGH_INDEX as QUANTITY_HIGH,
        value_index_led_by,
    };
    if spec == "-date" {
        DATE_END
    } else if spec == "-value-quantity" {
        QUANTITY_HIGH
    } else {
        value_index_led_by(super::super::super::sort_value_field(&sort_by(
            spec, param_type,
        )))
        .unwrap()
    }
}

/// No sort-key `$group` runs for a walked sort, and its value index is
/// hinted; the grouped backend is the positive control for the `$group`.
#[tokio::test]
async fn unfiltered_param_sorts_do_not_group_the_parameter() {
    let Some(fixture) = Fixture::new("sort-unfiltered-walk-no-group", 300).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    add_typed_sort_rows(&fixture).await;
    let grouped = grouped_backend(&fixture);
    for (spec, param_type) in both_directions() {
        let query = unfiltered_sort(&spec, param_type, 0);
        let index = walk_index(&spec, param_type);
        restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
        with_result_id_cap(WIDE, fixture.backend.search(&fixture.tenant, &query))
            .await
            .unwrap();
        fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
        assert!(hinted(&fixture.db, index).await, "_sort={spec}: {index}");
        let found = sort_key_group_commands(&fixture.db).await;
        assert!(
            found.is_empty(),
            "_sort={spec}: the sort-key $group ran for the walk: {found:?}"
        );

        restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
        with_result_id_cap(WIDE, grouped.search(&fixture.tenant, &query))
            .await
            .unwrap();
        fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
        assert!(
            !sort_key_group_commands(&fixture.db).await.is_empty(),
            "_sort={spec}: the sort-key $group must run on the grouped path"
        );
    }
    fixture.close().await;
}

/// A sort whose parameter type is unknown (the `value_string` fallback) and a
/// sort on two keys keep the grouped aggregate.
#[tokio::test]
async fn unfiltered_param_sorts_without_a_typed_single_key_stay_grouped() {
    let Some(fixture) = Fixture::new("sort-unfiltered-walk-untyped", 300).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    let untyped = paged(SortDirective::parse("date"), 10, 0);
    let two_keys = paged(sort_by("date", SearchParamType::Date), 10, 0)
        .with_sort(sort_by("status", SearchParamType::Token));
    for (label, query) in [("untyped", untyped), ("two keys", two_keys)] {
        restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
        with_result_id_cap(WIDE, fixture.backend.search(&fixture.tenant, &query))
            .await
            .unwrap();
        fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
        assert!(
            !sort_key_group_commands(&fixture.db).await.is_empty(),
            "{label}: the grouped aggregate must run"
        );
    }
    fixture.close().await;
}

/// The running backend still believes the index is built when it is dropped:
/// the sort answers from the grouped aggregate instead of failing.
#[tokio::test]
async fn unfiltered_param_sorts_fall_back_when_their_index_is_dropped_hot() {
    for (spec, param_type) in [
        ("date", SearchParamType::Date),
        ("-status", SearchParamType::Token),
        ("family", SearchParamType::String),
        ("-value-quantity", SearchParamType::Quantity),
    ] {
        let Some(fixture) = Fixture::new("sort-unfiltered-walk-hot-drop", 300).await else {
            return;
        };
        add_sort_rows(&fixture).await;
        add_typed_sort_rows(&fixture).await;
        let index = walk_index(spec, param_type);
        let query = unfiltered_sort(spec, param_type, 10);
        let expected = answer(&fixture.backend, &fixture, &query).await;
        fixture
            .db
            .collection::<Document>("search_index")
            .drop_index(index)
            .await
            .unwrap();
        assert!(fixture.backend.search_indexes_ready());
        restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
        let result = answer(&fixture.backend, &fixture, &query).await;
        fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
        assert_eq!(result, expected, "_sort={spec}: the dropped index {index}");
        assert!(
            !sort_key_group_commands(&fixture.db).await.is_empty(),
            "_sort={spec}: the grouped aggregate must answer"
        );
        fixture.close().await;
    }
}

// #2601: the walk's batches follow the window, and an equal-key group is
// counted once instead of being walked until a fixed limit.

#[test]
fn unfiltered_walk_batches_follow_the_window() {
    // Page 1 of 10 (11 ids with the has-next one) or of 20 checks 32 ids.
    assert_eq!(unfiltered_walk_batch(11), UNFILTERED_WALK_MIN_BATCH);
    assert_eq!(unfiltered_walk_batch(21), 32);
    assert!(unfiltered_walk_batch(21) < CANDIDATE_BATCH_SIZE);
    // Deeper: what is needed plus a sixteenth for stale rows.
    assert_eq!(unfiltered_walk_batch(1_000), 1_063);
    assert_eq!(unfiltered_walk_batch(9_000), 9_563);
    // Never more ids than one liveness command takes.
    assert_eq!(unfiltered_walk_batch(100_021), SORT_ID_CHUNK);
    assert_eq!(unfiltered_walk_batch(usize::MAX), SORT_ID_CHUNK);
    // The sort-key cursor: 128 rows for page 1, 2,048 at most.
    assert_eq!(unfiltered_walk_cursor_batch(21), 128);
    assert_eq!(unfiltered_walk_cursor_batch(1_000), 1_063);
    assert_eq!(unfiltered_walk_cursor_batch(290_021), 2_048);
}

#[test]
fn unfiltered_walk_tie_allowance_covers_the_window_and_one_more_budget() {
    // Page 1 in the group: the rows read, plus 8,192 to close it.
    assert_eq!(
        unfiltered_walk_tie_allowance(UNFILTERED_WALK_TIE_PROBE_ROWS, 0, 11),
        UNFILTERED_WALK_TIE_PROBE_ROWS + UNFILTERED_WALK_TIE_ROWS
    );
    // A deep window: what it still lacks, plus the window itself when that
    // is larger than 8,192 (`_sort=code&_offset=30000`).
    assert_eq!(unfiltered_walk_tie_allowance(512, 4_000, 30_021), 34_533);
    assert_eq!(
        unfiltered_walk_tie_allowance(usize::MAX, 1, 1),
        usize::MAX,
        "saturates"
    );
}

/// The profiler entries of the sort-key cursors of `parameter`: every sorted
/// `find` hinted onto `index` and its `getMore`s, but not the null-end stream
/// of a descending date (`value_date_end: null`), which fetches by design.
async fn sort_key_cursor_entries(
    db: &mongodb::Database,
    index: &str,
    parameter: &str,
) -> Vec<Document> {
    let rows = collect_documents(
        db.collection::<Document>("system.profile")
            .find(doc! { "ns": format!("{}.search_index", db.name()) })
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    let streams = |row: &Document| {
        row.get_document("command").is_ok_and(|command| {
            command.contains_key("find")
                && command.contains_key("sort")
                && command.get_str("hint") == Ok(index)
                && command.get_document("filter").is_ok_and(|filter| {
                    filter.get_str("param_name") == Ok(parameter)
                        && filter.get("value_date_end") != Some(&Bson::Null)
                })
        })
    };
    let cursors: HashSet<i64> = rows
        .iter()
        .filter(|row| streams(row))
        .filter_map(|row| row.get_i64("cursorid").ok())
        .collect();
    rows.into_iter()
        .filter(|row| {
            streams(row)
                || (row.get_str("op") == Ok("getmore")
                    && row
                        .get_i64("cursorid")
                        .is_ok_and(|cursor| cursors.contains(&cursor)))
        })
        .collect()
}

fn profiled(entry: &Document, field: &str) -> i64 {
    entry
        .get_i64(field)
        .or_else(|_| entry.get_i32(field).map(i64::from))
        .unwrap_or(0)
}

/// The sort-key cursors are covered index scans: they examine index keys and
/// no document, for every walked type in both directions, unfiltered (with
/// `getMore`s: a deep page) and filtered over the cap (#2588), which opens
/// the same streams. `$exists: true` made every row a fetch (#2601).
#[tokio::test]
async fn sort_key_cursors_examine_no_documents() {
    let Some(mut fixture) = Fixture::new("sort-walk-covered", 300).await else {
        return;
    };
    add_sort_rows(&fixture).await;
    add_typed_sort_rows(&fixture).await;
    fixture.mark_deleted(1, 20).await;
    let index_of = walk_index;
    let mut cases: Vec<(String, SearchQuery, usize)> = both_directions()
        .into_iter()
        .map(|(spec, param_type)| {
            let label = format!("unfiltered _sort={spec}");
            (label, unfiltered_sort(&spec, param_type, 200), WIDE)
        })
        .collect();
    for (spec, param_type) in [
        ("date", SearchParamType::Date),
        ("-date", SearchParamType::Date),
        ("-status", SearchParamType::Token),
        ("value-quantity", SearchParamType::Quantity),
    ] {
        let mut query = filtered(
            vec![parameter("code", "base")],
            sort_by(spec, param_type),
            40,
        );
        query.total = Some(TotalMode::None);
        cases.push((format!("over-cap _sort={spec}"), query, CAP));
    }
    for (label, query, cap) in cases {
        let directive = &query.sort[0];
        let param_type = directive.param_type.unwrap();
        let spec = match directive.direction {
            crate::types::SortDirection::Ascending => directive.parameter.clone(),
            crate::types::SortDirection::Descending => format!("-{}", directive.parameter),
        };
        let index = index_of(&spec, param_type);
        restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
        with_result_id_cap(cap, fixture.backend.search(&fixture.tenant, &query))
            .await
            .unwrap_or_else(|error| panic!("{label}: {error:?}"));
        fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
        let entries = sort_key_cursor_entries(&fixture.db, index, &directive.parameter).await;
        assert!(!entries.is_empty(), "{label}: no cursor hinted {index}");
        let keys: i64 = entries.iter().map(|e| profiled(e, "keysExamined")).sum();
        let docs: i64 = entries.iter().map(|e| profiled(e, "docsExamined")).sum();
        assert!(keys > 0, "{label}: the cursor examined no key");
        assert_eq!(docs, 0, "{label}: the sort-key cursor fetched: {entries:?}");
    }
    fixture.close().await;
}

/// `count` resources: the first `tied` (in id order) carry `method` = `m`,
/// the others a key of their own, `n<number>`, so an ascending sort opens
/// with a group of `tied` rows and a descending one ends with it.
async fn add_tied_method_rows(fixture: &Fixture, tied: usize) {
    let rows: Vec<Document> = fixture
        .rows
        .iter()
        .enumerate()
        .map(|(number, row)| {
            let value = if number < tied {
                "m".to_owned()
            } else {
                format!("n{number:05}")
            };
            index_row(&row.id, "method", &value)
        })
        .collect();
    for chunk in rows.chunks(5_000) {
        fixture
            .db
            .collection::<Document>("search_index")
            .insert_many(chunk.to_vec())
            .await
            .unwrap();
    }
}

/// An equal-key group longer than `UNFILTERED_WALK_TIE_ROWS` that the window
/// needs is counted once and walked to its end (#2601): the old guard gave up
/// at 8,192 rows and threw the walk away (`_sort=code&_offset=30000` was
/// 2.3 times slower than grouping). The answer is the grouped one, and no
/// sort-key `$group` runs.
#[tokio::test]
async fn unfiltered_param_sort_finishes_a_long_tie_the_window_needs() {
    const TIED: usize = UNFILTERED_WALK_TIE_ROWS + 2_000;
    let rows = TIED + 2_000;
    let Some(mut fixture) = Fixture::new("sort-tie-finished", rows).await else {
        return;
    };
    add_tied_method_rows(&fixture, TIED).await;
    fixture.mark_deleted(100, 140).await;
    let grouped = grouped_backend(&fixture);
    let cap = rows * 2;
    // Ascending the group is the head, descending it follows 2,000 distinct
    // keys; either way the window ends deep inside it. The ascending windows,
    // inside the first group, are read from it by id
    // (`unfiltered_first_group_window`); the descending one is walked through
    // the distinct keys and closed by reading the group by id once the walk
    // counts it (`unfiltered_group_closed_by_id`).
    for (spec, offset) in [("method", 6_000u32), ("-method", 6_000), ("method", 9_000)] {
        let query = unfiltered_sort(spec, SearchParamType::Token, offset);
        let label = format!("_sort={spec} offset {offset}");
        restart_profiling(&fixture.db, 64 * 1024 * 1024).await;
        let walked = with_result_id_cap(cap, fixture.backend.search(&fixture.tenant, &query))
            .await
            .unwrap();
        fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
        let found = sort_key_group_commands(&fixture.db).await;
        assert!(found.is_empty(), "{label}: the walk gave up: {found:?}");
        let reads = first_group_reads(&fixture.db).await;
        assert_eq!(reads.len(), 1, "{label}: reads by id {reads:?}");
        let expected = with_result_id_cap(cap, grouped.search(&fixture.tenant, &query))
            .await
            .unwrap();
        assert_eq!(page_ids(&walked), page_ids(&expected), "{label}: page");
        assert_eq!(page_ids(&walked).len(), 10, "{label}: page size");
        assert_eq!(
            walked.resources.page_info.has_next, expected.resources.page_info.has_next,
            "{label}: has_next"
        );
        assert_eq!(walked.total, expected.total, "{label}: total");
    }
    fixture.close().await;
}

/// A group past the walk's allowance, reached after a prefix of other keys,
/// is read by id when the window ends in it (`unfiltered_group_closed_by_id`).
/// A descending date with a row without an end cannot be read that way (the
/// row ties by its start, which the read does not select): there the group
/// hands the sort to the grouped aggregate after one count. A window that
/// closes before the group never enters it, and the same group as the first
/// key (ascending) holds the whole window and is read by id
/// (`unfiltered_first_group_window`). The answers are the grouped ones in
/// every case.
#[tokio::test]
async fn unfiltered_param_sort_gives_up_on_a_tie_past_its_allowance() {
    const TIED: usize = UNFILTERED_WALK_TIE_ROWS + 2_000;
    let rows = TIED + 2_000;
    let Some(fixture) = Fixture::new("sort-tie-past-allowance", rows).await else {
        return;
    };
    add_tied_method_rows(&fixture, TIED).await;
    // `date` mirrors `method` for a descending sort: the first `TIED`
    // resources share one range end, the others have distinct, later ends,
    // and one has a second row without an end that starts long before.
    let shared_end = BASE_MS + 10 * DAY_MS;
    let mut dates: Vec<Document> = fixture
        .rows
        .iter()
        .enumerate()
        .map(|(number, row)| {
            let end = if number < TIED {
                shared_end
            } else {
                shared_end + number as i64 * 60_000
            };
            doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
            "resource_id":&row.id, "param_name":"date",
            "value_date":at(BASE_MS), "value_date_end":at(end) }
        })
        .collect();
    dates.push(
        doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
        "resource_id":&fixture.rows[TIED + 7].id, "param_name":"date",
        "value_date":at(BASE_MS - 400 * DAY_MS) },
    );
    for chunk in dates.chunks(5_000) {
        fixture
            .db
            .collection::<Document>("search_index")
            .insert_many(chunk.to_vec())
            .await
            .unwrap();
    }
    let grouped = grouped_backend(&fixture);
    let cap = rows * 2;
    // Ascending, page 1 is inside the group, which is the first key: it is
    // read by id and never grouped. Descending, the 2,000 distinct keys of
    // live resources come first: a window of 1,991 ids ends before the group,
    // one of 2,001 needs its first id in id order: `method` reads it by id,
    // `date`, with its row without an end, groups.
    for (spec, param_type, offset, groups, reads_by_id) in [
        ("method", SearchParamType::Token, 0u32, false, 1),
        ("-method", SearchParamType::Token, 1_980, false, 0),
        ("-method", SearchParamType::Token, 1_990, false, 1),
        ("-date", SearchParamType::Date, 1_980, false, 0),
        ("-date", SearchParamType::Date, 1_990, true, 0),
    ] {
        let query = unfiltered_sort(spec, param_type, offset);
        let label = format!("_sort={spec} offset {offset}");
        restart_profiling(&fixture.db, 64 * 1024 * 1024).await;
        let walked = with_result_id_cap(cap, fixture.backend.search(&fixture.tenant, &query))
            .await
            .unwrap();
        fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
        assert_eq!(
            !sort_key_group_commands(&fixture.db).await.is_empty(),
            groups,
            "{label}: the grouped aggregate runs only for a group past the allowance after other keys that cannot be read by id"
        );
        assert_eq!(
            first_group_reads(&fixture.db).await.len(),
            reads_by_id,
            "{label}: reads by id"
        );
        if groups {
            // Given up after at most a probe's worth of the group, not 8,192 rows.
            let read: i64 = sort_key_cursor_entries(&fixture.db, SEARCH_DATE_END_INDEX, "date")
                .await
                .iter()
                .map(|entry| profiled(entry, "nreturned"))
                .sum();
            assert!(
                read < (offset as usize + 2 * UNFILTERED_WALK_TIE_PROBE_ROWS) as i64 + 4_096,
                "{label}: the walk read {read} sort-key rows before giving up"
            );
        }
        let expected = with_result_id_cap(cap, grouped.search(&fixture.tenant, &query))
            .await
            .unwrap();
        assert_eq!(page_ids(&walked), page_ids(&expected), "{label}: page");
        assert_eq!(
            walked.resources.page_info.has_next, expected.resources.page_info.has_next,
            "{label}: has_next"
        );
        assert_eq!(walked.total, expected.total, "{label}: total");
    }
    fixture.close().await;
}

// #2601: a window inside a long first equal-key group is read from the group
// in id order (`unfiltered_first_group_window`) instead of being walked or
// grouped.

const HEAD_RESOURCES: usize = 600;

/// The head group of an ascending sort (the lowest key) or a descending one
/// (the highest key) a resource of `add_head_group_rows` belongs to.
fn in_head_group(number: usize, descending: bool) -> bool {
    number % 3 == usize::from(descending)
}

/// Resources whose head row is written twice.
fn head_row_twice(number: usize) -> bool {
    matches!(number, 30 | 31)
}

/// Rows for every walked sort: every third resource carries the lowest key
/// and the next third the highest, so each direction opens with a group of
/// 200 resources, over `UNFILTERED_WALK_MIN_CURSOR_BATCH` rows; the rest carry
/// distinct keys between them, except every ninth, which has none (`status`
/// keeps the fixture's own `final`/`preliminary` rows on every resource). Two
/// resources carry their head key twice, half of the low head resources a
/// second, distinct key too, and numbers mix integer and double encodings of
/// one key. A descending date's head shares the open end `9999-12-31` over
/// distinct starts.
async fn add_head_group_rows(fixture: &Fixture) {
    let open_end = at(253_402_214_400_000); // 9999-12-31T00:00:00Z
    let mut rows = Vec::new();
    for (number, row) in fixture.rows.iter().enumerate() {
        let mut push = |name: &str, fields: Document| {
            let mut entry = doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
            "resource_id":&row.id, "param_name":name };
            entry.extend(fields);
            rows.push(entry);
        };
        let day = BASE_MS + (number as i64 + 2) * DAY_MS;
        let integer = number % 2 == 0;
        let low = || -> Vec<(&str, Document)> {
            vec![
                (
                    "date",
                    doc! { "value_date": at(BASE_MS), "value_date_end": at(BASE_MS + DAY_MS) },
                ),
                (
                    "value-quantity",
                    if integer {
                        doc! { "value_quantity_value": -1_i32, "value_quantity_high": -1_i32 }
                    } else {
                        doc! { "value_quantity_value": -1.0, "value_quantity_high": -1.0 }
                    },
                ),
                ("status", doc! { "value_token_code": "a" }),
                ("family", doc! { "value_string": "a" }),
                (
                    "probability",
                    if integer {
                        doc! { "value_number": -1_i32 }
                    } else {
                        doc! { "value_number": -1.0 }
                    },
                ),
                ("focus", doc! { "value_reference": "Patient/a" }),
                ("url", doc! { "value_uri": "urn:a" }),
            ]
        };
        let high = || -> Vec<(&str, Document)> {
            vec![
                (
                    "date",
                    doc! { "value_date": at(day), "value_date_end": open_end },
                ),
                (
                    "value-quantity",
                    if integer {
                        doc! { "value_quantity_value": number as f64,
                        "value_quantity_high": 1_000_000_i32 }
                    } else {
                        doc! { "value_quantity_value": number as f64,
                        "value_quantity_high": 1_000_000.0 }
                    },
                ),
                ("status", doc! { "value_token_code": "z" }),
                ("family", doc! { "value_string": "z" }),
                (
                    "probability",
                    if integer {
                        doc! { "value_number": 1_000_000_i32 }
                    } else {
                        doc! { "value_number": 1_000_000.0 }
                    },
                ),
                ("focus", doc! { "value_reference": "Patient/z" }),
                ("url", doc! { "value_uri": "urn:z" }),
            ]
        };
        let middle = || -> Vec<(&str, Document)> {
            let value = number as f64 + 0.5;
            vec![
                (
                    "date",
                    doc! { "value_date": at(day), "value_date_end": at(day + DAY_MS) },
                ),
                (
                    "value-quantity",
                    doc! { "value_quantity_value": value, "value_quantity_high": value + 1.0 },
                ),
                ("family", doc! { "value_string": format!("m{number:05}") }),
                ("probability", doc! { "value_number": value }),
                (
                    "focus",
                    doc! { "value_reference": format!("Patient/m{number:05}") },
                ),
                ("url", doc! { "value_uri": format!("urn:m{number:05}") }),
            ]
        };
        let mut sets = Vec::new();
        if in_head_group(number, false) {
            sets.push(low());
            if number % 6 == 0 {
                sets.push(middle());
            }
        } else if in_head_group(number, true) {
            sets.push(high());
        } else if number % 9 != 8 {
            sets.push(middle());
        }
        if head_row_twice(number) {
            sets.push(if in_head_group(number, false) {
                low()
            } else {
                high()
            });
        }
        for set in sets {
            for (name, fields) in set {
                push(name, fields);
            }
        }
    }
    fixture
        .db
        .collection::<Document>("search_index")
        .insert_many(rows)
        .await
        .unwrap();
}

/// The unfiltered sort with its id direction: `_sort=<spec>` or
/// `_sort=<spec>,-_id`.
fn unfiltered_sort_by_id(
    spec: &str,
    param_type: SearchParamType,
    offset: u32,
    ids_descending: bool,
) -> SearchQuery {
    let mut query = unfiltered_sort(spec, param_type, offset);
    if ids_descending {
        query = query.with_sort(SortDirective::parse("-_id"));
    }
    query
}

/// Live resources in the head group of `spec`'s direction.
fn live_head(fixture: &Fixture, spec: &str) -> usize {
    let descending = spec.starts_with('-');
    fixture
        .rows
        .iter()
        .enumerate()
        .filter(|(number, row)| !row.deleted && in_head_group(*number, descending))
        .count()
}

/// The first-group reads of a search, as the profiler recorded them: finds on
/// `search_index` ordered by `resource_id`.
async fn first_group_reads(db: &mongodb::Database) -> Vec<Document> {
    collect_documents(
        db.collection::<Document>("system.profile")
            .find(doc! {
                "ns": format!("{}.search_index", db.name()),
                "command.find": { "$exists": true },
                "command.sort.resource_id": { "$exists": true },
            })
            .await
            .unwrap(),
    )
    .await
    .unwrap()
}

/// The liveness checks of a search: hinted finds on `resources` by an id `$in`,
/// also those whose command the profiler truncated (a `$in` of thousands of
/// ids), which keeps only the start of the command as text.
async fn liveness_checks(db: &mongodb::Database) -> usize {
    // The liveness index since #2601; the identity index is its fallback.
    let indexes = [
        super::super::super::RESOURCES_IDENTITY_INDEX,
        super::super::super::super::schema::RESOURCES_LIVENESS_INDEX,
    ];
    let truncated_prefixes =
        indexes.map(|index| format!("{{ find: \"resources\", hint: \"{index}\""));
    collect_documents(
        db.collection::<Document>("system.profile")
            .find(doc! { "ns": format!("{}.resources", db.name()), "op": "query" })
            .await
            .unwrap(),
    )
    .await
    .unwrap()
    .iter()
    .filter_map(|entry| entry.get_document("command").ok())
    .filter(|command| {
        // `resource_level_ids` is limited to the id cap; it is a batch check.
        (!command.contains_key("limit")
            && command
                .get_str("hint")
                .is_ok_and(|hint| indexes.contains(&hint))
            && command
                .get_document("filter")
                .and_then(|filter| filter.get_document("id"))
                .is_ok_and(|id| id.contains_key("$in")))
            || command.get_str("$truncated").is_ok_and(|text| {
                truncated_prefixes
                    .iter()
                    .any(|prefix| text.starts_with(prefix.as_str()))
                    && text.contains("$in")
            })
    })
    .count()
}

/// Pages inside the head group, at its last full page, and across its end
/// match the grouped answer for every walked type, in both directions and
/// both id directions, with stale rows of deleted resources among the lowest
/// ids and a resource whose head key is written twice.
#[tokio::test]
async fn unfiltered_first_group_pages_match_the_grouped_pages() {
    let Some(mut fixture) = Fixture::new("sort-first-group-parity", HEAD_RESOURCES).await else {
        return;
    };
    add_head_group_rows(&fixture).await;
    fixture.mark_deleted(1, 20).await;
    let grouped = grouped_backend(&fixture);
    for (spec, param_type) in both_directions() {
        let head = live_head(&fixture, &spec);
        assert!(head > UNFILTERED_WALK_MIN_CURSOR_BATCH, "_sort={spec}");
        for ids_descending in [false, true] {
            for offset in [0, head / 2 - 5, 120, head - 11, head - 10, head - 5] {
                let query = unfiltered_sort_by_id(&spec, param_type, offset as u32, ids_descending);
                let label = format!("_sort={spec} ids descending {ids_descending} offset {offset}");
                let walked = answer(&fixture.backend, &fixture, &query).await;
                let expected = answer(&grouped, &fixture, &query).await;
                assert_eq!(walked.0, expected.0, "{label}: page");
                assert_eq!(walked.1, expected.1, "{label}: has_next");
                assert_eq!(walked.2, expected.2, "{label}: total");
            }
        }
    }
    fixture.close().await;
}

/// The head group is read in id order from the walk's index: one find,
/// covered, and one liveness check, with no sort-key `$group`; on the first
/// page and on the last page inside the group.
#[tokio::test]
async fn unfiltered_first_group_reads_the_group_by_id_once() {
    let Some(mut fixture) = Fixture::new("sort-first-group-profile", HEAD_RESOURCES).await else {
        return;
    };
    add_head_group_rows(&fixture).await;
    fixture.mark_deleted(1, 20).await;
    let grouped = grouped_backend(&fixture);
    for (spec, param_type) in both_directions() {
        let index = walk_index(&spec, param_type);
        let head = live_head(&fixture, &spec);
        for ids_descending in [false, true] {
            for offset in [0, head - 11] {
                let query = unfiltered_sort_by_id(&spec, param_type, offset as u32, ids_descending);
                let label = format!("_sort={spec} ids descending {ids_descending} offset {offset}");
                restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
                let walked = answer(&fixture.backend, &fixture, &query).await;
                fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
                let found = sort_key_group_commands(&fixture.db).await;
                assert!(
                    found.is_empty(),
                    "{label}: the sort-key $group ran: {found:?}"
                );
                let reads = first_group_reads(&fixture.db).await;
                assert_eq!(reads.len(), 1, "{label}: first-group reads {reads:?}");
                let read = &reads[0];
                let command = read.get_document("command").unwrap();
                assert_eq!(command.get_str("hint"), Ok(index), "{label}: hint");
                assert_eq!(
                    command.get_document("sort").unwrap(),
                    &doc! { "resource_id": if ids_descending { -1 } else { 1 } },
                    "{label}: id direction"
                );
                assert_eq!(
                    profiled(read, "docsExamined"),
                    0,
                    "{label}: fetched {read:?}"
                );
                assert_eq!(liveness_checks(&fixture.db).await, 1, "{label}: liveness");
                assert_eq!(walked, answer(&grouped, &fixture, &query).await, "{label}");
            }
        }
    }
    fixture.close().await;
}

/// A descending date or quantity row without an end ties by its start, which
/// the first-group read does not select: one such row switches the read off,
/// and the walk gives the grouped answer as before.
#[tokio::test]
async fn unfiltered_first_group_read_is_off_with_an_endless_row() {
    let Some(mut fixture) = Fixture::new("sort-first-group-endless", HEAD_RESOURCES).await else {
        return;
    };
    add_head_group_rows(&fixture).await;
    fixture.mark_deleted(1, 20).await;
    fixture
        .db
        .collection::<Document>("search_index")
        .insert_many([
            doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
            "resource_id":&fixture.rows[302].id, "param_name":"date",
            "value_date":at(BASE_MS + 5 * DAY_MS) },
            doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
            "resource_id":&fixture.rows[302].id, "param_name":"value-quantity",
            "value_quantity_value":7.5 },
        ])
        .await
        .unwrap();
    let grouped = grouped_backend(&fixture);
    for (spec, param_type) in [
        ("-date", SearchParamType::Date),
        ("-value-quantity", SearchParamType::Quantity),
    ] {
        let head = live_head(&fixture, spec);
        for ids_descending in [false, true] {
            for offset in [0, head - 11, head - 5] {
                let query = unfiltered_sort_by_id(spec, param_type, offset as u32, ids_descending);
                let label = format!("_sort={spec} ids descending {ids_descending} offset {offset}");
                restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
                let walked = answer(&fixture.backend, &fixture, &query).await;
                fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
                let reads = first_group_reads(&fixture.db).await;
                assert!(
                    reads.is_empty(),
                    "{label}: the first group was read: {reads:?}"
                );
                assert_eq!(walked, answer(&grouped, &fixture, &query).await, "{label}");
            }
        }
    }
    fixture.close().await;
}

// #2601: the window ends in a long equal-key group after other keys. The walk
// counts that group and, when it is much longer than the window still needs,
// reads it by id (`unfiltered_group_closed_by_id`) instead of walking it to its
// end or handing it to the grouped aggregate.

const LONG_GROUP_RESOURCES: usize = 3_000;

/// An id-set cap past every window of these tests.
const LONG_GROUP_CAP: usize = 2 * LONG_GROUP_RESOURCES;

/// The group (0 to 3) of resource `number`'s own key: a tenth each for the
/// outer groups 0 and 3, two fifths each for the long groups 1 and 2.
fn long_group_own(number: usize) -> usize {
    match number % 10 {
        0 => 0,
        1..=4 => 1,
        5..=8 => 2,
        _ => 3,
    }
}

/// The groups of resource `number`'s keys: its own and, for every seventh
/// resource of a long group, the other long group's, and for every thirtieth
/// of group 0 group 2's.
fn long_group_keys(number: usize) -> Vec<usize> {
    let own = long_group_own(number);
    let mut keys = vec![own];
    if number % 7 == 3 && (own == 1 || own == 2) {
        keys.push(3 - own);
    } else if own == 0 && number.is_multiple_of(30) {
        keys.push(2);
    }
    keys
}

/// The group resource `number` sorts in: its lowest key ascending, its
/// highest descending.
fn long_group_member(number: usize, descending: bool) -> usize {
    let keys = long_group_keys(number);
    if descending {
        keys.into_iter().max().unwrap()
    } else {
        keys.into_iter().min().unwrap()
    }
}

/// The sorts the long-group tests walk: a token (whose index puts the system
/// between the code and `resource_id`), a string (index-ordered by id inside a
/// key), and a date (by start ascending, by end descending).
fn long_group_sorts() -> Vec<(&'static str, SearchParamType)> {
    vec![
        ("method", SearchParamType::Token),
        ("family", SearchParamType::String),
        ("date", SearchParamType::Date),
    ]
}

/// Rows of `long_group_sorts` for every resource: one per key of
/// `long_group_keys`, the own key written twice on every eleventh resource.
async fn add_long_group_rows(fixture: &Fixture) {
    let mut rows = Vec::new();
    for (number, row) in fixture.rows.iter().enumerate() {
        let mut groups = long_group_keys(number);
        if number % 11 == 5 {
            groups.push(groups[0]);
        }
        for group in groups {
            let start = BASE_MS + group as i64 * DAY_MS;
            let code = ["a", "b", "c", "d"][group];
            for (name, fields) in [
                ("method", doc! { "value_token_code": code }),
                ("family", doc! { "value_string": format!("g{group}") }),
                (
                    "date",
                    doc! { "value_date": at(start), "value_date_end": at(start + DAY_MS) },
                ),
            ] {
                let mut entry = doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
                "resource_id":&row.id, "param_name":name };
                entry.extend(fields);
                rows.push(entry);
            }
        }
    }
    for chunk in rows.chunks(5_000) {
        fixture
            .db
            .collection::<Document>("search_index")
            .insert_many(chunk.to_vec())
            .await
            .unwrap();
    }
}

/// Where the first, second and third groups end in the sort's direction:
/// live members counted, in key order.
fn long_group_boundaries(fixture: &Fixture, descending: bool) -> Vec<usize> {
    let mut sizes = [0usize; 4];
    for (number, row) in fixture.rows.iter().enumerate() {
        if !row.deleted {
            sizes[long_group_member(number, descending)] += 1;
        }
    }
    if descending {
        sizes.reverse();
    }
    let mut end = 0;
    sizes[..3]
        .iter()
        .map(|size| {
            end += size;
            end
        })
        .collect()
}

/// Pages on both sides of the ends of the first three groups (into the
/// second, the third and the fourth group) match the grouped answer, in both
/// key and both id directions, with the total.
async fn assert_long_group_parity(fixture: &Fixture, grouped: &MongoBackend, state: &str) {
    assert_long_group_parity_of(fixture, grouped, state, long_group_sorts()).await;
}

/// [`assert_long_group_parity`] for `sorts`.
async fn assert_long_group_parity_of(
    fixture: &Fixture,
    grouped: &MongoBackend,
    state: &str,
    sorts: Vec<(&'static str, SearchParamType)>,
) {
    for (name, param_type) in sorts {
        for spec in [name.to_owned(), format!("-{name}")] {
            let descending = spec.starts_with('-');
            for boundary in long_group_boundaries(fixture, descending) {
                for offset in [
                    boundary - 15,
                    boundary - 11,
                    boundary - 10,
                    boundary - 1,
                    boundary,
                    boundary + 20,
                ] {
                    for ids_descending in [false, true] {
                        let query =
                            unfiltered_sort_by_id(&spec, param_type, offset as u32, ids_descending);
                        let label = format!(
                            "{state}: _sort={spec} ids descending {ids_descending} offset {offset}"
                        );
                        let walked =
                            answer_capped(&fixture.backend, fixture, &query, LONG_GROUP_CAP).await;
                        let expected =
                            answer_capped(grouped, fixture, &query, LONG_GROUP_CAP).await;
                        assert_eq!(walked.0, expected.0, "{label}: page");
                        assert_eq!(walked.1, expected.1, "{label}: has_next");
                        assert_eq!(walked.2, expected.2, "{label}: total");
                    }
                }
            }
        }
    }
}

/// Marks every live resource `dead` selects deleted, in `resources` and in
/// the fixture's rows.
async fn mark_deleted_where(fixture: &mut Fixture, dead: impl Fn(usize) -> bool) {
    let ids: Vec<String> = fixture
        .rows
        .iter()
        .enumerate()
        .filter(|(number, row)| !row.deleted && dead(*number))
        .map(|(_, row)| row.id.clone())
        .collect();
    fixture
        .db
        .collection::<Document>("resources")
        .update_many(
            doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation", "id":{"$in":&ids} },
            doc! { "$set":{"is_deleted":true} },
        )
        .await
        .unwrap();
    for (number, row) in fixture.rows.iter_mut().enumerate() {
        if dead(number) {
            row.deleted = true;
        }
    }
}

/// The `limit` of each id-ordered read of a search, in the order they ran.
async fn group_read_limits(db: &mongodb::Database) -> Vec<i64> {
    first_group_reads(db)
        .await
        .iter()
        .map(|read| profiled(read.get_document("command").unwrap(), "limit"))
        .collect()
}

#[tokio::test]
async fn unfiltered_walk_closes_a_long_group_by_id_like_the_grouped_pages() {
    let Some(mut fixture) = Fixture::new("sort-long-group-parity", LONG_GROUP_RESOURCES).await
    else {
        return;
    };
    add_long_group_rows(&fixture).await;
    let grouped = grouped_backend(&fixture);

    // Stale rows of deleted resources among the lowest ids of every group.
    fixture.mark_deleted(1, 40).await;
    assert_long_group_parity(&fixture, &grouped, "low ids deleted").await;

    // A window 10 ids into the second group, ids descending: the walk reads
    // the group in ascending id order, counts it once and reads its 21
    // highest live members by id, once; nothing is grouped.
    let boundary = long_group_boundaries(&fixture, false)[0];
    for (name, param_type) in long_group_sorts() {
        let index = walk_index(name, param_type);
        let query = unfiltered_sort_by_id(name, param_type, boundary as u32 + 10, true);
        let label = format!("_sort={name},-_id offset {}", boundary + 10);
        restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
        let walked = answer_capped(&fixture.backend, &fixture, &query, LONG_GROUP_CAP).await;
        fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
        let found = sort_key_group_commands(&fixture.db).await;
        assert!(
            found.is_empty(),
            "{label}: the sort-key $group ran: {found:?}"
        );
        let reads = first_group_reads(&fixture.db).await;
        assert_eq!(reads.len(), 1, "{label}: reads by id {reads:?}");
        let command = reads[0].get_document("command").unwrap();
        assert_eq!(command.get_str("hint"), Ok(index), "{label}: hint");
        assert_eq!(
            command.get_document("sort").unwrap(),
            &doc! { "resource_id": -1 },
            "{label}: id direction"
        );
        assert_eq!(profiled(&reads[0], "docsExamined"), 0, "{label}: fetched");
        assert_eq!(
            walked,
            answer_capped(&grouped, &fixture, &query, LONG_GROUP_CAP).await,
            "{label}"
        );
    }

    // The second group's lowest members (about 270, those under number 600)
    // are dead: the first read by id, sized by the members the walk met,
    // finds no live member, and the second and last one reads `SORT_ID_CHUNK`
    // rows.
    mark_deleted_where(&mut fixture, |number| {
        number < 600 && long_group_member(number, false) == 1
    })
    .await;
    let boundary = long_group_boundaries(&fixture, false)[0];
    for (name, param_type) in long_group_sorts() {
        let query = unfiltered_sort_by_id(name, param_type, boundary as u32 + 20, false);
        let label = format!("dead head: _sort={name} offset {}", boundary + 20);
        restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
        let walked = answer_capped(&fixture.backend, &fixture, &query, LONG_GROUP_CAP).await;
        fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
        assert!(
            sort_key_group_commands(&fixture.db).await.is_empty(),
            "{label}: grouped"
        );
        let limits = group_read_limits(&fixture.db).await;
        assert_eq!(limits.len(), 2, "{label}: reads by id {limits:?}");
        assert!(
            limits[0] < SORT_ID_CHUNK as i64 && limits[1] == SORT_ID_CHUNK as i64,
            "{label}: the second read is the last, of SORT_ID_CHUNK rows: {limits:?}"
        );
        assert_eq!(
            walked,
            answer_capped(&grouped, &fixture, &query, LONG_GROUP_CAP).await,
            "{label}"
        );
    }
    assert_long_group_parity(&fixture, &grouped, "dead head of the second group").await;

    // Every member of the ascending second group is dead: the reads by id
    // find none, the walk goes on through the group, and the pages agree.
    mark_deleted_where(&mut fixture, |number| long_group_member(number, false) == 1).await;
    assert_long_group_parity(&fixture, &grouped, "second group dead").await;
    fixture.close().await;
}

/// A first group that runs past the cursor's first batch but holds fewer rows
/// than the window is declined after one bounded count: it is not read by id
/// (and the group that follows, of distinct keys, is walked).
#[tokio::test]
async fn unfiltered_first_group_shorter_than_the_window_is_not_read_by_id() {
    const TIED: usize = 2_100;
    let rows = TIED + 400;
    let Some(fixture) = Fixture::new("sort-first-group-short", rows).await else {
        return;
    };
    add_tied_method_rows(&fixture, TIED).await;
    let grouped = grouped_backend(&fixture);
    for ids_descending in [false, true] {
        // A window of 2,200 ids.
        let query = unfiltered_sort_by_id("method", SearchParamType::Token, 2_189, ids_descending);
        let label = format!("ids descending {ids_descending}");
        restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
        let walked = answer_capped(&fixture.backend, &fixture, &query, LONG_GROUP_CAP).await;
        fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
        let reads = first_group_reads(&fixture.db).await;
        assert!(reads.is_empty(), "{label}: read by id: {reads:?}");
        assert!(
            sort_key_group_commands(&fixture.db).await.is_empty(),
            "{label}: grouped"
        );
        assert_eq!(
            walked,
            answer_capped(&grouped, &fixture, &query, LONG_GROUP_CAP).await,
            "{label}"
        );
    }
    fixture.close().await;
}

#[test]
fn unfiltered_group_reads_and_the_by_id_threshold() {
    // A sixteenth more than lacking, at least 32, not cut at SORT_ID_CHUNK.
    assert_eq!(unfiltered_group_read_limit(1), UNFILTERED_WALK_MIN_BATCH);
    assert_eq!(unfiltered_group_read_limit(31), 33);
    assert_eq!(unfiltered_group_read_limit(9_600), 10_201);
    assert!(unfiltered_group_read_limit(10_000) > SORT_ID_CHUNK);
    // The rows read, the lack and a quarter, and a margin of 256.
    assert!(!unfiltered_closes_group_by_id(384, 128, 0));
    assert!(unfiltered_closes_group_by_id(385, 128, 0));
    assert!(!unfiltered_closes_group_by_id(1_893, 512, 900));
    assert!(unfiltered_closes_group_by_id(1_894, 512, 900));
    assert!(!unfiltered_closes_group_by_id(u64::MAX, usize::MAX, 1));
    // The allowance a probe counts up to is always above the threshold, so
    // the bounded count decides it.
    for (tie_rows, lacking, wanted) in [
        (UNFILTERED_WALK_FULL_TIE_PROBE_ROWS, 0, 11),
        (UNFILTERED_WALK_TIE_PROBE_ROWS, 400, 401),
        (UNFILTERED_WALK_TIE_PROBE_ROWS, 29_000, 30_021),
        (UNFILTERED_WALK_TIE_PROBE_ROWS, 290_000, 290_021),
    ] {
        let allowed = unfiltered_walk_tie_allowance(tie_rows, lacking, wanted);
        assert!(unfiltered_closes_group_by_id(
            allowed as u64 + 1,
            tie_rows,
            lacking
        ));
    }
}

/// `may_keep` is false only for rows `push` drops whether they match or not:
/// pushing such a row as a match or as a miss leaves the same window, also
/// when the answer was taken before a whole batch of pushes.
#[test]
fn param_sort_window_may_keep_only_skips_rows_push_drops() {
    use crate::types::SortDirection;

    fn same(a: &ParamSortWindow, b: &ParamSortWindow) -> bool {
        a.ordered == b.ordered && a.tied == b.tied && a.key == b.key
    }

    for direction in [SortDirection::Ascending, SortDirection::Descending] {
        for wanted in [1, 5, 11, 40] {
            // Keys in order, ties of very different lengths, ids in an order
            // unrelated to the key; a third of the rows fail their check.
            let rows: Vec<(String, Bson, bool)> = (0..600u64)
                .map(|number| {
                    let key = match number {
                        0..=29 => 0,
                        30..=99 => 1,
                        100..=104 => 2,
                        _ => 3 + (number - 105) / 150,
                    };
                    let id = format!("{:05}", number * 7_919 % 10_007);
                    (id, Bson::Int64(key as i64), number % 3 != 1)
                })
                .collect();
            let mut skipped = 0;
            for batch in [1usize, 7, 64] {
                let mut plain = ParamSortWindow::new(wanted, direction);
                let mut skipping = ParamSortWindow::new(wanted, direction);
                for chunk in rows.chunks(batch) {
                    let keep: Vec<bool> = chunk
                        .iter()
                        .map(|(id, key, _)| skipping.may_keep(id, key))
                        .collect();
                    for ((id, key, matches), keep) in chunk.iter().zip(keep) {
                        if !keep {
                            skipped += 1;
                            let mut as_match = skipping.clone();
                            as_match.push(id.clone(), key.clone(), true);
                            let mut as_miss = skipping.clone();
                            as_miss.push(id.clone(), key.clone(), false);
                            assert!(same(&as_match, &as_miss), "{direction:?} {wanted} {id}");
                        }
                        let done_plain = plain.push(id.clone(), key.clone(), *matches);
                        let done_skipping =
                            skipping.push(id.clone(), key.clone(), *matches && keep);
                        assert_eq!(done_plain, done_skipping);
                        assert!(same(&plain, &skipping), "{direction:?} {wanted} {id}");
                    }
                }
                assert_eq!(plain.finish(), skipping.finish());
            }
            assert!(skipped > 0, "{direction:?} {wanted}: nothing was skipped");
        }
    }
}

/// MongoDB orders `-0.0` and `0.0` as one key; the walk's key comparison
/// must too, or a group of zeros splits and its ids lose their order.
#[tokio::test]
async fn unfiltered_sort_treats_signed_zeros_as_one_key() {
    let Some(fixture) = Fixture::new("sort-signed-zero", 400).await else {
        return;
    };
    let rows: Vec<Document> = fixture
        .rows
        .iter()
        .enumerate()
        .map(|(number, row)| {
            let value = match number % 4 {
                0 => Bson::Double(-0.0),
                1 => Bson::Double(0.0),
                2 => Bson::Int32(0),
                _ => Bson::Double(number as f64),
            };
            doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
            "resource_id":&row.id, "param_name":"probability", "value_number":value }
        })
        .collect();
    fixture
        .db
        .collection::<Document>("search_index")
        .insert_many(rows)
        .await
        .unwrap();
    let grouped = grouped_backend(&fixture);
    for spec in ["probability", "-probability"] {
        for ids_descending in [false, true] {
            for offset in [0u32, 140, 290, 295, 300, 390] {
                let query =
                    unfiltered_sort_by_id(spec, SearchParamType::Number, offset, ids_descending);
                let label = format!("_sort={spec} ids descending {ids_descending} offset {offset}");
                let walked = answer(&fixture.backend, &fixture, &query).await;
                let expected = answer(&grouped, &fixture, &query).await;
                assert_eq!(walked, expected, "{label}");
            }
        }
    }
    fixture.close().await;
}

/// The bounded counts of an equal-key group of `parameter`
/// (`sort_key_rows_upto`) a search ran, as the profiler recorded them.
async fn sort_key_counts(db: &mongodb::Database, parameter: &str) -> usize {
    collect_documents(
        db.collection::<Document>("system.profile")
            .find(doc! {
                "ns": format!("{}.search_index", db.name()),
                "command.aggregate": { "$exists": true },
                "command.pipeline.$match.param_name": parameter,
                "command.pipeline.$group.n": { "$exists": true },
            })
            .await
            .unwrap(),
    )
    .await
    .unwrap()
    .len()
}

/// The long groups of `long_group_keys` where a group's rows do not share one
/// index key: `method` puts each code under one of two systems, and every
/// fifth resource under both (the walk meets its rows of one code at two
/// places, the read by id has them adjacent); `date` gives each start one of
/// three ends (ascending, one group over different ends; descending, three).
async fn add_split_key_rows(fixture: &Fixture) {
    let mut rows = Vec::new();
    for (number, row) in fixture.rows.iter().enumerate() {
        for group in long_group_keys(number) {
            let code = ["a", "b", "c", "d"][group];
            let systems: &[&str] = if number % 5 == 0 {
                &["s1", "s2"]
            } else if number % 2 == 0 {
                &["s1"]
            } else {
                &["s2"]
            };
            for system in systems {
                rows.push(
                    doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
                    "resource_id":&row.id, "param_name":"method",
                    "value_token_system":*system, "value_token_code":code },
                );
            }
            let start = BASE_MS + group as i64 * DAY_MS;
            let end = start + DAY_MS + (number % 3) as i64 * 3_600_000;
            rows.push(
                doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
                "resource_id":&row.id, "param_name":"date",
                "value_date":at(start), "value_date_end":at(end) },
            );
        }
    }
    for chunk in rows.chunks(5_000) {
        fixture
            .db
            .collection::<Document>("search_index")
            .insert_many(chunk.to_vec())
            .await
            .unwrap();
    }
}

/// A token code under two systems and a date start with different ends: the
/// group the walk closes by id spans several index keys, and the pages still
/// match the grouped ones in all four key and id directions.
#[tokio::test]
async fn unfiltered_walk_closes_a_group_over_several_index_keys_like_the_grouped_pages() {
    let Some(mut fixture) = Fixture::new("sort-split-key-group", LONG_GROUP_RESOURCES).await else {
        return;
    };
    add_split_key_rows(&fixture).await;
    fixture.mark_deleted(1, 40).await;
    let grouped = grouped_backend(&fixture);
    let sorts = vec![
        ("method", SearchParamType::Token),
        ("date", SearchParamType::Date),
    ];
    assert_long_group_parity_of(&fixture, &grouped, "split keys", sorts.clone()).await;

    // The window 10 ids into the second group is closed by id, in at most
    // two reads, without grouping.
    let boundary = long_group_boundaries(&fixture, false)[0];
    for (name, param_type) in sorts {
        for ids_descending in [false, true] {
            let query =
                unfiltered_sort_by_id(name, param_type, boundary as u32 + 10, ids_descending);
            let label = format!("_sort={name} ids descending {ids_descending}");
            restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
            let walked = answer_capped(&fixture.backend, &fixture, &query, LONG_GROUP_CAP).await;
            fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
            assert!(
                sort_key_group_commands(&fixture.db).await.is_empty(),
                "{label}: grouped"
            );
            // A first-group read the walk declined (the first group holds
            // fewer live ids than the window) may come first.
            let limits = group_read_limits(&fixture.db).await;
            let first_group = unfiltered_group_read_limit(boundary + 21) as i64;
            let closing = match limits.split_first() {
                Some((first, rest)) if *first == first_group => rest,
                _ => &limits[..],
            };
            assert!(
                (1..=2).contains(&closing.len()),
                "{label}: reads by id {limits:?}"
            );
            assert_eq!(
                walked,
                answer_capped(&grouped, &fixture, &query, LONG_GROUP_CAP).await,
                "{label}"
            );
        }
    }
    fixture.close().await;
}

const LAST_GROUP_RESOURCES: usize = 1_200;

/// Every resource has a row of the last key `z`; most also have an earlier
/// one (`a` under 600, `b` above), so the long `z` group has few members:
/// for `method` the 50 lowest ids, for `category` the 50 highest.
async fn add_last_group_rows(fixture: &Fixture) {
    let mut rows = Vec::new();
    for (number, row) in fixture.rows.iter().enumerate() {
        for (name, only_z) in [
            ("method", number < 50),
            ("category", number >= LAST_GROUP_RESOURCES - 50),
        ] {
            rows.push(index_row(&row.id, name, "z"));
            if !only_z {
                rows.push(index_row(
                    &row.id,
                    name,
                    if number < 600 { "a" } else { "b" },
                ));
            }
        }
    }
    fixture
        .db
        .collection::<Document>("search_index")
        .insert_many(rows)
        .await
        .unwrap();
}

/// The last pages end in a long group whose members cannot fill them: the
/// reads by id are at most two (none when the walk met no member of the
/// group in the rows it read of it, as for `category`, whose members have the
/// highest ids), then the walk finishes the group, and the pages, `has_next`
/// and totals are the grouped ones.
#[tokio::test]
async fn unfiltered_walk_bounds_the_reads_of_a_group_short_of_members() {
    let Some(fixture) = Fixture::new("sort-last-group-short", LAST_GROUP_RESOURCES).await else {
        return;
    };
    add_last_group_rows(&fixture).await;
    let grouped = grouped_backend(&fixture);
    for name in ["method", "category"] {
        for ids_descending in [false, true] {
            for offset in [1_100u32, 1_140, 1_180, 1_190, 1_195] {
                let query =
                    unfiltered_sort_by_id(name, SearchParamType::Token, offset, ids_descending);
                let label = format!("_sort={name} ids descending {ids_descending} offset {offset}");
                restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
                let walked =
                    answer_capped(&fixture.backend, &fixture, &query, LONG_GROUP_CAP).await;
                fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
                let limits = group_read_limits(&fixture.db).await;
                assert!(limits.len() <= 2, "{label}: reads by id {limits:?}");
                if limits.len() == 2 {
                    assert_eq!(limits[1], SORT_ID_CHUNK as i64, "{label}: {limits:?}");
                }
                if name == "category" {
                    assert!(limits.is_empty(), "{label}: no member met: {limits:?}");
                }
                assert!(
                    sort_key_group_commands(&fixture.db).await.is_empty(),
                    "{label}: grouped"
                );
                assert_eq!(
                    walked,
                    answer_capped(&grouped, &fixture, &query, LONG_GROUP_CAP).await,
                    "{label}"
                );
            }
        }
        // The window of 1,201 ids lacks 51 members after the 1,150 of `a`
        // and `b`, and the group has 50, one of them deleted: the first read
        // is cut and the second, of SORT_ID_CHUNK rows, finds too few.
        if name == "method" {
            let query = unfiltered_sort_by_id(name, SearchParamType::Token, 1_190, false);
            restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
            answer_capped(&fixture.backend, &fixture, &query, LONG_GROUP_CAP).await;
            fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
            let limits = group_read_limits(&fixture.db).await;
            assert_eq!(limits.len(), 2, "_sort=method offset 1190: {limits:?}");
        }
    }
    fixture.close().await;
}

/// A group past the walk's allowance whose reads by id find no live member
/// (every `m` resource is deleted) is handed to the grouped aggregate after
/// the two reads, with the grouped page.
#[tokio::test]
async fn unfiltered_walk_groups_a_dead_group_past_its_allowance_after_two_reads() {
    const TIED: usize = UNFILTERED_WALK_TIE_ROWS + 2_000;
    let rows = TIED + 2_000;
    let Some(mut fixture) = Fixture::new("sort-dead-group-exceeds", rows).await else {
        return;
    };
    add_tied_method_rows(&fixture, TIED).await;
    fixture.mark_deleted(0, TIED).await;
    let grouped = grouped_backend(&fixture);
    let cap = rows * 2;
    // `-method`: the 2,000 live distinct keys, then the dead group. A window
    // of 1,991 ids ends before the group; one of 2,001 lacks one member.
    for (offset, groups, reads) in [(1_980u32, false, 0usize), (1_990, true, 2)] {
        let query = unfiltered_sort("-method", SearchParamType::Token, offset);
        let label = format!("_sort=-method offset {offset}");
        restart_profiling(&fixture.db, 64 * 1024 * 1024).await;
        let walked = answer_capped(&fixture.backend, &fixture, &query, cap).await;
        fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
        assert_eq!(
            !sort_key_group_commands(&fixture.db).await.is_empty(),
            groups,
            "{label}: grouped"
        );
        let limits = group_read_limits(&fixture.db).await;
        assert_eq!(limits.len(), reads, "{label}: reads by id {limits:?}");
        assert_eq!(
            walked,
            answer_capped(&grouped, &fixture, &query, cap).await,
            "{label}"
        );
    }
    fixture.close().await;
}

/// The bounds of both reads by id. Closing a group after 100 distinct keys:
/// a window of 9,511 ids lacks 9,411, read with exactly `SORT_ID_CHUNK` rows;
/// one more lacks 9,412, past it, and is not read by id. A first-group window
/// of 10,000 ids is read with 10,626 rows; one of 10,001 is not.
#[tokio::test]
async fn unfiltered_reads_by_id_stop_at_their_bounds() {
    const TIED: usize = 12_700;
    let rows = TIED + 100;
    let Some(fixture) = Fixture::new("sort-by-id-bounds", rows).await else {
        return;
    };
    add_tied_method_rows(&fixture, TIED).await;
    let grouped = grouped_backend(&fixture);
    let cap = rows * 2;
    assert_eq!(unfiltered_group_read_limit(9_411), SORT_ID_CHUNK);
    assert_eq!(unfiltered_group_read_limit(10_000), 10_626);
    for (spec, offset, limits) in [
        ("-method", 9_500u32, vec![SORT_ID_CHUNK as i64]),
        ("-method", 9_501, vec![]),
        ("method", 9_989, vec![10_626]),
        ("method", 9_990, vec![]),
    ] {
        let query = unfiltered_sort(spec, SearchParamType::Token, offset);
        let label = format!("_sort={spec} offset {offset}");
        restart_profiling(&fixture.db, 64 * 1024 * 1024).await;
        let walked = answer_capped(&fixture.backend, &fixture, &query, cap).await;
        fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
        assert_eq!(
            group_read_limits(&fixture.db).await,
            limits,
            "{label}: read limits"
        );
        assert!(
            sort_key_group_commands(&fixture.db).await.is_empty(),
            "{label}: grouped"
        );
        assert_eq!(
            walked,
            answer_capped(&grouped, &fixture, &query, cap).await,
            "{label}"
        );
    }
    fixture.close().await;
}

/// A first group that runs past the first cursor batch with exactly as many
/// rows as the count is bounded at, or more, is read: 6,100 rows against a
/// window of 6,011 cost one count and one read of 6,387 rows.
#[tokio::test]
async fn unfiltered_first_group_counted_at_the_window_is_read_once() {
    const TIED: usize = 6_100;
    let rows = 6_500;
    let Some(fixture) = Fixture::new("sort-first-group-counted", rows).await else {
        return;
    };
    add_tied_method_rows(&fixture, TIED).await;
    let grouped = grouped_backend(&fixture);
    let cap = rows * 2;
    for ids_descending in [false, true] {
        let query = unfiltered_sort_by_id("method", SearchParamType::Token, 6_000, ids_descending);
        let label = format!("ids descending {ids_descending}");
        restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
        let walked = answer_capped(&fixture.backend, &fixture, &query, cap).await;
        fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
        assert_eq!(
            group_read_limits(&fixture.db).await,
            vec![6_387],
            "{label}: reads by id"
        );
        assert_eq!(
            sort_key_counts(&fixture.db, "method").await,
            1,
            "{label}: counts"
        );
        assert_eq!(
            walked,
            answer_capped(&grouped, &fixture, &query, cap).await,
            "{label}"
        );
    }
    fixture.close().await;
}

// #2601: the walk reads the window that crosses into a second group by id
// without fetching a cursor batch it does not need.

/// Token rows of `parameter` for every resource, with the code `key` gives
/// its number.
async fn add_token_keys(fixture: &Fixture, parameter: &str, key: impl Fn(usize) -> String) {
    let rows: Vec<Document> = fixture
        .rows
        .iter()
        .enumerate()
        .map(|(number, row)| index_row(&row.id, parameter, &key(number)))
        .collect();
    for chunk in rows.chunks(5_000) {
        fixture
            .db
            .collection::<Document>("search_index")
            .insert_many(chunk.to_vec())
            .await
            .unwrap();
    }
}

/// `a` below `first`, `b` below `second`, a key of its own from there.
fn two_groups(first: usize, second: usize) -> impl Fn(usize) -> String {
    move |number| {
        if number < first {
            "a".to_owned()
        } else if number < second {
            "b".to_owned()
        } else {
            format!("n{number:05}")
        }
    }
}

/// The `getMore`s of the token sort-key cursor of `parameter`.
async fn sort_key_getmores(db: &mongodb::Database, parameter: &str) -> usize {
    sort_key_cursor_entries(db, walk_index("method", SearchParamType::Token), parameter)
        .await
        .iter()
        .filter(|entry| entry.get_str("op") == Ok("getmore"))
        .count()
}

/// The walk's checks of its batches (`resource_level_ids`): finds on
/// `resources`, projected to the id and limited to the id cap, whose filter
/// holds an id `$in` (hinted to the liveness index since #2601); the page's
/// read of its resources is not projected.
async fn walk_batch_checks(db: &mongodb::Database) -> usize {
    collect_documents(
        db.collection::<Document>("system.profile")
            .find(doc! {
                "ns": format!("{}.resources", db.name()),
                "op": "query",
                "command.limit": { "$exists": true },
                "command.projection.id": 1,
            })
            .await
            .unwrap(),
    )
    .await
    .unwrap()
    .iter()
    .filter_map(|entry| entry.get_document("command").ok())
    .filter(|command| {
        command
            .get_document("filter")
            .is_ok_and(|filter| filter.to_string().contains("\"$in\""))
    })
    .count()
}

/// What one walked search cost, as the profiler recorded it.
#[derive(Debug, PartialEq)]
struct WalkCost {
    counts: usize,
    read_limits: Vec<i64>,
    getmores: usize,
    liveness: usize,
    batch_checks: usize,
    grouped: bool,
}

/// Runs `query` on the walking backend under the profiler and checks its
/// answer against the grouped one.
async fn walk_cost(
    fixture: &Fixture,
    grouped: &MongoBackend,
    query: &SearchQuery,
    parameter: &str,
    cap: usize,
    label: &str,
) -> WalkCost {
    restart_profiling(&fixture.db, 64 * 1024 * 1024).await;
    let walked = answer_capped(&fixture.backend, fixture, query, cap).await;
    fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
    let cost = WalkCost {
        counts: sort_key_counts(&fixture.db, parameter).await,
        read_limits: group_read_limits(&fixture.db).await,
        getmores: sort_key_getmores(&fixture.db, parameter).await,
        liveness: liveness_checks(&fixture.db).await,
        batch_checks: walk_batch_checks(&fixture.db).await,
        grouped: !sort_key_group_commands(&fixture.db).await.is_empty(),
    };
    let expected = answer_capped(grouped, fixture, query, cap).await;
    assert_eq!(walked.0, expected.0, "{label}: page");
    assert_eq!(walked.1, expected.1, "{label}: has_next");
    assert_eq!(walked.2, expected.2, "{label}: total");
    cost
}

/// A window just past the first group whose first batch already holds what
/// it lacks is read by id without fetching another cursor batch. When that
/// batch ends before the second group reaches the 512-row probe (300 then
/// 2,000 rows of `method`, offsets 310 and 450, whose batches hold 42 and 190
/// rows of `b`), the full window reads its open tie by id once its stream
/// runs dry, without a count. When the first cursor batch, of 2,048 rows,
/// ends before the walk's batch is full (2,000 then 3,000 of `category`, 48
/// of the second in it), the walk checks the batch it holds before fetching
/// more, and the full window then reads its open tie by id. A batch that
/// reaches the probe (`method` offset 790, 552 rows of `b`) counts the group
/// first, as before. One read by id, the batch's one check and no liveness
/// check for the read (ids ascending: the members the window lacks are the
/// ones the batch checked; descending, one for the group's highest ids), no
/// `getMore`, no `$group`, the grouped pages.
#[tokio::test]
async fn unfiltered_walk_reads_a_covered_window_by_id_without_another_batch() {
    let rows = 5_000;
    let Some(fixture) = Fixture::new("sort-covered-window", rows).await else {
        return;
    };
    add_token_keys(&fixture, "method", two_groups(300, 2_300)).await;
    add_token_keys(&fixture, "category", two_groups(2_000, rows)).await;
    let grouped = grouped_backend(&fixture);
    let cap = rows * 2;
    for (parameter, offset, counts) in [
        ("method", 310u32, 0),
        ("method", 450, 0),
        ("method", 790, 1),
        ("category", 2_000, 0),
        ("category", 2_010, 0),
        ("category", 2_036, 0),
    ] {
        for ids_descending in [false, true] {
            let query =
                unfiltered_sort_by_id(parameter, SearchParamType::Token, offset, ids_descending);
            let label =
                format!("_sort={parameter} ids descending {ids_descending} offset {offset}");
            let cost = walk_cost(&fixture, &grouped, &query, parameter, cap, &label).await;
            assert_eq!(cost.counts, counts, "{label}: {cost:?}");
            assert_eq!(cost.read_limits.len(), 1, "{label}: {cost:?}");
            assert_eq!(cost.getmores, 0, "{label}: {cost:?}");
            assert_eq!(cost.batch_checks, 1, "{label}: {cost:?}");
            assert_eq!(
                cost.liveness,
                usize::from(ids_descending),
                "{label}: {cost:?}"
            );
            assert!(!cost.grouped, "{label}: {cost:?}");
        }
    }
    fixture.close().await;
}

/// A full window that reads its open tie by id before the group was counted
/// (its stream ran dry), when the reads leave the group open: `_sort=method,
/// -_id` offset 310 holds the 21 lowest ids of `b` met by its first batch, and
/// the 10,500 highest ids of `b`'s 11,000 rows, which the descending reads
/// meet first, are deleted. Both reads are cut short of live members; the
/// group is counted after them, past the allowance, and the grouped aggregate
/// answers with the grouped page.
#[tokio::test]
async fn unfiltered_walk_counts_a_group_its_read_by_id_leaves_open() {
    let rows = 11_400;
    let Some(mut fixture) = Fixture::new("sort-by-id-open", rows).await else {
        return;
    };
    add_token_keys(&fixture, "method", two_groups(300, 11_300)).await;
    mark_deleted_where(&mut fixture, |number| (800..11_300).contains(&number)).await;
    let grouped = grouped_backend(&fixture);
    let cap = rows * 2;
    let query = unfiltered_sort_by_id("method", SearchParamType::Token, 310, true);
    let label = "_sort=method,-_id offset 310";
    restart_profiling(&fixture.db, 64 * 1024 * 1024).await;
    let walked = answer_capped(&fixture.backend, &fixture, &query, cap).await;
    fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
    let reads = first_group_reads(&fixture.db).await;
    let limits = group_read_limits(&fixture.db).await;
    assert_eq!(reads.len(), 2, "{label}: reads by id {limits:?}");
    assert_eq!(limits[1], SORT_ID_CHUNK as i64, "{label}: {limits:?}");
    let counts = collect_documents(
        fixture
            .db
            .collection::<Document>("system.profile")
            .find(doc! {
                "ns": format!("{}.search_index", fixture.db.name()),
                "command.aggregate": { "$exists": true },
                "command.pipeline.$match.param_name": "method",
                "command.pipeline.$group.n": { "$exists": true },
            })
            .await
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(counts.len(), 1, "{label}: counts {counts:?}");
    let ts = |entry: &Document| *entry.get_datetime("ts").unwrap();
    assert!(
        reads.iter().all(|read| ts(read) <= ts(&counts[0])),
        "{label}: the group was counted before its reads by id"
    );
    assert!(
        !sort_key_group_commands(&fixture.db).await.is_empty(),
        "{label}: not grouped"
    );
    assert_eq!(
        walked,
        answer_capped(&grouped, &fixture, &query, cap).await,
        "{label}"
    );
    fixture.close().await;
}

/// A descending date or quantity with a row without an end reads two
/// streams, and its group is never read by id: not when the window is full
/// and its stream runs dry inside the open tie, nor after the count at the
/// probe. Without that row the same windows, which cross 300 distinct keys
/// into a group of 2,000 rows, are read by id by the walk.
#[tokio::test]
async fn unfiltered_walk_reads_no_group_by_id_at_a_dry_stream_with_an_endless_row() {
    let Some(fixture) = Fixture::new("sort-dry-endless", 3_000).await else {
        return;
    };
    let shared_end = BASE_MS + 5_000 * DAY_MS;
    let rows: Vec<Document> = fixture
        .rows
        .iter()
        .enumerate()
        .flat_map(|(number, row)| {
            let start = BASE_MS + number as i64 * DAY_MS;
            let (end, high) = if number < 300 {
                (
                    at(shared_end + (number as i64 + 1) * DAY_MS),
                    2_000_000.0 + number as f64,
                )
            } else if number < 2_300 {
                (at(shared_end), 1_000_000.0)
            } else {
                (at(start + DAY_MS), number as f64 + 0.5)
            };
            [
                doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
                "resource_id":&row.id, "param_name":"date",
                "value_date":at(start), "value_date_end":end },
                doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
                "resource_id":&row.id, "param_name":"value-quantity",
                "value_quantity_value":number as f64, "value_quantity_high":high },
            ]
        })
        .collect();
    fixture
        .db
        .collection::<Document>("search_index")
        .insert_many(rows)
        .await
        .unwrap();
    let endless = [
        doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
        "resource_id":&fixture.rows[2_500].id, "param_name":"date",
        "value_date":at(BASE_MS - 400 * DAY_MS) },
        doc! { "tenant_id":PLAN_TENANT, "resource_type":"Observation",
        "resource_id":&fixture.rows[2_500].id, "param_name":"value-quantity",
        "value_quantity_value":-7.5 },
    ];
    let grouped = grouped_backend(&fixture);
    let cap = 6_000;
    let cases = || {
        [
            ("-date", SearchParamType::Date),
            ("-value-quantity", SearchParamType::Quantity),
        ]
        .into_iter()
        .flat_map(|(spec, param_type)| {
            [310u32, 700, 1_500].map(move |offset| (spec, param_type, offset))
        })
    };
    for with_endless in [false, true] {
        if with_endless {
            fixture
                .db
                .collection::<Document>("search_index")
                .insert_many(endless.clone())
                .await
                .unwrap();
        }
        for (spec, param_type, offset) in cases() {
            let query = unfiltered_sort(spec, param_type, offset);
            let label = format!("_sort={spec} endless {with_endless} offset {offset}");
            restart_profiling(&fixture.db, 32 * 1024 * 1024).await;
            let walked = answer_capped(&fixture.backend, &fixture, &query, cap).await;
            fixture.db.run_command(doc! { "profile": 0 }).await.unwrap();
            let reads = first_group_reads(&fixture.db).await;
            if with_endless {
                assert!(reads.is_empty(), "{label}: read by id: {reads:?}");
            } else {
                assert!(!reads.is_empty(), "{label}: not read by id");
            }
            assert_eq!(
                walked,
                answer_capped(&grouped, &fixture, &query, cap).await,
                "{label}"
            );
        }
    }
    fixture.close().await;
}

/// A dead first group does not cost one batch check per cursor batch: only
/// the walk's first batch is checked as soon as it covers the window and the
/// next row would cost a round trip. The 3,000 rows of `a`, all of deleted
/// resources, come in 23 cursor batches of 128 rows; the walk checks them in
/// batches that double from 32 rows, eight checks in all (one after the 512-row
/// probe, whose count and two reads by id leave the group open), and the
/// pages are the grouped ones.
#[tokio::test]
async fn unfiltered_walk_checks_a_dead_first_group_in_doubling_batches() {
    let rows = 4_000;
    let Some(mut fixture) = Fixture::new("sort-dead-head", rows).await else {
        return;
    };
    add_token_keys(&fixture, "category", two_groups(3_000, 3_000)).await;
    mark_deleted_where(&mut fixture, |number| number < 3_000).await;
    let grouped = grouped_backend(&fixture);
    let cap = rows * 2;
    for ids_descending in [false, true] {
        let query = unfiltered_sort_by_id("category", SearchParamType::Token, 0, ids_descending);
        let label = format!("_sort=category ids descending {ids_descending} offset 0");
        let cost = walk_cost(&fixture, &grouped, &query, "category", cap, &label).await;
        assert_eq!(cost.getmores, 23, "{label}: {cost:?}");
        assert!(cost.batch_checks <= 8, "{label}: {cost:?}");
        assert_eq!(cost.counts, 1, "{label}: {cost:?}");
        assert!(!cost.grouped, "{label}: {cost:?}");
    }
    fixture.close().await;
}
