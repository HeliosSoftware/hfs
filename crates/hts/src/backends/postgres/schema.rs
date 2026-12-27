//! PostgreSQL DDL for the HTS schema.
//!
//! Uses `CREATE TABLE IF NOT EXISTS` / `CREATE INDEX IF NOT EXISTS` throughout
//! so this is safe to re-apply on every startup (idempotent).
//!
//! Key differences from the SQLite schema:
//! - `INTEGER PRIMARY KEY` → `BIGSERIAL PRIMARY KEY` for auto-increment tables
//! - `resource_json TEXT` → `resource_json JSONB`
//! - `title TEXT` and `resource_json JSONB` are part of the base schema (no migrations)
//! - `name TEXT` is included in `concept_maps` from the start
//! - Trigram GIN index on `concepts.display` for fast substring search

use super::error_chain;
use crate::backends::concept_closure::{
    ClosureRebuild, Hierarchy, MAX_CLOSURE_ROWS, MAX_REST_CLOSURE_ROWS, Walk, refused_closure,
};
use crate::error::HtsError;

/// Full PostgreSQL DDL for the HTS normalized schema.
pub const SCHEMA: &str = "
CREATE EXTENSION IF NOT EXISTS pg_trgm;

-- ── Code Systems ──────────────────────────────────────────────────────────────
-- Multi-version: a canonical URL may have multiple rows so long as each row has
-- a distinct `version`. Uniqueness is enforced via the composite expression
-- index `idx_code_systems_url_version` (the column-level UNIQUE on `url` was
-- dropped). Rows with NULL version are coalesced to the empty string by the
-- index so two un-versioned imports of the same URL still collide.
CREATE TABLE IF NOT EXISTS code_systems (
    id           TEXT PRIMARY KEY,
    url          TEXT NOT NULL,
    version      TEXT,
    name         TEXT,
    title        TEXT,
    status       TEXT NOT NULL DEFAULT 'active',
    content      TEXT NOT NULL DEFAULT 'complete',
    resource_json JSONB,
    created_at   TEXT NOT NULL,
    updated_at   TEXT NOT NULL,
    -- Provenance precedence among rows sharing `url`; lower wins. 0 = the source
    -- owns this canonical URL (or came from outside any package); 2 = a package
    -- re-published someone else's canonical (e.g. hl7.fhir.r4.core shipping a
    -- truncated copy of a terminology.hl7.org CodeSystem).
    --
    -- Deliberately NULLABLE with no default: NULL means 'no source has claimed
    -- this row yet', which is what every pre-existing row looks like right after
    -- the column is added. Readers COALESCE it to 0, so an un-re-imported database
    -- behaves exactly as before. A DEFAULT 0 would make 'asserted authoritative'
    -- indistinguishable from 'never asserted', and a re-imported copy could then
    -- never demote itself.
    authority_rank INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_code_systems_url_version
    ON code_systems(url, COALESCE(version, ''));
CREATE INDEX IF NOT EXISTS idx_code_systems_url ON code_systems(url);

-- Legacy installs created code_systems with `url TEXT NOT NULL UNIQUE`, which
-- bakes uniqueness into a hidden constraint that blocks multi-version imports.
-- Drop both the standalone constraint name and the auto-named one so subsequent
-- (url, version) duplicates can coexist; both forms are silently ignored when
-- absent (legacy index is unnamed across PG versions).
DO $$
DECLARE
    cons_name text;
BEGIN
    FOR cons_name IN
        SELECT conname FROM pg_constraint c
        JOIN pg_class t ON t.oid = c.conrelid
        WHERE t.relname = 'code_systems'
          AND c.contype = 'u'
          AND pg_get_constraintdef(c.oid) = 'UNIQUE (url)'
    LOOP
        EXECUTE format('ALTER TABLE code_systems DROP CONSTRAINT %I', cons_name);
    END LOOP;
END $$;

-- ── Concepts ───────────────────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS concepts (
    id         BIGSERIAL PRIMARY KEY,
    system_id  TEXT NOT NULL REFERENCES code_systems(id) ON DELETE CASCADE,
    code       TEXT NOT NULL,
    display    TEXT,
    definition TEXT,
    UNIQUE (system_id, code)
);
-- The UNIQUE (system_id, code) constraint already creates a backing index on
-- exactly those columns, so the old explicit idx_concepts_system_code was a
-- redundant duplicate that doubled index maintenance on every concept insert.
-- Drop it on startup (idempotent); the constraint index serves all the same
-- lookups.
DROP INDEX IF EXISTS idx_concepts_system_code;
CREATE INDEX IF NOT EXISTS idx_concepts_display_trgm ON concepts USING gin(display gin_trgm_ops);

-- ── Hierarchy (pre-materialized parent-child links) ───────────────────────────
CREATE TABLE IF NOT EXISTS concept_hierarchy (
    system_id   TEXT NOT NULL REFERENCES code_systems(id) ON DELETE CASCADE,
    parent_code TEXT NOT NULL,
    child_code  TEXT NOT NULL,
    PRIMARY KEY (system_id, parent_code, child_code)
);
CREATE INDEX IF NOT EXISTS idx_hierarchy_child ON concept_hierarchy(system_id, child_code);

