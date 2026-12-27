# SQL-on-FHIR

The `helios-sof` crate implements the [SQL-on-FHIR specification](http://hl7.org/fhir/uv/sql-on-fhir). It transforms FHIR resources into flat tabular data using declarative **ViewDefinitions** and ships two executables (`sof-cli` and `sof-server`).

---

## What Is SQL-on-FHIR and ViewDefinitions?

FHIR data is deeply nested and polymorphic — a single `Patient` resource might have an array of names, each with an array of given names, all with multiple use codes. SQL-on-FHIR solves the problem of getting this data into flat tabular form (rows and columns) that SQL engines, pandas, and BI tools can consume natively.

A **ViewDefinition** is a JSON document that describes how to flatten a FHIR resource type into a table. It specifies:
- Which resource type to flatten (`from.resourceType`)
- Which columns to extract, each with a name and a FHIRPath expression (`select[].column[]`)
- Optional `forEach` clauses to iterate over repeated elements

---

## Writing Your First ViewDefinition

Here is a complete ViewDefinition that extracts key demographics from `Patient` resources:

```json
{
  "resourceType": "ViewDefinition",
  "id": "patient-demographics",
  "name": "PatientDemographics",
  "title": "Basic Patient Demographics",
  "description": "Flattened patient demographic data",
  "from": {
    "resourceType": "Patient"
  },
  "select": [
    {
      "column": [
        {"name": "id",           "path": "getResourceKey()"},
        {"name": "birth_date",   "path": "birthDate"},
        {"name": "gender",       "path": "gender"},
        {"name": "first_name",   "path": "name.where(use='official').given.first()"},
        {"name": "last_name",    "path": "name.where(use='official').family"},
        {"name": "ssn",          "path": "identifier.where(system='http://hl7.org/fhir/sid/us-ssn').value"},
        {"name": "email",        "path": "telecom.where(system='email').value"},
        {"name": "phone",        "path": "telecom.where(system='phone' and use='mobile').value"},
        {"name": "address_line", "path": "address.where(use='home').line.join(', ')"},
        {"name": "city",         "path": "address.where(use='home').city"},
        {"name": "state",        "path": "address.where(use='home').state"},
        {"name": "postal_code",  "path": "address.where(use='home').postalCode"}
      ]
    }
  ]
}
```

Save this as `patient-view.json` and run:

```bash
sof-cli --view patient-view.json --bundle patients.json
```

Output (CSV):
```
id,birth_date,gender,first_name,last_name,ssn,email,phone,...
p1,1980-04-14,male,John,Smith,,john@example.com,555-1234,...
```

---

## Resolving References Across Resources

ViewDefinitions can follow a FHIR `Reference` to the resource it points at with
the FHIRPath `resolve()` function. The resolution scope is the **entire input
bundle**, so a view over one resource type can pull columns from a *different*
resource elsewhere in the bundle. For example, flattening `Encounter`s together
with their subject `Patient`:

```json
{
  "resourceType": "ViewDefinition",
  "resource": "Encounter",
  "select": [
    { "column": [{ "name": "encounter_id", "path": "id" }] },
    {
      "forEach": "subject.resolve()",
      "column": [
        { "name": "patient_id",     "path": "id" },
        { "name": "patient_family", "path": "name.family" }
      ]
    }
  ]
}
```

Given a bundle that contains both the `Encounter` (`subject.reference =
"Patient/pat-1"`) and the sibling `Patient/pat-1`, this produces one row joining
the two resources. `resolve()` also works inside `where` clauses, e.g.
`"path": "subject.resolve().gender = 'female'"`.

What `resolve()` can dereference:

- **Bundle-level references** — `Type/id` (e.g. `Patient/pat-1`) matched against
  any resource in the input bundle, regardless of its type.
- **Absolute references** — a URL or URN (such as
  `https://example.org/fhir/Patient/pat-1` or `urn:uuid:…`) that equals the
  `fullUrl` of a bundle entry resolves to that entry. When HFS runs a view over
  its own storage, a URL under the server's base URL (`<base>/Patient/pat-1`,
  with the tenant segment when the tenant is in the URL) resolves as
  `Patient/pat-1`.
- **Contained resources** — `#fragment` (and bare-id) references resolved against
  the `contained` array of the resource being processed.

Behavior and limits:

- A `Type/id` reference that matches no resource yields a typed stub, so
  `resolve() is Patient` still evaluates correctly while data columns are null
  (the reference simply produces null values rather than an error).
- A reference that is not `#id`, a bare id or `Type/id` (for example a non-FHIR
  URL, or a canonical URL such as `http://loinc.org/vs/abc`) does not resolve:
  `resolve()` returns empty. Its last path segment is not matched against
  resource ids.
