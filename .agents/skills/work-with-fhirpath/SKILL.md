---
name: work-with-fhirpath
description: Work on FHIRPath parser, evaluator, CLI, HTTP server, expressions, terminology integration, or FHIRPath tests. Use for fhirpath-cli, fhirpath-server, FHIRPATH_* configuration, parser debug output, and expression evaluation behavior.
---

# FHIRPath

Use this when working in `helios-fhirpath`, `helios-fhirpath-support`, the FHIRPath CLI, or the FHIRPath HTTP server.

## CLI Usage

```bash
# Basic expression evaluation
cargo run --bin fhirpath-cli -- -e "Patient.name.family" -r patient.json

# With context expression
cargo run --bin fhirpath-cli -- -c "Patient.name" -e "family" -r patient.json

# With variables
cargo run --bin fhirpath-cli -- -e "value > %threshold" -r observation.json --var threshold=5.0

# Parse debug tree, no resource needed
cargo run --bin fhirpath-cli -- -e "Patient.name.given.first()" --parse-debug-tree

# Read from stdin
cat patient.json | cargo run --bin fhirpath-cli -- -e "Patient.name.family" -r -

# Specify FHIR version
cargo run --bin fhirpath-cli -- --fhir-version R5 -e "Patient.name.family" -r patient.json
```

## HTTP Server

The FHIRPath server is compatible with fhirpath-lab.

```bash
# Start with defaults, port 3000
cargo run --bin fhirpath-server

# Custom configuration
FHIRPATH_SERVER_PORT=8080 FHIRPATH_SERVER_HOST=0.0.0.0 cargo run --bin fhirpath-server
```

| Method | URL | Description |
|---|---|---|
| POST | `/` | Evaluate FHIRPath and auto-detect FHIR version |
| POST | `/r4`, `/r4b`, `/r5`, `/r6` | Version-specific evaluation |
| GET | `/health` | Health check |

## Environment

| Variable | Default | Description |
|---|---|---|
| `FHIRPATH_SERVER_PORT` | `3000` | Server port |
| `FHIRPATH_SERVER_HOST` | `127.0.0.1` | Host to bind. A non-loopback bind logs a startup warning unless `FHIRPATH_SERVER_API_TOKEN` is set |
| `FHIRPATH_ALLOWED_HOSTS` | (empty) | Host names requests may be addressed to (comma-separated, `*` for any); others get 421. More than one `Host` header gets 400, whatever this is set to. Empty: loopback names on a loopback bind, no check on any other bind. Does not stop cross-origin reads while `FHIRPATH_CORS_ORIGINS` is `*` |
| `FHIRPATH_SERVER_API_TOKEN` | none | Shared bearer token (`--api-token`). When set, every `fhirpath-server` route but `/health` and `/metrics` needs `Authorization: Bearer <token>`, else `401` with `WWW-Authenticate: Bearer` and an OperationOutcome; CORS preflights still answered. Unset or empty: every route open. Compared in constant time, never logged (`helios_observability::api_token`) |
| `FHIRPATH_LOG_LEVEL` | `info` | Log level |
| `FHIRPATH_ENABLE_CORS` | `true` | Enable CORS |
| `FHIRPATH_CORS_ORIGINS` | `*` | Allowed origins |
| `FHIRPATH_MAX_BODY_SIZE` | `10485760` | Max request body size in bytes, measured after decompression |
| `FHIRPATH_TERMINOLOGY_SERVER` | none | Terminology server URL |
| `FHIRPATH_TERMINOLOGY_TIMEOUT` | `30` | Terminology request timeout in seconds (`0` disables) |
| `FHIRPATH_TERMINOLOGY_MAX_RESPONSE_BYTES` | `67108864` | Largest terminology response body read, in bytes after decompression; a larger one fails the lookup (`0` disables) |
| `FHIRPATH_TERMINOLOGY_MAX_CALLS` | `1000` | Max remote terminology server calls per evaluation session: each distinct lookup, plus each identical lookup re-sent after a transient failure (timeout, connection error, unreadable response body, 408, 5xx except 501 and except a 503 with `Retry-After`); a rate-limited answer (429, or 503 with `Retry-After`) is held, after the client's own back-off, until the server's retry time (default 1 s, at most 60 s); cache hits do not count (`0` disables) |
| `FHIRPATH_MAX_EVALUATION_STEPS` | `100000000` | Max work of one evaluation, in steps: one per evaluated sub-expression plus one per item of each collection produced; past it the evaluation fails with an error naming this variable (`0` disables). Read by the evaluator itself, so it applies to every FHIRPath caller in the process, not only `fhirpath-server` |
| `FHIRPATH_MAX_EVALUATION_BYTES` | `536870912` (512 MiB) | Max memory one evaluation may hold at once, in estimated bytes: its intermediate results that are alive together (the base and arguments of a call, the collection a function is building, `$total`). An object item is a full copy, so a collection of resources is counted by its size and not by its item count. The input resources and the variables of the context are not counted, and the process uses somewhat more than the estimate. Past it the evaluation fails with an error naming this variable (`0` disables). Read by the evaluator itself, so it applies to every FHIRPath caller in the process |