-- ── Concept Properties (arbitrary FHIR properties) ────────────────────────────
CREATE TABLE IF NOT EXISTS concept_properties (
    id         BIGSERIAL PRIMARY KEY,
    concept_id BIGINT NOT NULL REFERENCES concepts(id) ON DELETE CASCADE,
    property   TEXT NOT NULL,
    value_type TEXT NOT NULL,
    value      TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_props_concept ON concept_properties(concept_id);
-- Forward lookup: concepts carrying a given (property, value) pair. Drives
-- compose `filter[]` property-equality expansion (EX05's `=` / `in` filters).
-- Without this index `pg_filter_property_eq` had to scan every concept in the
-- system (~350k for SNOMED) and probe `concept_properties` per row. The
-- trailing `concept_id` lets the (property, value) probe stay index-only.
CREATE INDEX IF NOT EXISTS idx_props_property_value
    ON concept_properties(property, value, concept_id);

-- ── Designations (alternate names / translations) ─────────────────────────────
CREATE TABLE IF NOT EXISTS concept_designations (
    id         BIGSERIAL PRIMARY KEY,
    concept_id BIGINT NOT NULL REFERENCES concepts(id) ON DELETE CASCADE,
    language   TEXT,
    use_system TEXT,
    use_code   TEXT,
    value      TEXT NOT NULL
);
-- Index on concept_id is essential: Postgres does not auto-index foreign keys,
-- so without it each per-concept designation read and the delete-before-reinsert
-- that every import performs is a sequential scan, making a bulk import of a
-- designation-heavy source (SNOMED CT, LOINC) O(n²). (concept_properties has the
-- equivalent idx_props_concept.)
CREATE INDEX IF NOT EXISTS idx_designations_concept
    ON concept_designations(concept_id);

-- ── Value Sets ─────────────────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS value_sets (
    id            TEXT PRIMARY KEY,
    url           TEXT NOT NULL,
    version       TEXT,
    name          TEXT,
    title         TEXT,
    status        TEXT NOT NULL DEFAULT 'active',
    compose_json  TEXT,
    resource_json JSONB,
    created_at    TEXT NOT NULL,
    updated_at    TEXT NOT NULL,
    -- See code_systems.authority_rank.
    authority_rank INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_value_sets_url_version
    ON value_sets(url, COALESCE(version, ''));
CREATE INDEX IF NOT EXISTS idx_value_sets_url ON value_sets(url);

-- Drop any legacy column-level UNIQUE on value_sets.url for the same reason
-- code_systems above had it removed: tx-ecosystem ships per-version VS
-- fixtures sharing a canonical URL.
DO $$
DECLARE
    cons_name text;
BEGIN
    FOR cons_name IN
        SELECT conname FROM pg_constraint c
        JOIN pg_class t ON t.oid = c.conrelid
        WHERE t.relname = 'value_sets'
          AND c.contype = 'u'
          AND pg_get_constraintdef(c.oid) = 'UNIQUE (url)'
    LOOP
        EXECUTE format('ALTER TABLE value_sets DROP CONSTRAINT %I', cons_name);
    END LOOP;
END $$;

-- ── Value Set Expansions (materialized cache) ─────────────────────────────────
-- `version` carries the resolved CodeSystem version for each cached entry so
-- that callers reading from the cache can echo the right CS version on
-- validate-code and so the version-pinned overload candidate-selection branch
-- has the data it needs to discriminate. The PRIMARY KEY excludes `version`
-- because PG PK columns must be NOT NULL — multi-version overload composes
-- bypass the cache (`compose_has_multi_version_pins`) instead of relying on PK
-- dedupe behaviour.
CREATE TABLE IF NOT EXISTS value_set_expansions (
    value_set_id TEXT NOT NULL REFERENCES value_sets(id) ON DELETE CASCADE,
    system_url   TEXT NOT NULL,
    code         TEXT NOT NULL,
    display      TEXT,
    version      TEXT,
    ord          INTEGER,
    PRIMARY KEY (value_set_id, system_url, code)
);
-- Legacy installs may have a value_set_expansions table without the `version`
-- column; add it idempotently so upgrades round-trip.
ALTER TABLE value_set_expansions ADD COLUMN IF NOT EXISTS version TEXT;
-- Place of the code in the computed expansion, so that a stored expansion is
-- paged in the order it was computed in. Rows from before the column have no
-- place; their expansion is computed and stored again when it is next read.
ALTER TABLE value_set_expansions ADD COLUMN IF NOT EXISTS ord INTEGER;

-- ── Concept Maps ───────────────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS concept_maps (
    id            TEXT PRIMARY KEY,
    url           TEXT NOT NULL UNIQUE,
    version       TEXT,
    name          TEXT,
    title         TEXT,
    source_uri    TEXT,
    target_uri    TEXT,
    status        TEXT NOT NULL DEFAULT 'active',
    resource_json JSONB,
    created_at    TEXT NOT NULL,
    -- See code_systems.authority_rank.
    authority_rank INTEGER
);

-- ── Concept Map Elements ───────────────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS concept_map_elements (
    id            BIGSERIAL PRIMARY KEY,
    map_id        TEXT NOT NULL REFERENCES concept_maps(id) ON DELETE CASCADE,
    source_system TEXT NOT NULL,
    source_code   TEXT NOT NULL,
    target_system TEXT NOT NULL,
    target_code   TEXT NOT NULL,
    equivalence   TEXT NOT NULL DEFAULT 'equivalent'
);
CREATE INDEX IF NOT EXISTS idx_map_source
    ON concept_map_elements(map_id, source_system, source_code);

-- ── Transitive ancestor closure ────────────────────────────────────────────────
-- Precomputed (ancestor, descendant) pairs for every code system, including
-- self-links (code, code). Populated at import time for each code system so
-- is-a, descendent-of, generalizes, and $subsumes queries are O(1) index
-- lookups rather than O(depth) recursive CTEs. Mirrors the SQLite
-- concept_closure table at backends/sqlite/schema.rs.
CREATE TABLE IF NOT EXISTS concept_closure (
    system_id       TEXT NOT NULL REFERENCES code_systems(id) ON DELETE CASCADE,
    ancestor_code   TEXT NOT NULL,
    descendant_code TEXT NOT NULL,
    PRIMARY KEY (system_id, ancestor_code, descendant_code)
);
-- Reverse lookup: all ancestors of a given descendant code.
CREATE INDEX IF NOT EXISTS idx_closure_descendant
    ON concept_closure(system_id, descendant_code);
-- Systems whose closure was kept across a deferred (chunked) write and no
-- longer covers every concept; rebuilt at the next finalize or startup.
CREATE TABLE IF NOT EXISTS concept_closure_stale (
    system_id TEXT PRIMARY KEY REFERENCES code_systems(id) ON DELETE CASCADE
);
-- Systems whose closure was not built because of its size. Reads that need it
-- are refused instead of answering from an absent or outdated closure. It is
-- not measured again under `row_limit` or less until the system is written.
CREATE TABLE IF NOT EXISTS concept_closure_refused (
    system_id TEXT PRIMARY KEY REFERENCES code_systems(id) ON DELETE CASCADE,
    row_limit BIGINT NOT NULL
);

-- ── $closure tables ───────────────────────────────────────────────────────────
-- The closure tables clients keep on the server with `$closure`: the concepts
-- a client has sent, each with the ancestors it had when it was added, and
-- the entries (narrower code, broader code) between them, each stamped with
-- the table version that added it. A table that is initialised again gets a
-- new id (an identity column never reuses one), so its rows are never taken for
-- those of the table it replaced. Mirrored in backends/sqlite/schema.rs.
CREATE TABLE IF NOT EXISTS closure_tables (
    id             BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    name           TEXT    NOT NULL UNIQUE,
    version        BIGINT  NOT NULL DEFAULT 0,
    concept_count  BIGINT  NOT NULL DEFAULT 0,
    ancestor_count BIGINT  NOT NULL DEFAULT 0,
    entry_count    BIGINT  NOT NULL DEFAULT 0,
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- The `tx-resource` code systems a table was initialised with.
CREATE TABLE IF NOT EXISTS closure_table_resources (
    table_id      BIGINT  NOT NULL,
    seq           BIGINT  NOT NULL,
    resource_json TEXT    NOT NULL,
    PRIMARY KEY (table_id, seq)
);
CREATE TABLE IF NOT EXISTS closure_table_concepts (
    table_id   BIGINT  NOT NULL,
    system_url TEXT    NOT NULL,
    code       TEXT    NOT NULL,
    version    BIGINT  NOT NULL,
    PRIMARY KEY (table_id, system_url, code)
);
CREATE INDEX IF NOT EXISTS idx_closure_table_concepts_version
    ON closure_table_concepts(table_id, version);
CREATE TABLE IF NOT EXISTS closure_table_ancestors (
    table_id   BIGINT  NOT NULL,
    system_url TEXT    NOT NULL,
    code       TEXT    NOT NULL,
    ancestor   TEXT    NOT NULL,
    PRIMARY KEY (table_id, system_url, code, ancestor)
);
-- Reverse lookup: the concepts of a table that have a given ancestor.
CREATE INDEX IF NOT EXISTS idx_closure_table_ancestors_ancestor
    ON closure_table_ancestors(table_id, system_url, ancestor);
CREATE TABLE IF NOT EXISTS closure_table_entries (
    table_id    BIGINT  NOT NULL,
    system_url  TEXT    NOT NULL,
    source_code TEXT    NOT NULL,
    target_code TEXT    NOT NULL,
    version     BIGINT  NOT NULL,
    PRIMARY KEY (table_id, system_url, source_code, target_code)
);
CREATE INDEX IF NOT EXISTS idx_closure_table_entries_version
    ON closure_table_entries(table_id, version);

-- ── Bootstrap import ledger ───────────────────────────────────────────────────
-- Records which files in HTS_BOOTSTRAP_DIR have already been imported, keyed on
-- file name with the SHA-256 of the file's contents. On every startup the
-- bootstrap sync stats each file in the directory and skips re-importing those
-- whose (size_bytes, mtime_unix) match the recorded values, falling back to a
-- full content hash only when the cheap stat disagrees — so unchanged files
-- (including multi-GB SNOMED/LOINC archives) are recognized without re-reading
-- their contents, while newly added files and updated terminology releases are
-- still picked up. `languages` records the BCP-47 filter that was applied so a
-- changed HTS_IMPORT_LANGUAGES re-triggers import of affected files, and
-- `snomed_edition` does the same for HTS_SNOMED_ARCHIVE_EDITIONS and for the
-- rules that detect the edition.
CREATE TABLE IF NOT EXISTS bootstrap_imports (
    path          TEXT PRIMARY KEY,
    content_hash  TEXT NOT NULL,
    size_bytes    BIGINT NOT NULL,
    mtime_unix    BIGINT,
    languages     TEXT NOT NULL DEFAULT '',
    snomed_edition TEXT NOT NULL DEFAULT '',
    imported_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- Bring pre-existing ledgers up to the current shape (idempotent).
ALTER TABLE bootstrap_imports ADD COLUMN IF NOT EXISTS mtime_unix BIGINT;
ALTER TABLE bootstrap_imports ADD COLUMN IF NOT EXISTS languages TEXT NOT NULL DEFAULT '';
ALTER TABLE bootstrap_imports ADD COLUMN IF NOT EXISTS snomed_edition TEXT NOT NULL DEFAULT '';

-- Resources a bootstrap file's last import left out because a REST resource
-- held their canonical or id. The file is skipped while every one of them is
-- still held, and imported again once one is free. `version` is '' when the
-- source states none.
CREATE TABLE IF NOT EXISTS bootstrap_refusals (
    path          TEXT NOT NULL,
    resource_type TEXT NOT NULL,
    source_id     TEXT NOT NULL,
    url           TEXT NOT NULL,
    version       TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (path, resource_type, source_id, url, version)
);

-- ── Provenance backfill ────────────────────────────────────────────────────────
-- `authority_rank` records whether the package that shipped a row actually owns
-- the canonical URL it claims. It cannot be derived after the fact — nothing
-- already stored on the row says which package supplied it — so a database that
-- predates the column must re-import its packages to learn the truth.
--
-- Adding the column is therefore the signal to invalidate the `.tgz` entries in
-- the bootstrap ledger, so the next startup re-imports those packages and stamps
-- the ranks. Without this the column would sit at its DEFAULT 0 on every existing
-- row (readers coalesce NULL to 0) and the fix would be a silent no-op on any
-- server with a persistent database: the ledger skips any file whose size and
-- mtime are unchanged, so packages would never re-import and never stamp a rank.
--
-- Only `.tgz` rows are cleared. The multi-GB SNOMED/LOINC/RxNorm archives keep
-- their ledger entries and are not re-imported — they come from native importers
-- that are authoritative by construction and have nothing to learn from a reload.
-- Must run after bootstrap_imports exists, hence its position at the end.
DO $$
DECLARE
    added boolean := false;
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_attribute
        WHERE attrelid = 'code_systems'::regclass
          AND attname = 'authority_rank' AND NOT attisdropped
    ) THEN
        ALTER TABLE code_systems ADD COLUMN authority_rank INTEGER;
        added := true;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_attribute
        WHERE attrelid = 'value_sets'::regclass
          AND attname = 'authority_rank' AND NOT attisdropped
    ) THEN
        ALTER TABLE value_sets ADD COLUMN authority_rank INTEGER;
        added := true;
    END IF;

    IF NOT EXISTS (
        SELECT 1 FROM pg_attribute
        WHERE attrelid = 'concept_maps'::regclass
          AND attname = 'authority_rank' AND NOT attisdropped
    ) THEN
        ALTER TABLE concept_maps ADD COLUMN authority_rank INTEGER;
        added := true;
    END IF;

    IF added THEN
        DELETE FROM bootstrap_imports WHERE path LIKE '%.tgz';
    END IF;
END $$;

-- ── ICD-9-CM re-import backfill (issue #802) ────────────────────────────────────
-- The importer previously required a pipe delimiter that the real bundled CMS
-- file never has, so every code silently failed to parse while the file was
-- still recorded as a successfully-imported ledger row. Fixing the parser
-- alone does not repair a database that already has that stale, content-hash-
-- unchanged row — it would be skipped on every future restart. This clears it
-- exactly once, using a sentinel row (rather than a new column, since this fix
-- needs no schema change) to detect whether it has already run. Postgres
-- LIKE is case-sensitive, unlike SQLite's, hence ILIKE here.
DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM bootstrap_imports WHERE path = '#migration:icd9cm-space-delimited-802'
    ) THEN
        DELETE FROM bootstrap_imports WHERE path ILIKE '%icd-9-cm%' OR path ILIKE '%icd9cm%';
        INSERT INTO bootstrap_imports (path, content_hash, size_bytes)
        VALUES ('#migration:icd9cm-space-delimited-802', '', 0);
    END IF;
END $$;

-- ── Native importer rank backfill (issue #2899) ────────────────────────────────
-- Rank the CodeSystem rows the native importers wrote as owned (0). They were
-- left NULL when they predate authority_rank, and ranked 1 (unknown) by every
-- importer but SNOMED CT and LOINC, so an unattributed bundle could replace
-- them; their ledger entries are kept, so they are never re-imported to be
-- ranked. Only the importer's own row is promoted, matched by URL and by the
-- id the importer assigns (alone or followed by '|<version>'): another
-- source's row at the same URL keeps its rank (#3160), and so does a
-- 'not-present' row, which is a package placeholder.
-- The (URL, id) list is `crate::import::NATIVE_OWNED_SYSTEMS`; a test keeps
-- the two in step. Mirrors sqlite/schema.rs::migrate_native_authority_rank.
DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM bootstrap_imports WHERE path = '#migration:native-authority-rank-2899'
    ) THEN
        UPDATE code_systems SET authority_rank = 0
         WHERE (authority_rank IS NULL OR authority_rank = 1)
           AND content <> 'not-present'
           AND (
               (url = 'http://snomed.info/sct' AND (id = 'snomed-ct' OR id LIKE 'snomed-ct|%'))
            OR (url = 'http://loinc.org' AND (id = 'loinc' OR id LIKE 'loinc|%'))
            OR (url = 'http://www.nlm.nih.gov/research/umls/rxnorm' AND (id = 'rxnorm' OR id LIKE 'rxnorm|%'))
            OR (url = 'http://unitsofmeasure.org' AND (id = 'ucum' OR id LIKE 'ucum|%'))
            OR (url = 'http://hl7.org/fhir/sid/icd-10-cm' AND (id = 'icd10cm' OR id LIKE 'icd10cm|%'))
            OR (url = 'http://hl7.org/fhir/sid/icd-9-cm' AND (id = 'icd9cm' OR id LIKE 'icd9cm|%'))
            OR (url = 'http://hl7.org/fhir/sid/ndc' AND (id = 'ndc' OR id LIKE 'ndc|%'))
            OR (url = 'http://www.nlm.nih.gov/mesh' AND (id = 'mesh' OR id LIKE 'mesh|%'))
            OR (url = 'http://ncicb.nci.nih.gov/xml/owl/EVS/Thesaurus.owl' AND (id = 'nci-thesaurus' OR id LIKE 'nci-thesaurus|%'))
            OR (url = 'http://nucc.org/provider-taxonomy' AND (id = 'nucc' OR id LIKE 'nucc|%'))
            OR (url = 'http://dicom.nema.org/resources/ontology/DCM' AND (id = 'dicom' OR id LIKE 'dicom|%'))
           );
        INSERT INTO bootstrap_imports (path, content_hash, size_bytes)
        VALUES ('#migration:native-authority-rank-2899', '', 0);
    END IF;
END $$;

-- ── Native ConceptMap rank backfill (issue #3158) ──────────────────────────────
-- Rank the association-refset ConceptMap rows the SNOMED CT RF2 importer wrote
-- as owned (0). They were left NULL or ranked 1 (unknown), so an unattributed
-- bundle could replace them, and the archive is not re-imported to rank them.
-- Only the importer's own row is promoted: its URL is the association-map
-- prefix followed by a refset id and its id is 'snomed-assoc-' followed by the
-- same refset id. A map another source stored at such a URL keeps its rank.
-- Mirrors sqlite/schema.rs::migrate_native_concept_map_authority_rank; a test
-- keeps the literals in step with the importer's constants.
DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM bootstrap_imports
         WHERE path = '#migration:native-concept-map-authority-rank-3158'
    ) THEN
        UPDATE concept_maps SET authority_rank = 0
         WHERE (authority_rank IS NULL OR authority_rank = 1)
           AND left(url, length('http://snomed.info/sct?fhir_cm=')) = 'http://snomed.info/sct?fhir_cm='
           AND id = 'snomed-assoc-' || substr(url, length('http://snomed.info/sct?fhir_cm=') + 1);
        INSERT INTO bootstrap_imports (path, content_hash, size_bytes)
        VALUES ('#migration:native-concept-map-authority-rank-3158', '', 0);
    END IF;
END $$;

-- ── SNOMED CT edition versions (issue #4049) ──────────────────────────────────
-- The SNOMED CT RF2 importer used to store only the release date as the version
-- ('20250101'); it now stores the edition's version URI
-- ('http://snomed.info/sct/{module}/version/{date}'). Rewrite the importer's own
-- rows (id 'snomed-ct', alone or followed by '|<version>') from a bare date to
-- the International Edition's URI, so a re-import of the same release updates
-- the row instead of adding a second copy. Editions could not be told apart
-- before, so every such row is taken to be the International Edition. A row
-- whose target version already exists is left alone. The cached expansions of
-- stored ValueSets carry the resolved version and are rewritten the same way.
-- Mirrors sqlite/schema.rs::migrate_snomed_edition_versions; a test keeps the
-- literals in step with the Rust constants.
DO $$
DECLARE
    relabelled integer;
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM bootstrap_imports WHERE path = '#migration:snomed-edition-versions-4049'
    ) THEN
        UPDATE code_systems cs
           SET version = 'http://snomed.info/sct/900000000000207008/version/' || cs.version,
               resource_json = CASE WHEN cs.resource_json IS NULL THEN NULL
                   ELSE jsonb_set(cs.resource_json, '{version}',
                       to_jsonb('http://snomed.info/sct/900000000000207008/version/' || cs.version))
                   END
         WHERE cs.url = 'http://snomed.info/sct'
           AND (cs.id = 'snomed-ct' OR cs.id LIKE 'snomed-ct|%')
           AND cs.version ~ '^[0-9]{8}$'
           AND NOT EXISTS (
               SELECT 1 FROM code_systems other
                WHERE other.url = cs.url
                  AND other.version = 'http://snomed.info/sct/900000000000207008/version/' || cs.version);
        GET DIAGNOSTICS relabelled = ROW_COUNT;
        UPDATE value_set_expansions
           SET version = 'http://snomed.info/sct/900000000000207008/version/' || version
         WHERE system_url = 'http://snomed.info/sct' AND version ~ '^[0-9]{8}$';
        INSERT INTO bootstrap_imports (path, content_hash, size_bytes)
        VALUES ('#migration:snomed-edition-versions-4049', '', 0);
        IF relabelled > 0 THEN
            RAISE WARNING 'Relabelled % SNOMED CT release(s) imported before edition support as the International Edition. If one of them is a national edition, delete it and import its archive again.', relabelled;
        END IF;
    END IF;
END $$;
";

#[cfg(test)]
mod tests {
    /// The PostgreSQL backfill lists the native systems as SQL literals; it
    /// must name exactly [`crate::import::NATIVE_OWNED_SYSTEMS`].
    #[test]
    fn native_backfill_names_every_native_owned_system() {
        let start = super::SCHEMA
            .find("#migration:native-authority-rank-2899")
            .expect("the native backfill block");
        let block = &super::SCHEMA[start..];
        let block = &block[..block.find("END $$;").unwrap()];
        let listed = block.matches("'http").count();
        assert_eq!(listed, crate::import::NATIVE_OWNED_SYSTEMS.len(), "{block}");
        for (url, id) in crate::import::NATIVE_OWNED_SYSTEMS {
            let condition = format!("(url = '{url}' AND (id = '{id}' OR id LIKE '{id}|%'))");
            assert!(block.contains(&condition), "{condition} is missing");
        }
    }

    /// The PostgreSQL edition-version rewrite writes the International
    /// Edition's version URI prefix and the importer's URL and id as SQL
    /// literals; they must be the Rust constants.
    #[test]
    fn snomed_edition_version_rewrite_uses_the_importer_constants() {
        use crate::import::snomed_rf2::SNOMED_ID;
        use crate::snomed_edition::{INTERNATIONAL_EDITION, SNOMED_URL, version_uri};

        let start = super::SCHEMA
            .find("#migration:snomed-edition-versions-4049")
            .expect("the SNOMED CT edition version block");
        let block = &super::SCHEMA[start..];
        let block = &block[..block.find("END $$;").unwrap()];
        let prefix = format!("'{}'", version_uri(INTERNATIONAL_EDITION, ""));
        assert_eq!(block.matches(prefix.as_str()).count(), 4, "{block}");
        assert!(
            block.contains(&format!("cs.url = '{SNOMED_URL}'")),
            "{block}"
        );
        assert!(
            block.contains(&format!("system_url = '{SNOMED_URL}'")),
            "{block}"
        );
        let id_condition = format!("(cs.id = '{SNOMED_ID}' OR cs.id LIKE '{SNOMED_ID}|%')");
        assert!(block.contains(&id_condition), "{block}");
    }

    /// The PostgreSQL ConceptMap backfill writes the SNOMED CT association-map
    /// prefixes as SQL literals; they must be the importer's constants.
    #[test]
    fn native_concept_map_backfill_uses_the_importer_prefixes() {
        use crate::import::snomed_rf2::{SNOMED_ASSOC_MAP_ID_PREFIX, SNOMED_ASSOC_MAP_URL_PREFIX};

        let start = super::SCHEMA
            .find("#migration:native-concept-map-authority-rank-3158")
            .expect("the native ConceptMap backfill block");
        let block = &super::SCHEMA[start..];
        let block = &block[..block.find("END $$;").unwrap()];
        let url_literal = format!("'{SNOMED_ASSOC_MAP_URL_PREFIX}'");
        assert_eq!(block.matches(url_literal.as_str()).count(), 3, "{block}");
        let id_condition = format!("id = '{SNOMED_ASSOC_MAP_ID_PREFIX}' || substr(url");
        assert!(block.contains(id_condition.as_str()), "{block}");
    }
}

/// Shared by base schema DDL and identity migration on the same database.
pub(super) const HTS_SCHEMA_LOCK: i64 = 0x4854_535f_5343_484du64 as i64; // "HTS_SCHM"

/// Apply the HTS PostgreSQL schema to the given client connection.
///
/// Safe to call on every startup — all statements are idempotent. Concurrent
/// callers are serialized via a session-scoped advisory lock so that racing
/// `CREATE EXTENSION IF NOT EXISTS pg_trgm` calls cannot collide on
/// `pg_extension_name_index` (Postgres's `IF NOT EXISTS` guard is not
/// transactional with concurrent writers).
pub async fn apply(client: &tokio_postgres::Client) -> Result<(), tokio_postgres::Error> {
    client
        .execute("SELECT pg_advisory_lock($1)", &[&HTS_SCHEMA_LOCK])
        .await?;
    let result = client.batch_execute(SCHEMA).await;
    // Always release the lock, even if schema apply failed.
    let _ = client
        .execute("SELECT pg_advisory_unlock($1)", &[&HTS_SCHEMA_LOCK])
        .await;
    result
}

/// The name of the index [`ensure_code_case_index`] creates.
pub const CODE_CASE_INDEX: &str = "idx_concepts_code_fold";

/// The statement that finds the stored spellings of codes written in another
/// case (`backends/postgres/code_case.rs`): `$1` the code system, `$2` the
/// codes to find as written (their lower-case forms among them), `$3` the
/// codes folded to lower case. The first branch is a lookup in the unique
/// `(system_id, code)` index, the second in [`CODE_CASE_INDEX`], whose
/// expression and predicate it repeats. Public so that a test can read its
/// plan.
pub const CODE_CASE_PROBE_SQL: &str = "SELECT code FROM concepts \
      WHERE system_id = $1 AND code = ANY($2::text[]) \
     UNION \
     SELECT code FROM concepts \
      WHERE system_id = $1 \
        AND code COLLATE \"C\" <> lower(code COLLATE \"C\") \
        AND lower(code COLLATE \"C\") = ANY($3::text[])";

/// Create the index that finds a code written in another case than it is
/// stored in, for code systems that are not case sensitive (#4130).
///
/// It is a partial index: only concepts whose code has an upper-case ASCII
/// letter are in it, keyed by `(system_id, lower(code COLLATE "C"))`. A code
/// without one is its own lower-case form and is found through the unique
/// `(system_id, code)` index, so numeric code systems (SNOMED CT, RxNorm,
/// NDC) add no entry. `lower()` under the C collation folds the ASCII letters
/// only, whatever the locale of the database. See
/// [`crate::backends::code_case`].
///
/// On a database from before the index existed this reads `concepts` once
/// (and blocks writes to it meanwhile, as any plain `CREATE INDEX` does) and
/// empties `value_set_expansions`, in one transaction. That is a one-off,
/// logged with its duration; later starts find the index and do nothing. An older `hts` binary keeps working on the database
/// afterwards: PostgreSQL maintains the index for its writes too.
///
/// Concurrent callers are serialized by the schema advisory lock.
pub async fn ensure_code_case_index(
    client: &tokio_postgres::Client,
) -> Result<(), tokio_postgres::Error> {
    let name = CODE_CASE_INDEX;
    let exists = async || {
        client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM pg_indexes \
                 WHERE schemaname = current_schema() AND indexname = $1)",
                &[&name],
            )
            .await
            .map(|row| row.get::<_, bool>(0))
    };
    if exists().await? {
        return Ok(());
    }
    client
        .execute("SELECT pg_advisory_lock($1)", &[&HTS_SCHEMA_LOCK])
        .await?;
    let result = async {
        // Another instance may have built it while this one waited.
        if exists().await? {
            return Ok(());
        }
        let has_concepts: bool = client
            .query_one("SELECT EXISTS(SELECT 1 FROM concepts)", &[])
            .await?
            .get(0);
        if has_concepts {
            tracing::info!(
                index = name,
                "Building the index for codes written in another case; this reads every concept once"
            );
        }
        let started = std::time::Instant::now();
        // One transaction: the index is what says "done" to the next start,
        // so it must not exist unless the stored expansions are gone. A
        // start that is interrupted here leaves neither change behind and
        // the next start does both again.
        //
        // The expansions go because a release that compared every code
        // exactly stored them, and they may lack codes this one finds. They
        // are a cache: the next `$expand` of each value set computes it
        // again.
        client.batch_execute("BEGIN").await?;
        let step = async {
            let dropped = client
                .execute("DELETE FROM value_set_expansions", &[])
                .await?;
            client
                .batch_execute(&format!(
                    "CREATE INDEX IF NOT EXISTS {name} \
                         ON concepts (system_id, lower(code COLLATE \"C\")) \
                      WHERE code COLLATE \"C\" <> lower(code COLLATE \"C\")"
                ))
                .await?;
            client.batch_execute("COMMIT").await?;
            Ok::<u64, tokio_postgres::Error>(dropped)
        }
        .await;
        let dropped = match step {
            Ok(dropped) => dropped,
            Err(error) => {
                let _ = client.batch_execute("ROLLBACK").await;
                return Err(error);
            }
        };
        if has_concepts || dropped > 0 {
            tracing::info!(
                index = name,
                elapsed_ms = started.elapsed().as_millis() as u64,
                stored_expansion_rows_dropped = dropped,
                "Built the index for codes written in another case"
            );
        }
        Ok(())
    }
    .await;
    // Always release the lock, even when the build failed.
    let _ = client
        .execute("SELECT pg_advisory_unlock($1)", &[&HTS_SCHEMA_LOCK])
        .await;
    result
}

/// Build (or rebuild) the transitive ancestor closure for one code system.
///
/// Deletes any existing closure rows for `system_id`, then recomputes the
/// full set of `(ancestor, descendant)` pairs — including self-links
/// `(code, code)`.
///
/// Uses a Rust-based BFS rather than a recursive SQL CTE. The CTE approach
/// requires Postgres to maintain a working-table that grows to O(closure_size)
/// rows — for SNOMED CT (~20M pairs) the CTE alone takes minutes. The BFS (see
/// [`Walk`]) completes the same work in tens of seconds.
///
/// A hierarchy whose closure would take more than [`MAX_CLOSURE_ROWS`] rows is
/// refused with [`HtsError::TooCostly`], before anything is written.
///
/// Inserts are batched via UNNEST (parallel arrays) to amortise per-statement
/// roundtrip cost. All inserts share a single transaction so the ~20M rows for
/// SNOMED CT commit in one WAL flush.
///
/// Mirrors `backends::sqlite::schema::build_concept_closure`.
pub async fn build_concept_closure_pg(
    client: &mut tokio_postgres::Client,
    system_id: &str,
) -> Result<(), HtsError> {
    build_concept_closure_within(client, system_id, MAX_CLOSURE_ROWS).await
}

/// [`build_concept_closure_pg`] with another limit than [`MAX_CLOSURE_ROWS`].
pub async fn build_concept_closure_within(
    client: &mut tokio_postgres::Client,
    system_id: &str,
    max_rows: usize,
) -> Result<(), HtsError> {
    let tx = client.transaction().await.map_err(db)?;
    write_concept_closure(&tx, system_id, max_rows).await?;
    tx.commit().await.map_err(db)
}

fn db(error: tokio_postgres::Error) -> HtsError {
    HtsError::StorageError(error_chain(&error))
}

/// Refuses `system_id` with [`HtsError::TooCostly`] when its closure would
/// take more than `max_rows` rows. Builds nothing.
pub(crate) async fn ensure_closure_within(
    tx: &impl tokio_postgres::GenericClient,
    system_id: &str,
    max_rows: usize,
) -> Result<(), HtsError> {
    let concepts = concept_codes(tx, system_id).await?;
    load_hierarchy(tx, system_id, &concepts)
        .await?
        .ensure_closure_within(max_rows)
}

async fn concept_codes(
    tx: &impl tokio_postgres::GenericClient,
    system_id: &str,
) -> Result<Vec<String>, HtsError> {
    let rows = tx
        .query(
            "SELECT code FROM concepts WHERE system_id = $1",
            &[&system_id],
        )
        .await
        .map_err(db)?;
    Ok(rows.into_iter().map(|r| r.get(0)).collect())
}

async fn load_hierarchy<'a>(
    tx: &impl tokio_postgres::GenericClient,
    system_id: &str,
    concepts: &'a [String],
) -> Result<Hierarchy<'a>, HtsError> {
    let mut hierarchy = Hierarchy::new(concepts);
    let rows = tx
        .query(
            "SELECT parent_code, child_code FROM concept_hierarchy WHERE system_id = $1",
            &[&system_id],
        )
        .await
        .map_err(db)?;
    for row in &rows {
        hierarchy.add_edge(row.get(0), row.get(1));
    }
    Ok(hierarchy)
}

