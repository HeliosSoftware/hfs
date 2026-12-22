//! Search implementation for PostgreSQL backend.
//!
//! This module provides search functionality for the PostgreSQL backend including:
//! - Basic single-type search
//! - Multi-type search
//! - _include and _revinclude support
//! - `search()` evaluates the bounded native Patient `_has` shape
//!   (`search::native_has`) and refuses other chains not resolved first by
//!   the shared resolver (`crate::search::resolve_chains`, #1389)
//! - Full-text search using tsvector/tsquery

use crate::backends::sql_literal::sql_string_literal;
use std::collections::HashSet;

use async_trait::async_trait;
use chrono::Utc;
use helios_fhir::FhirVersion;

use crate::core::{
    IncludeProvider, MultiTypeSearchProvider, ResourceStorage, RevincludeProvider, SearchProvider,
    SearchResult, TextSearchProvider,
};
use crate::error::{QueryErrorExt, SearchError, StorageError, StorageResult};
use crate::tenant::TenantContext;
use crate::types::{
    CursorDirection, CursorValue, IncludeDirective, Page, PageCursor, PageInfo, Pagination,
    SearchQuery, StoredResource,
};

use super::PostgresBackend;
use super::cached::{query_dyn_cached, query_one_dyn_cached};
use super::search::native_has::{
    native_patient_code_count_predicate, native_patient_code_predicate, native_patient_code_token,
};
use super::search::query_builder::{
    KeysetKey, PostgresQueryBuilder, SortValueKind, SqlFragment, SqlParam,
};

/// Whether a cursor sits on a resource with no value for the sort key.
fn cursor_value_is_null(cursor: &PageCursor) -> bool {
    matches!(cursor.sort_values().first(), Some(CursorValue::Null) | None)
}

/// The keyset `WHERE` condition and `ORDER BY` list for a cursor page, with
/// `$3` bound to the cursor's sort value and `$4` to its resource id.
///
/// A resource with no value for a nullable key sorts after every resource
/// that has one, in either direction (#1606). Paging forward from a present
/// value therefore still reaches the missing ones, and paging forward from a
/// missing one only walks the rest of them by id. `Previous` walks the exact
/// mirror: the reversed order puts missing values first, so from a present
/// value none of them qualify (a comparison with NULL is never true), and
/// from a missing one every present value lies before it.
///
/// `IS NOT DISTINCT FROM $3` rather than `IS NULL` keeps `$3` in the
/// statement, so its type is still inferred from the key expression.
///
/// `NULLS LAST`/`NULLS FIRST` are only emitted for a nullable key: on
/// `last_updated` they would stop the planner from walking its index.
/// `id_column` is an internal column name: resource pages use `id`, while
/// index-selected pages use `resource_id` for the identical tie boundary.
///
/// The `id` tiebreak runs ascending on a forward page except on an ascending
/// `last_updated` key, where it runs descending (`KeysetKey::
/// forward_id_ascending`): `idx_resources_search` is `(tenant_id,
/// resource_type, last_updated DESC, id ASC)`, so `last_updated ASC, id DESC`
/// is its backward scan, while `last_updated ASC, id ASC` matched no index
/// and sorted every remaining row (#2603). `PostgresQueryBuilder::
/// build_order_by` emits the same tiebreak for the first page.
fn keyset_page_clauses(
    k: &KeysetKey,
    id_column: &str,
    cursor_is_null: bool,
    backward: bool,
) -> (String, String) {
    let e = &k.expr;
    let asc = k.direction == crate::types::SortDirection::Ascending;
    let at_missing = k.nullable && cursor_is_null;
    // `Previous` mirrors the forward order, tiebreak included.
    let id_asc = k.forward_id_ascending() != backward;
    let id_op = if id_asc { ">" } else { "<" };
    let id_dir = if id_asc { "ASC" } else { "DESC" };
    let (condition, order) = if backward {
        let condition = if at_missing {
            format!("({e} IS NOT NULL OR ({e} IS NOT DISTINCT FROM $3 AND {id_column} {id_op} $4))")
        } else {
            let op = if asc { "<" } else { ">" };
            format!("({e} {op} $3 OR ({e} = $3 AND {id_column} {id_op} $4))")
        };
        let nulls = if k.nullable { " NULLS FIRST" } else { "" };
        let dir = if asc { "DESC" } else { "ASC" };
        (condition, format!("{e} {dir}{nulls}, {id_column} {id_dir}"))
    } else {
        let condition = if at_missing {
            format!("({e} IS NOT DISTINCT FROM $3 AND {id_column} {id_op} $4)")
        } else {
            let op = if asc { ">" } else { "<" };
            let or_missing = if k.nullable {
                format!(" OR {e} IS NULL")
            } else {
                String::new()
            };
            format!("({e} {op} $3 OR ({e} = $3 AND {id_column} {id_op} $4){or_missing})")
        };
        let nulls = if k.nullable { " NULLS LAST" } else { "" };
        let dir = if asc { "ASC" } else { "DESC" };
        (condition, format!("{e} {dir}{nulls}, {id_column} {id_dir}"))
    };
    if k.tiebreak_against_key {
        // A redundant range bound on the key alone. The planner cannot turn
        // the `OR` above into an index condition, so without it each page
        // scans `idx_resources_search` from the start of the type and filters
        // every entry before the cursor (36,022 removed rows on a cursor 36k
        // deep, or it picks `idx_resources_updated` plus an Incremental Sort);
        // with it the scan seeks the cursor and removes at most the tie group
        // already served (#2603). `last_updated` is never NULL here.
        let seek = if asc != backward { ">=" } else { "<=" };
        (format!("({e} {seek} $3 AND {condition})"), order)
    } else {
        (condition, order)
    }
}

/// Whether a built search statement's text is drawn from a bounded family, and
/// so may be kept in the connection's prepared-statement cache.
///
/// Everything the query builder varies is bounded except one thing. The
/// predicate shape is bounded by the parameter types; the inlined `param_name`
/// is bounded by the SearchParameter registry; the inlined `LIMIT` is bounded
/// because `_count` is clamped to 1000 by `extractors::pagination`. `OFFSET` is
/// not bounded by anything, and it is inlined too — so an offset-paged crawl
/// mints one statement per page, for as long as the client keeps paging. Those
/// stay off the cached path rather than rely on the cache's flush to clean up
/// after them.
///
/// Cursor pagination is unaffected: it binds its keyset values as parameters, so
/// every page of a cursor-paged search shares one statement text.
fn statement_is_reusable(query: &SearchQuery) -> bool {
    query.offset.unwrap_or(0) == 0
}

/// Rejects `_id` / `_lastUpdated` modifiers their dedicated query builders
/// cannot honour (#1092). Both are dispatched by name in
/// `build_parameter_condition`, bypassing the generic per-type modifier
/// handling, so this must run before every path
/// that can reach it: the top-level `search`/`search_count` below, and
/// `search_with_client` (also reached directly by the in-transaction
/// `ifNoneExist` resolution path, `find_matching_resources_in_tx` in
/// `storage.rs`, which never goes through `search`).
///
/// Every one of those paths must also refuse a date value that is not a date
/// (#1293, #1295), so the shared date gate runs here too: an invalid value is
/// an error, never a query the builder has to make something of.
fn reject_unsupported_metadata_modifier(
    query: &SearchQuery,
    native_reverse: bool,
) -> StorageResult<()> {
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
    // And a uri or reference `:above` value past the limits MongoDB and
    // Elasticsearch need, refused here as on every other backend (#4000).
    crate::search::validate_uri_above_values(query)?;
    // And a chain nobody resolved (#1389).
    if native_reverse {
        Ok(())
    } else {
        reject_unresolved_chains(query)
    }
}

/// Refuses a query that still carries chained or reverse-chained (`_has`)
/// parameters (#1389). The query builder reads neither: an unresolved `_has`
/// was silently dropped (every resource of the type matched) and a forward
/// chain was read as a plain reference predicate on its first hop. Callers
/// resolve chains first (`crate::search::resolve_chains`, as REST does), which
/// strips both; anything that reaches here with one is an error, never a
/// wrong answer. Runs after the `_contained` refusal so that path keeps its
/// more specific error.
fn reject_unresolved_chains(query: &SearchQuery) -> StorageResult<()> {
    if let Some(param) = query.parameters.iter().find(|p| !p.chain.is_empty()) {
        let mut chain = param.name.clone();
        for link in &param.chain {
            if let Some(target_type) = &link.target_type {
                chain.push(':');
                chain.push_str(target_type);
            }
            chain.push('.');
            chain.push_str(&link.target_param);
        }
        return Err(StorageError::Search(
            SearchError::ChainedSearchNotSupported {
                chain: format!("{chain} (unresolved; resolve chains before search)"),
            },
        ));
    }
    if !query.reverse_chains.is_empty() {
        return Err(StorageError::Search(SearchError::ReverseChainNotSupported));
    }
    Ok(())
}

/// Refuses what `_contained` matching cannot apply. `:missing` was once the
/// only such criterion, hence the name; the full rule lives with the builder
/// it describes (#1363).
fn reject_contained_missing(query: &SearchQuery) -> StorageResult<()> {
    PostgresQueryBuilder::reject_unsupported_contained(query).map_err(StorageError::Search)
}

/// The SQL used by the conservative legacy check. Each representation has a
/// matching partial index on Legacy databases; contained rows are always unfolded.
fn legacy_composite_probe_sql(
    contained: bool,
    family: crate::types::SearchParamType,
    count: usize,
) -> String {
    use crate::types::SearchParamType;
    let scope = if contained {
        "is_contained = TRUE AND contained_type = $2"
    } else {
        "is_contained = FALSE AND resource_type = $2"
    };
    let folded_guard = if contained || count > 2 {
        ""
    } else {
        match family {
            SearchParamType::Token => {
                " AND value_token_code_2 IS NULL AND value_token_system_2 IS NULL"
            }
            SearchParamType::Number => " AND value_number_2 IS NULL",
            _ => "",
        }
    };
    format!(
        "SELECT 1 FROM search_index WHERE tenant_id = $1 AND {scope} AND param_name = $3 AND composite_group IS NOT NULL AND composite_slot IS NULL{folded_guard} LIMIT 1"
    )
}

async fn reject_legacy_composites(
    client: &deadpool_postgres::Client,
    tenant: &TenantContext,
    query: &SearchQuery,
    layout: super::schema::IndexLayout,
) -> StorageResult<()> {
    use super::schema::IndexLayout;
    use crate::types::{ContainedMode, SearchModifier, SearchParamType};
    let mut probes = Vec::new();
    for parameter in query
        .parameters
        .iter()
        .filter(|p| p.param_type == SearchParamType::Composite)
    {
        // Ordinary :missing is a presence predicate, so neither component
        // positions nor a representable folded shape affect its answer.
        if query.contained == ContainedMode::Off
            && matches!(parameter.modifier, Some(SearchModifier::Missing))
        {
            continue;
        }
        let families: HashSet<SearchParamType> =
            parameter.components.iter().map(|c| c.param_type).collect();
        for family in families {
            let count = parameter
                .components
                .iter()
                .filter(|c| c.param_type == family)
                .count();
            if count < 2 {
                continue;
            }
            let supported = matches!(
                family,
                SearchParamType::Token
                    | SearchParamType::Number
                    | SearchParamType::Quantity
                    | SearchParamType::String
                    | SearchParamType::Date
            );
            let representable =
                matches!(family, SearchParamType::Token | SearchParamType::Number) && count <= 2;
            if !supported
                || count > u8::MAX as usize
                || (layout == IndexLayout::Denormalized
                    && query.contained != ContainedMode::On
                    && !representable)
            {
                return Err(StorageError::Search(SearchError::InvalidComposite {
                    message: format!(
                        "search parameter '{}' has unsupported repeated {family:?} components for the requested PostgreSQL representation",
                        parameter.name
                    ),
                }));
            }
            probes.push((parameter, family, count));
        }
    }
    // Refuse every unsupported declaration before a legacy row in another
    // parameter can suggest a reindex that cannot repair the requested shape.
    for (parameter, family, count) in probes {
        for contained in [false, true] {
            if (!contained
                && (query.contained == ContainedMode::On || layout != IndexLayout::Legacy))
                || (contained && query.contained == ContainedMode::Off)
            {
                continue;
            }
            let sql = legacy_composite_probe_sql(contained, family, count);
            let old = client
                .query_opt(
                    &sql,
                    &[
                        &tenant.tenant_id().as_str(),
                        &query.resource_type,
                        &parameter.name,
                    ],
                )
                .await
                .or_query_error("Failed to probe legacy composite index rows")?;
            if old.is_some() {
                return Err(StorageError::Search(SearchError::InvalidComposite {
                    message: format!(
                        "search parameter '{}' requires $reindex: older PostgreSQL composite index rows lack component slots; update all writers and reindex the full tenant",
                        parameter.name
                    ),
                }));
            }
        }
    }
    Ok(())
}

/// ` AND <column> = '<version>'` restricting a `resources` scan to the
/// FHIR version the query names (#2254), or empty for a version-blind query,
/// whose SQL text (and so its cached statement and plan) stays exactly as
/// before. The value comes from a closed enum
/// ([`helios_fhir::FhirVersion::as_mime_param`]), so the inlined literal
/// cannot carry anything but `4.0`, `4.3`, `5.0` or `6.0`; inlining it keeps
/// every statement's `$n` layout unchanged.
fn fhir_version_clause(query: &SearchQuery, column: &str) -> String {
    query
        .stored_fhir_version()
        .map(|v| format!(" AND {column} = '{v}'"))
        .unwrap_or_default()
}

/// Pieces of the newest-first fast-path statement.
struct FastPathParts<'a> {
    pred: &'a str,
    guard: &'a str,
    boundary: &'a str,
    order: &'a str,
    offset: &'a str,
    outer_order: &'a str,
    limit: usize,
    /// Keep the `index_eligible` probe and the fallback sentinel arm.
    with_probe: bool,
}

