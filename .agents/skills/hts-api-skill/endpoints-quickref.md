# HTS endpoints quick reference

All 44 method/path pairs registered by the HTS binary, grouped by resource
family. The registration itself is one function — `create_app` in
[crates/hts/src/server.rs](../../crates/hts/src/server.rs) — and each handler's
parameters are in `crates/hts/src/operations/`.

Legend:
- **Body shape**: `-` (no body) / `Params` (FHIR `Parameters` resource) /
  `Bundle` (FHIR Bundle) / `Raw` (raw JSON, non-Parameters)
- **`Accept`**: `+xml` means XML response is supported;
  `json-only` means the handler ignores XML negotiation
- **Auth**: none at HTS itself — see [SKILL.md §5](SKILL.md#5-auth-gaps-the-ui-must-handle)
- Instance operation routes are registered **before** generic `/{id}` CRUD
  so the operation suffix is not captured as an id (visible in the order of
  the `.route(...)` calls in `create_app`)

Route count: **44**
(6 utility + 14 CodeSystem + 14 ValueSet + 10 ConceptMap; count them in
`create_app` if you need to confirm it after a change).

---

## Utility, conformance, batch, import, closure (6)

| Method | Path | Body | `Accept` | Purpose | Notes |
|---|---|---|---|---|---|
| GET | `/health` | – | json-only | Process health | Always 200; does **not** check database |
| GET | `/metadata` | – | +xml | CapabilityStatement | `mode=terminology` → TerminologyCapabilities; other values fall back to CapabilityStatement |
| GET | `/metrics` | – | text/plain | Prometheus text | 503 with plain-text body if recorder skipped |
| POST | `/` | Bundle | +xml | Root batch/transaction | Accepts `batch` / `transaction`; **not atomic**; only three entry URLs supported (see below); more than 1000 entries or 8 MiB of results → whole request 422 `too-costly`; 16 at once with `$batch-validate-code` (`HTS_BATCH_SLOTS`), else 503 after 5 s, or at once when 4 x that number already wait; `entry` not an array → 400 |
| POST | `/import` | Raw JSON Bundle | json-only | FHIR Bundle import | Returns non-FHIR JSON summary; 200 / 202 / 207 / 400 / 500, and 422 (nothing imported) for a code system hierarchy too large to index |
| POST | `/$closure` | Params | +xml | Closure-table maintenance (system level) | Stateful: see the ConceptMap section; `/ConceptMap/$closure` is the same handler |

Root batch entry `request.url` values recognized:
`CodeSystem/$validate-code`, `ValueSet/$validate-code`,
`ConceptMap/$translate`. `entry.request.method` is ignored.

---

## CodeSystem (14)

### Operations

| Method | Path | Body | Purpose |
|---|---|---|---|
| GET | `/CodeSystem/$lookup` | – | Type-level lookup by `system` + `code` |
| POST | `/CodeSystem/$lookup` | Params | Structured lookup (property=*, supplements, dates) |
| GET | `/CodeSystem/$validate-code` | – | Scalar `url`/`system` + `code` validation |
| POST | `/CodeSystem/$validate-code` | Params | Coding / CodeableConcept validation |
| POST | `/CodeSystem/$batch-validate-code` | Params | Bulk validation — shared `url` and other parameters + repeated `validation`, each answered as `$validate-code` answers it (more than 1000, or 8 MiB of results → 422 `too-costly`); honors `Accept-Language` |
| GET | `/CodeSystem/$subsumes` | – | `system` + `codeA` + `codeB`; unknown code → 400 `code-invalid`, `hierarchyMeaning` not `is-a` → 400 `not-supported` |
| POST | `/CodeSystem/$subsumes` | Params | Structured `codingA` / `codingB` |
| GET | `/CodeSystem/{id}/$lookup` | – | Instance lookup (id overrides `system`) |
| POST | `/CodeSystem/{id}/$lookup` | Params | Instance lookup |

CRUD:

| Method | Path | Body | Purpose |
|---|---|---|---|
| GET | `/CodeSystem` | – | Search (`url`, `version`, `name`, `title`, `status`, `_count`, `_offset`, `_summary`) |
| POST | `/CodeSystem` | Raw resource | Create; returns 201 + `Location` + ETag |
| GET | `/CodeSystem/{id}` | – | Read; 404 on missing/soft-deleted |
| PUT | `/CodeSystem/{id}` | Raw resource | Update; `If-Match` supported (412 on mismatch); 409 on package content |
| DELETE | `/CodeSystem/{id}` | – | Soft-delete; returns 204 |

Read/update return XML when `_format=xml` or an XML `Accept` is sent
(`application/fhir+xml; charset=utf-8`); search and delete are JSON-only.

Notable: no CodeSystem instance-level `$validate-code` route.
`POST /CodeSystem/$batch-validate-code` is not advertised in
CapabilityStatement, like the ValueSet form.

---

## ValueSet (14)

### Operations

| Method | Path | Body | Purpose |
|---|---|---|---|
| GET | `/ValueSet/$expand` | – | Expand by `url` (canonical, `url|version` supported; or VCL implicit URL `http://fhir.org/VCL?v1=<percent-encoded expr>`, 400 with position if malformed, 501 for unsupported operators) |
| POST | `/ValueSet/$expand` | Params | Expand + inline `valueSet` and full param matrix |
| GET | `/ValueSet/$validate-code` | – | Membership validation |
| POST | `/ValueSet/$validate-code` | Params | Coding / CodeableConcept / inline ValueSet |
| POST | `/ValueSet/$batch-validate-code` | Params | Bulk validation — principal `tx-resource` + repeated `validation` (more than 1000, or 8 MiB of results → 422 `too-costly`); honors `Accept-Language`; an entry that cannot be validated is answered with the OperationOutcome of `$validate-code` |
| GET | `/ValueSet/{id}/$expand` | – | Instance expansion |
| POST | `/ValueSet/{id}/$expand` | Params | Instance expansion |
| GET | `/ValueSet/{id}/$validate-code` | – | Instance validation |
| POST | `/ValueSet/{id}/$validate-code` | Params | Instance validation |

CRUD:

| Method | Path | Body | Purpose |
|---|---|---|---|
| GET | `/ValueSet` | – | Search (same params as CodeSystem search) |
| POST | `/ValueSet` | Raw resource | Create |
| GET | `/ValueSet/{id}` | – | Read |
| PUT | `/ValueSet/{id}` | Raw resource | Update; 409 on package content |
| DELETE | `/ValueSet/{id}` | – | Soft-delete |

Read/update return XML when `_format=xml` or an XML `Accept` is sent
(`application/fhir+xml; charset=utf-8`); search and delete are JSON-only.

Notable: `POST /ValueSet/$batch-validate-code` is **code-only**, not listed
in the crate README operation tables, and not advertised in
CapabilityStatement.

---

## ConceptMap (10)

### Operations

| Method | Path | Body | Purpose |
|---|---|---|---|
| GET | `/ConceptMap/$translate` | – | Scalar translation: `code` + `system` (R5 `sourceCode` + `sourceSystem`), or `targetCode` + `targetSystem` for what maps to a code |
| POST | `/ConceptMap/$translate` | Params | Coding / CodeableConcept translation, forward + reverse |
| POST | `/ConceptMap/$closure` | Params | Same handler and tables as `POST /$closure` |
| GET | `/ConceptMap/{id}/$translate` | – | Instance translation |
| POST | `/ConceptMap/{id}/$translate` | Params | Instance translation |

CRUD:

| Method | Path | Body | Purpose |
|---|---|---|---|
| GET | `/ConceptMap` | – | Search |
| POST | `/ConceptMap` | Raw resource | Create |
| GET | `/ConceptMap/{id}` | – | Read |
| PUT | `/ConceptMap/{id}` | Raw resource | Update; 409 on package content |
| DELETE | `/ConceptMap/{id}` | – | Soft-delete |

Read/update return XML when `_format=xml` or an XML `Accept` is sent
(`application/fhir+xml; charset=utf-8`); search and delete are JSON-only.

Notable: `$closure` has no GET variant and is **stateful**: it maintains a
named closure table stored by HTS. Only `name` (or `reset=true`) initialises
the table at version 0; `concept` adds Codings and returns the new entries;
`version` resynchronises; `dispose=true` deletes it. The answer is a bare
`ConceptMap` (not `Parameters`) whose `version` is the table's; adding to a
table that was not initialised is `404`. It needs the bearer token when
`HTS_API_TOKEN` is set.

---

## Response type by route

| Category | Content-Type |
|---|---|
| `$expand` (success) | `application/fhir+json` (explicit) |
| Other operations, CRUD read/update | `application/json` |
| XML negotiated | `application/fhir+xml; charset=utf-8` |
| Errors | JSON `OperationOutcome` — even when XML was requested |
| `/health`, search, `/import` | JSON only |
| `/metrics` | Prometheus `text/plain` |

---

## Status-code map for operations

Standard `HtsError` → HTTP mapping applies to most 4xx/5xx responses.

| Status | Meaning in HTS |
|---:|---|
| 200 | Success. Also: `$validate-code` / `$translate` "no match" with `result=false` |
| 201 | Create returned resource + `Location` + ETag |
| 204 | Delete success. Also: HFS-side `/ui/editor/expand` degrade path (no terminology server, upstream failure, or a caller who may not search `ValueSet`) |
| 207 | `/import` only: 200 = clean, 202 = closure rebuild still running (`finalize=true`), 207 = partial success (non-fatal errors in `errors[]`; an entry for a server fault names the resource and carries a fixed sentence, the detail is in the HTS log), 400 = bad JSON / non-Bundle root, 422 = a code system hierarchy too large to index (nothing imported; with `finalize=true` a system loaded in deferred chunks is a 207 instead, every time), 500 = backend failure |
| 400 | `InvalidRequest`, `VsInvalid`, `InvalidDisplayLanguage`, `StoredExpansionRefused` (a ValueSet answered from its `expansion` that was not made the way the request asks; issue code `not-supported`, message id `VALUESET_STORED_EXPANSION_*`) |
| 401 | `HTS_API_TOKEN` is set and a write (create/update/delete, `/import`, `/ui/hts/import`) lacks `Authorization: Bearer <token>`; `WWW-Authenticate: Bearer`, OperationOutcome code `login` |
| 404 | `NotFound` — unknown resource/concept/supplement |
| 408 | Request timeout (30s middleware) |
| 412 | `PreconditionFailed` — `If-Match` mismatch |
| 413 | Body over `HTS_MAX_BODY_SIZE` (post-decompression) |
| 415 | Unsupported request encoding or media type |
| 422 | `ExpansionTooCostly`, `TooCostly` (batch / `$batch-validate-code` / `$closure` / `$translate` / `$lookup` children / repeated parameter / inline compose limits; more than 64 code systems to look up for `inferSystem`; a code system hierarchy too large to index, on create, update, `/import` and requests that need its closure), `CyclicValueSet` (value sets that import each other), `UnknownModifier` (incl. a supplement with the URL of its code system) |
| 500 | `Internal` / `StorageError` |
| 501 | `NotSupported` (e.g. `$lookup` with `expression`) |
| 503 | `Busy` — `$closure`, batch or PostgreSQL expansion slots all taken for 5 s, or at once when 4 x `HTS_BATCH_SLOTS` batches already wait; `Retry-After: 5`, OperationOutcome code `throttled` |

---

## Client surface availability (workspace-internal)

Which HTS operations already have a callable client somewhere in the HFS
workspace? Confirmed by
[Terminology client inventory](bc3e226b-e68f-4dc9-ad90-1a064a63bc37).

| Operation | `helios-rest` | `helios-fhirpath` | `crates/ui` |
|---|:---:|:---:|:---:|
| `$expand` | yes (POST, canonical + inline is-a/generalizes) | yes (GET) | yes (GET proxy) |
| `$lookup` | – | yes (POST) | – |
| `$validate-code` (CS) | – | yes (POST) | – |
| `$validate-code` (VS) | yes (via validation cache) | yes (POST) | – |
| `$subsumes` | – | yes (POST) | – |
| `$translate` | – | yes (POST) | – |
| `$closure` | – | – | – |
| `$batch-validate-code` | – | – | – |
| CRUD + search | – | – | – |
| `/import` | – | – | – |

Everything without a check-mark must be added fresh when the corresponding UI
page ships. Prefer wrapping calls in a new module of the UI crate that
extends the [`crates/rest/src/terminology.rs`](../../crates/rest/src/terminology.rs)
client, not a browser-side reqwest.

---

## Recognized-but-unimplemented parameters (partial list)

Details, per handler, in `crates/hts/src/operations/`:

- `$lookup` `expression` — 501
- `$lookup` GET `useSupplement` — string-coerced ineffective
- `$expand` `includeDefinition` — advertised in TerminologyCapabilities but
  not read by the handler
- `$expand` `excludeNotForUI` — implemented (abstract codes are left out
  before `total` and paging, like `activeOnly`) but not advertised in
  TerminologyCapabilities
- `$expand` `excludePostCoordinated`, `contextDirection` —
  not advertised and not implemented
- `$translate` `dependency` — accepted and ignored; `reverse` — R4/R4B
  builds only, an R5/R6 build answers 400 `not-supported` (send `targetCode`
  + `targetSystem`, which every build reads)
- Search `_id`, `_sort`, chained params, modifiers, `_include`, `_elements`,
  accurate `_total`, pagination links — not implemented

Do not build UI affordances for these until the server implements them.