/// Builds the closure within the caller's transaction, including uncommitted
/// concepts. One of more than `max_rows` rows is refused with
/// [`HtsError::TooCostly`], before anything is written.
pub(crate) async fn write_concept_closure(
    tx: &impl tokio_postgres::GenericClient,
    system_id: &str,
    max_rows: usize,
) -> Result<(), HtsError> {
    // Do the whole build in ONE transaction that first pins the parent
    // `code_systems` row with `FOR SHARE`. A concurrent `DELETE FROM
    // code_systems` (e.g. `delete_normalized` removing a CodeSystem, which
    // cascades to concepts/hierarchy/closure) then blocks until we commit and
    // can't drop the row mid-build — which would otherwise make the closure
    // INSERTs below violate `concept_closure_system_id_fkey`. If the row is
    // already gone, another writer deleted the system first, so there is
    // nothing to build.
    if tx
        .query_opt(
            "SELECT 1 FROM code_systems WHERE id = $1 FOR SHARE",
            &[&system_id],
        )
        .await
        .map_err(db)?
        .is_none()
    {
        return Ok(());
    }

    // Load all concept codes for this system (within the locked snapshot).
    let concepts = concept_codes(tx, system_id).await?;
    let hierarchy = load_hierarchy(tx, system_id, &concepts).await?;
    hierarchy.ensure_closure_within(max_rows)?;

    // BFS from every concept to enumerate descendants. Batch the resulting
    // pairs in chunks of `BATCH` before flushing to PG via UNNEST.
    const BATCH: usize = 50_000;
    let mut anc_batch: Vec<&str> = Vec::with_capacity(BATCH);
    let mut des_batch: Vec<&str> = Vec::with_capacity(BATCH);

    tx.execute(
        "DELETE FROM concept_closure WHERE system_id = $1",
        &[&system_id],
    )
    .await
    .map_err(db)?;
    tx.execute(
        "DELETE FROM concept_closure_stale WHERE system_id = $1",
        &[&system_id],
    )
    .await
    .map_err(db)?;
    tx.execute(
        "DELETE FROM concept_closure_refused WHERE system_id = $1",
        &[&system_id],
    )
    .await
    .map_err(db)?;

    let insert_sql = "INSERT INTO concept_closure (system_id, ancestor_code, descendant_code)
         SELECT $1, anc, des
         FROM UNNEST($2::text[], $3::text[]) AS t(anc, des)
         ON CONFLICT DO NOTHING";

    let mut cycles = crate::backends::closure::HierarchyCycles::default();
    let mut walk = Walk::new(&hierarchy);
    for (position, ancestor) in concepts.iter().enumerate() {
        for &descendant in walk.descendants(position) {
            anc_batch.push(ancestor);
            des_batch.push(&concepts[descendant]);
            if anc_batch.len() >= BATCH {
                tx.execute(insert_sql, &[&system_id, &anc_batch, &des_batch])
                    .await
                    .map_err(db)?;
                anc_batch.clear();
                des_batch.clear();
            }
        }
        if walk.started_in_a_cycle() {
            cycles.found(ancestor);
        }
    }
    cycles.report(system_id);

    if !anc_batch.is_empty() {
        tx.execute(insert_sql, &[&system_id, &anc_batch, &des_batch])
            .await
            .map_err(db)?;
    }

    Ok(())
}