/// Builds the fast-path statement. With the probe, rows carrying a NULL
/// `last_updated` for the predicate turn the page into a single
/// `needs_fallback` sentinel row; without it the page is returned directly.
/// In both shapes the `LEFT JOIN` carries `is_deleted = FALSE` in its `ON`, so
/// an orphaned index row surfaces as `needs_fallback = TRUE` (no live
/// `EXISTS` per candidate, see the call site).
/// Both shapes select the same seven columns, so the caller reads them alike.
fn fast_path_sql(p: &FastPathParts<'_>) -> String {
    let probe_cte = if p.with_probe {
        format!(
            "WITH index_eligible AS MATERIALIZED ( \
               SELECT NOT EXISTS (SELECT 1 FROM search_index \
                                  WHERE tenant_id = $1 AND resource_type = $2 \
                                    AND last_updated IS NULL AND {pred}) AS usable \
             ) ",
            pred = p.pred
        )
    } else {
        String::new()
    };
    let usable = if p.with_probe {
        " WHERE (SELECT usable FROM index_eligible)"
    } else {
        ""
    };
    let sentinel = if p.with_probe {
        " UNION ALL \
         SELECT NULL::text, NULL::text, NULL::jsonb, NULL::timestamptz, \
                NULL::text, NULL::timestamptz, TRUE AS needs_fallback \
         WHERE NOT (SELECT usable FROM index_eligible)"
    } else {
        ""
    };
    format!(
        "{probe_cte}\
         SELECT r.id, r.version_id, r.data, r.last_updated, r.fhir_version, \
                r.last_updated AS sort_key, (r.id IS NULL) AS needs_fallback \
         FROM ( \
           SELECT DISTINCT resource_id, last_updated FROM search_index \
           WHERE tenant_id = $1 AND resource_type = $2 AND {pred}{guard}{boundary} \
           ORDER BY {order} LIMIT {lim}{offset} \
         ) c \
         LEFT JOIN resources r \
           ON r.tenant_id = $1 AND r.resource_type = $2 AND r.id = c.resource_id \
          AND r.is_deleted = FALSE{usable}{sentinel} \
         ORDER BY {outer_order}",
        pred = p.pred,
        guard = p.guard,
        boundary = p.boundary,
        order = p.order,
        offset = p.offset,
        lim = p.limit,
        outer_order = p.outer_order,
    )
}

/// Decides whether page identities can be selected from `search_index` before
/// loading resource bodies, returning the predicate to resolve them with.
///
/// Gates, and why each one is load-bearing:
/// - `Denormalized` layout: on a legacy database the rows carry no sort key, so
///   the fast path would order by NULL and return an arbitrary page.
/// - default or one descending `_lastUpdated` sort: these share the timestamp
///   carried by the index row, including their cursor and offset pages.
/// - exactly one membership test: a conjunction needs rows that jointly satisfy
///   it, which a single-row predicate cannot express.
fn fast_index_pred(
    query: &SearchQuery,
    filter_sql: Option<&str>,
    layout: super::schema::IndexLayout,
) -> Option<String> {
    let descending_timestamp = query.sort.is_empty()
        || matches!(query.sort.as_slice(), [sort]
            if sort.parameter == "_lastUpdated"
                && sort.direction == crate::types::SortDirection::Descending);
    if !query.reverse_chains.is_empty()
        || !descending_timestamp
        || layout != super::schema::IndexLayout::Denormalized
    {
        return None;
    }
    PostgresQueryBuilder::single_index_predicate(filter_sql?).map(str::to_string)
}

/// Whether the fast path's ordered scan needs a guard against an empty match
/// set.
///
/// # The defect this closes
///
/// The fast path takes its page from `idx_search_quantity_recent`, which is
/// keyed `(tenant_id, resource_type, param_name, last_updated DESC,
/// resource_id)` — the scan streams the parameter slice newest-first and
/// filters `value_quantity_value` / `value_quantity_high` (both in the payload
/// since v56) as it goes, so the `LIMIT` can stop after 21 matches. Costing that plan needs the *selectivity* of the
/// value predicate, and Postgres has only a table-wide histogram of
/// `value_quantity_value` — one column shared by every `param_name` of every
/// resource type. On the benchmark corpus `Observation.value-quantity` tops out
/// at 54,786 while `component-value-quantity` rows in the same column reach
/// 995,710, so `value_quantity_value >= 99999.5` is estimated at a fraction of
/// a percent of the slice when the true count is **zero**. The planner prices
/// the ordered scan as "read a few thousand entries and stop"; it walks all
/// 512,311 entries of the slice and returns nothing.
///
/// Measured on run 33213565802: 199.5 s across 23,847 calls — **25.9 % of the
/// whole search suite's Postgres execution time** — in the single statement
/// ending `AND (value_quantity_value >= $3) ORDER BY last_updated DESC …
/// LIMIT 21`, against 15.7 s across 23,823 calls for the two-sided `eq` form of
/// the same parameter, which Postgres estimates correctly and serves from the
/// value-first `idx_search_quantity`. 4.65 % of `value-quantity` requests took
/// over 100 ms (p50 5.3 ms, p99 199.9 ms, max 438 ms), uniformly across the
/// run, and the two `(value, prefix)` combinations `k6/searchConfig.js` issues
/// with zero true matches — `gt 99999`, `ge 99999` — are 2 of its 42
/// combinations, i.e. 4.76 %.
///
/// # Why a guard rather than an index or a statistics change
///
/// A one-sided range cannot be served by any single index at both densities:
/// value-first reads only the matches but must sort them all to answer
/// `ORDER BY last_updated` (500k rows for a broad range), recent-first is
/// already ordered but must walk the slice until the `LIMIT` fills. Both
/// indexes exist (v19/v20) precisely so the planner can choose per query, and
/// that remains right — the estimate is what is wrong, not the index set.
///
/// So this adds an **uncorrelated `EXISTS` over the same predicate**. Postgres
/// cannot pull an uncorrelated `EXISTS` up into a semi-join, so it becomes an
/// InitPlan evaluated once, before the scan, against the value-first index:
/// a single seek. When it is false the ordered scan is gated off entirely by a
/// `One-Time Filter` and the whole statement costs one index descent instead of
/// a full slice walk. When it is true the guard added one seek and changed
/// nothing else.
///
/// It is a tautology given the outer predicate — the outer `WHERE` already
/// requires a row satisfying it, so `EXISTS` over the identical predicate can
/// only be false when the result is empty. No row can be added or removed.
///
/// It does **not** fix the sparse-but-non-empty case (say 5 matches in 512,311
/// rows), which is the same misestimate with a smaller multiplier; that needs
/// per-`param_name` statistics on `value_quantity_value`, which is a schema
/// change.
///
/// # Scope
///
/// Quantity and number only, and only for an open-ended comparator. Both are
/// built by `numeric_predicate` and both read a column whose value range varies
/// by orders of magnitude between parameters sharing it.
///
/// Not `date`, which has the same query shape and is measurably unaffected:
/// every date parameter in the table shares one calendar range, so the pooled
/// `value_date` histogram is a good proxy for each slice. The benchmark issues
/// `Observation?date=gt2070-01-01T00:00:00` and `Patient?birthdate=gt2070-01-01`
/// — both zero-match, one over a 689,080-row slice — and both stay at p99
/// 17 ms because the planner correctly estimates zero and picks the value-first
/// index. (Since #1391 a date `gt` compares the end of the indexed range,
/// `value_date_end`, and v43's `idx_search_date_end` is that value-first index
/// for it; this measurement predates the change and should be repeated.) The same latent failure exists for date if a deployment ever mixes
/// wildly different date ranges under one column, but it is not present here
/// and a guard is not free.
///
/// Not equality forms (token, reference, uri, `_id`): v21/v27 put the value
/// ahead of the sort key in those indexes, so the scan seeks straight to the
/// value and the `LIMIT` stops after 21 whatever the selectivity. Selectivity
/// stops mattering, and there is nothing to guard.
///
/// # Interval storage (#2602)
///
/// A quantity is a closed interval `[value_quantity_value, value_quantity_high]`.
/// `gt`/`ge`/`eb` now compare the `high` column and `lt`/`le`/`sa` the `value`
/// column, but the guard is unchanged: it repeats the outer predicate verbatim,
/// so its `EXISTS` seeks `idx_search_quantity_high` for the former and
/// `idx_search_quantity` for the latter, and `high` shares the pooled-histogram
/// problem described above. The ordered scan itself needs v56's rebuilt
/// `idx_search_quantity_recent`: partial on `value IS NOT NULL OR high IS NOT
/// NULL` with both bounds in the payload, which the planner can prove for a
/// `high`-only predicate. On the v20 shape (partial on `value`, no `high`) a
/// broad `gt` left it, read every match from `idx_search_quantity_high` and
/// sorted them (0.12 ms -> 211-330 ms at 350k rows per type).
fn open_range_needs_empty_guard(query: &SearchQuery) -> bool {
    let [param] = query.parameters.as_slice() else {
        return false;
    };
    if !matches!(
        param.param_type,
        crate::types::SearchParamType::Quantity | crate::types::SearchParamType::Number
    ) {
        return false;
    }
    param.values.iter().any(|v| {
        matches!(
            v.prefix,
            crate::types::SearchPrefix::Gt
                | crate::types::SearchPrefix::Ge
                | crate::types::SearchPrefix::Lt
                | crate::types::SearchPrefix::Le
                | crate::types::SearchPrefix::Sa
                | crate::types::SearchPrefix::Eb
        )
    })
}

impl PostgresBackend {
    /// Page and `_id`-restricted count share this correlated predicate. A broad
    /// native count adds a code prefilter before the same exact source guard.
    /// Cursor bindings change the page's initial offset.
    fn search_filter(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
        offset: usize,
    ) -> StorageResult<Option<SqlFragment>> {
        // A parameter with values and no condition is a 400, not a wider
        // search (#2508).
        let ordinary =
            PostgresQueryBuilder::build_search_query_for(query, offset, self.index_layout())?;
        if !self.supports_native_reverse_chains(tenant, query) {
            if query.reverse_chains.is_empty() {
                return Ok(ordinary);
            }
            return Err(StorageError::Search(SearchError::ReverseChainNotSupported));
        }
        let registry = self.search_param_registry(tenant);
        let (system, code) = native_patient_code_token(query, &registry.read())
            .ok_or(StorageError::Search(SearchError::ReverseChainNotSupported))?;
        let next = offset
            + ordinary
                .as_ref()
                .map_or(0, |fragment| fragment.params.len());
        let reverse = native_patient_code_predicate(&system, &code, next);
        Ok(Some(match ordinary {
            Some(ordinary) => ordinary.and(reverse),
            None => reverse,
        }))
    }
    /// The body of [`SearchProvider::search`], run on a caller-supplied client.
    ///
    /// `SearchProvider::search` takes a fresh pooled client, which cannot see
    /// rows an open transaction has written. A bundle entry that must resolve
    /// `ifNoneExist` against what earlier entries in the same transaction wrote
    /// runs this on the transaction's own client instead (#511). `total` is
    /// computed by the caller so the count query's client is not held across
    /// this one's await points.
    pub(crate) async fn search_with_client(
        &self,
        client: &deadpool_postgres::Client,
        tenant: &TenantContext,
        query: &SearchQuery,
        total: Option<u64>,
    ) -> StorageResult<SearchResult> {
        self.search_with_client_tie_cap(
            client,
            tenant,
            query,
            total,
            crate::types::DATE_WALK_MAX_TIE_GROUP,
        )
        .await
    }

    /// [`SearchProvider::search`] with the date walk's tie-group cap set by
    /// the caller instead of `DATE_WALK_MAX_TIE_GROUP` (#2731).
    ///
    /// `#[doc(hidden)] pub` only so the integration tests can show the
    /// fallback past the cap without seeding thousands of equal keys.
    #[doc(hidden)]
    pub async fn search_with_date_walk_tie_cap(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
        tie_cap: usize,
    ) -> StorageResult<SearchResult> {
        reject_contained_missing(query)?;
        if query.contained != crate::types::ContainedMode::Off {
            return self.search_contained(tenant, query).await;
        }
        let total = if query.wants_total() {
            Some(self.search_count(tenant, query).await?)
        } else {
            None
        };
        let client = self.get_client().await?;
        self.search_with_client_tie_cap(&client, tenant, query, total, tie_cap)
            .await
    }

