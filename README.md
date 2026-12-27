[![Helios FHIR Server](https://github.com/HeliosSoftware/hfs/blob/main/github-banner.png)](https://heliossoftware.com)

# Helios FHIR Server

The Helios FHIR Server is an implementation of the [HL7® FHIR®](https://hl7.org/fhir) standard, built in Rust for high performance and optimized for clinical analytics workloads. It provides modular components that can be run as standalone command-line tools, integrated as microservices, or embedded directly into your data analytics pipeline.

## Why Helios FHIR Server?

- **🚀 Blazing Fast**: Built in Rust for maximum performance and minimal resource usage
- **📊 Analytics-First**: Optimized for clinical data analytics and research workloads
- **🔧 Modular Design**: Use only what you need - from FHIRPath expressions to full server capabilities
- **🌐 Multi-Version Support**: Work with R4, R4B, R5, and R6 data in the same application
- **🛠️ Developer Friendly**: Excellent error messages, comprehensive documentation, and CLI tools

## What People Build with the Helios FHIR Server

- **Clinical Research Platforms**: Transform FHIR data into research-ready datasets using SQL-on-FHIR
- **Real-time Analytics Dashboards**: Process streaming FHIR data for operational insights
- **Data Quality Tools**: Validate and profile FHIR data using FHIRPath expressions
- **ETL Pipelines**: Extract and transform FHIR data for data warehouses and lakes
- **Healthcare APIs**: Build high-performance FHIR-compliant REST APIs
- **Healthcare Analytics**: Analyze patient cohorts at scale


# Quick Start

The Helios FHIR Server includes several components:

- **`hfs`** — the main FHIR server
- **`hts`** — the FHIR Terminology Server
- **`fhirpath-cli`** and **`fhirpath-server`** — FHIRPath evaluation
- **`sof-cli`** and **`sof-server`** — SQL-on-FHIR transformation
- **[`pysof`](https://pypi.org/project/pysof/)** — Python bindings for SQL-on-FHIR

See [Core Components](#core-components) for details on each.

The server supports SQLite, PostgreSQL, Elasticsearch, and S3 in various configurations — see [Storage Backends](#storage-backends) for setup options.

## Using Release Binaries

Pre-built binaries are available on the [GitHub Releases](https://github.com/HeliosSoftware/hfs/releases) page. Download the appropriate archive for your platform and extract it.

> **Windows users:** Add `.exe` to all binary names (e.g., `hfs.exe`, `fhirpath-cli.exe`, `sof-cli.exe`).

The following are independent examples showing how to run each executable — pick whichever ones apply to your use case:

```bash
# FHIR server (access at http://localhost:8080/metadata)
./hfs

# FHIR Terminology Server (access at http://localhost:8090/metadata)
./hts

# Evaluate a FHIRPath expression
echo '{"resourceType": "Patient", "id": "123"}' | ./fhirpath-cli 'Patient.id'

# Transform FHIR Bundle to CSV using SQL-on-FHIR
./sof-cli --view examples/patient-view.json --bundle examples/patients.json

# Transform NDJSON file to CSV using SQL-on-FHIR
./sof-cli --view examples/patient-view.json --bundle examples/patients.ndjson

# SQL-on-FHIR HTTP server (POST to http://localhost:8080/$sql-run)
./sof-server

# FHIRPath HTTP server (POST expressions to http://localhost:3000/fhirpath)
./fhirpath-server
```

## Using Docker Images

Pre-built multi-arch Docker images (amd64/arm64) are available on GitHub Container Registry.

```bash
# FHIR Server (default: R4, in-memory SQLite, port 8080)
docker run -p 8080:8080 ghcr.io/heliossoftware/hfs:latest

# With persistent SQLite storage
docker run -p 8080:8080 -v hfs-data:/data -e HFS_DATABASE_URL=/data/fhir.db ghcr.io/heliossoftware/hfs:latest

# With PostgreSQL
docker run -p 8080:8080 \
  -e HFS_STORAGE_BACKEND=postgres \
  -e HFS_DATABASE_URL="postgresql://user:pass@host:5432/fhir" \
  ghcr.io/heliossoftware/hfs:latest

# FHIRPath Server (port 3000)
docker run -p 3000:3000 ghcr.io/heliossoftware/fhirpath-server:latest

# SQL-on-FHIR Server (port 8080)
docker run -p 8080:8080 ghcr.io/heliossoftware/sof-server:latest

# FHIR Terminology Server (default: SQLite, port 8090)
docker run -p 8090:8090 ghcr.io/heliossoftware/hts:latest

# HTS with persistent SQLite storage
docker run -p 8090:8090 -v hts-data:/data -e HTS_DATABASE_URL=/data/hts.db ghcr.io/heliossoftware/hts:latest
```

See [Environment Variables](#environment-variables) for all available configuration options.

## Building From Source

### Prerequisites

1. **Install [Rust](https://www.rust-lang.org/tools/install)**
    ```bash
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
    ```

2. **Install [LLD](https://lld.llvm.org/)**

    Linux (Ubuntu/Debian):
    ```bash
    sudo apt install clang lld
    ```

    Windows:

      Download a pre-build binary from [llvm-project's GitHub page](https://github.com/llvm/llvm-project/releases).

    macOS:

      LLD is not required for macOS.


3. **Configure config.toml**

    Create or modify `~/.cargo/config.toml`:
    ```toml
    [target.x86_64-unknown-linux-gnu]
    linker = "clang"
    rustflags = ["-C", "link-arg=-fuse-ld=lld", "-C", "link-arg=-Wl,-zstack-size=8388608"]

    [target.aarch64-apple-darwin]
    linker = "clang"
    rustflags = [
      "-C", "link-arg=-Wl,-dead_strip",
      "-C", "link-arg=-undefined",
      "-C", "link-arg=dynamic_lookup"
    ]

    [target.x86_64-pc-windows-msvc]
    linker = "lld-link.exe"
    rustflags = ["-C", "link-arg=/STACK:8388608"]
    ```

4. **Memory-constrained builds** (optional):

💡 **Tip**: If you run out of memory during compilation on Linux, especially on high CPU core count machines, limit parallel jobs to 4 (or less):
    ```bash
    export CARGO_BUILD_JOBS=4
    ```

### Build and Install

```bash
# Clone the repository
git clone https://github.com/HeliosSoftware/hfs.git
cd hfs

# Build (R4 only by default). Uses workspace default-members and skips the Python bindings crate (pysof).
cargo build --release

# Or build with all FHIR versions
cargo build --release --features R4,R4B,R5,R6

# Build all workspace members (including pysof)
cargo build --workspace --release

```

## Storage Backends

The Helios FHIR Server supports multiple storage backend configurations. Choose a configuration based on your search requirements and deployment scale.

### Available Configurations

| Configuration | Search Capability | Use Case |
|---|---|---|
| **SQLite** (default) | Built-in FTS5 full-text search | Development, testing, small deployments |
| **SQLite + Elasticsearch** | Elasticsearch-powered search with relevance scoring | Production deployments needing robust search |
| **PostgreSQL** | Built-in full-text search (tsvector/tsquery) | Production OLTP deployments |
| **PostgreSQL + Elasticsearch** | Elasticsearch-powered search with PostgreSQL CRUD | Production deployments needing RDBMS + robust search |
| **S3** | Object storage for CRUD, versioning, history, and bulk operations (no search) | Archival, bulk analytics, cost-effective storage |
| **S3 + Elasticsearch** | Elasticsearch-powered search with S3 CRUD | Large-scale storage with full FHIR search |

### Running the Server

```bash
# SQLite (default) — no external dependencies
./hfs

# SQLite + Elasticsearch
HFS_STORAGE_BACKEND=sqlite-elasticsearch \
HFS_ELASTICSEARCH_NODES=http://localhost:9200 \
  ./hfs

# PostgreSQL
HFS_STORAGE_BACKEND=postgres \
HFS_DATABASE_URL="postgresql://user:pass@localhost:5432/fhir" \
  ./hfs

# PostgreSQL + Elasticsearch
HFS_STORAGE_BACKEND=postgres-elasticsearch \
HFS_DATABASE_URL="postgresql://user:pass@localhost:5432/fhir" \
HFS_ELASTICSEARCH_NODES=http://localhost:9200 \
  ./hfs

# S3 (requires AWS credentials via standard provider chain:
# https://docs.aws.amazon.com/sdkref/latest/guide/standardized-credentials.html)
HFS_STORAGE_BACKEND=s3 \
HFS_S3_BUCKET=my-fhir-bucket \
AWS_PROFILE=your-aws-profile \
AWS_REGION=us-east-1 \
  ./hfs

# S3 + Elasticsearch
HFS_STORAGE_BACKEND=s3-elasticsearch \
HFS_S3_BUCKET=my-fhir-bucket \
HFS_ELASTICSEARCH_NODES=http://localhost:9200 \
AWS_PROFILE=your-aws-profile \
AWS_REGION=us-east-1 \
  ./hfs
```

### Environment Variables

**Server**

| Variable | Default | Description |
|---|---|---|
| `HFS_STORAGE_BACKEND` | `sqlite` | Backend mode: `sqlite`, `sqlite-elasticsearch`, `postgres`, `postgres-elasticsearch`, `mongodb`, `mongodb-elasticsearch`, `s3`, or `s3-elasticsearch` |
| `HFS_SERVER_PORT` | `8080` | Server port |
| `HFS_SERVER_HOST` | `127.0.0.1` | Host to bind. With authentication off (`HFS_AUTH_ENABLED`), any other address than loopback is logged as a warning at startup: any peer that can reach the listener can read and write every tenant's resources |
| `HFS_BASE_URL` | `http://localhost:8080` | Public HTTP(S) base used in `Location` headers and Bundle links |
| `HFS_PUBLIC_URL_FROM_REQUEST` | `false` | Build response links and `Location` from the request's address, keeping the `HFS_BASE_URL` path: the `Host` header, or `X-Forwarded-Proto`/`-Host`/`-Port` when the connection comes from a proxy in `HFS_TRUSTED_PROXIES`. The host must be a loopback name, the `HFS_BASE_URL` host or a name in `HFS_ALLOWED_HOSTS`; any other request gets `HFS_BASE_URL` links |
| `HFS_DATABASE_URL` | `fhir.db` | Database URL (SQLite path or PostgreSQL connection string) |
| `HFS_DATA_DIR` | `./data` | Directory containing FHIR data files (search parameters) |
| `HFS_SEARCH_PARAM_CACHE_TTL` | `3600` | Seconds between refreshes of the in-memory SearchParameter registry from storage; a param POSTed to one cluster node becomes visible to others within this interval. `0` disables the refresh. |
| `HFS_DEFAULT_FHIR_VERSION` | `R4` (a build without `R4` uses its only enabled version, and refuses to start without this setting if it enables more than one) | FHIR version (R4, R4B, R5, R6) |
| `HFS_LOG_LEVEL` | `info` | Log level (error, warn, info, debug, trace) |
| `HFS_UI_ENABLED` | `true` | Serve the web UI at `/ui`. Set `false` for headless deployments; `/ui` then returns `404` + OperationOutcome. Has no effect on a binary built without the `ui` feature. |
| `HFS_UI_FRAME_ANCESTORS` | *(unset)* | Origins allowed to show the web UI inside a frame, separated by commas or spaces: `self` and exact origins such as `https://portal.example.org`. Unset, nobody may: every `/ui` response carries `Content-Security-Policy: frame-ancestors 'none'` and `X-Frame-Options: DENY`. A list with an invalid entry (a wildcard, a path) is ignored with a warning. Whatever the list, every `/ui` response also carries `X-Content-Type-Options: nosniff` and `Referrer-Policy: same-origin`. |
| `HFS_DASHBOARD_RECONCILE_SECS` | `30` | Seconds between Home dashboard reconcile passes against storage (CLI `--dashboard-reconcile-interval-secs`). Whole seconds, must be `> 0`; `0` or a non-numeric value is a startup error. A tenant's full recount is additionally spaced to at most every max(interval, 10 × its last recount duration); also how soon a failed background seed is retried. |
| `HFS_DASHBOARD_REFRESH_SECS` | `5` | Seconds between refreshes of a Home dashboard whose figures are moving (approximate, or an import running) (CLI `--dashboard-refresh-secs`). Re-reads in-memory counters only, never storage. Whole seconds, must be `> 0` and `<=` `HFS_DASHBOARD_IDLE_REFRESH_SECS`; otherwise a startup error. |
| `HFS_DASHBOARD_IDLE_REFRESH_SECS` | `10` | Seconds between watch ticks of a Home dashboard whose figures are settled (exact, no import running), so an open tab notices an import starting (CLI `--dashboard-idle-refresh-secs`). Whole seconds, must be `> 0` and `>=` `HFS_DASHBOARD_REFRESH_SECS`; otherwise a startup error. |

Set `HFS_BASE_URL` to the URL clients use, including any reverse-proxy path
prefix, for example `https://fhir.example.com/fhir`. HFS accepts only absolute
`http` or `https` URLs without credentials, query strings, or fragments. It
removes trailing slashes at startup. HFS does not derive this value from
`Host`, `Forwarded`, or `X-Forwarded-*` request headers, unless
`HFS_PUBLIC_URL_FROM_REQUEST` is on.

**Limits & behavior**

| Variable | Default | Description |
|---|---|---|
| `HFS_MAX_BODY_SIZE` | `134217728` | Max request body size (bytes; applies to the decompressed body for compressed requests). The 128 MiB default covers the largest per-patient Synthea Bundle (#1662); a batch or transaction body is parsed whole in memory, so lower it on small hosts. A bundle that size takes minutes to process (the largest, 27,056 entries, took about 2 minutes on a release build with SQLite), and `HFS_REQUEST_TIMEOUT` can answer 408 before it finishes: raise that too when posting large bundles. |
| `HFS_REQUEST_TIMEOUT` | `30` | Request timeout (seconds). A streamed `$sql-run` (ViewDefinition subject) body that is not complete this long after the request started is ended as an aborted chunked transfer, so the limit covers the whole streamed run; use `$sql-export` for results that take longer. The body is also ended when the client takes nothing of it for this long. A client that reads steadily but slowly is ended as well, because the limit is on how long the server waits to hand over the next part of the body: measured on loopback at the default, a reader at 30 kB/s was ended and one at 60 kB/s was not. Raise this value for slow consumers |
| `HFS_DEFAULT_PAGE_SIZE` | `20` | Default search result page size |
| `HFS_MAX_PAGE_SIZE` | `1000` | Maximum search result page size |
| `HFS_EVERYTHING_MAX_UNPAGED` | `10000` | Ceiling on `match` entries for an unpaged `Patient/$everything`; when reached the response is paged and carries a `next` link. |
| `HFS_ENABLE_REQUEST_ID` | `true` | Enable request ID tracking |
| `HFS_ENABLE_VERSIONING` | `true` | Enable ETag versioning |
| `HFS_RETURN_GONE` | `true` | Return `410 Gone` for deleted resources (vs `404`) |
| `HFS_REQUIRE_IF_MATCH` | `false` | Require `If-Match` header for updates |
| `HFS_UPDATE_CREATE` | `true` | Whether a `PUT` may create a resource under the id the client chose (update as create): `true` (every resource type), `false` (none), `only:Patient,Group` (the listed types) or `except:Patient,Group` (every type but those). Where it is off, a `PUT` that finds no current resource to update answers `405 Method Not Allowed`, a deleted resource is not restored by a `PUT`, `/metadata` reports `updateCreate: false` for the type, and `POST` is the way to create it. Applies to `PUT [type]/[id]`, to a conditional `PUT` whose body names an id, and to `PUT` entries of batch and transaction Bundles; `$bulk-submit` loads keep the ids of their source |

Request bodies may be sent compressed (`Content-Encoding: gzip`, `deflate`,
`br`, or `zstd`); unsupported encodings are rejected with `415`. Responses are
compressed when the client sends `Accept-Encoding`.

**CORS**

| Variable | Default | Description |
|---|---|---|
| `HFS_ENABLE_CORS` | `true` | Enable CORS |
| `HFS_CORS_ORIGINS` | `*` | Allowed origins. With authentication off, a write sent by a page on another origin is refused with `403` unless that origin is listed here (`*` lists none). A `$export` kick-off and `$get-ws-binding-token` sent by `GET` count as writes |
| `HFS_CORS_METHODS` | `GET,POST,PUT,PATCH,DELETE,OPTIONS` | Allowed methods |
| `HFS_CORS_HEADERS` | `Content-Type,Authorization,Accept,…` | Allowed headers |

**Multi-tenancy**

| Variable | Default | Description |
|---|---|---|
| `HFS_DEFAULT_TENANT` | `default` | Default tenant ID for requests without an `X-Tenant-ID` header |
| `HFS_TENANT_ROUTING_MODE` | `header_only` | Tenant routing: `header_only`, `url_path`, or `both` |
| `HFS_TENANT_STRICT_VALIDATION` | `false` | Error if URL and header tenant disagree |
| `HFS_TENANT_REQUIRE_PROVISIONED` | `false` | Reject (`404`) a request for a tenant that was not provisioned through the admin API (backends that keep a tenant registry). While this and authentication are both off, a caller chooses its tenant, so per-tenant caps do not bound it: only the shared `HFS_BULK_EXPORT_MAX_CONCURRENT_ANONYMOUS`, `HFS_BULK_SUBMIT_MAX_CONCURRENT_ANONYMOUS` and `HFS_EXPORT_MAX_JOBS_ANONYMOUS` budgets do, and startup logs a warning saying so |
| `HFS_AUTH_TENANT_CLAIM` | `tenant_id` | JWT claim carrying the tenant id when authentication is enabled (see [crates/auth/README.md](crates/auth/README.md#tenant-resolution)) |
| `HFS_AUTH_REQUIRE_TENANT_CLAIM` | `false` | Never serve a token without the tenant claim from the default tenant: a user token is refused `401`; a token whose scopes are all `system/` scopes keeps the cross-tenant admin API and is refused `403` on tenant-scoped routes (see [crates/auth/README.md](crates/auth/README.md#requiring-the-tenant-claim)) |
| `HFS_SEARCH_PARAM_CACHE_MAX_TENANTS` | `1024` | How many per-tenant SearchParameter registries stay cached at once; the oldest insertion is evicted past it and rebuilt on its next access. Every distinct tenant id a request names costs one base-registry clone until the hourly refresh, so set it to at least the number of active tenants, and set `HFS_TENANT_REQUIRE_PROVISIONED=true` so unknown ids never reach the cache |

**Terminology**

| Variable | Default | Description |
|---|---|---|
| `HFS_TERMINOLOGY_SERVER` | *(none)* | HTS base URL for the `:in` and token `:below`/`:above` search modifiers (`:not-in` is not implemented) and FHIRPath terminology functions (`memberOf`, `subsumes`); also the server that `CodeSystem/$lookup`, `$validate-code` and `$subsumes`, `ValueSet/$expand` and `$validate-code`, and `ConceptMap/$translate` are forwarded to, which answer `501` and are not in `/metadata` when it is unset. A redirect from the terminology server is followed only on the same scheme, host and port; any other redirect is not followed and the call fails with its `3xx` status |

**Elasticsearch**

| Variable | Default | Description |
|---|---|---|
| `HFS_ELASTICSEARCH_NODES` | `http://localhost:9200` | Comma-separated ES node URLs |
| `HFS_ELASTICSEARCH_INDEX_PREFIX` | `hfs` | ES index name prefix |
| `HFS_ELASTICSEARCH_USERNAME` | *(none)* | ES basic auth username |
| `HFS_ELASTICSEARCH_PASSWORD` | *(none)* | ES basic auth password |
| `HFS_ELASTICSEARCH_REFRESH_INTERVAL` | `1s` | Index `refresh_interval`, set on creation and reconciled onto existing `{prefix}_*` indices at startup, overwriting hand-set values (`-1` disables periodic refresh). With `wait_for` it is the price of every write |
| `HFS_ELASTICSEARCH_WRITE_REFRESH` | `false` | `refresh` parameter on index/delete writes: `false`, `wait_for`, or `true` |
| `HFS_ELASTICSEARCH_NESTED_OBJECTS_LIMIT` | `50000` | Index `mapping.nested_objects.limit`: max nested objects per document across all nested search-parameter fields. Set on new indices; raised at startup on existing indices below it |
| `HFS_ELASTICSEARCH_REQUEST_TIMEOUT_MS` | `30000` | ES request timeout in milliseconds, including `_bulk`. A `_bulk` request that times out is split in half and resent |
| `HFS_ELASTICSEARCH_BULK_MAX_BYTES` | `10485760` | Byte cap per `_bulk` request body (10 MiB), applied together with the 500-operation cap |
| `HFS_ELASTICSEARCH_BULK_CONCURRENCY` | `4` | `_bulk` requests of one page in flight at once; the page is cut into that many requests (never more than one request per 250 operations); splitting and back-off stay sequential per request |
| `HFS_ELASTICSEARCH_REINDEX_PREPARE_THREADS` | `0` | Extraction threads for `$reindex` pages on the Elasticsearch writer (the composite rebuild): `0` = cores − 1 (1–16), `1` = none beyond the page's own thread (#1250). |
| `HFS_REINDEX_BATCH_BYTES` | `33554432` (32 MiB) | Byte cap on one page of the automatic rebuild (`0` = count only). Honoured by the SQLite source (a page may exceed the cap by one resource) and by the PostgreSQL and MongoDB sources (a page never exceeds the cap unless it holds a single resource); the Elasticsearch and S3 sources page by count only |
| `HFS_REINDEX_PREFETCH` | `true` | Fetch the next `$reindex` page from the primary while the current one is written, for `POST $reindex` and the automatic rebuild alike, wherever the source allows it: standalone SQLite, PostgreSQL and MongoDB, whose page read touches only stored resources that no page write changes; `mongo-es` (id phase); and `sqlite-es`, `postgres-es`, `s3-es`, where search is offloaded so the page read and the Elasticsearch write touch disjoint stores. `false` restores the serial fetch → write loop on every backend (#1250) |
| `HFS_ELASTICSEARCH_REINDEX_REFRESH` | *(unset)* | `refresh` parameter for `$reindex`, deferred-rebuild and index-during-ingest writes: `false`, `wait_for`, or `true`. Unset = no per-request refresh on those bulk writes, whatever `HFS_ELASTICSEARCH_WRITE_REFRESH` says |
| `HFS_REINDEX_BATCH_SIZE` | `1000` | Page size of the automatic deferred rebuild after a bulk import (all backends). `POST $reindex` keeps its own `batchSize`, capped at 10,000 |
| `HFS_REINDEX_STREAMS` | `auto` | Page streams per resource type of the automatic search-index rebuild: each type is split into that many id ranges, fetched and written at once. `auto` is half the cores, at most 8; `1` keeps one serial page loop. Every writer caps it: SQLite runs one stream (one writer), standalone PostgreSQL at most `HFS_POSTGRES_REINDEX_WIDTH`, MongoDB at most 8 (and its pool), Elasticsearch 8. Manual `POST $reindex` runs use `auto` |
| `HFS_POSTGRES_REINDEX_WIDTH` | `auto` | Concurrent write groups of the search-index rebuild on the standalone `postgres` backend. `auto` is a quarter of the connection pool, at most 8 (pools of 32 and more reach 8); an explicit value is capped by the pool. No longer follows `HFS_BULK_SUBMIT_FILE_CONCURRENCY`. Ignored on composites (pg-es), where PostgreSQL is not a rebuild writer |

**PostgreSQL** (used to assemble a connection when `HFS_DATABASE_URL` is not set)

| Variable | Default | Description |
|---|---|---|
| `HFS_PG_HOST` | `localhost` | PostgreSQL host |
| `HFS_PG_PORT` | `5432` | PostgreSQL port |
| `HFS_PG_DBNAME` | `helios` | Database name |
| `HFS_PG_USER` | `helios` | Database user |
| `HFS_PG_PASSWORD` | *(none)* | Database password |
| `HFS_PG_SSL_MODE` | `prefer` | The minimum `sslmode` for every PostgreSQL connection `hfs` opens: `disable`, `allow`, `prefer`, `require`, `verify-ca` or `verify-full`, as in libpq. `?sslmode=` on `HFS_DATABASE_URL` (or `HFS_AUDIT_DATABASE_URL`) is honoured too, and the stronger of the two wins, so this variable can raise a URL's mode but never lower it (a weaker value is logged and ignored). An unknown value refuses to start. `prefer` and `allow` encrypt when the server offers TLS without checking its certificate; `require` always encrypts and checks the certificate chain only when a root certificate is given; `verify-ca` checks the chain; `verify-full` also checks the host name. Startup logs whether the link is encrypted, read from the server (a WARN when `prefer` fell back to cleartext). |
| `HFS_PG_SSL_ROOT_CERT` | *(platform trust store)* | Trusted roots for `verify-ca` / `verify-full` (and `require`): a PEM file, or `system` for the platform store (only with `verify-full`). `?sslrootcert=` on the URL wins. For managed databases (Amazon RDS, Azure) point it at the provider's CA bundle. |
| `HFS_PG_SSL_CERT` | *(none)* | Client certificate (PEM) for `cert` authentication, with `HFS_PG_SSL_KEY`. `?sslcert=` on the URL wins. |
| `HFS_PG_SSL_KEY` | *(none)* | Private key (PEM, not encrypted) of `HFS_PG_SSL_CERT`. `?sslkey=` on the URL wins. On Unix a key file that its group or others can use refuses to start, as in libpq: `0600` or less, or `0640` or less when root owns it (for a key mounted from a Kubernetes secret, set `defaultMode`). |
| `HFS_PG_SSL_CRL` | *(none)* | Certificate revocation lists (one PEM file) for a mode that verifies the server certificate: `verify-ca`, `verify-full`, or `require` with a root certificate. With any other mode it refuses to start. `?sslcrl=` on the URL wins. Every certificate of the chain except the trusted root needs a list from its issuer: a certificate that is revoked or that no list covers, or a list past its next update, fails the connection. The file is read at startup; restart to load a newer one. |
| `HFS_PG_CHANNEL_BINDING` | `prefer` | The minimum SCRAM `channel_binding` for every PostgreSQL connection `hfs` opens: `disable`, `prefer` or `require`, as in libpq. `?channel_binding=` on `HFS_DATABASE_URL` (or `HFS_AUDIT_DATABASE_URL`) is honoured too, and the stronger of the two wins (a weaker value here is logged and ignored). An unknown value refuses to start. `prefer` binds the password exchange to the TLS session when the server offers it; `require` refuses any connection that was not authenticated with SCRAM-SHA-256-PLUS over TLS, so `sslmode=require` resists a man-in-the-middle even without a root certificate. `require` needs a server that authenticates this user with a SCRAM password (`scram-sha-256` in `pg_hba.conf`; `trust`, `cert` and MD5 passwords fail, with an error that says so), a server certificate signed with RSA or ECDSA (not Ed25519), and no connection pooler that authenticates on the server's behalf without channel binding. `require` with `sslmode=disable` refuses to start. Startup logs the mode with the encryption status. |
| `HFS_PG_MAX_CONNECTIONS` | `cores * 4`, 16 to 64 | Connection pool size. Without this variable (or with a value that does not parse) the pool is also limited at startup to half of the server's `max_connections`, shared with the other pools `hfs` opens against the same host and port, such as the `HFS_AUDIT_BACKEND=database` pool: on a stock server (`max_connections = 100`) the two get at most 25 each. A value you set is used as given, with a warning in the log when the pools add up to more than the server's limit. Raise it when PostgreSQL shares the machine with `hfs` and writes wait on the WAL flush; on a database with its own cores a larger pool did not raise throughput (#2216). |
| `HFS_PG_CONNECT_TIMEOUT_SECS` | `5` | How long establishing a connection may take before failing (s), covering DNS, TCP, TLS and authentication. Raise it for a server that is slow to answer a fresh connection. |
| `HFS_PG_STATEMENT_TIMEOUT_MS` | `30000` | Server-side `statement_timeout` applied to every pooled connection. Raise it for migrations or other long-running maintenance work. |
| `HFS_PG_COUNT_BY_TENANT_STATEMENT_TIMEOUT_MS` | `25000` | Statement budget for the cross-tenant resource count behind the Tenants UI, `GET /admin/tenants`, the existence check of `DELETE /admin/tenants/{id}` and the console tenant metrics, applied as `SET LOCAL statement_timeout` in the count's own transaction, so no other statement carries it. It only tightens `HFS_PG_STATEMENT_TIMEOUT_MS`: the count runs under the smaller of the two. Past it PostgreSQL stops the count and the call fails with a timeout error, never a zero count. The REST endpoints answer `504` only when this budget is below `HFS_REQUEST_TIMEOUT`, as the defaults are (25 s against 30 s); at or above it the request timeout answers `408` first, and `hfs` logs a startup warning. Like `statement_timeout` it covers lock waits and execution, not waiting for a pooled connection, so the `504` at defaults assumes the pool checkout and the handler's earlier work take less than the 5 s of headroom; a checkout that waits longer on a saturated pool (`HFS_PG_POOL_WAIT_TIMEOUT_SECS`, default 10 s) still ends in `408`. Must be 1 to 2147483647; an out-of-range value fails startup, and one that does not parse is ignored like the other `HFS_PG_*` settings. The 25 s default is policy, not a large-store measurement. Since schema v49 the count is an index-only scan of `idx_resources_live_tenant` (see [PostgreSQL in the persistence crate README](crates/persistence/README.md#postgresql)). |
| `HFS_PG_PATIENT_EXPORT_INDEX` | `eager` | Controls when `idx_resources_patient_refs_v1` — the GIN index over `hfs_patient_references_v1(data)` on `resources` read only by Patient and Group `$export` — is built and maintained. `eager` (the default) builds it at startup and maintains it on every write, preserving existing behavior (without changing `schema_version`). `deferred` (opt-in) builds it at startup, drops it before a qualifying `$bulk-submit` ingest (`HFS_BULK_SUBMIT_DEFER_INDEXING=true`, taking `ACCESS EXCLUSIVE` on `resources` under `lock_timeout = 2 s` per attempt for up to 3 attempts with 250 ms / 500 ms backoff — queueing `resources` traffic for at most 2 s per attempt behind a long reader before rolling back and keeping the index active — waiting at most 30 s if another process holds the exclusive build/drop lock, and skipping drops for manifests below 5% of tables over 100k rows), and rebuilds it with `CREATE INDEX CONCURRENTLY` when the ingest window closes (non-blocking to concurrent writes; uses `HFS_PG_BULK_INDEX_MAINTENANCE_WORK_MEM`; if that rebuild fails, it is not retried in the background — the row stays recorded and is retried at the end of the next qualifying bulk ingest or on server restart). `on_demand` (opt-in) skips creating the index at startup and builds it with `CREATE INDEX CONCURRENTLY` on the first Patient or Group `$export` (using exponential backoff on repeated failures and coordinating via an advisory lock across processes). While the index is absent or deferred, patient-scoped `$export` returns the same rows through a tenant-scoped JSON predicate fallback, which is slower on large corpora and may require raising `HFS_PG_STATEMENT_TIMEOUT_MS`. All HFS instances sharing a database must use the same mode (an `eager` instance caches readiness at startup and does not re-check the catalog if another instance drops the index). Rollback: default `eager` deployments require no rollback steps because `schema_version` is unchanged and no bookkeeping table is created; if rolling back a `deferred` or `on_demand` deployment to an older binary that predates `search_index_deferred_indexes.scope`, ensure no `patient_export_index` row remains in `search_index_deferred_indexes` first (an older binary's startup heal ignores `scope` and would rebuild any recorded row with a blocking `CREATE INDEX`). Unrecognised values are ignored and the default stays. |
| `HFS_PG_POOL_WAIT_TIMEOUT_SECS` | `10` | How long a request waits for a free pooled connection before failing with 503 |

`HFS_DATABASE_URL` and `HFS_AUDIT_DATABASE_URL` also take libpq's `sslnegotiation` (`postgres`, the default, or `direct` for PostgreSQL 17 and later with `sslmode=require` or stronger) and `ssl_min_protocol_version` / `ssl_max_protocol_version` (`TLSv1` to `TLSv1.3`; TLS 1.2 is the oldest version ever used, so a maximum below it refuses to start). Any other `ssl*` parameter on the URL (`sslpassword`, `sslcrldir`, `sslcompression`, ...) refuses to start instead of being ignored. libpq's default files (`~/.postgresql/root.crt`, `postgresql.crt`, `postgresql.key`, `root.crl`) and `PG*` environment variables (`PGSSLMODE`, `PGSSLROOTCERT`, ...) are not read.

**MongoDB**

| Variable | Default | Description |
|---|---|---|
| `HFS_MONGODB_URL` / `HFS_MONGODB_URI` | *(none)* | MongoDB connection string |
| `HFS_MONGODB_DATABASE` | `helios` | Database name |
| `HFS_MONGODB_MAX_CONNECTIONS` | *(unset: URI `maxPoolSize`, else `10`)* | Connection pool size. Overrides `?maxPoolSize=` in the connection string when set. See [MongoDB pool and timeout precedence](#mongodb-pool-and-timeout-precedence). |
| `HFS_MONGODB_SEARCH_TIMEOUT_MS` | *(unset)* | Soft MongoDB search/count budget (ms), 1–2147483647, shared by admission, planning, pages, totals and inline includes. Unset or blank preserves existing behavior. Checks occur before commands and matching batches, never per ID. Completed search results are returned even if late; unfinished planning, retries and additional batches can still time out. Active commands/cursor reads may overrun; detected expiry returns an error without partial results. New commands receive the remaining maxTimeMS; implicit getMore retains its cursor budget. The HTTP timeout is separate. |
| `HFS_MONGODB_PROBE_TIMEOUT_MS` | `10` | Server execution budget for optional cardinality and ordered-page probes (ms), from 1 through 2147483647. Unset or blank preserves the default. A probe’s own timeout falls back to normal matching; the optional whole-search deadline still applies. |
| `HFS_MONGODB_QUERY_TAGS` | *(unset: off)* | Any value other than empty or `0` sends the call site of every search command as its MongoDB `comment` (`hfs:<file>:<line>`), so the profiler, the slow-query log and `currentOp` name the code that issued it. A comment is not part of the query shape: plans and the plan cache are unchanged. Read once at startup. |
| `HFS_MONGODB_ADAPTIVE_OFFSET_PAGING` | `true` | Samples eligible no-total offsets and caches their execution strategy. `false` disables adaptive offset selection; other search plans are unchanged. |
| `HFS_MONGODB_MISSING_METADATA` | `true` | Records absent search parameters on each resource (`missing_params`) and builds `idx_resources_missing_params` so `:missing=true` can use them. `false` stops recording them (each write removes the field), skips the index build, and answers `:missing=true` from the value indexes instead; results are the same. An existing index is not dropped. |
| `HFS_MONGODB_COMPOSITE_TUPLE_AUTO_CHECK` | `true` | Lets a token+quantity composite search (`code-value-quantity` and the like) of a tenant without a `tuple_code` marker start a background check (one check at a time per instance, one per tenant; none while the post-upgrade block is in force); if every quantity row already carries `tuple_code`, the check marks the tenant and later searches use the faster tuple index without a manual `$reindex`. The search that starts it is not delayed. `false` stops this instance from starting checks; `$reindex` still marks tenants. See [`crates/persistence/mongodb/search-indexes.md`](crates/persistence/mongodb/search-indexes.md#turning-the-tuple-path-on-automatically-background-check). |
| `HFS_MONGODB_COMPOSITE_TUPLE_AUTO_BLOCK_HOURS` | `24` | Hours, counted from its `blocked_at`, that the post-upgrade block (the `composite_tuple_auto_blocked` document HFS writes in `search_layout` when it upgrades a database from search-index generation 5 or lower) stops the background check of `HFS_MONGODB_COMPOSITE_TUPLE_AUTO_CHECK`; the grace covers older instances still running after a rolling deploy. `0` keeps the block until it is deleted; a block inserted by hand without `blocked_at` never expires. Every older instance must be stopped before the grace ends. See [`crates/persistence/mongodb/search-indexes.md`](crates/persistence/mongodb/search-indexes.md#turning-the-tuple-path-on-automatically-background-check). |
| `HFS_MONGODB_CONNECT_TIMEOUT_MS` | *(unset: URI `connectTimeoutMS`, else `5000`)* | TCP handshake timeout (ms). Overrides the URI option when set. |
| `HFS_MONGODB_BROAD_SEARCH_CONCURRENCY` | *(unset: no limit)* | How many potentially broad standard searches run at once per process; others wait for a slot. Reads and narrow searches (`_id`, a reference or uri, a date with `eq`/`ap`, `identifier=system\|code`) bypass this admission limit. A value at or above the pool size is accepted with a startup warning; `0` fails startup. |
| `HFS_MONGODB_COUNT_BY_TENANT_MAX_TIME_MS` | `25000` | Server execution budget (`maxTimeMS`) for the cross-tenant resource count behind the Tenants UI, `GET /admin/tenants`, the existence check of `DELETE /admin/tenants/{id}` and the console tenant metrics. No other query carries it. Past it the server stops the count and the call fails with a timeout error, never a zero count. A caller outside the HTTP request timeout, such as the Tenants UI, sees that error directly and shows its error state instead of counts. The REST endpoints answer `504` only when this budget is below `HFS_REQUEST_TIMEOUT`, as the defaults are (25 s against 30 s). The request timeout starts when the request arrives, before the count, so with a budget at or above it the request timeout answers `408` first; the budget still stops the count on the server a moment later. Keep it below `HFS_REQUEST_TIMEOUT` when raising either. It bounds server execution only, not server selection, waiting for a pooled connection or network time. Must be 1 to 2147483647; anything else fails startup. The 25 s default is policy (five seconds under the default request timeout), not a large-store measurement. The count is a covered scan of the `idx_resources_live_tenant` index, which boot creates; for its build cost on an existing store see [`crates/persistence/mongodb/tenant-count-index.md`](crates/persistence/mongodb/tenant-count-index.md). |
| `HFS_MONGODB_SOF_CURSOR_BATCH_SIZE` | `512` | Documents per cursor batch of a SQL-on-FHIR scan (`1` to `100000`; anything else fails startup). Lower = lower first-row latency on selective views (the first row waits for one full batch); higher = fewer round trips against a remote MongoDB (about 3,500 `getMore` per 1.8M rows at `512`, about 7,000 at `256`). Memory is bounded by this many documents per reply. |
| `HFS_MONGODB_SERVER_SELECTION_TIMEOUT_MS` | *(unset: URI `serverSelectionTimeoutMS`, else `15000`)* | Overrides the URI option when set. How long an operation waits for a usable server before failing (ms). This, not the connect timeout, bounds how quickly an unreachable MongoDB surfaces an error. |
| `HFS_MONGODB_MAX_CONCURRENT_TRANSACTION_BUNDLES` | `4` | How many standard-size transaction Bundles (see `HFS_MONGODB_TRANSACTION_BUNDLE_WEIGHT_ENTRIES`) run at once; the rest wait their turn within the request timeout. Each Bundle is one MongoDB transaction held in WiredTiger's cache until commit, so this bounds cache pressure (see [Sizing the WiredTiger cache for transaction Bundles](crates/persistence/README.md#sizing-the-wiredtiger-cache-for-transaction-bundles)). `0` removes the limit. |
| `HFS_MONGODB_TRANSACTION_BUNDLE_WEIGHT_ENTRIES` | `1000` | The entry count of one standard Bundle. Bundles are admitted while their entries fit in limit × this, each counting at least 1 entry and at most the whole room, so small Bundles share a slot and a large one takes several. `0` counts every Bundle as one slot (the #1776 behaviour). The limit counts standard Bundles of this many entries, not Bundles, so with the default weight many small transaction Bundles can be open at once, each with its own session and transaction, bounded by the entry room and the connection pool rather than by the limit. For a hard cap on concurrent Bundles (for example limit `1` to serialise them), set this to `0`. |
| `HFS_MONGODB_TRANSACTION_BUNDLE_DEFERRED_INDEX_ENTRIES` | `auto` (the admission room, `4000`) | Transaction Bundles with at least this many entries commit their resources and history without their search rows, which are written right after the commit, before the response; other clients may see search lag for those resources. `off` or `0` writes every Bundle's rows inside its transaction. Ignored on mongodb-elasticsearch. See [Deferred search indexing for large MongoDB transaction Bundles](crates/persistence/README.md#deferred-search-indexing-for-large-mongodb-transaction-bundles). |
| `HFS_MONGODB_TRANSACTION_BUNDLE_MAX_PAYLOAD_BYTES` | *(unset: off)* | Refuses a transaction Bundle whose created and updated resources total more than this many bytes (BSON, once per entry; PATCH not counted) before it is admitted, with `500` `too-costly`, so a Bundle too large for the WiredTiger cache fails at once instead of after writing most of its entries. `0` or `off` turns it off. For one Bundle at a time, 20,000,000 per GB of `--wiredTigerCacheSizeGB` up to 5 GB and, above that, the larger of 100,000,000 and 16,000,000 per GB (40,000,000 at 2 GB, 80,000,000 at 4 GB, 100,000,000 at 5 and 6 GB, 128,000,000 at 8 GB; measured at 2, 4, 5, 6, 8 and 12 GB, above 4 GB only with the search rows offloaded, as on `mongodb-elasticsearch`); BSON is about 1.14 x the resources' compact JSON for Synthea data. See [Sizing the WiredTiger cache for transaction Bundles](crates/persistence/README.md#sizing-the-wiredtiger-cache-for-transaction-bundles). |
| `HFS_MONGODB_DEFERRED_INDEX_REPAIR_INTERVAL` | `60` | Seconds between passes of the task that finishes the search rows a large Bundle left unwritten after its commit (crash, cancelled request, failure); it also runs once at startup. A pass takes only Bundles whose ledger is older than the larger of 60 s and the Bundle deadline (`HFS_REQUEST_TIMEOUT` less 2 s). `0` turns the task off. |
| `HFS_MONGODB_INDEX_BUILD` | `background` | When the generation-2 `search_index` indexes and `resources.idx_resources_missing_params` are built: `background` serves immediately and builds after boot, `inline` waits for the build before serving, `off` only warns so an operator can pre-build (see [`crates/persistence/mongodb/search-indexes.md`](crates/persistence/mongodb/search-indexes.md)). |
| `HFS_MONGODB_REINDEX_OVERLAP` | `true` | Overlap search-parameter extraction with `search_index` inserts inside a `$reindex` page; `false` restores the serial writer. |
| `HFS_MONGODB_REINDEX_PREPARE_THREADS` | `0` | Extraction threads for `$reindex` pages: `0` = cores − 1 (1–4), `1` = none beyond the page's own thread. |
| `HFS_MONGODB_REINDEX_PREFETCH` | `true` | Fetch the next id-order `$reindex` page while the current one is written, on standalone MongoDB and on `mongo-es` (#1250); the MongoDB-specific switch under `HFS_REINDEX_PREFETCH`, which covers every backend. |
| `HFS_MONGODB_BULK_INGEST_INDEX_CONCURRENCY` | `4` | `search_index` `insert` commands one `$bulk-submit` batch keeps in flight when it indexes inline (`HFS_BULK_SUBMIT_DEFER_INDEXING=false` on standalone MongoDB). The batch's extraction runs on the rayon pool and its history, index and rollback-log writes overlap. Measured on 71,704 resources: inline ingest 31.4 s on the serial path, 13.3 s at `4`, 21.5 s at `1`, 11.6–12.1 s at `8`; `4` leaves headroom on a shared `mongod`. |

<a id="mongodb-pool-and-timeout-precedence"></a>
**MongoDB pool and timeout precedence.** For the pool size, connect timeout
and server selection timeout, the first source that sets a value wins:

1. an explicitly set `HFS_MONGODB_*` variable (`HFS_MONGODB_MAX_CONNECTIONS`,
   `HFS_MONGODB_CONNECT_TIMEOUT_MS`, `HFS_MONGODB_SERVER_SELECTION_TIMEOUT_MS`);
2. the matching option in the connection string (`maxPoolSize`, `connectTimeoutMS`,
   `serverSelectionTimeoutMS`);
3. the HFS default (pool `10`, connect `5000` ms, server selection `15000` ms).

`appName` and `maxIdleTimeMS` have no variable: the URI value is used, otherwise
the default (`helios-persistence` and 60 s).

- A blank variable is treated as unset, so the URI value (or the default) applies. A value that is set but is not a non-negative integer fails startup with the variable's name and value.
- `waitQueueTimeoutMS` is read from the URI but has no effect: the MongoDB Rust driver has no timeout for waiting on a pooled connection, so that wait is bounded only by server selection and the request timeout. Use the pool metrics below to see it.
- **Behavior change:** earlier versions overwrote these URI options. A URI with `?maxPoolSize=200` now gets a pool of 200 (it used to get 10), and `?maxPoolSize=5` now gets 5.
- At startup HFS logs a warning when the pool leaves fewer than 4 connections beyond the 8 concurrent bulk writers, which is the case with the default pool of 10.
- The pool is exposed on `/metrics` as `mongodb_pool_*` series; see [`crates/rest/docs/console-metrics.md`](crates/rest/docs/console-metrics.md).

**S3**

| Variable | Default | Description |
|---|---|---|
| `HFS_S3_TENANCY` | `prefix-per-tenant` | Where tenants live: `prefix-per-tenant` (one shared bucket, tenant-scoped key prefixes) or `bucket-per-tenant` (a dedicated bucket per mapped tenant; #1598) |
| `HFS_S3_BUCKET` | `hfs` | The shared bucket (prefix-per-tenant only; refused under bucket-per-tenant) |
| `HFS_S3_TENANT_BUCKETS` | *(none)* | Bucket-per-tenant only, required: `tenant=bucket,tenant=bucket,…`. `HFS_DEFAULT_TENANT` must be among them; each tenant needs its own bucket, and the buckets must already exist |
| `HFS_S3_SYSTEM_BUCKET` | *(none)* | Bucket-per-tenant only, optional: the tenant-independent bucket that holds the tenant registry (`/admin/tenants`), `/_user/settings`, web login sessions, the `$bulk-submit` worker index and the `__system__` tenant (AuditEvents). Without it those answer `501`, login sessions stay in process, and `HFS_AUDIT_BACKEND=database` needs `HFS_AUDIT_S3_BUCKET` |
| `HFS_S3_REGION` | *(AWS provider chain)* | AWS region override |
| `HFS_S3_PREFIX` | *(none)* | Optional key prefix prepended to all S3 object keys |
| `HFS_S3_ENDPOINT` | *(AWS)* | S3-compatible endpoint URL (e.g. MinIO `http://localhost:9000`) |
| `HFS_S3_FORCE_PATH_STYLE` | `false` | Path-style addressing (required by MinIO and most S3-compatible providers) |
| `HFS_S3_ALLOW_HTTP` | `true` | Allow insecure `http://` endpoint URLs (only relevant when `HFS_S3_ENDPOINT` is set). Like the other on/off `HFS_S3_*` and `HFS_*_S3_FORCE_PATH_STYLE` settings it accepts `true`/`false`, `1`/`0`, `yes`/`no`, `on`/`off`; any other value fails startup |
| `HFS_S3_VALIDATE_BUCKETS` | `true` | Validate bucket access on startup |
| `HFS_BULK_SUBMIT_S3_INGEST_CONCURRENCY` | `64` | `$bulk-submit` entries one batch writes at once on S3 (when no per-entry error cap is set and no two entries of the batch share an id). Each entry is a few round trips, so throughput scales with it until the store saturates: 71,704 resources against single-node MinIO took 87–91 s at the former default `8` and 36–40 s at `64`. Raise it further against AWS S3, where every round trip costs 20–50 ms. |
| `HFS_S3_KEYSPACE_LAYOUT` | `v1` | `v1` (flat) or `v2` (sharded by id hash, no `history/system/`): the layout **new, empty tenants** get; fixed per tenant by a marker object once chosen (see S3 keyspace layout) |
| `HFS_S3_SCAN_CONCURRENCY` | `32` | The most `GetObject` requests S3 reads may have in flight at once, shared by every request on the S3 store: SQL-on-FHIR scans and by-id reads (`$sql-run`, previews, SQL Query, `$sql-export`), type counts, conditional-create and SearchParameter scans, and `_history`. A whole number of at least 1. Writes (startup seeding, bulk writes) are unaffected |

**S3 keyspace layout (`HFS_S3_KEYSPACE_LAYOUT`).** Each tenant has one layout, `v1` or `v2`, recorded in a marker object `history/_keyspace.json` (`{"layout":2}`). The variable only decides the layout of a tenant that has no marker and no data yet; a tenant that already holds objects without a marker is always `v1`, and a stamped marker always wins, so changing the variable never moves existing data. `v2` stores `resources/{type}/{h2}/{id}/…` and `history/type/{type}/{h2}/…` with `h2 = hex(sha256(id))[0..2]` (256 sub-prefixes) and drops the tenant-wide `history/system/` index (system history is served from `history/type/`), so each write does 3 PUTs instead of 4. The layout of a tenant is immutable: there is no migration, and `purge_tenant_data` keeps the marker. To change it, stop every instance and delete the tenant's prefix by hand. `v2` requires every instance that writes the bucket to run a build that reads the marker and to use the same setting; an older binary ignores the marker and would write `v1` keys into a `v2` tenant, leaving them unreachable. Opt-in: the default is `v1`.

**SQL-on-FHIR async export**

The `$sql-export` operation writes tabular output
asynchronously to an export sink. See the [rest crate README](crates/rest/README.md#sql-on-fhir-async-export)
for the full `HFS_EXPORT_*` table.

| Variable | Default | Description |
|---|---|---|
| `HFS_SOF_ENABLED` | `true` | Master switch for SQL-on-FHIR operations (`$sql-run`, `$sql-export`); requires a `sqlite`/`postgres` backend |
| `HFS_SOF_SQLQUERY_MAX_ROWS` | `100000` | Maximum rows in a SQL Query's own result (`$sql-run`, `$sql-export`); rows beyond it are silently dropped, not an error |
| `HFS_SOF_SQLQUERY_MAX_SOURCE_ROWS_PER_VD` | `1000000` | MongoDB and S3 only: maximum rows materialized per SQL Query dependency (a `depends-on` ViewDefinition or SQL View). There each dependency is materialized before the query's `WHERE` runs; one that produces more fails the request with a `422` naming it (narrow the view with its own `where`, or raise this limit). Not used on SQLite and PostgreSQL, which run the query inside the primary database and materialize nothing |
| `HFS_SOF_SQLQUERY_MAX_VDS` | `16` | Maximum nodes in a SQL Query's resolved dependency graph: every ViewDefinition and SQL View reached, not just the direct `depends-on` entries |
| `HFS_SOF_SQLQUERY_TIMEOUT_SECS` | `30` | Timeout, seconds, for a SQL Query. On SQLite and PostgreSQL the query runs as one read-only statement in the primary database and this bounds it (on PostgreSQL as `SET LOCAL statement_timeout`, so `HFS_PG_STATEMENT_TIMEOUT_MS` does not cut it short; with `HFS_SOF_PG_DECORRELATE=true`, if a decorrelated rewrite fails with an eligible, settled SQL or data error, HFS rolls back a savepoint and retries the original SQL once within the remaining budget; timeouts, cancellations, and read-only violations are never retried, and an exhausted deadline prevents the retry from running). On MongoDB and S3 it bounds each step: the query's own SQL, each SQL View's, and the materialization of each ViewDefinition it depends on; a `$sql-export` job there bounds each statement but not the read of a dependency as a whole. Exceeding it answers `504` with code `timeout` |
| `HFS_SOF_MULTITABLE_PREFILTER` | `false` | SQLite and PostgreSQL only, opt-in: extend selective `search_index` clinical code prefiltering (`code` / `vaccineCode`) to multi-table joins, CTEs, subqueries, `IN (...)` lists, and ViewDefinition `where` `or` disjunctions, raising the candidate cap from `2000` to `20000` (validating SQL before running any probe). Unset or `false`, only the default single-table / view-`where` equality path (cap `2000`) runs. Known limits when enabled: row order without `ORDER BY` may differ; depends on `search_index` completeness so a store written without `SearchParameter` definitions or upgraded with pre-existing non-string codes must be reindexed before enabling it; a row the prefilter excludes is never evaluated, so an expression error that only that row would raise (such as division by zero) does not occur (on the default path, whether it occurs already depends on the plan) |
| `HFS_SOF_PG_DECORRELATE` | `false` | PostgreSQL only, opt-in: when `true`, decorrelate eligible correlated `EXISTS` and scalar aggregate subqueries in full-mode (non-peek, non-export, non-sliced) SQL Query `SELECT` projections into hash-joinable CTEs. A rewrite can raise a data error the original would not; on an eligible, settled SQL or data error HFS logs a warning, rolls back a savepoint, and re-runs the original statement once within the same read-only transaction and remaining timeout (timeouts, cancellations, and read-only violations are never retried, and an exhausted deadline prevents the retry from running), so results are unchanged but that query costs a retry. Without `ORDER BY`, rows can come back in a different order, so a different subset may appear under `HFS_SOF_SQLQUERY_MAX_ROWS`. Requires PostgreSQL's default `NAMEDATALEN = 64` (`max_identifier_length = 63`); servers compiled with a smaller `NAMEDATALEN` are unsupported. Unset or `false`, every SQL Query runs as written, with no rewrite and no savepoint |
| `HFS_SOF_PG_SCALAR_FOREACH_FUSION` | `false` | PostgreSQL only, opt-in: fuse statically `0..1` scalar prefixes of ViewDefinition `forEach` / `forEachOrNull` paths (such as `code.coding` on `Condition`) into a single type-guarded `LATERAL jsonb_array_elements(...)` unnest instead of one unnest per segment, eliminating intermediate set-returning functions and 100× planner cardinality inflation. Unset or `false`, every ViewDefinition compiles to the default per-segment lateral unnests |
| `HFS_SOF_PEEK_ENABLED` | `true` | Master switch for `$sql-run` `Prefer: peek` bounded preview mode |
| `HFS_SOF_PEEK_DEFAULT_WAIT_SECS` | `5` | Default wall-clock budget, seconds, for `$sql-run` `Prefer: peek` (must be ≥ 1 and ≤ `HFS_SOF_PEEK_MAX_WAIT_SECS`) |
| `HFS_SOF_PEEK_MAX_WAIT_SECS` | `30` | Maximum wall-clock budget, seconds, for `$sql-run` `Prefer: peek, wait=N` (must be ≥ 1 and ≤ 3600; clamped below `HFS_REQUEST_TIMEOUT − 1`) |
| `HFS_SOF_PEEK_MAX_RESOURCES` | `50000` | Maximum live resources read per relation during a `$sql-run` peek before `stop=scan` |
| `HFS_SOF_PEEK_MAX_PATIENTS` | `1000` | Maximum `patients=K` value accepted on `Prefer: peek; patients=K` |
| `HFS_EXPORT_SINK` | `fs` | Output sink for finished shards: `fs` (local filesystem) or `s3`. Any other value fails startup; `s3` fails startup on a build without the `s3` feature. Not checked when `HFS_SOF_ENABLED=false` |
| `HFS_EXPORT_DIR` | `./exports` | Root directory for the `fs` export sink |
| `HFS_EXPORT_S3_BUCKET` | *(none)* | S3 bucket for the `s3` sink; required when `HFS_EXPORT_SINK=s3` |
| `HFS_EXPORT_S3_REGION` | *(AWS chain)* | Region override for the `s3` sink; defaults to `us-east-1` when `HFS_EXPORT_S3_ENDPOINT` is set |
| `HFS_EXPORT_S3_ENDPOINT` | *(AWS)* | Custom S3 endpoint URL for the `s3` sink (e.g. MinIO); forces path-style addressing |
| `HFS_EXPORT_S3_FORCE_PATH_STYLE` | `false` | Path-style addressing for the `s3` sink; forced on when `HFS_EXPORT_S3_ENDPOINT` is set |
| `HFS_EXPORT_OUTPUT_TTL` | `86400` | Retention (seconds) for a finished job's output and bookkeeping; the cleanup reaper deletes shards and drops the job afterward |
| `HFS_EXPORT_CLEANUP_INTERVAL` | `300` | Cleanup-reaper scan interval (seconds; clamped to ≥ 1) |

**Authentication & SMART-on-FHIR**

JWT/bearer auth (`HFS_AUTH_*`, e.g. `HFS_AUTH_ENABLED`, `HFS_AUTH_JWKS_URL`, `HFS_AUTH_ISSUER`, `HFS_AUTH_AUDIENCE`) and SMART configuration endpoints (`HFS_SMART_*`) plus `HFS_OUTBOUND_BEARER_TOKEN` are documented in the [helios-auth README](crates/auth/README.md).

**Audit, subscriptions & bulk export**

| Variable | Default | Description |
|---|---|---|
| `HFS_AUDIT_BACKEND` | `none` | [Audit backend](crates/audit/README.md#audit-sinks): `none`, `file`, `database`, or `cloudwatch`. Any other value fails startup rather than leaving audit logging off |
| `HFS_AUDIT_FILE_PATH` | *(none)* | Required when `HFS_AUDIT_BACKEND=file`; NDJSON file path for persisted `AuditEvent` logs. On Unix the file is created `0600` and missing parent directories `0700`; existing ones keep their mode, so a log shipper that reads the file as another user needs the file or directory pre-created with the mode it wants. When an existing file is accessible to group or others, the server logs one warning at startup with the path and the mode and leaves the mode unchanged; run `chmod 600` on a log left by an older version unless another account must read it. |
| `HFS_AUDIT_DATABASE_URL` | *(none)* | Optional dedicated audit database URL/path (SQLite/PostgreSQL/MongoDB families) |
| `HFS_AUDIT_MONGODB_DATABASE` | *(none)* | Optional dedicated MongoDB database name for audit events |
| `HFS_AUDIT_S3_BUCKET` | *(none)* | Optional dedicated S3 bucket for audit events |
| `HFS_AUDIT_S3_PREFIX` | *(none)* | Optional dedicated S3 prefix for audit events |
| `HFS_AUDIT_S3_REGION` | *(none)* | Optional dedicated S3 region for audit events |
| `HFS_AUDIT_S3_VALIDATE_BUCKETS` | *(none)* | Optional dedicated S3 bucket validation toggle for audit events (on/off; any other value fails startup) |
| `HFS_AUDIT_SOURCE_OBSERVER` | `Device/hfs` | Sets `AuditEvent.source.observer` |
| `HFS_AUDIT_EXCLUDE_PATHS` | *(none)* | Comma-separated paths to exclude from audit middleware |
| `HFS_AUDIT_QUEUE_CAPACITY` | `10000` | Audit write-queue capacity |
| `HFS_AUDIT_WRITERS` | 4 × cores (4–64) | Writer tasks draining the audit queue (bounds concurrent audit writes) |
| `HFS_AUDIT_OVERFLOW` | `block` | Full audit queue: `block` the response until queued, or `drop` the event (counted in `audit_events_dropped_total`) |
| `HFS_AUDIT_WRITE_RETRIES` | `5` | Retries of a transient database-sink write before the event is dropped and counted |
| `HFS_AUDIT_CLOUDWATCH_LOG_GROUP` | *(none)* | Required when `HFS_AUDIT_BACKEND=cloudwatch`; CloudWatch Logs log group name |
| `HFS_AUDIT_CLOUDWATCH_LOG_STREAM` | `hfs-audit` | CloudWatch Logs log stream name |
| `HFS_AUDIT_CLOUDWATCH_REGION` | *(AWS chain)* | AWS region override for CloudWatch Logs |
| `HFS_SUBSCRIPTIONS_ENABLED` | `false` | Enable the subscription engine when HFS is built with the `subscriptions` feature. The on/off `HFS_SUBSCRIPTION*` settings accept `true`/`false`, `1`/`0`, `yes`/`no`, `on`/`off`; any other value, like a numeric `HFS_SUBSCRIPTION*`, `HFS_AUDIT_*` or `HFS_COMPOSITE_SYNC_MODE` value that does not parse, fails startup with the variable's name and value |
| `HFS_SUBSCRIPTION_MESSAGING_ENABLED` | `false` | Enable the FHIR Messaging subscription channel |
| `HFS_SUBSCRIPTION_MESSAGE_SOURCE_ENDPOINT` | `HFS_BASE_URL` | Source endpoint URL used in outbound FHIR message headers |
| `HFS_SUBSCRIPTION_ALLOW_PRIVATE_ENDPOINTS` | `false` | Allow rest-hook and FHIR Messaging deliveries to endpoints that are, or resolve to, private or loopback addresses; intended for local development and CI only. Redirects are never followed |
| `HFS_SUBSCRIPTION_MESSAGING_CREDENTIAL_HOSTS` | *(none)* | Comma-separated receivers (`host` or `host:port`) that may be sent the server credential on FHIR Messaging deliveries; unset means no receiver gets it |
| `HFS_SUBSCRIPTION_MESSAGING_BEARER_TOKEN` | *(none)* | Bearer token sent to the listed messaging receivers; unset falls back to `HFS_OUTBOUND_BEARER_TOKEN`, the credential the server's own self-calls use |
| `HFS_SUBSCRIPTION_REHYDRATE` | `true` | Reload stored `Subscription`/`SubscriptionTopic` resources into the engine at startup, so subscriptions keep delivering across a restart |
| `HFS_SUBSCRIPTION_REHYDRATE_HANDSHAKE` | `true` | Re-run the activation handshake for stored `requested` subscriptions during rehydration |
| `HFS_SUBSCRIPTION_EVENT_HISTORY_SIZE` | `100` | Events remembered per subscription for `GET Subscription/{id}/$events` (in memory, lost on restart); `0` disables the history |
| `HFS_SUBSCRIPTION_MAX_AUTHORITY_AGE_SECS` | *(unset: off)* | Turn a Subscription `off` once its writer's authority, recorded on each authenticated write, is older than this many seconds; unset or `0` never does |
| `HFS_SUBSCRIPTION_UNRECORDED_AUTHORITY` | `keep` | With a maximum age set, what happens to a Subscription with no recorded authority: `keep` delivering or `stop` it |
| `HFS_SUBSCRIPTION_WS_MAX_UNBOUND_CONNECTIONS` | `256` | WebSocket connections that may be waiting to send their bind message at once; an upgrade past the limit is refused with `503` and `Retry-After`. One peer address holds at most half of them (at least one), and so does one tenant when authentication is enabled; an upgrade past a share is refused the same way. The peer address follows `HFS_TRUSTED_PROXIES` and `HFS_RATE_LIMIT_IPV6_PREFIX` |
| `HFS_SUBSCRIPTION_WS_BIND_TIMEOUT_MS` | `10000` | How long a WebSocket connection may take to send its bind message (`1008 bind-timeout` past it) |
| `HFS_SUBSCRIPTION_WS_SEND_TIMEOUT_MS` | `30000` | How long a bound WebSocket client may take to accept one frame, whatever its size (`1008 client-too-slow` past it); raise it for large `full-resource` notifications over slow links |
| `HFS_SUBSCRIPTION_WS_DELIVERY_TIMEOUT_MS` | `120000` | How long after it was queued a notification may still be undelivered to a bound WebSocket client (`1008 client-too-slow` past it), however few are waiting; also bounds the send of one frame, so keep it above the send timeout |
| `HFS_SUBSCRIPTION_WS_CLIENT_QUEUE_CAPACITY` | `256` | Notifications a bound WebSocket client may have waiting; a client whose queue overflows is closed (`1008 client-too-slow`) |
| `HFS_SUBSCRIPTION_MAX_SUBSCRIPTIONS_PER_TENANT` | `1000` | Subscriptions one tenant may have registered with the engine at once; a create past the limit is refused with `422` |
| `HFS_BULK_EXPORT_ENABLED` | `true` | Enable the [Bulk Data Export](crates/rest/README.md#bulk-data-export) `$export` operation; when `false`, all `$export` endpoints return `501` |
| `HFS_BULK_EXPORT_OUTPUT_BACKEND` | `local-fs` | Bulk export output store: `local-fs` or `s3`. See the [rest crate README](crates/rest/README.md#bulk-data-export) for the full `HFS_BULK_EXPORT_*` table |
| `HFS_BULK_SUBMIT_ENABLED` | `true` | Enable the [Bulk Data Submit](crates/rest/README.md#bulk-data-submit) `$bulk-submit` operation (HFS as Data Consumer — fetches a provider manifest and ingests it); when `false`, all `$bulk-submit` endpoints return `501`. Available on `sqlite`, `postgres` and `mongodb` (+ `-elasticsearch` composites) |
| `HFS_BULK_SUBMIT_OUTPUT_BACKEND` | `local-fs` | Bulk submit status-artifact store: `local-fs` or `s3`. See the [rest crate README](crates/rest/README.md#bulk-data-submit) for the full `HFS_BULK_SUBMIT_*` table |
| `HFS_BULK_SUBMIT_RECEIPT_MODE` | `all` | PostgreSQL: which per-entry receipts a bulk submit stores (`all` or `errors_only`; parser also accepts `errors-only` and any letter case). `all` (default) stores one for every entry; `errors_only` (opt-in) stores one only for entries that did not succeed (or carry an `OperationOutcome`), so counts stay exact while the status manifest's `output` lists no ingested resources. Refused at startup on an Elasticsearch composite with `HFS_BULK_SUBMIT_DEFER_INDEXING=true` and no automatic reindex hook. See the [rest crate README](crates/rest/README.md#bulk-data-submit) |
| `HFS_BULK_SUBMIT_RECORD_CHANGES` | `true` | Set to `false` to disable PostgreSQL rollback recording. Review [marker creation and mixed-instance restrictions](crates/rest/README.md#bulk-data-submit) before changing this setting. |
| `HFS_BULK_SUBMIT_CHUNKED_PURGE` | `false` | Opt into non-atomic PostgreSQL submission expiry (commits a `purging` status and deletes changes and receipts in up to 10,000-row chunks serialized per chunk with transaction-scoped advisory locks). Use the same setting across all instances, and let the expiry sweep finish all interrupted `purging` rows before disabling it (default sweeps ignore them and default rollback readers cannot detect partial logs). PG14: receipts plan may differ before `ANALYZE`. See the [rest crate README](crates/rest/README.md#bulk-data-submit). |
| `HFS_BULK_SUBMIT_SKIP_NULL_PURGE_UPDATES` | `false` | Skip locking and updating already-blank change rows during PostgreSQL resource erasure. |

The SMTP delivery channel (`HFS_SUBSCRIPTION_SMTP_*`), delivery-retry tuning (`HFS_SUBSCRIPTION_HANDSHAKE_*`), and the remaining startup-rehydration knobs (`HFS_SUBSCRIPTION_REHYDRATE_*`) are documented in the [helios-subscriptions README](crates/subscriptions/README.md).

For detailed backend setup instructions (building from source, Docker commands, and search offloading architecture), see the [persistence crate documentation](crates/persistence/README.md#building--running-storage-backends).

# Architecture Overview

The Helios FHIR Server is organized as a Rust workspace with modular components that can be used independently or together. Each component is designed for high performance and can be embedded directly into your data analytics pipeline.

## Core Components

### 1. [`helios-hfs`](crates/hfs) - Main Server Application
- **Executable:**
  - `hfs` - The main Helios FHIR Server application.

### 2. [`helios-hts`](crates/hts) - FHIR Terminology Server
- **Executable:**
  - `hts` - The Helios Terminology Server (default port 8090)

### 3. [`helios-fhir`](crates/fhir) - FHIR Data Models
Generated from FHIR StructureDefinitions, type-safe Rust representations of all FHIR resources and data types.
- Supports FHIR R4, R4B, R5, and R6 via feature flags
- JSON serialization/deserialization with full FHIR compliance
- Precision decimal handling for clinical accuracy
- Default: R4 (use `--all-features` for all versions)

### 4. [`helios-fhir-gen`](crates/fhir-gen) - Code Generator
Generates the FHIR data models from official HL7 specifications.
- Transforms FHIR StructureDefinitions into Rust types
- Automatically downloads the latest R6 specs from the HL7 build server
- See [Code Generation](#code-generation) section and [helios-fhir-gen README](crates/fhir-gen/README.md) for usage details

### 5. [`helios-fhirpath`](crates/fhirpath) - FHIRPath Expression Engine
Complete implementation of the [FHIRPath 3.0.0-ballot specification](https://hl7.org/fhirpath/2025Jan/).
- **Executables:**
  - `fhirpath-cli` - Evaluate FHIRPath expressions from the command line
  - `fhirpath-server` - HTTP server for FHIRPath evaluation
- Parser built with chumsky for excellent error messages
- Comprehensive function library with version-aware type checking
- Auto-detects FHIR version from input data

### 6. [`helios-sof`](crates/sof) - SQL-on-FHIR Implementation
Transform FHIR resources into tabular data using [ViewDefinitions](http://hl7.org/fhir/uv/sql-on-fhir/index.html).
- **Executables:**
  - `sof-cli` - Command-line tool for batch transformations
  - `sof-server` - HTTP server with `$sql-run` operation
- Supports multiple input formats: JSON, NDJSON, and FHIR Bundles from local/cloud storage
- Supports multiple output formats: CSV, JSON, NDJSON, and Parquet

### 7. [`pysof`](crates/pysof) - Python Bindings
Python bindings for SQL-on-FHIR using PyO3, bringing high-performance FHIR data transformation to Python.

**Key Capabilities:**
- **ViewDefinition Processing**: Transform FHIR resources into tabular formats using ViewDefinitions
- **Multiple Output Formats**: Export to CSV, JSON, NDJSON, and Parquet formats
- **Streaming Support**: Efficiently process large FHIR bundles without loading everything into memory
- **Auto Version Detection**: Automatically detects and handles R4, R4B, R5, and R6 FHIR versions
- **Type-Safe Interface**: Leverages Rust's type safety while providing a Pythonic API
- **High Performance**: Native Rust performance with minimal Python overhead

**Python API Example:**
```python
import pysof

# Transform FHIR bundle to CSV using a ViewDefinition
result = pysof.run_view_definition(
    view_definition=view_def_json,
    bundle=fhir_bundle_json,
    format="csv"
)

# Process individual resources
result = pysof.run_view_definition(
    view_definition=view_def_json,
    resources=[patient1, patient2],
    format="parquet"
)
```

**Distribution:**
- Cross-platform wheel distribution for Linux, Windows, and macOS available on [PyPi](https://pypi.org/project/pysof/)

### 8. [`helios-cds-hooks`](crates/cds-hooks) - CDS Hooks Protocol Types
Rust types and traits for building [CDS Hooks](https://cds-hooks.hl7.org/) clinical decision support services.
- Complete protocol types for discovery, requests, responses, cards, suggestions, and feedback
- Strongly-typed context structs for all 10 hooks in the CDS Hooks Library
- Async `CdsHooksService` trait compatible with any Rust web framework

### 9. [`helios-fhir-macro`](crates/fhir-macro) - Procedural Macros
Helper macros for code generation used by other components.

### 10. [`helios-fhirpath-support`](crates/fhirpath-support) - Shared Utilities
Common types and traits for FHIRPath evaluation.

### 11. [`helios-persistence`](crates/persistence) - Polyglot Persistence Layer
Storage backend abstraction supporting multiple database technologies optimized for different FHIR workloads. Also hosts the [Bulk Data Export](crates/persistence/README.md) job-state stores, worker runtime, and output stores backing the server's `$export` operation (REST endpoints and `HFS_BULK_EXPORT_*` configuration live in [`helios-rest`](crates/rest/README.md#bulk-data-export)).

### 12. [`helios-audit`](crates/audit) - BALP Audit Logging
[IHE BALP](https://profiles.ihe.net/ITI/BALP/)-compliant `AuditEvent` logging for REST, auth, persistence, and lifecycle events. Supports file, database, and AWS CloudWatch Logs sinks. See the [helios-audit README](crates/audit/README.md) for full configuration details.

## Design Principles

- **Version Agnostic**: All components use enum wrappers to seamlessly handle multiple FHIR versions
- **Modular Architecture**: Each component can be used standalone or integrated
- **Type Safety**: Leverages Rust's type system for compile-time correctness
- **Performance**: Built for high-throughput clinical analytics workloads

# Features

## FHIR Version Support
- ✅ **FHIR R4** (4.0.1) - Default
- ✅ **FHIR R4B** (4.3.0)
- ✅ **FHIR R5** (5.0.0)
- ✅ **FHIR R6** (6.0.0-snapshot1)

## FHIRPath Expression Language
- Complete implementation of [FHIRPath 3.0.0-ballot specification](https://hl7.org/fhirpath/2025Jan/)
- 100+ built-in functions across all categories
- HTTP server for integration with FHIRPath Lab
- Command-line tool for testing and development

## SQL-on-FHIR
- ViewDefinition-based transformation to tabular formats
- Multiple input formats: JSON, NDJSON (newline-delimited), and FHIR Bundles
- Multiple output formats: CSV, JSON, NDJSON, Parquet
- Streaming support for large datasets
- HTTP API with `$sql-run` operation
- Cloud storage support: S3, GCS, Azure Blob Storage

## FHIR REST API
- Full CRUD operations
- Search with chained parameters
- History and versioning
- Batch/transaction support
- Asynchronous [Bulk Data Export](crates/rest/README.md#bulk-data-export) (`$export`) at system, Patient, and Group level
- [Administrative operations](crates/rest/README.md#administrative-operations): `$purge` (permanent, irreversible erasure of a resource and its history) and `$reindex` (rebuild the search index), each gated on its own scope
- Optional BALP-compliant `AuditEvent` logging for REST and auth interactions, including the `$export`, `$purge`, and `$reindex` operations

# Development

## Building from Source
```bash
# Build with default features (R4 only)
# Note: pysof (Python bindings) is excluded by workspace default-members
cargo build

# Build with all FHIR versions
cargo build --all-features

# Build specific component
cargo build -p helios-fhirpath

# Build Python bindings (requires Python 3.11)
# Option A: Rust-only build of the crate
cargo build -p pysof

# Option B (recommended): build via maturin into a virtual env
cd crates/pysof
uv venv --python 3.11
uv sync
uv run maturin develop --release
# Build distributable artifacts for pysof
uv run maturin build --release -o dist   # wheels
uv run maturin sdist -o dist             # source distribution
# Build everything except Python bindings (alternative)
cargo build --workspace --exclude pysof
```

## Running Tests

**Docker Required:** PostgreSQL and Elasticsearch integration tests use [testcontainers](https://testcontainers.com/) to spin up real database instances in Docker. Make sure Docker is installed and running to execute the full test suite. To skip these tests (e.g., if Docker is unavailable), add `-- --skip postgres_integration --skip es_integration` to your test command.

```bash
# Run all tests (R4 only by default)
cargo test

# Run tests for all FHIR versions
cargo test --all-features

# Run tests without Docker (skips PostgreSQL and Elasticsearch integration tests)
cargo test --all-features -- --skip postgres_integration --skip es_integration

# Run specific test
cargo test test_name_pattern

# Run with output
cargo test -- --nocapture
```

## Code Generation
To regenerate FHIR models from HL7 specifications:
```bash
# This will download the latest R6 (build) specifications from https://build.fhir.org/
# Note the lack of use of --all-features and the lack of skip-r6-download here.
cargo build -p helios-fhir-gen --features R4,R4B,R5,R6
# This will generate all FHIR code models (r4.rs, r4b.rs, r5, and r6) 
./target/debug/helios-fhir-gen --all
# Format the generated files accordingly
cargo fmt --all
```

## Code Documentation

Published crate documentation is available on [crates.io](https://crates.io/keywords/helios-fhir-server). To generate and view documentation locally:

```bash
cargo doc --no-deps --open
```

# Roadmap

See our [Roadmap](ROADMAP.md) for current development priorities and planned features.

# Contributing

Please see our [Contributing Guidelines](CONTRIBUTING.md) for details.

# License

The Helios FHIR Server is licensed under the [MIT License](LICENSE.md).

# Community

We welcome contributors and feedback at every level — from opening issues to joining design discussions.

- **📋 GitHub Discussions:** [github.com/HeliosSoftware/hfs/discussions](https://github.com/HeliosSoftware/hfs/discussions)
- **🐛 Issues:** [github.com/HeliosSoftware/hfs/issues](https://github.com/HeliosSoftware/hfs/issues)
- **🗓️ Weekly Developer Meeting:** Open to all. We review roadmap progress, discuss design decisions, and plan upcoming work. Details and updates are posted to [this GitHub Discussion](https://github.com/HeliosSoftware/hfs/discussions/40).
- **💬 Slack:** Have a question, an idea, or want to follow along with development? Join the **#hfs** channel on the Helios Software Slack to talk with the HFS team and other users. Release notes are posted there too. [![Join us on Slack](https://img.shields.io/badge/Slack-Join%20%23hfs-4A154B?logo=slack&logoColor=white)](https://heliossoftware.com/slack)
- **💼 LinkedIn Group:** [linkedin.com/groups/8618077](https://www.linkedin.com/groups/8618077/) — Over 2,500 members
- **🌐 Website:** [heliossoftware.com](https://heliossoftware.com)

---

HL7® and FHIR® are registered trademarks of Health Level Seven International.