/// One-time backfill: write the hierarchy edges that the code systems stored
/// by an earlier release state in properties that release did not read (see
/// [`PropertyBackfill`](crate::import::hierarchy_edges::PropertyBackfill)).
/// Mirrors `sqlite/schema.rs::migrate_property_hierarchy`, which says what is
/// written and why an earlier release keeps working on the database.
///
/// One transaction that holds the schema advisory lock: of two servers that
/// start on one database, the second waits for the first, finds the ledger
/// row and does nothing. The ledger row is written in that transaction, so
/// it exists only once the edges do. [`migrate_concept_closure_pg`], which
/// runs next, rebuilds the closures of the code systems marked stale here.
pub async fn migrate_property_hierarchy_pg(
    client: &mut tokio_postgres::Client,
) -> Result<(), tokio_postgres::Error> {
    use crate::import::hierarchy_edges::{
        CodeSpellings, PROPERTY_HIERARCHY_MARKER, PropertyBackfill, stated_edge,
    };

    const RAN: &str = "SELECT 1 FROM bootstrap_imports WHERE path = $1";
    if client
        .query_opt(RAN, &[&PROPERTY_HIERARCHY_MARKER])
        .await?
        .is_some()
    {
        return Ok(());
    }
    let started = std::time::Instant::now();
    let tx = client
        .build_transaction()
        .isolation_level(tokio_postgres::IsolationLevel::ReadCommitted)
        .start()
        .await?;
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&HTS_SCHEMA_LOCK])
        .await?;
    if tx
        .query_opt(RAN, &[&PROPERTY_HIERARCHY_MARKER])
        .await?
        .is_some()
    {
        return Ok(());
    }

    let mut backfill = PropertyBackfill::default();
    for row in tx
        .query(
            "SELECT id, resource_json->'property', resource_json->>'caseSensitive'
             FROM   code_systems
             WHERE  jsonb_typeof(resource_json->'property') = 'array'",
            &[],
        )
        .await?
    {
        let declared: Option<serde_json::Value> = row.get(1);
        let case_sensitive = row
            .get::<_, Option<String>>(2)
            .and_then(|text| text.parse::<bool>().ok());
        backfill.declare(row.get(0), declared.as_ref(), case_sensitive);
    }

    // (concept code, kind, value) of every stored property that states an
    // edge, by code system.
    let mut stated: std::collections::BTreeMap<String, Vec<(String, _, String)>> =
        std::collections::BTreeMap::new();
    for property in backfill.property_codes() {
        for row in tx
            .query(
                "SELECT c.system_id, c.code, p.value
                 FROM   concept_properties p
                 JOIN   concepts c ON c.id = p.concept_id
                 WHERE  p.property = $1 AND p.value_type = 'code'",
                &[&property],
            )
            .await?
        {
            let system_id: String = row.get(0);
            if let Some(kind) = backfill.kind(&system_id, &property) {
                stated
                    .entry(system_id)
                    .or_default()
                    .push((row.get(1), kind, row.get(2)));
            }
        }
    }

    let mut systems = 0usize;
    let mut edges = 0u64;
    for (system_id, rows) in &stated {
        let case_sensitive = backfill.case_sensitive(system_id);
        let codes: Vec<String> = if case_sensitive == Some(true) {
            Vec::new()
        } else {
            tx.query(
                "SELECT code FROM concepts WHERE system_id = $1",
                &[system_id],
            )
            .await?
            .into_iter()
            .map(|row| row.get(0))
            .collect()
        };
        let spellings = (case_sensitive != Some(true))
            .then(|| CodeSpellings::new(codes.iter().map(String::as_str), case_sensitive));
        let (parents, children): (Vec<String>, Vec<String>) = rows
            .iter()
            .filter_map(|(concept, kind, value)| {
                stated_edge(*kind, concept, value, spellings.as_ref())
            })
            .unzip();
        let mut added = 0u64;
        const BATCH: usize = 50_000;
        for (parents, children) in parents.chunks(BATCH).zip(children.chunks(BATCH)) {
            added += tx
                .execute(
                    "INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
                     SELECT $1, parent, child
                     FROM UNNEST($2::text[], $3::text[]) AS t(parent, child)
                     ON CONFLICT DO NOTHING",
                    &[system_id, &parents, &children],
                )
                .await?;
        }
        if added > 0 {
            tx.execute(
                "INSERT INTO concept_closure_stale (system_id) VALUES ($1)
                 ON CONFLICT DO NOTHING",
                &[system_id],
            )
            .await?;
            systems += 1;
            edges += added;
        }
    }

    tx.execute(
        "INSERT INTO bootstrap_imports (path, content_hash, size_bytes) VALUES ($1, '', 0)",
        &[&PROPERTY_HIERARCHY_MARKER],
    )
    .await?;
    tx.commit().await?;

    if systems > 0 {
        tracing::info!(
            code_systems = systems,
            edges,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Added the hierarchy edges that stored code systems state in parent/child \
             properties under other codes than `parent`; their closures are rebuilt next"
        );
    }
    Ok(())
}