    /// The body of [`Self::search_with_client`], with the date walk's
    /// tie-group cap as a parameter.
    async fn search_with_client_tie_cap(
        &self,
        client: &deadpool_postgres::Client,
        tenant: &TenantContext,
        query: &SearchQuery,
        total: Option<u64>,
        tie_cap: usize,
    ) -> StorageResult<SearchResult> {
        reject_unsupported_metadata_modifier(
            query,
            self.supports_native_reverse_chains(tenant, query),
        )?;

        reject_legacy_composites(client, tenant, query, self.index_layout()).await?;

        let tenant_id = tenant.tenant_id().as_str();
        let resource_type = &query.resource_type;

        // Get count with default
        let count = query.count.unwrap_or(100) as usize;

        // Keyset key for cursor pagination. `None` for multi-field sorts, which
        // are returned as a single page rather than paged with an inconsistent
        // keyset.
        let keyset = PostgresQueryBuilder::primary_keyset_key(query);

        // Only honor an inbound cursor when we can build a keyset comparison.
        let cursor = if keyset.is_some() {
            query
                .cursor
                .as_ref()
                .and_then(|c| PageCursor::decode(c).ok())
        } else {
            None
        };

        // Param layout: $1=tenant, $2=type, then (cursor) $3=sort value, $4=id,
        // then the search-filter params.
        let param_offset = if cursor.is_some() { 4 } else { 2 };

        // #2731: an unfiltered sort by one date parameter walks the date
        // index in key order instead of computing the key per resource. `None`
        // means the general statement below serves the page (not eligible, or
        // the index is missing or still building).
        let walked = match query.unfiltered_single_date_sort() {
            Some((directive, desc))
                if keyset.is_some()
                    && matches!(
                        self.index_layout(),
                        super::schema::IndexLayout::Denormalized
                    ) =>
            {
                self.date_walk_rows(
                    client,
                    query,
                    tenant_id,
                    &directive.parameter,
                    desc,
                    cursor.as_ref(),
                    count,
                    tie_cap,
                )
                .await?
            }
            _ => None,
        };

        let search_filter = if !query.parameters.is_empty()
            || query.compartment.is_some()
            || !query.reverse_chains.is_empty()
        {
            self.search_filter(tenant, query, param_offset)?
        } else {
            None
        };
        // v18 fast path: choose page identities before loading resource bodies.
        //
        // The sort key lives on every index row (see `migrate_v16_to_v17`), so a
        // single-parameter search can take its top-n after checking live resource
        // identities and then fetch only the bodies it returns. The general form has to
        // join every match first — 42,927 whole resources for a 21-row page on
        // the benchmark dataset — because the planner cannot estimate a range
        // predicate whose selectivity is conditional on `param_name`.
        //
        // A version-restricted search (#2254) takes the general statement:
        // the fast path picks its page from `search_index`, which carries no
        // FHIR version, before it reaches `resources`.
        let fast_index_pred = if query.fhir_version.is_some() {
            None
        } else {
            fast_index_pred(
                query,
                search_filter.as_ref().map(|f| f.sql.as_str()),
                self.index_layout(),
            )
        };
        let version_clause = fhir_version_clause(query, "fhir_version");

        let filter_clause = search_filter
            .as_ref()
            .map(|f| format!(" AND ({})", f.sql))
            .unwrap_or_default();
        let search_params = search_filter.map(|f| f.params).unwrap_or_default();

        // SELECT the sort key alongside the row so the next cursor can be built.
        let select_cols = match &keyset {
            Some(k) => format!(
                "id, version_id, data, last_updated, fhir_version, {} AS sort_key",
                k.expr
            ),
            None => "id, version_id, data, last_updated, fhir_version".to_string(),
        };

        // ORDER BY for the first-page / offset paths.
        let order_by = if query.sort.is_empty() {
            "ORDER BY last_updated DESC, id ASC".to_string()
        } else {
            PostgresQueryBuilder::build_order_by(query)
        };

        let general_page_sql = || {
            if let (Some(cursor), Some(k)) = (&cursor, &keyset) {
                let backward = cursor.direction() == CursorDirection::Previous;
                let (condition, order) =
                    keyset_page_clauses(k, "id", cursor_value_is_null(cursor), backward);
                let sql = format!(
                    "SELECT {cols} FROM resources \
                 WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE{version_clause}{filter} \
                 AND {condition} \
                 ORDER BY {order} LIMIT {lim}",
                    cols = select_cols,
                    filter = filter_clause,
                    lim = count + 1,
                );
                // Backward: the placeholder is replaced by the extra-row check below.
                (sql, !backward)
            } else if let Some(offset) = query.offset {
                let sql = format!(
                    "SELECT {cols} FROM resources \
                 WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE{version_clause}{filter} \
                 {order} LIMIT {lim} OFFSET {off}",
                    cols = select_cols,
                    filter = filter_clause,
                    order = order_by,
                    lim = count + 1,
                    off = offset,
                );
                (sql, offset > 0)
            } else {
                let sql = format!(
                    "SELECT {cols} FROM resources \
                 WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE{version_clause}{filter} \
                 {order} LIMIT {lim}",
                    cols = select_cols,
                    filter = filter_clause,
                    order = order_by,
                    lim = count + 1,
                );
                (sql, false)
            }
        };

        // The per-statement eligibility probe is redundant when a cached fact
        // says the searched parameter has no NULL-`last_updated` rows; see
        // `null_timestamp_facts`. Any doubt keeps the probe.
        let skip_eligibility_probe = match fast_index_pred.as_deref() {
            Some(pred) if super::null_timestamp_facts::enabled() => {
                match super::null_timestamp_facts::param_name_of(pred) {
                    Some(param) => {
                        super::null_timestamp_facts::param_has_no_null_rows(
                            client,
                            tenant_id,
                            resource_type,
                            &param,
                        )
                        .await
                    }
                    None => false,
                }
            }
            _ => false,
        };

        // Index eligibility and candidate selection share one database snapshot.
        let (sql, has_previous) = if walked.is_some() {
            // The walk has its rows already; only the page flag is needed.
            let has_previous = match &cursor {
                Some(c) => c.direction() != CursorDirection::Previous,
                None => query.offset.unwrap_or(0) > 0,
            };
            (String::new(), has_previous)
        } else if let Some(pred) = &fast_index_pred {
            // Eligible sorts share the non-null `last_updated` keyset. Apply
            // the same boundary to index identities, retaining the bind layout.
            let backward = cursor
                .as_ref()
                .is_some_and(|c| c.direction() == CursorDirection::Previous);
            // `fast_index_pred` admits only the default order and a lone
            // descending `_lastUpdated`, whose tiebreak is `id ASC` forward
            // (#2603), so the hard-coded first-page order and `outer_order`
            // below agree with `keyset_page_clauses`.
            debug_assert!(keyset.as_ref().is_some_and(|k| {
                k.tiebreak_against_key
                    && k.direction == crate::types::SortDirection::Descending
                    && k.forward_id_ascending()
            }));
            let (boundary, order) = if let (Some(cursor), Some(k)) = (&cursor, &keyset) {
                let (condition, order) =
                    keyset_page_clauses(k, "resource_id", cursor_value_is_null(cursor), backward);
                (format!(" AND {condition}"), order)
            } else {
                (
                    String::new(),
                    "last_updated DESC, resource_id ASC".to_string(),
                )
            };
            // A valid cursor takes precedence over an offset, as on the general
            // path. Nonzero offsets still bypass the statement cache below.
            let offset = if cursor.is_none() {
                query
                    .offset
                    .map(|n| format!(" OFFSET {n}"))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let outer_order = if backward {
                "sort_key ASC, id DESC"
            } else {
                "sort_key DESC, id ASC"
            };
            // Gate the ordered scan on the predicate matching anything at all;
            // see `open_range_needs_empty_guard`. The subquery is uncorrelated,
            // so it is an InitPlan run once against the value-first index, and
            // its unqualified column references bind to its own `g`.
            let guard = if open_range_needs_empty_guard(query) {
                format!(
                    " AND EXISTS (SELECT 1 FROM search_index g \
                                  WHERE g.tenant_id = $1 AND g.resource_type = $2 AND {pred})"
                )
            } else {
                String::new()
            };
            // NULL timestamps are outside the denormalized ordering invariant
            // (normal contained memberships carry NULL). Probe that timestamp
            // range using the same predicate, rather than scanning all contained
            // rows of the tenant, and materialize only the eligibility boolean.
            //
            // There is deliberately no `EXISTS (... resources ... is_deleted =
            // FALSE)` inside the pre-`LIMIT` subquery: the outer join to
            // `resources` already filters `is_deleted = FALSE`, and every path
            // that sets `is_deleted` (soft delete in `storage.rs`/`transaction.rs`)
            // or removes a resource (`purge`, `purge_all`, tenant purge) deletes
            // the resource's `search_index` rows in the same transaction, so the
            // candidate set holds no deleted resources. The per-candidate probe
            // cost one `resources_pkey` lookup per matching row. Orphaned index
            // rows (which no HFS write path creates, but a restored dump or a
            // hand-edited database can) are still handled: the join is a
            // `LEFT JOIN` whose `ON` carries `is_deleted = FALSE`, so a dead
            // candidate surfaces as a row with `needs_fallback = TRUE` and the
            // caller re-runs the page with the general statement.
            let sql = fast_path_sql(&FastPathParts {
                pred,
                guard: &guard,
                boundary: &boundary,
                order: &order,
                offset: &offset,
                outer_order,
                limit: count + 1,
                with_probe: !skip_eligibility_probe,
            });
            let has_previous = if cursor.is_some() {
                !backward
            } else {
                query.offset.unwrap_or(0) > 0
            };
            (sql, has_previous)
        } else {
            general_page_sql()
        };

        // Build parameter list for binding.
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = vec![
            Box::new(tenant_id.to_string()),
            Box::new(resource_type.to_string()),
        ];
        if let (Some(cursor), Some(k)) = (&cursor, &keyset) {
            Self::bind_cursor_value(&mut params, k.kind, k.nullable, cursor)?;
            params.push(Box::new(cursor.resource_id().to_string()));
        }
        for param in &search_params {
            match param {
                SqlParam::Text(s) => params.push(Box::new(s.clone())),
                SqlParam::TextArray(ids) => params.push(Box::new(ids.clone())),
                SqlParam::Float(f) => params.push(Box::new(*f)),
                SqlParam::Integer(i) => params.push(Box::new(*i)),
                SqlParam::Bool(b) => params.push(Box::new(*b)),
                SqlParam::Timestamp(dt) => params.push(Box::new(*dt)),
                SqlParam::Null => params.push(Box::new(Option::<String>::None)),
            }
        }
        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let mut rows = match walked {
            Some(rows) => rows,
            None => if statement_is_reusable(query) {
                query_dyn_cached(client, &sql, &param_refs).await
            } else {
                client.query(&sql, &param_refs).await
            }
            .or_query_error("Failed to execute search")?,
        };
        // Matching NULL timestamps cannot safely participate in index ordering.
        // Contained memberships normally carry NULL under their parent's identity.
        // The same-statement sentinel preserves unique parent identities and
        // contained-only matches even when CRUD changes the representation.
        if fast_index_pred.is_some() && rows.iter().any(|row| row.get::<_, bool>(6)) {
            let (sql, _) = general_page_sql();
            rows = if statement_is_reusable(query) {
                query_dyn_cached(client, &sql, &param_refs).await
            } else {
                client.query(&sql, &param_refs).await
            }
            .or_query_error("Failed to execute search fallback")?;
        }

        // Parse rows, capturing the sort key for cursor construction.
        let mut parsed: Vec<(StoredResource, Option<CursorValue>)> = Vec::new();
        for row in &rows {
            let id: String = row.get(0);
            let version_id: String = row.get(1);
            let json_data: serde_json::Value = row.get(2);
            let last_updated: chrono::DateTime<Utc> = row.get(3);
            let fhir_version_str: String = row.get(4);
            let sort_key = keyset
                .as_ref()
                .map(|k| Self::read_cursor_value(row, 5, k.kind));

            let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);
            let resource = StoredResource::from_storage(
                resource_type.clone(),
                id,
                version_id,
                tenant.tenant_id().clone(),
                json_data,
                last_updated,
                last_updated,
                None,
                fhir_version,
            );
            parsed.push((resource, sort_key));
        }

        let backward = cursor
            .as_ref()
            .is_some_and(|c| c.direction() == CursorDirection::Previous);

        // We fetched one extra to detect a further page.
        // Backward: rows arrive in reversed order, so the extra row is also the
        // last one fetched but it is the *farthest* from the cursor — it belongs to
        // page N-2, not to the page we return — and it proves a previous page. It
        // must be dropped before `reverse()` restores the sort order. See #1079
        // and the Elasticsearch `backward` branch (#1015).
        let (has_next, has_previous) = if backward {
            let has_previous = parsed.len() > count;
            if has_previous {
                parsed.pop();
            }
            parsed.reverse();
            (!parsed.is_empty(), has_previous)
        } else {
            let has_next = parsed.len() > count;
            if has_next {
                parsed.pop();
            }
            (has_next, has_previous)
        };

        // A sort with no keyset (multi-field) pages by offset, which is what
        // the REST layer's `next` link falls back to without a cursor. A
        // cursor minted here would be ignored on the way back in and return
        // the first page again (#1606, as MongoDB since #1058).
        let next_cursor = if has_next && keyset.is_some() {
            parsed.last().map(|(r, sk)| {
                PageCursor::new(vec![sk.clone().unwrap_or(CursorValue::Null)], r.id()).encode()
            })
        } else {
            None
        };
        let previous_cursor = if has_previous && keyset.is_some() {
            parsed.first().map(|(r, sk)| {
                PageCursor::previous(vec![sk.clone().unwrap_or(CursorValue::Null)], r.id()).encode()
            })
        } else {
            None
        };

        let resources: Vec<StoredResource> = parsed.into_iter().map(|(r, _)| r).collect();

        // `total` was computed up-front (before acquiring `client`) to avoid
        // holding a non-Send guard across the count query's await.
        let page_info = PageInfo {
            next_cursor,
            previous_cursor,
            total,
            has_next,
            has_previous,
        };
        let page = Page::new(resources, page_info);

        Ok(SearchResult {
            resources: page,
            included: Vec::new(),
            total,
            scores: Default::default(),
        })
    }
}