- An absolute reference that matches no entry's `fullUrl` and is not under the
  server's own base URL names a resource on another server: `resolve()`
  returns only the data-free typed stub, never a resource of the input with the
  same `Type/id`
  ([#3214](https://github.com/HeliosSoftware/hfs/issues/3214)). `sof-cli`,
  `sof-server`, `pysof` and inline `resource` runs on HFS have no base URL, so
  for them only `fullUrl` matches apply. Views that relied on
  `http://other.example/fhir/Patient/1` resolving to a local `Patient/1` now
  see null columns; use relative references, entry `fullUrl`s, or remote
  resolution below.
- In **streaming NDJSON mode** (`sof-cli` on large `.ndjson` inputs), the scope
  is limited to the current chunk; a reference that points at a resource in a
  different chunk will not resolve. Use a single Bundle for full cross-resource
  resolution.

### Remote resolution against trusted servers

By default `resolve()` only searches resources present in the input. You can
optionally let it fetch references that point at **explicitly trusted** FHIR
servers, so a reference like `https://fhir.example.org/r4/Patient/pat-1` is
retrieved over the network and folded into the resolution pool before rows are
generated. A fetched resource is matched by the URL it was fetched from, so a
resource in the input with the same `Type/id` does not stand in for it.

This is **off by default** and gated by a strict allowlist. Enable it with the
`SOF_RESOLVE_*` environment variables (or the `sof-cli` flags):

| Variable | Default | Meaning |
|----------|---------|---------|
| `SOF_RESOLVE_REMOTE` | `false` | Master switch. |
| `SOF_RESOLVE_ALLOWED_BASE_URLS` | *(empty)* | Comma-separated trusted bases, e.g. `https://fhir.example.org/r4,https://hapi.example.com/baseR4`. Empty ⇒ nothing is fetched. |
| `SOF_RESOLVE_TIMEOUT_MS` | `5000` | Per-request timeout. |
| `SOF_RESOLVE_MAX_FETCHES` | `256` | Hard cap on fetches per run. |
| `SOF_RESOLVE_MAX_DEPTH` | `1` | Rounds of chained-reference following. |
| `SOF_RESOLVE_MAX_RESPONSE_BYTES` | `5000000` | Response size cap. A larger response is not read past this size, with or without a `Content-Length`, and the reference stays unresolved. |
| `SOF_RESOLVE_CONCURRENCY` | `8` | Max concurrent fetches. |
| `SOF_RESOLVE_AUTH` | *(none)* | Optional per-host bearer tokens, `host=token,host2=token2`. |
| `SOF_RESOLVE_ALLOW_PRIVATE_ADDRESSES` | `false` | Permit allowlisted hostnames to resolve to private/internal addresses (RFC1918 / IPv6-ULA), e.g. an internal load balancer. Loopback and link-local stay blocked. |
| `SOF_RESOLVE_CACHE_MAX_ENTRIES` | `10000` | Max entries in the streaming cross-chunk fetched-resource cache (LRU, with negative caching). Bounds memory; evicted-then-reused references re-fetch. Ignored by the single-Bundle path. |

```bash
sof-cli --view v.json --bundle b.json \
  --resolve-remote \
  --resolve-allowed-base-urls "https://fhir.example.org/r4"

# Internal deployment behind a load balancer (e.g. Traefik) addressed by hostname:
sof-cli --view v.json --bundle b.json \
  --resolve-remote \
  --resolve-allowed-base-urls "https://fhir.internal.corp/r4" \
  --resolve-allow-private-addresses
```

Security model (default-deny):

- A reference is fetched only if it is an absolute `http`/`https` URL that matches
  an allowlist entry on **scheme + host + port + path-prefix** (parsed-URL
  comparison, never substring).
- Hostnames are resolved and validated before connecting, and the HTTP client is
  pinned to the validated addresses (this defeats DNS rebinding). By default a name
  that resolves to a private, loopback, link-local, or otherwise non-public address
  is **blocked**. Non-public includes the IPv6 documentation, benchmarking,
  discard-only, ORCHID / DRIP identifier and SRv6 SID ranges, and every other
  IPv6 address outside global unicast `2000::/3` (unallocated or reserved
  space). An IPv6 address
  that carries an IPv4 address (IPv4-mapped, IPv4-compatible, IPv4-translated,
  NAT64, 6to4, Teredo, ISATAP) is judged by that IPv4 address. Outside
  `2000::/3` only the IPv4-mapped, IPv4-compatible, IPv4-translated and NAT64
  `64:ff9b::/96` forms can pass, so a NAT64 address that carries a public IPv4
  address stays reachable.
- **Internal servers and load balancers** (e.g. Traefik) addressed by hostname are
  supported via `SOF_RESOLVE_ALLOW_PRIVATE_ADDRESSES=true` /
  `--resolve-allow-private-addresses`, which permits allowlisted hosts to resolve
  to RFC1918 / IPv6-ULA addresses (and the deprecated IPv6 site-local
  `fec0::/10`). Even then, **loopback and link-local (including
  the `169.254.169.254` cloud-metadata endpoint) remain blocked**, and so does
  the unallocated IPv6 space outside `2000::/3`. Allowlisting a
  literal IP (e.g. `https://10.0.0.5/r4`) is also accepted as an explicit operator
  decision.
- `http://` is permitted only where an `http://` base is explicitly allowlisted;
  redirects are disabled; per-request timeout, response-size, and total-fetch
  caps are enforced.
- Any failure (disallowed host, timeout, non-2xx, oversize, unparseable) is
  non-fatal — the reference falls back to the typed-stub/null behavior above.

Notes:

- Enabling remote resolution makes a run's output depend on remote server state
  at query time, trading reproducibility for cross-server joins.
- Remote resolution works in **streaming / NDJSON** mode too: each chunk's external references are prefetched and folded into that chunk's pool, with one cache shared across the whole stream (a reference recurring across chunks is fetched once, bounded by `SOF_RESOLVE_CACHE_MAX_ENTRIES`) and `SOF_RESOLVE_MAX_FETCHES` applied as a per-stream cap. Note this resolves *remote* references only — a reference to a resource in a **different chunk of the same input** is still not resolved locally (in-bundle resolution is per-chunk).
- Resolution against arbitrary (non-allowlisted) servers and logical
  (identifier-based) references remain out of scope; see issue
  [#167](https://github.com/HeliosSoftware/hfs/issues/167).

---

## Using sof-cli for Batch Transforms

```
sof-cli [OPTIONS]
```

### Core flags

| Flag | Description |
|------|-------------|
| `-v, --view <FILE>` | Path to ViewDefinition JSON (or stdin) |
| `-b, --bundle <FILE>` | Path to FHIR Bundle or NDJSON file (or stdin) |
| `-s, --source <URL>` | URL-based data source (local, http, s3, gs, azure) |
| `-f, --format <FMT>` | Output format: `csv`, `json`, `ndjson`, `parquet` (default: `csv`) |
| `--no-headers` | Omit CSV header row |
| `-o, --output <FILE>` | Write to file instead of stdout |
| `--since <RFC3339>` | Filter resources modified at or after this time |
| `--limit <N>` | Limit results to N rows (1–10000) |
| `--fhir-version <VER>` | FHIR version: `R4`, `R4B`, `R5`, `R6` (default: `R4`) |

### Parquet-specific flags

| Flag | Default | Description |
|------|---------|-------------|
| `--parquet-row-group-size <MB>` | 256 | Encoded MB at which a row group is cut (64–1024); peak memory is about 3x this value |
| `--parquet-page-size <KB>` | 1024 | Page size in KB (64–8192) |
| `--parquet-compression <ALG>` | snappy | `none`, `snappy`, `gzip`, `lz4`, `brotli`, `zstd` |
| `--max-file-size <MB>` | 1000 | Max file size; creates numbered files when exceeded |

### Streaming NDJSON flags

| Flag | Default | Description |
|------|---------|-------------|
| `--chunk-size <N>` | 1000 | Resources per chunk for streaming NDJSON |
| `--skip-invalid` | false | Skip invalid JSON lines instead of failing |

### Examples

```bash
# CSV from a Bundle file
sof-cli -v patient-view.json -b patients.json

# CSV without headers
sof-cli -v view.json -b data.json --no-headers

# JSON output to file
sof-cli -v obs-view.json -b lab-results.json -f json -o output.json

# NDJSON (one row object per line)
sof-cli -v view.json -b data.json -f ndjson

# Parquet with Zstd compression
sof-cli -v view.json -b data.json -f parquet --parquet-compression zstd -o output.parquet

# Large NDJSON — streaming mode
sof-cli -v view.json -b large-data.ndjson --chunk-size 500

# Filter by time window
sof-cli -v view.json -b data.json --since 2024-01-01T00:00:00Z --limit 500

# Read ViewDefinition from stdin
cat view.json | sof-cli -b data.json -f csv
```

---

## Output Formats

| Format | Description |
|--------|-------------|
| `csv` | Comma-separated values with optional header row |
| `json` | Pretty-printed JSON array of row objects |
| `ndjson` | One JSON row object per line (newline-delimited) |
| `parquet` | Columnar binary format; Snappy compression by default |

In CSV output, a text cell that starts with `=`, `+`, `-`, `@`, a tab or a carriage return is written with a leading `'`, so a spreadsheet shows it as text instead of running it as a formula. A cell holding a plain number (for example `-5` or `+3.5`) is written unchanged. This applies to `sof-cli`, `sof-server`, `pysof` and the HFS `$sql-run` / `$sql-export` CSV output.

### Parquet Type Mapping

Column types follow the `type` declared in the ViewDefinition, using the SQL-on-FHIR 3.0.0-ballot default mappings to ISO/IEC 9075 types:

| FHIR type | Arrow / Parquet type |
|-----------|----------------------|
| `boolean` | `BOOLEAN` |
| `integer`, `positiveInt`, `unsignedInt` | `INT32` |
| `integer64` | `INT64` |
| `decimal` | `UTF8` (digits preserved, trailing zeros stripped; not a float) |
| `instant` | `TIMESTAMP(µs, UTC)` |
| `base64Binary` | `BINARY` |
| `date`, `dateTime`, `time` | `UTF8` |
| `string`, `code`, `uri` and other types | `UTF8` |
| `collection: true` | Arrow `List` of the element type |

Columns that declare no `type` are inferred from the values (a number with a fractional part becomes `UTF8`; integers become `INT32`, widened to `INT64` when needed). A column can override its default with a `tag` named `ansi/type`, for example `DATE` on a `birthDate` column to get a native date:

```json
{ "name": "birth_date", "path": "birthDate", "type": "date",
  "tag": [{ "name": "ansi/type", "value": "DATE" }] }
```

An unknown or incompatible `ansi/type` value is rejected with an error naming the column, and so is a value that does not fit the requested type. The accepted values and the emitter-by-emitter comparison with the specification are in the [`helios-sof` README](https://github.com/HeliosSoftware/hfs/blob/main/crates/sof/README.md#column-type-mapping).

**Upgrading:** `decimal` columns were `FLOAT64`, `instant` columns `UTF8`, `integer64` was truncated to `INT32` and `base64Binary` was `UTF8`. To keep a numeric decimal column, add the tag `ansi/type: DOUBLE PRECISION`. The tag element is `tag` (singular, as in the specification's StructureDefinition); the `tags` spelling in the specification's prose example is a typo and is not read.

Types come from the `type` declared on each ViewDefinition column (a value that does not fit a declared `integer`-family type is an error naming the column); a column with no declared `type` is inferred from the first 100 rows only. An inferred integer column is `INT64` instead of `INT32` when an integer outside the 32-bit range appears in the rows available when the schema is fixed (every row for buffered output, only the leading rows for streamed output). For an inferred column, a later value that does not fit the inferred type (for example a non-integer in an `INT32` column, or a large integer past the leading rows of a streamed result) becomes null; declare the `type` to avoid this. All fields are `OPTIONAL`. Snappy compression is the default.

Parquet and Arrow IPC are encoded incrementally: the schema is fixed before the first row, rows are encoded in batches, and a Parquet row group is written each time its encoded size reaches the configured row group size. Memory therefore stays bounded by about one row group rather than the whole result, and `$sql-run` sends the response as the row groups are written. If a row fails after the response has started, the body is aborted instead of ending in a truncated file with a clean `200`. When a maximum file size is set, splitting happens between batches, so a file can exceed the limit by one batch plus the footer. The first file keeps the plain name and later files are numbered `_002`, `_003` (there is no `_001`).

On the HTTP side, a streamed Parquet or Arrow response has no `Content-Length` and uses chunked transfer encoding. For a `$sql-run` with a ViewDefinition subject, `HFS_REQUEST_TIMEOUT` covers the streamed body too: a body that is not complete that long after the request started is aborted and the statement behind it is stopped, and so is a body the client takes nothing of for that long. Use `$sql-export` for results that take longer. Arrow responses are still subject to response compression. If the client disconnects, encoding stops and the row stream is dropped. Typed columns accept numeric and boolean text (some runners return text); a value that does not fit its declared type is an error naming the column (the response is then aborted, as for any mid-stream error), while a misfit in an inferred column becomes null. For a `$sql-run` with a ViewDefinition subject, `json`, `csv` and `fhir` responses stream the same way once a result has more than 100 rows (100 rows or fewer are returned as an ordinary buffered response); a row error after the first 100 rows aborts the body, and so does reaching `HFS_REQUEST_TIMEOUT`. The Binary envelope, inline resources and SQLQuery/Library subjects are still built in memory.

---

## Using the sof-server HTTP API

```bash
# Start with defaults (port 8080)
sof-server

# Custom port
SOF_SERVER_PORT=9090 sof-server
```

### Endpoint

`POST /$sql-run`

Request body (JSON):

| Parameter | Type | Description |
|-----------|------|-------------|
| `_format` | string | Output format: `csv`, `ndjson`, `json`, `parquet` |
| `header` | boolean | Include CSV header row (`true` / `false`) |
| `subjectResource` | object | ViewDefinition resource |
| `resource` | array | FHIR resources to transform |
| `patient` | string | Filter by patient reference |
| `_limit` | integer | Limit results (1–10000) |
| `_since` | string | Filter by modification time (RFC3339) |

Parameter precedence: **request body > query params > `Accept` header**

### Example

```bash
curl -X POST http://localhost:8080/\$sql-run \
  -H "Content-Type: application/json" \
  -d '{
    "_format": "csv",
    "subjectResource": {
      "resourceType": "ViewDefinition",
      "from": {"resourceType": "Patient"},
      "select": [{"column": [
        {"name": "id", "path": "getResourceKey()"},
        {"name": "family", "path": "name.first().family"}
      ]}]
    },
    "resource": [
      {"resourceType": "Patient", "id": "p1", "name": [{"family": "Smith"}]},
      {"resourceType": "Patient", "id": "p2", "name": [{"family": "Jones"}]}
    ]
  }'
```

### Server environment variables

| Variable | Default | Description |
|----------|---------|-------------|
| `SOF_SERVER_PORT` | `8080` | Server port |
| `SOF_SERVER_HOST` | `127.0.0.1` | Host to bind |
| `SOF_ALLOWED_HOSTS` | (empty) | Host names requests may be addressed to (comma-separated, `*` for any); others get 421. More than one `Host` header gets 400, whatever this is set to. Empty: loopback names on a loopback bind, no check on any other bind. Does not stop cross-origin reads while `SOF_CORS_ORIGINS` is `*` |
| `SOF_SERVER_API_TOKEN` | (none) | Shared bearer token. When set, every route but `/health` and `/metrics` needs `Authorization: Bearer <token>` and answers 401 without it. Unset or empty, every route is open. |
| `SOF_LOG_LEVEL` | `info` | Log level |
| `SOF_MAX_BODY_SIZE` | `10485760` | Max request body (bytes; applies to the decompressed body for compressed requests) |
| `SOF_REQUEST_TIMEOUT` | `30` | Request timeout (seconds) |
| `SOF_ENABLE_CORS` | `true` | Enable CORS |
| `SOF_CORS_ORIGINS` | `*` | Allowed CORS origins |
| `SOF_SERVER_SOURCE_PREFIXES` | (none) | URL prefixes a `$sql-run` `source` may name, comma-separated (for example `file:///srv/fhir/,s3://my-bucket/exports/`). Unset, `source` is refused with 501. A source must match a prefix's scheme, user info, host and port, with a path at or below it; a `file:` source must be a regular file whose real path (symlinks resolved) is under the prefix; HTTP redirects are not followed. Unless `SOF_SERVER_API_TOKEN` is set the server does not authenticate callers, so list only what every caller may read. |
| `SOF_SERVER_SOURCE_MAX_BYTES` | `104857600` | Largest `source` loaded, in bytes; a larger one is refused with 400. `0` is no limit. |

---

## HFS stored-data ordering

For the same stored resources, tenant, ViewDefinition and filters, HFS's
SQLite and PostgreSQL runners apply the following ordering contract.

| Runner and view shape | Row order and preview | Collection cells |
|-----------------------|-----------------------|------------------|
| **SQLite/PostgreSQL, flat** | Ascending stored update timestamp, then bytewise resource ID. Preview is a prefix of unlimited output, and of export on SQLite. | Source occurrence order. |
| **SQLite/PostgreSQL, forEach/forEachOrNull without unionAll/repeat** | The same resource order, then the source occurrence tuple. Preview is a prefix of unlimited output, and of export on SQLite. | Source occurrence order. |
| **PostgreSQL export (`$sql-export`), all view shapes** | Ascending bytewise resource ID, then the source occurrence tuple for expanded views. Export is not ordered by update timestamp, so preview is not a prefix of export. | Source occurrence order. |
| **PostgreSQL, unionAll/repeat** | No total global order guarantee; the output cap remains on the client. | Source occurrence order. |
| **SQLite, unionAll/repeat** | No total global order guarantee; the legacy final SQL LIMIT remains. | Source occurrence order. |
| **Other runners and the standalone evaluator** | Existing behavior; this stored-data SQL contract adds no ordering guarantee. | Existing behavior. |

The occurrence tuple follows select declaration and path order, including
nested, chained and Cartesian expansions. Empty nullable expansions retain
their placeholder occurrence. Each collection array and `join()` string
follows its own source iterations. A scalar first-match `where()` pick, such
as `name.where(use = 'official').first().family`, selects the first matching
source occurrence. These cell rules also apply inside SQL-compilable
`unionAll` and `repeat` views; content, cardinality, casts and null handling
remain unchanged.

For the covered flat and expanded roots, `_limit=N` returns the first N
rows of unlimited output. On SQLite, export preserves that same sequence;
read shards in manifest order. This comparison assumes unchanged data and
identical filters. The requested output cap is applied once after filtering
and ordering; intrinsic scalar picks retain their own limits.

On PostgreSQL, `$sql-export` reads each view in pages of resources in
bytewise resource ID order, so that a view over a large resource type does
not have to sort the whole type before returning its first row. Read shards
in manifest order. Each page is a separate statement, so an export does not
read from a single database snapshot: a resource created or deleted while
the export runs may or may not appear, while resources that stay unchanged are neither
repeated nor skipped. `unionAll` and `repeat` views are paged the same way
and keep their lack of a total global order.

The [#1623 regression](https://github.com/HeliosSoftware/hfs/issues/1623)
uses `p-large` with 150 names, `p-empty` with no names and `p-filtered` with
one temporary name. A `forEachOrNull: "name"` view produces 152 unlimited
rows. Within `p-large`, `Family-1`, `Family-2` and `Family-3` retain their
source order. `_limit=50` returns the first 50 rows of that full sequence,
including any preceding nullable rows, with the same data and filters.

A `forEach` inside `unionAll` or `repeat` follows its parent's legacy
exception. A `repeat` with one path that cannot recur on the type it
reaches, such as `repeat: ["component"]` on Observation (a component has no
`component`), is planned as a `forEach` over that path and follows the
`forEach` row order. Total global order for those shapes, and changes to indexed
paths or `%rowIndex`, remain follow-up work in
[#1867](https://github.com/HeliosSoftware/hfs/issues/1867).

Previously tied expanded rows and unordered collection cells may now appear
in a different sequence. The additional sort keys can increase query cost,
especially for unlimited output; a preview limit does not guarantee that
the database reads only N source rows.

### Peek (`Prefer: peek`)

To preview a ViewDefinition or SQL Query / SQL View Library over a large stored
dataset in bounded time without risking a `408`/`504` timeout, send an RFC 7240
`Prefer` header on `$sql-run`:

```http
POST /$sql-run?_format=json&_limit=100
Prefer: peek, wait=5
```

- **Opt-in modes**: `Prefer: peek` or `peek=auto`, `peek=prefix`, or
  `peek=cohort` (with optional `; patients=K`, `1..=HFS_SOF_PEEK_MAX_PATIENTS`,
  default `50`). ViewDefinition subjects run in prefix mode (`peek=cohort`
  falls back to prefix, or returns `422` with `Prefer: handling=strict`). SQL
  Query and SQL View Library subjects support both prefix and cohort modes:
  - `peek=prefix` always runs prefix mode.
  - `peek=cohort` runs cohort mode when available; otherwise it falls back to
    prefix, or returns `422` when `Prefer: handling=strict` is also sent. If
    graph resolution times out before the plan exists, `handling=strict` still
    returns `422` for plan-independent reasons (unsupported runner, caller
    filters on a runner without caller-cohort support, or missing `Patient`
    grant), whereas plan-dependent availability (such as whether any leaf is in
    the `Patient` compartment) cannot be enforced before the plan exists and
    returns `200 OK` with `stop=time`.
  - Bare `peek` / `peek=auto` runs RowWise prefix when the query is a plain
    single-leaf `SELECT`, otherwise cohort mode when available, otherwise
    OneShot prefix.
- **Adaptive slice scan (ViewDefinitions)**: instead of sorting the entire type
  by `(last_updated, id)`, peek walks resources in backend slice order in
  growing pages (`256`, `1024`, `4096`, … ×4; MongoDB caps `unionAll` pages at
  `1024`) until it collects `_limit + 1` rows, reads
  `HFS_SOF_PEEK_MAX_RESOURCES` resources, exhausts the type, or reaches the
  wall-clock deadline (`min(wait, HFS_SOF_PEEK_MAX_WAIT_SECS,
  HFS_REQUEST_TIMEOUT − 1 s)` minus a 250 ms format reserve). Because pages are
  separate statements, a peek is not a point-in-time snapshot; writes behind
  the cursor while the peek runs may not appear. The documented `wait` bound
  holds for the default non-blocking audit sink configuration; when audit is
  configured in `block` mode, peek waits to record the `AuditEvent` rather than
  dropping or skipping audit.
- **SQL Query and SQL View Libraries**: both stored and inline
  (`subjectResource`) Libraries support peek under one shared wall-clock
  deadline. Peek runs an empty-slice validation pass first so SQL and compile
  errors still surface as `4xx` and output column names are known even when no
  rows return. It then selects one of three execution paths using a
  positive-allowlist SQL classifier over the subject and every interior SQL
  View:
  - **RowWise prefix**: a single plain `SELECT` over one leaf ViewDefinition
    with no SQL Views, joins, CTEs, set operations, aggregates, windows,
    `DISTINCT`, `ORDER BY`, `LIMIT`/`OFFSET`/`FETCH`, subqueries, or volatile
    calls walks the leaf in adaptive id pages just like a ViewDefinition peek
    (so `SELECT * FROM v` and `_limit=1` reads inspect only the needed prefix
    pages).
  - **OneShot cohort**: available on SQLite, PostgreSQL, and standalone MongoDB
    (not S3 or search-offloaded composites) when at least one leaf reads
    `Patient` or a `Patient`-compartment resource type, and — for server-picked
    cohorts — the caller holds an unrestricted `Patient` read/search grant
    (otherwise the request falls back to prefix without auditing a `Patient`
    refusal). On MongoDB, requests carrying caller `patient` or `group` filters
    also fall back to prefix so in-process filter semantics stay unchanged.
    - **Cohort choice**: when the caller supplies `patient` and/or `group`,
      HFS resolves live, tenant-scoped, version-pinned `Group` members under
      the shared deadline (deleted or absent Groups yield no members), unions
      them with explicit `patient` references (normalizing each reference once
      with the same rule as ordinary runs), sorts bytewise, and caps the
      cohort at `HFS_SOF_PEEK_MAX_PATIENTS` (truncation sets `stop=scan` and
      `complete=?0`). Otherwise HFS picks the first `K` live `Patient` IDs in
      bytewise order (`patients=K`, default `50`, respecting the run's stored
      FHIR version pin and `_since` before `LIMIT`), adds `Patient` to the
      audited `resource-type` list, and records the clamped applied `K` as
      `peek-patients-requested` on the `AuditEvent`.
    - **Per-leaf slicing**: `Patient` leaves receive the cohort IDs;
      `Patient`-compartment leaves look up their matching resource IDs from the
      local reference index (`idx_search_reference_pattern` on PostgreSQL,
      `idx_search_reference_v2` on MongoDB, local `search_index` on SQLite),
      capped at `min(HFS_SOF_PEEK_MAX_RESOURCES, max_slice_page)` per leaf (and
      an 8 MiB BSON `$in` byte budget on MongoDB); non-compartment leaves use a
      prefix slice under a server-picked cohort (marking `joins=unaligned` on
      multi-relation queries) or an empty slice under a caller-picked cohort.
      An empty or deleted caller `Group` (with no `patient`) runs with empty
      slices so aggregates still emit their empty-input row.
    - **Execution and fallback**: cohort runs once (`max_rows = min(_limit + 1,
      HFS_SOF_SQLQUERY_MAX_ROWS)`) with no growth ladder. When a caller-picked
      cohort is neither truncated nor capped on any leaf, HFS executes the
      ordinary filtered statement (caller `patient`/`group` filters alone, with
      no `Ids` slices) under the peek deadline, `max_rows`, and canonical
      wrapper, so the result is the full run itself (`complete=?1,
      fidelity=exact` when `stop=end`, not volatile, and no `resolve()` leaf).
      When a caller-picked cohort is truncated or capped on any leaf, the
      sliced execution keeps the caller's `patient`/`group` predicate alongside
      the ID slices (`complete=?0`) so a resource whose membership changed
      between the probe and execution can never appear; a resource moved into
      the cohort during that window may be missed (the same exposure as any
      two-statement read). If any cohort ID or Group lookup times out, peek
      falls back to OneShot prefix with whatever budget remains (`basis=prefix`,
      `basis=all`, or `stop=time, rows=0` if expired).
    - **Index lag and versioned references**: cohort ID lookups are not gated
      on deferred search-index rebuilds; a cohort peek during an active
      deferred rebuild may miss not-yet-indexed resources. For versioned
      references (`Patient/x/_history/n`), PostgreSQL and MongoDB strip the
      `/_history/<vid>` suffix when writing `search_index.value_reference` (so
      cohort index probes match them), whereas SQLite stores `value_reference`
      verbatim and MongoDB's in-process caller filter compares the original
      reference.
  - **OneShot prefix growth ladder**: every other Library query (or when cohort
    is unavailable or explicitly bypassed with `peek=prefix`) runs the whole
    plan on growing per-leaf prefix slices (`256`, `1024`, `4096`, … ×4 up to
    `min(HFS_SOF_PEEK_MAX_RESOURCES, max_slice_page)` per leaf) while rows
    remain below `_limit + 1`, any leaf is not exhausted, and budget remains.
    If a later rung times out, peek returns the last completed rung's rows with
    `stop=time` (or `0` rows with the validation columns if no rung finished).
    Reaching `HFS_SOF_SQLQUERY_MAX_ROWS` reports `stop=rows`, never `end`; on
    embedded backends (MongoDB, S3), a leaf exceeding
    `HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD` under peek reports `stop=scan`
    instead of `422`.
- **Slice order by backend**:
  - **SQLite, PostgreSQL, and MongoDB** walk live resources in bytewise
    resource `id` order; soft-deleted tombstones are excluded from `resources`.
  - **S3** walks resource directories in object-key order (flat key order in V1
    keyspace layout, hash-sharded key order in V2); soft-deleted tombstones
    count toward `resources` in `X-HFS-Peek` while yielding no rows.
- **Row order and determinism**: flat and `forEach` ViewDefinitions emit rows
  in slice order plus occurrence ordinals; `unionAll` and `repeat`
  ViewDefinitions emit rows in a deterministic per-page order. For Library
  subjects without a top-level `ORDER BY`, peek wraps the statement in a
  canonical sort (`ORDER BY ROW(__hfs_peek_q.*)::text COLLATE "C"` with
  `SET LOCAL max_parallel_workers_per_gather = 0` on PostgreSQL; `ORDER BY
  1..n` on SQLite), so peek row order may differ from a non-peek run while
  `complete=?1` remains a multiset claim. When the subject carries its own
  top-level `ORDER BY`, peek preserves it. Repeatable output across identical
  peek requests (excluding `stop=time`) holds when the query's own full result
  is deterministic: no volatile calls (`random()`, `now()`, `current_*`,
  `datetime('now')`, session functions), no ties under its `ORDER BY`, no inner
  `LIMIT` without a total order, and no order-sensitive aggregate without an
  `ORDER BY`. `_limit` defaults to `100` (`1..=1000`).
- **Semi-joins, deduplication, volatile calls, and `resolve()`**:
  - Semi-joins (`EXISTS`, `IN (SELECT ...)`, `ANY`/`ALL`), outer joins,
    `DISTINCT`, deduplicating `UNION` (without `ALL`), `EXCEPT`/`INTERSECT`,
    aggregates, windows, `LIMIT`/`OFFSET`, and unrecognised constructs are
    classified as non-monotone and report `fidelity=estimate` whenever the read
    is partial (`UNION ALL` stays monotone). On embedded backends (MongoDB,
    S3), a plan containing a SQL View also reports `fidelity=estimate` whenever
    the read is partial.
  - **Completeness invariant**: `complete=?1 ⇒ fidelity=exact` holds for every
    basis (`all`, `prefix`, and `cohort`). complete means the peek read all
    input and its rows are a correct full answer. For queries whose answer
    depends on row order or ties (LIMIT without a total ORDER BY, window
    functions, DISTINCT ON, order-sensitive aggregates), another run may return
    a different correct answer. `fidelity` is classified as `subset` or
    `estimate` only when the read was partial (or when volatile calls or
    `resolve()` prevent claiming completeness). With `_format=fhir`, if any
    output column holds values of more than one JSON kind among non-nulls
    (integer vs decimal vs string vs boolean), HFS withholds `complete=?0`
    while leaving `fidelity` unchanged because FHIR cell types are inferred
    from row order.
  - Any volatile call forces `fidelity=estimate` and `complete=?0` in every
    mode, even when every leaf is exhausted. Date/time functions applied to
    stored text that itself names a relative time are treated as stable.
  - On in-process runners, FHIRPath `resolve()` operates over per-page
    resolution pools, so slicing across page boundaries can change emitted
    rows. Whenever a ViewDefinition (or any leaf ViewDefinition of a Library)
    uses `resolve()` in any expression (`path`, `forEach`, `forEachOrNull`,
    `repeat`, or `where.path`), `X-HFS-Peek` keeps `basis` per reach (`all`,
    `prefix`, or `cohort`) and sets `complete=?0` (`fidelity=subset` for single
    ViewDefinitions, `fidelity=estimate` for Libraries).
- **Buffered response and receipt**: every peek returns a buffered `200 OK`
  (unless the request, ViewDefinition, or SQL is invalid) with `Cache-Control:
  no-store`, `Vary: Prefer`, `Preference-Applied: peek=prefix|cohort, wait=N`,
  and an RFC 8941 `X-HFS-Peek` dictionary:

```text
Preference-Applied: peek=prefix, wait=5
X-HFS-Peek: complete=?0, stop=rows, basis=prefix, fidelity=subset, rows=100, resources=256, elapsed-ms=41
```

```text
Preference-Applied: peek=cohort, wait=5
X-HFS-Peek: complete=?0, stop=end, basis=cohort, fidelity=subset, patients=50, rows=84, resources=134, elapsed-ms=29
```

| Key | Values | Meaning |
|-----|--------|---------|
| `complete` | `?1` / `?0` | Under prefix, `?1` only when `basis=all`, `stop=end`, not volatile, and no `resolve()` leaf. Under cohort, `?1` only for a caller-picked cohort that was not truncated, with no leaf capped, not volatile, no `resolve()` leaf, and `stop=end`; server-picked cohorts always report `?0`. |
| `stop` | `end`, `rows`, `scan`, `time` | Input exhausted, `_limit` (or `HFS_SOF_SQLQUERY_MAX_ROWS`) reached, resource/cohort/materialization cap reached, or time budget elapsed. |
| `basis` | `all`, `prefix`, `cohort` | `all` when every leaf finished (`stop=end`) or was cut by `stop=rows` in prefix mode; `cohort` when cohort-sliced; else `prefix`. |
| `fidelity` | `exact`, `subset`, `estimate` | `exact` whenever the full read for the request ran without partial slicing (`basis=all` in prefix mode, or an untruncated/uncapped caller cohort with `stop ∈ {end, rows}`), not volatile, and no `resolve()` leaf (`complete=?1 ⇒ fidelity=exact` always holds); `subset` when partial, monotone, not volatile, no `resolve()` leaf, no capped cohort leaf, and not an embedded SQL View under a partial slice; else `estimate`. |
| `joins` | `unaligned` *(optional)* | Emitted on multi-relation Library peeks (including self-joins and multi-use SQL Views) when `basis=prefix`, or under `basis=cohort` when any leaf was capped or a non-compartment leaf was prefix-sliced. |
| `patients` | integer *(optional)* | Actual patient cohort size `K'` used; present iff `basis=cohort`. |
| `rows`, `resources`, `elapsed-ms` | integers | Rows returned, resources covered by completed leaf slices (live resources on SQLite/PostgreSQL/MongoDB; live + tombstone directories on S3), and server time in milliseconds. |

Empty results preserve columns in CSV headers and Parquet/Arrow schemas (for
Library subjects, ndjson/json/fhir carry no column names on zero rows, so
clients inspecting schema on empty types use `csv`, `parquet`, or `arrow`).
`_format=fhir` adds `Parameters.meta.tag` `SUBSETTED` whenever `complete=?0`;
the `Binary` envelope carries the same response headers. Inline `resource`
inputs ignore `Prefer: peek`; `$sql-export` rejects `Prefer: peek` with `400`
while peek is enabled. Capability discovery is advertised via `valueCode`
extensions (`http://helios.software/fhir/StructureDefinition/sof-peek`) on the
`sql-run` operation entry in `/metadata`: `prefix` on every slice-capable
backend, plus `cohort` when the backend supports cohort peeks (SQLite,
PostgreSQL, and standalone MongoDB without offloaded search).

### Code filters and the search index

On SQLite and PostgreSQL, a view whose `where` tests a clinical code for
equality, such as
`code.coding.where(system = 'http://loinc.org' and code = '8462-4').exists()`,
is narrowed through the search index before the resources are read. The view's
own `where` is still applied to every candidate, so the rows are the same as
without the index. Only the time differs.

The index is used only while the server knows it is complete for the tenant
and resource type. Otherwise the run reads every resource of the type and logs
`full_scan_fallback` with a reason. The server records an incomplete index in
the `search_index_dirty` table: after a `$reindex` with `clearOnly`, while
indexing is deferred or offloaded to a secondary, after a change to a
SearchParameter, and for a resource whose index entries could not all be
extracted. A malformed Coding in `code` or `vaccineCode` can also leave the
index incomplete. For example, a view can read a numeric `"code": 123` as
text, and SQLite can read fields of a Coding or CodeableConcept stored as a
JSON string. Token indexing skips those codes. Queries scan that resource
type for the tenant until the malformed resources are corrected or removed
and a `$reindex` that covers them finishes without errors.

A database written by a release that did not keep this record cannot tell the
server what happened to its index before the upgrade. The first start of a
release that has the table therefore marks every tenant that already has
resources as incomplete, and logs how many it marked. Those tenants scan until
one `$reindex` of the whole tenant finishes without errors: `POST /$reindex`,
not `POST /{type}/$reindex`, and without `updatedSince`. A new database, and a
tenant first written after the upgrade, use the index at once.

Installations upgrading with pre-existing non-string FHIR `code` or
`vaccineCode` values should run `$reindex` on affected resource types before
relying on expanded SQL prefiltering (`HFS_SOF_MULTITABLE_PREFILTER`), so the
updated extractor flags any malformed resources in `search_index_dirty` for
full-scan fallback.

---

## View shape limits

Some ViewDefinitions are refused for their shape alone, before any resource
is read. `$sql-run` answers such a view with `422 Unprocessable Entity` and an
OperationOutcome whose message names the limit.

| Limit | Value | Runners | What is counted |
|-------|-------|---------|-----------------|
| Crossed iterations | 8 | All: SQLite, PostgreSQL, MongoDB, the in-process engine (S3, `sof-cli`, `sof-server`, `pysof`) | The `forEach`, `forEachOrNull` and `repeat` clauses each row takes one element from. Sibling clauses add up, because each multiplies the rows of the others. A clause with iterations nested in it counts as those iterations, unless a nested path does not navigate from its parent element (see below); then it counts in addition to its parent. A `unionAll` counts as its widest branch. |
| `unionAll` alternatives | 64 | SQLite, PostgreSQL, MongoDB | The `unionAll` branches after every nested `unionAll` is distributed to the top of the view; sibling unions multiply. |

For example, a view with one `forEach` each over a Patient's `name`,
`telecom`, `address` and `identifier` crosses four iterations, as does the
SQL-on-FHIR specification's `ConditionFlat` example; a `forEach: "contact"`
with a nested `forEach: "telecom"` crosses one. The count does not see the
data: a few crossed iterations over large arrays are still expensive.

A nested iteration counts as one with its parent only when its path navigates
from the parent element. Paths made of member steps, `$this`, indexers,
`as`/`is` and the functions `where`, `ofType`, `extension`, `first`, `last`,
`tail`, `skip`, `take`, `single` and `distinct` do. Any other nested path
counts as one more crossed iteration, because it can return the same elements
for every parent element: a path that starts from `%resource`,
`%rootResource`, `%context` or a constant, a literal collection such as
`(1 | 2)`, a union, or another function. A `forEach: "contact"` with a nested
`forEach: "%resource.telecom"` crosses two.

### Rows per resource

The in-process engine also limits what the data can do to a view that passes
these checks. It builds at most 1,000,000 row combinations for one resource.
Crossed iterations multiply: five sibling `forEach` clauses over 30 elements
each would give 24,300,000 rows for a single resource. A resource that passes
the limit fails the run with an invalid-ViewDefinition error that names the
limit; `$sql-run` answers `422`. The count includes the intermediate
combinations the engine builds while it expands the selects, so a resource
reaches the limit with somewhat fewer final rows.

The limit applies where the server runs the engine: views over stored data on
S3, and runs over resources carried in the request. It also applies in
`sof-server`. SQLite, PostgreSQL and MongoDB evaluate stored views in the
database and do not apply it, and neither do `sof-cli` and `pysof`.

A run of the in-process engine stops when its request times out or its client
disconnects. On S3 this holds inside one batch of resources too, so an
expensive view does not keep a core busy after its request was answered.

---

## SQL Query and SQL View Subjects

The HFS server's `$sql-run` and `$sql-export` operations accept a SQL Query or SQL View Library as the subject, as well as a ViewDefinition. Where the Library's SQL runs depends on the storage backend.

**SQLite and PostgreSQL: in the primary database.** The query runs as one read-only statement in the database that stores the resources (on PostgreSQL with `HFS_SOF_PG_DECORRELATE=true`, if SELECT-subquery decorrelation rewrote the statement and PostgreSQL raises an eligible, settled SQL or data error, HFS rolls back a savepoint and retries the original SQL once within the same read-only transaction and remaining time limit; timeouts, cancellations, and read-only violations are never retried, and an exhausted deadline prevents the retry from running). Each `depends-on` ViewDefinition becomes a common table expression holding the view's compiled SQL, each nested SQL View one holding its SQL, and the Library's SQL reads them by label. No rows are copied out of the database first: the database plans the views and the query together, so a `WHERE`, a join or an aggregate of the query is applied while the resources are read, and a query with a small result runs over a view of any size. `HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD` does not apply on these backends.

The SQL is written in the database's own dialect, and the `content` attachment is chosen for it. A PostgreSQL server reads the `application/sql;dialect=postgresql` attachment, or a bare `application/sql` one; a Library that offers its SQL only under another dialect (for example only `application/sql;dialect=sqlite`) is refused with a `422` that names the attachment to add. A SQLite server reads `application/sql;dialect=sqlite`, then a bare `application/sql`, then any other. A Library meant to run on both carries one attachment per dialect, or portable SQL in a bare one. Inside the query, a column has the type its ViewDefinition declares: `boolean` (PostgreSQL `boolean`, SQLite `1`/`0`), `integer` and `integer64` (`bigint`), `decimal` (`numeric`; `REAL` on SQLite); every other column, dates and times included, is text, because a FHIR date may be partial. A column without a declared `type` is text. On PostgreSQL a label or column name with upper-case letters must be double-quoted to keep its case (`"birthDate"`), as for any PostgreSQL identifier; a label is also defined in lower case, so `Obs` and `obs` both find a label `Obs`. Rows have no order unless the query has an `ORDER BY`.

Because the Library's SQL runs beside the stored resources, it is checked before it runs, and the statement that runs is rebuilt from the parsed query, not the text received. It must be one `SELECT` (a `WITH` is fine). It can read only its `depends-on` labels and its own CTEs, by unqualified name: a stored table, a schema-qualified name or a catalog is a `400`. The SQL of a nested SQL View can read the labels of the request's dependency graph that are defined before it, which always include those of its own `depends-on` entries; naming its own label or one defined after it is a `400`. Labels are compared without case across the whole graph: `Enc` and `enc` are one table, so using them for two different artifacts is a `400`. `SELECT ... INTO`, `TABLE name`, a locking clause and placeholders other than a declared `:name` are refused. A function must be on the server's list for the database: value, aggregate, window, date, string, math and JSON functions. On PostgreSQL, functions that read files, run SQL held in a string, change settings, take locks or sleep are not on it. On SQLite, neither are `load_extension`, the functions that name the SQLite build (`sqlite_version()`, `sqlite_source_id()`, `sqlite_compileoption_*`) or report on the connection (`changes()`, `total_changes()`, `last_insert_rowid()`), nor the helper functions of the full-text and R-tree modules; `json_each` and `json_tree` (and their `jsonb_` forms) are the only table-valued functions. A call to a function that is not on the list is a `400` naming it. The statement runs in a `READ ONLY` transaction under `HFS_SOF_SQLQUERY_TIMEOUT_SECS` on PostgreSQL, and under a read-only authorizer on SQLite. A result column of a PostgreSQL type the server cannot return (an array, a range, a composite) is a `400` asking for a cast, for example to `text` or with `to_jsonb()`. An error the database raises about the SQL (a syntax error, an unknown column, a failed cast) is a `422` carrying the database's message. A label may not be named after a stored table (`resources`, `search_index`).

**Upgrading from 0.2.12 on PostgreSQL.** HFS 0.2.12 installed stored ViewDefinition objects on PostgreSQL at startup. HFS versions after 0.2.12 remove them at startup without touching `resources`, `ViewDefinition`, or `Library` rows: the four `hfs_sof_views_*` triggers on `resources`, the `hfs_sof_views_maintain()` and `hfs_sof_views_truncated()` functions, the `hfs_sof_views` schema (with its generated tables), and the `sof_stored_view_pending`, `sof_stored_view_stale`, and `sof_stored_views` catalog tables. If `resources` is locked (for example during a long `pg_dump`) or a 0.2.12 node is installing at the same time, startup still succeeds and the newer node waits for or retries the removal in the background with exponential backoff. Because a 0.2.12 node installs these objects when it starts (or while still retrying its first install), whereas an already-running 0.2.12 node whose objects are removed falls back to compiling views live, finish the rollout so no 0.2.12 node is starting for the cleanup to stay final (restarting 0.2.12 with `HFS_SOF_MATERIALIZED_VIEWS=false` also attempts a one-shot best-effort removal, logging a warning on failure); if a 0.2.12 node starts afterwards, the next start of a newer node removes the objects again. Leftover `HFS_SOF_MATERIALIZED_VIEWS*` variables now trigger the "set but no Helios component reads it" warning at startup and can be removed.

**MongoDB and S3: in an embedded engine.** These backends have no SQL engine, so the ViewDefinitions are read from storage (an aggregation pipeline on MongoDB, an in-process scan on S3) and the Library's SQL, in the SQLite dialect, runs in an embedded SQLite database created for the request. The SQLite function list applies there too, as do the rules above on which labels a nested SQL View can read and on comparing labels without case. Each `depends-on` ViewDefinition or nested SQL View is materialized into it in full, and the query's `WHERE` is applied afterwards. Only the columns that the SQL names anywhere are read from storage; a query that selects `*` (or `t.*`) or uses `NATURAL JOIN` reads every column of every dependency. The simplest filters are pushed into the dependency: when the query is one plain `SELECT` over a single `depends-on` ViewDefinition (no join, subquery, CTE or set operation, no SQL View in the graph), each top-level `AND` conjunct of the form `column = literal`, `column <> literal`, `column IS NULL` or `column IS NOT NULL` becomes a `where` of the view, provided the column is declared at the top level of the view with a plain navigation `path`, no `collection`, and a declared `type` matching the literal (date, time and binary columns are never filtered this way). Each dependency is subject to `HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD` (default 1,000,000); one that produces more rows fails the request with a `422` that names it. To stay under the cap, add a `where` to the ViewDefinition, or raise the cap at the cost of memory.

A Library may declare at most 4 × `HFS_SOF_SQLQUERY_MAX_VDS` `depends-on` entries (64 by default) and a request at most 256 `context` entries; exceeding either is a `400` before that Library's own dependencies are fetched. `$sql-export` also accepts at most 64 `subject` entries, both operations accept at most 1000 `patient` plus `group` values, and a tenant may have at most `HFS_EXPORT_MAX_JOBS_PER_TENANT` (default 8) export jobs queued or running, with a `429` and `Retry-After` beyond that. Of those, a tenant runs at most `HFS_EXPORT_MAX_RUNNING_JOBS_PER_TENANT` at once (by default one less than `HFS_EXPORT_MAX_CONCURRENCY`), and the ViewDefinition subjects of one job have `HFS_EXPORT_VIEW_TIMEOUT_SECS` (default 3600, `0` for no limit) between them before the job fails with a `504` `timeout`. With authentication off the tenant is whatever the caller names, so requests without an authenticated principal also share `HFS_EXPORT_MAX_JOBS_ANONYMOUS` (default 32) export jobs queued or running across all tenants, refused the same way. When `HFS_TENANT_REQUIRE_PROVISIONED` is also `false`, startup logs a warning that this shared budget is the only bound on such callers.

A `unionAll` ViewDefinition can be a dependency of either Library type. Its dependency table has one column per distinct name, retaining the first declaration's position and type; every branch contributes its rows, including duplicates. The SQL emitters still require the branches to declare the same columns in the same order.

For `$sql-run` on HFS and sof-server, a `patient` or `group` body parameter must contain a nonblank `valueReference.reference` or `valueString`. The value is trimmed. Identifier-only or display-only references, unsupported value fields, and empty values return a `400` OperationOutcome naming the parameter. HFS applies this rule to inline resources, stored ViewDefinitions and Library subjects; `$sql-export` uses the same rule.

With authentication enabled, a token needs an unrestricted search grant (for example `user/Observation.rs`, not a `patient/` scope) on every resource type the subject reads. The `patient` and `group` parameters read too: a request that names a `patient` also needs that grant on `Patient`, and one that names a `group` needs it on `Group` and on `Patient`, for the group's members. Without it HFS answers `403` before it looks up the Patient or Group, so the answer does not tell whether the id exists. A `$sql-run` over inline `resource` data reads nothing from the server and needs no grant.

Stored-data runners on SQLite, PostgreSQL and S3 use `HFS_DEFAULT_FHIR_VERSION` for FHIR metadata. A server configured for R5 therefore uses R5 cardinality and compartment rules; correcting an earlier R4 default can change stored-data results on such a server.

When SQLite or PostgreSQL cannot lower a computed iteration source, a direct ViewDefinition `$sql-run` returns `422`, including a NUL string literal inside a nested `extension()` or `where()` focus. It no longer substitutes an empty source. A non-path `forEach` source remains unsupported. A compilation failure inside a SQL Query or SQL View dependency is a `422` naming the view on SQLite and PostgreSQL; on MongoDB and S3 it currently surfaces as `500`, tracked in [#1864](https://github.com/HeliosSoftware/hfs/issues/1864).

Where the SQL runs in SQLite (the primary database of a SQLite server, the embedded engine on MongoDB and S3), one statement is also bounded by fixed limits of the SQLite connection, set for that statement only: a string, BLOB or row of at most 128 MiB, a statement of at most 8 MiB, a `LIKE` or `GLOB` pattern of at most 1,024 bytes, and at most 128 `SELECT`s in one `UNION`, `INTERSECT` or `EXCEPT` chain. On a SQLite server the statement is the Library's SQL together with the SQL compiled for every ViewDefinition and SQL View it reaches, so the 8 MiB cover them all. A statement past a limit is a `422` carrying SQLite's message (`string or blob too big`, `statement too long`, `LIKE or GLOB pattern too complex`, `too many terms in compound SELECT`). They are not configurable and do not apply on PostgreSQL. The rows read from one such statement may also hold at most 256 MiB in total (72 bytes for every cell, a NULL included, plus text by its bytes and a BLOB by its base64 form); a result past that is a `422` that names the limit, not a cut result. A result of NULLs or numbers therefore ends at about 3.7 million cells: 37 columns at the default `HFS_SOF_SQLQUERY_MAX_ROWS` of 100,000, more columns with fewer rows. That bounds what the server buffers of a result, not what SQLite holds while it sorts or materialises large values, which the row limits and `HFS_SOF_SQLQUERY_TIMEOUT_SECS` bound.

These limits apply to SQL Query and SQL View subjects of `$sql-run` and `$sql-export`:

| Variable | Default | Description |
|----------|---------|-------------|
| `HFS_SOF_SQLQUERY_MAX_ROWS` | `100000` | Maximum rows in a SQL Query's own result. Rows beyond it are silently dropped, not an error. |
| `HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD` | `1000000` | MongoDB and S3 only. Maximum rows materialized per dependency (a `depends-on` ViewDefinition or SQL View). A dependency that produces more fails the request with a `422` naming it. A plain `WHERE` filter of the query on a typed column of its single dependency is pushed into the view first (see above), so only the rows it keeps count. Not used on SQLite and PostgreSQL, where nothing is materialized. |
| `HFS_SOF_SQLQUERY_MAX_VDS` | `16` | Maximum nodes in the resolved dependency graph: every ViewDefinition and SQL View reached, not just the direct `depends-on` entries. |
| `HFS_SOF_SQLQUERY_TIMEOUT_SECS` | `30` | Timeout, in seconds, for a SQL Query. On SQLite and PostgreSQL the query runs as one read-only statement and this bounds it (on PostgreSQL as `SET LOCAL statement_timeout`, so `HFS_PG_STATEMENT_TIMEOUT_MS` does not cut it short; with `HFS_SOF_PG_DECORRELATE=true`, a decorrelation fallback retry on an eligible, settled SQL or data error shares the remaining time limit; timeouts, cancellations, and read-only violations are never retried, and an exhausted deadline prevents the retry from running). On MongoDB and S3 it bounds each step — the query's own SQL, each SQL View's, and each leaf ViewDefinition read from storage (via MongoDB `maxTimeMS` and the in-process runner deadline on S3). A query that runs out of it answers `504` with an OperationOutcome code of `timeout`. On MongoDB and S3 a `$sql-export` job bounds the query's own SQL and each SQL View's the same way, but reads each dependency whole without a time limit. |
| `HFS_SOF_MULTITABLE_PREFILTER` | `false` | SQLite and PostgreSQL only, opt-in. Extend selective `search_index` clinical code prefiltering (`code` / `vaccineCode`) to multi-table joins, CTEs, subqueries, `IN (...)` lists, and ViewDefinition `where` `or` disjunctions, raising the candidate cap from `2000` to `20000` (and validating statements before running any probe). Unset or `false`, only the default single-table / view-`where` equality path (cap `2000`) runs. Known limits when enabled: row order without `ORDER BY` may differ; prefiltering depends on `search_index` completeness, so a store written without `SearchParameter` definitions or upgraded with pre-existing non-string codes must be reindexed before enabling it; a row the prefilter excludes is never evaluated, so an expression error that only that row would raise (such as division by zero) does not occur (on the default path, whether it occurs already depends on the plan). |
| `HFS_SOF_PG_DECORRELATE` | `false` | PostgreSQL only, opt-in. When `true`, decorrelates eligible correlated `EXISTS` and scalar aggregate subqueries in full-mode (non-peek, non-export, non-sliced) SQL Query `SELECT` projections into hash-joinable CTEs. A rewrite can raise a data error the original would not; on an eligible, settled SQL or data error HFS logs a warning, rolls back a savepoint, and re-runs the original statement once within the same read-only transaction and remaining timeout (timeouts, cancellations, and read-only violations are never retried, and an exhausted deadline prevents the retry from running), so results are unchanged but that query costs a retry. Without `ORDER BY`, rows can come back in a different order, so a different subset may appear under `HFS_SOF_SQLQUERY_MAX_ROWS`. Requires PostgreSQL's default `NAMEDATALEN = 64` (`max_identifier_length = 63`); servers compiled with a smaller `NAMEDATALEN` are unsupported. Unset or `false`, every SQL Query runs as written, with no rewrite and no savepoint. |
| `HFS_SOF_PG_SCALAR_FOREACH_FUSION` | `false` | PostgreSQL only, opt-in. Fuse statically `0..1` scalar prefixes of ViewDefinition `forEach` and `forEachOrNull` paths (such as `code.coding` on `Condition`) into a single type-guarded `LATERAL jsonb_array_elements(...)` unnest instead of one unnest per segment, removing intermediate set-returning functions and 100× planner row-estimate inflation. Unset or `false`, every ViewDefinition compiles to the default per-segment lateral unnests. |
| `HFS_SOF_PEEK_ENABLED` | `true` | Master switch for `$sql-run` `Prefer: peek` bounded preview mode. When `false`, `Prefer: peek` is ignored everywhere (including `$sql-export`) and omitted from `/metadata`. |
| `HFS_SOF_PEEK_DEFAULT_WAIT_SECS` | `5` | Default wall-clock budget, in seconds, for `$sql-run` `Prefer: peek` when the caller omits `wait=N`. Must be ≥ 1 and ≤ `HFS_SOF_PEEK_MAX_WAIT_SECS`. |
| `HFS_SOF_PEEK_MAX_WAIT_SECS` | `30` | Maximum wall-clock budget, in seconds, for `$sql-run` `Prefer: peek, wait=N`. Larger client `wait` values are clamped to `min(HFS_SOF_PEEK_MAX_WAIT_SECS, HFS_REQUEST_TIMEOUT − 1)`. Must be ≥ 1 and ≤ 3600; the server refuses to start otherwise. |
| `HFS_SOF_PEEK_MAX_RESOURCES` | `50000` | Maximum live resources read per relation during a `$sql-run` peek before stopping with `stop=scan`. |
| `HFS_SOF_PEEK_MAX_PATIENTS` | `1000` | Maximum `patients=K` parameter accepted on `Prefer: peek; patients=K`. |

---

## Reading from Cloud Storage

The `--source` flag (aliased `-s`) accepts URL-based data sources. This is distinct from `--bundle` (`-b`), which accepts local file paths only.

### Supported protocols

| Protocol | Example |
|----------|---------|
| Local (absolute) | `sof-cli -v view.json -s /data/patients.ndjson` |
| Local (relative) | `sof-cli -v view.json -s ./data/patients.json` |
| File URI | `sof-cli -v view.json -s file:///data/patients.json` |
| HTTP/HTTPS | `sof-cli -v view.json -s https://example.com/fhir/bundle.json` |
| Amazon S3 | `sof-cli -v view.json -s s3://my-bucket/fhir-data/patients.ndjson` |
| Google Cloud Storage | `sof-cli -v view.json -s gs://my-bucket/fhir-data/patients.json` |
| Azure Blob Storage | `sof-cli -v view.json -s azure://my-container/fhir-data/patients.ndjson` |

```bash
# S3 example
sof-cli -v patient-view.json \
  -s s3://my-fhir-bucket/exports/patients.ndjson \
  -f parquet -o patients.parquet

# GCS example
sof-cli -v obs-view.json \
  -s gs://my-fhir-bucket/observations.ndjson \
  -f csv -o observations.csv

# Azure example
sof-cli -v view.json \
  -s azure://my-container/data/bundle.json \
  -f json
```
