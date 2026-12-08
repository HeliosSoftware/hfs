# FHIR Search — Implementation Assessment

This document assesses the Helios FHIR Server (HFS) implementation of FHIR Search against the
[FHIR R4+ Search specification](https://build.fhir.org/search.html). It is the narrative companion
to the **Backend Capability Matrix** in [`../README.md`](../README.md): the matrix gives the
per-backend ✓/◐/○/✗ grid; this document explains *what* each capability means, *where* it is
implemented (REST layer vs. persistence backend), and *what is missing*.

Last reconciled against the code: see git history of this file. Evidence is cited as
`crate/path:line` where useful.

## How a search request flows

```
HTTP request
  → helios-rest: parse query string → build SearchQuery        (crates/rest/src/extractors/)
  → helios-rest: terminology pre-processing (:in expansion)     (crates/rest/src/handlers/search.rs)
  → helios-persistence: SearchProvider::search(tenant, query)   (per-backend search_impl.rs)
  → helios-rest: post-process (_summary / _elements subsetting) (crates/rest/src/responses/subsetting.rs)
  → Bundle with self / next / previous links
```

The REST layer is **version-agnostic and backend-agnostic**: it parses essentially the full search
grammar into a `SearchQuery` (`crates/persistence/src/types/search_params.rs`). What actually
executes depends on the configured backend. Most gaps are therefore in the backends, not in REST.

Supported backends for search: **SQLite** (reference implementation), **PostgreSQL**, **MongoDB**
(partial native), **Elasticsearch** (search-optimized secondary). **S3** is storage-only and
returns `UnsupportedCapability` for all search operations (`backends/s3/storage.rs`). Cassandra and
Neo4j are not implemented.

## 1. Search parameter types

| Type | SQLite | PostgreSQL | MongoDB | Elasticsearch | Notes |
|------|:------:|:----------:|:-------:|:-------------:|-------|
| string | ✓ | ✓ | ✓ | ✓ | prefix (default), `:exact`, `:contains` |
| token | ✓ | ✓ | ✓ | ✓ | `system\|code`, `\|code`, `system\|`, code-only |
| reference | ✓ | ✓ | ✓ | ✓ | type modifier + `:identifier` (SQLite/PG/ES) |
| date | ✓ | ✓ | ✓ | ✓ | precision-aware ranges + all prefixes |
| number | ✓ | ✓ | ✓ | ✓ | implicit-precision ranges + all prefixes |
| quantity | ✓ | ✓ | ✓ | ✓ | value comparison + optional system/unit on all backends; `Range` targets indexed as an interval (#2602) |
| uri | ✓ | ✓ | ✓ | ✓ | exact + `:above`/`:below` prefix matching |
| composite | ✓ | ✓ | ✓ | ✓ | Group/slot matching in unfolded SQL and Mongo; folded PostgreSQL ordinary rows; ES nested instances |

The `resource` and `special` parameter types from the spec are modeled in the `SearchParamType`
enum but have no dedicated execution path beyond the special common parameters below.

**Composite:** the REST layer resolves each component's type and code from its definition URL.
Unfolded SQLite, PostgreSQL and MongoDB rows share a `composite_group`; repeated component types
also match the per-type `composite_slot`. All components must match within one resource entity and
instance, so neither sibling contained resources nor different groups can complete a pair.
Ordinary SQL composite subqueries exclude contained rows. Elasticsearch evaluates inline component
values within one nested instance; SQL slot support does not change its repeated-type contract.

SQLite schema 38 and PostgreSQL schema 48 add nullable slots without backfilling old positions.
Repeated Token, Number, Quantity, String and Date components are supported by the unfolded SQL
readers (at most 255 components of one type). PostgreSQL Legacy ordinary search also reads valid
transitional folded Token/Number rows. Denormalized ordinary search retains folded columns with
at most two Token/Number components and one of each other family: Token–Quantity–Token works,
but repeated String/Date/Quantity and a third Token/Number return a named unsupported error for
ordinary or `_contained=both` searches. Reindexing does not make these shapes representable.
`_contained=true` reads unfolded rows in either PostgreSQL layout.

Ordinary composite `:missing=true|false` is presence-only: it bypasses SQL positional shape checks
and legacy-slot probes, including for otherwise unsupported declarations. Contained `:missing`
remains refused.

SQL refuses supported repeated-type positional searches when ambiguous old unfolded rows exist in
the requested tenant/type/parameter and top-level or contained scope, including no-match values,
IDs, counts and `_count=0`. MongoDB instead refuses when its component value probe encounters a
matching old row without a slot. Distinct-type and valid folded composites remain usable.
Upgrade every writer first, then run a **tenant-wide**, non-clearing `POST /$reindex` (default
`clearExisting=false`); a type-limited rebuild misses contained resources stored under other
container types. Poll `GET /$reindex-status/{job_id}` on the **same node** until `status=completed`
and `errorCount=0`. First SQL startup can take longer while the sparse legacy-probe indexes build;
PostgreSQL creates its three ordinary family-aware probes under the startup advisory lock only for
Legacy, with a transaction-local unlimited statement timeout, and its contained probe for both
layouts. See [upgrade details](../README.md#sql-composite-slots-and-upgrade-recovery).

**Choice types (`value[x]`):** the extractor evaluates FHIRPath against schema-less JSON, where a
cast such as `value as Quantity` / `value.ofType(Quantity)` cannot resolve to the stored
`valueQuantity` field. `rewrite_choice_types` in `search/extractor.rs` rewrites these casts to the
concrete element name (`valueQuantity`, `medicationCodeableConcept`, `occurrenceDateTime`, …)
before evaluation. This fixed both composite value components and plain `value[x]` parameters
(e.g. `value-quantity`), which previously indexed nothing.

## 2. Search modifiers

| Modifier | SQLite | PostgreSQL | MongoDB | Elasticsearch |
|----------|:------:|:----------:|:-------:|:-------------:|
| `:missing` | ✓ | ✓ | ✗ | ✓ |
| `:exact` | ✓ | ✓ | ✓ | ✓ |
| `:contains` | ✓ | ✓ | ✓ | ✓ |
| `:text` | ✓ | ✓ | ✗ | ✓ |
| `:not` | ✓ | ✓ | ✗ | ✓ |
| `:of-type` | ✓ | ✓ | ✗ | ✓ |
| `:text-advanced` | ✓ | ✗ | ✗ | ✓ |
| `:above` / `:below` (URI) | ✓ | ✓ | ✗ | ✓ |
| `:above` / `:below` (token hierarchy) | †³ | †³ | †³ | †³ |
| `:in` / `:not-in` | †² | †² | †² | †² |
| `:identifier` (reference) | ✓ | ✓ | ✗ | ✓ |
| `:[type]` (reference) | ✓ | ✓ | ✓ | ✓ |
| `:code-text` | ✓ | ✓ | ✗ | ✗ |

² `:in` is expanded by the REST layer against a configured terminology server before the query
  reaches the backend (`crates/rest/src/handlers/search.rs`); `:not-in` returns `501 Not
  Implemented`. No backend resolves either modifier natively.
³ Token `:above`/`:below` (`code:below=system|code`) is resolved at the REST layer: the code and its
  descendants (`is-a`, for `:below`) or ancestors (`generalizes`, for `:above`) are expanded via the
  terminology server's `$expand`, then matched as a plain token OR list. Works on every backend when
  `HFS_TERMINOLOGY_SERVER` is configured; URI `:above`/`:below` is separate and native (above).

When a terminology expansion for `:in` or token `:above`/`:below` (², ³) fails,
`Prefer: handling=strict` fails the search (`400`/`422`/`501`/`503`) and lenient handling drops
the parameter with a searchset warning entry (#3466; see
[`crates/rest/README.md`](../../rest/README.md)).

The REST layer parses **all** of these modifiers (`crates/rest/src/extractors/search_query_builder.rs`)
regardless of backend; unsupported ones either no-op, error, or (for some ES/Mongo cases) return no
matches. MongoDB fails closed with an explicit error on unsupported modifiers; Elasticsearch tends
to silently match nothing — see Known Limitations.

## 3. Comparator prefixes

All nine prefixes (`eq`, `ne`, `gt`, `lt`, `ge`, `le`, `sa`, `eb`, `ap`) are parsed by REST and
honored by the date / number / quantity handlers on SQLite, PostgreSQL, MongoDB, and Elasticsearch.
Prefixes are only extracted for ordered types; a token value such as `appended` is preserved
verbatim and not misread as the `ap` prefix (regression-tested in the REST extractor).

## 4. Special / common parameters

| Parameter | Where handled | SQLite | PostgreSQL | MongoDB | Elasticsearch |
|-----------|---------------|:------:|:----------:|:-------:|:-------------:|
| `_id` | backend | ✓ | ✓ | ✓ | ✓ |
| `_lastUpdated` | backend | ✓ | ✓ | ✓ | ✓ |
| `_tag` / `_profile` / `_security` / `_source` | backend (token/uri) | ✓ | ✓ | ✓ | ✓ |
| `_text` (narrative) | backend FTS | ✓ | ✓ | ✗ | ✓ |
| `_content` (full content) | backend FTS | ✓ | ✓ | ✗ | ✓ |
| `_filter` | backend | ✓ | ✗ | ✗ | ✗ |
| `_has` (reverse chaining) | REST + backend | ✓ | ✓ | ✗ | ✗ |
| `_type` (system search) | — (REST refuses system-level search with `501`, #1338) | ✗ | ✗ | ✗ | ✗ |
| `_list` | passthrough param | ○ | ○ | ○ | ○ |
| `_in` (R5/R6 only) | resolved application-side to an `_id` filter (List `entry.item`, enumerated Group `member.entity`); no per-backend support needed, so ○ here means "nothing to implement in the backend", not "unsupported" | ○ | ○ | ○ | ○ |
| `_query` | — | ✗ | ✗ | ✗ | ✗ |
| `_contained` / `_containedType` | REST capability gate + backend entity matching | ✓ | ✓ | ✓ | ✓ |

`_contained=true|both` requires contained-search capability (501 otherwise). It cannot be combined
with `_list`, `_has` or a forward chain (named 400), because those criteria select top-level IDs.
These checks also run before the wildcard compartment page cap, including `_count=0`, without
executing storage searches. Compartment search remains GET-only; type search supports GET and POST
`_search`. Async list/chain resolution runs only for searches that will execute. A zero-sized
wildcard page does not acquire a total from searches that never ran.

`_filter` is parsed and executed only by the SQLite backend (full expression parser in
`backends/sqlite/search/filter_parser.rs`). Note the REST layer does not give `_filter` special
handling; SQLite picks it up as a recognized parameter name. On other backends `_filter` is
effectively a no-op.

Inside `_filter`, the `ap` operator follows the `ap` search prefix: on a date it uses the shared
date window, and on a quantity column (`value-quantity`, `dose-quantity`, `age`) it is the closed
range `[v - m, v + m]` with `m = max(0.1 * |v|, implicit_precision / 2)` (`approx_range`), emitted as
`BETWEEN`. `ap` has no defined meaning on string, token, reference or URI columns, so it matches
nothing there (a logged warning, never a substring match), as does a non-numeric quantity literal.

## 5. Chaining, reverse chaining, include/revinclude

| Capability | SQLite | PostgreSQL | MongoDB | Elasticsearch |
|------------|:------:|:----------:|:-------:|:-------------:|
| Forward chained params (N-level) | ✓ | ✓ | ◐ | ◐ |
| Reverse chaining (`_has`), incl. **nested** | ✓ | ✓ | ◐ | ◐ |
| `_include` / `_revinclude` | ✓ | ✓ | ✓ | ✓ |
| `:iterate` on include | ✓¹ | ✓¹ | parsed | ✓ (inline) |
| `_include=Type:*` wildcard | ✓ | ✓ | ✓ | ✓ |

The REST layer resolves chained and reverse-chained parameters before backend search:
`search::resolve_chains` issues one plain `search()` per chain hop and folds the result into an
`_id` filter. SQLite and PostgreSQL also have native chain query builders for direct backend
use. When the resolved `_id` set is large, SQLite binds one JSON array and expands it with
`json_each`; PostgreSQL binds one `text[]` and tests membership with `ANY` or `ALL`.

**Nested `_has`** (`_has:Observation:subject:_has:Provenance:target:agent=X`) is resolved
recursively by `resolve_reverse_chain`: the inner chain selects the qualifying source resources by
id, then the outer level collects their references to the base type. A reverse-depth cap
(`ChainConfig::max_reverse_depth`, default 4) is enforced.

**Include resolution (`_include`/`_revinclude`).** Every `IncludeProvider` implementation (SQLite,
Postgres, Elasticsearch, MongoDB, Composite) delegates to the single backend-agnostic
`core::resolve_includes_iterative`. SQLite, Postgres and Elasticsearch leave `included` empty in
their own `search()` and let the REST handler run that resolver as the `Full` pass. MongoDB is the
only backend that calls it inline, from within its own `search()`, but only for hop 1 — bounded by
the `HFS_MONGODB_MAX_INCLUDED_RESOURCES` directive (a truncated result is flagged with an
`OperationOutcome` marker, see note ¹) — so the REST handler still finishes any `:iterate` hops
afterward. References are extracted through the search-parameter registry's FHIRPath expression (so
a parameter whose name differs from its JSON field — e.g. Patient `organization` →
`managingOrganization` — resolves correctly), and the referenced/referencing resources are fetched
with `search()`.

¹ `:iterate` transitively follows includes of already-included resources (depth-capped, deduped) via
  `resolve_includes_iterative` for the `Full` pass, or `resolve_includes_iterate_continuation` for
  the `Continuation` pass that picks up after MongoDB's inline hop 1. Both spellings are accepted:
  `_include=Obs:subject:iterate` and the spec's `_include:iterate=Obs:subject`. `_include=Type:*`
  expands at query-build time to one directive per reference search parameter of `Type`.

## 6. Result control (paging, sort, total, summary, elements)

These are parsed and largely orchestrated by the REST layer.

| Parameter | Status | Notes |
|-----------|--------|-------|
| `_count` | ✓ | page size; `_offset`/`_cursor` for paging |
| `_sort` | ✓ | SQLite/PG sort by any indexed param; see below |
| `_total` | ✓ | `accurate`/`estimate` populate `Bundle.total` (incl. SQLite/PG via `search_count`); `none`/absent omit it |
| `_summary` | ✓ | `true`/`text`/`data`/`count`/`false`, applied in `subsetting.rs`; adds `SUBSETTED` `meta.tag` |
| `_elements` | ✓ | applied post-search with nested-path support; adds `SUBSETTED` `meta.tag` |
| `_include` / `_revinclude` | ✓ | see §5 |
| `_maxresults` | ✗ | not handled |
| `_score` | ✗ | bundle field exists but is never populated |
| Bundle `self` link | ✓ | echoes executed params |
| `next` / `previous` links | ✓ | cursor-based |
| `first` / `last` links | ✗ | not generated |

**`_sort` detail.** `_sort` is parsed into `SearchQuery.sort`; the REST layer resolves each sort
field's type from the registry (`SortDirective.param_type`). On SQLite and PostgreSQL, `_id` and
`_lastUpdated` sort on the `resources` table, while any other indexed parameter sorts on a
correlated subquery into `search_index` — `MIN(value_col)` for ascending, `MAX(value_col)` for
descending (FHIR multi-value sort), with the value column chosen by the parameter type. Cursor
(keyset) pagination is consistent with the sort: the boundary row's sort value is selected, encoded
into the opaque `PageCursor` alongside the id, and the next/previous page applies a keyset `WHERE`
`(sort_expr, id)` comparison on it — so deep paging preserves the order. A multi-field `_sort`
returns a single page (no cursor) rather than risk an inconsistent keyset. MongoDB sorts by
`_id`/`_lastUpdated` only and cannot combine a custom sort with cursor pagination; Elasticsearch
sorts on its mapped fields via `search_after`.

## 7. Known limitations & roadmap

Ordered roughly by impact:

1. **Multi-field `_sort` + cursor** — single-field sorts (and the default `_lastUpdated`) page
   correctly via the keyset cursor on SQLite/PG. A multi-field `_sort` currently returns a single
   page (no cursor); extending the keyset to a multi-key tuple is the remaining work. MongoDB still
   sorts by `_id`/`_lastUpdated` only.
2. **Terminology-dependent modifiers** — `:in` and token `:above`/`:below` are resolved at the REST
   layer via terminology `$expand` (functional when `HFS_TERMINOLOGY_SERVER` is set; no native
   in-backend resolution). `:not-in` still returns `501` — negated value-set filtering is the
   remaining gap. A failed expansion fails the search under `Prefer: handling=strict` and is
   dropped with a searchset warning otherwise (#3466; see `crates/rest/README.md`).
   URI `:above`/`:below` (hierarchical prefix, no service needed) *is* implemented on SQLite/PG/ES.
3. **PostgreSQL modifier gaps** — only the `:text-advanced` modifier remains unimplemented relative
   to SQLite (`:exact`, `:contains`, `:not`, `:missing`, `:of-type`, URI `:above`/`:below`, and
   composite parameters are all supported now).
4. **MongoDB native search gaps** — `_text`/`_content` and most modifiers beyond
   `:exact`/`:contains` are unsupported. (Quantity search is now implemented;
   chained/`_has` work via the REST-layer resolver.)
5. **Elasticsearch gaps** — `_filter` unsupported. (Composite now evaluates components via inline
   nested objects; chained/`_has` now work via the REST-layer resolver — see below.)
6. **REST result params** — `_maxresults`, `_score`, `_query` unsupported; Bundles omit
   `first`/`last` paging links.
7. **Quantity `Range` targets** (#2602) — `onset-age`, `abatement-age` and `context-quantity` also
   select a `Range`. It is indexed as the closed interval `[low, high]` on one row (a missing bound
   is open, stored as `f64::MIN`/`f64::MAX`; a `Quantity`/`Age` is a point with `high = value`), and
   the prefixes compare against the interval the way date prefixes do for a `Period`: `eq` when the
   search range contains it, `gt`/`ge` on `high`, `lt`/`le` on `low`, `sa` on `low`, `eb` on `high`,
   `ap` on overlap with `[v-m, v+m]`. All four backends store a high bound with an index leading
   with it. Elasticsearch rewrites nothing: `Quantity`/`Age` need no reindex (filters fall back to `value`
   for an entry without `high`, and sorts read `value`), a `Range` with `low != high` adds one sort-only
   nested entry (`sort_name`, upper bound as `value`, no `name`) for descending sorts, and only `Range`
   values stored before the upgrade need `POST /<type>/$reindex`. On the other backends a pre-#2602 writer leaves rows without `high` (missing `eq`/`gt`/`ge`/`eb`/`ap`, and `ne` only matches below the range): PostgreSQL covers it with a temporary insert trigger (`trg_search_index_quantity_high`, removed by a later migration), MongoDB refuses to start an old binary (schema 18) and repairs such rows at every startup, SQLite refuses an old build (schema 49). See the README, "Mixed versions during the upgrade". SQLite
   `_filter` evaluates quantity comparisons against the interval and supports `onset-age`,
   `abatement-age` and `context-quantity`. Known limits: composite token+quantity parameters index
   only `Quantity`/`Age` points and `Range` values with `low == high` (a `Range` with `low != high`,
   including an open side, is skipped in a composite row), and an ascending sort uses `low` so a
   range with no `low` sorts first.
8. **Quantity UCUM canonicalization** (schema v10) — the index stores a dimension-canonical
   value/unit (`value_quantity_canonical_value`/`_unit`) computed via
   `helios_fhirpath::ucum::canonicalize_quantity`, so `1|g` matches `1000|mg`.
   - **SQLite: complete** — writer populates canonical columns; the quantity handler matches the
     canonical columns (search bounds canonicalized to preserve implicit precision) OR the raw unit.
   - **Elasticsearch: complete** — canonical `value`/`unit` stored in the `quantity` nested object;
     the handler ORs a canonical range (bounds canonicalized) with the raw match (integration-tested
     against a live ES container).
   - **Postgres: complete** — writer populates canonical columns; the quantity handler ORs a
     range-based canonical predicate (bounds canonicalized; eq uses an implicit-precision range that
     also absorbs float-conversion noise) with the raw match. Integration-tested against a live PG
     container.
   - A **reindex backfill** (`ReindexRequest`) is required to populate canonical columns for
     resources written before the upgrade; un-reindexed rows fall back to raw unit matching.

   All three searchable backends (SQLite, Postgres, Elasticsearch) now match UCUM-equivalent units.
9. **Accent-insensitive string search** (schema v10) — string search folds case **and** accents via
   NFD + combining-mark stripping (`unicode-normalization`, shared `search::fold_text`), stored in
   `value_string_folded`.
   - **SQLite: complete** — default/`:contains`/`:text` match the folded column ORed with the raw
     (case-insensitive) column; `:exact` stays case/accent-sensitive.
   - **Postgres: complete** — `COALESCE(value_string_folded, value_string) ILIKE` against a folded
     pattern (raw fallback keeps non-accented pre-reindex rows matching case-insensitively).
   - **Elasticsearch: complete** — a `folded` keyword field (written via `fold_text`) is matched
     (wildcard) ORed with the raw field; integration-tested against a live ES container.
   - Pre-reindex rows need the **reindex backfill** for accent-insensitivity.
10. **Canonical `url|version` references** — versioned reference matching is now version-agnostic
   (`Patient/1/_history/2` ⇄ `Patient/1`, via `strip_reference_version`, on SQLite/PG/ES). The
   remaining gap is canonical `url|version` hierarchy for reference `:above`/`:below`; `:identifier`
   also assumes a `Type/id` reference shape.
   - **Known backend difference (#2495):** reference `:above` with a versioned URL
     (`subject:above=http://example.org/fhir/Patient/p1/_history/1`) does not strip the version from
     the query value on any backend. PostgreSQL and MongoDB strip `/_history/<vid>` from the stored
     reference when writing, so they also return a resource stored as `.../Patient/p1/_history/2`;
     SQLite and Elasticsearch store the reference as written and return only the unversioned one.
     Documented, not aligned; the divergences are recorded in the shared modifier parity suite.
   - **Upgrade note (#2495):** the shared extractor now parses versioned references
     (`.../Type/id/_history/N`, optionally with `?query`/`#fragment`) to their target `Type/id`.
     Elasticsearch documents indexed before the upgrade carry the wrong `resource_type`/`resource_id`
     for such references (`_history`/`N`, or none), so run a tenant-wide `POST /$reindex` after
     upgrading for `:Type` and bare-id reference searches to find them (the same limitation applies
     to the `reference_target` field added by #2394).
11. **Ordered-value boundary semantics** — **done** (SQLite, Postgres, Elasticsearch). Comparator
    prefixes now match against the search value's implicit-precision range boundaries per spec:
    `ge → x≥lo`, `le → x<hi`, `gt`/`sa → x≥hi`, `lt`/`eb → x<lo` (range `[lo, hi)`), for number,
    quantity, and date (date falls back to scalar for full-precision instants). Postgres also gained
    implicit-precision `eq`/`ne` ranges for number/date (was exact). Shared `search::range` helper.

**Recently landed (REST layer).** Repeated query parameters are now preserved as FHIR AND semantics
(previously collapsed to last-wins by `HashMap` extraction); `Prefer: handling=strict` rejects
unknown search parameters with `400` on type-level search — including `_`-prefixed names outside
the set of global parameters the server honours (`_typo`, `_language`, …), which used to bypass the
check wholesale — while the lenient default ignores them for real: dropped from the executed query,
omitted from the searchset `self` link, and reported in an `entry.search.mode = outcome`
`OperationOutcome`;
`_include`/`_revinclude` (with `:iterate` and `Type:*` wildcard) resolve on SQLite/Postgres;
nested `_has` resolves; `Bundle.total` populates on SQLite/Postgres; and `_summary`/`_elements`
responses carry the `SUBSETTED` tag.

**Chaining dispatch (resolved).** Chained (`subject.name=Smith`) and reverse-chained
(`_has:Observation:subject:code=1234`) searches are parsed into `SearchQuery` (`param.chain`,
`reverse_chains`), but the 2-arg `SearchProvider::search` does not act on them. The REST search
handler now calls `search::resolve_chains` first: a backend-agnostic resolver that performs the
chain as application-side joins (one plain `search()` per hop, results folded into an `_id`
filter), then runs the rewritten query. This works for any `SearchProvider`, so chained and `_has`
queries are functional end-to-end on SQLite, PostgreSQL, MongoDB, and Elasticsearch. SQLite and PG
also expose native chain builders for direct backend use.

SQLite is the most complete backend and serves as the reference for the others; PostgreSQL is now
at near-parity (only `:text-advanced` remains).