/// Refuses a read that needs the closure of `system_id` when that closure was
/// not built because of its size. Every query on `concept_closure` that
/// answers a request comes after this check, one round trip for a primary-key
/// lookup.
///
/// # Errors
///
/// [`HtsError::TooCostly`] naming the code system.
pub(crate) async fn ensure_closure_usable(
    client: &tokio_postgres::Client,
    system_id: &str,
) -> Result<(), HtsError> {
    let refused = client
        .query_typed_opt(
            "SELECT cs.url || COALESCE('|' || cs.version, '')
             FROM   concept_closure_refused r
             JOIN   code_systems cs ON cs.id = r.system_id
             WHERE  r.system_id = $1",
            &[(&system_id, tokio_postgres::types::Type::TEXT)],
        )
        .await
        .map_err(db)?;
    refused.map_or(Ok(()), |row| Err(refused_closure(row.get(0))))
}

/// Records that the closure of `system_id` takes more than `max_rows` rows, in
/// the transaction that measured it, so that a write in between stays marked
/// as stale. The first time, the stored expansions go too: any of them may have been answered from the
/// closure the system had, or as if it had no hierarchy. An expansion that
/// excludes by hierarchy may hold no concept of the system, so it cannot be
/// told from the others.
async fn mark_closure_refused(
    tx: &impl tokio_postgres::GenericClient,
    system_id: &str,
    max_rows: usize,
) -> Result<(), HtsError> {
    let row_limit = row_limit(max_rows);
    let known = tx
        .execute(
            "UPDATE concept_closure_refused SET row_limit = $2 WHERE system_id = $1",
            &[&system_id, &row_limit],
        )
        .await
        .map_err(db)?;
    if known == 0 {
        tx.execute(
            "INSERT INTO concept_closure_refused (system_id, row_limit) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
            &[&system_id, &row_limit],
        )
        .await
        .map_err(db)?;
        tx.execute("DELETE FROM value_set_expansions", &[])
            .await
            .map_err(db)?;
    }
    tx.execute(
        "DELETE FROM concept_closure_stale WHERE system_id = $1",
        &[&system_id],
    )
    .await
    .map(drop)
    .map_err(db)
}

