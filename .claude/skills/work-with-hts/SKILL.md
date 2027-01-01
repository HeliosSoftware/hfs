---
name: work-with-hts
description: Work on the HFS Terminology Server. Use for hts runtime configuration, HTS APIs, terminology import, bootstrap sync, CodeSystem, ValueSet, ConceptMap, SNOMED, LOINC, RxNorm, ICD-10-CM, and HFS terminology integration.
---

# HTS

Use this when working on the `hts` binary or terminology server behavior.

## Running

```bash
# Default: SQLite, port 8090
cargo run --bin hts

# Custom database path and port
HTS_DATABASE_URL=./my-terminology.db HTS_SERVER_PORT=9090 cargo run --bin hts
```

## Environment

| Variable | Default | Description |
|---|---|---|
| `HTS_SERVER_PORT` | `8090` | Server port |
| `HTS_SERVER_HOST` | `127.0.0.1` | Host to bind. A non-loopback bind logs a startup warning unless `HTS_API_TOKEN` is set |
| `HTS_API_TOKEN` | none | Shared bearer token (`--api-token`). When set, every `PUT`/`DELETE`/`PATCH`, `POST /CodeSystem`, `POST /ValueSet`, `POST /ConceptMap`, `POST /import`, `$closure` (`POST /$closure`, `POST /ConceptMap/$closure`) and `POST /ui/hts/import` need `Authorization: Bearer <token>`, else `401` with `WWW-Authenticate: Bearer` and an OperationOutcome. Reads, the read operations sent by `POST` (the `POST /` batch included) and `/health`, `/metrics` stay open. Unset or empty: every route open. Compared in constant time, never logged |
| `HTS_ALLOWED_HOSTS` | (empty) | Host names requests may be addressed to (comma-separated, `*` for any); others get 421. More than one `Host` header gets 400, whatever this is set to. Empty: loopback names on a loopback bind, no check on any other bind |
| `HTS_LOG_LEVEL` | `info` | Log level: error, warn, info, debug, trace |
| `HTS_DATABASE_URL` | `./data/hts.db` | SQLite file path or PostgreSQL connection URL |
| `HTS_STORAGE_BACKEND` | `sqlite` | Storage backend; postgres when built with `--features postgres` |
| `HTS_BOOTSTRAP_DIR` | none | Directory of terminology files imported on startup |
| `HTS_MAX_BODY_SIZE` | `10485760` | Max request body size in bytes, applied after decompression |
| `HTS_MAX_SEARCH_PAGE_BYTES` | `10485760` | Max size in bytes of the entries on one search page; a page that would exceed it ends early with a `next` link, and always holds at least one entry |
| `HTS_BATCH_SLOTS` | `16` | How many batches (`POST /` and `$batch-validate-code` together) run at once, from 1 to 256 (`MAX_BATCH_SLOTS`); at most 4 times as many wait, any beyond that get 503 at once; each may hold 8 MiB of results |
| `HTS_EXPANSION_CACHE_BYTES` | `1073741824` | Bytes of computed ValueSet expansions the PostgreSQL backend keeps in memory (about 75 bytes a code); one may take half of it. Too small a value makes every page of an evicted expansion a full computation. SQLite ignores it |
| `HTS_ENABLE_CORS` | `true` | Enable CORS |
| `HTS_CORS_ORIGINS` | `*` | Allowed CORS origins. A write (`POST /import`, resource create, update or delete, `$closure`) sent by a page on another origin is refused with `403` unless its origin is listed here explicitly; `*` lists none. Reads and non-browser clients are not affected |
| `HTS_UI_FRAME_ANCESTORS` | (unset) | Origins allowed to show the HTS web UI inside a frame, separated by commas or spaces: `self` and exact origins such as `https://portal.example.org`. Unset, nobody may: every `/ui/hts` response carries `Content-Security-Policy: frame-ancestors 'none'` and `X-Frame-Options: DENY`. A list with an invalid entry (a wildcard, a path) is ignored with a warning. Whatever the list, every `/ui/hts` response also carries `X-Content-Type-Options: nosniff` and `Referrer-Policy: same-origin`. |

## Bootstrap Directory Sync

When `HTS_BOOTSTRAP_DIR` points at a directory, HTS synchronizes recognized files into the database on every startup. Each recognized file is hashed with SHA-256 and recorded in a `bootstrap_imports` ledger keyed by file name. A file imports only when the hash is absent or changed.

- Adding a new file imports it on the next restart.
- Replacing a file with a newer terminology release re-imports it. Imports upsert on canonical `(url, version)`, so a new version coexists with the old and a same-version re-import refreshes in place.
- Unchanged files are skipped without reparsing.
- RxNorm RRF directory signatures are derived from immediate children's `(name, size)` instead of full content hashing to avoid rereading multi-gigabyte folders on every boot.

## API Endpoints

| Operation | Method | URL |
|---|---|---|
| health | GET | `/health` |
| capabilities | GET | `/metadata` |
| lookup | POST | `/CodeSystem/$lookup` |
| validate code, CodeSystem | POST | `/CodeSystem/$validate-code` |
| subsumes | POST | `/CodeSystem/$subsumes` |
| expand | POST | `/ValueSet/$expand` |
| validate code, ValueSet | POST | `/ValueSet/$validate-code` |
| translate | POST | `/ConceptMap/$translate` |
| closure | POST | `/$closure`, `/ConceptMap/$closure` |
| import bundle | POST | `/import` |
| CRUD | GET/POST/PUT/DELETE | `/CodeSystem/:id`, `/ValueSet/:id`, `/ConceptMap/:id` |