#[async_trait]
impl SearchProvider for PostgresBackend {
    fn supports_native_reverse_chains(&self, tenant: &TenantContext, query: &SearchQuery) -> bool {
        #[cfg(feature = "R4")]
        {
            if self.config().fhir_version != FhirVersion::R4
                || self.index_layout() != super::schema::IndexLayout::Denormalized
            {
                return false;
            }
            let registry = self.search_param_registry(tenant);
            native_patient_code_token(query, &registry.read()).is_some()
        }
        #[cfg(not(feature = "R4"))]
        {
            let _ = (tenant, query);
            false
        }
    }
    async fn search(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<SearchResult> {
        reject_contained_missing(query)?;
        reject_unsupported_metadata_modifier(
            query,
            self.supports_native_reverse_chains(tenant, query),
        )?;

        // `_contained` search uses a dedicated path (different index columns and
        // heterogeneous result types); standard search handles `_contained=false`.
        // This is the only entry point into that path, so the gate above is not
        // repeated inside `search_contained` itself.
        if query.contained != crate::types::ContainedMode::Off {
            return self.search_contained(tenant, query).await;
        }

        // Populate Bundle.total only when the client asked for it
        // (`_total=accurate|estimate`). Computed up-front so the count query's
        // client is not held across the main query's await points.
        let total = if query.wants_total() {
            Some(self.search_count(tenant, query).await?)
        } else {
            None
        };

        let client = self.get_client().await?;
        self.search_with_client(&client, tenant, query, total).await
    }

    async fn search_ids(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<Page<String>> {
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

        reject_contained_missing(query)?;
        reject_unsupported_metadata_modifier(
            query,
            self.supports_native_reverse_chains(tenant, query),
        )?;
        let client = self.get_client().await?;
        reject_legacy_composites(&client, tenant, query, self.index_layout()).await?;
        let tenant_id = tenant.tenant_id().as_str();
        let resource_type = &query.resource_type;
        let param_offset = if cursor.is_some() { 4 } else { 2 };
        let search_filter = if !query.parameters.is_empty() {
            PostgresQueryBuilder::build_search_query_for(query, param_offset, self.index_layout())?
        } else {
            None
        };
        let filter_clause = search_filter
            .as_ref()
            .map(|fragment| format!(" AND ({})", fragment.sql))
            .unwrap_or_default();
        let search_params = search_filter
            .map(|fragment| fragment.params)
            .unwrap_or_default();
        let cursor_clause = if cursor.is_some() {
            // The leading `last_updated <= $3` is implied by the `OR`; it only
            // gives the planner a range to seek to on `idx_resources_search`
            // instead of filtering every row before the cursor (same shape as
            // the descending keyset in `keyset_page_clauses`).
            " AND (last_updated <= $3 AND (last_updated < $3 OR (last_updated = $3 AND id > $4)))"
        } else {
            ""
        };
        let count = query.count.unwrap_or(100) as usize;
        let version_clause = fhir_version_clause(query, "fhir_version");
        let sql = format!(
            "SELECT id, last_updated FROM resources \
             WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE{version_clause}{filter_clause}{cursor_clause} \
             ORDER BY last_updated DESC, id ASC LIMIT {}",
            count + 1
        );
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = vec![
            Box::new(tenant_id.to_string()),
            Box::new(resource_type.to_string()),
        ];
        if let Some(cursor) = &cursor {
            Self::bind_cursor_value(&mut params, SortValueKind::Timestamp, false, cursor)?;
            params.push(Box::new(cursor.resource_id().to_string()));
        }
        for param in &search_params {
            match param {
                SqlParam::Text(value) => params.push(Box::new(value.clone())),
                SqlParam::TextArray(ids) => params.push(Box::new(ids.clone())),
                SqlParam::Float(value) => params.push(Box::new(*value)),
                SqlParam::Integer(value) => params.push(Box::new(*value)),
                SqlParam::Bool(value) => params.push(Box::new(*value)),
                SqlParam::Timestamp(value) => params.push(Box::new(*value)),
                SqlParam::Null => params.push(Box::new(Option::<String>::None)),
            }
        }
        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|param| param.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();
        let rows = query_dyn_cached(&client, &sql, &param_refs)
            .await
            .or_query_error("Failed to execute id-only search")?;
        let mut rows: Vec<(String, chrono::DateTime<Utc>)> =
            rows.iter().map(|row| (row.get(0), row.get(1))).collect();
        let has_next = rows.len() > count;
        if has_next {
            rows.pop();
        }
        let has_previous = cursor.is_some();
        let next_cursor = if has_next {
            rows.last().map(|(id, updated)| {
                PageCursor::new(vec![CursorValue::String(updated.to_rfc3339())], id).encode()
            })
        } else {
            None
        };
        let previous_cursor = if has_previous {
            rows.first().map(|(id, updated)| {
                PageCursor::previous(vec![CursorValue::String(updated.to_rfc3339())], id).encode()
            })
        } else {
            None
        };
        Ok(Page::new(
            rows.into_iter().map(|(id, _)| id).collect(),
            PageInfo {
                next_cursor,
                previous_cursor,
                total: None,
                has_next,
                has_previous,
            },
        ))
    }

    async fn search_count(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<u64> {
        reject_contained_missing(query)?;
        reject_unsupported_metadata_modifier(
            query,
            self.supports_native_reverse_chains(tenant, query),
        )?;

        // Under `_contained` the count is of what `search` returns (#1383),
        // not of the top-level resources matching the same criteria.
        if query.contained != crate::types::ContainedMode::Off {
            let plan = self.contained_plan(tenant, query).await?;
            return Ok(plan.top_total + plan.keys.len() as u64);
        }

        let client = self.get_client().await?;
        reject_legacy_composites(&client, tenant, query, self.index_layout()).await?;
        let tenant_id = tenant.tenant_id().as_str();
        let resource_type = &query.resource_type;
        let version_clause = fhir_version_clause(query, "fhir_version");

        let (sql, params): (
            String,
            Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>>,
        ) = if !query.parameters.is_empty()
            || query.compartment.is_some()
            || !query.reverse_chains.is_empty()
        {
            let filter = if query.parameters.is_empty()
                && self.supports_native_reverse_chains(tenant, query)
            {
                let registry = self.search_param_registry(tenant);
                let (system, code) = native_patient_code_token(query, &registry.read())
                    .ok_or(StorageError::Search(SearchError::ReverseChainNotSupported))?;
                // Count already binds tenant at $1 and resource type at $2.
                Some(native_patient_code_count_predicate(&system, &code, 2, 1))
            } else {
                self.search_filter(tenant, query, 2)?
            };

            let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = vec![
                Box::new(tenant_id.to_string()),
                Box::new(resource_type.to_string()),
            ];

            if let Some(ref fragment) = filter {
                for param in &fragment.params {
                    match param {
                        SqlParam::Text(s) => params.push(Box::new(s.clone())),
                        SqlParam::TextArray(ids) => params.push(Box::new(ids.clone())),
                        SqlParam::Float(f) => params.push(Box::new(*f)),
                        SqlParam::Integer(i) => params.push(Box::new(*i)),
                        SqlParam::Bool(b) => params.push(Box::new(*b)),
                        SqlParam::Timestamp(dt) => params.push(Box::new(*dt)),
                        SqlParam::Null => params.push(Box::new(Option::<String>::None)),
                    }
                }

                let sql = format!(
                    "SELECT COUNT(*) FROM resources WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE{version_clause} AND ({})",
                    fragment.sql
                );
                (sql, params)
            } else if self.has_fast_type_counts() {
                let sql = super::schema::fast_type_count_scalar_sql(&format!(
                    "tenant_id = $1 AND resource_type = $2{version_clause}"
                ));
                (sql, params)
            } else {
                let sql = format!(
                    "SELECT COUNT(*) FROM resources WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE{version_clause}"
                );
                (sql, params)
            }
        } else if self.has_fast_type_counts() {
            let sql = super::schema::fast_type_count_scalar_sql(&format!(
                "tenant_id = $1 AND resource_type = $2{version_clause}"
            ));
            let params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = vec![
                Box::new(tenant_id.to_string()),
                Box::new(resource_type.to_string()),
            ];
            (sql, params)
        } else {
            let sql = format!(
                "SELECT COUNT(*) FROM resources WHERE tenant_id = $1 AND resource_type = $2 AND is_deleted = FALSE{version_clause}"
            );
            let params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = vec![
                Box::new(tenant_id.to_string()),
                Box::new(resource_type.to_string()),
            ];
            (sql, params)
        };

        let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
            .iter()
            .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
            .collect();

        // No pagination-dependent `LIMIT`/`OFFSET`: the text varies only by
        // predicate shape and inlined `param_name`, so it is unconditionally
        // reusable (the broad native count's candidate cap is constant).
        let row = query_one_dyn_cached(&client, &sql, &param_refs)
            .await
            .or_query_error("Failed to count resources")?;

        // `COUNT(*)` is never negative; the clamp is for the opt-in counter
        // sum, as in the other `resource_type_counts` reads.
        let count: i64 = row.get(0);
        Ok(count.max(0) as u64)
    }

    /// Returns the query-resolution cache. Guarded index writes derive their
    /// definitions from persisted SearchParameters under the tenant gate.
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

    /// Every parameter except a `special` one the query builder builds no
    /// condition for, which `search` refuses with `400` rather than widen the
    /// result (#2508): `near`, and from R5 `contains`, `section-text` and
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

#[async_trait]
impl MultiTypeSearchProvider for PostgresBackend {
    async fn search_multi(
        &self,
        tenant: &TenantContext,
        resource_types: &[&str],
        query: &SearchQuery,
    ) -> StorageResult<SearchResult> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        let count = query.count.unwrap_or(100) as usize;
        let offset = query.offset.unwrap_or(0) as usize;

        // Build the type filter
        let type_filter = if resource_types.is_empty() {
            String::new()
        } else {
            let types: Vec<String> = resource_types
                .iter()
                .map(|t| sql_string_literal(t))
                .collect();
            format!(" AND resource_type IN ({})", types.join(", "))
        };

        let sql = format!(
            "SELECT resource_type, id, version_id, data, last_updated, fhir_version FROM resources
             WHERE tenant_id = $1 AND is_deleted = FALSE{}
             ORDER BY last_updated DESC, id DESC
             LIMIT {} OFFSET {}",
            type_filter,
            count + 1,
            offset
        );

        // Same `OFFSET` reservation as `search`; the type list is inlined but is
        // bounded by the resource types a client can name.
        let rows = if offset == 0 {
            query_dyn_cached(&client, &sql, &[&tenant_id]).await
        } else {
            client.query(&sql, &[&tenant_id]).await
        }
        .or_query_error("Failed to execute multi-type search")?;

        let mut resources = Vec::new();
        for row in &rows {
            let res_type: String = row.get(0);
            let id: String = row.get(1);
            let version_id: String = row.get(2);
            let json_data: serde_json::Value = row.get(3);
            let last_updated: chrono::DateTime<Utc> = row.get(4);
            let fhir_version_str: String = row.get(5);

            let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

            let resource = StoredResource::from_storage(
                res_type,
                id,
                version_id,
                tenant.tenant_id().clone(),
                json_data,
                last_updated,
                last_updated,
                None,
                fhir_version,
            );

            resources.push(resource);
        }

        let has_next = resources.len() > count;
        if has_next {
            resources.pop();
        }

        let page_info = PageInfo {
            next_cursor: None,
            previous_cursor: None,
            total: None,
            has_next,
            has_previous: offset > 0,
        };

        Ok(SearchResult {
            resources: Page::new(resources, page_info),
            included: Vec::new(),
            total: None,
            scores: Default::default(),
        })
    }
}

#[async_trait]
impl IncludeProvider for PostgresBackend {
    /// Delegates to the shared, registry-driven resolver so `_include` (and
    /// `:iterate`) follows the same search-parameter definitions (with FHIRPath
    /// expression evaluation) used elsewhere; Postgres does not resolve
    /// includes inline in `search()`.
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
impl RevincludeProvider for PostgresBackend {
    async fn resolve_revincludes(
        &self,
        tenant: &TenantContext,
        resources: &[StoredResource],
        revincludes: &[IncludeDirective],
    ) -> StorageResult<Vec<StoredResource>> {
        if resources.is_empty() || revincludes.is_empty() {
            return Ok(Vec::new());
        }

        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();

        let mut included = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();

        for revinclude in revincludes {
            let mut reference_values: Vec<String> = Vec::new();
            for resource in resources {
                reference_values.push(format!("{}/{}", resource.resource_type(), resource.id()));
                reference_values.push(resource.id().to_string());
            }

            if reference_values.is_empty() {
                continue;
            }

            // Use the search index to find resources referencing our results
            let placeholders: Vec<String> = (0..reference_values.len())
                .map(|i| format!("${}", i + 3))
                .collect();

            let sql = format!(
                "SELECT DISTINCT r.id, r.version_id, r.data, r.last_updated, r.fhir_version
                 FROM resources r
                 INNER JOIN search_index si ON r.tenant_id = si.tenant_id
                    AND r.resource_type = si.resource_type
                    AND r.id = si.resource_id
                 WHERE r.tenant_id = $1 AND r.resource_type = $2 AND r.is_deleted = FALSE
                 AND si.param_name = {0}
                 AND (si.value_reference IN ({1}) OR si.value_reference_target IN ({1}))",
                sql_string_literal(&revinclude.search_param),
                placeholders.join(", ")
            );

            let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = vec![
                Box::new(tenant_id.to_string()),
                Box::new(revinclude.source_type.clone()),
            ];
            for rv in &reference_values {
                params.push(Box::new(rv.clone()));
            }

            let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
                .iter()
                .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
                .collect();

            // Deliberately NOT cached. `placeholders` has one entry per
            // reference value, and there are two per resource on the page, so
            // the statement text is a function of the page's size — up to 2,000
            // placeholders, a distinct text for every page width a client asks
            // for, and a large one. That is precisely the unbounded key the
            // statement cache must not be fed. It also runs once per search
            // rather than once per result, so there is little to win.
            let rows = client
                .query(&sql, &param_refs)
                .await
                .or_query_error("Failed to execute revinclude query")?;

            for row in &rows {
                let id: String = row.get(0);
                let version_id: String = row.get(1);
                let json_data: serde_json::Value = row.get(2);
                let last_updated: chrono::DateTime<Utc> = row.get(3);
                let fhir_version_str: String = row.get(4);

                let resource_key = format!("{}/{}", revinclude.source_type, id);
                if seen_ids.contains(&resource_key) {
                    continue;
                }
                seen_ids.insert(resource_key);

                let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                    .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

                let resource = StoredResource::from_storage(
                    &revinclude.source_type,
                    id,
                    version_id,
                    tenant.tenant_id().clone(),
                    json_data,
                    last_updated,
                    last_updated,
                    None,
                    fhir_version,
                );

                included.push(resource);
            }
        }

        Ok(included)
    }
}

#[async_trait]
impl TextSearchProvider for PostgresBackend {
    async fn search_text(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        text: &str,
        pagination: &Pagination,
    ) -> StorageResult<SearchResult> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let count = pagination.count as usize;

        // Use PostgreSQL native FTS with tsvector/tsquery
        let sql = format!(
            "SELECT r.id, r.version_id, r.data, r.last_updated, r.fhir_version,
                    ts_rank(fts.narrative_tsvector, plainto_tsquery('english', $3)) AS rank
             FROM resources r
             INNER JOIN resource_fts fts ON r.tenant_id = fts.tenant_id
                AND r.resource_type = fts.resource_type AND r.id = fts.resource_id
             WHERE r.tenant_id = $1 AND r.resource_type = $2 AND r.is_deleted = FALSE
             AND fts.narrative_tsvector @@ plainto_tsquery('english', $3)
             ORDER BY rank DESC, r.last_updated DESC
             LIMIT {}",
            count + 1
        );

        let rows = query_dyn_cached(&client, &sql, &[&tenant_id, &resource_type, &text])
            .await
            .or_query_error("Failed to execute text search")?;

        let mut resources = Vec::new();
        for row in &rows {
            let id: String = row.get(0);
            let version_id: String = row.get(1);
            let json_data: serde_json::Value = row.get(2);
            let last_updated: chrono::DateTime<Utc> = row.get(3);
            let fhir_version_str: String = row.get(4);

            let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

            resources.push(StoredResource::from_storage(
                resource_type,
                id,
                version_id,
                tenant.tenant_id().clone(),
                json_data,
                last_updated,
                last_updated,
                None,
                fhir_version,
            ));
        }

        let has_next = resources.len() > count;
        if has_next {
            resources.pop();
        }

        let page_info = PageInfo {
            next_cursor: None,
            previous_cursor: None,
            total: None,
            has_next,
            has_previous: false,
        };

        Ok(SearchResult {
            resources: Page::new(resources, page_info),
            included: Vec::new(),
            total: None,
            scores: Default::default(),
        })
    }

    async fn search_content(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        content: &str,
        pagination: &Pagination,
    ) -> StorageResult<SearchResult> {
        let client = self.get_client().await?;
        let tenant_id = tenant.tenant_id().as_str();
        let count = pagination.count as usize;

        // Use content_tsvector for _content search
        let sql = format!(
            "SELECT r.id, r.version_id, r.data, r.last_updated, r.fhir_version,
                    ts_rank(fts.content_tsvector, plainto_tsquery('english', $3)) AS rank
             FROM resources r
             INNER JOIN resource_fts fts ON r.tenant_id = fts.tenant_id
                AND r.resource_type = fts.resource_type AND r.id = fts.resource_id
             WHERE r.tenant_id = $1 AND r.resource_type = $2 AND r.is_deleted = FALSE
             AND fts.content_tsvector @@ plainto_tsquery('english', $3)
             ORDER BY rank DESC, r.last_updated DESC
             LIMIT {}",
            count + 1
        );

        let rows = query_dyn_cached(&client, &sql, &[&tenant_id, &resource_type, &content])
            .await
            .or_query_error("Failed to execute content search")?;

        let mut resources = Vec::new();
        for row in &rows {
            let id: String = row.get(0);
            let version_id: String = row.get(1);
            let json_data: serde_json::Value = row.get(2);
            let last_updated: chrono::DateTime<Utc> = row.get(3);
            let fhir_version_str: String = row.get(4);

            let fhir_version = FhirVersion::from_storage(&fhir_version_str)
                .unwrap_or_else(helios_fhir::FhirVersion::default_enabled);

            resources.push(StoredResource::from_storage(
                resource_type,
                id,
                version_id,
                tenant.tenant_id().clone(),
                json_data,
                last_updated,
                last_updated,
                None,
                fhir_version,
            ));
        }

        let has_next = resources.len() > count;
        if has_next {
            resources.pop();
        }

        let page_info = PageInfo {
            next_cursor: None,
            previous_cursor: None,
            total: None,
            has_next,
            has_previous: false,
        };

        Ok(SearchResult {
            resources: Page::new(resources, page_info),
            included: Vec::new(),
            total: None,
            scores: Default::default(),
        })
    }
}

/// Finds the `contained[]` entry with the given local `id` in a container's
/// content.
fn extract_contained_resource(
    content: &serde_json::Value,
    local_id: &str,
) -> Option<serde_json::Value> {
    content
        .get("contained")?
        .as_array()?
        .iter()
        .find(|e| e.get("id").and_then(|v| v.as_str()) == Some(local_id))
        .cloned()
}

/// Builds a `StoredResource` for a contained resource, inheriting the
/// container's version/tenant/timestamps. Used for `_containedType=contained`.
fn build_contained_stored(
    container: &StoredResource,
    contained_type: &str,
    local_id: &str,
    content: serde_json::Value,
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

// Contained (`_contained`) search.
impl PostgresBackend {
    /// Executes a `_contained=true|both` search. See the SQLite backend's
    /// `search_contained` for the shared semantics: matches contained resources
    /// of `query.resource_type` via the `is_contained` index rows, returns the
    /// containers (default) or the contained resources (`_containedType=contained`),
    /// and for `both` lists top-level matches first. Paginated by
    /// `_offset`/`_count` (no keyset cursor) over the result list
    /// [`Self::contained_plan`] describes, so `_total`, `search_count` and
    /// every page agree (#1383). Only the requested window is materialized.
    async fn search_contained(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<SearchResult> {
        use crate::types::ContainedReturn;

        let contained_type = query.resource_type.as_str();
        let count = query.count.unwrap_or(100) as usize;
        let offset = query.offset.unwrap_or(0) as u64;
        let plan = self.contained_plan(tenant, query).await?;

        // Top-level matches (`_contained=both`) come first.
        let mut items: Vec<StoredResource> = Vec::new();
        if let Some(top_query) = &plan.top_query {
            if offset < plan.top_total {
                let mut page_query = top_query.clone();
                page_query.offset = Some(offset as u32);
                page_query.count = Some(count as u32);
                items = self.search(tenant, &page_query).await?.resources.items;
                items.truncate(count);
            }
        }

        let skip = offset.saturating_sub(plan.top_total) as usize;
        let room = count.saturating_sub(items.len());
        for (ctype, cid, local) in plan.keys.iter().skip(skip).take(room) {
            let Some(container) = self.read(tenant, ctype, cid).await? else {
                continue;
            };
            match (query.contained_return, local) {
                (ContainedReturn::Contained, Some(local_id)) => {
                    if let Some(c) = extract_contained_resource(container.content(), local_id) {
                        items.push(build_contained_stored(
                            &container,
                            contained_type,
                            local_id,
                            c,
                        ));
                    }
                }
                _ => items.push(container),
            }
        }

        let mut result = SearchResult::new(Page::new(items, PageInfo::end()));
        if query.wants_total() {
            result = result.with_total(plan.top_total + plan.keys.len() as u64);
        }
        Ok(result)
    }

    /// The result list of a `_contained=true|both` search, unmaterialized:
    /// `top_total` top-level matches (`both` only, served by `top_query`)
    /// followed by `keys`, one per contained match — a container
    /// (`_containedType=container`, local id `None`) or a contained resource —
    /// in a stable order. A container that is itself a top-level match is
    /// listed once, in the top-level part. A contained resource never is one:
    /// its local id may equal a top-level resource's id without being it.
    async fn contained_plan(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<ContainedPlan> {
        use crate::types::{ContainedMode, ContainedReturn, SearchParamType, SearchParameter};

        {
            let client = self.get_client().await?;
            reject_legacy_composites(&client, tenant, query, self.index_layout()).await?;
        }

        let mut keys = self.contained_matches(tenant, query).await?;
        if query.contained_return == ContainedReturn::Container {
            for key in &mut keys {
                key.2 = None;
            }
        } else {
            keys.retain(|key| key.2.is_some());
        }
        // A stable order to page over, one key per result.
        keys.sort();
        keys.dedup();

        if query.contained != ContainedMode::Both {
            return Ok(ContainedPlan {
                top_query: None,
                top_total: 0,
                keys,
            });
        }

        let mut top_query = query.clone();
        top_query.contained = ContainedMode::Off;
        top_query.contained_return = ContainedReturn::Container;
        let top_total = self.search_count(tenant, &top_query).await?;

        if query.contained_return == ContainedReturn::Container {
            let same_type: Vec<&str> = keys
                .iter()
                .filter(|key| key.0 == query.resource_type)
                .map(|key| key.1.as_str())
                .collect();
            let mut also_top_level: HashSet<String> = HashSet::new();
            for chunk in same_type.chunks(500) {
                let mut among = top_query.clone();
                among.parameters.push(SearchParameter {
                    name: "_id".to_string(),
                    param_type: SearchParamType::Token,
                    values: chunk
                        .iter()
                        .map(|id| crate::types::SearchValue::eq(*id))
                        .collect(),
                    ..Default::default()
                });
                among.count = Some(chunk.len() as u32);
                among.offset = None;
                among.cursor = None;
                among.total = None;
                among.includes.clear();
                let found = self.search(tenant, &among).await?;
                also_top_level.extend(found.resources.items.iter().map(|r| r.id().to_string()));
            }
            keys.retain(|key| !(key.0 == query.resource_type && also_top_level.contains(&key.1)));
        }

        Ok(ContainedPlan {
            top_query: Some(top_query),
            top_total,
            keys,
        })
    }

    /// Resolves the contained matches of `query` →
    /// `(container_type, container_id, local_id)`, unordered.
    async fn contained_matches(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<Vec<(String, String, Option<String>)>> {
        let tenant_id = tenant.tenant_id().as_str();
        let contained_type = query.resource_type.as_str();
        let matches: Vec<(String, String, Option<String>)> =
            match PostgresQueryBuilder::build_contained(query)? {
                Some(fragment) => {
                    let client = self.get_client().await?;
                    let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = vec![
                        Box::new(tenant_id.to_string()),
                        Box::new(contained_type.to_string()),
                    ];
                    for param in &fragment.params {
                        match param {
                            SqlParam::Text(s) => params.push(Box::new(s.clone())),
                            SqlParam::TextArray(ids) => params.push(Box::new(ids.clone())),
                            SqlParam::Float(f) => params.push(Box::new(*f)),
                            SqlParam::Integer(i) => params.push(Box::new(*i)),
                            SqlParam::Bool(b) => params.push(Box::new(*b)),
                            SqlParam::Timestamp(dt) => params.push(Box::new(*dt)),
                            SqlParam::Null => params.push(Box::new(Option::<String>::None)),
                        }
                    }
                    let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
                        .iter()
                        .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
                        .collect();
                    // A version-restricted search (#2254) keeps the contained
                    // matches whose live container is stored under that version.
                    let sql = match query.stored_fhir_version() {
                        Some(version) => format!(
                            "SELECT m.resource_type, m.resource_id, m.contained_local_id \
                             FROM ({}) m WHERE EXISTS (SELECT 1 FROM resources r \
                             WHERE r.tenant_id = $1 AND r.resource_type = m.resource_type \
                             AND r.id = m.resource_id AND r.is_deleted = FALSE \
                             AND r.fhir_version = '{version}')",
                            fragment.sql
                        ),
                        None => fragment.sql.clone(),
                    };
                    let rows = query_dyn_cached(&client, &sql, &param_refs)
                        .await
                        .or_query_error("Failed to execute contained query")?;
                    rows.iter()
                        .map(|row| {
                            (
                                row.get::<_, String>(0),
                                row.get::<_, String>(1),
                                row.get::<_, Option<String>>(2),
                            )
                        })
                        .collect()
                }
                None => Vec::new(),
            };
        Ok(matches)
    }
}

/// See [`PostgresBackend::contained_plan`].
struct ContainedPlan {
    top_query: Option<SearchQuery>,
    top_total: u64,
    keys: Vec<(String, String, Option<String>)>,
}

/// A `_cursor` that decoded but carries a sort value of the wrong type for its
/// sort key. A client-crafted bad request (400), not a server fault (#1120).
pub(super) fn invalid_cursor(cursor: &PageCursor) -> StorageError {
    StorageError::Search(SearchError::InvalidCursor {
        cursor: cursor.encode(),
    })
}

// Helper methods for search implementations
impl PostgresBackend {
    /// Whether `index` exists and is fully built. A `CREATE INDEX CONCURRENTLY`
    /// in progress, or a failed one, leaves it invalid; the planner would not
    /// use it, and the walk would degrade to a scan of the whole parameter.
    async fn date_walk_index_is_usable(
        client: &deadpool_postgres::Client,
        index: &str,
    ) -> StorageResult<bool> {
        let rows = query_dyn_cached(
            client,
            "SELECT COALESCE((SELECT i.indisvalid AND i.indisready FROM pg_index i \
             WHERE i.indexrelid = to_regclass($1::text)), FALSE)",
            &[&index],
        )
        .await
        .or_query_error("Failed to probe the date index")?;
        Ok(rows.first().is_some_and(|r| r.get::<_, bool>(0)))
    }

    /// The rows of an unfiltered sort by one date parameter, read as an
    /// ordered walk of the date index (#2731); `None` when the index cannot
    /// serve it and the general statement must.
    ///
    /// The page is the resources that have a value, in key order (one row each,
    /// see [`PostgresQueryBuilder::date_walk_page_sql`]), followed by the ones
    /// without, in id order. Rows come back in traversal order, up to
    /// `count + 1`, with the same columns as the general statement and the key
    /// in column 5. A cursor takes precedence over an offset, as there.
    ///
    /// Before the keyed part is read, the equal-key group at the head of the
    /// page is sized up to `tie_cap` rows (`DATE_WALK_MAX_TIE_GROUP` outside
    /// tests): the walk would read and sort all of it, so a larger one is
    /// `None`. The head is the first key from the offset with no cursor, the
    /// cursor's key, or, backward from a resource with no date, the last key.
    /// Forward from such a resource only the unkeyed ones are read.
    #[allow(clippy::too_many_arguments)]
    async fn date_walk_rows(
        &self,
        client: &deadpool_postgres::Client,
        query: &SearchQuery,
        tenant_id: &str,
        parameter: &str,
        desc: bool,
        cursor: Option<&PageCursor>,
        count: usize,
        tie_cap: usize,
    ) -> StorageResult<Option<Vec<tokio_postgres::Row>>> {
        type Params = Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>>;
        let (col, index) = PostgresQueryBuilder::date_walk_column(desc);
        if !Self::date_walk_index_is_usable(client, index).await? {
            return Ok(None);
        }
        let want = count + 1;
        let resource_type = &query.resource_type;
        let base = || -> Params {
            vec![
                Box::new(tenant_id.to_string()),
                Box::new(resource_type.to_string()),
            ]
        };
        let direction = if desc {
            crate::types::SortDirection::Descending
        } else {
            crate::types::SortDirection::Ascending
        };
        // The keyed part never has a missing key, so the keyset is not nullable.
        let key = KeysetKey {
            expr: format!("si.{col}"),
            direction,
            kind: SortValueKind::Timestamp,
            nullable: false,
            tiebreak_against_key: false,
        };
        let run = |sql: String, params: Params, cacheable: bool| async move {
            let refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
                .iter()
                .map(|p| p.as_ref() as &(dyn tokio_postgres::types::ToSql + Sync))
                .collect();
            if cacheable {
                query_dyn_cached(client, &sql, &refs).await
            } else {
                client.query(&sql, &refs).await
            }
            .or_query_error("Failed to execute date-sort walk")
        };

        // The keyed part, forward: the order `si.col DIR, si.resource_id ASC`.
        let forward_order = format!(
            "si.{col} {}, si.resource_id ASC",
            if desc { "DESC" } else { "ASC" }
        );
        let mut rows: Vec<tokio_postgres::Row> = Vec::new();

        // The tie-group probe: whether the group of the key bound as `$3` in
        // `params` holds more rows than the walk may read for a page head.
        let tie_sql = PostgresQueryBuilder::date_walk_tie_group_sql(parameter, desc, tie_cap);
        let group_too_big = |params: Params| {
            let sql = tie_sql.clone();
            async move {
                let rows = run(sql, params, true).await?;
                let size: i64 = rows.first().map_or(0, |r| r.get(0));
                Ok::<bool, crate::error::StorageError>(usize::try_from(size).unwrap_or(0) > tie_cap)
            }
        };
        // The same for the key `offset` rows in from the start (or the end)
        // of the key order, when there is one.
        let head_group_too_big = |from_end: bool, offset: usize| async move {
            let sql =
                PostgresQueryBuilder::date_walk_head_key_sql(parameter, desc, from_end, offset);
            let Some(head) = run(sql, base(), offset == 0)
                .await?
                .first()
                .map(|r| r.get::<_, chrono::DateTime<Utc>>(0))
            else {
                return Ok(false);
            };
            let mut p = base();
            p.push(Box::new(head));
            group_too_big(p).await
        };

        match cursor {
            Some(cursor) => {
                let backward = cursor.direction() == CursorDirection::Previous;
                let missing = cursor_value_is_null(cursor);
                let id_param = |p: &mut Params| p.push(Box::new(cursor.resource_id().to_string()));
                if !missing {
                    let mut p = base();
                    Self::bind_cursor_value(&mut p, key.kind, false, cursor)?;
                    if group_too_big(p).await? {
                        return Ok(None);
                    }
                }
                if missing && !backward {
                    // Past the keyed part: the rest of the unkeyed ones by id.
                    let mut p = base();
                    id_param(&mut p);
                    let sql = PostgresQueryBuilder::date_walk_tail_sql(
                        parameter,
                        desc,
                        Some(">"),
                        false,
                        want,
                        0,
                    );
                    rows = run(sql, p, true).await?;
                } else {
                    if missing {
                        // Backward from an unkeyed resource: the unkeyed ones
                        // before it, nearest first, then the keyed part from its end.
                        let mut p = base();
                        id_param(&mut p);
                        let sql = PostgresQueryBuilder::date_walk_tail_sql(
                            parameter,
                            desc,
                            Some("<"),
                            true,
                            want,
                            0,
                        );
                        rows = run(sql, p, true).await?;
                    }
                    if rows.len() < want {
                        if missing && head_group_too_big(true, 0).await? {
                            // Backward into the keyed part from its far end.
                            return Ok(None);
                        }
                        let remaining = want - rows.len();
                        let mut p = base();
                        let (condition, order) = if missing {
                            // Everything keyed lies before the cursor; read it
                            // in the mirror of the forward order.
                            (
                                None,
                                format!(
                                    "si.{col} {}, si.resource_id DESC",
                                    if desc { "ASC" } else { "DESC" }
                                ),
                            )
                        } else {
                            Self::bind_cursor_value(&mut p, key.kind, false, cursor)?;
                            id_param(&mut p);
                            let (c, o) =
                                keyset_page_clauses(&key, "si.resource_id", false, backward);
                            (Some(c), o)
                        };
                        let sql = PostgresQueryBuilder::date_walk_page_sql(
                            parameter,
                            desc,
                            condition.as_deref(),
                            &order,
                            remaining,
                            0,
                        );
                        rows.extend(run(sql, p, remaining == want).await?);
                    }
                    if !missing && !backward && rows.len() < want {
                        // Forward from a keyed resource reaches the unkeyed ones.
                        let sql = PostgresQueryBuilder::date_walk_tail_sql(
                            parameter,
                            desc,
                            None,
                            false,
                            want - rows.len(),
                            0,
                        );
                        rows.extend(run(sql, base(), false).await?);
                    }
                }
            }
            None => {
                let offset = query.offset.unwrap_or(0) as usize;
                if head_group_too_big(false, offset).await? {
                    return Ok(None);
                }
                let sql = PostgresQueryBuilder::date_walk_page_sql(
                    parameter,
                    desc,
                    None,
                    &forward_order,
                    want,
                    offset,
                );
                rows = run(sql, base(), offset == 0).await?;
                if rows.len() < want {
                    // An offset that ended inside the keyed part leaves the
                    // unkeyed ones from their start; one past it has to know how
                    // many keyed resources it skipped.
                    let tail_offset = if offset == 0 || !rows.is_empty() {
                        0
                    } else {
                        let sql = PostgresQueryBuilder::date_walk_keyed_count_sql(parameter, desc);
                        // One text per parameter and direction: cacheable.
                        let keyed: i64 = run(sql, base(), true).await?[0].get(0);
                        offset.saturating_sub(usize::try_from(keyed).unwrap_or(0))
                    };
                    let sql = PostgresQueryBuilder::date_walk_tail_sql(
                        parameter,
                        desc,
                        None,
                        false,
                        want - rows.len(),
                        tail_offset,
                    );
                    rows.extend(run(sql, base(), false).await?);
                }
            }
        }
        Ok(Some(rows))
    }

    /// Extract timestamp and ID from a cursor for keyset pagination.
    /// Binds the cursor's boundary sort value as `$3`, typed per the sort key
    /// kind so PostgreSQL compares it correctly against the sort expression.
    ///
    /// A cursor that decoded but carries a sort value of the wrong type (or an
    /// unparseable timestamp string) for its sort key is a bad request (400),
    /// not a server fault: cursors are unkeyed base64 JSON any client can craft
    /// (#1120).
    fn bind_cursor_value(
        params: &mut Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>>,
        kind: SortValueKind,
        nullable: bool,
        cursor: &PageCursor,
    ) -> StorageResult<()> {
        let value = cursor.sort_values().first();
        // A cursor on a resource with no value for a nullable sort key.
        let missing = nullable && matches!(value, Some(CursorValue::Null) | None);
        match kind {
            SortValueKind::Timestamp => {
                let dt = match value {
                    _ if missing => None,
                    Some(CursorValue::String(s)) => Some(
                        chrono::DateTime::parse_from_rfc3339(s)
                            .map(|d| d.with_timezone(&Utc))
                            .map_err(|_| invalid_cursor(cursor))?,
                    ),
                    _ => return Err(invalid_cursor(cursor)),
                };
                params.push(Box::new(dt));
            }
            SortValueKind::Number => {
                let n = match value {
                    _ if missing => None,
                    Some(CursorValue::Decimal(f)) => Some(*f),
                    Some(CursorValue::Number(i)) => Some(*i as f64),
                    Some(CursorValue::String(s)) => Some(s.parse().unwrap_or(0.0)),
                    _ => return Err(invalid_cursor(cursor)),
                };
                params.push(Box::new(n));
            }
            SortValueKind::Text => match value {
                Some(CursorValue::String(s)) => params.push(Box::new(s.clone())),
                Some(CursorValue::Null) | None => params.push(Box::new(Option::<String>::None)),
                _ => return Err(invalid_cursor(cursor)),
            },
        }
        Ok(())
    }

    /// Reads the `sort_key` column (index 5) as a `CursorValue` per the key kind.
    fn read_cursor_value(
        row: &tokio_postgres::Row,
        idx: usize,
        kind: SortValueKind,
    ) -> CursorValue {
        match kind {
            SortValueKind::Timestamp => {
                let v: Option<chrono::DateTime<Utc>> = row.try_get(idx).ok().flatten();
                v.map(|d| CursorValue::String(d.to_rfc3339()))
                    .unwrap_or(CursorValue::Null)
            }
            SortValueKind::Number => {
                let v: Option<f64> = row.try_get(idx).ok().flatten();
                v.map(CursorValue::Decimal).unwrap_or(CursorValue::Null)
            }
            SortValueKind::Text => {
                let v: Option<String> = row.try_get(idx).ok().flatten();
                v.map(CursorValue::String).unwrap_or(CursorValue::Null)
            }
        }
    }
}

#[cfg(test)]
mod keyset_page_clause_tests {
    use super::*;
    use crate::types::SortDirection;

    fn key(nullable: bool, direction: SortDirection) -> KeysetKey {
        KeysetKey {
            expr: "k".to_string(),
            direction,
            kind: SortValueKind::Timestamp,
            nullable,
            tiebreak_against_key: false,
        }
    }

    /// #1606: forward from a present value still reaches the missing ones,
    /// and backward from one never does, whichever way the key sorts.
    #[test]
    fn a_present_cursor_places_missing_values_last() {
        let (next, next_order) =
            keyset_page_clauses(&key(true, SortDirection::Descending), "id", false, false);
        assert_eq!(next, "(k < $3 OR (k = $3 AND id > $4) OR k IS NULL)");
        assert_eq!(next_order, "k DESC NULLS LAST, id ASC");

        let (prev, prev_order) =
            keyset_page_clauses(&key(true, SortDirection::Descending), "id", false, true);
        assert_eq!(prev, "(k > $3 OR (k = $3 AND id < $4))");
        assert_eq!(prev_order, "k ASC NULLS FIRST, id DESC");
    }

    /// #1606: from a missing value, forward walks the rest of the missing ones
    /// by id; backward reaches every present value as well.
    #[test]
    fn a_missing_cursor_pages_within_and_out_of_the_missing_values() {
        let (next, _) =
            keyset_page_clauses(&key(true, SortDirection::Ascending), "id", true, false);
        assert_eq!(next, "(k IS NOT DISTINCT FROM $3 AND id > $4)");

        let (prev, _) = keyset_page_clauses(&key(true, SortDirection::Ascending), "id", true, true);
        assert_eq!(
            prev,
            "(k IS NOT NULL OR (k IS NOT DISTINCT FROM $3 AND id < $4))"
        );
    }

    /// The default `last_updated` keyset keeps its index-friendly shape.
    #[test]
    fn a_non_nullable_key_is_unchanged() {
        let (next, order) =
            keyset_page_clauses(&key(false, SortDirection::Descending), "id", false, false);
        assert_eq!(next, "(k < $3 OR (k = $3 AND id > $4))");
        assert_eq!(order, "k DESC, id ASC");
    }

    #[test]
    fn postgres_2074_index_identity_uses_the_same_forward_and_backward_boundaries() {
        let k = key(false, SortDirection::Descending);
        let (next, order) = keyset_page_clauses(&k, "resource_id", false, false);
        assert_eq!(next, "(k < $3 OR (k = $3 AND resource_id > $4))");
        assert_eq!(order, "k DESC, resource_id ASC");
        let (previous, order) = keyset_page_clauses(&k, "resource_id", false, true);
        assert_eq!(previous, "(k > $3 OR (k = $3 AND resource_id < $4))");
        assert_eq!(order, "k ASC, resource_id DESC");
    }

    fn sorted(parameter: &str, direction: SortDirection) -> SearchQuery {
        let param_type = match parameter {
            "_lastUpdated" | "birthdate" => Some(crate::types::SearchParamType::Date),
            _ => Some(crate::types::SearchParamType::Token),
        };
        SearchQuery::new("Patient").with_sort(crate::types::SortDirective {
            parameter: parameter.to_string(),
            direction,
            param_type,
        })
    }

    fn last_updated(direction: SortDirection) -> KeysetKey {
        PostgresQueryBuilder::primary_keyset_key(&sorted("_lastUpdated", direction))
            .expect("one sort key")
    }

    /// #2603: ascending `last_updated` breaks ties by `id DESC`, the backward
    /// scan of `idx_resources_search` (`last_updated DESC, id ASC`); its
    /// `Previous` page is the exact mirror, that index's forward scan.
    #[test]
    fn ascending_last_updated_breaks_ties_against_the_key() {
        let k = last_updated(SortDirection::Ascending);
        assert!(k.tiebreak_against_key);
        let (next, order) = keyset_page_clauses(&k, "id", false, false);
        assert_eq!(
            next,
            "(last_updated >= $3 AND (last_updated > $3 OR (last_updated = $3 AND id < $4)))"
        );
        assert_eq!(order, "last_updated ASC, id DESC");
        let (previous, order) = keyset_page_clauses(&k, "id", false, true);
        assert_eq!(
            previous,
            "(last_updated <= $3 AND (last_updated < $3 OR (last_updated = $3 AND id > $4)))"
        );
        assert_eq!(order, "last_updated DESC, id ASC");
        // Index-selected pages share the boundary.
        let (next, order) = keyset_page_clauses(&k, "resource_id", false, false);
        assert_eq!(
            next,
            "(last_updated >= $3 AND (last_updated > $3 OR (last_updated = $3 AND resource_id < $4)))"
        );
        assert_eq!(order, "last_updated ASC, resource_id DESC");
    }

    /// #2603: descending and default `last_updated` keep `id ASC` forward.
    #[test]
    fn descending_last_updated_is_unchanged() {
        for k in [
            last_updated(SortDirection::Descending),
            PostgresQueryBuilder::primary_keyset_key(&SearchQuery::new("Patient"))
                .expect("default key"),
        ] {
            let (next, order) = keyset_page_clauses(&k, "id", false, false);
            assert_eq!(
                next,
                "(last_updated <= $3 AND (last_updated < $3 OR (last_updated = $3 AND id > $4)))"
            );
            assert_eq!(order, "last_updated DESC, id ASC");
            let (previous, order) = keyset_page_clauses(&k, "id", false, true);
            assert_eq!(
                previous,
                "(last_updated >= $3 AND (last_updated > $3 OR (last_updated = $3 AND id < $4)))"
            );
            assert_eq!(order, "last_updated ASC, id DESC");
        }
    }

    /// #2603: `_id` and nullable keys keep `id ASC` forward in both directions.
    #[test]
    fn other_keys_keep_an_ascending_tiebreak() {
        for direction in [SortDirection::Ascending, SortDirection::Descending] {
            for parameter in ["_id", "birthdate", "gender"] {
                let k = PostgresQueryBuilder::primary_keyset_key(&sorted(parameter, direction))
                    .expect("one sort key");
                assert!(!k.tiebreak_against_key, "{parameter}");
                let (next, order) = keyset_page_clauses(&k, "id", false, false);
                assert!(
                    next.contains("id > $4"),
                    "{parameter} {direction:?}: {next}"
                );
                assert!(
                    order.ends_with(", id ASC"),
                    "{parameter} {direction:?}: {order}"
                );
                let (previous, order) = keyset_page_clauses(&k, "id", false, true);
                assert!(
                    previous.contains("id < $4"),
                    "{parameter} {direction:?}: {previous}"
                );
                assert!(
                    order.ends_with(", id DESC"),
                    "{parameter} {direction:?}: {order}"
                );
            }
        }
    }

    /// The first page (no cursor) is ordered exactly like the cursor pages
    /// after it, so it is the prefix of the cursor walk.
    #[test]
    fn the_first_page_orders_like_the_cursor_pages() {
        let mut queries = vec![SearchQuery::new("Patient")];
        for direction in [SortDirection::Ascending, SortDirection::Descending] {
            for parameter in ["_lastUpdated", "birthdate", "gender"] {
                queries.push(sorted(parameter, direction));
            }
        }
        for query in queries {
            let k = PostgresQueryBuilder::primary_keyset_key(&query).expect("one sort key");
            let (_, order) = keyset_page_clauses(&k, "id", false, false);
            assert_eq!(
                PostgresQueryBuilder::build_order_by(&query),
                format!("ORDER BY {order}"),
                "{:?}",
                query.sort
            );
        }
        assert_eq!(
            PostgresQueryBuilder::build_order_by(&sorted("_lastUpdated", SortDirection::Ascending)),
            "ORDER BY last_updated ASC, id DESC"
        );
    }
}

#[cfg(test)]
mod statement_reuse_tests {
    use super::*;
    use crate::types::SearchQuery;

    fn q() -> SearchQuery {
        SearchQuery::new("Patient")
    }

    #[test]
    fn a_first_page_is_reusable() {
        assert!(statement_is_reusable(&q()));
    }

    #[test]
    fn an_explicit_zero_offset_is_reusable() {
        let mut query = q();
        query.offset = Some(0);
        assert!(statement_is_reusable(&query));
    }

    #[test]
    fn a_nonzero_offset_is_not_reusable() {
        // `_offset` is inlined into the SQL and nothing clamps it, so caching
        // this text would mint one prepared statement per page crawled.
        let mut query = q();
        query.offset = Some(50);
        assert!(!statement_is_reusable(&query));
    }
}

#[cfg(test)]
mod fast_path_tests {
    use super::*;
    use crate::backends::postgres::schema::IndexLayout;
    use crate::types::{
        SearchParamType, SearchParameter, SearchPrefix, SearchValue, SortDirective,
    };

    fn date_query() -> SearchQuery {
        SearchQuery::new("Encounter").with_parameter(SearchParameter {
            name: "date".to_string(),
            param_type: SearchParamType::Date,
            modifier: None,
            values: vec![SearchValue::new(SearchPrefix::Gt, "2010-01-01")],
            chain: vec![],
            components: vec![],
        })
    }

    fn filter_of(query: &SearchQuery) -> String {
        PostgresQueryBuilder::build_search_query(query, 2)
            .expect("the query builds")
            .expect("condition")
            .sql
    }

    #[test]
    fn taken_for_a_default_sorted_single_parameter_page() {
        let q = date_query();
        let pred = fast_index_pred(&q, Some(&filter_of(&q)), IndexLayout::Denormalized);
        assert_eq!(
            pred.as_deref(),
            Some("param_name = 'date' AND value_date_end > $3")
        );
    }

    /// The string fast path is the statement v34 rewrote — 30% of the search
    /// suite's Postgres time in run 33128380492 — so pin that its two-parameter
    /// range form still matches `INDEX_MEMBERSHIP_PREFIX` exactly. If it stopped
    /// matching, the page would silently fall back to the join-everything path
    /// and the seek would be worth nothing.
    #[test]
    fn taken_for_the_v33_string_range_form() {
        let q = SearchQuery::new("Patient").with_parameter(SearchParameter {
            name: "address".to_string(),
            param_type: SearchParamType::String,
            modifier: None,
            values: vec![SearchValue::new(SearchPrefix::Eq, "Springfield")],
            chain: vec![],
            components: vec![],
        });
        let pred = fast_index_pred(&q, Some(&filter_of(&q)), IndexLayout::Denormalized);
        assert_eq!(
            pred.as_deref(),
            Some(
                "param_name = 'address' AND \
                 COALESCE(value_string_folded, lower(value_string)) ~>=~ $3 AND \
                 COALESCE(value_string_folded, lower(value_string)) ~<~ $4"
            )
        );
    }

    #[test]
    fn refused_on_a_legacy_layout() {
        // The decisive gate: legacy rows have no `last_updated`, so ordering by
        // it would return an arbitrary page rather than the first one.
        let q = date_query();
        assert!(fast_index_pred(&q, Some(&filter_of(&q)), IndexLayout::Legacy).is_none());
    }

    #[test]
    fn postgres_2074_taken_with_a_cursor_or_offset() {
        let mut q = date_query();
        q.cursor =
            Some(PageCursor::new(vec![CursorValue::from("2024-01-01T00:00:00Z")], "obs").encode());
        let filter = filter_of(&q);
        assert!(fast_index_pred(&q, Some(&filter), IndexLayout::Denormalized).is_some());

        let mut q2 = date_query();
        q2.offset = Some(40);
        assert!(fast_index_pred(&q2, Some(&filter), IndexLayout::Denormalized).is_some());
    }

    #[test]
    fn postgres_2074_taken_for_exactly_one_descending_last_updated_sort() {
        let mut q = date_query();
        q.sort = vec![SortDirective::parse("-_lastUpdated")];
        let filter = filter_of(&q);
        assert!(fast_index_pred(&q, Some(&filter), IndexLayout::Denormalized).is_some());
        assert!(fast_index_pred(&q, Some(&filter), IndexLayout::Legacy).is_none());

        for sort in ["_lastUpdated", "-date"] {
            q.sort = vec![SortDirective::parse(sort)];
            assert!(fast_index_pred(&q, Some(&filter), IndexLayout::Denormalized).is_none());
        }
        q.sort = vec![
            SortDirective::parse("-_lastUpdated"),
            SortDirective::parse("_id"),
        ];
        assert!(fast_index_pred(&q, Some(&filter), IndexLayout::Denormalized).is_none());
    }

    #[test]
    fn refused_for_a_non_default_sort() {
        let mut q = date_query();
        q.sort = vec![SortDirective {
            parameter: "_id".to_string(),
            direction: crate::types::SortDirection::Ascending,
            param_type: Some(SearchParamType::Token),
        }];
        let filter = filter_of(&q);
        assert!(fast_index_pred(&q, Some(&filter), IndexLayout::Denormalized).is_none());
    }

    #[test]
    fn refused_without_a_filter() {
        let q = SearchQuery::new("Encounter");
        assert!(fast_index_pred(&q, None, IndexLayout::Denormalized).is_none());
    }

    /// A repeated parameter is now one membership test over the occurrences'
    /// `INTERSECT` (#1416). A set operation is still not a single row predicate,
    /// so the page keeps taking the general path — exactly as it did when the
    /// same parameter was two ANDed semi-joins.
    #[test]
    fn refused_for_a_repeated_parameter() {
        let q = date_query().with_parameter(SearchParameter {
            name: "date".to_string(),
            param_type: SearchParamType::Date,
            modifier: None,
            values: vec![SearchValue::new(SearchPrefix::Le, "2020-01-01")],
            chain: vec![],
            components: vec![],
        });
        let filter = filter_of(&q);

        assert!(filter.contains(" INTERSECT "), "{filter}");
        assert!(
            fast_index_pred(&q, Some(&filter), IndexLayout::Denormalized).is_none(),
            "{filter}"
        );
    }
}

#[cfg(test)]
mod cursor_tests {
    use super::*;

    #[test]
    fn a_type_mismatched_cursor_sort_value_is_a_client_error() {
        // Crafted: a boolean where the Timestamp sort key expects an RFC3339
        // string. Must surface as a 400 InvalidCursor, not a 500 (#1120).
        let cursor = PageCursor::new(vec![CursorValue::Boolean(true)], "p1");
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        let err = PostgresBackend::bind_cursor_value(
            &mut params,
            SortValueKind::Timestamp,
            false,
            &cursor,
        )
        .expect_err("a boolean is not a timestamp");
        match err {
            StorageError::Search(SearchError::InvalidCursor { cursor: c }) => {
                assert_eq!(c, cursor.encode())
            }
            other => panic!("expected InvalidCursor, got {other:?}"),
        }

        // An unparseable timestamp string is equally a client error, not a 500.
        let bad_ts = PageCursor::new(vec![CursorValue::String("not-a-date".to_string())], "p1");
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        assert!(matches!(
            PostgresBackend::bind_cursor_value(
                &mut params,
                SortValueKind::Timestamp,
                false,
                &bad_ts
            ),
            Err(StorageError::Search(SearchError::InvalidCursor { .. }))
        ));

        // A well-typed cursor still binds.
        let ok = PageCursor::new(
            vec![CursorValue::String("2024-01-01T00:00:00Z".to_string())],
            "p1",
        );
        let mut params: Vec<Box<dyn tokio_postgres::types::ToSql + Sync + Send>> = Vec::new();
        assert!(
            PostgresBackend::bind_cursor_value(&mut params, SortValueKind::Timestamp, false, &ok)
                .is_ok()
        );
    }
}

#[cfg(test)]
mod composite_arity_tests {
    use super::*;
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
    fn the_gate_refuses_a_composite_with_the_wrong_number_of_parts() {
        let err = reject_unsupported_metadata_modifier(&q("8302-2"), false)
            .expect_err("one part for two components");
        let StorageError::Search(SearchError::InvalidComposite { message }) = err else {
            panic!("expected InvalidComposite, got {err:?}");
        };
        assert!(message.contains("has 1 component(s)"), "{message}");
        assert!(message.contains("expects 2"), "{message}");

        assert!(reject_unsupported_metadata_modifier(&q("8302-2$gt150"), false).is_ok());
    }
}

#[cfg(test)]
mod composite_slot_runtime_tests {
    use super::*;
    use crate::backends::postgres::PostgresConfig;
    use crate::search::{ReindexOperation, ReindexRequest, ReindexStatus};
    use crate::tenant::{TenantId, TenantPermissions};
    use crate::types::{
        CompositeSearchComponent, ContainedMode, SearchParamType, SearchParameter, SearchValue,
    };
    use serde_json::json;
    use testcontainers::{ImageExt, runners::AsyncRunner};
    use testcontainers_modules::postgres::Postgres;

    fn pair(name: &str, family: SearchParamType, count: usize) -> SearchQuery {
        let value = if family == SearchParamType::Date {
            "2020-01-01"
        } else {
            "1"
        };
        SearchQuery::new("Observation").with_parameter(SearchParameter {
            name: name.into(),
            param_type: SearchParamType::Composite,
            components: (0..count)
                .map(|position| CompositeSearchComponent {
                    param_type: family,
                    param_name: format!("axis-{position}"),
                })
                .collect(),
            values: vec![SearchValue::eq(vec![value; count].join("$"))],
            ..Default::default()
        })
    }

    async fn explain(
        client: &deadpool_postgres::Client,
        scope: &TenantContext,
        contained: bool,
        family: SearchParamType,
        count: usize,
        name: &str,
    ) {
        let sql = legacy_composite_probe_sql(contained, family, count);
        let rows = client
            .query(
                &format!("EXPLAIN (ANALYZE, BUFFERS) {sql}"),
                &[&scope.tenant_id().as_str(), &"Observation", &name],
            )
            .await
            .unwrap();
        let plan = rows
            .iter()
            .map(|row| row.get::<_, String>(0))
            .collect::<Vec<_>>()
            .join("\n");
        eprintln!(
            "[postgres-composite-probe] contained={contained} {family:?}/{count} {name}:\n{plan}"
        );
        let expected = if contained {
            "idx_search_contained_composite_legacy"
        } else {
            match family {
                SearchParamType::Token if count <= 2 => "idx_search_composite_legacy_token",
                SearchParamType::Number if count <= 2 => "idx_search_composite_legacy_number",
                _ => "idx_search_composite_legacy",
            }
        };
        assert!(
            plan.contains(&format!("using {expected} on search_index")),
            "real probe must use its partial index: {plan}"
        );
        assert!(!plan.contains("Seq Scan"), "{plan}");
    }

    #[tokio::test]
    async fn postgres_composite_guard_transaction_client_and_real_probe_plans() {
        let container = Postgres::default()
            .with_tag("16-alpine")
            .start()
            .await
            .unwrap();
        let config = PostgresConfig {
            host: container.get_host().await.unwrap().to_string(),
            port: container.get_host_port_ipv4(5432).await.unwrap(),
            dbname: "postgres".into(),
            user: "postgres".into(),
            password: Some("postgres".into()),
            max_connections: 5,
            data_dir: Some(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        };
        let admin = PostgresBackend::new(config.clone()).await.unwrap();
        let dbname = format!("hfs1407_r1_client_{}", uuid::Uuid::new_v4().simple());
        admin
            .get_client()
            .await
            .unwrap()
            .batch_execute(&format!("CREATE DATABASE {dbname}"))
            .await
            .unwrap();
        let config = PostgresConfig { dbname, ..config };
        let denorm = PostgresBackend::new(config.clone()).await.unwrap();
        denorm.init_schema().await.unwrap();
        let scope = TenantContext::new(
            TenantId::new("guard-client"),
            TenantPermissions::full_access(),
        );
        let observation = |id: &str| json!({"resourceType":"Observation","id":id,"status":"final","code":{"coding":[{"code":"A"}]},"valueCodeableConcept":{"coding":[{"code":"B"}]}});
        denorm
            .create(
                &scope,
                "Observation",
                observation("folded"),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        denorm
            .get_client()
            .await
            .unwrap()
            .execute("UPDATE search_index_layout SET layout='legacy'", &[])
            .await
            .unwrap();
        drop(denorm);
        let backend = PostgresBackend::new(config).await.unwrap();
        backend.init_schema().await.unwrap();
        backend
            .create(
                &scope,
                "Observation",
                observation("slotted"),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend.create(&scope,"Patient",json!({"resourceType":"Patient","id":"container","contained":[observation("child")]}),FhirVersion::default()).await.unwrap();
        let mut query = pair("code-value-concept", SearchParamType::Token, 2);
        query.parameters[0].values = vec![SearchValue::eq("A$B")];
        assert_eq!(
            backend
                .search(&scope, &query)
                .await
                .unwrap()
                .resources
                .items
                .len(),
            2,
            "folded and unfolded coexist under Legacy"
        );
        query.parameters[0].values = vec![SearchValue::eq("B$A")];
        assert!(
            backend
                .search(&scope, &query)
                .await
                .unwrap()
                .resources
                .items
                .is_empty()
        );
        let client = backend.get_client().await.unwrap();
        client.batch_execute("BEGIN").await.unwrap();
        client.execute("UPDATE search_index SET composite_slot=NULL, value_number_2=99 WHERE tenant_id=$1 AND resource_id='slotted' AND param_name='code-value-concept'",&[&scope.tenant_id().as_str()]).await.unwrap();
        query.parameters[0].values = vec![SearchValue::eq("no-match$no-match")];
        query.count = Some(0);
        let error = backend
            .search_with_client(&client, &scope, &query, None)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("code-value-concept")
                && error.to_string().contains("$reindex"),
            "uncommitted NULL slots with foreign Number_2 must reject: {error}"
        );
        for (missing, expected) in [(false, 2), (true, 0)] {
            for count in [0, 100] {
                let mut presence = query.clone();
                presence.parameters[0].modifier = Some(crate::types::SearchModifier::Missing);
                presence.parameters[0].values = vec![SearchValue::eq(missing.to_string())];
                presence.count = Some(count);
                let result = backend
                    .search_with_client(&client, &scope, &presence, None)
                    .await
                    .unwrap();
                assert_eq!(
                    result.resources.items.len(),
                    if count == 0 { 0 } else { expected }
                );
            }
        }
        client.batch_execute("ROLLBACK").await.unwrap();
        backend
            .search_with_client(&client, &scope, &query, None)
            .await
            .unwrap();

        // Both foreign families populated still prove nothing for String,
        // Date, Quantity, or a family whose declaration exceeds two slots.
        client.execute("INSERT INTO search_index (tenant_id,resource_type,resource_id,param_name,composite_group,value_token_code_2,value_number_2) VALUES ($1,'Observation','slotted','foreign-family',0,'B',9)",&[&scope.tenant_id().as_str()]).await.unwrap();
        for (family, count) in [
            (SearchParamType::String, 2),
            (SearchParamType::Date, 2),
            (SearchParamType::Quantity, 2),
            (SearchParamType::Token, 3),
            (SearchParamType::Number, 3),
        ] {
            let error = backend
                .search_with_client(
                    &client,
                    &scope,
                    &pair("foreign-family", family, count),
                    None,
                )
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("$reindex"),
                "{family:?}/{count}: {error}"
            );
        }
        client.execute("INSERT INTO search_index (tenant_id,resource_type,resource_id,param_name,composite_group,value_token_code_2) VALUES ($1,'Observation','slotted','probe-number',0,'B')",&[&scope.tenant_id().as_str()]).await.unwrap();
        let error = backend
            .search_with_client(
                &client,
                &scope,
                &pair("probe-number", SearchParamType::Number, 2),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("$reindex"),
            "Token_2 must not make a folded Number row: {error}"
        );
        client.execute("UPDATE search_index SET composite_slot=NULL WHERE tenant_id=$1 AND param_name='code-value-concept' AND (resource_id='slotted' OR is_contained=TRUE)",&[&scope.tenant_id().as_str()]).await.unwrap();

        // Ordinary and contained unrelated rows keep the table large after the
        // target tenant is rebuilt; natural cost planning must still seek the
        // sparse partial indexes, even when they contain no matching old rows.
        client.batch_execute("INSERT INTO search_index (tenant_id,resource_type,resource_id,param_name,composite_group,composite_slot,value_token_code) SELECT 'plan-other','Observation','other','code-value-concept',n,1,'X' FROM generate_series(1,15000) n;
            INSERT INTO search_index (tenant_id,resource_type,resource_id,param_name,composite_group,composite_slot,value_token_code,is_contained,contained_type,contained_local_id) SELECT 'plan-other','Patient','other','code-value-concept',n,1,'X',TRUE,'Observation','child' FROM generate_series(1,15000) n;
            ANALYZE search_index").await.unwrap();
        explain(
            &client,
            &scope,
            false,
            SearchParamType::Token,
            2,
            "code-value-concept",
        )
        .await;
        explain(
            &client,
            &scope,
            false,
            SearchParamType::Number,
            2,
            "probe-number",
        )
        .await;
        explain(
            &client,
            &scope,
            false,
            SearchParamType::Quantity,
            2,
            "foreign-family",
        )
        .await;
        explain(
            &client,
            &scope,
            true,
            SearchParamType::Token,
            2,
            "code-value-concept",
        )
        .await;
        drop(client);
        let op = ReindexOperation::new(
            std::sync::Arc::new(backend.clone()),
            backend.tenant_registries().clone(),
        );
        let request = ReindexRequest::all();
        assert!(!request.clear_existing);
        let id = op.start(scope.clone(), request, None).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                let progress = op.get_progress(&id).await.unwrap();
                if progress.status == ReindexStatus::Completed {
                    assert!(progress.errors.is_empty(), "{:?}", progress.errors);
                    break;
                }
                assert!(
                    !matches!(
                        progress.status,
                        ReindexStatus::Failed | ReindexStatus::Cancelled
                    ),
                    "{progress:?}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        let client = backend.get_client().await.unwrap();
        client.batch_execute("ANALYZE search_index").await.unwrap();
        explain(
            &client,
            &scope,
            false,
            SearchParamType::Token,
            2,
            "code-value-concept",
        )
        .await;
        explain(
            &client,
            &scope,
            false,
            SearchParamType::Number,
            2,
            "probe-number",
        )
        .await;
        explain(
            &client,
            &scope,
            false,
            SearchParamType::Quantity,
            2,
            "foreign-family",
        )
        .await;
        explain(
            &client,
            &scope,
            true,
            SearchParamType::Token,
            2,
            "code-value-concept",
        )
        .await;
        let mut both = pair("code-value-concept", SearchParamType::Token, 2);
        both.contained = ContainedMode::Both;
        both.parameters[0].values = vec![SearchValue::eq("A$B")];
        assert_eq!(
            backend
                .search(&scope, &both)
                .await
                .unwrap()
                .resources
                .items
                .len(),
            3
        );
    }
}

#[cfg(test)]
mod fast_path_sql_tests {
    use super::*;

    fn parts(with_probe: bool) -> FastPathParts<'static> {
        FastPathParts {
            pred: "param_name = 'birthdate' AND value_date < $3",
            guard: "",
            boundary: "",
            order: "last_updated DESC, resource_id ASC",
            offset: "",
            outer_order: "sort_key DESC, id ASC",
            limit: 21,
            with_probe,
        }
    }

    #[test]
    fn probe_shape_keeps_cte_and_sentinel() {
        let sql = fast_path_sql(&parts(true));
        assert!(sql.starts_with("WITH index_eligible AS MATERIALIZED ("));
        assert!(sql.contains("AND last_updated IS NULL AND param_name = 'birthdate'"));
        assert!(sql.contains("(SELECT usable FROM index_eligible)"));
        assert!(sql.contains("UNION ALL"));
        assert!(sql.contains("TRUE AS needs_fallback"));
        assert!(sql.ends_with("ORDER BY sort_key DESC, id ASC"));
    }

    #[test]
    fn direct_shape_has_no_probe_and_same_columns() {
        let direct = fast_path_sql(&parts(false));
        assert!(!direct.contains("index_eligible"));
        assert!(!direct.contains("UNION ALL"));
        assert!(!direct.contains("last_updated IS NULL"));
        assert!(direct.contains("AND r.is_deleted = FALSE ORDER BY sort_key DESC, id ASC"));
        assert!(direct.contains("(r.id IS NULL) AS needs_fallback"));
        assert!(!direct.contains("EXISTS"));
        assert!(direct.contains("ORDER BY last_updated DESC, resource_id ASC LIMIT 21"));
        // The page body is shared byte for byte with the probe shape.
        let probe = fast_path_sql(&parts(true));
        let body = |s: &str| {
            let start = s.find("SELECT r.id").unwrap();
            let marker = "AND r.is_deleted = FALSE";
            let end = s.find(marker).unwrap() + marker.len();
            s[start..end].to_string()
        };
        assert_eq!(body(&direct), body(&probe));
    }

    #[test]
    fn guard_boundary_and_offset_are_spliced_in_both_shapes() {
        for with_probe in [true, false] {
            let mut p = parts(with_probe);
            p.guard = " AND EXISTS (SELECT 1 FROM search_index g WHERE x)";
            p.boundary = " AND (last_updated, resource_id) < ($3, $4)";
            p.offset = " OFFSET 5";
            let sql = fast_path_sql(&p);
            assert!(sql.contains(p.guard) && sql.contains(p.boundary));
            assert!(sql.contains("LIMIT 21 OFFSET 5"));
        }
    }
}

#[cfg(test)]
mod eligible_cache_runtime_tests {
    use super::*;
    use crate::backends::postgres::PostgresConfig;
    use crate::tenant::{TenantId, TenantPermissions};
    use crate::types::{SearchParamType, SearchParameter, SearchValue};
    use serde_json::json;
    use testcontainers::{ImageExt, runners::AsyncRunner};
    use testcontainers_modules::postgres::Postgres;

    fn gender_query() -> SearchQuery {
        SearchQuery::new("Patient").with_parameter(SearchParameter {
            name: "gender".into(),
            param_type: SearchParamType::Token,
            values: vec![SearchValue::eq("male")],
            ..Default::default()
        })
    }

    async fn ids(backend: &PostgresBackend, scope: &TenantContext) -> Vec<String> {
        backend
            .search(scope, &gender_query())
            .await
            .unwrap()
            .resources
            .items
            .iter()
            .map(|r| r.id().to_string())
            .collect()
    }

    #[tokio::test]
    async fn null_last_updated_rows_force_the_fallback_and_match_the_probe_path() {
        let container = Postgres::default()
            .with_tag("16-alpine")
            .start()
            .await
            .unwrap();
        let config = PostgresConfig {
            host: container.get_host().await.unwrap().to_string(),
            port: container.get_host_port_ipv4(5432).await.unwrap(),
            dbname: "postgres".into(),
            user: "postgres".into(),
            password: Some("postgres".into()),
            max_connections: 5,
            data_dir: Some(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data")),
            ..Default::default()
        };
        let backend = PostgresBackend::new(config).await.unwrap();
        backend.init_schema().await.unwrap();
        let tenant = "elig-cache";
        let scope = TenantContext::new(TenantId::new(tenant), TenantPermissions::full_access());
        for id in ["a", "b", "c"] {
            backend
                .create(
                    &scope,
                    "Patient",
                    json!({"resourceType":"Patient","id":id,"gender":"male"}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        let client = backend.get_client().await.unwrap();

        // 1. No NULL rows: the fact is learned and the direct shape is used.
        let first = ids(&backend, &scope).await;
        assert_eq!(first, vec!["c", "b", "a"]);
        assert!(
            crate::backends::postgres::null_timestamp_facts::param_has_no_null_rows(
                &client, tenant, "Patient", "gender"
            )
            .await
        );

        // 2. Both SQL shapes return identical rows when no NULL row exists.
        let pred = "param_name = 'gender' AND value_token_code = $3";
        let run = |with_probe: bool| {
            let sql = fast_path_sql(&FastPathParts {
                pred,
                guard: "",
                boundary: "",
                order: "last_updated DESC, resource_id ASC",
                offset: "",
                outer_order: "sort_key DESC, id ASC",
                limit: 21,
                with_probe,
            });
            let client = &client;
            async move {
                client
                    .query(&sql, &[&tenant, &"Patient", &"male"])
                    .await
                    .unwrap()
                    .iter()
                    .map(|r| (r.get::<_, Option<String>>(0), r.get::<_, bool>(6)))
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(run(true).await, run(false).await);

        // 3. A NULL row appears behind the cache's back (another process).
        client
            .execute(
                "INSERT INTO search_index (tenant_id, resource_type, resource_id, param_name, value_token_code, is_contained, contained_type, contained_local_id) \
                 VALUES ($1, 'Patient', 'a', 'gender', 'male', TRUE, 'Patient', 'x')",
                &[&tenant],
            )
            .await
            .unwrap();
        // The probe shape now yields only the fallback sentinel...
        assert_eq!(run(true).await, vec![(None, true)]);
        // ...and once the fact is re-learned, the cache refuses the direct path.
        crate::backends::postgres::null_timestamp_facts::forget_tenant_for_tests(tenant);
        assert!(
            !crate::backends::postgres::null_timestamp_facts::param_has_no_null_rows(
                &client, tenant, "Patient", "gender"
            )
            .await
        );
        // Results through the fallback equal the earlier ones (the duplicate
        // NULL row must not duplicate or reorder the page).
        assert_eq!(ids(&backend, &scope).await, first);
    }
}