Two limits are fixed and not configurable: an expression cannot build a string longer than 8 MiB (a string read from the data is passed through whatever its size), and no collection may hold more than 1,000,000 items, whether they come from the data or from the expression. Past either one the evaluation fails with an error naming the limit. The item limit does not bound memory, because an item can be a whole resource; `FHIRPATH_MAX_EVALUATION_BYTES` does.

Two limits are fixed and not configurable: an expression cannot build a string longer than 8 MiB (a string read from the data is passed through whatever its size), and no collection may hold more than 1,000,000 items, whether they come from the data or from the expression. Past either one the evaluation fails with an error naming the limit.

Request bodies with gzip, deflate, br, or zstd `Content-Encoding` are decompressed before parsing. Unsupported encodings return `415`. Responses are compressed when the client sends `Accept-Encoding`.

## Unresolved leading identifiers

- `Resource.`/`DomainResource.` prefixes resolve against any conforming resource; a known type that is not the context type (`Patient.name` on an Observation) stays silently empty (union dispatch relies on it).
- A leading identifier that is neither a known type (in any enabled FHIR version) nor an element of the context is governed by `EvaluationContext::set_unresolved_identifier_policy` (`Ignore` | `Warn` default | `Error`).
- `fhirpath-cli` and `fhirpath-server` set `Error` (exit 1 / 422); the search extractor, validator and compartments stay on `Warn`.
- The search extractor still strips `Resource.`/`DomainResource.` prefixes: that is union-member selection, not an evaluator workaround.

## `resolve()`

- In scope only (`crates/fhirpath/src/resolve_function.rs`): `#id`/bare id against contained resources, relative `Type/id` against top-level resources of the pool (`EvaluationContext::resources`, widened with `set_resolution_scope`).
- An absolute reference (URL or `urn:`) resolves only when it equals a full URL from `set_resolution_full_urls` (index-aligned with the pool: a Bundle entry's `fullUrl`, a fetched resource's URL), or is `<base>/Type/id` under `set_local_base_url`. Anything else, including another server's `…/Patient/123` next to a local `Patient/123`, never picks a local resource: it gets the data-free typed stub `{resourceType}` like any unresolved `Type/id` (#3214).
- `set_resolution_scope` clears the full URLs; `inherit_resolution_scope(parent)` copies pool, full URLs, base URL and record root into a `forEach`-style context.
- `fhirpath-cli`/`fhirpath-server` set neither, so an absolute reference never resolves there.

## Tests

- FHIRPath test cases live under `crates/fhirpath/tests/`.
- Official FHIR test cases come from the `fhir-test-cases` repository.
- Test expressions independently with `fhirpath-cli` before debugging broader server behavior.