/// `max_rows` as stored in `concept_closure_refused.row_limit`.
fn row_limit(max_rows: usize) -> i64 {
    i64::try_from(max_rows).unwrap_or(i64::MAX)
}

/// [`build_concept_closure_within`] that also records a refusal. Returns
/// whether it built the closure: `false` when another server did so first.
///
/// Two servers that start together both find the same code systems to
/// build. One closure at a time per code system, and the second server looks
/// again once it holds the lock: it then finds the closure the first one
/// built, or its refusal, and builds nothing.
async fn build_or_refuse_closure(
    client: &mut tokio_postgres::Client,
    system_id: &str,
    canonical: &str,
    max_rows: usize,
) -> Result<bool, HtsError> {
    let tx = client.transaction().await.map_err(db)?;
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        &[&format!("hts-concept-closure:{system_id}")],
    )
    .await
    .map_err(db)?;
    let state = tx
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM concept_closure_stale WHERE system_id = $1),
                    EXISTS (SELECT 1 FROM concept_closure WHERE system_id = $1),
                    (SELECT row_limit FROM concept_closure_refused WHERE system_id = $1)",
            &[&system_id],
        )
        .await
        .map_err(db)?;
    let (stale, built, refused): (bool, bool, Option<i64>) =
        (state.get(0), state.get(1), state.get(2));
    match refused {
        // Refused meanwhile, under this limit or a higher one.
        Some(limit) if !stale && limit >= row_limit(max_rows) => {
            return Err(refused_closure(canonical));
        }
        // Built meanwhile. A refused system keeps the closure it had, so
        // closure rows alone do not say that.
        None if !stale && built => return Ok(false),
        _ => {}
    }
    let built = write_concept_closure(&tx, system_id, max_rows).await;
    match &built {
        // Refused before anything was written.
        Err(HtsError::TooCostly(_)) => mark_closure_refused(&tx, system_id, max_rows).await?,
        Err(_) => return built.map(|()| true),
        Ok(()) => {}
    }
    tx.commit().await.map_err(db)?;
    built.map(|()| true)
}

