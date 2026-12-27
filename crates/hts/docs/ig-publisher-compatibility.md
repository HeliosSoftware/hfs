# IG Publisher compatibility

**Status:** Enhancement to `helios-hts` for upstream contribution to
[HeliosSoftware/hfs](https://github.com/HeliosSoftware/hfs).

**Motivation:** [HL7 FHIR IG Publisher](https://github.com/HL7/fhir-ig-publisher)
(2.2.x) validates Implementation Guide artifacts against a terminology server via
`-tx` / `IG_PUBLISHER_TX`. Without these changes, Publisher validation reported
dozens of false-positive errors even when codes were loaded and curl-based
`$validate-code` calls succeeded.

**Validated consumer:** a downstream IG — `./_build.sh` probes HTS via
`-tx http://127.0.0.1:9091`. Clear the Publisher TX disk cache
(`input-cache/txcache`) after HTS behaviour changes so stale false negatives are
not replayed.

---

## Summary

Seven independent gaps were fixed:

| Gap | Symptom in Publisher `qa.txt` | Fix location |
|-----|-------------------------------|--------------|
| Parameter name / shape mismatch | Composition: *Must provide one of: code, coding (valueCoding), or codeableConcept*; Library: spurious validate failures | `operations/params.rs`, `operations/validate_code.rs` |
| `version=current` on SNOMED | Library: *Unknown code '…' in CodeSystem 'http://snomed.info/sct' version 'current'* | `backends/mod.rs`, `backends/{sqlite,postgres}/code_system.rs` |
| Empty LOINC stub wins over full import | Library: *Unknown code '85354-9' in CodeSystem 'http://loinc.org'* despite LOINC loaded | `backends/{sqlite,postgres}/code_system.rs`, `import/loinc_csv.rs` |
| BCP-13 / `mimetypes` ValueSet | Library `contentType`: *Unknown code 'text/cql' in ValueSet 'http://hl7.org/fhir/ValueSet/mimetypes'* | `bcp13.rs`, `operations/validate_code.rs`, `backends/{sqlite,postgres}/value_set.rs` |
| Inline ValueSet + CodeableConcept | Composition `type`: same *Must provide one of…* error when Publisher sends inline `valueSet` + `codeableConcept` without `url` | `operations/validate_code.rs` (`process_inline_vs_validate_code`) |
| Handler cache pins false negatives | Transient failures cached for process lifetime; Publisher disk cache amplifies stale results | `operations/validate_code.rs` (`validate_code_cache_put`) |
| UCUM composed units (`mg`, etc.) | ActivityDefinition dosage: *Unknown code 'mg' in CodeSystem 'http://unitsofmeasure.org'* despite UCUM import | `ucum_validate.rs`, `backends/{sqlite,postgres}/code_system.rs` |

After deploying a **rebuilt** `hts` binary, clearing Publisher TX cache, and keeping
HTS up through the full IG validation phase, IG Publisher errors dropped
from **64 → 0** (with UCUM composed-unit validation and CQL SNOMED fix).

---

## 1. `$validate-code` parameter aliases (IG Publisher)

FHIR defines in-parameter names `coding` and `codeableConcept`. IG Publisher
(and some HAPI tooling paths) often send the **value-type names** as the
parameter `name`:

| FHIR spec name | Publisher alias | Payload field |
|----------------|-----------------|---------------|
| `url` (CodeSystem bare-code path) | `system` | `valueUri` |
| `coding` | `valueCoding` | `valueCoding` |
| `codeableConcept` | `valueCodeableConcept` | `valueCodeableConcept` |

The FHIR R4 `$validate-code` operation defines the CodeSystem canonical as in-parameter
`url`. IG Publisher (and some HAPI paths) send **`system` + `code`** instead — e.g.
Library `dataRequirement` validation against LOINC. HTS accepts `system` as an alias
for `url` on **CodeSystem Path 1** (bare `code` only). When both are present, `url`
wins. If neither is present, the handler returns `400` with *Missing required parameter:
url or system*.

This is an intentional deviation from strict spec-only parsing to match real Publisher
traffic; it is covered by integration test `system_param_alias_validates_code` (replacing
the former `system_param_rejected_with_400`, which asserted spec-only rejection).

### Code changes

**`src/operations/params.rs`**

- `extract_coding_full("coding")` also accepts a parameter named `valueCoding`.
- `extract_codeable_concept("codeableConcept")` also accepts `valueCodeableConcept`.
- `find_codeable_concept_param()` — resolves CC payload from either name (used
  when echoing display/version in ValueSet validate responses).
- `coding_entries_from_codeable_concept()` — normalizes `coding` as either a
  **JSON array** (spec-correct) or a **single object** (seen in some tooling
  examples and Publisher payloads).

**`src/operations/validate_code.rs`**

- **CodeSystem Path 1** (bare `code`): accepts `system` as an alias for `url`
  when identifying the CodeSystem canonical URL. Publisher Library
  `dataRequirement` validation uses `system` + `code`, not `url` + `code`.
- **ValueSet Path 3** (`codeableConcept`): uses `find_codeable_concept_param` and
  `coding_entries_from_codeable_concept` for display/version extraction.

### Tests

- `extract_coding_accepts_value_coding_alias`
- `extract_codeable_concept_accepts_value_codeable_concept_alias`
- `extract_codeable_concept_accepts_single_coding_object`
- `system_param_alias_validates_code` — `system` + `code` returns `200` / `result=true`
  (replaces `system_param_rejected_with_400`, which encoded pre-Publisher strictness)

### Manual verification

```bash
# CodeSystem — Publisher-style system + code
curl -s -X POST 'http://127.0.0.1:9091/CodeSystem/$validate-code' \
  -H 'Content-Type: application/fhir+json' \
  -d '{"resourceType":"Parameters","parameter":[
    {"name":"system","valueUri":"http://loinc.org"},
    {"name":"code","valueCode":"85354-9"}
  ]}'

# ValueSet — Publisher-style valueCodeableConcept + single-object coding
curl -s -X POST 'http://127.0.0.1:9091/ValueSet/$validate-code' \
  -H 'Content-Type: application/fhir+json' \
  -d '{"resourceType":"Parameters","parameter":[
    {"name":"url","valueUri":"https://example.org/ValueSet/example"},
    {"name":"valueCodeableConcept","valueCodeableConcept":{
      "coding":{"system":"http://snomed.info/sct","code":"394659003"}
    }}
  ]}'
```

Both should return `"result": true` when the code is loaded.

---

## 2. SNOMED `version=current` resolution

CQL-generated Library `dataRequirement` entries validate SNOMED codes with
`version=current`. VSAC stubs and some NPM packages also store a CodeSystem row
with `version: "current"` and `content: not-present` (no concepts).

### Behaviour

When `$validate-code` (or backend `validate_code`) receives `version=current`:

1. **`cs_precedence_order_by`** (`src/backends/mod.rs`) is the single definition of
   same-URL precedence. Both backends embed its text verbatim, so they cannot drift.
   It orders candidates so that:
   - `content = complete` or `supplement` ranks before `fragment`, `example`, `not-present`
   - rows **with concepts** rank before empty stubs
   - rows from the package that **owns** the canonical URL rank before re-published
     copies (`authority_rank` — see §2a)
   - for `http://snomed.info/sct`, releases of the default edition
     (`HTS_SNOMED_DEFAULT_EDITION`, International by default) rank before other
     editions' releases, whose version URIs would otherwise outsort them by module id
     (#4049)
   - then highest `version` string, then stable `id`
2. **`resolve_code_system*`** treats `current` as “pick the first candidate after
   ordering” instead of literal string equality.

The first two tiers are load-bearing for this behaviour and must stay ahead of the
version tier: the stub's version string is literally `"current"`, and `'c' > '2'`,
so `"current"` text-sorts **above** a real edition like `"20260501"`. Only the
content and has-concepts tiers keep the real import winning.

### Code changes

- `src/backends/mod.rs` — `code_system_version_is_current()`, `cs_precedence_order_by()`
- `src/backends/sqlite/code_system.rs` — `fetch_versions`, `resolve_code_system_uncached`
- `src/backends/postgres/code_system.rs` — `resolve_code_system` ORDER BY + `current` arm

---

## 2a. Provenance precedence: original vs re-published copy (issue #200)

`hl7.fhir.r4.core` declares canonical `http://hl7.org/fhir` but re-ships **746
CodeSystems and 603 ValueSets** owned by `http://terminology.hl7.org`. Those copies
are stamped with the *FHIR release* version (`4.0.1`) rather than the code system's
own version (`1.0.0`), and many are truncated — `audit-event-type` carries 1 of its
5 concepts.

Both rows are `content: complete` and both have concepts, so no tier above could
separate them, and `4.0.1` outsorts `1.0.0` under **any** version ordering
(lexicographic or semver). Before this fix, 208 CodeSystems resolved to the stale
core copy and 1,297 concepts were unreachable via a bare `$validate-code`.

### The rule

Nothing intrinsic to the rows distinguishes them — only where they came from. Every
FHIR NPM package declares a `canonical` base in its `package.json`; a package
publishing a URL **outside** its own base is re-publishing someone else's resource.
That is recorded at import time in `code_systems.authority_rank` /
`value_sets.authority_rank` (see `import::bundle_parser::authority_rank_for`):

| rank | meaning |
|------|---------|
| `0` `AUTHORITY_OWNER` | Positive evidence: the package declares a `canonical` base covering this URL, or a native importer loaded the publisher's own distribution (SNOMED RF2, LOINC, …). |
| `1` `AUTHORITY_UNKNOWN` | Everything else — no package context (REST write, `$import-bundle`), or the package does not declare a base covering the URL. |

**We only promote on positive evidence; we never demote on the absence of it.** That
asymmetry is load-bearing, and getting it wrong breaks the fix in two ways:

* **A package manifest may not describe its content's authority.** `us.nlm.vsac`
  declares the fhir.org *registry* base `http://fhir.org/packages/us.nlm.vsac` yet
  ships 14,850 ValueSets under `http://cts.nlm.nih.gov/...`. Those are genuine
  originals. Branding them "foreign copies" would be a claim we have not established
  — and since `vs_precedence_order_by` has no content/has-concepts tier beneath the
  provenance tier, it would let any REST upload outrank the real VSAC definition
  outright. Marking them merely *unknown* costs them nothing: rank is only ever a
  tiebreak among rows sharing a URL, and no one else ships those URLs.
* **An unattributed write must not claim ownership.** If `$import-bundle` defaulted to
  `OWNER`, replaying `hl7.fhir.r4.core`'s truncated copy would stamp it rank 0 — and
  because the upsert's `MIN` only ever *lowers* a rank, that copy would outrank THO's
  original permanently, reinstating this bug with no way back.

This needs no hardcoded URL list and no hand-maintained package-priority table: it
self-maintains as packages are added.

The tier sits **below** content and has-concepts deliberately: a populated copy still
beats an empty stub from the owning package — being authoritative is worthless if the
row has no concepts to validate against.

### Upgrading an existing database

`authority_rank` cannot be backfilled — nothing already stored on a row says which
package supplied it. The column is therefore **nullable**, `NULL` meaning "never
claimed", and readers `COALESCE` it to `0`, so an un-re-imported database behaves
exactly as it did before. Adding the column is the signal that the database predates
provenance, and the migration clears the `.tgz` rows from the `bootstrap_imports`
ledger so the next startup re-imports those packages and records the truth.
Without that, the ledger (which skips files whose size and mtime are unchanged) would
leave every row at its default and the fix would be a silent no-op in production.
Only `.tgz` entries are cleared — the multi-GB SNOMED/LOINC/RxNorm archives are not
re-imported.

The copies are **ranked, not discarded**: an explicit `version=4.0.1` still resolves
to the core row, and `resource_json` stays byte-faithful to what the package shipped.

### ConceptMaps and `$translate` (issue #3225)

`concept_maps.authority_rank` is stamped by the same rule. `concept_maps.url` is
unique, so the rank does not pick a row for a URL; it decides who may replace a stored
map and who keeps its `id` (`check_authority`, `claims_id`), and which maps answer
`$translate` when the request names no ConceptMap:

- **With `url`** (or `/ConceptMap/{id}/$translate`): only that map answers, whatever
  its rank.
- **Without `url`**: HTS collects the matches from every map that passes the request's
  filters (`system`, `targetSystem`, `date`, …), then keeps only the matches from the
  maps of the strongest rank among them. When an owner-ranked map matches (a package's
  own map, or one a native importer wrote, such as the SNOMED CT association-refset
  ConceptMaps), maps of unknown provenance (`POST /import`, CRUD, CLI bundles) add
  nothing to the answer, so an unattributed import cannot put its own targets beside
  an owner's mapping. When only unknown-ranked maps match, they all answer, as before.

The rank is compared across all the maps that match the request, not per target code
system. An inactive SNOMED CT code that an association refset maps to its replacement
is therefore answered by that refset alone, and a local map from the same code to
another code system is left out unless the request narrows the maps with
`targetSystem` or names the map with `url`.

A ConceptMap row with a `NULL` rank (stored before `concept_maps.authority_rank`
existed) reads as `1` `AUTHORITY_UNKNOWN` here, unlike the CodeSystem / ValueSet
precedence above, which coalesces `NULL` to `0`. When the migration adds the column it
clears the `.tgz` ledger entries, so bootstrap packages re-import and stamp their maps.
The SNOMED CT association-refset maps a native importer stored earlier are ranked
owner by a one-time backfill. A map still `NULL` afterwards came from outside both:
REST or a bundle (ranked unknown when written today), or a package imported by hand
with `hts import`, which regains its rank when it is imported again.
Reading `NULL` as owner would let a legacy unattributed map answer beside a package's
own map.

### Tests

- `validate_code_version_current_resolves_loaded_edition` (SQLite integration test)

### HL7 v2 tables importer rows stay unknown (issue #3159)

The native importers that load a publisher's own distribution rank their CodeSystems
`0` (`NATIVE_OWNED_SYSTEMS` in `src/import/mod.rs`). The HL7 v2 tables importer
(`hts import <file> --format hl7-v2-tables`) is left out on purpose: it writes
`http://terminology.hl7.org/CodeSystem/v2-<table>` with version `current` through the
plain bundle path, so its rows are `1` `AUTHORITY_UNKNOWN`, and the one-time backfill
for native importers does not promote them. That canonical base belongs to the THO
package (`hl7.terminology`, `hl7.terminology.r4`, `hl7.terminology.r5`), whose own
copies of these CodeSystems are ranked `0`.

**These rows are not protected.** They have the rank of any unattributed import, so:

- an unattributed import (`POST /import`, a bundle file) of the same
  `(url, version)` (`…/v2-<table>|current`) replaces their content;
- an unattributed import of the same URL under another version adds a second rank-`1`
  row, and an unversioned read then falls through to the version tier, so a version
  string that sorts above `current` answers.

**On a server that also loads THO, THO's rows win.** THO publishes these CodeSystems
under its own version strings rather than `current`, so the two sources give two rows
for one URL. (Were the versions equal, the sources would share one row, and THO would
hold it: its import outranks the importer's, and the authority check refuses the
importer's later writes.) An unversioned `$lookup` / `$validate-code`, and
`version=current` (which takes the first row in precedence order rather than matching
the string), order the rows by `cs_precedence_order_by`: when both rows are `complete` and have concepts, THO's rank
`0` beats the importer's rank `1`. Only where THO's copy of a table is not `complete`
or has no concepts does the importer's row answer, through the content and
has-concepts tiers. A read pinned to another version still returns that version.

**A default deployment has no importer rows.** The bundled seed
(`crates/hts/scripts/download-bundled-terminologies.sh`, baked into the release archive
and the Docker image, where `HTS_BOOTSTRAP_DIR=/app/terminology-data`) ships the three
THO packages and no separate v2 tables file: the v2 tables come from THO, at rank `0`.
Bootstrap sync also never selects this importer, because format auto-detection has no
rule for `hl7-v2-tables`; the importer only runs on an explicit `--format
hl7-v2-tables`. A server started without `HTS_BOOTSTRAP_DIR` loads neither.

---

## 3. LOINC import version labeling

LOINC ZIP layouts use a top-level folder such as `Loinc_2.82/LoincTable/Loinc.csv`.
Previously HTS imported concepts but left `CodeSystem.version` unset (`NULL`).
Multiple rows for `http://loinc.org` (HL7 stub, consult-minimal pack, full import)
then competed during validation; an empty or minimal row could win.

### Behaviour

On LOINC CSV/ZIP import:

1. Parse release version from the first `Loinc_<ver>/` path segment (e.g. `2.82`).
2. Store it on `CodeSystemMeta.version` for the imported edition.
3. Combined with improved `fetch_versions` ordering, the full import is preferred
   over empty stubs when version is unpinned or `current`.

### Code changes

- `src/import/loinc_csv.rs` — `loinc_release_version_from_entry()`, `LoincArchivePaths.release_version`

### Tests

- `loinc_release_version_from_entry_parses_top_level_folder`
- `import_loinc_nested_zip_layout` — asserts `version = 2.77` from fixture path

### Operational note

If an existing database already has the full LOINC import but `version` was wrong,
you can `UPDATE code_systems SET version='2.82' WHERE url='http://loinc.org' AND …`
or delete stale stub rows — reimport is optional once ordering + version label are
correct.

---

## 4. BCP-13 / `mimetypes` ValueSet

The FHIR core `http://hl7.org/fhir/ValueSet/mimetypes` composes all codes from
`urn:ietf:bcp:13` — an unbounded code system. tx.fhir.org accepts any
syntactically valid `type/subtype` rather than materialising every MIME type.

### Publisher behaviour

IG Publisher validates Library `contentType` bindings by POSTing to
`ValueSet/$validate-code` with:

- **`code`** (bare code, no `system`) — e.g. `text/cql`, `application/elm+json`
  together with `inferSystem=true`, which the HL7 validator sends for a
  `code` element (checked in the terminology client of validator 7.0.10: it
  sends a `coding`, or a `code` with `inferSystem=true`, never a bare code).
  A bare `code` with neither `system` nor `inferSystem=true`
  is refused with 400, as the terminology ecosystem IG requires (#4128): the
  server cannot tell what code system the code is from.
- **`valueSet`** — inline copy of the core `mimetypes` ValueSet from the FHIR
  package (compose: `include[{ system: urn:ietf:bcp:13 }]`)
- **No top-level `url` parameter** — triggers the inline ValueSet path

A URL-only BCP-13 short-circuit is insufficient; the inline path must also detect
mimetypes compose and validate MIME syntax instead of expanding an empty expansion.

### Behaviour

1. **`is_mimetypes_valueset_url`** — matches `http://hl7.org/fhir/ValueSet/mimetypes`
   (optional `|version` suffix).
2. **`is_valid_mime_type`** — RFC 2045 `type/subtype` syntax check (supports
   structured suffixes like `application/elm+json`; ignores `;` parameters).
3. **URL-based `$validate-code`** — short-circuit before empty expansion /
   `inferSystem` ambiguity when `url` is the mimetypes canonical.
4. **Inline `$validate-code`** — when inline `valueSet` is mimetypes (by URL or
   BCP-13-only compose), validate each coding attempt via BCP-13 syntax.
5. **`detect_bad_vs_import`** — skip for mimetypes VS (no false unresolved-import
   issues on the unbounded compose).

### Code changes

- `src/bcp13.rs` — new module: constants, syntax validation, `validate_mimetypes_code`
- `src/lib.rs` — export `bcp13` module
- `src/operations/validate_code.rs` — inline + URL mimetypes paths
- `src/backends/{sqlite,postgres}/value_set.rs` — URL short-circuit in expand path

### Tests

- `bcp13::tests::accepts_common_ig_mime_types`, `rejects_obviously_invalid_mime_types`
- `bcp13::tests::mimetypes_validate_success_without_system`
- `vs_inline_mimetypes_publisher_shape_validates_text_cql` (integration)
- `vs_inline_mimetypes_rejects_invalid_syntax` (integration)

### Manual verification

```bash
# URL-based (no BCP-13 CS loaded locally)
curl -s -X POST 'http://127.0.0.1:9091/ValueSet/$validate-code' \
  -H 'Content-Type: application/fhir+json' \
  -d '{"resourceType":"Parameters","parameter":[
    {"name":"url","valueUri":"http://hl7.org/fhir/ValueSet/mimetypes"},
    {"name":"code","valueCode":"text/cql"},
    {"name":"inferSystem","valueBoolean":true}
  ]}'

# Inline — Publisher Library contentType shape (no url param)
curl -s -X POST 'http://127.0.0.1:9091/ValueSet/$validate-code' \
  -H 'Content-Type: application/fhir+json' \
  -d '{"resourceType":"Parameters","parameter":[
    {"name":"code","valueCode":"text/cql"},
    {"name":"inferSystem","valueBoolean":true},
    {"name":"valueSet","resource":{
      "resourceType":"ValueSet",
      "url":"http://hl7.org/fhir/ValueSet/mimetypes",
      "version":"4.0.1",
      "status":"active",
      "compose":{"include":[{"system":"urn:ietf:bcp:13"}]}
    }}
  ]}'
```

Both should return `"result": true` and `"system": "urn:ietf:bcp:13"`.

---

## 5. Inline ValueSet + CodeableConcept

Composition examples bind `Composition.type` against a profile ValueSet. Publisher
sends:

- **`valueCodeableConcept`** (alias for `codeableConcept`) with SNOMED coding
- **`valueSet`** — inline ValueSet resource with `compose.include` SNOMED concepts
- **No top-level `url` parameter**

Previously `process_inline_vs_validate_code` only accepted `coding` or bare `code`,
returning *Must provide one of: code, coding…* for CodeableConcept payloads.

### Behaviour

1. Accept `codeableConcept` / `valueCodeableConcept` on the inline path.
2. Iterate codings **last-to-first** (IG “last match wins” convention).
3. Expand inline compose and check membership (same as existing inline flow).

### Code changes

- `src/operations/validate_code.rs` — `process_inline_vs_validate_code`

### Tests

- `vs_inline_codeable_concept_publisher_shape_validates` (integration)

### Manual verification

```bash
curl -s -X POST 'http://127.0.0.1:9091/ValueSet/$validate-code' \
  -H 'Content-Type: application/fhir+json' \
  -d '{"resourceType":"Parameters","parameter":[
    {"name":"valueCodeableConcept","valueCodeableConcept":{
      "coding":[{
        "system":"http://snomed.info/sct",
        "code":"371530004",
        "display":"Clinical consultation report"
      }]
    }},
    {"name":"valueSet","resource":{
      "resourceType":"ValueSet",
      "url":"https://example.org/fhir/ValueSet/composition-type",
      "status":"active",
      "compose":{"include":[{
        "system":"http://snomed.info/sct",
        "concept":[{"code":"371530004"}]
      }]}
    }}
  ]}'
```

Requires SNOMED loaded locally. Should return `"result": true`.

---

## 6. Handler cache policy

The in-process `$validate-code` handler cache previously stored all responses.
False negatives from bootstrap timing, stale request shapes, or empty expansions
were pinned for the process lifetime; Publisher also caches TX responses on disk.

### Behaviour

`validate_code_cache_put` now caches **only `result=true`** responses. Failed
validations are always re-evaluated on the next request.

### Code changes

- `src/operations/validate_code.rs` — `validate_code_cache_put`

---

## 7. UCUM composed units

The UCUM `ucum-essence.xml` import stores **atomic** codes (prefixes, base units,
named units). Composed expressions such as `mg` (milli + gram) are valid UCUM but
are not individual rows in the essence file. tx.fhir.org validates them
structurally via a UCUM parser.

### Publisher behaviour

ActivityDefinition examples bind `dosage.doseQuantity.code` to UCUM (`mg` with
system `http://unitsofmeasure.org`). Publisher calls
`CodeSystem/$validate-code` with `url` + `code`.

### Behaviour

When a concept lookup fails for `http://unitsofmeasure.org`, HTS falls back to
`octofhir-ucum` structural validation before returning *Unknown code*.

### Code changes

- `src/ucum_validate.rs` — UCUM URL detection and composed-unit validation
- `src/backends/{sqlite,postgres}/code_system.rs` — fallback on unknown concept
- `Cargo.toml` — `octofhir-ucum` dependency

### Tests

- `ucum_validate::tests::accepts_composed_mg`
- `cs_ucum_composed_mg_validates_when_not_in_essence_table` (integration)

### Manual verification

```bash
curl -s -X POST 'http://127.0.0.1:9091/CodeSystem/$validate-code' \
  -H 'Content-Type: application/fhir+json' \
  -d '{"resourceType":"Parameters","parameter":[
    {"name":"url","valueUri":"http://unitsofmeasure.org"},
    {"name":"code","valueCode":"mg"}
  ]}'
```

Should return `"result": true` when UCUM 2.2 is loaded (even though `mg` is not
an essence row).

---

## Build and runtime requirements

These fixes exist only in the **compiled binary**. Rebuild without a stale sandbox
target directory:

```bash
cd /path/to/hfs
unset CARGO_TARGET_DIR
cargo build --release --bin hts
./target/release/hts run --port 9091
```

Wait for log line `HTS listening address=127.0.0.1:9091` (~5 minutes on a large
SNOMED+LOINC database) **before** running IG Publisher validation. HTS must stay
up for the entire `./_build.sh` validation phase (~30s of terminology traffic).

---

## Files touched

| File | Change |
|------|--------|
| `src/bcp13.rs` | BCP-13 MIME syntax validation for mimetypes ValueSet |
| `src/ucum_validate.rs` | UCUM composed-unit structural validation |
| `src/lib.rs` | Export `bcp13`, `ucum_validate` modules |
| `src/operations/params.rs` | Publisher parameter aliases; single-object `coding` |
| `src/operations/validate_code.rs` | Inline mimetypes + CC; cache policy; `system`/`url` alias |
| `src/backends/mod.rs` | `code_system_version_is_current()` |
| `src/backends/sqlite/code_system.rs` | `version=current`; `fetch_versions` ordering; test |
| `src/backends/postgres/code_system.rs` | Same ordering + `current` |
| `src/backends/sqlite/value_set.rs` | Mimetypes URL short-circuit in expand |
| `src/backends/postgres/value_set.rs` | Same |
| `src/import/loinc_csv.rs` | Release version from ZIP path |
| `docs/ig-publisher-compatibility.md` | This document |
| `README.md` | Link to this document |

---

## Related docs

- [ig-publisher-compatibility-pr.md](./ig-publisher-compatibility-pr.md) — suggested upstream PR title, summary, and test plan
- [expand-paths-architecture.md](./expand-paths-architecture.md) — ValueSet `$expand` internals