`$closure` maintains closure tables stored in the database (`closure_tables` and `closure_table_{resources,concepts,ancestors,entries}` in both backends' `schema.rs`; SQL in `backends/{sqlite,postgres}/closure_table.rs`, request reading, limits and ConceptMap building shared in `backends/closure.rs`). Calls on a named table: only `name` (or `reset=true`) initialises it at version 0, keeping any `tx-resource` CodeSystems with it; `concept` adds concepts and returns the entries they make (version +1 when a concept was new); `version` resynchronises; `dispose=true` deletes it. The answer is a bare `ConceptMap` (not `Parameters`) with `version`; an entry is `element` = narrower code, `target` = subsuming code, `equivalence=subsumes` (R4/R4B) or `relationship=source-is-narrower-than-target` (R5/R6). Add/resync on an uninitialised table is 404. Limits (fixed, no env var): 1000 `concept` parameters per request and 50,000 `target` entries per answer, 10,000 concepts, 250,000 entries and 1,000,000 stored ancestors per table, 250,000 ancestors per request, 5 MiB of kept `tx-resource`, 1000 tables, otherwise 422 `too-costly`; at most 8 answers are built at once on either backend, a request waiting up to 5 s for a slot and then getting 503 with `Retry-After: 5` and an OperationOutcome `throttled` (`RequestSlots` in `crates/hts/src/slots.rs`, `AppState::with_closure_slots`). The answer is a typed `ClosureConceptMap` (`crates/hts/src/types.rs`) serialized straight into the response buffer, not a `serde_json::Value` tree.

`POST /` batch limit (fixed, no env var): a Bundle may carry at most 1000 entries (`MAX_BATCH_ENTRIES` in `crates/hts/src/operations/batch.rs`); more is refused as a whole, before any entry runs, with 422 `too-costly` rather than per-entry outcomes. The entries of the answer may take 8 MiB together (`MAX_BATCH_RESPONSE_BYTES`); past that the whole Bundle is 422 as well. An `entry` that is not an array is 400. `$batch-validate-code`, on `ValueSet` and on `CodeSystem`, has the same cap on `validation` parameters (`MAX_BATCH_VALIDATIONS` in `batch_validate.rs`) and the same 8 MiB limit on its answer (both build it with `ResponseEntries` in `batch.rs`). Both run in the same batch slots (`HTS_BATCH_SLOTS`, default 16, set by `create_app` with `AppState::with_batch_slots`; 5 s wait, then 503 `throttled`; at most 4 x `HTS_BATCH_SLOTS` requests wait, any beyond that get the 503 at once); the `BatchBody` extractor reads the bytes, takes the slot and then parses them. `Accept-Language` applies to the `$validate-code` entries of `POST /` and to `$batch-validate-code`, where a `displayLanguage` of the batch or of one `validation` wins.

Other request limits (fixed, 422 `too-costly`):

| Limit | Value | Constant |
|---|---|---|
| `coding` of a CodeableConcept | 100; `$translate` 20 (more is 400) | `MAX_CODEABLE_CONCEPT_CODINGS` (`operations/params.rs`); `MAX_CODINGS` (`operations/translate.rs`) |
| `useSupplement` / `property` parameters | 32 / 256 | `MAX_USE_SUPPLEMENTS`, `MAX_PROPERTY_PARAMS` (`operations/params.rs`) |
| Inline ValueSet: `include` + `exclude` entries (contained ValueSets included) / `valueSet[]` references of one | 1000 / 64 | `MAX_COMPOSE_ENTRIES`, `MAX_COMPOSE_VALUE_SET_REFS` (`operations/params.rs`; VCL sets too) |
| Serialized expansion | 64 MiB | `MAX_EXPANSION_BYTES` (`operations/expand.rs`) |
| `$translate` matches per request | 1000 | `MAX_TRANSLATE_MATCHES` (`backends/mod.rs`), counted after the weaker maps are dropped and before the target scope is applied |
| `$translate` mappings read per code | 50,000 | `MAX_TRANSLATE_ROWS` (`backends/mod.rs`), counted before the weaker maps are dropped; `targetSystem` does not reduce them |
| `$translate` match content (`dependsOn`, `product`, ...) / ConceptMap groups read, per request | 8 MiB / 10,000 | `MAX_TRANSLATE_CONTENT_BYTES` / `MAX_TRANSLATE_GROUPS` (`backends/mod.rs`) |
| `$lookup` children | 10,000 | `MAX_LOOKUP_CHILDREN` (`backends/mod.rs`); refused when `child` is named, else the first 10,000 are listed. `parent`, `child` and `inactive` are read only when requested |
| Codes one compose expansion gathers | 3,000,000; on PostgreSQL 100 x `HTS_MAX_EXPANSION_SIZE` if more (never raised by the header) | `MAX_EXPANSION_WORK`, `ExpansionBudget` and `RefMemo` (`backends/expansion_budget.rs`, both backends), `with_expansion_load_limit` |
| Concepts read by the terms of one ECL expression (SQLite; hierarchy filters evaluated as ECL too) | 3,000,000 | `MAX_ECL_CONCEPTS_READ`, `ReadBudget` (`ecl/evaluator.rs`); `ExpansionTooCostly` |
| Repeated compose designations and extensions | 64 MiB | `MAX_COMPOSE_CONCEPT_BYTES` (`operations/expand.rs`) |
| `validation` entries or codings x bytes of shared parameters | 256 MiB | `MAX_FAN_OUT_BYTES` (`operations/params.rs`) |
| `concept_closure` rows of a code system | 200,000,000 | `MAX_CLOSURE_ROWS` (`backends/concept_closure.rs`); imports are 422 and store nothing. A `POST`/`PUT` of a CodeSystem has 1,000,000 (`MAX_REST_CLOSURE_ROWS`), as its closure is built in the request. `with_max_closure_rows` changes the limit for imports, and lowers it for both. A deferred load is measured at the end: `rebuild_closures` / `finalize_after_bootstrap` return a `ClosureRebuild` that tells the systems refused in that call (`finalize=true` is 207 with `errors`, `hts import` exits 2) from those refused before (`closures_still_refused`, not an error); startup logs it and goes on. The refused system is kept in `concept_closure_refused`: reads of its closure are 422 naming it (`ensure_closure_usable` in each backend's `schema.rs`; call it before any new query on `concept_closure` that answers a request) until the closure is built or the system is replaced or deleted, with the limit it exceeded: it is not measured again under that limit unless `concept_closure_stale` marks it. Reads that walk `concept_hierarchy` (`$subsumes` on PostgreSQL, ECL, `child-of`, `$closure`) keep answering |

Backend response memos (`backends/response_cache.rs`) are `state::BoundedCache`s: entry limit, byte budget, random eviction, and SHA-256 keys over the serialized inputs. Computed PostgreSQL expansions live in `backends/postgres/expansion_cache.rs` (`HTS_EXPANSION_CACHE_BYTES`, 1 GiB, set with `with_expansion_cache_bytes`; single flight), each as a `CompactExpansion` (`compact_expansion.rs`: one shared text, systems and versions stored once, rare fields out of line) that builds `ExpansionContains` only for the page asked for; one is kept whatever its number of codes, up to half of the budget. Large values are measured before the cache locks are taken and evicted ones are freed after (`BoundedCache::insert_measured`). All in-memory caches are per process and never expire: after a CLI import or a write through another replica, restart the other servers. Pages of one expansion may be computed, kept in memory or read from `value_set_expansions`, so all three must give one order: `ord` stores it on PostgreSQL, `rowid` on SQLite (also for the inline composes in `implicit_expansion_cache`, which feed the in-memory index after an eviction or restart), and a lone `is-a` / `descendent-of` filter keeps the order the closure is read in.

Error mapping: `HtsError::status()`, `issue_code()` and `to_outcome()` in `crates/hts/src/error.rs` are the only place a variant becomes a status, an issue code and an OperationOutcome; the direct endpoints and the `POST /` entries share them. Use `ExpansionTooCostly` for a limit on evaluating a ValueSet (it carries the `VALUESET_TOO_COSTLY` message id) and `TooCostly` for a limit on the request itself.

One hierarchy for every operation (#4131). Edges come from nested concepts, from parent properties and from child properties, taken together; a concept may have several parents. Which property states edges is decided in one place, `HierarchyProperties` in `crates/hts/src/import/hierarchy_edges.rs`: declared with uri `http://hl7.org/fhir/concept-properties#parent` / `#child` under any code (THO's `subsumedBy`), or coded literally `parent` / `child` (a `child` declared with another uri is not the hierarchy; a `parent` declared with another uri still is, #4287); only `code` values; a value is resolved to a stored code through `CodeSpellings` (ignoring case when the code system is not case sensitive, by `code_case::stored_spelling`: several spellings name none). `ParsedConcept::edges()` is what both import writers and `$closure`'s `TxHierarchies` iterate. Storage is unchanged: `concept_hierarchy` (direct edges) and `concept_closure` (every ancestor/descendant pair, each concept with itself, built for every code system that has concepts, also one without edges). `$subsumes`, the `is-a` / `descendent-of` / `is-not-a` / `child-of` / `descendent-leaf` / `generalizes` filters, `$validate-code`, `$lookup` parent/child, `?fhir_vs=isa/` and nested `$expand` read those two tables on both backends; `crates/hts/tests/property_hierarchy.rs` asks both the same ~2,900 requests and compares the answers. A cycle is kept as stated and logged at closure build (`HierarchyCycles`). `$subsumes` refuses a `hierarchyMeaning` other than `is-a` (400 `not-supported`, `ensure_hierarchy_means_subsumption`) and answers an unknown code with 400 `code-invalid` / `invalid-code` naming code, system and parameter. Startup upgrades an older database in two steps: `migrate_property_hierarchy[_pg]` (once, marker `#migration:property-hierarchy-4131` in `bootstrap_imports`, reads only rows of candidate property codes through the `(property, value)` index) and `migrate_concept_closure[_pg]` (every start; builds a closure for each code system that has concepts and none). The closure limit of `backends/concept_closure.rs` (`MAX_CLOSURE_ROWS`, `MAX_REST_CLOSURE_ROWS`) applies to the edges the upgrade adds as to any others: a system over it is marked in `concept_closure_refused` and every reader of `concept_closure`, `descendent-leaf` included, calls `ensure_closure_usable` first; a new reader must too. At start and in `rebuild_missing_closures` a code system that is in the resource store (written with `POST`/`PUT`) is held to `MAX_REST_CLOSURE_ROWS`, an imported one to `MAX_CLOSURE_ROWS` (`RestWritten` in `sqlite/schema.rs`, the `rest_written` column of the query in `postgres/schema.rs`). `Walk::started_in_a_cycle` is what reports a cycle.

`$translate` without `url` answers only from the matching ConceptMaps of the strongest authority rank (#3225): when a map owned by its package or written by a native importer (`authority_rank` 0; the SNOMED CT association-refset maps are ranked this way) matches, maps of unknown provenance (`/import`, CRUD, CLI bundles; a `NULL` rank counts as unknown) add no targets. That hides a local map from the same code to another code system too: pass `targetSystem` or `url` to reach it. With `url`, only that map answers. See `crates/hts/docs/ig-publisher-compatibility.md` §2a.

`$translate` request and answer (#4129): both builds read the R4 names (`code`, `system`, `coding`, `codeableConcept`, `targetsystem`, `source`, `target`, `reverse`) and the R5 names (`sourceCode`, `sourceSystem`, `sourceCoding`, `sourceCodeableConcept`, `targetSystem`, `targetCode`, `targetCoding`, `targetCodeableConcept`, `sourceScope`, `targetScope`), plus `url` (`url|version` allowed) and `conceptMapVersion`. An R5 build refuses `reverse` with 400 `not-supported`. The answer is `result`, `message`, `match*`, `error*` (a target that is not a code of its code system), `used-conceptmap*` and `issues`; a match has `concept` or `noMap`, `relationship` (R5) or `equivalence` (R4, converted from whichever vocabulary the map was written in), `originMap` as `url|version` (R4 also `source`), `sourceConcept`, comments, `dependsOn` / `product`. A named map that gives no translation, an unknown one included, is 200 with `result=false` and an `issues` OperationOutcome whose `operationoutcome-message-id` is one of `TRANSLATE_CONCEPTMAP_UNKNOWN`, `_SOURCE_SCOPE`, `_NO_GROUP`, `_TARGET_SCOPE`, `_NO_MAPPING`. A code without its code system is 400 unless the request names the map. The logic is one engine for both backends, `crates/hts/src/translate_engine.rs`; a backend supplies `translate_maps`, `translate_elements` (`backends/*/translate_store.rs`) and `concept_codes_present`. The codings of one call go through `ConceptMapOperations::translate_all` and share one `translate_engine::Reader`: its caches and every `MAX_*` budget are per request, a value set that cannot be evaluated is looked up once (never once per code), and `value_sets_resolvable` tells in one statement which map scopes resolve to a value set at all (a stored ValueSet, or a stored CodeSystem's `valueSet`), so a scope whose lookup could only fail is skipped; it must cover every form a backend's `validate_code` resolves from a stored row. `concept_map_groups` has one row per group, keyed by both systems and both versions (#4262), and an element row belongs to the group whose versions its `extra` repeats (`RowsByGroup`). New per-request work belongs in the `Reader`, with a budget. It reads `concept_map_groups` and `concept_map_elements.extra`; maps stored by an older HTS are indexed again from their resource at startup (`concept_maps.groups_indexed`). The scenarios both backends must pass are in `crates/hts/tests/common/translate_scenarios.rs`. Full description: "Translate a Code" in `crates/hts/README.md`.

REST writes cannot replace package content (#2898). `PUT` on a row whose
`authority_rank` is `AUTHORITY_OWNER` (imported from a package whose
`canonical` covers its URL, or a native importer's CodeSystem) answers `409`
with an OperationOutcome; `POST` of the same `url|version` is a 409 too. The
check is `refuse_package_content` in `operations/crud.rs`, reading the rank
through `CrudTransaction::authority_rank` on each backend. `DELETE` stays
allowed, and reimporting the package restores the content. REST-created,
unattributed and unranked rows stay writable.

Unknown `modifierExtension` / `implicitRules` (#4125): CRUD, `/import` and `hts import` store such a CodeSystem, ValueSet or ConceptMap and reads return it, but every operation that would use it answers 422 `business-rule` with the element path in `issue.expression` (`HtsError::UnknownModifier`). The same holds for a resource or parameter of the request. The rule, the walker and the request check are in `crates/hts/src/modifiers.rs` (`ensure_request_usable`, called at the top of each `process_*`); the stored verdict is the `use_refusal` column (`backends/*/use_refusal.rs`), read through an in-process index of the refused rows that `invalidate_caches` drops (one statement to reload, single flight); stored ValueSets a request names are followed forward through `value_set_references`, one statement per level. A `$translate` without `url` leaves refused maps out of its candidates instead of failing. Understood: no modifier extension, and the implicit rules `https://hl7.org/fhir/implicit-rules/omitted-mandatory-interversion-code`. Details: "Modifier extensions and implicit rules" in `crates/hts/README.md`. The same machinery refuses every use of a URL that a CodeSystem supplement shares with the code system it supplements (#4132, `RefusalKind::SupplementUrl`, 422 `invalid` / `version-error` / `CODESYSTEM_CS_SUPP_SAME_URL`, any version of the URL): those rows are not found through `use_refusal` but selected when the index is loaded (`SUPPLEMENT_URL_ROWS` in `backends/*/use_refusal.rs`), so rows stored before the rule are covered.

ValueSet reference cycles (#4132): `HtsError::CyclicValueSet` (422 `processing`, tx `vs-invalid`, `VALUESET_CIRCULAR_REFERENCE`, text `Cyclic reference detected between ValueSets: [a, b, a]`) from both backends, for includes and excludes, stored, `tx-resource` and contained value sets, on `$expand` and `ValueSet/$validate-code`. Build it with `HtsError::circular_reference(chain)`.

Unknown codes in a definition (#4132): `operations/invalid_content.rs` finds the codes a compose lists or filters the hierarchy on that the code system does not have (bounded: 16 code system versions, 5,000 codes, 10 reported, 20 confirmed one by one with `CodeSystem/$validate-code` after the batch lookup `concept_codes_present`, which finds codes in any case for a code system that is not case sensitive; reserved code spaces honoured). `$expand` stays 200 and adds an `expansion-issue` extension with a contained OperationOutcome (`attach_expansion_issues`); `ValueSet/$validate-code` adds a `VALUESET_INVALID_FOR_VALIDATION` error to a `result=false` answer (`report_invalid_value_set`, stored value sets only). `is-not-a` on an unknown code selects nothing on both backends.

Compose expansion parameters (#4132): `backends/compose_parameters.rs` reads the `valueset-expansion-parameter` extensions of a compose (at most 64). `system-version` is a version default for `$expand` (a stored value set resolved by URL is expanded again once it is read and declares one), `versionsMatch` is applied by both backends, and `useSupplement` goes through `supplements::asked_for_by_value_set` with the `valueset-supplement` extension (at most 32 from the compose; the extensions are all honoured).

Text filter language (#4132): `operations/language_search.rs`. The backends match a `filter` on code and display; when the request asks for a language the codes have that is not the code system's own, `$expand` expands without the filter (at most min(`HTS_MAX_EXPANSION_SIZE`, 10,000) codes), reads `concept_designations` and `supplement_designations` and matches in the operations layer, flat. Over the bound, or for an explicit tree request, the backend's answer stands.

Supplements through imports (#4132): `supplements::asked_for_through_imports` walks the imports of a value set (at most 16 read, 4 deep, `tx-resource` first) and applies a supplement an imported value set asks for only when no include of the supplemented code system lies outside a value set that asks for it. Used by `$expand` and `enforce_vs_supplement_extensions`.

Display validation (#4132): `apply_language_display_validation` in `operations/validate_code.rs` is where a display is judged against all the displays of a code. A code with no display of its own and no `designation-usage#display` designation has no known display: its other designations (synonyms) are accepted, and a display that is none of them gets `NO_KNOWN_DISPLAY` naming them, also for a code that is not in the value set (the backends then return the code system's display, never the caller's unchecked one). `CodeSystem/$validate-code` with a `codeableConcept` checks the display of the coding it validates, as it does for `code` and `coding`.

`inferSystem` (#4132): `ensure_system_can_be_inferred` in `operations/validate_code.rs` refuses (404 `not-found`) a bare `code` without `system` when the value set, or one it imports (64 followed at most), includes all of a code system that is neither stored nor sent as `tx-resource`. Costs one `code_system_exists` per such code system, on `inferSystem` requests only, 64 (`MAX_INFER_SYSTEMS`) at most: a value set that names more is refused with 422 `too-costly`. `tx-resource`s are indexed once per request.

Code systems sent with a request (#4179): a `tx-resource` CodeSystem (complete code system or supplement) is used by `$expand`, `$lookup`, `$subsumes`, both `$validate-code`s, `$batch-validate-code` and `/$batch` entries, for that request only. `operations::supplied_state` (macro `on_request_state!` at each handler) builds an `AppState<Overlay<B>>` with its own empty caches only when the request carries one; a request without one takes the unchanged path. `backends/supplied/` holds it: `mod.rs` (reading, the limits, the request budget), `model.rs` (`MemoryCodeSystem`: lookup, validate, subsumes, filters, in memory), `overlay.rs` (`Overlay<B>` implements the backend traits and delegates what is not supplied), `compose.rs` (expansions that mix supplied and stored code systems: stored clauses go to the backend as one inline value set, with paging pushed down; each value set is evaluated once per request through `Memos`, and excludes apply to the result of all includes), `validate.rs` (`$validate-code` against a value set that needs a supplied code system, step by step like `validate_code` of the SQL backends; wording shared in `backends/validate_answer.rs`, so change a rule there or in all three). No SQL backend code is involved, so SQLite and PostgreSQL agree by construction and nothing is written (store expansions run in `request_rows::without_persisting`, so SQLite does not keep them in `implicit_expansion_cache`). Rule: the store answers for what it holds, the request adds to it: a supplied CodeSystem (or supplement) whose url and version are stored is not used, whatever its content; otherwise `url|version` picks that supplied version and a bare `url`, or a version with a wildcard or prefix (`1.x`), the highest matching supplied version the store does not hold, even when a stored one is higher; the same url and version twice with different content is 400 when used. Limits (fixed, 422 `too-costly`): 256 CodeSystems, 100,000 concepts, 200,000 properties and 200,000 designations per request, 2,000,000 concept visits (each mention of a value set counts as 100), 64 store reads made on their behalf, 1,000,000 JSON values and codes kept until the end of the request (`Budget::keep`); at most 4 requests supplying more than 10,000 concepts+properties+designations are answered at once (`AppState::supplied_slots`, else 503 `throttled` after 5 s). Definitions are read once per request (`Supplied::definition`, without `expansion` and `text`) and shared by `Arc`; what only some clauses of a value set answer is a `Selection` of positions, never a copy. Whatever a memo keeps must be charged with `keep`. Every loop in `backends/supplied/` must charge the `Budget` (`charge` also notices a dropped request) and run off the async workers (`Overlay::compute` for plain CPU work, `Overlay::on_request_thread` for work that also awaits the store). `ValueSet/$validate-code` with an inline or `tx-resource` value set still goes through `process_inline_vs_validate_code`, which checks less than the path for stored value sets; its version rules (the code's version, `system-version`, `force-system-version`, `check-system-version`) are those of the stored path, through `InlineVersion` and the shared `cs_version_mismatch` (#4266). Not covered: reserved code spaces of a supplied code system (`Overlay::reserved_code_spaces` answers `None` for those and delegates for stored ones), `$translate`, ECL `constraint` (refused), `date`, filters on properties that a supplied supplement declares (stored supplements are read, on supplied code systems too: `codes_filtered_by_supplements`). `Evaluation::asked` holds the supplements asked for on the way to a value set (request, importers, itself; only those that declare properties); it goes to the store as `use_supplements` and is part of the key of an evaluated node whose filters can read one, so a new thing that decides what a value set holds must go into `Scope` or that key. New backend trait methods must be delegated in `overlay.rs` by hand: a defaulted method compiles without it. Details: "Code systems sent with a request" in `crates/hts/README.md`; tests `crates/hts/tests/supplied_code_systems.rs`.

`$lookup` (#4132): `definition` and `designation` come back when no `property` is asked for, or `*`, or by name; a designation without a language is in `CodeSystem.language`; a concept that is not selectable always has `abstract` = true and its `notSelectable` property, a selectable one has `abstract` = false only when `abstract`, `notSelectable` or `*` is asked for.

## Quick Examples

```bash
# Import a FHIR Bundle containing CodeSystem, ValueSet, or ConceptMap resources
curl -X POST http://localhost:8090/import \
  -H "Content-Type: application/fhir+json" \
  -d @bundle.json

# Lookup a concept
curl -X POST http://localhost:8090/CodeSystem/\$lookup \
  -H "Content-Type: application/fhir+json" \
  -d '{"resourceType":"Parameters","parameter":[{"name":"url","valueUri":"http://example.org/cs"},{"name":"code","valueCode":"ABC"}]}'

# Expand a value set
curl -X POST http://localhost:8090/ValueSet/\$expand \
  -H "Content-Type: application/fhir+json" \
  -d '{"resourceType":"Parameters","parameter":[{"name":"url","valueUri":"http://example.org/vs"}]}'

# Expand a Value Set Composition Language (VCL) expression (implicit ValueSet URL)
curl -G http://localhost:8090/ValueSet/\$expand \
  --data-urlencode 'url=http://fhir.org/VCL?v1=%28http%3A%2F%2Fsnomed.info%2Fsct%29%3C%3C404684003'
```

## Built-in concept properties

`notSelectable`, `status`, `inactive`, `deprecated` (#4127). The rules live in `crates/hts/src/backends/known_properties.rs` and are shared by both backends and by `operations/expand.rs`; details in the "Concept properties in an expansion" and "Filters on …" sections of `crates/hts/README.md`.

- **Which stored property:** the one the CodeSystem declares with exactly the uri `http://hl7.org/fhir/concept-properties#<name>`, whatever its local code (another namespace's `…#status` / `…#deprecated`, as THO's `entityStatus` / `jiraDeprecated`, is not it; the one extra uri is FHIR's SNOMED CT `inactive`, `http://snomed.info/field/Concept.active`); plus the standard code unless it is declared with another uri (`local_property_codes`).
- **Derived values:** `inactive` = flag `true` or `status` in `retired`/`inactive`; `deprecated` = flag `true` or `status` = `deprecated` (retired is not deprecated); `status` = stated, else implied by a flag. `inactive`/`deprecated` always have a value, `notSelectable`/`status` only when stated or implied.
- **Filters:** `=`, `in`, `not-in`, `exists` become one `PropertyPredicate`, rendered by `PropertyPredicate::sql` for SQLite and PostgreSQL alike, all values bound: "has" as `id IN (SELECT concept_id FROM concept_properties …)` (driven from the `(property, value, concept_id)` index, like the plain `=` filter) or, for a few candidates and for a code system of at most 2,000 concepts (`SMALL_SYSTEM_CONCEPTS`), as a correlated `EXISTS`; "has not" always as `NOT EXISTS` (an anti-join, no `NOT IN` set that must fit working memory); `PropertyPredicate::matches` is the same rule in Rust, used by the unit tests. No value: selected only by `not-in` and `exists=false`. Case-sensitive. At most 5,000 values in an `in` / `not-in` list (`MAX_FILTER_VALUES`), else 400. `exists` on any other stored property works too. On SQLite such a filter is never "batchable" in `expand_inline_filtered`: with `filter` text it goes through `apply_compose_filters` and the substring filter, not the FTS-candidates-first branch.
- **Expansion:** `property` request parameter and `ValueSet.compose.property` (R4: the `extension-ValueSet.compose.property` extension on `compose`), names or `*`. A code that is not active always gets a `status` property (synthesised from the flags when not stated); `expansion.property` declares only what is returned. One batched property lookup per code system, none per code.
- **`$validate-code`:** a deprecated code gives a `DEPRECATED_CONCEPT_FOUND` warning, not `inactive` (at `Coding` for a `coding` whose concept is deprecated by its standards-status extension, #4139), and `status=deprecated` when that is its status by the same rule `$expand` uses (`concept_known_values`). In a CodeableConcept every inactive coding is warned about at `CodeableConcept.coding[i]`.
- **Tests:** `crates/hts/tests/known_properties.rs` runs one contract on both stores.

## VCL (Value Set Composition Language)

Spec: <https://build.fhir.org/ig/FHIR/ig-guidance/vcl.html> (CI build 0.1.0, still moving). Code: `crates/hts/src/vcl/` (parser → AST → `ValueSet` JSON).

- **Transport:** only the implicit URL `http://fhir.org/VCL?v1=<expr>` in the `url` parameter of `ValueSet/$expand`, `ValueSet/$validate-code` and `$batch-validate-code` (batch-level `url`). There is no dedicated parameter. `/ValueSet/{id}/...` routes never see VCL (the stored canonical replaces `url`).
- **Mechanism:** `rewrite_vcl_params` drops `url` (and any caller `valueSet`) and appends a synthetic inline `valueSet` whose `url` is the original VCL URL. Everything after that is the normal inline-compose path, so it works on SQLite and PostgreSQL.
- **Encoding:** the `v1` value is percent-decoded exactly once (hand-written; `+` stays `+`). On GET the query is already decoded once by the server, so a client must encode the whole `url` value; a nested URI containing `%28` is decoded one extra time.
- **Errors:** malformed VCL → 400 `vs-invalid`, `Invalid VCL expression at position N: …` (1-based column in the decoded expression). Valid but unsupported construct → 501 `not-supported`. An expression with no system and no `^(vs)` → 400 (the spec requires a `systemUri`).
- **Grammar:** the published ANTLR grammar. One operator kind per level: `A,B;C` and `A - B - C` are errors, write `(A,B);C`, `(A;B)-(C)`. `-` is a code character, so `A-B` is one code; exclusion needs spaces or parentheses. Limits (400 beyond): 64 KiB expression, 32 nesting levels, 2048-byte system URI, and in the produced ValueSet 1000 `include`+`exclude` entries, 64 `contained` groups, 256 `valueSet` references. A `,` is flattened while it stays within 64 includes of 64 filters + `^(vs)` each, else hoisted to `contained`; operands without a system then take the only one the others name if one of those lies wholly in it, else 400. Independently of VCL, evaluating one ValueSet reads at most `HTS_MAX_COMPOSE_ROWS` rows (default 3000000; 422 `too-costly`, `backends/compose_budget.rs`), counting the set read for each filter and each repeated `valueSet` reference once; all the evaluations of one `$validate-code` / `$batch-validate-code` request together read at most 10 times that, a stored ValueSet used by several items being loaded and counted once (`backends/request_rows.rs`). `$batch-validate-code` evaluates the batch's ValueSet once. The PostgreSQL backend keeps computed expansions in memory up to `HTS_EXPANSION_CACHE_BYTES` (see the table above); a text filter over a flat expansion of more than 10000 codes runs in one of 8 filter slots (503 with `Retry-After` after 5 s without one).
- **Deviations (lenient):** a hierarchy operator without a property (`(sct)<<404684003`, the issue's example) means `concept<<…`; one-element lists `prop^{A}` are accepted.

| VCL | compose | Status |
|---|---|---|
| `(sys)*` | include with only `system` | supported (materialises the whole system) |
| `prop=v`, `prop<<c`, `prop<c`, `prop<!c`, `prop/"re"` | `=`, `is-a`, `descendent-of`, `child-of`, `regex` | supported |
| `prop~<<c` | `is-not-a` | supported (added in this feature) |
| `prop>>c` | `generalizes` | supported (PostgreSQL support added in this feature) |
| `prop^{a,b}`, `prop~^{a,b}` | `in` / `not-in`, comma-separated value | supported (multi-value added in this feature) |
| `;` / `,` / `-` / `(…)` | several `include` / filters in one include / `exclude` / grouping | supported; non-flat groups are hoisted to `contained` `#vcl-N` (max 3 levels) |
| `^(vs)` | `include.valueSet` | supported; stored ValueSets, cycle detection in the backend |
| `!!<`, `?`, `.` (of), `^{filter…}`, `prop^URI` | — | parsed, then 501 |

Known limits: `$validate-code` on a VCL set expands it fully, so large sets (e.g. `(sct)<<404684003`) return 422 `too-costly` at the default `HTS_MAX_EXPANSION_SIZE` (3500); that inline path ignores `tx-resource` and `activeOnly`; an unloaded system gives 404 rather than `result=false`; a value set that imports itself is refused like any reference cycle (`CyclicValueSet`: 422 `processing`, `VALUESET_CIRCULAR_REFERENCE`, on both backends). VCL is not advertised in `/metadata` (the IG `capterms.json` fixture expects exactly 12 `expansion.parameter` entries) and has no HTS UI entry yet.

`$expand` counting: `expansion.total` and `count`/`offset` pages come from one list. `activeOnly=true` (also on GET, where it used to be ignored), `compose.inactive: false` and `excludeNotForUI=true` leave codes out before counting and paging; a code two includes bring in is listed once (once per version when the compose names several versions of a code system); an enumerated include does not add the children of an abstract code; a designation without a language is returned with `CodeSystem.language`. See "What an expansion counts" in `crates/hts/README.md`.

## `$validate-code`: request errors, outcomes and versions

The rules are spelled out in `crates/hts/README.md` ("What cannot be validated, and unknown code systems" and "Code system versions"), and tested on both backends in `crates/hts/tests/validate_code_rules.rs`. They hold on every path: CodeSystem and ValueSet level, `url` / id / inline `valueSet`, `code` / `coding` / `codeableConcept`, GET and POST, and `$batch-validate-code`.

- 400: a `code` with no code system (`CodeSystem/$validate-code` without `url`/`system`), and a `code` against a value set without `system` or `inferSystem=true`. Two different versions of one code system in `system-version` or in `force-system-version` are 400 too (`HtsError::VersionError`, issue code `exception`, tx `version-error`), also on `$expand`.
- 422 `too-costly`: a `codeableConcept` with more than 100 codings (`MAX_CODEABLE_CONCEPT_CODINGS`, `ensure_codeable_concept_within_limit` in `operations/params.rs`), on every `$validate-code` path and for each `$batch-validate-code` or batch Bundle entry by itself. The check runs before any coding is read or copied; keep it first when adding a path.
- 422 `too-costly` for the whole request: more than 5,000 codings in the CodeableConcepts of one `$batch-validate-code` or of the `$validate-code` entries of one batch Bundle (`MAX_REQUEST_CODEABLE_CONCEPT_CODINGS`, `ensure_request_codings_within_limit`), counted in place before the first entry runs. `code` and `coding` entries do not count.
- 200 with `result=false`: a `coding` with no code, a `codeableConcept` with no usable coding. Helpers in `crates/hts/src/operations/validate_input.rs`.
- Every unknown code system of a CodeableConcept is reported at its coding: a warning next to a valid coding, else an error with `x-caused-by-unknown-system` (may be the reason) or `x-unknown-system` (false anyway).
- `check-system-version` checks and never chooses the version (`VersionReport::finish` for a value set, `check_code_system_version` for a code system, in `operations/validate_code.rs`); it is not echoed in `expansion.parameter`.
- A compose clause that pins a code system version nobody loaded does not hide the other clauses: the validation walk records it (`unknown_cs_versions` in each backend's `value_set.rs`) and `detect_vs_pin_unknown` reports it only when no other clause selects the code. Such an answer carries no `version` parameter.

## ValueSets that carry an expansion

`ValueSet.expansion` is used only when the compose cannot be (none, a code system not loaded, an import not found); a usable compose always wins. The stored expansion then answers `$expand` and `$validate-code` with `count`/`offset`/`filter`/`activeOnly`/`excludeNotForUI`/`excludeNested` applied, and a request it was not made for (language, designations, properties, supplements, code system version, or only part of an expansion) is refused with 400 `not-supported` / `VALUESET_STORED_EXPANSION_*`. The logic is in `crates/hts/src/operations/stored_expansion.rs`, above the backends, so SQLite and PostgreSQL behave alike; the rule is spelled out in `crates/hts/README.md` ("ValueSets that carry an expansion").

Bounds per request: each distinct imported value set is resolved once and shared; a compose importing more than 256 different value sets is not inspected (expanded from its compose as before); at most 256 store lookups, and at most 100,000 codes held by the imported stored expansions together, else `too-costly` (422). `HTS_MAX_EXPANSION_SIZE` applies whenever the request has no `count` (an `offset` alone does not lift it), to the codes a `filter` leaves; both backends do the same for a computed expansion. `total` and pages both count codes; a code-less grouping entry is not counted. Logic lives in `crates/hts/src/operations/stored_expansion.rs`.

## Case sensitivity of codes

`CodeSystem.caseSensitive = true` is the only value that makes case count: `false` **or absent** means codes that differ only by case are one code (#4130). Folding is ASCII-only (`Ä` ≠ `ä`) and identical on both stores. A supplement has its code system's case sensitivity; one that states another is a `400` when requested and is skipped when global. A supplement entry applies to the one base concept its code resolves to under the same no-guess rule (`SupplementSpellings::note`), never to every code equal ignoring case. The rules and helpers are in `crates/hts/src/backends/code_case.rs`, the per-store probes in `backends/{sqlite,postgres}/code_case.rs`.

- **Never compare codes case-insensitively in SQL** (`LOWER(code) = LOWER(?)` defeats the index). Look the code up as written; on a miss call the store's `code_case::stored_spelling` (two index lookups: lower-case form in the unique `(system_id, code)` index, then the partial index `idx_concepts_code_nocase` / `idx_concepts_code_fold` over codes with an upper-case letter) and continue with the stored spelling.
- **No guessing between stored codes.** The code as written always wins (`m` and `M` may both be codes); a spelling that is not stored is its one other stored spelling, and when several stored codes match it (`ph` for `pH`/`PH`) it is not found (`code_case::stored_spelling`). `ValueSet/$validate-code` takes an expansion entry in another case only when that entry is the stored spelling of the code sent.
- A `compose` is "respelled" before it is evaluated: enumerated concepts and code-valued filter values (`concept`/`code`/`parent`/`child` with `=`, `!=`, `is-a`, `descendent-of`, `is-not-a`, `generalizes`, `child-of`, `descendent-leaf`, `in`, `not-in`) are replaced by the stored spelling (SQLite: `respelled_compose`; PostgreSQL: `respelled_clause` per clause, and in `compose_page_fast_pg`). Everything after that, de-duplication included, sees one spelling.
- Whether a code system is not case sensitive is remembered: SQLite per database file (`code_case::CASE_CACHE`), PostgreSQL per backend instance (`CaseFlags`); both are cleared by `invalidate_caches`.
- Answers echo the request's `code`; `$validate-code` adds `normalized-code` and an `information` issue `CODE_CASE_DIFFERENCE`. Expansions and `$closure` name the stored spelling.
- Native importers write `caseSensitive` for the systems in `import::known_case_sensitivity` (UCUM, DICOM, v2 tables `true`; SNOMED CT, LOINC, ICD-10-CM, ICD-9-CM, NUCC `false`); a row from an older import without the element reads that table too.
- An implicit `<cs>?fhir_vs=isa/<code>` URL is rewritten to the stored spelling of `<code>` before any cache is consulted (`implicit_vs_in_stored_spelling` in both `value_set.rs`), so the spellings share one cache entry.
- `$lookup` returns supplement properties with the supplement's value type (`valueCode`, `valueBoolean`, …), no longer as `valueString`.
- `$translate` still matches source codes as written.

The index is created at the first start on an older database (logged with its duration; the stored value set expansions are dropped in the same transaction, and the index is the "done" marker). See "Code systems that are not case sensitive" in `crates/hts/README.md`.

## Compose filters on a supplement's properties

A filter on a property that a CodeSystem supplement declares (`CodeSystem.property`) reads the supplement's values beside the code system's while the supplement is in use where the filter is evaluated (#4139): global, named by the request's `useSupplement`, or by `valueset-supplement` on the value set holding the filter or on one that imports it (an ask applies to the value set and its imports, not to its importer). Ops `=`, `in`, `not-in`, `!=`, `exists`, `regex`; not `concept`/`code`, and not the built-in properties above, which stay code-system-only. The user-facing rule is in `crates/hts/README.md` ("Compose filters on a supplement's properties").

- **Shared, storage-free part:** `crates/hts/src/backends/supplement_filters.rs`. `PropertySupplements` is the catalog of stored supplements that declare properties; `Scope` is what is asked for where the walk is; `mark` notes the supplements on the filters that read them under `mark_key()`: a key ending in 128 random bits per process, never stored or returned, so no compose from a client, a `tx-resource` or the store can carry a mark, whichever path reaches the filter engines (#4314 review: a fixed key was obeyed on a path that skipped `unmark`). Only `mark` makes one; do not add another writer, and do not echo a marked filter in a response or an error text, and `split_marked` / `Test` are what the backends evaluate.
- **Per backend:** `sqlite/supplement_filters.rs` and `postgres/supplement_filters.rs` load the catalog (one statement, cached on the backend, dropped by `invalidate_caches`), read what stored value sets ask for (one statement per value set entered, only when a filter could be affected), and select the supplement's codes. `apply_compose_filters` / `apply_compose_filters_pg` wrap the code-system-only engine: a marked filter is the engine's answer for that filter plus (or, for `!=` / `not-in` / `exists=false`, minus) the codes the supplements select.
- **Zero cost when unused:** with an empty catalog nothing is marked and no statement is added. Keep it that way: anything new must hang off `SupplementWalk::active()` / `mark`.
- **Caches:** an expansion a supplement contributed to is never persisted (`SupplementWalk::applied`), and the root's persisted expansion and fast paths are bypassed when the answer depends on supplements. Writing or deleting a supplement that declares properties, or rewriting it without them (an older stored version may then take over, #4333), deletes all `value_set_expansions` (and SQLite's `inline-compose:` rows), unless it is stored exactly as written (`supplement_stored_as`, asked by both `write_code_system`). The request's `useSupplement` is part of the in-process cache keys.
- **Bounds:** `MAX_PROPERTY_SUPPLEMENTS` (4,096 tracked), `MAX_SUPPLEMENT_FILTER_CODES` (100,000 different codes selected by supplements for one filter, else 422 `too-costly`; for `regex` the bound is on the values read, since every value is matched, `too_many_values`). Both stores refuse at the same point. The codes are charged to the `RowBudget` (`HTS_MAX_COMPOSE_ROWS`), and a reference's expansion is reused within an evaluation only where the supplements its filters would read are asked for alike (`RowBudget::reuse_reference`). Evaluating it again for another selection, and each read made for that, counts towards `MAX_REPEATED_READS` (5,000 per request, else 422 `too-costly`, #4334): the selections multiply with each level of imports, and the row limit does not notice many small reads.
- **Reserved code spaces:** a filter never selects a reserved code, on a supplement's property either: `concepts` returns only codes the code system defines, and `operations/reserved_code_space.rs` does not read filters.
- **Tests:** `crates/hts/tests/supplement_property_filters.rs` runs one contract on both stores.

## Reserved code spaces

A code system may reserve code spaces for user-defined codes with the `codesystem-reservedCodeSpace` extension (#4138): a `reservedCodeSpace` regex that must match all of the code, and an optional `default-display` (else `User-assigned`). Such a code is valid whether or not anything defines it; a supplement in use (usually `extension-codes`) may give it a display.

- The stores know only the concepts a code system defines, so all of it is in `operations/reserved_code_space.rs`, the same for both stores. The stores only read the spaces: `CodeSystemOperations::reserved_code_spaces` (one statement per code system version, then `backends::reserved_code_spaces::ReservedCodeSpaceCache` until `invalidate_caches`). Parsing and matching: `traits::ReservedCodeSpaces` (at most 16 spaces, patterns up to 512 bytes, codes up to 128 bytes — about 0.6 ms per code against 16 worst-case spaces; the `regex` crate, so linear time). Match a list of codes with `operations::reserved_code_space::held_by` (`ReservedCodeSpaces::hold_each`): it checks `request_scope` every 16 codes, on the blocking pool for more than 16.
- It runs only after the store did not find the code: `$lookup` on `NotFound`, `$validate-code` on an `Unknown_Code_in…` issue (`rescue_code_system_answer`, `rescue_value_set_answer`). A code system that reserves nothing costs no statement beyond the first read.
- Display tiers: nothing defines the code → the default display is a placeholder, another display is accepted with the `information` issue `Display_Name_Not_Fixed_use_Supplement` (`apply_language_display_validation` leaves such an answer alone); a referenced supplement → a wrong display is a `warning`; a global supplement → an `error`.
- Value set membership is read from the compose (`Definitions::selects`): an include of all of the code system or one that lists the code, through imports (at most 32 value sets, 16 deep; anything unread means "not a member"), less excludes. A filter never selects a reserved code.
- `$expand` appends the listed reserved codes after the store's page (`ExpansionAdditions::page` does the `offset`/`count` arithmetic, `total` grows) and marks the expansion `valueset-unclosed` when the value set holds reserved codes it does not list. More than 10,000 listed reserved codes is `too-costly`. The enumerated fast path for a paged `$expand` (`compose_page_fast`, `compose_page_fast_pg`) declines a compose that lists codes of a code system with reserved spaces, so a page and the whole expansion agree. So does SQLite's text-filter route (`expand_inline_filtered`, both call sites, via `lists_codes_of_a_reserving_code_system`). Any new route that returns listed codes as the compose writes them must decline the same way: nothing removes an echoed code afterwards (a net that did could not tell an echo from the same code defined in another version of the code system). An appended entry carries `version` only where the store's entries of that code system do. `$expand` matches at most 20,000 listed codes of reserving code systems (`MAX_MATCHED_CODES`), else `too-costly`.
- `$validate-code` with an inline or `tx-resource` value set is answered from an expansion: `member_of_definition` supplies the entry for a reserved code the definition holds (global supplements only).
- `ValueSet/$validate-code` of a CodeableConcept: one `ReservedInValueSet` per request reads the definition once and answers for every coding, so the answer does not depend on the order of the codings.
- A broad pattern (`.*`) means no code of the code system is ever unknown; that is what the extension says, and the README tells operators.
- `CodeSystem/$validate-code` of an unknown bare code returns `version` only when the request named one (`omit_version_of_unknown_code`).
- Not covered: `$subsumes`, `$translate`, value sets answered from a stored `expansion`.

See "Reserved code spaces" in `crates/hts/README.md`.

## HFS Integration

Set `HFS_TERMINOLOGY_SERVER=http://localhost:8090` on HFS to enable:

- FHIR search `:in` modifier, and `:below` / `:above` on a token `system|code` value, using ValueSet expansion to filter by code (`:not-in` is not implemented: `501`).
- FHIRPath `memberOf()` and `subsumes()` delegation through `FHIRPATH_TERMINOLOGY_SERVER`.
- The terminology operations on HFS itself (`CodeSystem/$lookup`, `ValueSet/$expand`, `ConceptMap/$translate`, …), forwarded to HTS (#4230, details in `crates/rest/README.md`).

When an expansion fails, `Prefer: handling=strict` fails the search with an OperationOutcome (`400` for an HTS `404`/`4xx`, `422` for `422`/`too-costly`, `501` for `501`, `503` when HTS is unreachable or answers `401`/`403`/`429`/`5xx`); lenient handling (the default) drops the parameter and reports it in a `search.mode = outcome` warning entry (#3466, details in `crates/rest/README.md`). HFS follows a redirect from the terminology server only on the same scheme, host and port; any other `3xx` is a failed expansion, handled like a `5xx` (#3639).

## Bulk Import CLI

Load terminology packages directly from the filesystem:

```bash
# HL7 FHIR NPM package
cargo run --bin hts -- import ./hl7.terminology.r4-6.0.0.tgz

# SNOMED CT RF2 ZIP, requires NRC license
cargo run --bin hts -- import ./SnomedCT_InternationalRF2_*.zip --format snomed-rf2

# LOINC CSV ZIP, requires free Regenstrief registration
cargo run --bin hts -- import ./Loinc_*.zip --format loinc

# ICD-10-CM tabular XML
cargo run --bin hts -- import ./icd10cm_tabular_2025.xml

# RxNorm RRF folder, requires free NLM terms of service
cargo run --bin hts -- import ./RxNorm_full_current/rrf/

# Common flags
cargo run --bin hts -- import ./package.tgz \
  --database-url ./data/hts.db \
  --batch-size 1000 \
  --dry-run \
  --verbose
```

LOINC language translations under `AccessoryFiles/LinguisticVariants/`, such as `frFR28LinguisticVariant.csv`, are imported automatically as FHIR `concept.designation` entries tagged with BCP-47 language values such as `fr-FR` and `de-DE`.

SNOMED CT descriptions in all languages — including per-language Description files from national extensions — are imported as `concept.designation` entries tagged with the RF2 language code. Every language refset marks its preferred synonyms with `preferredForLanguage` designations (a bare language tag plus a dialect tag like `en-US`/`da-DK`/`fr-CA` for published national refsets), and `en-US`→`en-GB` preference picks the display. Select language via the `displayLanguage` parameter or the `Accept-Language` header on `$lookup` / `$expand` / `$validate-code`; matching is BCP-47-aware (`de-DE` finds `de`, `fr` accepts `fr-CA`).

SNOMED CT versions are version URIs, `http://snomed.info/sct/{module}/version/{YYYYMMDD}` (#4049), so editions and releases coexist. The importer detects the edition from the Module Dependency refset (most dependent extension module, see `candidate_editions`; when the refset is missing, names no extension module or leaves several, the row count decides; no extension content = International), or takes `--edition <module SCTID>`. For a directory the override is `--edition <file>=<SCTID>,…`, and `HTS_SNOMED_ARCHIVE_EDITIONS` takes the same list for `HTS_BOOTSTRAP_DIR`; the bootstrap ledger records it, so a changed entry re-imports the file. For a detected edition the ledger records `DETECTION_REVISION`: raise it with every change to the detection rules or `PUBLISHED_EDITIONS`, and the next startup re-imports the archives whose detected version is not stored. Archives with only Full or only Delta files are refused. An extension package (e.g. the Spanish release) needs `--base <International zip>`: `Archives::read` in `snomed_rf2.rs` merges the two by component id and `effectiveTime`; CLI only, single archive. Resolution lives in `src/snomed_edition.rs`: a version URI matches exactly, an edition URI picks that edition's newest release, and a bare date or no version prefers `HTS_SNOMED_DEFAULT_EDITION` (default `900000000000207008`), which `cs_precedence_order_by` also ranks first. A startup migration relabels bare-date rows from older databases as International releases. See the "Editions and releases" section of `crates/hts/README.md`.

## Format Auto-detection

| Extension or pattern | Detected format |
|---|---|
| `.tgz` or `.tar.gz` | `hl7-npm` |
| `*_tabular*.xml` | `icd10-cm` |
| `.rrf` or directory | `rxnorm` |
| `.zip` containing RF2 files | `snomed-rf2` |
| `.zip` containing `LoincTable.csv` | `loinc` |
| `.zip` containing `RXNCONSO.RRF` | `rxnorm` |

Zip files that cannot be auto-detected require `--format`.

## Exit Codes

| Code | Meaning |
|---|---|
| `0` | Success; all resources imported |
| `1` | Fatal error; import aborted |
| `2` | Success with non-fatal errors; some records skipped |
