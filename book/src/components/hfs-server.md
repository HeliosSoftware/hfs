# HFS Server

The `hfs` binary is the main Helios FHIR Server. It exposes a FHIR-compliant REST API backed by a configurable [storage backend](../configuration/storage-backends.md).

## Running

```bash
# Default: R4, SQLite (file fhir.db), port 8080
cargo run --bin hfs

# Or from a release binary
./hfs
```

## API Endpoints

| Interaction | Method | URL |
|------------|--------|-----|
| Capabilities | GET | `/metadata` |
| Read | GET | `/[type]/[id]` |
| Version read | GET | `/[type]/[id]/_history/[vid]` |
| Update | PUT | `/[type]/[id]` |
| Patch | PATCH | `/[type]/[id]` |
| Delete | DELETE | `/[type]/[id]` |
| Create | POST | `/[type]` |
| Search | GET / POST | `/[type]?params` or `/[type]/_search` |
| Instance history | GET | `/[type]/[id]/_history` |
| Type history | GET | `/[type]/_history` |
| System history | GET | `/_history` |
| Batch / transaction | POST | `/` |
| Health | GET | `/health` |

History reads (instance, type and system `_history`) accept `_count` (capped at `HFS_MAX_PAGE_SIZE`), `_since` (an RFC 3339 instant with a time zone, such as `2024-01-01T00:00:00Z`; only versions created at or after it are returned) and `_format`, each at most once. FHIR's general parameters `_pretty`, `_summary` and `_elements` are accepted but not applied to history. The other history parameters FHIR defines, `_at`, `_list` and `_sort`, are not implemented. They are refused with `400 Bad Request` and an OperationOutcome with issue code `not-supported`, whatever their value and whatever `Prefer: handling` the request sends, because answering with the unfiltered, default-ordered history would look like a filtered or sorted answer. Use `_since` to narrow a history read by time. Any other parameter is refused with `400` (issue code `invalid`) under `Prefer: handling=strict` and ignored otherwise: unlike a searchset, a history Bundle has nowhere to report an ignored parameter. A `_count` that is not a non-negative integer, a `_since` that is not an instant, or a repeated `_count`, `_since` or `_format` is a `400` with issue code `invalid`. History Bundles carry a `self` link and, when there is another page, a `next` link that carries the effective `_count` (the default when the request sent none, capped at `HFS_MAX_PAGE_SIZE`) plus the request's `_since` and `_format`: follow `next` to read the following page. A `_count=0` page has no `next`. Its `_cursor` is opaque, so use the link as given; a `_cursor` that does not decode, or a repeated one, is a `400` with issue code `invalid`.