/// Populate `concept_closure` for every code system that has concepts but no
/// closure rows yet, and for those marked stale. Mirrors
/// `migrate_concept_closure` for SQLite: a code system without hierarchy has
/// a closure too, each concept as its own ancestor.
///
/// Called once at server startup so existing databases (imported before the
/// closure table was introduced) are migrated automatically, and at the end of
/// CLI imports so the server's first request doesn't pay the build cost.
///
/// Drives the search off the small `code_systems` table (typically <500 rows)
/// with index-friendly EXISTS probes. A previous version used `SELECT DISTINCT
/// h.system_id FROM concept_hierarchy ...`, which the PG planner converted to
/// a parallel sequential scan of the 1.2M-row SNOMED hierarchy and exhausted
/// the dynamic-shared-memory segment on CI containers with a 64 MB `/dev/shm`
/// — even when no closure work was actually needed.
///
/// A system refused for the size of its closure is logged and marked, so that
/// [`ensure_closure_usable`] refuses the reads that need it: it cannot keep the
/// server from starting, and the callers that finish an import turn it into an
/// error. One that was refused before, under this limit or a higher one, and
/// has not been written since is not measured again, only logged and reported
/// apart. Every deferred write marks the system as stale, which is how one
/// written again is told from it.
pub async fn migrate_concept_closure_pg(
    client: &mut tokio_postgres::Client,
) -> Result<ClosureRebuild, HtsError> {
    migrate_concept_closure_within(client, MAX_CLOSURE_ROWS).await
}

