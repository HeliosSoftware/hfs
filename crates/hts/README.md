# Helios Terminology Server (HTS)

A FHIR Terminology Server built in Rust, implementing the [HL7 FHIR Terminology Service](http://hl7.org/fhir/terminology-service.html) specification. HTS runs as a standalone binary and can be wired into any of the other Helios Software binaries via a single environment variable:

- [HFS](../hfs/README.md) - `HFS_TERMINOLOGY_SERVER` enables the `:in` and token `:below`/`:above` search modifiers (`:not-in` is not implemented) and FHIRPath `memberOf()`/`subsumes()` ([details](../hfs/README.md#configuration))
- [FHIRPath CLI and Server](../fhirpath/README.md) - `FHIRPATH_TERMINOLOGY_SERVER` powers terminology-aware FHIRPath evaluation ([details](../fhirpath/README.md#terminology-service-integration))
- [SOF CLI and Server](../sof/README.md) - `SOF_TERMINOLOGY_SERVER` enables FHIRPath terminology functions inside ViewDefinitions ([details](../sof/README.md#configuration))

It can also be used standalone as a general-purpose FHIR terminology service, independent of any other Helios Software component.

An open test server will soon be available at https://hts.heliossoftware.com/ for experimentation and evaluation.

HTS supports both SQLite (the zero-config default) and PostgreSQL database backends, with full feature parity between them - see [Storage Backends](#storage-backends) for details.

### Terminology Data

HTS ships the public-domain and permissively-licensed terminologies ("✅ Bundled" in the table below) directly inside every release archive and Docker image, so a fresh install can answer terminology requests with a single import command — no separate downloads, no account registration. Terminologies that require a license or registered account ("🔑") must be obtained and imported by you.

## Features

### Terminology Operations

All six standard [FHIR Terminology Service](http://hl7.org/fhir/terminology-service.html) operations:

| Operation | Spec | Description |
|-----------|------|-------------|
| `$lookup` | [CodeSystem/$lookup](https://hl7.org/fhir/codesystem-operation-lookup.html) | Look up display name and properties for a code |
| `$validate-code` | [CodeSystem/$validate-code](https://hl7.org/fhir/codesystem-operation-validate-code.html) | Validate a code against a CodeSystem or ValueSet |
| `$subsumes` | [CodeSystem/$subsumes](https://hl7.org/fhir/codesystem-operation-subsumes.html) | Test concept hierarchy (subsumes / subsumed-by / equivalent / not-subsumed) via recursive CTE - no runtime graph traversal |
| `$expand` | [ValueSet/$expand](https://hl7.org/fhir/valueset-operation-expand.html) | Expand a ValueSet with lazy evaluation and materialized cache (computed once, cached across requests) |
| `$translate` | [ConceptMap/$translate](https://hl7.org/fhir/conceptmap-operation-translate.html) | Translate a code using a ConceptMap |
| `$closure` | [ConceptMap/$closure](https://hl7.org/fhir/conceptmap-operation-closure.html) | Maintain a client's [closure table](https://hl7.org/fhir/terminology-service.html#closure), kept by the server under a name: initialise it, add concepts one call at a time and get back the subsumption entries each one makes, resynchronise from a version, dispose of it. At most 1000 `concept` parameters per request and at most 50,000 `target` entries in an answer (more of either is 422 `too-costly`); at most 8 answers are built at once (see [`$closure`](#closure-limits)) |

- [CRUD and search](https://hl7.org/fhir/http.html) for CodeSystem, ValueSet, and ConceptMap resources
- [Batch](https://hl7.org/fhir/http.html#transaction) endpoint supporting `$validate-code` and `$translate` in a single request; at most 1000 entries per Bundle and 8 MiB of results (see [Batch Support](#batch-support))
- `$batch-validate-code` on `ValueSet` and on `CodeSystem` (`POST /ValueSet/$batch-validate-code`, `POST /CodeSystem/$batch-validate-code`), as the [HL7 terminology ecosystem IG](https://build.fhir.org/ig/HL7/fhir-tx-ecosystem-ig/) describes it: the parameters given once at the top level (`url`, `lenient-display-validation`, `displayLanguage`, ...) apply to every `validation` entry, an entry's own parameter replaces the shared one, and each entry is answered, in order, with what `$validate-code` of that resource type answers for it: its `Parameters`, or its `OperationOutcome` when the entry cannot be validated, which does not fail the batch. On `CodeSystem`, an entry with no `url` is validated against the code system its `coding` names. Both forms take at most 1000 `validation` entries and 8 MiB of results (see [Batch Support](#batch-support))
- Implicit ValueSet expansion: when a CodeSystem's `valueSet` URL is requested and no explicit ValueSet exists, all codes in that system are returned ([FHIR R5 §4.8.7](https://hl7.org/fhir/codesystem.html#implicit))
- [Value Set Composition Language (VCL)](https://build.fhir.org/ig/FHIR/ig-guidance/vcl.html) expressions as implicit ValueSets (`http://fhir.org/VCL?v1=<expr>`) in `$expand`, `$validate-code` and `$batch-validate-code`; see [Expand a VCL expression](#expand-a-vcl-expression)
- Dual `/metadata` response modes: `CapabilityStatement` (default) and `TerminologyCapabilities`
- Content negotiation (JSON / XML)
- CORS support

### Documentation

| Document | Description |
|----------|-------------|
| [IG Publisher compatibility](docs/ig-publisher-compatibility.md) | `$validate-code` parameter aliases, SNOMED `version=current`, LOINC version labeling — required for HL7 IG Publisher `-tx` validation |
| [Expand paths architecture](docs/expand-paths-architecture.md) | ValueSet `$expand` code paths |

### Terminologies

| Terminology | Authority | Import | License / How to obtain |
|-------------|-----------|--------|--------------------------|
| [HL7 FHIR Core (THO)](https://terminology.hl7.org) | [HL7 International](https://www.hl7.org) | ✅ Bundled | Free - redistribution with attribution |
| [ICD-10-CM](https://www.cdc.gov/nchs/icd/icd-10-cm/index.html) | [U.S. CDC / NCHS](https://www.cdc.gov) | ✅ Bundled | Public domain (US federal government work) |
| [ICD-9-CM](https://www.cms.gov/medicare/coding-billing/icd-10-codes/icd-9-cm-diagnosis-procedure-codes-abbreviated-and-full-code-titles) | [U.S. NCHS / CMS](https://www.cms.gov) | ✅ Bundled | Public domain - retired 2015, legacy data only |
| [UCUM](https://ucum.org) | [Regenstrief Institute](https://www.regenstrief.org) | ✅ Bundled | Free, permissive - also in the THO package |
| [NCI Thesaurus (NCIt)](https://evs.nci.nih.gov) | [U.S. National Cancer Institute](https://www.cancer.gov) | ✅ Bundled | Public domain |
| [MeSH](https://www.nlm.nih.gov/mesh/) | [U.S. National Library of Medicine](https://www.nlm.nih.gov) | ✅ Bundled | Public domain |
| [DICOM](https://www.dicomstandard.org) | [NEMA](https://www.nema.org) | ✅ Bundled | Free, publicly available |
| [HL7 v2 tables](https://terminology.hl7.org) | [HL7 International](https://www.hl7.org) | ✅ Bundled | HL7 FHIR License (free with attribution) - also in the THO package |
| [NUCC Provider Taxonomy](https://www.nucc.org) | [NUCC](https://www.nucc.org) | ✅ Bundled | Free |
| [NDC](https://www.fda.gov/drugs/drug-approvals-and-databases/national-drug-code-directory) | [U.S. FDA](https://www.fda.gov) | ✅ Bundled | Public domain (US federal government work) |
| [HL7 FHIR R4 core](http://hl7.org/fhir/R4/) | [HL7 International](https://www.hl7.org) | ✅ Bundled | HL7 FHIR License (free with attribution) |
| [HL7 FHIR US Core](https://hl7.org/fhir/us/core/) | [HL7 International](https://www.hl7.org) | ✅ Bundled | HL7 FHIR License (free with attribution) |
| [VSAC](https://vsac.nlm.nih.gov) | [U.S. National Library of Medicine](https://www.nlm.nih.gov) | ✅ Bundled | Public domain — individual value sets may require SNOMED/LOINC/CPT licenses for their content |
| [HL7 FHIR International Patient Summary (IPS)](https://hl7.org/fhir/uv/ips/) | [HL7 International](https://www.hl7.org) | ✅ Bundled | HL7 FHIR License (free with attribution) |
| [CDC PHIN VADS](https://phinvads.cdc.gov) | [U.S. CDC](https://www.cdc.gov) | ✅ Bundled | Public domain (US federal government work) |
| [SNOMED CT](https://www.snomed.org) | [SNOMED International](https://www.snomed.org) | 🔑 License required | Free in [~50 member countries](https://www.snomed.org/snomed-ct/get-snomed); paid elsewhere. [Register via MLDS](https://mlds.ihtsdotools.org/) or your [National Release Center](https://www.snomed.org/snomed-ct/get-snomed). US users: [nlm.nih.gov/healthit/snomedct](https://www.nlm.nih.gov/healthit/snomedct/index.html). |
| [LOINC](https://loinc.org) | [Regenstrief Institute](https://www.regenstrief.org) | 🔑 License required | Free - [create a free account at loinc.org](https://loinc.org/download/) to download. |
| [RxNorm](https://www.nlm.nih.gov/research/umls/rxnorm/overview.html) | [U.S. National Library of Medicine](https://www.nlm.nih.gov) | 🔑 License required | Free - [create a free UMLS account at uts.nlm.nih.gov](https://uts.nlm.nih.gov) and accept the [NLM Terms of Service](https://www.nlm.nih.gov/research/umls/rxnorm/docs/termsofservice.html). |
| [HCPCS Level II](https://www.cms.gov/medicare/coding-billing/healthcare-common-procedure-system) | [U.S. CMS](https://www.cms.gov) | 🚧 Not yet | Public domain (US gov). |
| [ICD-11](https://icd.who.int) | [WHO](https://www.who.int) | 🚧 Not yet | Free ([CC BY-ND 3.0 IGO](https://creativecommons.org/licenses/by-nd/3.0/igo/)). |
| [CPT](https://www.ama-assn.org/practice-management/cpt) | [AMA](https://www.ama-assn.org) | 🚧 Not yet | Proprietary - paid AMA license required. [Contact AMA for licensing](https://www.ama-assn.org/practice-management/cpt/cpt-licensing-frequently-asked-questions-faqs). |
| [MedDRA](https://www.meddra.org) | [MSSO](https://www.meddra.org) | 🚧 Not yet | Proprietary - paid MSSO license required. [Contact MedDRA](https://www.meddra.org). |

**Legend:** ✅ Bundled - shipped inside every HTS release archive and Docker image under `terminology-data/`; no registration required. 🔑 License required - freely available, but registration or terms acceptance required; not shipped by HTS. 🚧 Not yet - importer not yet implemented; open an issue.

- `hts import <dir>` imports every bundled file in one command (auto-detects format per file)
- Automatic format detection - no `--format` flag needed for most files
- SQLite and PostgreSQL backends with auto-migration on startup (no manual schema setup)

> **Maintainers:** the checked-in `crates/hts/terminology-data/` directory is refreshed before each release via `crates/hts/scripts/download-bundled-terminologies.sh` (Bash) or `.ps1` (PowerShell). See [RELEASING.md](../../RELEASING.md) for the refresh workflow. End users never need to run the scripts.

## Quick Start

### Using Release Binaries

Pre-built binaries are available on the [GitHub Releases](https://github.com/HeliosSoftware/hfs/releases) page. Download the appropriate archive for your platform and extract it — the archive already contains every bundled terminology under `terminology-data/`.

> **Windows users:** Add `.exe` to the binary name (e.g., `hts.exe`).

```bash
# 1. Import every bundled terminology in one pass (a few minutes)
./hts import ./terminology-data

# 2. Start the server (R4, SQLite, port 8090)
./hts run

# 3. Verify
curl http://localhost:8090/health
curl http://localhost:8090/metadata
```

### Using Docker Images

Pre-built multi-arch Docker images (amd64/arm64) are available on GitHub Container Registry. The `hts` image ships with the bundled terminologies baked in at `/app/terminology-data/`, and `HTS_BOOTSTRAP_DIR` is preset to that path — so the first `docker run` against an empty database auto-imports everything before the server starts listening.

```bash
# First run: auto-imports bundled terminologies into the persistent volume
# (takes a few minutes), then starts the server.
docker run -p 8090:8090 \
  -v hts-data:/data \
  -e HTS_DATABASE_URL=/data/hts.db \
  ghcr.io/heliossoftware/hts:latest

# Subsequent runs: DB is populated, auto-bootstrap is a no-op; server starts
# immediately.
docker run -p 8090:8090 \
  -v hts-data:/data \
  -e HTS_DATABASE_URL=/data/hts.db \
  ghcr.io/heliossoftware/hts:latest

# Disable auto-bootstrap (e.g. to import from a mounted directory yourself):
docker run -p 8090:8090 \
  -v hts-data:/data \
  -e HTS_DATABASE_URL=/data/hts.db \
  -e HTS_BOOTSTRAP_DIR= \
  ghcr.io/heliossoftware/hts:latest
```

A bootstrap file is imported once and skipped while it is unchanged. A resource in it is left out when a resource created through the REST API holds its canonical URL and version (or, for a ConceptMap, its id). The file is then still recorded, together with the resources it left out, and later startups only check whether those REST resources still exist: the file is imported again at the first startup after one of them is deleted. While resources are left out, each startup logs a warning naming the files, and `/metrics` reports `hts_bootstrap_refused_files` and `hts_bootstrap_refused_resources` (both `0` when nothing is left out; absent when `HTS_BOOTSTRAP_DIR` is empty).

See [Environment Variables](#environment-variables) for all available configuration options.

### Building From Source

#### Prerequisites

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

      Download a pre-built binary from [llvm-project's GitHub page](https://github.com/llvm/llvm-project/releases).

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

    **Tip**: If you run out of memory during compilation on Linux, especially on high CPU core count machines, limit parallel jobs to 4 (or less):
    ```bash
    export CARGO_BUILD_JOBS=4
    ```

#### Build and Install

```bash
# Clone the repository
git clone https://github.com/HeliosSoftware/hfs.git
cd hfs

# Build with default features (R4 + SQLite)
cargo build --release -p helios-hts

# Build with all FHIR versions
cargo build --release -p helios-hts --features R4,R4B,R5,R6,sqlite

# Import terminologies of interest
./target/release/hts import ...

# Run from build output
./target/release/hts
```

## Network placement

Unless `HTS_API_TOKEN` is set, HTS authenticates no caller. Any peer that can
reach the listener can read all of its content and change it: CodeSystem,
ValueSet and ConceptMap writes, `POST /import`, the `/ui/hts/import` page, and
the closure tables of `$closure`.
An HFS that uses the server (`HFS_TERMINOLOGY_SERVER`) trusts its answers for
validation, `:in` searches and FHIRPath `memberOf()` / `subsumes()`, so changing
them changes results for every tenant of that HFS.

- The default bind is `127.0.0.1`. The container image binds `0.0.0.0`, so
  publish its port only to a private network, put it behind a proxy that
  authenticates callers, or set `HTS_API_TOKEN`.
- On any address that is not loopback, HTS logs a warning at startup, unless
  `HTS_API_TOKEN` is set.
- `HTS_CORS_ORIGINS` limits which web pages may read answers in a browser. It is
  not access control.

### API token

`HTS_API_TOKEN` (or `--api-token`) sets one shared secret. When it is set, every
request that changes content needs `Authorization: Bearer <token>`:

- `PUT`, `DELETE` and `PATCH` on any path (resource update and delete);
- `POST /CodeSystem`, `POST /ValueSet`, `POST /ConceptMap` (resource create);
- `POST /import`;
- `POST /$closure` and `POST /ConceptMap/$closure`: a closure table is kept by
  the server, and the call can empty or delete it;
- `POST /ui/hts/import`, the web UI's import. The UI passes the caller's
  `Authorization` header on to `POST /import`. A browser does not add the
  header to a form post, so the UI import works only through a proxy or client
  that adds it.

Without it, or with a wrong one, the answer is `401` with
`WWW-Authenticate: Bearer` and an OperationOutcome (issue code `login`).
Everything else stays open, the read operations sent by `POST` included:
`$lookup`, `$validate-code`, `$subsumes`, `$expand`, `$translate`,
`$batch-validate-code` and the `POST /` batch (which runs only read operations). Unset
or empty, every route is open as before. The token is compared in constant time
and never logged; `hts run --help` does not print its value.

## Usage

### `hts import`

Bulk-import terminology data into the HTS database. `<PATH>` can be either a single distribution file or a **directory** — when given a directory, `hts import` iterates its entries, auto-detects each file's format, and imports them all in one pass (one broken file is logged and reported via exit code `2` rather than aborting the rest). The release archive's `terminology-data/` directory is designed for exactly this.

```bash
# One command — imports every bundled terminology that shipped in the release
./hts import ./terminology-data
```

If the target SQLite database does not yet exist, `hts import` creates the file (default: `./data/hts.db`) and applies the schema automatically - no prior `hts run` is required. The same is true for PostgreSQL: pass `--storage-backend postgres` (or set `HTS_STORAGE_BACKEND=postgres`) along with a `postgresql://` connection string and the schema is created on first import.

All 13 import formats (`hl7-npm`, `snomed-rf2`, `loinc`, `icd10-cm`, `icd9-cm`, `rxnorm`, `ucum`, `nci-thesaurus`, `mesh`, `dicom`, `hl7-v2-tables`, `nucc`, `ndc`) work against both the SQLite and PostgreSQL backends.

```bash
# HL7 FHIR NPM package (.tgz from https://terminology.hl7.org/en/downloads.html)
hts import ./hl7.terminology.r4-6.0.0.tgz

# Same import into PostgreSQL
hts import ./hl7.terminology.r4-6.0.0.tgz \
  --storage-backend postgres \
  --database-url "postgresql://user:pass@localhost/hts"

# SNOMED CT RF2 ZIP (requires NRC license)
hts import ./SnomedCT_InternationalRF2_*.zip --format snomed-rf2

# LOINC CSV ZIP (requires free registration at loinc.org)
hts import ./Loinc_*.zip --format loinc

# ICD-10-CM tabular XML (free, from cms.gov)
hts import ./icd10cm_tabular_2025.xml

# ICD-9-CM pipe-delimited text (free, from cms.gov)
hts import ./CMS32_DESC_LONG_DX.txt --format icd9-cm

# RxNorm RRF folder (requires free NLM terms-of-service)
hts import ./RxNorm_full_current/rrf/

# UCUM (free, from github.com/ucum-org/ucum/releases)
hts import ./ucum-essence.xml

# NCI Thesaurus (free, from evs.nci.nih.gov)
hts import ./Thesaurus.txt --format nci-thesaurus

# MeSH (free, from nlm.nih.gov)
hts import ./mesh2025.xml

# DICOM Part 16 code table (free, from dicomstandard.org - export as CSV)
hts import ./dicom-codes.csv --format dicom

# HL7 v2 tables XML (free with attribution)
hts import ./hl7-v2-tables.xml --format hl7-v2-tables

# NUCC Provider Taxonomy (free, from nucc.org)
hts import ./nucc_taxonomy_240.csv

# NDC Directory (free, public domain - from accessdata.fda.gov/cder/ndctext.zip)
hts import ./ndctext.zip

# Dry run - parse without writing to database
hts import ./package.tgz --dry-run --verbose
```

```
Usage: hts import [OPTIONS] <PATH>

Arguments:
  <PATH>  Path to the terminology package file or directory

Options:
      --format <FORMAT>            Terminology format (auto-detected when omitted)
                                   [possible values: hl7-npm, snomed-rf2, loinc, icd10-cm,
                                    icd9-cm, rxnorm, ndc, ucum, nci-thesaurus, mesh, dicom,
                                    hl7-v2-tables, nucc]
      --database-url <URL>         Database URL [env: HTS_DATABASE_URL=] [default: ./data/hts.db]
      --storage-backend <BACKEND>  Storage backend [env: HTS_STORAGE_BACKEND=] [default: sqlite]
      --log-level <LOG_LEVEL>      Log level [env: HTS_LOG_LEVEL=] [default: info]
      --batch-size <N>             Resources per import batch [default: 500]
      --languages <TAGS>           Comma-separated BCP-47 tags restricting imported
                                   translation languages (SNOMED RF2, LOINC); English
                                   is always retained [env: HTS_IMPORT_LANGUAGES=]
                                   [default: all languages]
      --edition <SCTID>            SNOMED CT edition of a snomed-rf2 archive, as the
                                   SCTID of its module (detected when omitted). For a
                                   directory: <FILE>=<SCTID>, separated by commas
      --dry-run                    Parse only - no database writes
      --verbose                    Emit per-batch progress to stderr
  -h, --help                       Print help
```

#### Format Auto-Detection

| Extension / pattern | Detected format |
|---------------------|-----------------|
| `.tgz` / `.tar.gz` | `hl7-npm` |
| `*tabular*.xml` | `icd10-cm` |
| `*ucum*.xml` or `*essence*.xml` | `ucum` |
| `*mesh*.xml` or `desc*.xml` | `mesh` |
| `*thesaurus*.txt` | `nci-thesaurus` |
| `*nucc*.csv` or `*taxonomy*.csv` | `nucc` |
| `.rrf` or directory | `rxnorm` |
| `.zip` containing RF2 files (`concept_full`, `description_full`) | `snomed-rf2` |
| `.zip` containing `LoincTable.csv` | `loinc` |
| `.zip` containing `RXNCONSO.RRF` | `rxnorm` |
| `.zip` containing `*tabular*.xml` | `icd10-cm` |
| `.zip` containing `*thesaurus*.txt` | `nci-thesaurus` |
| `.zip` containing `*ucum*.xml` | `ucum` |
| `.zip` containing `*dicom*.csv` or `*dcm*.csv` | `dicom` |
| `.zip` containing `*nucc*.csv` | `nucc` |
| `product.txt` (exact name) | `ndc` |
| file/path containing `ndctext` | `ndc` |
| `.zip` containing `product.txt` | `ndc` |

`.zip` files that match none of the above patterns require `--format`.

#### Exit Codes

| Code | Meaning |
|------|---------|
| `0` | Success - all resources imported |
| `1` | Fatal error - import aborted |
| `2` | Success with non-fatal errors - some records skipped |

### `hts run`

Start the FHIR Terminology HTTP server. This is the default command when no subcommand is given.

```bash
# Run with default settings (R4, SQLite, port 8090)
hts run

# Equivalent - run is the default
hts

# Specify a different port
hts run --port 9090

# Custom database path
hts run --database-url ./my-terminology.db

# Enable debug logging
hts run --log-level debug

# Use PostgreSQL instead of SQLite
hts run --storage-backend postgres \
  --database-url "postgresql://user:pass@localhost/hts"
```

If `hts import` has not been run first, HTS creates the SQLite file (or `./data/hts.db` by default) and applies the schema automatically on startup. No migrations or init scripts are required. The PostgreSQL backend behaves the same way - the schema is created on first connection if it does not already exist. See [Storage Backends](#storage-backends) for backend details.

On Unix, a SQLite database file HTS creates is owner-only (`0600`), and SQLite gives its `-wal` and `-shm` files the same mode. The same holds when the database is named by a symbolic link whose target does not exist yet, or by a `file:` URI; a URI with `mode=ro` or `mode=rw` creates nothing. An existing database file keeps its mode, so when upgrading an existing deployment run `chmod 600` on the database and its `-wal` and `-shm` files yourself. When one of those files is readable or writable by group or others, HTS logs one warning at startup with the path and the mode, and leaves the mode as it is; if another account reads the file on purpose, ignore the warning.

```
Usage: hts run [OPTIONS]

Options:
      --port <PORT>                Server port [env: HTS_SERVER_PORT=] [default: 8090]
      --host <HOST>                Host to bind [env: HTS_SERVER_HOST=] [default: 127.0.0.1]
      --allowed-hosts <HOSTS>      Host names requests may be addressed to (comma-separated,
                                   or * for any) [env: HTS_ALLOWED_HOSTS=] [default: ]
      --log-level <LOG_LEVEL>      Log level (error, warn, info, debug, trace)
                                   [env: HTS_LOG_LEVEL=] [default: info]
      --database-url <URL>         Database URL [env: HTS_DATABASE_URL=] [default: ./data/hts.db]
      --storage-backend <BACKEND>  Storage backend [env: HTS_STORAGE_BACKEND=] [default: sqlite]
      --enable-cors                Enable CORS [env: HTS_ENABLE_CORS=] [default: true]
      --cors-origins <ORIGINS>     Allowed CORS origins [env: HTS_CORS_ORIGINS=] [default: *]
      --max-body-size <BYTES>      Maximum request body size in bytes [env: HTS_MAX_BODY_SIZE=]
                                   [default: 10485760]
      --batch-slots <N>            Batches (POST / and $batch-validate-code) that may run
                                   at once, from 1 to 256
                                   [env: HTS_BATCH_SLOTS=] [default: 16]
      --expansion-cache-bytes <BYTES>
                                   Bytes of computed expansions kept in memory (PostgreSQL)
                                   [env: HTS_EXPANSION_CACHE_BYTES=] [default: 1073741824]
      --max-expansion-size <N>     Max codes in a ValueSet expansion [env: HTS_MAX_EXPANSION_SIZE=]
                                   [default: 3500]
      --max-compose-rows <N>       Max rows read to evaluate a ValueSet [env: HTS_MAX_COMPOSE_ROWS=]
                                   [default: 3000000]
      --api-token <API_TOKEN>      Shared bearer token for the routes that change content
                                   [env: HTS_API_TOKEN]
  -h, --help                       Print help
```

## Configuration

### Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `HTS_SERVER_PORT` | 8090 | Server port |
| `HTS_SERVER_HOST` | 127.0.0.1 | Host to bind. Any other address than loopback is logged as a warning at startup when `HTS_API_TOKEN` is not set: see [Network placement](#network-placement) |
| `HTS_API_TOKEN` | (none) | Shared bearer token. When set, resource create, update and delete, `POST /import`, `$closure` and `POST /ui/hts/import` need `Authorization: Bearer <token>` and answer `401` without it; reads and read operations stay open. Unset or empty leaves every route open. See [API token](#api-token) |
| `HTS_ALLOWED_HOSTS` | (empty) | Host names requests may be addressed to, comma-separated; `*` turns the check off. A request whose `Host` header names another host is refused with `421`, which stops a web page from reaching a loopback-only server through DNS rebinding. Ports are not compared. A request with more than one `Host` header is refused with `400`, whatever this is set to. Empty: checked only when `HTS_SERVER_HOST` is a loopback address (an IPv4-mapped one such as `::ffff:127.0.0.1` included), and then only `localhost` and loopback addresses are allowed; any other bind is not checked. Loopback names stay allowed when names are listed. Behind a reverse proxy that forwards the public `Host` to a loopback-bound HTS, list the public name here. |
| `HTS_LOG_LEVEL` | info | Log level (error, warn, info, debug, trace) |
| `HTS_DATABASE_URL` | ./data/hts.db | SQLite database file path |
| `HTS_STORAGE_BACKEND` | sqlite | Storage backend (`sqlite` or `postgres`) |
| `HTS_ENABLE_CORS` | true | Enable CORS |
| `HTS_CORS_ORIGINS` | * | Allowed CORS origins. A write (`POST /import`, resource create, update or delete, `$closure`) sent by a page on another origin is refused with `403` unless its origin is listed here explicitly; `*` lists none. Reads and non-browser clients are not affected. |
| `HTS_UI_FRAME_ANCESTORS` | (unset) | Origins allowed to show the HTS web UI inside a frame, separated by commas or spaces: `self` and exact origins such as `https://portal.example.org`. Unset, nobody may: every `/ui/hts` response carries `Content-Security-Policy: frame-ancestors 'none'` and `X-Frame-Options: DENY`. A list with an invalid entry (a wildcard, a path) is ignored with a warning. Whatever the list, every `/ui/hts` response also carries `X-Content-Type-Options: nosniff` and `Referrer-Policy: same-origin`. |
| `HTS_MAX_BODY_SIZE` | 10485760 | Max request body size (bytes; applies to the decompressed body for compressed requests) |
| `HTS_MAX_SEARCH_PAGE_BYTES` | 10485760 | Max size in bytes of the entries on one search page (`GET /CodeSystem`, `/ValueSet`, `/ConceptMap`). A page that would exceed it ends early, with fewer entries than `_count`, and carries a `next` link for the rest. A page always holds at least one entry, so a single resource larger than the limit is still returned, alone. |
| `HTS_BATCH_SLOTS` | 16 | How many batches (`POST /` and `$batch-validate-code` together) may run at once, from 1 to 256. Another one waits up to 5 s and then gets `503`; at most 4 times this number wait, and any beyond that get `503` at once. Each running batch may hold 8 MiB of results. A batch counts until its answer is computed: an answer being sent, also up to 8 MiB, is held on top of those until the client has read it. |
| `HTS_EXPANSION_CACHE_BYTES` | 1073741824 | Bytes of computed ValueSet expansions the PostgreSQL backend keeps in memory, so that another page or filter of the same expansion is not computed again. A code takes about 75 bytes (24 plus its code and display; systems and versions are stored once), so the default of 1 GiB holds about 14 million codes: several whole code systems of the size of SNOMED CT, or 10,000 codes for each of more than 1,400 composes. One expansion may take half of it; a larger one is not kept. Memory is only taken as expansions are computed. Once it is full, a new expansion evicts others at random and their next page is computed again, so lower it on a small host and raise it when many large ValueSets are paged at once. `0` keeps nothing. The SQLite backend ignores it. |
| `HTS_MAX_EXPANSION_SIZE` | 3500 | Maximum codes in a single ValueSet `$expand` response. Requests exceeding this limit return HTTP 422 with issue code `too-costly`. With a text `filter` the limit applies to the codes that it leaves. The answer does not depend on what earlier requests left in a cache. A request that sets `count` is served a page instead: the total is not checked, and a `count` above the limit in force for the request is lowered to it (`expansion.parameter` reports the page size served). On SQLite a page of a text `filter` that matches very many codes may come without `expansion.total`, because the matches were not all read. No code is left out: later pages read further, and `count=0` returns the exact total. Value sets made only of subtrees (every `include` has one filter, `is-a`, `descendent-of`, `<< X` or `< X`) always have the total. A tree (`hierarchical=true`) expansion ignores `count` and is always checked. A tree lists a concept under each of its parents, so it can hold more entries than `expansion.total` reports; the limit applies to the entries of the tree as well as to the total. |
| `HTS_MAX_EXPANSION_SIZE_CEILING` | 100000 | Largest value a request may set the limit to through the `X-TOO-COSTLY-THRESHOLD` header. The header lowers the limit for its own request or raises it up to this ceiling, never beyond. A ceiling below `HTS_MAX_EXPANSION_SIZE` is treated as `HTS_MAX_EXPANSION_SIZE`, with a warning at startup. The built-in web UI offers thresholds up to this value. |
| `HTS_MAX_COMPOSE_ROWS` | 3000000 | Most rows one evaluation of a ValueSet may read across the `include`, `exclude` and `valueSet` clauses of its `compose`, with or without `count`. Past it the request returns HTTP 422 with issue code `too-costly`. See [Request Limits](#request-limits) for what counts. |
| `HTS_BOOTSTRAP_DIR` | (none) | Directory of terminology files synchronized into the database on startup. The Docker image sets this to `/app/terminology-data`. |
| `HTS_BOOTSTRAP_BATCH_SIZE` | 5000 | Concepts per import batch during bootstrap sync. Larger batches amortize per-batch transaction/bookkeeping overhead for big terminologies (SNOMED CT, LOINC) at the cost of peak memory. |
| `HTS_IMPORT_LANGUAGES` | (all) | Comma-separated BCP-47 tags restricting which translation languages are imported from multilingual distributions (SNOMED RF2 descriptions, LOINC linguistic variants), e.g. `de,fr-FR`. Matching is BCP-47-aware and *best-tier*: a specific `es-ES` imports only `es-ES` (not the siblings `es-AR`/`es-MX`), while a bare `es` imports every `es-*`. English is always retained. Also available as `--languages` on `hts import`. Changing it re-triggers bootstrap imports of affected files. |
| `HTS_SNOMED_DEFAULT_EDITION` | 900000000000207008 | SNOMED CT edition, as the SCTID of its module, that answers a request for `http://snomed.info/sct` with no version, `version=current` or a bare release date. The default is the International Edition; `11000274103` is the German edition, for example. See [Editions and releases](#editions-and-releases). |
| `HTS_SNOMED_ARCHIVE_EDITIONS` | (none) | SNOMED CT editions of archives in `HTS_BOOTSTRAP_DIR` whose edition is not detected correctly, as `<file name>=<module SCTID>` separated by commas, e.g. `es_20250930.zip=449081005`. Archives that are not listed are detected. Changing the entry of an archive re-triggers its bootstrap import. A malformed list stops the startup; a file that the directory does not hold is logged as a warning. See [Editions and releases](#editions-and-releases). |

A terminology operation (`$lookup`, `$validate-code`, `$expand`, `$subsumes`,
`$translate`, `$closure`, `$batch-validate-code`) is refused with `400` when a
parameter name or a scalar parameter value is longer than 8192 bytes; a number
counts with every digit it is written with. This limit is fixed. It applies to
POST bodies and query strings, and to the strings and numbers inside a
`valueCoding`, `valueCodeableConcept` or `part`. Inline resources (`valueSet`,
`tx-resource`) are bounded by `HTS_MAX_BODY_SIZE` instead (`tx-resource`
CodeSystems also by count, see
[Code systems sent with a request](#code-systems-sent-with-a-request)), and a VCL implicit
ValueSet `url` has its own limit (see
[Expand a VCL expression](#expand-a-vcl-expression)).

These operations also refuse with `400` a `valueInteger`, `valueBoolean` or
`valueDecimal` that carries an array or an object. A JSON string there is read
as its text, so `"valueInteger": "10"` means the same as `"valueInteger": 10`.

<a id="request-limits"></a>What one request may ask for, and what its answer may hold, is limited too. These limits are fixed. Over one of them the request is refused with `422` and an OperationOutcome with code `too-costly`; nothing is cut silently except where the table says so.

| Limit | Value | Applies to |
|---|---|---|
| Entries of a Bundle | 1000 | `POST /` |
| Size of the answer's entries | 8 MiB | `POST /` and `$batch-validate-code`; the whole request is refused |
| `validation` parameters | 1000 | `$batch-validate-code`, on `ValueSet` and on `CodeSystem` |
| `coding` elements of one CodeableConcept | 100 | every terminology operation except `$translate`, which accepts 20 and answers more with `400`. An entry of a batch over the limit is refused by itself and the other entries are answered |
| `coding` elements of all the CodeableConcepts of one request | 5,000 | `$batch-validate-code`, and the `$validate-code` entries of a Bundle in `POST /`; the whole request is refused before any entry is answered. Entries that carry a `code` or a `coding` do not count |
| `useSupplement` parameters | 32 | every terminology operation. In `$batch-validate-code` those shared by the batch and those of the validation count together, and the refusal says how many came from each |
| `property` parameters | 256 | every terminology operation (`$lookup` and `$expand` use them) |
| `include` and `exclude` entries of an inline ValueSet, its contained ValueSets included | 1000 | `valueSet` and `tx-resource` parameters, VCL expressions |
| `valueSet[]` references of one such entry | 64 | the same |
| Code systems looked up to infer the system of a code | 64 | `ValueSet/$validate-code` with `inferSystem=true` and no `system`, over the value set and the value sets it imports, stored ones included. Code systems the request supplies are not counted |
| Codes of a value set definition that are checked against their code system | 5,000, in 16 code system versions; 10 are reported | `ValueSet/$expand`, `ValueSet/$validate-code`. Not a refusal: the rest is not checked, so an unknown code beyond it is not reported. The codes of a code system are looked up together, in any case when it is not case sensitive; a code that lookup does not find is confirmed on its own (a code system with a grammar, such as UCUM, accepts codes it does not list), and the check ends after 20 such confirmations. A code system with more than 16 reserved code spaces is not checked |
| Listed codes of code systems that reserve code spaces | 20,000 matched against the spaces; 10,000 in a space | `ValueSet/$expand`: `422` `too-costly`. A code system that reserves nothing does not count. See [reserved code spaces](#reserved-code-spaces) |
| `valueset-expansion-parameter` extensions of one compose, and supplements it asks for with `useSupplement` | 64, and 32 | `ValueSet/$expand`, `ValueSet/$validate-code`. Not a refusal: the rest are ignored. The `valueset-supplement` extensions of a value set are all honoured |
| Codes whose designations are read for a text `filter` in a language that is not the code system's own | 10,000, or `HTS_MAX_EXPANSION_SIZE` if that is less | `ValueSet/$expand`. Not a refusal: a larger value set is searched in the code system's own language |
| Imported value sets read to find the supplements they ask for | 16, four levels deep; 32 supplements | `ValueSet/$expand`, `ValueSet/$validate-code`, for a value set that imports others. Not a refusal: a supplement that only an import beyond it asks for is not used |
| Size of the expansion written | 64 MiB | `ValueSet/$expand`, whether it is computed or taken from the expansion a ValueSet carries. Measured as compact JSON |
| Matches | 1000 per request | `ConceptMap/$translate`, after the maps of weaker authority are left out and before the target scope is applied. Pass `url` or `targetSystem` to narrow the request; a target scope does not |
| Mappings read | 50,000 per code | `ConceptMap/$translate`, before the maps of weaker authority are left out. Pass `url` to narrow the request; `targetSystem` does not |
| Content of the matches (`dependsOn`, `product` and so on) | 8 MiB per request | `ConceptMap/$translate` |
| ConceptMap groups read | 10,000 per lookup of the maps | `ConceptMap/$translate` |
| `child` properties | 10,000 | `CodeSystem/$lookup` that names `child`; without a `property` list, or with `*`, the first 10,000 by code are listed |
| Codes gathered to compute an expansion | 3,000,000; on PostgreSQL 100 times `HTS_MAX_EXPANSION_SIZE` if that is more. The `X-TOO-COSTLY-THRESHOLD` header does not raise it | `ValueSet/$expand`, `ValueSet/$validate-code`, also when `count` asks for one page. See [below](#request-work-limits) for what counts |
| Hierarchy terms of one compose | 1024 | the same |
| Concepts read by the terms of one ECL expression | 3,000,000 | the same, on SQLite; also a single `is-a`, `descendent-of`, `is-not-a` or `generalizes` filter that is evaluated as ECL. A concept that several terms read counts for each |
| Repeated `compose.include[].concept[]` designations and extensions | 64 MiB | `ValueSet/$expand` |
| `validation` entries, or codings of a CodeableConcept, times the size of the parameters they all share | 256 MiB | `$batch-validate-code`, `$validate-code` |

<a id="request-work-limits"></a>How the limits from "Codes gathered" on are counted:

- The codes gathered for one ValueSet compose are those of every `include`, `exclude` and `valueSet` entry, the nested ones included. A `valueSet` reference repeated within one compose is expanded once: its codes count when they are gathered, and again for each further clause that uses it. Resolving a reference and reading a large compose count too, as a few hundred codes at most in ordinary use.
- Hierarchy terms are counted over all the filters of one compose.
- The first copy of the designations and extensions of each listed concept does not count, so a compose that gives each code once never reaches that limit.
- With the most `validation` entries a request may have, the parameters they share may take about 268 KB together.

<a id="hierarchy-closure-limit"></a>A code system whose hierarchy has more than 200,000,000 ancestor-descendant pairs (SNOMED CT has about 20 million) gets no precomputed closure, and most hierarchy requests cannot answer without one. Importing it is refused with `422` and stores nothing: the whole bundle is refused and the answer names the code system. Creating or updating a code system with `POST` or `PUT` has a lower limit, 1,000,000 pairs, because its closure is built inside the request; a larger one is refused with `422`, nothing is stored, a previous version stays as it was, and it has to be loaded with `hts import` or `POST /import`. A load in chunks is only measured when it is finalized, once its content is stored: `POST /import?finalize=true` then answers `207` with the code system in `errors`, and `hts import` prints it and exits with `2`. Later finalizes and imports that do not write that code system again succeed; `POST /import?finalize=true` lists it in `closures_still_refused`. The server logs an error for such a code system at every startup and starts anyway; it does not measure the hierarchy again until the code system is written again or an HTS version has a higher limit. At a startup, and when a load is finalized, a code system that was written with `POST` or `PUT` is held to the 1,000,000 of those requests, so one that an earlier HTS version stored without reading the hierarchy in its properties is refused there too (see [Concept Hierarchy](#concept-hierarchy)). Until it is deleted or replaced by a smaller one, every request that needs its closure is refused with `422` and an OperationOutcome with code `too-costly` that names the code system, on both backends: `$expand` and `$validate-code` on `?fhir_vs=isa/<code>` or on ValueSets with an `is-a`, `descendent-of`, `is-not-a`, `generalizes` or `descendent-leaf` filter, and `$subsumes` on SQLite. Requests that walk the stored hierarchy instead still answer: `$subsumes` on PostgreSQL, a ValueSet on SQLite where one of the first three filters is the only one (but not a flat page of an inline `is-a` or `descendent-of`, that is `count` with `excludeNested=true`), `child-of`, ECL and `$closure`. `$lookup` and everything else about the code system work as usual.

At most 16 batches (`POST /` and `$batch-validate-code` together) run at once; `HTS_BATCH_SLOTS` changes the number, up to 256. A request waits up to 5 s for a slot, once its body has arrived and before it is parsed, and is then refused with `503`, a `Retry-After: 5` header and an OperationOutcome with code `throttled`. At most 4 times `HTS_BATCH_SLOTS` requests wait (64 by default); one beyond that gets the same `503` at once.

<a id="closure-limits"></a>**`$closure`** is served at `POST /$closure` (where the specification defines it) and at `POST /ConceptMap/$closure`. Both work on the same closure tables, which are stored in the database and so outlive a restart and are shared by every server on one PostgreSQL database. A request is a `Parameters` resource with the table's `name` (1 to 64 characters, no whitespace) and:

| Also sent | The call |
|-----------|----------|
| nothing | Initialises the table at version `0`, emptying one of that name. `tx-resource` CodeSystems sent with it are kept with the table: their hierarchy answers for their URL on every later call, in place of what the server stores for it |
| `reset` = `true` | The same, and `concept`s sent with it are then added to the emptied table |
| `concept` (one or more `valueCoding`, with `system` and `code`) | Adds the concepts. The answer holds the entries they make with the concepts already in the table. If at least one concept was new the table's version moves on by one; a concept that is already there changes nothing |
| `version` | Resynchronises: every entry added after that version |
| `dispose` = `true` | Deletes the table |

The answer is a `ConceptMap`, returned as the resource itself and not wrapped in `Parameters`. Its `version` is the table's version after the call. Each entry is an `element` (the narrower code) with a `target` (a code that subsumes it), marked `equivalence` = `subsumes` in R4/R4B builds and `relationship` = `source-is-narrower-than-target` in R5/R6 builds; elements and targets are in code order, and `group` is left out when there are no entries. A code the code system does not have is kept in the table and relates to nothing.

Adding to or resynchronising a table that was not initialised (or has been disposed of) is `404`; parameters that do not go together (`concept` with `version`, `dispose` with anything, `tx-resource` after initialisation, a `concept` without `system` and `code`, a `version` past the table's) are `400`. An entry reflects the hierarchy at the time its concepts were added: HTS does not ask a client to initialise a table again after an import changes a code system.

```bash
# Initialise, add two concepts, read everything back
curl -s -X POST 'http://localhost:8090/$closure' -H 'Content-Type: application/fhir+json' \
  -d '{"resourceType":"Parameters","parameter":[{"name":"name","valueString":"my-table"}]}'
curl -s -X POST 'http://localhost:8090/$closure' -H 'Content-Type: application/fhir+json' \
  -d '{"resourceType":"Parameters","parameter":[{"name":"name","valueString":"my-table"},
       {"name":"concept","valueCoding":{"system":"http://snomed.info/sct","code":"22298006"}},
       {"name":"concept","valueCoding":{"system":"http://snomed.info/sct","code":"128599005"}}]}'
curl -s -X POST 'http://localhost:8090/$closure' -H 'Content-Type: application/fhir+json' \
  -d '{"resourceType":"Parameters","parameter":[{"name":"name","valueString":"my-table"},{"name":"version","valueString":"0"}]}'
```

Limits, all fixed: a request may carry at most 1000 `concept` parameters, whose concepts may have at most 250,000 ancestors between them, and an answer may hold at most 50,000 `target` entries over all code systems; a table may hold at most 10,000 concepts and 250,000 entries, and HTS keeps at most 1,000,000 ancestors for the concepts of one table (each concept is stored with the ancestors it had when it was added); the `tx-resource` code systems kept with a table may take at most 5 MiB; and the server keeps at most 1000 tables. Past any of these the request is refused with `422` and an OperationOutcome with code `too-costly`, and changes nothing. Tables are not expired: a client that is done with one disposes of it. The answer is kept as positions among its codes and written once into the response buffer, rather than built as a JSON tree first.

At most 8 answers are built at once, on either backend. A request waits up to 5 s for a slot, before it takes a database connection, and is then refused with `503`, a `Retry-After: 5` header and an OperationOutcome with code `throttled`. A request refused for a malformed body does not take a slot.

Request bodies sent with `Content-Encoding: gzip` (also `deflate`, `br`,
`zstd`) are decompressed transparently; unsupported encodings are rejected
with `415`. Responses are compressed when the client sends `Accept-Encoding`.

### Upgrading a database that predates import ownership

HTS records, for each stored CodeSystem, ValueSet and ConceptMap, whether the
package that supplied it owns its canonical URL. An import that carries no such
claim is refused when it would replace content an owner supplied. A database
created before this was recorded has no rank on its existing rows. On the first
start after the upgrade HTS imports every `.tgz` package in
`HTS_BOOTSTRAP_DIR` again, which ranks what those packages hold.

Content that reached the database another way is not ranked by that step:

- a package or bundle imported with `hts import` or `POST /import`;
- a package that was bootstrapped and has since been removed from
  `HTS_BOOTSTRAP_DIR`.

Until it is ranked, an unattributed import of the same canonical URL can
replace it. On every start, after the bootstrap sync, HTS logs a warning while
such rows remain. The warning gives the number of unranked CodeSystem, ValueSet
and ConceptMap rows and up to 20 of their canonical URLs. To clear it, import
the package or bundle that supplied the content again, for example
`hts import ./package.tgz`.

## Storage Backends

### SQLite (Default)

HTS uses SQLite with a 9-table normalized schema. The schema is applied automatically at startup using `CREATE TABLE IF NOT EXISTS`, so no separate migration step is needed.

```bash
# Default: file-based
hts run --database-url ./data/hts.db

# In-memory (useful for testing; data is lost on shutdown)
hts run --database-url :memory:
```

#### Schema

```
code_systems          - canonical CodeSystem metadata
concepts              - individual codes with display and definition
concept_hierarchy     - direct parent→child links, one row per stated edge
concept_closure       - every (ancestor, descendant) pair, each concept with itself
concept_properties    - arbitrary FHIR properties per concept
concept_designations  - alternate names and translations per concept
value_sets            - canonical ValueSet metadata and compose rules
value_set_expansions  - materialized expansion cache (populated on first $expand)
concept_maps          - ConceptMap metadata
concept_map_mappings  - source→target code mappings with equivalence
```

The `value_set_expansions` table acts as a write-through cache: the first `$expand` call for a given ValueSet computes and stores the expansion; subsequent calls read from the cache directly. The cache is invalidated automatically when a CodeSystem or ValueSet is updated via PUT or DELETE.

#### Indexing and caching

Per-concept reads on the hot operation paths (`$lookup`, `$validate-code`, `$expand`) are served by dedicated indexes rather than table scans. Concept resolution uses the `UNIQUE(system_id, code)` index on `concepts` (so a separate explicit index on the same columns would be redundant), while properties and designations are keyed by `concept_id` — `concept_properties(concept_id, …)` and `concept_designations(concept_id)`. The transitive `concept_closure` table makes `$subsumes` and `is-a` filters O(1) index seeks instead of recursive traversals.

On top of the SQL layer, the SQLite backend keeps small bounded in-memory caches of assembled `$lookup` / `$validate-code` responses and per-concept status flags, keyed on the full request. When a cache reaches its bound it evicts an existing entry (random replacement) and admits the new one, so a working set larger than the bound — e.g. diverse-code `$lookup` traffic against a 600 K-concept SNOMED system — keeps hot codes cached rather than freezing the cache at capacity and locking out every later code. Reads take a shared lock and never block each other; recency is deliberately not tracked, since bumping it on every read would require an exclusive lock and serialize lookups. Caches are flushed when the underlying data changes (import, PUT, DELETE). The assembled `$lookup` answers are also bounded in bytes (64 MiB).

The PostgreSQL backend keeps the same kind of caches for `$lookup`, `$translate`, `$subsumes` and the first descendants of a `?fhir_vs=isa/` root, 64 MiB each, and one of computed expansions, 1 GiB (`HTS_EXPANSION_CACHE_BYTES`). All evict when full. An expansion is kept whatever `HTS_MAX_EXPANSION_SIZE` says, so paging through a large system with `count` computes it once, unless it takes more than half of that cache (about 7 million codes by default): then each page computes it again, or reads it from `value_set_expansions` when the ValueSet is stored. Requests that miss for the same expansion at the same time share one computation. The order of the codes is the same whether a page is computed, kept in memory or read from `value_set_expansions`, which stores the place of each code, so following the pages gives every code once.

These in-memory caches belong to one server process, on both backends, and only a write that this process handles flushes them. Nothing tells a running server that its database was changed by `hts import` or by another replica, and the entries do not expire, so it may keep answering from the old content. After such a change, restart every other server that uses the database.

### PostgreSQL

HTS fully supports PostgreSQL as an alternative backend, with feature parity with SQLite across all terminology operations, CRUD, search, and import formats. The schema mirrors the SQLite layout and is applied automatically on first connection, so no manual migration step is required.

Build with the `postgres` feature, then select the backend with `--storage-backend postgres` (or `HTS_STORAGE_BACKEND=postgres`) and a `postgresql://` connection string:

```bash
# Build with PostgreSQL support
cargo build --release -p helios-hts --features postgres

# Run against PostgreSQL
hts run --storage-backend postgres \
  --database-url "postgresql://user:pass@localhost/hts"
```

The connection URL takes libpq's TLS parameters: `sslmode` (`disable`, `allow`, `prefer` (the default), `require`, `verify-ca`, `verify-full`), `sslrootcert` (a PEM file of trusted roots, or `system` with `verify-full`; the platform trust store when unset), and `sslcert` / `sslkey` for a client certificate. `prefer` encrypts when the server offers TLS without checking its certificate; use `verify-full` with the database's CA to check both chain and host name. Startup logs whether the link is encrypted.

The URL also takes libpq's `channel_binding` (`disable`, `prefer` (the default), `require`). `prefer` binds the SCRAM password exchange to the TLS session when the server offers it. `require` refuses a connection that was not authenticated with SCRAM-SHA-256-PLUS over TLS, so `sslmode=require&channel_binding=require` resists a man-in-the-middle without a CA file; it needs a server that authenticates the user with a SCRAM password (not `trust`, `cert` or an MD5 password). An unknown value, or `channel_binding=require` with `sslmode=disable`, refuses to start.

The other libpq TLS parameters of the URL are `sslcrl` (one PEM file of certificate revocation lists, read at startup; it needs a mode that verifies the server certificate, and every certificate of the chain except the trusted root needs a current list from its issuer), `sslnegotiation` (`postgres` (the default), or `direct` for PostgreSQL 17 and later with `sslmode=require` or stronger), and `ssl_min_protocol_version` / `ssl_max_protocol_version` (`TLSv1` to `TLSv1.3`; TLS 1.2 is the oldest version ever used). Any other `ssl*` parameter (`sslpassword`, `sslcrldir`, ...) refuses to start, and so does, on Unix, an `sslkey` file that its group or others can use (`0600` or less, or `0640` or less when root owns it). libpq's `~/.postgresql/*` default files and `PG*` environment variables (`PGSSLMODE`, ...) are not read.

```bash
hts run --storage-backend postgres \
  --database-url "postgresql://user:pass@db.example.com/hts?sslmode=verify-full&sslrootcert=/etc/hts/db-ca.pem"
```

Terminology statements run with a 30 s `statement_timeout`, the same as the HTTP request timeout, so a statement is stopped once its request has timed out. An `options=-c statement_timeout=...` parameter in the URL takes precedence; other `options` are kept. The timeout is for requests: startup migration, the bootstrap import and `hts import` run without it. A `regex` filter value longer than 1,024 bytes is refused with 400. `regex` filters are matched by the server with the Rust `regex` crate on both backends, in time linear in the pattern and the data; a pattern that uses backreferences or lookaround is refused with 400. The cost of one match is bounded on both backends (#3779). A pattern whose compiled program is larger than 1 MiB (1,048,576 bytes; the `regex` crate allows 10 MiB by default) is refused with 400 (`vs-invalid`), like a pattern that does not parse. Patterns over codes and displays are far below this. A Unicode class such as `\w` or `\p{L}` compiles to tens of kilobytes, so a long counted repetition of one (`\w{100}`) is refused; write an ASCII class (`[A-Za-z0-9_]{100}`) instead. A `regex` filter is matched only against values of at most 4,096 bytes. When it meets a longer code, display or property value, the request fails with 422 (`too-costly`); the concept is not silently left out of the expansion. The matching runs on a blocking thread, not on an async worker, and stops when its request times out or is dropped: the matching loop looks for that before every row, so abandoned work ends within about one match. A request is answered `408` at the 30 s request timeout whatever its `regex` filters.

The PostgreSQL pool holds 32 connections. A ValueSet expansion that no cache answers (`$expand`, and `ValueSet/$validate-code` when it has to compute the expansion) runs in one of 8 slots, so that slow expansions cannot occupy the whole pool and `$lookup`, `$validate-code` and reads keep being answered. An expansion waits up to 5 s for a slot without holding a connection, and is then refused with `503`, a `Retry-After: 5` header and an OperationOutcome with code `throttled`.

## API Endpoints

### Terminology Operations

| Operation | Method | URL |
|-----------|--------|-----|
| $lookup (type) | GET/POST | `/CodeSystem/$lookup` |
| $lookup (instance) | GET/POST | `/CodeSystem/{id}/$lookup` |
| $validate-code (CodeSystem) | GET/POST | `/CodeSystem/$validate-code` |
| $subsumes | GET/POST | `/CodeSystem/$subsumes` |
| $expand (type) | GET/POST | `/ValueSet/$expand` |
| $expand (instance) | GET/POST | `/ValueSet/{id}/$expand` |
| $validate-code (ValueSet, type) | GET/POST | `/ValueSet/$validate-code` |
| $validate-code (ValueSet, instance) | GET/POST | `/ValueSet/{id}/$validate-code` |
| $translate (type) | GET/POST | `/ConceptMap/$translate` |
| $translate (instance) | GET/POST | `/ConceptMap/{id}/$translate` |
| $closure | POST | `/$closure`, `/ConceptMap/$closure` |

### Modifier extensions and implicit rules

A `modifierExtension` changes the meaning of the element that carries it, and
`implicitRules` may change the meaning of anything in a resource. HTS
understands no modifier extension, and one set of implicit rules:
`https://hl7.org/fhir/implicit-rules/omitted-mandatory-interversion-code`.
A CodeSystem, ValueSet, ConceptMap or request `Parameters` that carries
anything else of either kind is not used by an operation: the operation that
names it is refused, and an operation that would have picked it on its own
leaves it out. The cases this does not cover yet are listed at the end of
this section.

The operation is refused with **422 Unprocessable Entity** and an
`OperationOutcome` whose issue has code `business-rule`, the path of the
element in `expression` and `location` (`ValueSet.compose.include[0].filter[0]`,
`CodeSystem.implicitRules`, `Parameters.parameter[2]`), the URL of the
extension or of the rules in `details.text`, and a message id such as
`VALUESET_MODIFIER_EXTENSION_UNKNOWN` or `CODESYSTEM_IMPLICIT_RULES_UNKNOWN`.
A modifier extension in a ValueSet also carries the `vs-invalid` tx-issue-type.
The first finding is reported: `implicitRules` before modifier extensions,
then in document order.

What counts as use:

- The request's `Parameters` resource: its `implicitRules`, and a
  `modifierExtension` on any parameter or part, whether or not the operation
  defines that parameter.
- A resource in a parameter other than `tx-resource` (`valueSet`,
  `codeSystem`, …): always.
- A `tx-resource`, or a stored resource, whose canonical URL the request
  names: in a parameter that carries a canonical, in an instance route's own
  resource, or in a resource that is itself used, for example the code
  system and the value sets a `compose` includes.
- What a stored ValueSet the request names references in turn: the systems
  and value sets of its `compose`, and the canonicals of its root extensions,
  such as the supplement a `valueset-supplement` extension requires. The
  references are followed from ValueSet to ValueSet for 32 levels, far more
  than an expansion follows imports. A request that reaches more than 10,000
  stored value sets this way is refused with 422 `too-costly`, because it
  could not be checked; the names a request sends do not count, only value
  sets the store holds.

A parameter carries a canonical when its value is a `valueUri`,
`valueCanonical` or `valueUrl`, a `Coding` or `CodeableConcept` (its
systems), or when it is one of the parameters that name a resource and
arrives as a string, as it does in a query: `url`, `system`, `valueSet`,
`useSupplement`, `conceptMap`, `source`, `target`, `sourceSystem`,
`targetSystem` (and `targetsystem`), `context`, `system-version`,
`check-system-version`, `force-system-version` and
`default-valueset-version`. Other text is not a reference, so `filter=` or
`display=` may equal the URL of a refused resource.

A `$translate` that names no ConceptMap (`url`, or an instance route)
searches the maps the server holds for the source and target. A refused map
is left out of that search, in both directions, and the other maps answer as
before: the request named no map, so there is none to refuse it for, and the
answers of the usable maps do not depend on the one left out. Named by `url`
or by id, the same map is refused with the 422 above.

A CodeSystem supplement that has the URL of the code system it supplements
(`content` = `supplement`, and `supplements` naming its own `url`) is refused
the same way, and more widely: with the code system's URL, its `url|version`
claims to be a version of the code system, so every operation that would use
any version of that URL answers **422** with issue code `invalid`,
tx-issue-type `version-error`, message id `CODESYSTEM_CS_SUPP_SAME_URL` and
the `url|version` of the supplement in `details.text` (no `expression`: the
finding is about two elements together). Give the supplement a URL of its
own, or delete it, to use the code system again. Reads and searches still
return both resources.

Value sets that import or exclude each other in a circle (stored, sent with
the request, or contained) cannot be expanded or validated against: `$expand`
and `ValueSet/$validate-code` answer **422** with issue code `processing`,
tx-issue-type `vs-invalid`, message id `VALUESET_CIRCULAR_REFERENCE` and the
references in the order they were followed in `details.text`
(`Cyclic reference detected between ValueSets: [a, b, a]`), on both backends.

A global CodeSystem supplement is the other resource the server picks on its
own (see "CodeSystem supplements"). A refused one is not applied, and the
code system it supplements answers without it; named by `useSupplement` or
by a `valueset-supplement` extension, it refuses the request.

A `tx-resource` that travels with the request and is not named is ignored.
A reference `url|version` selects that version; a reference without a version
matches every stored version of the URL, so one refused version of a canonical
refuses requests that do not pin another. HTS uses `tx-resource` ValueSets
and CodeSystems (see
[Code systems sent with a request](#code-systems-sent-with-a-request)); it
does not read a `tx-resource` ConceptMap, but it refuses a named one all the
same: answering from the stored copy would ignore what the client supplied.
A `tx-resource` CodeSystem that a request reaches only through a stored
ValueSet is refused as well.

Storing is not use. `POST`, `PUT`, `POST /import`, `hts import` and the
bootstrap sync accept these resources, and read, version read and search
return them unchanged, so a server can hold content it cannot interpret. Each
write records the verdict in the `use_refusal` column of `code_systems`,
`value_sets` and `concept_maps`.

Cost of the check. Operations consult an in-process index of the refused
rows. A write drops it, and the next request reads it again with one
statement over three partial indexes that hold only the refused rows;
requests that arrive meanwhile wait for that one read, which is not
abandoned if the request that started it times out. While nothing in the
store is refused, a request runs no other statement for the check. Once
something is, a request also asks what the stored ValueSets it names
reference: one statement per level of ValueSets, whatever the number of
refused resources or of ValueSets that depend on them. The answers are kept
until the next write, so a repeated request runs none. What is kept is
bounded at 8 MiB per server whatever requests send: a name longer than 2 KB
is not kept, and the memo is emptied when it is full. It is only a cache;
a request never depends on finding in it what it or another request put
there. Like the other in-process caches, the index of one server does not see
a write made through another process until that server writes or restarts.

First start after the upgrade. A database from before the `use_refusal`
column gets the column and two partial indexes per table, and every stored
resource is assessed once, 500 rows at a time. A resource whose JSON
mentions neither `modifierExtension` nor `implicitRules` is settled inside
the database; the others are read one at a time and scanned as text without
building the document. Reading such a resource and writing its row back
still takes a few times the size of its JSON for a moment (about 330 MB
above the normal start for a 74 MB CodeSystem on SQLite), so give the first
start that much room when the store holds very large flagged resources. The
start takes as long as one pass over the stored
resource JSON (seconds for a typical store, longer with full SNOMED CT or
LOINC resources kept as JSON); later starts find nothing to do through an
index. On PostgreSQL, start one instance of the new version first and let it
finish before the others: adding the column and the indexes takes a short
exclusive lock on each table, waits at most 3 seconds at a time for it (so
requests of running servers are not queued behind it for longer), retries
for about a minute and a half, and then fails the start with an error that
says which table was busy. Nothing is left half done; start it again.

Not covered yet:

- Not every path honors the version a request selects: one refused version
  of a canonical can take its other versions out of use (#4189).
- A CodeSystem reached through a VCL expression or through
  `CodeSystem.valueSet` is used even when it is refused, and `implicitRules`
  inside a `contained` resource is not checked (#4190).
- A server from before this check that rewrites a resource (rollback, rolling
  upgrade) leaves the earlier verdict in place; it is not reassessed (#4191).

### CRUD & Search

| Interaction | Method | URL |
|-------------|--------|-----|
| search | GET | `/CodeSystem`, `/ValueSet`, `/ConceptMap` |
| create | POST | `/CodeSystem`, `/ValueSet`, `/ConceptMap` |
| read | GET | `/CodeSystem/{id}`, `/ValueSet/{id}`, `/ConceptMap/{id}` |
| version read | GET | `/{type}/{id}/_history/{versionId}` |
| update | PUT | `/CodeSystem/{id}`, `/ValueSet/{id}`, `/ConceptMap/{id}` |
| delete | DELETE | `/CodeSystem/{id}`, `/ValueSet/{id}`, `/ConceptMap/{id}` |

POST assigns a new server-generated logical ID, ignoring any submitted `id`.
PUT requires a body `id` matching the URL. It creates a new ID or restores a
deleted resource with **201 Created**, and updates a live or imported resource
with **200 OK**. Restoration continues the existing version history. These
resources advertise `updateCreate: true` in the CapabilityStatement.

Successful POST and PUT requests return server-managed `meta.versionId` and
`meta.lastUpdated`, with `ETag` and `Last-Modified` headers. A 201 response also
includes a version-specific `Location`, such as
`/CodeSystem/{id}/_history/{versionId}`.
`If-Match` requires a live persistence-managed resource and a matching ETag;
absent, deleted, or imported-only resources return **412 Precondition Failed**.
Canonical ownership checks still apply, so creating or restoring a resource
cannot overwrite another ID's canonical resource.

Version reads return the exact stored revision, including its `meta`, `ETag`,
and `Last-Modified`, even after later updates or deletion. Unknown revisions
return **404 Not Found**; a deletion revision returns **410 Gone**.
Imported-only resources have no readable persistence revisions until a REST
write establishes history. The CapabilityStatement advertises `vread`; history
listing is not supported.

### Imported resource identities

CodeSystem and ValueSet search results use a unique FHIR logical `id`, separate
from the internal storage key and the canonical `url` plus business `version`.
Use the returned ID for reads and instance operations. Instance `$lookup`,
`$validate-code`, and `$expand` select that resource's business version,
including an unversioned resource when versioned siblings exist. Importing the
same canonical version again preserves its ID while it remains import-managed.
When several imported business versions reuse a source ID, the first one
imported keeps that ID if it is available. Later versions receive UUIDs; their
assigned IDs remain stable when reimported. Initial allocation therefore depends
on import order. Invalid source IDs also receive UUIDs. Discover assigned IDs
through search rather than constructing them from canonical versions.

Public IDs are stored in the existing `resource_json.id` field. Startup repairs
legacy IDs and adds unique expression indexes; it does not add columns or change
internal keys. Valid synthetic rows without JSON use their existing internal ID.
Only rows needing a different public ID receive a JSON update. Existing live
CRUD identities and deleted-resource reservations take precedence. Otherwise
migration preserves the ID previously published by each backend where it is
valid and unique: the PostgreSQL storage key or the SQLite resource JSON ID.
Ambiguous or invalid legacy IDs need to be rediscovered through search. Internal
keys and references remain unchanged.

Stop all HTS writers sharing the database before upgrading, and upgrade them
all before resuming imports. Mixing old writers with the new identity indexes
is unsupported. ID reservation checks assume CRUD and terminology storage share
the same database, as configured by the server. REST create, update and delete
commit the resource, its history, and normalized terminology together. A failed
normalization rolls back the entire resource write. PostgreSQL coordinates
imports and REST writes using the same identity locks. These hash into a fixed
set of 256 advisory locks, so a transaction holds at most 256 locks however
large its bundle is. A large import therefore also delays REST writes to
unrelated resources until it commits. SQLite serializes writers in its
transaction. Bulk imports retain their separate partial-success behavior.
A bulk import reports an error for a canonical resource already managed through
REST, preserving its content and history. Use PUT to change that resource.

Package content cannot be replaced through REST (#2898). A row is package
content when the import that wrote it ranked it as owned: a package whose
`canonical` covers the resource URL, or a native importer (SNOMED CT, LOINC,
RxNorm, ...) for the CodeSystems it loads. PUT on such a CodeSystem, ValueSet or
ConceptMap answers **409 Conflict** with an OperationOutcome and changes
nothing; POST, or PUT under another ID, with the same canonical URL and
business version answers 409 as well. Publish the change as a new package
version, or under another canonical URL or version. DELETE stays allowed, so a
terminology or a bad package can still be removed, and reimporting the package
afterwards restores its content at the owned rank (under the new ID described
below). Resources created through REST, rows from an unattributed import, and
rows imported before the ranking existed stay writable.

Imported-only resources that are not package content can be read, updated and
deleted by their assigned ID; package content can be read and deleted. They
have no persistence ETag until a REST write establishes history. An update
records the imported content as version 1 and the replacement as version 2 in
one transaction. An If-Match request without a persisted ETag fails with 412
and makes no changes. A delete creates a persisted tombstone in the same
transaction as the terminology deletion. Repeating DELETE returns 404 and does
not add history. The deleted logical ID remains reserved. Reimporting a
CodeSystem or ValueSet with the same canonical URL and business version assigns
a new logical ID; it does not restore the deleted ID. ConceptMap imports do not
allocate replacement IDs: a reimport whose source ID is reserved must supply a
different ID. Neither rule permanently prohibits importing that canonical URL.

### Utility

| Operation | Method | URL |
|-----------|--------|-----|
| health | GET | `/health` |
| capabilities | GET | `/metadata` |
| import bundle | POST | `/import` |
| batch | POST | `/` |

## Search

Search results are returned as a FHIR `Bundle` of type `searchset`. Five search parameters are supported for all three resource types:

| Parameter | Type | Description |
|-----------|------|-------------|
| `url` | uri | Canonical URL |
| `version` | token | Business version |
| `name` | string | Computer-friendly name |
| `title` | string | Human-friendly title |
| `status` | token | Publication status (`active`, `draft`, `retired`, `unknown`) |

Pagination is controlled by `_count` (page size, default 20) and `_offset` (zero-based start).

A page is also bounded in bytes (`HTS_MAX_SEARCH_PAGE_BYTES`, 10 MiB by default). A page that would exceed the bound ends early and may hold fewer entries than `_count`; follow the Bundle's `next` link to read the rest instead of computing offsets from `_count`.

```bash
# Search by canonical URL
curl "http://localhost:8090/CodeSystem?url=http://loinc.org"

# Search by status with pagination
curl "http://localhost:8090/ValueSet?status=active&_count=10&_offset=0"
```

## Capabilities Endpoint

`GET /metadata` supports two response modes via the `mode` query parameter:

| Mode | Response type | Use when |
|------|--------------|----------|
| omitted or `mode=full` | `CapabilityStatement` | General REST capabilities discovery |
| `mode=terminology` | `TerminologyCapabilities` | Terminology-specific capabilities, lists supported CodeSystem URLs and expansion settings |

```bash
# Full CapabilityStatement (default)
curl http://localhost:8090/metadata

# TerminologyCapabilities
curl "http://localhost:8090/metadata?mode=terminology"
```

## Batch Support

`POST /` accepts a FHIR Bundle of type `batch` or `transaction` and returns a `batch-response` Bundle. The following operations are supported within a batch entry:

| Entry URL | Operation |
|-----------|-----------|
| `CodeSystem/$validate-code` | Validate a code against a CodeSystem |
| `ValueSet/$validate-code` | Validate a code against a ValueSet |
| `ConceptMap/$translate` | Translate a code using a ConceptMap |

Unsupported entry operations return a `400` entry-level `OperationOutcome` without failing the overall batch.

A Bundle may carry at most 1000 entries. A Bundle with more is refused as a whole, before any entry runs, with `422` and an OperationOutcome with code `too-costly`; unlike the entry-level `400`s above, no `batch-response` is returned. This limit is fixed. The entries of the answer may take at most 8 MiB together; a Bundle that would exceed that is refused the same way once it does. An `entry` that is present but is not an array is refused with `400`.

A failed entry carries the status and the `OperationOutcome` that the operation's own endpoint would answer with. The `Accept-Language` header of the request sets the display language of the `$validate-code` entries that have no `displayLanguage` parameter, as on their own endpoints.

At most 16 batches run at once (`HTS_BATCH_SLOTS`); see the [request limits](#request-limits) for that and for what one entry may hold.

`POST /ValueSet/$batch-validate-code` and `POST /CodeSystem/$batch-validate-code` have the same fixed limits: at most 1000 `validation` parameters per request, otherwise `422` with code `too-costly` before any of them runs, and at most 8 MiB of results, otherwise the whole request is refused with the same `422` once it exceeds that. `Accept-Language` sets the display language there too; a `displayLanguage` parameter of the batch or of one `validation` takes precedence.

```bash
curl -X POST http://localhost:8090/ \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "Bundle",
    "type": "batch",
    "entry": [
      {
        "request": { "method": "POST", "url": "CodeSystem/$validate-code" },
        "resource": {
          "resourceType": "Parameters",
          "parameter": [
            {"name": "url",  "valueUri":  "http://loinc.org"},
            {"name": "code", "valueCode": "718-7"}
          ]
        }
      },
      {
        "request": { "method": "POST", "url": "ValueSet/$validate-code" },
        "resource": {
          "resourceType": "Parameters",
          "parameter": [
            {"name": "url",    "valueUri":  "http://hl7.org/fhir/ValueSet/observation-codes"},
            {"name": "system", "valueUri":  "http://loinc.org"},
            {"name": "code",   "valueCode": "718-7"}
          ]
        }
      }
    ]
  }'
```

## Examples

### Import a FHIR Bundle via HTTP

```bash
curl -X POST http://localhost:8090/import \
  -H "Content-Type: application/fhir+json" \
  -d @bundle.json
```

The response is a JSON summary with the counts of what was imported. When a
resource could not be imported, the status is `207` and the `errors` array has
one entry for it, naming the resource. An entry for a refused or invalid
resource says why. An entry for a server fault, such as a database error,
says only that the server could not complete the request; the detail is in the
server log. `hts import` prints the full text of every entry.

A plain import rebuilds the `concept_closure` of every CodeSystem it writes
before responding, so `$subsumes` and `is-a` filters see the new hierarchy
immediately. For a large CodeSystem loaded as a series of chunked bundles that
rebuild is O(n²) across the load, so pass `?defer_closure=true` on every chunk
except the last, and `?finalize=true` on the **last** chunk. Deferred chunks
leave the system with an outdated closure, or none, until it is finalized (or
the server restarts). Meanwhile `$expand` and `$validate-code` read the hierarchy
edges instead: they miss no codes, but large subtrees take longer. `$subsumes`
does so on PostgreSQL only; on SQLite it answers `not-subsumed` for pairs that the
closure lacks. The finalizing response includes `closures_rebuilt`, also when it is a `207`.

```bash
curl -X POST "http://localhost:8090/import?finalize=true" \
  -H "Content-Type: application/fhir+json" \
  -d @bundle-last-chunk.json
```

The rebuild for a very large system (SNOMED CT takes 30–60 s on PostgreSQL)
can take longer than the 30 s request timeout. If it is still running after
20 s, the server answers `202 Accepted` with `"closures_rebuild": "pending"`
and lets the rebuild finish in the background. A client disconnect does not
cancel it either. To wait for it, re-send `finalize=true` with an empty Bundle
until the status is no longer `202`. `200` means it is done; `207` means it
failed, and `errors` says what. A code system that the background rebuild
refused because its hierarchy is too large is listed in
`closures_still_refused` of that `200`; sending `finalize=true` again does not
change it:

```bash
curl -X POST "http://localhost:8090/import?finalize=true" \
  -H "Content-Type: application/fhir+json" \
  -d '{"resourceType":"Bundle","type":"collection"}'
```

### Lookup a Concept

```bash
curl -X POST http://localhost:8090/CodeSystem/\$lookup \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "Parameters",
    "parameter": [
      {"name": "url",  "valueUri":  "http://loinc.org"},
      {"name": "code", "valueCode": "718-7"}
    ]
  }'
```

`property` selects what comes back besides `name`, `version`, `display` and
`code`: with none (or `*`) everything, otherwise the properties named, where
`definition` and `designation` are names like any other, so a request for one
property gets neither. A designation that states no language is in the
language of the code system (`CodeSystem.language`). A concept that is not
selectable (`notSelectable` = true) always comes back with `abstract` = true
and its `notSelectable` property; a selectable concept states `abstract` =
false only when `abstract`, `notSelectable` or `*` is asked for.

### Validate a Code

```bash
curl -X POST http://localhost:8090/CodeSystem/\$validate-code \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "Parameters",
    "parameter": [
      {"name": "url",  "valueUri":  "http://loinc.org"},
      {"name": "code", "valueCode": "718-7"}
    ]
  }'
```

#### Display validation

When a `display` is supplied it is validated against the concept's display
**and its designations**, honouring `displayLanguage` with the same
BCP-47-aware matching used by `$lookup` (see [SNOMED CT](#snomed-ct) above). A
designation counts as a valid display when it has no `use` (the default
display), carries the FHIR `display` use, or is a terminology-native
description type — notably SNOMED CT synonyms/FSNs, whose designation
`use.system` is `http://snomed.info/sct`. So a request with
`displayLanguage=de` and the matching German SNOMED term validates `true` and
echoes that term back as `display`. Designations whose `use` marks them as an
alternative-purpose label (e.g. the FHIR designation-usage `consumer-name`)
are not treated as displays.

A code can have no display at all: no `display`, and no designation without a
`use` or with the `display` use, only others (synonyms). Those are accepted
as its display, and a display that is none of them is an `invalid-display`
error with the message id `NO_KNOWN_DISPLAY`, which says that there is no
known display for the code and names the designations it has. This holds for
`code`, `coding` and `codeableConcept`, on `CodeSystem/$validate-code` and
`ValueSet/$validate-code`, and for a code that is not in the value set (the
response then has both errors). The `display` of the response is never the
display that was found wrong. `CodeSystem/$validate-code` checks the display
of a `codeableConcept` coding as it checks the display of a `coding`.

By default a display that matches none of these is an `error` and flips
`result` to `false` (FHIR `invalid-display`). The `lenient-display-validation`
boolean parameter downgrades that mismatch to a `warning` while keeping
`result=true`:

```bash
curl -X POST http://localhost:8090/CodeSystem/\$validate-code \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "Parameters",
    "parameter": [
      {"name": "url",     "valueUri":    "http://loinc.org"},
      {"name": "code",    "valueCode":   "718-7"},
      {"name": "display", "valueString": "not the right display"},
      {"name": "lenient-display-validation", "valueBoolean": true}
    ]
  }'
```

> **Provenance.** `lenient-display-validation` is defined in **FHIR R6**
> (ballot) on
> [`ValueSet/$validate-code`](https://build.fhir.org/valueset-operation-validate-code.html);
> it is absent from the R4 and R5 operation definitions. HTS accepts it on
> both `CodeSystem/$validate-code` and `ValueSet/$validate-code` regardless of
> the resources' FHIR version — an opt-in superset of the published
> definitions. The default (parameter absent or `false`) is the spec-mandated
> behaviour across all versions: an invalid display fails validation.

A display that matches a designation marked withdrawn or deprecated (the
`structuredefinition-standards-status` extension on the designation) is no
longer a correct display. It is reported as a `display-comment` issue that
names the status and the correct display: an `error` with `result=false`, or
a `warning` with `lenient-display-validation`.

#### What cannot be validated, and unknown code systems

`$validate-code` separates a request it cannot act on (HTTP 4xx and an
OperationOutcome) from content it can report on (HTTP 200, `result=false` and
`issues`). The rules are the same for `CodeSystem/$validate-code`,
`ValueSet/$validate-code` (by `url`, by id, or with an inline `valueSet`), for
`GET` and `POST`, and for each entry of `$batch-validate-code`.

| Request | Answer |
|---|---|
| `code` and no code system (`CodeSystem/$validate-code` without `url` or `system`) | 400 |
| `code` against a value set, without `system` and without `inferSystem=true` | 400 |
| `coding` without a `code`, or without a `system` (the `url` of the request and `inferSystem` do not stand in for it) | 200, `result=false`, a `warning` issue (`invalid` / `invalid-data`) |
| `codeableConcept` with no coding that has both a system and a code (text only, say) | 200, `result=false` |
| `codeableConcept` with more than 100 codings | 422 `too-costly` (see [request limits](#request-limits)) |
| `code` with an empty `system` | as without `system` |
| a coding of a `codeableConcept` with no system or no code, next to usable ones | the others are validated; a `warning` issue names the coding |

Every code system of a CodeableConcept that the server does not have is
reported, at the `system` of its coding (`CodeableConcept.coding[n].system`):

- Another coding is valid: `result=true`, and the unknown system is a
  `warning`.
- No coding is valid: `result=false`. An unknown system that may be the reason
  is returned as `x-caused-by-unknown-system`. When the result would be false
  anyway (a coding of a known system was not valid, or the value set does not
  include the unknown system), it is returned as `x-unknown-system`. Both
  parameters repeat, once for each system.

A value set that includes all of a code system the server does not have
(an include with a `system` and no list of codes, in the value set or in one
it imports) cannot be used to infer the system of a code: the code may be one
of that system's. `ValueSet/$validate-code` with `inferSystem=true` and no
`system` is then refused with **404** and an OperationOutcome (`not-found`)
that names the code system, instead of answering from the systems it does
have. With a `system`, the request is answered as before. At most 64 code
systems are looked up for this (one existence check each; a code system sent
as `tx-resource` is not looked up): a value set that names more is refused
with **422** (`too-costly`), and the caller has to give the `system`. A `coding` of such
a system is reported as of an unknown code system only (not also as an
unknown code), and the answer keeps the `version` the coding came with.

Against code systems, a CodeableConcept is valid when one of its codings is
valid in its own code system; the code, system and display of the answer are
those of the first valid coding.

A code system that sets `versionNeeded` gets a `warning`
(`CODESYSTEM_VERSION_NEEDED`) for a code that names no version; the result is
not changed by it.

#### Code system versions

The version of a code system that a code is validated in, or that an expansion
is made from, is chosen in this order: `force-system-version`, the version the
request names for the code (`Coding.version`, `version`, `systemVersion`), the
version the value set pins (`compose.include.version`), `system-version`, and
the server's default (the newest release it has).

- `system-version` or `force-system-version` given twice with one version for a
  code system counts once. Two different versions for one code system are
  refused: HTTP 400, issue code `exception`, `tx-issue-type` `version-error`,
  message id `SYSTEM_VERSION_MULTIPLE_DEFAULT` or
  `SYSTEM_VERSION_MULTIPLE_OVERRIDE`.
- `check-system-version` never chooses the version. The version is chosen as if
  the parameter was not there and then checked: a version that does not match
  is an `error` issue `VALUESET_VERSION_CHECK` (`result=false` on
  `$validate-code`, HTTP 4xx on `$expand`). An expansion does not list
  `check-system-version` in `expansion.parameter`.
  `CodeSystem/$validate-code` checks the same way.
- The clauses of a compose are a union. When a clause pins a code system
  version the server does not have, a code that another clause selects is
  still in the value set (`result=true`). A code that no other clause selects
  cannot be decided: `result=false`, `UNKNOWN_CODESYSTEM_VERSION`, once for
  each version and not for each clause, and `x-caused-by-unknown-system` with
  `system|version`. No `version` parameter is returned in that case, since no
  version was validated against; a code the code system does not have at all
  is reported as `Unknown_Code_in_Version` as well. The same holds when the
  clause is in an imported value set. (`$expand` of such a value set is still
  refused.) When every clause that pins the unknown version lists the codes it
  takes, and none lists the code, the version is not why the code is not in
  the value set: the answer is the miss (`not-in-vs`, and
  `Unknown_Code_in_Version` for a code the code system does not have), with
  `UNKNOWN_CODESYSTEM_VERSION` beside it and `x-unknown-system` in place of
  `x-caused-by-unknown-system`.
- A value set sent inline (`valueSet`, or one found as a `tx-resource`) is
  validated under these rules too (#4266). A code whose version there is not
  gets `UNKNOWN_CODESYSTEM_VERSION` and `x-caused-by-unknown-system` when the
  value set has the code, and the same issues beside the miss, with
  `x-unknown-system`, when it does not.
- An `exclude` that names a version takes its codes out of that version only.
  A value set that includes versions 1.0.0 and 1.2.0 of a code system and
  excludes a code in 1.0.0 still has that code in 1.2.0.
- A code with no version that is not in the value set is looked up in the
  version the value set takes its codes of that system from, when that is one
  version; `Unknown_Code_in_Version` then names that version.
- `CodeSystem/$validate-code` of a `code` the code system does not have
  returns the `version` parameter only when the request named a version
  (`version`, `systemVersion`, or a `system-version` or
  `force-system-version` pin for the code system). `version` says which
  version the code is a code of, and the code is in none; the version that
  was looked in is in the `Unknown_Code_in_Version` message.

### CodeSystem supplements

A supplement (a CodeSystem with `content=supplement`) adds designations,
displays and properties to the concepts of the code system named in its
`supplements` element. `$lookup`, `$expand` and `$validate-code` use a
supplement in two cases:

- **It is referenced**: by a `useSupplement` parameter of the request, or by
  the `valueset-supplement` extension of the value set, or by a `useSupplement`
  expansion parameter on its compose. A supplement that a value set it
  imports asks for is used when every include of the supplemented code
  system comes through a value set that asks for it, and not otherwise:
  displays are per code, so anything less would give them to codes the value
  set has by its own includes. A referenced supplement
  that is not stored, or that supplements another code system, fails the
  request with a 404 `not-found` OperationOutcome that names it.
- **It is global**: it carries the
  [`codesystem-supplement-global`](http://hl7.org/fhir/StructureDefinition/codesystem-supplement-global)
  extension with the value `true`. A global supplement is used with the code
  system it supplements whether or not anything refers to it. Any other stored
  supplement is used only when it is referenced.

`supplements` is a canonical, so it may name a version
(`http://example.org/cs|1.0.0`). Such a supplement applies to that version of
the code system only: a global one is left out for other versions, and a
referenced one fails the request, since a supplement that is required and
does not apply cannot be honoured. A supplement whose `supplements` has no
version applies to every version.

What a supplement in use contributes:

- `$lookup` lists its designations with a `source` part (`url|version` of the
  supplement). A display the supplement gives a concept is listed the same
  way, as a designation in the language of the supplement
  (`CodeSystem.language`).
- With `displayLanguage` (or `Accept-Language`), a designation of the
  supplement in that language is the `display` in `$lookup` and `$expand`,
  and in `$lookup` the description of the `parent` and `child` properties,
  unless the code system has its own designation in that language, which
  wins.
- `$validate-code` accepts its displays and designations. A display or
  designation without a language, in a supplement, is valid in any language;
  one with a language is valid in that language.
- `used-supplement` reports every referenced supplement, and a global one
  when it contributed a display or a designation to the response.

`$lookup` adds a `warning` parameter when `displayLanguage` asks for a language
in which neither the code system nor a supplement in use has a display, so
that the display returned is in the language of the code system. The warning
is not added when the language only comes from the `Accept-Language` header.
`displayLanguage` may be a list (`es,en`, with or without `;q=` weights): the
warning is added only when none of the listed languages has a display, and
never when the list holds the wildcard `*`.

A supplement sent with the request as `tx-resource` is used like a stored
one: its displays, designations, properties and concept extensions (see
[Code systems sent with a request](#code-systems-sent-with-a-request)).

#### Compose filters on a supplement's properties

A supplement can give concepts values for properties, including properties
the code system itself does not have. A `compose.include.filter` (or
`exclude.filter`) reads those values together with the code system's own when
all of this holds:

- The supplement declares the property (`CodeSystem.property`). Values of a
  property the supplement does not declare are returned by `$lookup` but are
  not read by filters.
- The supplement is in use where the filter is evaluated: it is global, the
  request names it with `useSupplement`, or the value set that holds the
  filter, or a value set that imports that one, names it with
  `valueset-supplement`. What a value set asks for applies to it and to the
  value sets it imports, not to a value set that imports it.
- The supplement applies to the version of the code system the clause uses.
- The filter's `op` is `=`, `in`, `not-in`, `!=`, `exists` or `regex`, and the
  property is not `concept`/`code` nor one with a built-in meaning (`status`,
  `inactive`, `notSelectable`, `deprecated`...): those are read from the code
  system alone.

`=`, `in`, `exists` = `true` and `regex` then select a concept when the code
system or a supplement has a matching value; `!=`, `not-in` and `exists` =
`false` leave out a concept for which a supplement has one. `$expand` and
`$validate-code` agree, on both backends.

Cost: a server on which no stored supplement declares a property does none of
this, and runs no extra statement beyond the one that finds that out.
Otherwise the list of such supplements is read on the first value set request
after terminology content is written, and kept in memory until the next write:
one statement, plus one for each different code system supplemented by a
supplement that states `caseSensitive`. A filter that reads supplements costs
six to eight statements more than the same filter on a code system property
(what the value sets on the way ask for, the supplement's codes, their
spelling, the concepts, and the work the larger answer needs); a filter on any
other property costs nothing more. The codes a supplement selects count
towards `HTS_MAX_COMPOSE_ROWS` like the rows read from the code system.

Bounds, the same on both stores (`too-costly`, 422, beyond them): the
supplements may select at most 100,000 different codes for one filter; a
`regex` filter matches every value the supplements have for the property, so
there the bound is on the values read, 100,000, whatever number of them
match. At most 4,096 supplements that declare properties are tracked (the
rest are not read for filters; a warning is logged). One request may also
spend at most 5,000 reads on evaluating imported value sets again for other
selections of supplements; see [Request Limits](#request-limits).

Expansions the server keeps: an expansion that a supplement contributed to
depends on who asked for the supplement, so it is never written to the
database, and the persisted expansion of the value set is not read for it. On
SQLite it is computed for each request (the in-process and persisted caches of
expansions of inline value sets are not used for it either). On PostgreSQL the
process keeps it in memory like any other expansion, under a key that holds
the request's `useSupplement` and what an inline value set asks for itself, and
answers later `$expand` requests from there until the next terminology write.
Writing or deleting a supplement that declares properties, or writing it
without them, drops every persisted expansion, so that one computed before the
supplement existed, or before an older version of it took over again, is not
served afterwards (not when the supplement is stored exactly
as it is written again, as on a periodic re-import or an identical `PUT`;
`meta.versionId` and `meta.lastUpdated` are not compared). Value
sets whose filters read no supplement keep their stored expansions and fast
paths.

A code in a reserved code space (below) is never selected by a filter, on a
supplement's property or on the code system's: it has no properties.

Not supported: supplements passed in `tx-resource`. Their properties are not read by
filters, on stored and supplied code systems alike; where the server has stored another
version of such a supplement, filters read that one. `used-supplement` in an expansion
names the supplements in use for displays, designations and properties, and does not say
that a filter read one. A code system passed in `tx-resource` is filtered with the stored
supplements in use like a stored one.

### Reserved code spaces

A code system can reserve part of its code space for users to define their
own codes, with the
[`codesystem-reservedCodeSpace`](http://hl7.org/fhir/StructureDefinition/codesystem-reservedCodeSpace)
extension: its `reservedCodeSpace` part is a regular expression, and its
optional `default-display` part a display for the codes that match. A code is
in the space when the expression matches all of it (`X.+` reserves `X1`, not
`X` and not `AX1`), in any case when the code system is not case sensitive.

A code in a reserved code space is a valid code of the code system, whether
or not anything defines it:

- **Display.** A supplement in use may define the code (a concept with a
  `display`); such supplements usually have `content=supplement` and the
  type `extension-codes`. The display is that of a global supplement if one
  defines the code, else that of a referenced supplement, else the
  `default-display` of the space, or `User-assigned` when the space has none.
- **`$lookup`** returns the code (200, where a code the code system does not
  define is a 404) with that display, `inactive = false`, and the
  designations of the supplements in use. Not with `date`: a lookup as of a
  date is about what the code system defined then.
- **`$validate-code`** answers `result=true`. What a `display` that differs
  amounts to depends on what defines the code:

  | The code is defined by | A different display is |
  |------------------------|------------------------|
  | nothing (default display, a placeholder) | accepted; an `information` issue `Display_Name_Not_Fixed_use_Supplement` says it was not checked |
  | a referenced supplement | a `warning`, `result=true` |
  | a global supplement | an `error`, `result=false` (a `warning` with `lenient-display-validation`) |

- **In a value set**, the code is a member of an include of all of its code
  system and of an include that lists it, also through imported value sets,
  less what an `exclude` takes away the same way. A filter never selects a
  reserved code, not even `concept in`: the code has no properties and no
  place in a hierarchy. A reserved code that is not in the value set is
  reported as not in the value set, and no longer as an unknown code.
- **`$expand`** lists the reserved codes the value set lists, after the codes
  the code system defines (they count in `total`, and `offset`/`count` page
  over them; the text `filter` looks at their code and display). When the
  value set holds reserved codes it does not list (an include of all of the
  code system), the expansion cannot be complete and carries the
  `valueset-unclosed` extension with a `valueset-unclosed-reason`. A value
  set that only uses filters is closed. A page (`offset`/`count`) holds the
  same codes, in the same order and with the same `total`, as that part of
  the whole expansion: a value set that lists codes of a code system with
  reserved code spaces is not paged by the short cut for value sets that
  only list codes, so a listed code that is neither defined nor reserved is
  left out of a page as it is left out of the whole expansion. The same
  holds with a text `filter`, on both stores.

Limits: a code system has at most 16 code spaces, an expression is at most
512 characters (and must compile within the size limit of the linear-time
`regex` engine, so no look-around or back-references), and a code longer than
128 bytes is in no space. With these limits, matching one code against the
16 most expensive spaces that can be written takes about a millisecond
(0.6 ms measured). What bounds a request is the number of codes it matches:
the unknown-code check looks at 5,000 codes of a value set definition, and
`$expand` matches at most 20,000 listed codes of code systems that reserve
code spaces, in a space or not, and refuses a value set that lists more
(422 `too-costly`). That is about 15 s of matching for the worst spaces and
codes that can be stored; with ordinary expressions it is milliseconds.
Matching also stops within 16 codes once the request has timed out (408) or
the client has gone. A code system that reserves nothing is matched against
nothing and has no such limit. A space that cannot be used is ignored
with a warning in the log; the others still apply. To decide membership the
definition of the value set is read with the value sets it imports, at most
32 of them and 16 deep: beyond that, or when an import is missing, a reserved
code is treated as any code the code system does not define. `$expand`
refuses (422 `too-costly`) a value set that lists more than 10,000 codes in
reserved code spaces.

A reserved code space is a statement that every code that matches is a valid
code. A broad expression therefore turns off the detection of unknown codes
for that code system: with `.*` or `.+` no code of the code system is ever
reported as unknown, by `$validate-code`, by `$lookup`, or by the check of
the codes a value set definition lists. Reserve the narrowest space that
holds the codes users will define (`X.+`, `99[0-9]{3}`).

Not covered: `$subsumes`, `$translate`, and compose filters, for which a
reserved code is still a code the code system does not define; and a value
set that is answered from its stored `expansion` (it has the codes its
expansion lists). `$validate-code` against a value set passed inline
(`valueSet`) or as a `tx-resource` uses global supplements for a reserved
code, not the ones the request refers to.

### Code systems that are not case sensitive

`CodeSystem.caseSensitive` says whether `ALPHA`, `Alpha` and `alpha` are one
code. HTS reads it this way:

- `caseSensitive = true`: a code is the code as written, nothing else.
- `caseSensitive = false`, **or no `caseSensitive` at all**: codes that differ
  only by case are one code. (FHIR asks a server that does not know the rule
  to accept a code in any case; the tx-ecosystem tests read a missing value
  the same way.)
- A supplement has the case sensitivity of the code system it supplements. It
  need not state `caseSensitive`; one that states another value than its code
  system (a missing value on the code system counts as `false`) is refused:
  a request that asks for it gets a `400` `invalid` OperationOutcome that
  names the supplement, and a global one is left out.

Only the ASCII letters `A`–`Z` are folded. `Ä` and `ä`, `ß` and `SS`, and the
composed and decomposed form of a character stay different codes. Both stores
compute it the same way, whatever the locale of the database.

What a client sees, on a code system that is not case sensitive:

| Operation | A code written in another case |
|---|---|
| `$lookup` | is found; `code` echoes the request, the properties (`parent`, `child`), designations and supplement content are those of the stored concept |
| `CodeSystem/$validate-code`, `ValueSet/$validate-code`, `$batch-validate-code` | is valid; `code` echoes the request, `normalized-code` is the code as the code system writes it, and an `information` issue `CODE_CASE_DIFFERENCE` says so. Display, `inactive` and status are those of the stored concept |
| `$subsumes` | `codeA` and `codeB` are compared as the stored concepts: `alpha` and `ALPHA` are `equivalent` |
| `$expand` | a `compose` may write enumerated concepts, `exclude` concepts and the value of a `concept` filter (`is-a`, `descendent-of`, `is-not-a`, `generalizes`, `child-of`, `descendent-leaf`, `=`, `!=`, `in`, `not-in`) in any case. The expansion has the code as the code system writes it, once, however often and in however many spellings the compose lists it |
| implicit value sets | `<code system>?fhir_vs=isa/<code>` is one value set whatever the case of `<code>`, for `$expand` and `$validate-code` |
| `$closure` | a concept that has no ancestors under the spelling sent is looked up in its other spellings; the table and the answer then hold the code as the code system writes it |
| supplements | a supplement may write a code in another case than the code system and than the request; its designations and properties are found either way. An entry belongs to the one concept its code means in the code system (the rule above), so where the code system stores `m` and `M`, an entry written `M` is about `M` only, and where it stores `pH` and `PH`, an entry written `ph` is about neither |

The values of other properties stay case sensitive (`inactive = TRUE` selects
nothing, see below), and so do codes of a case sensitive code system: a value
set that lists `alpha` for a code system that only has `Alpha` selects nothing.
`$translate` matches source codes as written (not changed here).

`$lookup` returns a property a supplement adds with the type the supplement
gives it (`valueCode`, `valueBoolean`, `valueInteger`, …), as it does for a
property of the code system itself and as `$expand` already did. Earlier
releases returned every such value except a Coding as `valueString`.

A code system may have codes of its own that differ only by case (`m` for
metre and `M` for mega, `pH` and `PH`) and still state `caseSensitive: false`,
or state nothing. HTS does not guess between them, whichever of the two the
code system does:

- a code is always found as written first, so `m` is metre and `M` is mega,
  in every operation, and a value set that lists only `m` does not contain
  `M`;
- a spelling that is not stored and matches exactly one stored code is that
  code (`ALPHA` for `Alpha`);
- a spelling that is not stored and matches several stored codes (`ph`) is
  not found: `$lookup` answers 404, `$validate-code` `result=false`, and a
  `compose` that writes it selects nothing.

**Cost.** A code is looked for as written first, so a case sensitive code
system and a code in the stored case take the statements they always took.
Only when that finds nothing, the code has a letter in it and the code system
is not case sensitive is the stored spelling looked up, through two index
lookups: the lower-case form in the unique `(system_id, code)` index, and a
partial index over the concepts whose code has an upper-case letter
(`idx_concepts_code_nocase` on SQLite, `idx_concepts_code_fold` on
PostgreSQL). Codes without an upper-case letter (SNOMED CT, RxNorm, NDC, the
numeric LOINC codes) are not in that index.

**Upgrading.** The index is created at the first start on a database that
does not have it. On a database with content this reads every concept once
and is logged (`Building the index for codes written in another case`, then
`Built the index …` with `elapsed_ms`); on PostgreSQL writes to `concepts`
wait while it is built. The expansions HTS stored for value sets are dropped
in the same transaction, since they were computed with exact comparison; they
are computed again on the next `$expand` of each value set. A start that is
interrupted does neither and the next start does both. Later starts do
nothing. An older `hts` binary still works on the database afterwards, but
the expansions it stores follow its exact-comparison rule and a newer binary
serves them as they are: do not let an older binary serve from the database
after the upgrade. The index holds every code with an upper-case letter, also
those of code systems that state `caseSensitive: true`.

Measured on a database where nearly every code has an upper-case letter (the
worst case): 0.2 s for 900,000 concepts and 1.6 s for 5.9 million on SQLite,
0.3 s and 1.7 s on PostgreSQL. The index takes about 30 bytes (SQLite) to 40
bytes (PostgreSQL) for each such code, and importing a code system made only
of such codes took about 10 % longer on SQLite.

**Imported terminologies.** The native importers state `caseSensitive` in the
CodeSystem they create where the publisher or the reference terminology server
states one: `true` for UCUM, DICOM and the HL7 v2 tables; `false` for
SNOMED CT, LOINC, ICD-10-CM, ICD-9-CM and the NUCC provider taxonomy. RxNorm,
NDC, MeSH and the NCI Thesaurus are stored without it. A terminology imported
by an earlier release has no `caseSensitive`; for the URLs above the value
listed here is used all the same, so UCUM stays case sensitive (`mm` and `Mm`
are different units) without importing it again.

### Expand a ValueSet

```bash
curl -X POST http://localhost:8090/ValueSet/\$expand \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "Parameters",
    "parameter": [
      {"name": "url", "valueUri": "http://hl7.org/fhir/ValueSet/observation-codes"}
    ]
  }'
```

Pagination is supported via `count` and `offset` parameters:

```bash
curl -X POST http://localhost:8090/ValueSet/\$expand \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "Parameters",
    "parameter": [
      {"name": "url",    "valueUri":    "http://hl7.org/fhir/ValueSet/observation-codes"},
      {"name": "count",  "valueInteger": 100},
      {"name": "offset", "valueInteger": 0}
    ]
  }'
```

#### Concept properties in an expansion

`contains[].property` is filled when properties are asked for, with the
repeatable `property` request parameter or with `ValueSet.compose.property`
(in an R4 value set, the
`http://hl7.org/fhir/5.0/StructureDefinition/extension-ValueSet.compose.property`
extension on `compose`). Either takes property codes or `*` for every property
the concepts have. Whatever is asked, a code that is not active carries a
`status` property: the stated one, or `inactive` / `deprecated` when the code
system only sets the `inactive` or `deprecated` flag. `expansion.property`
declares each property the expansion returns, with the `uri` of the
CodeSystem's declaration; a requested property the code system does not have
is not declared, and an expansion that returns no property has no
`expansion.property`.

#### Codes the code system does not have

A compose can list a code (`include[].concept[].code`), or select by the
hierarchy of a code (`is-a`, `is-not-a`, `descendent-of`, `child-of`,
`generalizes` or `descendent-leaf` on `concept`), that the code system does not
have. Such a value set is still expanded, with **200**: the code adds nothing,
and the expansion says so. `expansion.extension` carries an
[`expansion-issue`](http://hl7.org/fhir/StructureDefinition/expansion-issue)
that refers to a contained `OperationOutcome` with one `warning` for each such
code (`code-invalid`, tx-issue-type `invalid-code`, message id
`VALUESET_EXPANSION_INCLUDE_UNKNOWN_CODE` for a listed code and
`VALUESET_EXPANSION_FILTER_UNKNOWN_CODE` for the value of a filter). An
`is-not-a` on a code the code system does not have selects nothing, as `is-a`
does.

`ValueSet/$validate-code` of a code that is not in such a value set answers
`result=false` as for any code that is not in it, with one more `error` issue
(`invalid`, tx-issue-type `vs-invalid`, message id
`VALUESET_INVALID_FOR_VALIDATION`) that names the codes. This is for a value
set named by `url`; an inline `valueSet` is not checked.

A code in a code space the code system reserves (`codesystem-reservedCodeSpace`)
is not reported. The check is bounded, see [request limits](#request-limits).

#### Expansion parameters on the compose

A value set can declare expansion parameters on its `compose` with the
[`valueset-expansion-parameter`](http://hl7.org/fhir/StructureDefinition/valueset-expansion-parameter)
extension (a `name` and a `value`). They stand in for request parameters the
caller did not give:

- `system-version` (`url|version`) is the version of that code system for an
  include that names none. A `system-version` or `force-system-version` of the
  request for the same code system wins. It is echoed in
  `expansion.parameter`, as a `valueUri`, only when it decided the version of
  an include. On `$expand`.
- `versionsMatch` set to `true` makes every exclude apply whatever the version
  of the code system it names, a listed code included; `false` keeps an
  exclude to its version. On `$expand` and `ValueSet/$validate-code`.
- `useSupplement` names a supplement the value set needs, as the
  `valueset-supplement` extension does (see
  [CodeSystem supplements](#codesystem-supplements)): it is used and reported
  as `used-supplement`, not echoed as `useSupplement`, and one that is not
  stored fails the request with 404. On `$expand` and
  `ValueSet/$validate-code`.

At most 64 such extensions of one compose are read.

#### Text `filter` in the language asked for

A text `filter` is matched against the code and the display of the code
system. When the request asks for a language (`displayLanguage` or
`Accept-Language`) that the codes of the value set have designations in, and
that is not the code system's own language, the filter is matched against the
designations in that language instead, those of the supplements in use
included; a supplement that made a match is reported as `used-supplement`.
The first language of the request that the codes have is the one searched.

The matches are then returned as a flat list, and `expansion.total` counts
them. A request that asks for a tree (`hierarchical=true` or
`excludeNested=false`) is matched in the
code system's own language, as is a value set with more codes than
`HTS_MAX_EXPANSION_SIZE` or 10,000, whichever is less: searching another
language reads the whole value set and the designations of its codes.

#### Filters on `notSelectable`, `status`, `inactive` and `deprecated`

`compose.include.filter` on these four names follows the code system's
declarations, on both storage backends:

- A property the CodeSystem declares with the uri
  `http://hl7.org/fhir/concept-properties#<name>` is the standard one whatever
  code it has there (`notSelectable` declared as `abstract`, say). The whole
  uri has to match: a property of another namespace whose uri merely ends in
  `#status` or `#deprecated` (the `entityStatus` and `jiraDeprecated` of the
  HL7 work group code systems) is not the standard one. The one exception is
  `http://snomed.info/field/Concept.active`, the uri FHIR gives the `inactive`
  property of SNOMED CT. The standard code counts as well when the CodeSystem
  does not declare it. A property declared under the standard code with
  another uri is a property of its own: the filter compares its stored values.
  Such a `notSelectable` or `inactive` look-alike marks nothing `abstract` or
  `inactive`; a `status` look-alike still does, because the `inactive` flag of
  an expansion reads the property named `status` whatever its uri (#4217).
- `inactive` is true for a concept whose `inactive` property is `true` or whose
  `status` is `retired` or `inactive`. `deprecated` is true for a concept whose
  `deprecated` property is `true` or whose `status` is `deprecated`; a retired
  concept is not deprecated. Both always have a value, `true` or `false`.
- `status` is the stated status, else `inactive` or `deprecated` when the flag
  is set. `notSelectable` has a value only when stated.
- Operators: `=`, `in`, `not-in` and `exists` (`value` `true` or `false`,
  anything else is a `400`). A concept that has no value is selected only by
  `not-in` and by `exists` = `false`. Values are compared case-sensitively:
  `inactive = TRUE` selects nothing. An `in` or `not-in` list takes at most
  5,000 different values; a longer one is a `400`.

`exists` also works on any other property stored for the concepts.
`ValueSet/$validate-code` applies the same rules. A deprecated code stays
valid: the answer has a `DEPRECATED_CONCEPT_FOUND` warning and no `inactive`
parameter (for a concept deprecated by its `structuredefinition-standards-status`
extension and validated as a `coding`, the warning's `expression` is `Coding`,
as for an inactive code), and `status` = `deprecated` when that is the concept's status as
the expansion reports it (not when the concept states another status, or is
inactive by its `inactive` flag as well).

`activeOnly=true` and `excludeNotForUI=true` leave out the codes that
`inactive = true` and `notSelectable = true` select (see "What an expansion
counts" below), also from an include that has one of these filters: the
filter is applied first, and `total`, `count` and `offset` refer to what
remains.

### ValueSets that carry an expansion

A ValueSet can carry an expansion of its own (`ValueSet.expansion`), for example one a
publisher shipped because the code system is not freely available. HTS follows the rule of
the tx-ecosystem `stored-expansion` tests. It is the same for a ValueSet that was imported,
created over REST, sent as the `valueSet` parameter or supplied as a `tx-resource`, and on
both storage backends:

- **The compose wins when it can be used.** The stored expansion is used only when there is
  no `compose.include`, when a code system an include names is not on the server (no version
  of it is loaded), or when a value set an include imports cannot be found. A compose that
  can be expanded is expanded, and the stored expansion is ignored, even when it is stale.
- **The stored expansion is an expansion made with the parameters it records** in
  `expansion.parameter`. A parameter that is not recorded had its default.
- **Applied to it:** `count`, `offset`, `filter` (on code, display and designations),
  `activeOnly`, `excludeNotForUI` and `excludeNested`. A page (`count` / `offset`) is a flat
  list of codes, and `expansion.total` counts every code after the filters: both count
  codes, so an entry without a `code` (one that only groups the codes under it) is neither
  counted nor part of a flat list. `HTS_MAX_EXPANSION_SIZE` applies as for any expansion:
  a request without `count` that would return more codes is refused as `too-costly`, with
  or without an `offset`.
- **Has to match what it was made with:** `displayLanguage` (the recorded one, else
  `ValueSet.language`, else `en`; `en-US` matches `en`; a request that names no language is
  given the stored one), `includeDesignations`, `designation`, `property` (declared in
  `expansion.property`; `property=*` never matches), `useSupplement` (a recorded
  `used-supplement`), `excludePostCoordinated`, and `force-system-version` /
  `check-system-version` / `system-version` against the recorded `used-codesystem`. A
  version parameter for a code system the expansion has nothing from does not apply, and
  `system-version` does not apply where the compose fixes the version. A SNOMED CT edition
  URI matches every version of that edition.
- **Part of an expansion is not the value set:** a stored expansion with an `offset`, with a
  `total` above the number of its codes, with no `total` and as many codes as the `count` it
  records, or made with `activeOnly`, `excludeNotForUI` or a `filter` the request does not
  repeat.
- **When it cannot answer, the request is refused** with HTTP 400 and an OperationOutcome:
  issue code `not-supported`, `tx-issue-type` `vs-invalid`, and the message id
  `VALUESET_STORED_EXPANSION_PARAMETER`, `_MISSING`, `_VERSION` or `_PARTIAL`. An expansion
  made some other way is never returned in its place.

`ValueSet/$validate-code` uses the same rule, and checks only what decides membership (not
the language, designations, properties or supplements). The display and the inactive status
come from the code system when the server has it (stored, or supplied with the request as a
`tx-resource`), else from the stored expansion.

A ValueSet that imports such a value set (`compose.include[].valueSet`) is expanded from the
imported stored expansions as a flat list, with `used-valueset` for each import: the codes
that are in every import of one include, for all includes together. A compose that combines
such an import with a code system, with an import that is expanded from its compose, or with
an `exclude` is refused (`VALUESET_STORED_EXPANSION_IMPORT`). Only the imports of the value
set itself are looked at (not imports of imports).

What one request reads and holds for this is bounded:

- Every distinct value set is resolved once for the request and shared, however often it is
  referenced; a reference that repeats in an include, and an include that repeats another,
  add nothing.
- A compose that imports more than 256 different value sets is not looked into at all: it
  is expanded from its compose as before, and neither its own stored expansion nor those of
  its imports are used.
- Deciding how a value set is answered spends at most 256 lookups in the store for one
  request. A request that needs more is refused as `too-costly` (HTTP 422).
- The stored expansions that the imports of one value set are answered from may hold
  100,000 codes together, each import counted once. Above that the request is refused as
  `too-costly`.

A `CodeSystem` supplied as a `tx-resource` counts as one the server has: a compose over it can
be used, and is expanded in place of the stored expansion (see
[Code systems sent with a request](#code-systems-sent-with-a-request)).

### Code systems sent with a request

`TerminologyCapabilities` advertises `CodeSystemAsParameter`: a request may carry the code
systems it wants used as `tx-resource` parameters, without storing them. `$expand`,
`$validate-code` (CodeSystem and ValueSet), `$lookup`, `$subsumes` and
`$batch-validate-code` use them, on SQLite and PostgreSQL alike, for value sets that are sent
inline, sent as `tx-resource` or stored, and through the value sets those import. In a batch
(`POST /`) each entry carries its own; in `$batch-validate-code` they are the `tx-resource`
parameters of the batch, for all its validations.

```bash
curl -X POST http://localhost:8090/ValueSet/\$expand \
  -H "Content-Type: application/fhir+json" \
  -d '{"resourceType": "Parameters", "parameter": [
        {"name": "valueSet", "resource": {"resourceType": "ValueSet", "status": "active",
          "compose": {"include": [{"system": "http://example.org/cs"}]}}},
        {"name": "tx-resource", "resource": {"resourceType": "CodeSystem",
          "url": "http://example.org/cs", "version": "1.0.0", "content": "complete",
          "concept": [{"code": "a", "display": "Alpha"}]}}]}'
```

What a reference resolves to — the store answers for what it holds, and the request adds to
it:

- A supplied code system whose url **and** version the server has stored is not used: the
  stored one answers, as if it had not been sent, whether or not the two say the same. A
  request cannot redefine stored content, and a client that sends what the server already
  has gets the stored answers. (The tx-ecosystem IG lets a server reject a request that
  redefines a url and version; HTS does not reject it, because clients routinely send
  copies that differ only in representation.)
- `url|version` is otherwise the supplied code system with that url and version.
- `url` alone is the highest version the request supplies for that url and the server has
  not stored (the first on a tie), else what the store resolves it to. A stored version
  that is higher does not win over a version the request adds. The same goes for a version
  with a wildcard or a prefix (`1.x`, `1.0`): among the supplied versions it matches the
  highest is used, also when the server has stored a higher one that matches.
- One url and version supplied twice must be the same content; a request that uses a code
  system supplied twice with different content is refused (`400`).
- A supplement is resolved the same way: the version `useSupplement` names if the request
  supplies it, else the highest version supplied, and it is used unless the server has
  stored that supplement url and version. A supplied supplement that is used stands in
  for the stored versions of its url for the request; it is not merged with them.
- An instance operation (`/CodeSystem/{id}/$lookup`, …) addresses the stored resource.

Nothing is stored and nothing is remembered: the expansions the database computes for the
stored part are not written to its table of kept expansions either. The request is answered on response caches of
its own, which are dropped with it, so an answer computed from a supplied resource is never
served to another request, and a later request that supplies nothing gets exactly what it
got before. Requests that supply no code system are not affected at all: they take the same
path, run the same statements and use the same caches as before.

A value set that mixes supplied and stored code systems is one expansion: the clauses on
stored code systems are expanded by the database as a single value set (so a large stored
code system is still paged there), the clauses on supplied code systems in memory, and
`total`, `count` and `offset` cover both. The codes selected in memory before the first
stored clause come first, then the stored part, then the rest. Codes of a stored code system
that arrive through an imported value set which itself needs a supplied code system are
listed flat in a hierarchical expansion. `exclude` applies to the result of all the includes
together: it takes a code out whether the code came from the database, from a supplied code
system or through an imported value set.

A value set that needs a supplied code system is evaluated once for the request, however many
clauses import it, and its definition is read once and shared by all the codes validated against
it, without the expansion and the narrative it may carry. (When one of its filters can read the
[properties of a supplement](#compose-filters-on-a-supplements-properties), it is evaluated once
for each different set of such supplements that the value sets importing it ask for.) Value sets
that import each other are refused as the stored ones are (`422`, `Cyclic reference detected
between ValueSets`), and so is a chain of more than 8 imports that leads to a supplied code
system (`too-costly`).

Limits, all fixed. A request that exceeds one is refused as `too-costly` (HTTP 422):

| What | Limit |
|---|---|
| `tx-resource` CodeSystems (supplements included) in one request | 256 |
| Concepts in all of them together, at any nesting level | 100,000 |
| Concept properties in all of them together | 200,000 |
| Concept designations in all of them together | 200,000 |
| Concept visits spent answering from them (filters, hierarchy steps, codes listed; every mention of a value set in a compose counts as 100, whatever it brings in) | 2,000,000 |
| JSON values of the value set definitions, and codes of the value sets evaluated, kept until the request is answered | 1,000,000 |
| Reads of the store made on their behalf (which versions of a supplied url it holds, reading stored value sets, expanding the stored part) | 64 |
| Requests that supply more than 10,000 concepts, properties and designations together, answered at once | 4 |

The last one is not refused as `too-costly`: a fifth such request waits up to 5 seconds for one
of the four to finish and is then answered `503` with `Retry-After: 5` and an OperationOutcome
`throttled`. What a request supplies is copied into memory for the time of the request (about
as much again as reading its body takes), so the large ones are held a few at a time.

The bytes are bounded by `HTS_MAX_BODY_SIZE`, the nesting depth of concepts by the JSON
parser (127 levels of JSON, about 60 of concepts), and the size of an expansion by
`HTS_MAX_EXPANSION_SIZE` as for stored code systems. No transitive closure is built for a
supplied code system: `is-a`, `descendent-of`, `generalizes` and `$subsumes` walk its edges,
each concept once. The work is done on threads that serve no other request, and ends when the
client goes away.

`ValueSet/$validate-code` against a **stored** value set (addressed by `url` or id) that uses a
supplied code system follows the rules it follows when the code system is stored: the
version of a coding, `system-version`, `force-system-version`, `check-system-version`,
`abstract`, `activeOnly`, `inferSystem` and every coding of a `codeableConcept` count, and the
answer is worded the same. A value set (or a request) that pins a version the server has
stored is answered from the store. The value set is not expanded into an answer, so
`HTS_MAX_EXPANSION_SIZE` does not apply, and `$batch-validate-code` evaluates it once for all
its codes. A value set sent **inline** (`valueSet`) or as a `tx-resource` keeps the path such
value sets have without supplied code systems: it is expanded and the code looked for in the
expansion, with fewer checks (the version of a coding and the version parameters among them).
That expansion is made once for all the codes of a batch that name the same value set.
Where an exact `$validate-code` answer matters, store the value set.

Not supported for a supplied code system: `$translate` (a ConceptMap target is checked
against stored code systems only), ECL `constraint` filters, SNOMED CT expressions, the
cross-version designation fallback of `$lookup`, the `date` parameter (it still selects among
stored value sets), its reserved code spaces (the expressions of a `codesystem-reservedCodeSpace` extension in a supplied code
system are not run: only stored code systems reserve code spaces), and a `codeSystem`
parameter (only `tx-resource` is read). A compose filter with an operator the server does
not evaluate for a supplied code system, `constraint` included, is refused, not silently
empty. `$closure` keeps
its own use of `tx-resource` (see [Concept Hierarchy](#concept-hierarchy)).

### Expand a VCL expression

A [VCL](https://build.fhir.org/ig/FHIR/ig-guidance/vcl.html) expression is passed as the implicit ValueSet URL `http://fhir.org/VCL?v1=<percent-encoded expression>` in the `url` parameter. HTS translates it to a `ValueSet.compose` and evaluates it like an inline ValueSet, on SQLite and PostgreSQL. The expression below is `(http://snomed.info/sct)<<404684003 - (http://snomed.info/sct)<<64572001`:

```bash
curl -G http://localhost:8090/ValueSet/\$expand \
  --data-urlencode 'url=http://fhir.org/VCL?v1=%28http%3A%2F%2Fsnomed.info%2Fsct%29%3C%3C404684003%20-%20%28http%3A%2F%2Fsnomed.info%2Fsct%29%3C%3C64572001' \
  --data-urlencode 'count=20'
```

`$validate-code` (and `$batch-validate-code` with a batch-level `url`) accept the same URL.

- `v1` is percent-decoded once; the whole `url` value must be encoded by the client.
- Only one operator kind per nesting level (`A,B;C` is an error); use parentheses.
- `(system)<<code` (hierarchy operator without a property) is accepted as `concept<<code`.
- Supported: `*`, `=`, `<<`, `~<<`, `<`, `<!`, `>>`, `/` (regex), `^{a,b}` / `~^{a,b}`, `^(valueSet)`, `;` `,` `-`, grouping. Parsed but answered with 501: `!!<`, `?`, `.` (of), `^{filter…}`, `prop^URI`.
- Malformed VCL returns 400 with an `OperationOutcome` naming the 1-based position.
- Limits on the expression: 64 KiB (measured after percent-decoding; the `url` value itself may be up to three times that), 32 nesting levels, a 2048-byte code system URI.
- Limits on the ValueSet it produces (400 beyond): 1000 `include` plus `exclude` entries, 64 `contained` groups, 256 `valueSet` references. An intersection (`,`) is flattened into `include` entries while that stays within 64 entries and 64 filters plus `^(valueSet)` each; otherwise its operands are evaluated through `contained` groups. Operands without a code system then take the only one the others name, provided one of those operands lies wholly in it (`(system)a;^(valueSet)` does not); otherwise the answer is 400.
- `$validate-code` over very large sets returns 422 `too-costly`.

### Request Limits

These apply to any `compose`, whether it comes from VCL, an inline ValueSet or a stored one:

- Evaluating one ValueSet may read at most `HTS_MAX_COMPOSE_ROWS` rows (default 3,000,000) across its `include`, `exclude` and referenced value sets; beyond that the answer is 422 `too-costly`, with or without `count`. The set read for each `filter` counts, not only what is left once all of them are combined, and a clause that matches nothing counts as one row.
- A value set referenced several times in one evaluation is read, and counted, once. The one exception: when a filter in it, or in a value set it imports, is on a property that a stored supplement declares, it is evaluated once for each different selection of such supplements asked for where it is referenced. The rows its later uses add are held to the same number separately.
- Those selections can multiply with each level of imports, so one request may spend at most 5,000 reads on evaluating value sets again for another selection; beyond that the answer is 422 `too-costly`. Each repeated evaluation counts as one read, and so does each set read for it (for a `filter`, a clause or a reference), however few rows it has. The first evaluation of a value set does not count, nor does the reuse of one. The bound is fixed: `HTS_MAX_COMPOSE_ROWS` does not change it. A request past it needs value sets that ask for fewer different supplements. For a value set that uses a code system supplied with the request, the value sets it imports may be evaluated separately; a value set that several of those evaluations read then counts as evaluated again from the second one on.
- `$validate-code` and `$batch-validate-code` may evaluate several value sets for one request. Together they may read 10 times `HTS_MAX_COMPOSE_ROWS`. A stored ValueSet that several of them use is loaded and counted once per request, as long as those kept for the request hold at most `HTS_MAX_COMPOSE_ROWS` rows together.
- `$batch-validate-code` evaluates the ValueSet of the batch once for all the items that use it. When that is too costly, each of those items reports it (issue code `too-costly`); an item with a `url` or `valueSet` of its own is still answered, until the total above is spent.

On PostgreSQL evaluated value sets are kept in memory, so that later pages and text filters over the same set do not evaluate it again. `HTS_EXPANSION_CACHE_BYTES` bounds that memory, and one set may take half of it; `HTS_MAX_COMPOSE_ROWS` does not change it. All callers share this memory: one that expands many or large sets can displace the sets of others, whose next request is then slower but gets the same answer. A text `filter` over a flat set of more than 10,000 codes, kept or not, runs in one of 8 slots of its own; one that finds no free slot within 5 seconds is answered 503 with `Retry-After`. The filter of a tree runs in the slot of its expansion instead.

#### What an expansion counts

`expansion.total` is the number of codes in the expansion that was asked
for, and `count` / `offset` page through that same list:

- A code that two includes both bring in is listed, and counted, once.
- An include that lists codes (`compose.include.concept`) contributes those
  codes and no others: an abstract code does not bring its children with it.
- `activeOnly=true` (or a value set with `compose.inactive: false`) leaves
  the inactive codes out, and `excludeNotForUI=true` leaves the abstract
  (`notSelectable`) codes out. They are left out before the expansion is
  counted and paged, so `total` does not count them, a page is never shorter
  than `count` because of them, and `count=0` returns the same total as the
  full expansion. In a nested expansion the children of a code that was
  left out stay, at the level where it stood.
- A designation that states no language is returned with the language of its
  code system (`CodeSystem.language`), when the code system has one.
- `activeOnly` and `excludeNotForUI` are read from a GET query string as well
  as from a POST `Parameters` body (`activeOnly=true` on a GET used to be
  ignored).
- A value set that names more than one version of a code system lists a code
  once per version, paged or not.

The first restricted request for a value set reads the flags of all its
codes once; the restricted list is then kept in memory next to the
unrestricted one, so later pages cost the same as unrestricted pages.

### Check Concept Hierarchy

```bash
# Does 73211009 (Diabetes mellitus) subsume 44054006 (Type 2 diabetes)?
curl -X POST http://localhost:8090/CodeSystem/\$subsumes \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "Parameters",
    "parameter": [
      {"name": "system",  "valueUri":  "http://snomed.info/sct"},
      {"name": "codeA",   "valueCode": "73211009"},
      {"name": "codeB",   "valueCode": "44054006"}
    ]
  }'
```

Returns one of: `equivalent`, `subsumes`, `subsumed-by`, or `not-subsumed`.

`$subsumes` does not answer from every code system:

| Request | Answer |
|---|---|
| A code the code system does not have | `400`, issue `code-invalid` with the `invalid-code` terminology issue type. The text names the code and the code system, `expression` names the parameter (`codeA`, `codeB`, `codingA` or `codingB`; `codeA` when both are unknown) |
| A code system whose `hierarchyMeaning` is `part-of`, `grouped-by` or `classified-with` | `400`, issue `not-supported`, whatever the two codes are. Only an `is-a` hierarchy states subsumption; a code system that states no meaning is taken as `is-a` |
| No `system`, or a `codingA` / `codingB` without one | `400`, issue `invalid` with the `invalid-data` issue type |
| A code system (or a version of it) that is not stored | `404`, issue `not-found` |

### Concept Hierarchy

A code system states which concept is above which in three ways, and HTS
reads them as one hierarchy:

- concepts nested in a concept (`CodeSystem.concept.concept`);
- a **parent property** on the child, with the code of the parent as its value;
- a **child property** on the parent, with the code of the child as its value.

A property is a parent or child property when the code system declares it
(`CodeSystem.property`) with the uri
`http://hl7.org/fhir/concept-properties#parent` or `…#child`, under whatever
code: the HL7 v3 code systems name theirs `subsumedBy`. A property whose code
is literally `parent` or `child` counts too when the code system does not
declare it. A `child` code that is declared with any other uri is another
property and states no edge. A `parent` code that is declared with another
uri still states the parent, as in earlier releases, unless that uri is the
child one (#4287 is about treating it as `child` is treated). Only values of
type `code` state an edge.

- A concept may have several parents, by any mix of the three ways. Everything
  that reads the hierarchy follows every parent.
- A cycle (two concepts that each name the other as parent) is kept as stated.
  Its members are ancestors and descendants of each other, so `$subsumes`
  answers `subsumes` for them either way round. The server logs a warning with
  the code system and some of the codes when it builds the closure. A concept
  is never its own `descendent-of`.
- In a code system that is not case sensitive (`caseSensitive` absent or
  `false`), a property value that is no code as written names the concept
  whose code is the same ignoring case. When several codes are, it names
  none of them, as for a code in a request (see
  [Code systems that are not case sensitive](#code-systems-that-are-not-case-sensitive)).
- A concept of a code system without any hierarchy is within itself: `is-a X`
  selects `X`, `is-not-a X` everything else.

`$subsumes`, `$closure`, `$lookup` (`parent` and `child` properties, each
concept once), the implicit value sets (`?fhir_vs=isa/<code>`), nested
`$expand` output and these `ValueSet.compose` filter operators on `concept`
all read that one hierarchy, with the same answers on SQLite and PostgreSQL:

| Operator | Selects |
|---|---|
| `is-a` | the concept and everything below it |
| `descendent-of` | everything below it, not the concept |
| `is-not-a` | everything that `is-a` does not select |
| `child-of` | its direct children |
| `descendent-leaf` | what is below it and has no children itself |
| `generalizes` | the concept and everything above it |
| `in` / `not-in` | the listed codes / all others |

The edges are written when a code system is imported or written, and the
transitive closure is stored with them, for every code system that has
concepts. A database written by an earlier release is brought up to date at
the first start: the edges of parent and child properties under other codes
than `parent` are added once, read through the property index, so a code
system that has no such property (SNOMED CT, LOINC, RxNorm) is not read; and
a closure is built for each code system that has none. Both steps are
transactions that leave nothing behind when interrupted, each is logged with
the time it took, and on PostgreSQL servers starting together do them one
after the other: the second finds the work done. The server does not listen
until both are done.

What that first start costs is set by the closures it builds. A closure has
one row for every pair of a concept and one of its ancestors, and one for
each concept with itself, so its size follows from the shape of the
hierarchy and not from the size of the code system:

| Code system | Concepts | Closure rows | Closure stored | Built in |
|---|---|---|---|---|
| Flat, 5,000,000 concepts | 5,000,000 | 5,000,000 | 0.8 GB | 8 s |
| Two parents per concept, 6 levels | 1,111,110 | 18,956,910 | 2.5 GB | 72 s |
| One chain, each concept under the one before | 6,000 | 18,003,000 | 2.7 GB | 38 s |
| The same chain, twice as long | 12,000 | 72,006,000 | 11.2 GB | 232 s |

The times are those of the first start after an upgrade on SQLite, on one
developer machine, release build; a later start takes as long as before the
upgrade. SNOMED CT, with about 20 million rows, is not in the table because
its closure was built when it was imported and is not built again. A row
takes 130 to 160 bytes with its indexes, and
while a closure is written SQLite's write-ahead log can grow by as much
again, so allow twice the size on disk for that start. A flat code system
costs a row per concept; the cost of a hierarchy grows with its depth and
with the number of parents per concept.

The [limit on a closure](#hierarchy-closure-limit) applies to this step as to
a write. A stored code system that was loaded with `hts import` or
`POST /import` and whose properties state a hierarchy of more than 200,000,000
pairs gets its edges and no closure. One that was written with `POST` or `PUT`
is held to the limit of those requests, 1,000,000 pairs, so a resource that an
earlier release accepted without reading its hierarchy cannot hold up a start:
it is measured, which takes well under a second, and not built. In both cases
the server logs an error that names the code system and starts, later starts
do not measure it again, and the requests that need its closure are refused as
described there; the code system keeps the closure rows it had, which nothing
reads while it is refused. Importing it again with `hts import` or
`POST /import` builds the closure under the higher limit.

### Translate a Code

```bash
curl -X POST http://localhost:8090/ConceptMap/\$translate \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "Parameters",
    "parameter": [
      {"name": "url",    "valueUri":  "http://example.org/fhir/ConceptMap/icd-to-snomed"},
      {"name": "code",   "valueCode": "J06.9"},
      {"name": "system", "valueUri":  "http://hl7.org/fhir/sid/icd-10"}
    ]
  }'
```

The request is read in the R4 and in the R5 spelling, whichever FHIR version the server is built for:

| | R4 | R5 |
|---|---|---|
| The concept to translate | `code` + `system`, `coding`, `codeableConcept` | `sourceCode` + `sourceSystem` (or `system`), `sourceCoding`, `sourceCodeableConcept` |
| The code system wanted | `targetsystem` | `targetSystem` |
| The value set the concept is in, and the one the targets have to be in | `source`, `target` | `sourceScope`, `targetScope` |
| What maps *to* a concept | `reverse` = true, which makes the concept above a target concept | `targetCode` + `targetSystem`, `targetCoding`, `targetCodeableConcept` |
| The map | `url` (may be `url\|version`), `conceptMapVersion` | the same |

A server built for R5 refuses `reverse` with `400` and an OperationOutcome `not-supported`: R5 does not define it. Every coding of a CodeableConcept is translated (at most 20), and `result` is true when any of them was. A `code` needs its code system; only a request that names its map may leave it out, and the map's groups then say which code system the code is in. A request that names a source and a target concept is refused (`400`).

The answer is a `Parameters` resource:

| Parameter | |
|---|---|
| `result` | true when at least one match is a translation. A match that says "not related" (`not-related-to`; R4 `disjoint`) or "no mapping" is returned and is not one |
| `message` | why there is no translation |
| `match` | one per mapping, with the parts below |
| `error` | one per target code that is not a code of its code system (the match is still returned as the map states it) |
| `used-conceptmap` | each map (`url\|version`) a returned match came through by `unmapped.mode = other-map` |
| `issues` | an OperationOutcome saying why the map the request named gives no translation (below) |

| Part of `match` | |
|---|---|
| `concept` | the target Coding. `display` only where the map gives one (`unmapped.display`) |
| `noMap` | `true`, in place of `concept`, where the map says the code has no mapping (R5 `noMap`, an R4 target with `unmatched`) |
| `relationship` (R5) / `equivalence` (R4) | the map's relationship in the vocabulary of the version served, whichever the map was written in: an R5 `source-is-narrower-than-target` is `wider` on an R4 server, an R4 `subsumes` is `source-is-narrower-than-target` on an R5 server |
| `originMap` | the map the translation entered, as `url\|version`. With `other-map` this is the map that deferred, not the one that supplied the code. An R4 server repeats it as `source` |
| `sourceConcept` | the source Coding of the mapping: the concept translated, or in a reverse translation the concept that maps to the one asked for |
| `sourceComment`, `targetComment` | the map's comments on the element and on the target |
| `dependsOn`, `product` | as the map has them. R5: parts `attribute` and `value`; R4: parts `element` and `concept` |
| `note` | the target could not be checked: its code system is not stored here |

A reverse translation returns the mapping the same way round: `concept` is the target that was asked for and `sourceConcept` the answer.

**Scope.** A map applies to a code only when the code is in its `sourceScope` (R4 `source[x]`), whether the server chose the map or the request named it; in reverse it is the `targetScope`. A scope value set this server cannot evaluate does not limit the map. A group that has no element for the code falls back to its `unmapped`: `fixed` (a code, or every code of a value set), `use-source-code` (R4 `provided`), or `other-map`, followed up to 8 maps deep. A target or an element may name a value set in place of a code; value sets of more than 1000 codes are not used.

**A named map that gives no translation** is an answer, not an error: `200`, `result` false, and one `issues` entry with the reason. A map this server does not hold used to be a `404`.

| `operationoutcome-message-id` | `tx-issue-type` | Reason |
|---|---|---|
| `TRANSLATE_CONCEPTMAP_UNKNOWN` | `not-found` | the map (at that version) is not stored |
| `TRANSLATE_CONCEPTMAP_SOURCE_SCOPE` | `not-in-vs` | the code is not in the map's source scope |
| `TRANSLATE_CONCEPTMAP_NO_GROUP` | `code-rule` | the map has no group from the code's system to the target asked for |
| `TRANSLATE_CONCEPTMAP_TARGET_SCOPE` | `not-in-vs` | the map's targets for the code are outside the target scope asked for |
| `TRANSLATE_CONCEPTMAP_NO_MAPPING` | `code-rule` | the groups that apply have no mapping for the code |

Without `url` no `issues` are reported: which maps the server considers is its own business.

**Maps and order.** With `url`, only that ConceptMap answers. Without `url`, HTS searches every stored ConceptMap, then keeps only the matches from the maps with the strongest authority rank among those that matched (see [ig-publisher-compatibility.md §2a](docs/ig-publisher-compatibility.md)). If a map from the package that owns its canonical URL matches, or one a native importer wrote from the publisher's own distribution (the SNOMED CT association-refset maps), maps of unknown provenance (`POST /import`, CRUD writes, CLI bundles) do not add targets to the answer. If only maps of unknown provenance match, they all answer. A map stored before ConceptMaps had a rank counts as unknown. Among the maps that apply, one that has an element for the code answers before any that only has an `unmapped` fallback, and a map that another one defers to is not asked a second time. Matches come in the order of the map URLs (bytewise), then of the elements in the map, on SQLite and PostgreSQL alike.

**Storage.** `$translate` reads `concept_map_groups` (one row per group: systems, versions, `unmapped`) and `concept_map_elements`, whose `extra` column (JSON) holds what a row has besides its codes. A database written by an earlier HTS gets both when a server opens it: each stored ConceptMap is indexed again from its resource, once, and `concept_maps.groups_indexed` records it.

**Limits** (fixed). They are the request's: the codings of a CodeableConcept share them, and a coding that repeats an earlier one is translated once. One request checks its concepts against the scopes of at most 50 maps, follows at most 20 `other-map` references, expands at most 20 value sets, checks at most 50 targets against a target scope and validates targets in at most 20 code systems; what these limits leave out is said in `message` or in a `note`, except as noted below. Other limits refuse the whole request. A CodeableConcept with more than 20 codings is a `400`. These are a `422` with code `too-costly`: more than 1000 matches in the request, counted before the target scope is applied, so a target scope does not avoid it; more than 50,000 mappings read for one code, counted before the maps of weaker authority are dropped and whatever the `targetSystem`; more than 8 MiB of match content (`dependsOn`, `product` and so on) in the request, whether or not some codings are answered from a cache: one coding is held to it before the target scope is applied, and the codings together by what the target scope leaves; and more than 10,000 ConceptMap groups read. Two things are not reported: of the targets their code system does not list, only the first 20 are validated, and the rest are returned as the map gives them; and when one coding of a CodeableConcept is translated, the messages about codings that were not are left out. That a value set cannot be evaluated (a `target` or a map scope that is not stored, say) is found out once a request, not once per code. A map scope that cannot be evaluated limits nothing and is not counted among the 50. When a concept meets more than 4 maps with a scope, one statement tells which of the scopes resolve to a value set at all (a stored value set, or the `valueSet` of a stored code system); a scope that does not is not looked up, because the lookup could only fail, so the answer does not depend on what the request looked up before.

**Groups.** A ConceptMap may have several groups for the same two code systems that differ in the version of one of them (`group.source` / `group.target` with `|version`; R4 `sourceVersion` / `targetVersion`). Each is stored and used on its own: its elements, its `unmapped`, and the version a request has to ask for.

**Upgrade.** The first start on a database written by an earlier HTS logs how many ConceptMaps it indexes, and its progress every 500 maps; the server answers when it is done. Memory during that start follows the largest stored ConceptMap, whose resource is parsed again (about twice the normal footprint with a 24 MB map). A start that is interrupted resumes where it stopped. If an earlier HTS binary runs against the upgraded database (a rollback), it works, but a ConceptMap it writes is not indexed again when the new binary returns: import such a map again.

The rank is compared across every map that matches the request, whatever its target code system. For example, an inactive SNOMED CT code that an association refset maps to its replacement is answered by that refset alone, and a local map from the same code to another code system is left out. Pass `targetSystem` (or `url`) to get the local map's targets.

### Create a CodeSystem

```bash
curl -X POST http://localhost:8090/CodeSystem \
  -H "Content-Type: application/fhir+json" \
  -d '{
    "resourceType": "CodeSystem",
    "url": "http://example.org/cs/colors",
    "name": "Colors",
    "status": "active",
    "content": "complete",
    "concept": [
      {"code": "red",  "display": "Red"},
      {"code": "blue", "display": "Blue"}
    ]
  }'
```

PUT automatically re-indexes the new concept set into the normalized tables. DELETE cascades to all concept, hierarchy, property, and designation rows via SQL `ON DELETE CASCADE`.

## HFS Integration

Set `HFS_TERMINOLOGY_SERVER` on the HFS process to delegate terminology operations to a running HTS instance:

```bash
# Start HTS
HTS_DATABASE_URL=./data/hts.db cargo run --bin hts

# Start HFS with HTS delegation
HFS_TERMINOLOGY_SERVER=http://localhost:8090 cargo run --bin hfs
```

HFS propagates the URL to its embedded FHIRPath engine as `FHIRPATH_TERMINOLOGY_SERVER`, enabling:

| Feature | Delegation |
|---------|-----------|
| FHIR search `:in` modifier | `POST /ValueSet/$expand` - expands the ValueSet, then filters results |
| FHIR search `:below` / `:above` on a `system\|code` value | `POST /ValueSet/$expand` - expands the code hierarchy, then filters results |
| FHIR search `:not-in` modifier | Not implemented: answered `501 Not Implemented` |
| FHIRPath `memberOf()` | `POST /ValueSet/$validate-code` |
| FHIRPath `subsumes()` | `POST /CodeSystem/$subsumes` |
| `CodeSystem/$lookup`, `$validate-code`, `$subsumes`, `ValueSet/$expand`, `$validate-code`, `ConceptMap/$translate` on HFS | The same operation; the answer is passed back ([details](../rest/README.md#terminology-operations)) |

Without `HFS_TERMINOLOGY_SERVER`, these features fail with a clear error naming the variable to set — the search modifiers and the forwarded operations return `501 Not Implemented`, and the FHIRPath functions raise an evaluation error. They deliberately do not fall back to a public terminology server or to a silent `false`, because both would send codes to a server the operator never chose, or quietly produce wrong answers.

When HTS is set but a search expansion fails, HFS answers according to the request's `Prefer: handling` (#3466); a search entry in a batch or transaction Bundle follows the Bundle request's. With `Prefer: handling=strict` the search fails with an OperationOutcome: `400` when HTS answers `404` (unknown ValueSet) or another `4xx`, `422` when it answers `422` (an expansion above `HTS_MAX_EXPANSION_SIZE`, default 3500, with issue code `too-costly`, or for example a circular ValueSet reference), `501` when it answers `501`, and `503` (with `Retry-After`) when HTS cannot be reached, answers `401`, `403`, `429` or another `5xx`, or answers something that is not an expansion. Under lenient handling (the default) the parameter is dropped and the first searchset page reports it in a `search.mode = outcome` warning entry; a `_summary=count` answer has no entries to carry it, so count with `handling=strict` when an over-count matters. An expansion with no codes is not a failure: the parameter then matches nothing. See [helios-rest](../rest/README.md) for the full search behavior, including chained and `_has` parameters.

## Terminology Support

HTS is the engine - terminology data is not bundled. Each terminology has its own license, and you must obtain the data from its issuing authority before importing it.

> **Note:** HTS has no licensing cost. The data you load is governed by each terminology's own license - make sure you've accepted the relevant terms before importing.

---

### HL7 FHIR Core Terminology (THO)

Published by [HL7 International](https://www.hl7.org) under the [HL7 FHIR License](https://build.fhir.org/license.html). Free to use and redistribute with attribution. Includes all HL7-defined CodeSystems and ValueSets, HL7 v2/v3 vocabulary, CVX vaccine codes, and UCUM units.

```bash
hts import ./hl7.terminology.r4-6.0.0.tgz
```

Packages for R4, R4B, R5, and R6 are available at [terminology.hl7.org/en/downloads.html](https://terminology.hl7.org/en/downloads.html).

**Required attribution when redistributing:**
```
This product includes content from HL7 Terminology (THO).
Copyright © Health Level Seven International. Licensed under the HL7 FHIR License.
```

---

### ICD-10-CM

Produced by the [U.S. CDC / NCHS](https://www.cdc.gov/nchs/icd/icd-10-cm/index.html). A US federal government work - public domain, no license or registration required. Updated annually (effective October 1).

Download `icd10cm_tabular_YYYY.xml` from the [CDC ICD-10-CM files page](https://www.cdc.gov/nchs/icd/icd-10-cm/files.html) or the [CMS ICD-10 page](https://www.cms.gov/medicare/coding-billing/icd-10-codes).

```bash
hts import ./icd10cm_tabular_2026.xml
```

> **ICD-10-CM vs WHO ICD-10:** HTS imports ICD-10-CM (the US clinical modification, public domain). The WHO's ICD-10 is a separate, restricted publication.

---

### ICD-9-CM

Produced by the [U.S. NCHS / CMS](https://www.cms.gov/medicare/coding-billing/icd-10-codes/icd-9-cm-diagnosis-procedure-codes-abbreviated-and-full-code-titles). A US federal government work - public domain, no license or registration required. **Retired October 1, 2015** (replaced by ICD-10-CM); use for historical data and legacy EHR migration only.

Download the pipe-delimited code files (`CMS32_DESC_LONG_DX.txt` or similar) from the [CMS ICD-9-CM archive](https://www.cms.gov/medicare/coding-billing/icd-10-codes/icd-9-cm-diagnosis-procedure-codes-abbreviated-and-full-code-titles).

```bash
# From a raw pipe-delimited text file (--format required; .txt is ambiguous)
hts import ./CMS32_DESC_LONG_DX.txt --format icd9-cm

# From a ZIP containing the text file (auto-detected if file is named *_DESC_LONG_DX*.txt)
hts import ./ICD9CM_2015.zip --format icd9-cm
```

Codes are stored with decimal points (`001.0`, `E800.0`). Hierarchy is inferred from code structure - 3-digit categories are top-level, subcategories hang beneath them. No chapter groupers are imported (CMS flat files do not include them).

---

### SNOMED CT

Owned by [SNOMED International](https://www.snomed.org) and licensed under the [SNOMED Affiliate License](https://www.snomed.org/licensing). Free in the US and ~50 member countries; paid elsewhere.

**How to get it:**
- **United States:** Register at [nlm.nih.gov/healthit/snomedct](https://www.nlm.nih.gov/healthit/snomedct/index.html)
- **Other member countries:** Register via [MLDS](https://mlds.ihtsdotools.org/) or your [National Release Center](https://www.snomed.org/snomed-ct/get-snomed)

Download the **Snapshot** ZIP (not Full or Delta) - it contains the current state of all concepts without historical versions. A ZIP that also contains Full or Delta files is fine: the Snapshot files are used. A ZIP without Snapshot files is refused: from Full files, retired relationships would be imported as current, and Delta files hold only what changed in the release.

```bash
hts import ./SnomedCT_InternationalRF2_PRODUCTION_20250901T120000Z.zip --format snomed-rf2
```

For large imports, add `--batch-size 200 --verbose` to monitor progress.

Descriptions in **all languages** present in the archive (including the
per-language Description files shipped by national extensions, e.g.
`sct2_Description_Snapshot-de_*.txt`) are imported as FHIR
`concept.designation` entries tagged with the RF2 language code and a `use`
Coding carrying the SNOMED description type (FSN / synonym). Language
reference sets — every one in the archive, not just the English ones — are
used to pick the preferred synonym for the concept `display` (US English
first, then GB English) and to add `preferredForLanguage` designations for
each refset-preferred synonym: one tagged with its bare RF2 language code,
plus a BCP-47 dialect-tagged copy (`en-US`, `en-GB`, `da-DK`, `fr-CA`,
`nl-BE`, `sv-SE`, …) when the refset is one of the published
national-edition language refsets. `$lookup`, `$expand`, and
`$validate-code` resolve these via the `displayLanguage` parameter or the
`Accept-Language` HTTP header. Language matching is BCP-47-aware: a tag is
ranked against stored designations in the preference order **exact
(`es-ES`) → separator-insensitive (`esES`) → same primary language (`es`, or
any regional sibling such as `es-AR`/`es-MX`, all equal-preference)**. So a
request for `de-DE` (what a browser typically sends) finds designations
tagged `de`, and a request for `fr` accepts `fr-CA`; when an exact `es-ES`
designation exists it is preferred over `es`/`es-MX`.

In a `$lookup` answer the language applies to `display` and to the
`description` of each `parent` and `child` property, which is the display of
the code it names. The code system's own display stays in the answer as a
designation in the code system's language.

The `designation` parameter of `$expand` limits the designations returned
and is a token. `urn:ietf:bcp:47|es` and the bare `es` both select the
designations in that language, which is matched as written here (`de` does
not select `de-CH`). `<system>|<code>` selects a designation `use`, and a
bare code also selects that use code in any system.

To import only a subset of the available languages (cutting designation
volume and import time), pass `--languages` (or set `HTS_IMPORT_LANGUAGES`
for the server bootstrap), e.g. `--languages de,fr-FR`. Selection follows the
same precedence on a **best-tier** basis: for each requested tag only the
best-ranked available languages are kept. A specific `es-ES` therefore imports
**only** `es-ES` (excluding `es-AR`/`es-MX`), while a bare `es` — which can only
reach the primary-language tier — imports every `es-*` variant. Excluded
per-language Description and Language-refset files are skipped without being
parsed; English is always retained because display selection depends on it:

```bash
curl -X POST http://localhost:8090/CodeSystem/\$lookup \
  -H "Content-Type: application/fhir+json" \
  -H "Accept-Language: de" \
  -d '{"resourceType":"Parameters","parameter":[{"name":"system","valueUri":"http://snomed.info/sct"},{"name":"code","valueCode":"22298006"}]}'
```

#### Editions and releases

Each SNOMED CT import is stored as its own version, named by its SNOMED CT
version URI `http://snomed.info/sct/{module}/version/{YYYYMMDD}`. The
International Edition, national editions, and several releases of each are
kept side by side, even when two editions share a release date.

HTS reads the edition from the archive's Module Dependency reference set. The
edition is the most dependent extension module, for example `83821000000107`
for the UK Edition and `11000274103` for the German Edition. A module that only
accompanies a published edition, such as the ICD-10-CM map module of the US
Edition, is not taken for the edition. If the reference set is missing, names
no extension module or leaves several, the extension module that owns the most
active concepts and descriptions is taken, with preference for the published
editions. A release without extension content is the International Edition
(`900000000000207008`), whatever its files are called.

The published editions that HTS knows are listed in `src/snomed_edition.rs`.
An edition that is not listed is detected too. Check it with `--dry-run` if its
release carries further modules of the same publisher.

Some publishers release only an extension, to be used together with an
International release. The `SnomedCT_SpanishRelease-es` package is one: it has
two concepts of its own, and its Spanish terms describe concepts that the
archive does not hold. Name the archive of the base release with `--base`:

```bash
hts import ./SnomedCT_SpanishRelease-es_PRODUCTION_20261110T120000Z.zip \
  --base ./SnomedCT_InternationalRF2_PRODUCTION_20261001T120000Z.zip \
  --format snomed-rf2
```

The two are merged and stored as one complete edition, under the module and
the release date of the extension; the Spanish one becomes
`http://snomed.info/sct/449081005/version/20261110`. Of a component that both
archives hold, the row with the later `effectiveTime` counts, so an extension
can retire or change content of its base. HTS logs a warning when the base is
not the International release that the extension names in its module
dependencies. The merged edition is a full copy: the
Spanish one takes about 3.9 GB in SQLite, and its import peaks at about 3.6 GB
of memory.

An extension imported without its base is stored with a warning, and holds only
its own concepts. `--base` works for a single archive. The server's bootstrap
directory and directory imports do not merge archives: leave the extension out
of them, and import it with `hts import`.

Run the import with `--dry-run` to see the version it would store. If the
edition is wrong, give the module SCTID with `--edition`. For a directory, give
it per archive:

```bash
hts import ./SnomedCT_GermanyEditionRF2_PRODUCTION_20251115T120000Z.zip \
  --format snomed-rf2 --edition 11000274103

hts import ./snomed-archives/ --edition uk.zip=83821000000107,es.zip=449081005
```

For the server's bootstrap directory, set `HTS_SNOMED_ARCHIVE_EDITIONS` to the
same kind of list. Correcting an edition imports the archive again and stores
it under the right version, but does not remove the release stored under the
wrong one: delete that CodeSystem. If the wrong version is also the version of
an edition you use, import that edition's archive again afterwards.

When an upgrade of HTS changes how editions are detected, the next startup
checks each unchanged archive in the bootstrap directory once. If the version
detected now is not stored, the archive is imported again and a warning names
the version. The release stored under the old version stays: delete it as
described above.

A requested SNOMED CT version is resolved as follows. This applies to the
`version` parameter of `$lookup`, `$validate-code` and `$subsumes`, and to
`compose.include.version` in a ValueSet.

| Requested version | Answered by |
|---|---|
| Version URI, e.g. `http://snomed.info/sct/11000274103/version/20251115` | That release only |
| Edition URI, e.g. `http://snomed.info/sct/11000274103` | The newest stored release of that edition |
| Bare date, e.g. `20251115` | That release of the default edition. If the default edition has no such release, another edition's release of that date answers; if several editions have one, the log warns and the first one answers |
| None, or `current` | The newest release of the default edition, even when another edition has a newer release |

The default edition is the International Edition unless
`HTS_SNOMED_DEFAULT_EDITION` names another module. A version that matches no
stored release is answered with `not-found`, never with another release.

A database written by an earlier HTS stores each SNOMED CT release under its
bare date. The first start of this version relabels those releases as
International Edition releases, and logs a warning that names them. A
national edition imported before then keeps the wrong label: delete it and
import its archive again (an archive in the bootstrap directory is imported
again by itself). ConceptMaps built from the association refsets keep
their old version until SNOMED CT is imported again.

When the requested `displayLanguage` has no designation in that version,
`$lookup` falls back to the newest *other* stored version that carries the
language (`$expand` and `$validate-code` match designations across versions
of the canonical URL by design) — so a German term from a national edition
is still found when a newer international release is the default. Pinning
`version` disables the fallback.

---

### LOINC

Produced by the [Regenstrief Institute](https://www.regenstrief.org) under the [LOINC License](https://loinc.org/kb/license/). Free for commercial and non-commercial use; redistribution allowed with attribution. Registration at [loinc.org](https://loinc.org) is required to download.

```bash
hts import ./Loinc_2.80.zip   # format auto-detected from LoincTable.csv inside the ZIP
```

**Required attribution when redistributing:**
```
This material contains content from LOINC (http://loinc.org).
LOINC is copyright © Regenstrief Institute, Inc. and the Regenstrief LOINC Committee.
Terms of Use: https://loinc.org/license/
```

---

### RxNorm

Produced by the [U.S. National Library of Medicine (NLM)](https://www.nlm.nih.gov/research/umls/rxnorm/overview.html). Provides normalized names and identifiers for US drugs. A free UMLS account is required to download the full monthly release.

**Two options:**
- **Current Prescribable Content** - no account needed; smaller subset of actively prescribable drugs. Download from [nlm.nih.gov/research/umls/rxnorm/docs/rxnormfiles.html](https://www.nlm.nih.gov/research/umls/rxnorm/docs/rxnormfiles.html).
- **Full monthly release** - complete dataset including historical and branded content. Requires a free UMLS account at [uts.nlm.nih.gov](https://uts.nlm.nih.gov) and acceptance of the [NLM Terms of Service](https://www.nlm.nih.gov/research/umls/rxnorm/docs/termsofservice.html).

```bash
hts import ./RxNorm_full_current.zip        # from ZIP
hts import ./RxNorm_full_current/rrf/       # or from extracted RRF directory
```

**Required attribution:**
```
This product uses publicly available data courtesy of the U.S. National Library of Medicine (NLM),
National Institutes of Health, Department of Health and Human Services.
```

---

> **Note:** UCUM and HL7 v2 tables are already included in the HL7 THO NPM package. If you've already run `hts import <tgz>`, no separate import is needed for those two. Rows from `--format hl7-v2-tables` are ranked unknown, not owner: an unattributed import can replace them, and on a server that also loads THO, THO's copies answer unversioned reads. The bundled seed loads the v2 tables from THO only. See [ig-publisher-compatibility.md §2a](docs/ig-publisher-compatibility.md).