A `DELETE [type]/[id]` of a resource that never existed, or that is already deleted, is a successful no-op (#2523): `204 No Content`, or `200 OK` with an informational OperationOutcome (`severity` `information`, `code` `informational`, saying nothing was deleted) when the request sends `Prefer: return=OperationOutcome` — the answer a conditional `DELETE [type]?criteria` that matches nothing already gives. FHIR R4, R4B and R5 ([http.html#delete](https://hl7.org/fhir/R4/http.html#delete)) say a server should answer `200` or `204` "if the resource does not exist at all", and that deleting a resource that is already deleted "has no effect". Nothing is written for it — no history version, no tombstone, no `lastUpdated` change — and no subscription notice is sent; the AuditEvent records a successful delete of the addressed `Type/id`. A batch or transaction `DELETE` entry answers the same `204`, and the rest of the transaction commits. This holds on every storage backend, S3 included (S3 refuses transaction Bundles outright, so there it covers the plain delete and batch entries). With `If-Match` (or a Bundle entry's `ifMatch`) an absent or deleted resource is still `412 Precondition Failed`, and a read of a deleted resource is still `410 Gone`. Until #2523 the answer was `404 Not Found` (`410 Gone` on S3 for an already-deleted id), and a transaction entry failed the whole Bundle with `400`: a client that read the `404` as "it was not there" now gets `204`, or `200` with the OperationOutcome above.

The same URLs in a batch or transaction `GET` entry are answered like the direct requests (#2380): a vread entry carries the requested version (or is a `404` / `410` entry), and a history entry carries the `history` Bundle, with the parameters, refusals and links above and the Bundle request's `Prefer: handling`; `_format` in an entry URL is ignored. In a transaction they run after the writes, as search entries do: a refused or malformed parameter fails the whole transaction before anything is written, while a missing or deleted version is that entry's own error.

A batch `PUT` or `DELETE` entry that carries `request.ifMatch` gets the same answer as the same request with an `If-Match` header outside a Bundle (#2527). FHIR R4, R4B and R5 ([http.html#transaction](https://hl7.org/fhir/R4/http.html#transaction)) say Bundle entries are "subject to the normal processing for each, including … version aware updates". A tag that does not match the current version is a `412 Precondition Failed` entry. When it does match, the write is pinned to that version: if another writer changes the resource after the check, the entry is `409 Conflict` and the other writer's version survives, and a `PUT` on a resource that was deleted after the check is `404 Not Found` and the resource stays deleted. Two entries in one batch that carry the same `ifMatch` for one id therefore write once. The other answers `409` if it was checked before the first one wrote, or `412` if it was checked after; on SQLite, which runs batch entries one at a time, it is always `412`. Until #2527 such an entry wrote over whatever was current, so it could overwrite or delete a version the client never saw, or bring a deleted resource back with `201`. Entries without `ifMatch` are unchanged: the last writer wins, and a `PUT` on a deleted resource brings it back.

### Terminology-backed search modifiers

A token search with `:in`, or with `:below` / `:above` on a `system|code` value, is expanded by the terminology server set in `HFS_TERMINOLOGY_SERVER` (`POST ValueSet/$expand`) before the search runs, also when the parameter ends a chain (`subject.gender:in=…`) or a `_has`. This applies to type-level searches (`GET [type]?…` and `POST [type]/_search`) and to search entries in a batch or transaction Bundle; compartment and system-level searches do not expand these modifiers. When the expansion fails, `Prefer: handling` decides what happens (#3466); a Bundle search entry follows the Bundle request's `Prefer: handling` (before #3466 it was always lenient). Under `Prefer: handling=strict` the search fails with an OperationOutcome instead of running without the filter: `400 Bad Request` (issue code `invalid`) when the terminology server answers `404` (it does not know the ValueSet) or another `4xx` such as `400` or `410`; `422 Unprocessable Entity` (issue code `processing`) when it answers `422` or reports `too-costly` (HTS does so above `HTS_MAX_EXPANSION_SIZE`, default 3500, and also answers `422` for, for example, a circular ValueSet reference); `501 Not Implemented` when it answers `501`; and `503 Service Unavailable` (issue code `transient`, with `Retry-After`) when it cannot be reached, answers `401`, `403`, `429` or another `5xx`, or answers something that is not an expansion. A redirect from the terminology server to another scheme, host or port is not followed, and its `3xx` is handled like a `5xx` answer (#3639). The error names the parameter as the client wrote it (for example `subject.gender:in`); it does not echo the terminology server's answer or connection details. Under lenient handling (the default) the parameter is dropped and the searchset carries one `search.mode = outcome` entry (severity `warning`, code `incomplete`) naming each dropped parameter as written and why, so a client can tell the result is wider than it asked for. That entry is on the first page only: the `self` and `next` links leave the dropped parameter out, so later pages are the wider search without the warning. It is not added to a `_summary=count` answer, which has no entries, so a client that counts and must not over-count should send `handling=strict`. Once the terminology server is found unreachable in a request, the request's remaining terminology parameters are dropped without calling it again. An expansion with no codes (an empty `contains`, or an `expansion` without `contains`) is not a failure: the parameter then matches nothing. `:not-in` is not implemented and is answered `501 Not Implemented`, as is every terminology modifier when `HFS_TERMINOLOGY_SERVER` is unset.

The terminology operations `CodeSystem/$lookup`, `CodeSystem/$validate-code`, `CodeSystem/$subsumes`, `ValueSet/$expand`, `ValueSet/$validate-code` and `ConceptMap/$translate` (`GET` and `POST`, direct or as a Bundle entry) are forwarded to the same `HFS_TERMINOLOGY_SERVER`, and its answer is returned (#4230). `ValueSet/[id]/$expand` and `ValueSet/[id]/$validate-code` send the ValueSet stored in HFS along, so it need not exist on the terminology server; the code systems it refers to must. The caller needs a search grant on the type (read for the instance-level forms); the caller's credentials are not sent on. `/metadata` lists these operations only while the variable is set; without it they answer `501 Not Implemented`. A `400`, `404`, `409`, `410`, `422` or `501` of the terminology server is passed on with its issues; when it is unreachable, busy or takes over 30 seconds the answer is `503`, and any other failure is `502`.

## Key Features

- Full CRUD operations
- Search with chained parameters
- Resource history and ETag versioning
- Batch and transaction bundle support
- Multi-tenancy via header or URL path (see [Multi-Tenancy](../configuration/multi-tenancy.md))
- CORS support
- Request ID tracking

## Configuration

The server is configured entirely through [environment variables](../configuration/environment-variables.md). No config files required.

```bash
# Explicit example
HFS_SERVER_PORT=3000 \
HFS_BASE_URL=https://fhir.example.com \
HFS_STORAGE_BACKEND=postgres \
HFS_DATABASE_URL="postgresql://user:pass@localhost/fhir" \
HFS_LOG_LEVEL=debug \
  ./hfs
```

`HFS_BASE_URL` is the public origin HFS writes into FHIR responses. Include a
reverse-proxy path prefix when one exists, for example
`https://fhir.example.com/fhir`. HFS validates and logs the value at startup.
It warns when a loopback base does not match the listener.