pub(crate) async fn migrate_concept_closure_within(
    client: &mut tokio_postgres::Client,
    max_rows: usize,
) -> Result<ClosureRebuild, HtsError> {
    // A code system written with `POST` or `PUT` is in the resource store,
    // when this database holds one, under its public id.
    let has_resources: bool = client
        .query_one("SELECT to_regclass('resources') IS NOT NULL", &[])
        .await
        .map_err(db)?
        .get(0);
    let rest_written = if has_resources {
        "EXISTS (SELECT 1 FROM resources res
                 WHERE  res.tenant_id = $1 AND res.resource_type = $2
                   AND  res.id = COALESCE(cs.resource_json->>'id', cs.id)
                   AND  NOT res.is_deleted)"
    } else {
        "$1::text IS NULL AND $2::text IS NULL"
    };
    let systems_needing_closure: Vec<(String, String, Option<i64>, bool, bool)> = client
        .query(
            &format!(
                "SELECT cs.id, cs.url || COALESCE('|' || cs.version, ''),
                    r.row_limit, s.system_id IS NOT NULL, {rest_written}
             FROM code_systems cs
             LEFT JOIN concept_closure_refused r ON r.system_id = cs.id
             LEFT JOIN concept_closure_stale s ON s.system_id = cs.id
             WHERE (EXISTS (
                       SELECT 1 FROM concepts k
                       WHERE  k.system_id = cs.id
                       LIMIT  1
                   )
               AND NOT EXISTS (
                       SELECT 1 FROM concept_closure c
                       WHERE  c.system_id = cs.id
                       LIMIT  1
                   ))
                OR s.system_id IS NOT NULL
                OR r.system_id IS NOT NULL"
            ),
            &[
                &helios_persistence::tenant::SYSTEM_TENANT,
                &crate::backends::resource_identity::ResourceKind::CodeSystem.resource_type(),
            ],
        )
        .await
        .map_err(db)?
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
        .collect();

    let started = std::time::Instant::now();
    let mut outcome = ClosureRebuild::default();
    for (sid, canonical, refused_under, stale, rest_written) in &systems_needing_closure {
        // A code system written with `POST` or `PUT` gets no more rows here
        // than that request would have given it: an earlier release stored
        // it without reading the hierarchy its properties state (#4131), so
        // its closure was never measured.
        let max_rows = if *rest_written {
            max_rows.min(MAX_REST_CLOSURE_ROWS)
        } else {
            max_rows
        };
        let still_refused =
            !stale && refused_under.is_some_and(|limit| limit >= row_limit(max_rows));
        let (built, refused) = if still_refused {
            (Err(refused_closure(canonical)), &mut outcome.still_refused)
        } else {
            (
                build_or_refuse_closure(client, sid, canonical, max_rows).await,
                &mut outcome.refused,
            )
        };
        match built {
            Err(HtsError::TooCostly(reason)) => {
                tracing::error!(
                    code_system = %canonical, reason,
                    "Skipping the concept closure; requests that need this code system's \
                     hierarchy index are refused"
                );
                refused.push(canonical.clone());
                continue;
            }
            // Built by another server since the query above.
            Ok(false) => continue,
            Ok(true) => {}
            Err(error) => return Err(error),
        }
        outcome.rebuilt += 1;
        // Expansions answered from the stale closure were stored; drop them
        // so the rebuilt closure is what the next `$expand` reads.
        client
            .execute(
                "DELETE FROM value_set_expansions WHERE value_set_id IN (
                     SELECT e.value_set_id FROM value_set_expansions e
                     JOIN code_systems cs ON cs.url = e.system_url
                     WHERE cs.id = $1
                 )",
                &[sid],
            )
            .await
            .map_err(db)?;
    }
    if outcome.rebuilt > 0 {
        tracing::info!(
            code_systems = outcome.rebuilt,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Built the concept closure of the code systems that had none or a stale one"
        );
    }
    Ok(outcome)
}
