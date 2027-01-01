//! SQLite FHIR Bundle write layer.
//!
//! Consumes the backend-agnostic [`ParsedBundle`] produced by
//! [`crate::import::bundle_parser::parse_bundle`] and writes every resource into the
//! SQLite normalized terminology tables.
//!
//! Import order is always: CodeSystems → ValueSets → ConceptMaps, matching
//! the order guaranteed by [`crate::import::bundle_parser::parse_bundle`].

#[cfg(feature = "sqlite")]
use crate::backends::concept_closure::{MAX_REST_CLOSURE_ROWS, refusal_of, rest_refusal_of};
#[cfg(feature = "sqlite")]
use crate::backends::resource_identity::ResourceKind;
#[cfg(feature = "sqlite")]
use crate::backends::sqlite::schema;
#[cfg(feature = "sqlite")]
use crate::error::HtsError;
#[cfg(feature = "sqlite")]
use crate::import::ImportStats;
#[cfg(feature = "sqlite")]
use crate::import::bundle_parser::{
    self, ParsedBundle, ParsedCodeSystem, ParsedConceptMap, ParsedValueSet,
};
#[cfg(feature = "sqlite")]
use r2d2::Pool;
#[cfg(feature = "sqlite")]
use r2d2_sqlite::SqliteConnectionManager;
#[cfg(feature = "sqlite")]
use rusqlite::{Connection, OptionalExtension};
#[cfg(feature = "sqlite")]
use std::collections::HashSet;

// ── Public entry point ────────────────────────────────────────────────────────

/// Parse a FHIR Bundle from raw bytes and insert its resources into SQLite.
///
/// Called by `SqliteTerminologyBackend::import_bundle` and the `POST /import`
/// HTTP handler.
#[cfg(feature = "sqlite")]
pub(crate) fn import_bundle_sync(
    pool: &Pool<SqliteConnectionManager>,
    data: &[u8],
    max_closure_rows: usize,
) -> Result<ImportStats, HtsError> {
    let parsed = bundle_parser::parse_bundle(data)?;
    import_parsed_sync(pool, &parsed, max_closure_rows)
}

/// Insert an already-parsed bundle into SQLite. Shared by
/// [`import_bundle_sync`] and the direct
/// [`BundleImportBackend::import_parsed`](crate::import::BundleImportBackend::import_parsed)
/// path used by the chunked filesystem importers.
///
/// A bundle with a code system whose closure would take more than
/// `max_closure_rows` rows is refused as a whole with
/// [`HtsError::TooCostly`] and stores nothing: without its closure the system
/// would answer `$subsumes` and hierarchy filters wrongly. A system whose
/// closure is deferred is checked when the load is finalized.
#[cfg(feature = "sqlite")]
pub(crate) fn import_parsed_sync(
    pool: &Pool<SqliteConnectionManager>,
    parsed: &ParsedBundle,
    max_closure_rows: usize,
) -> Result<ImportStats, HtsError> {
    let mut conn = pool
        .get()
        .map_err(|e| HtsError::StorageError(format!("Pool error: {e}")))?;
    let mut stats = ImportStats::default();

    // Wrap the whole bundle in a single transaction so that the thousands of
    // per-concept / per-property / per-designation inserts that a bulk
    // terminology load produces commit once, not once per row. Combined with
    // `prepare_cached` inside the `write_*` helpers, this is the dominant
    // speed-up for `hts import`.
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| HtsError::StorageError(format!("Begin transaction: {e}")))?;
    let written = write_parsed_bundle(&tx, parsed, &mut stats)?;
    // Exactly the (url, version) rows this bundle wrote, not every row sharing
    // the URL: a small stub sharing a canonical with a large loaded system
    // (e.g. `http://snomed.info/sct`) must not trigger a rebuild of the large
    // one.
    let mut systems_needing_closure = Vec::new();
    for (url, version) in &written {
        if let Some(sid) = system_with_concepts(&tx, url, version.as_deref()) {
            schema::ensure_closure_within(&tx, &sid, max_closure_rows)
                .map_err(|e| refusal_of(url, e))?;
            systems_needing_closure.push(sid);
        }
    }
    tx.commit()
        .map_err(|e| HtsError::StorageError(format!("Commit transaction: {e}")))?;

    // The build opens its own transaction. A failure is logged, not returned:
    // the import itself has committed, and `migrate_concept_closure` at the
    // next startup retries any system that is left without closure rows.
    for sid in &systems_needing_closure {
        if let Err(e) = schema::build_concept_closure(&conn, sid) {
            tracing::warn!(system_id = %sid, error = %e, "Failed to build concept closure after import");
        }
    }

    Ok(stats)
}

/// The id of the `code_systems` row at (`url`, `version`) when it has
/// concepts, with or without hierarchy edges: without them its closure is
/// each concept as its own ancestor (#4131).
#[cfg(feature = "sqlite")]
fn system_with_concepts(conn: &Connection, url: &str, version: Option<&str>) -> Option<String> {
    conn.query_row(
        "SELECT id FROM code_systems
         WHERE url = ?1 AND COALESCE(version, '') = COALESCE(?2, '')
           AND EXISTS(SELECT 1 FROM concepts WHERE system_id = code_systems.id)",
        rusqlite::params![url, version],
        |r| r.get(0),
    )
    .ok()
}

/// Write a [`ParsedBundle`] into the SQLite normalized tables.
///
/// All three resource types are processed in dependency order:
/// CodeSystems first, then ValueSets, then ConceptMaps. Return only successfully
/// written systems that need a closure rebuild; rejected REST-owned resources
/// must not have their derived data touched by a package import.
#[cfg(feature = "sqlite")]
fn write_parsed_bundle(
    conn: &Connection,
    parsed: &ParsedBundle,
    stats: &mut ImportStats,
) -> Result<Vec<(String, Option<String>)>, HtsError> {
    let has_resources: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'resources')",
        [], |row| row.get(0),
    ).map_err(|error| HtsError::StorageError(error.to_string()))?;
    let mut systems_needing_closure = Vec::new();
    stats.errors.extend(parsed.parse_errors.iter().cloned());
    for cs in &parsed.code_systems {
        let url = cs.url.as_str();
        let ownership = if has_resources {
            crate::backends::sqlite::resource_identity::check_import_owner(
                conn,
                ResourceKind::CodeSystem,
                &cs.id,
                &cs.url,
                cs.version.as_deref(),
            )
        } else {
            Ok(())
        };
        if let Err(error) = ownership {
            stats.count_owner_refusal(&error, "CodeSystem", &cs.id, &cs.url, cs.version.as_deref());
            stats.record_failure("CodeSystem", url, &error);
            continue;
        }
        // Chunked loaders rebuild existing systems once after their final
        // batch. Use EXISTS, not a count over an ever-growing concept set.
        let needs_closure = !parsed.defer_closure || !conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM concepts c JOIN code_systems s ON c.system_id = s.id \
             WHERE s.url = ?1)",
            [url], |row| row.get::<_, bool>(0),
        ).map_err(|error| HtsError::StorageError(error.to_string()))?;
        match write_code_system(
            conn,
            cs,
            stats,
            parsed.fresh_load,
            parsed.defer_closure,
            false,
        ) {
            Ok(()) if needs_closure => {
                systems_needing_closure.push((cs.url.clone(), cs.version.clone()))
            }
            Ok(()) => {}
            Err(error) => stats.record_failure("CodeSystem", url, &error),
        }
    }
    for vs in &parsed.value_sets {
        let url = vs.url.as_str();
        let ownership = if has_resources {
            crate::backends::sqlite::resource_identity::check_import_owner(
                conn,
                ResourceKind::ValueSet,
                &vs.id,
                &vs.url,
                vs.version.as_deref(),
            )
        } else {
            Ok(())
        };
        if let Err(e) = &ownership {
            stats.count_owner_refusal(e, "ValueSet", &vs.id, &vs.url, vs.version.as_deref());
        }
        if let Err(e) = ownership.and_then(|()| write_value_set(conn, vs, stats)) {
            stats.record_failure("ValueSet", url, &e);
        }
    }
    for cm in &parsed.concept_maps {
        let url = cm.url.as_str();
        let ownership = if has_resources {
            crate::backends::sqlite::resource_identity::check_import_owner(
                conn,
                ResourceKind::ConceptMap,
                &cm.id,
                &cm.url,
                cm.version.as_deref(),
            )
        } else {
            Ok(())
        };
        if let Err(e) = &ownership {
            stats.count_owner_refusal(e, "ConceptMap", &cm.id, &cm.url, cm.version.as_deref());
        }
        if let Err(e) = ownership.and_then(|()| write_concept_map(conn, cm, stats)) {
            stats.record_failure("ConceptMap", url, &e);
        }
    }
    Ok(systems_needing_closure)
}

// ── CodeSystem write ──────────────────────────────────────────────────────────

/// True when `cs` is a supplement that declares properties and is stored as
/// `resource_json`, which is what it is written as now (a periodic re-import,
/// an identical `PUT`): the write then changes nothing a stored expansion
/// could depend on. The version id and time that a REST write is given are
/// not content. One statement, for such supplements only.
#[cfg(feature = "sqlite")]
fn supplement_stored_as(
    conn: &Connection,
    cs: &ParsedCodeSystem,
    resource_json: &str,
) -> Result<bool, HtsError> {
    if !crate::backends::supplement_filters::declares_properties(&cs.resource_json) {
        return Ok(false);
    }
    Ok(conn
        .query_row(
            "SELECT json_remove(resource_json, '$.meta.versionId', '$.meta.lastUpdated') \
                  = json_remove(?3, '$.meta.versionId', '$.meta.lastUpdated') \
             FROM code_systems \
             WHERE url = ?1 AND COALESCE(version, '') = COALESCE(?2, '')",
            rusqlite::params![cs.url, cs.version, resource_json],
            |row| row.get::<_, Option<bool>>(0),
        )
        .optional()
        .map_err(|e| HtsError::StorageError(e.to_string()))?
        .flatten()
        .unwrap_or(false))
}

/// True when a stored row that `condition` (over `params`) selects is a
/// supplement that declares properties; the same test as
/// [`crate::backends::supplement_filters::declares_properties`].
#[cfg(feature = "sqlite")]
fn stored_supplement_declares_properties(
    conn: &Connection,
    condition: &str,
    params: impl rusqlite::Params,
) -> Result<bool, HtsError> {
    conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM code_systems WHERE {condition} \
                 AND content = 'supplement' \
                 AND json_array_length(resource_json, '$.property') > 0)"
        ),
        params,
        |row| row.get(0),
    )
    .map_err(|e| HtsError::StorageError(e.to_string()))
}

#[cfg(feature = "sqlite")]
fn write_code_system(
    conn: &Connection,
    cs: &ParsedCodeSystem,
    stats: &mut ImportStats,
    // When `true` the caller guarantees this code system had no concepts before
    // the import session, so each concept's properties/designations cannot have
    // pre-existing rows and the delete-before-reinsert is skipped (fast path for
    // first-time bulk loads). See [`ParsedBundle::fresh_load`].
    skip_child_delete: bool,
    // When `true` this write is one chunk of a bulk load: a closure the system
    // already has is kept and marked stale instead of dropped. See
    // [`ParsedBundle::defer_closure`].
    defer_closure: bool,
    // `true` when the caller has just deleted the row this write replaces and
    // [`supplement_stored_as`] was true for it.
    replaces_same_supplement: bool,
) -> Result<(), HtsError> {
    let now = utc_now();

    // Synthetic storage id: `<fhir-id>|<version>` (or `<fhir-id>` when version
    // is absent). This guarantees distinct rows per (url, version) even when
    // the upstream resource ships the same FHIR `id` for multiple versions
    // (e.g. tx-ecosystem `version/codesystem-version-1.json` + `-2.json` both
    // declare `"id":"version"`). The pipe character is reserved in canonical
    // URLs so it cannot collide with a legitimate FHIR id.
    //
    // When two distinct CodeSystems share both fhir-id AND version (e.g. two
    // unrelated CSes ship `id`="status" with no version), reuse the existing
    // row for the matching (url, version) or mint a fresh UUID rather than
    // letting the second import collide on the primary key and silently get
    // dropped by INSERT OR IGNORE.
    let preferred_id = storage_id_for(&cs.id, cs.version.as_deref());
    let existing_for_url_version: Option<(String, Option<i32>)> = conn
        .query_row(
            "SELECT id, authority_rank FROM code_systems \
             WHERE url = ?1 AND COALESCE(version, '') = COALESCE(?2, '')",
            rusqlite::params![cs.url, cs.version],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| HtsError::StorageError(e.to_string()))?;
    if let Some((_, Some(existing_rank))) = &existing_for_url_version {
        bundle_parser::check_authority(
            "CodeSystem",
            &cs.url,
            cs.version.as_deref(),
            *existing_rank,
            cs.authority_rank,
        )?;
    }
    let storage_id = if let Some((id, _)) = existing_for_url_version {
        id
    } else {
        let preferred_taken: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM code_systems WHERE id = ?1 OR \
                 COALESCE(json_extract(resource_json, '$.id'), id) = ?1",
                rusqlite::params![preferred_id],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|e| HtsError::StorageError(e.to_string()))?
            > 0;
        if preferred_taken {
            uuid::Uuid::new_v4().to_string()
        } else {
            preferred_id
        }
    };

    let public_id = crate::backends::sqlite::resource_identity::allocate(
        conn,
        crate::backends::resource_identity::ResourceKind::CodeSystem,
        &storage_id,
        &cs.id,
        &cs.url,
        cs.version.as_deref(),
    )?;
    let mut stored_resource = cs.resource_json.clone();
    stored_resource["id"] = serde_json::Value::String(public_id);
    let resource_json = serde_json::to_string(&stored_resource)
        .map_err(|error| HtsError::StorageError(error.to_string()))?;
    // Asked before the row is written. A supplement that stops declaring
    // properties counts too: an older version of it may take over.
    let drops_expansions =
        if crate::backends::supplement_filters::declares_properties(&cs.resource_json) {
            !replaces_same_supplement && !supplement_stored_as(conn, cs, &resource_json)?
        } else {
            stored_supplement_declares_properties(
                conn,
                "url = ?1 AND COALESCE(version, '') = COALESCE(?2, '')",
                rusqlite::params![cs.url, cs.version],
            )?
        };

    // Upsert keyed on (url, version): a re-import of the same version updates
    // the existing row rather than creating a new one or wiping sibling
    // versions. The composite UNIQUE index on (url, COALESCE(version,''))
    // guarantees each (url, version) maps to at most one storage row.
    conn.execute(
        "INSERT OR IGNORE INTO code_systems
         (id, url, version, name, title, status, content, resource_json, created_at, updated_at,
          authority_rank)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10)",
        rusqlite::params![
            storage_id,
            cs.url,
            cs.version,
            cs.name,
            cs.title,
            cs.status,
            cs.content,
            resource_json,
            now,
            cs.authority_rank,
        ],
    )
    .map_err(|e| HtsError::StorageError(e.to_string()))?;

    // INSERT OR IGNORE skips the update path on conflict; force-update the
    // metadata for this (url, version) row so re-imports refresh title/status
    // /resource_json without disturbing sibling versions.
    //
    // `authority_rank` keeps the strongest claim ever asserted for this row: if a
    // source that owns this canonical URL supplies it, the row stays authoritative
    // even when a package that merely re-publishes it is imported afterwards. That
    // makes the RANK independent of import order — which matters, because bootstrap
    // walks the directory alphabetically and `hl7.fhir.r4.core-*.tgz` happens to
    // sort before `hl7.terminology-*.tgz`. (Only the rank: the other columns are
    // overwritten unconditionally, so whichever source writes a given (url,
    // version) row last supplies its content. No two vendored packages ship the
    // same (url, version) — verified across all 8 — so that is moot today.)
    //
    // The COALESCE sentinel (9 — above any real rank) is what makes an existing
    // database converge: a row that predates the column is NULL, meaning "never
    // claimed", so the first source to claim it wins outright. A plain
    // MIN(authority_rank, ?) would instead read the legacy row as rank 0 and pin
    // the stale copy at authoritative forever, silently defeating the migration.
    let cs_update = format!(
        "UPDATE code_systems SET
           name           = ?1,
           title          = ?2,
           status         = ?3,
           content        = ?4,
           resource_json  = ?5,
           updated_at     = ?6,
           authority_rank = MIN(COALESCE(authority_rank, {unclaimed}), ?9),
           use_refusal    = ?10
         WHERE url = ?7 AND COALESCE(version, '') = COALESCE(?8, '')",
        unclaimed = bundle_parser::AUTHORITY_UNCLAIMED
    );
    conn.execute(
        &cs_update,
        rusqlite::params![
            cs.name,
            cs.title,
            cs.status,
            cs.content,
            resource_json,
            now,
            cs.url,
            cs.version,
            cs.authority_rank,
            crate::modifiers::column_value(&cs.resource_json),
        ],
    )
    .map_err(|e| HtsError::StorageError(e.to_string()))?;

    // Resolve the authoritative storage id for this (url, version) pair.
    // A prior import that used a different synthesised FHIR id still wins,
    // so we always look it up via the composite index rather than trusting
    // `storage_id` directly.
    let system_id: String = conn
        .query_row(
            "SELECT id FROM code_systems \
             WHERE url = ?1 AND COALESCE(version, '') = COALESCE(?2, '')",
            rusqlite::params![cs.url, cs.version],
            |row| row.get(0),
        )
        .map_err(|e| HtsError::StorageError(format!("Failed to resolve CodeSystem id: {e}")))?;

    // Upsert each concept with `RETURNING id` to avoid a second round-trip per
    // row.  ON CONFLICT preserves child rows (no cascade-delete) so reimports
    // refresh display/definition without losing properties or designations.
    const UPSERT_CONCEPT_SQL: &str = "INSERT INTO concepts (system_id, code, display, definition)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(system_id, code) DO UPDATE SET
             display    = excluded.display,
             definition = excluded.definition
         RETURNING id";
    const INSERT_PROPERTY_SQL: &str =
        "INSERT INTO concept_properties (concept_id, property, value_type, value)
         VALUES (?1, ?2, ?3, ?4)";
    const INSERT_DESIGNATION_SQL: &str = "INSERT INTO concept_designations
         (concept_id, language, use_system, use_code, value)
         VALUES (?1, ?2, ?3, ?4, ?5)";

    // Replace the edges of the concepts this write holds rather than adding
    // to them, so a re-import that moves a concept to a new parent (or
    // reverses an edge) does not leave the old edge behind, which can form a
    // cycle (#2129). Done for every concept before any edge is written: an
    // edge can be stated by its parent (a `child` property), and the parent
    // may come before the child in the bundle. Skipped on a fresh load
    // (nothing to delete).
    let batch_codes = if skip_child_delete {
        None
    } else {
        Some(clear_replaced_edges(conn, &system_id, cs)?)
    };

    for concept in &cs.concepts {
        let concept_id: i64 = conn
            .prepare_cached(UPSERT_CONCEPT_SQL)
            .and_then(|mut s| {
                s.query_row(
                    rusqlite::params![system_id, concept.code, concept.display, concept.definition],
                    |row| row.get(0),
                )
            })
            .map_err(|e| HtsError::StorageError(e.to_string()))?;

        // Hierarchy: nesting, `parent` properties and `child` properties.
        for (parent, child) in concept.edges() {
            insert_hierarchy(conn, &system_id, parent, child)?;
        }

        // Properties.
        // Delete existing rows first so re-imports fully replace the prior set
        // rather than accumulating or leaving filtered-out rows behind. This is
        // unconditional — even when the incoming concept carries zero non-empty
        // properties — because each importer assembles a concept's complete
        // property/designation set into a single struct before writing, and a
        // concept code appears in exactly one import batch. Stub
        // "content=not-present" seed imports carry an *empty concepts array*, so
        // this loop never runs for them and their separately-loaded data is
        // safe. Skipped entirely on a fresh load, where there is nothing to
        // delete (see `skip_child_delete`).
        if !skip_child_delete {
            conn.execute(
                "DELETE FROM concept_properties WHERE concept_id = ?1",
                rusqlite::params![concept_id],
            )
            .map_err(|e| HtsError::StorageError(e.to_string()))?;
        }
        for prop in &concept.properties {
            if prop.value.is_empty() {
                continue;
            }
            conn.prepare_cached(INSERT_PROPERTY_SQL)
                .and_then(|mut s| {
                    s.execute(rusqlite::params![
                        concept_id,
                        prop.code,
                        prop.value_type,
                        prop.value
                    ])
                })
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
        }

        // Designations — replace for the same reason. This is what makes a
        // narrower HTS_IMPORT_LANGUAGES re-import actually drop the
        // previously-imported translations: a concept that now yields zero
        // designations after filtering must still have its stale rows removed.
        // Skipped on a fresh load (nothing to delete).
        if !skip_child_delete {
            conn.execute(
                "DELETE FROM concept_designations WHERE concept_id = ?1",
                rusqlite::params![concept_id],
            )
            .map_err(|e| HtsError::StorageError(e.to_string()))?;
        }
        for desig in &concept.designations {
            conn.prepare_cached(INSERT_DESIGNATION_SQL)
                .and_then(|mut s| {
                    s.execute(rusqlite::params![
                        concept_id,
                        desig.language,
                        desig.use_system,
                        desig.use_code,
                        desig.value
                    ])
                })
                .map_err(|e| HtsError::StorageError(e.to_string()))?;
        }

        stats.concepts += 1;
    }

    if let Some(batch_codes) = &batch_codes {
        restore_edges_stated_by_parents(conn, &system_id, cs, batch_codes)?;
    }

    // A plain write drops the closure; the caller rebuilds it as soon as the
    // transaction commits. A deferred (chunked) write keeps the closure the
    // system already has and marks it stale until the load's finalize or the
    // next startup rebuilds it. `$subsumes` keeps answering from it, instead of
    // not-subsumed for every pair while the load is in flight; `$expand` and
    // `$validate-code` read the hierarchy edges.
    if defer_closure {
        // Not ignored: a kept closure with no marker would never be rebuilt.
        conn.execute(
            "INSERT OR IGNORE INTO concept_closure_stale (system_id) VALUES (?1)",
            rusqlite::params![system_id],
        )
        .map_err(|e| HtsError::StorageError(e.to_string()))?;
    } else {
        let _ = conn.execute(
            "DELETE FROM concept_closure WHERE system_id = ?1",
            rusqlite::params![system_id],
        );
        // The caller measures the hierarchy again, if any is left.
        crate::backends::sqlite::schema::clear_refused_closure(conn, &system_id)
            .map_err(|e| HtsError::StorageError(e.to_string()))?;
    }

    // Invalidate this system's concept FTS so a later filtered $expand rebuilds
    // it from the freshly-imported concepts/designations instead of serving
    // stale display/synonym rows. The `concepts_fts_built` tracker row MUST be
    // cleared alongside the content: it is the authoritative "FTS current for
    // this system" flag (both the lazy ensure_concepts_fts path and the
    // startup incremental prebuild_concepts_fts short-circuit on it), so leaving
    // it set would freeze stale FTS results until the next full rebuild.
    // Runs in the same transaction as the concept upserts above, so the content
    // and the tracker flip atomically — no window where a concurrent reader
    // sees "built" with stale rows (issue #295). The three content tables carry
    // an explicit system_id column, so the delete is exact: designation rows
    // (negative `-cd.id` rowids in concepts_search_fts) are removed too, and no
    // other system's rows are touched.
    let _ = conn.execute(
        "DELETE FROM concepts_fts WHERE system_id = ?1",
        rusqlite::params![system_id],
    );
    let _ = conn.execute(
        "DELETE FROM concepts_word_fts WHERE system_id = ?1",
        rusqlite::params![system_id],
    );
    let _ = conn.execute(
        "DELETE FROM concepts_search_fts WHERE system_id = ?1",
        rusqlite::params![system_id],
    );
    let _ = conn.execute(
        "DELETE FROM concepts_fts_built WHERE system_id = ?1",
        rusqlite::params![system_id],
    );

    invalidate_expansion_cache_for_system(conn, &cs.url)?;
    if drops_expansions {
        invalidate_expansions_for_property_supplement(conn)?;
    }

    // The process-wide URL→system_id cache may have memoised a now-stale row
    // (e.g. an empty stub that this import is about to replace, or a
    // re-imported system whose preferred row changed). Drop everything; the
    // cache will repopulate lazily on the next request. The parallel
    // URL→language cache is invalidated alongside.
    crate::backends::sqlite::invalidate_cs_id_cache();
    crate::backends::sqlite::invalidate_cs_language_cache();

    stats.code_systems += 1;
    Ok(())
}

/// Remove the stored edges that a write of `cs` replaces, and return the
/// codes it writes as a JSON array.
///
/// An edge belongs to the concept that states it. The child states the edges
/// to the concept it is nested in and to its `parent` property values, so
/// every edge *into* a concept of this write goes; the write then states
/// them again. A parent states an edge with a `child` property: the ones a
/// concept of this write stated before go too, unless the child is not part
/// of the write and states the same edge itself.
#[cfg(feature = "sqlite")]
fn clear_replaced_edges(
    conn: &Connection,
    system_id: &str,
    cs: &ParsedCodeSystem,
) -> Result<String, HtsError> {
    let db = |e: rusqlite::Error| HtsError::StorageError(e.to_string());
    let mut codes: Vec<&str> = Vec::with_capacity(cs.concepts.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(cs.concepts.len());
    for concept in &cs.concepts {
        if seen.insert(concept.code.as_str()) {
            codes.push(concept.code.as_str());
        }
    }
    let batch_codes =
        serde_json::to_string(&codes).map_err(|e| HtsError::StorageError(e.to_string()))?;
    let child_properties = serde_json::to_string(cs.hierarchy_properties.child_codes())
        .map_err(|e| HtsError::StorageError(e.to_string()))?;
    let parent_properties = serde_json::to_string(cs.hierarchy_properties.parent_codes())
        .map_err(|e| HtsError::StorageError(e.to_string()))?;

    // Before the incoming edges go: the edges these concepts stated with a
    // `child` property the last time they were written.
    let stated_before: Vec<(String, String)> = conn
        .prepare_cached(
            "SELECT c.code, p.value
             FROM   json_each(?2) b
             JOIN   concepts c ON c.system_id = ?1 AND c.code = b.value
             JOIN   concept_properties p ON p.concept_id = c.id
             WHERE  p.property IN (SELECT value FROM json_each(?3))
               AND  p.value_type = 'code'",
        )
        .and_then(|mut s| {
            s.query_map(
                rusqlite::params![system_id, batch_codes, child_properties],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect()
        })
        .map_err(db)?;
    for (parent, child) in &stated_before {
        if seen.contains(child.as_str()) {
            continue;
        }
        conn.prepare_cached(
            "DELETE FROM concept_hierarchy
             WHERE  system_id = ?1 AND parent_code = ?2 AND child_code = ?3
               AND  NOT EXISTS (
                        SELECT 1 FROM concepts c
                        JOIN   concept_properties p ON p.concept_id = c.id
                        WHERE  c.system_id = ?1 AND c.code = ?3
                          AND  p.property IN (SELECT value FROM json_each(?4))
                          AND  p.value_type = 'code' AND p.value = ?2)",
        )
        .and_then(|mut s| {
            s.execute(rusqlite::params![
                system_id,
                parent,
                child,
                parent_properties
            ])
        })
        .map_err(db)?;
    }

    let mut clear = conn
        .prepare_cached("DELETE FROM concept_hierarchy WHERE system_id = ?1 AND child_code = ?2")
        .map_err(db)?;
    for code in &codes {
        clear
            .execute(rusqlite::params![system_id, code])
            .map_err(db)?;
    }
    Ok(batch_codes)
}

/// Write again the edges into the concepts of this write that a concept
/// stored earlier states with a `child` property: [`clear_replaced_edges`]
/// removed them with the other edges into these concepts, and the concept
/// that states them is not part of the write (it was in another part of a
/// chunked load, say). The concepts of the write state their own edges.
///
/// The statement starts from the codes of the write and finds the properties
/// that name them through the `(property, value)` index.
#[cfg(feature = "sqlite")]
fn restore_edges_stated_by_parents(
    conn: &Connection,
    system_id: &str,
    cs: &ParsedCodeSystem,
    batch_codes: &str,
) -> Result<(), HtsError> {
    let child_properties = serde_json::to_string(cs.hierarchy_properties.child_codes())
        .map_err(|e| HtsError::StorageError(e.to_string()))?;
    conn.prepare_cached(RESTORE_EDGES_STATED_BY_PARENTS_SQL)
        .and_then(|mut s| s.execute(rusqlite::params![system_id, batch_codes, child_properties]))
        .map_err(|e| HtsError::StorageError(e.to_string()))?;
    Ok(())
}

/// See [`restore_edges_stated_by_parents`]. `CROSS JOIN` keeps the codes of
/// the write on the outside whatever the statistics say.
#[cfg(feature = "sqlite")]
pub(crate) const RESTORE_EDGES_STATED_BY_PARENTS_SQL: &str = "
    INSERT OR IGNORE INTO concept_hierarchy (system_id, parent_code, child_code)
    SELECT ?1, c.code, p.value
    FROM   json_each(?3) k
    CROSS JOIN json_each(?2) b
    CROSS JOIN concept_properties p INDEXED BY idx_concept_properties_value
    CROSS JOIN concepts c
    WHERE  p.property = k.value AND p.value = b.value AND p.value_type = 'code'
      AND  c.id = p.concept_id AND c.system_id = ?1 AND c.code <> p.value
      AND  c.code NOT IN (SELECT value FROM json_each(?2))
";

#[cfg(feature = "sqlite")]
fn insert_hierarchy(
    conn: &Connection,
    system_id: &str,
    parent_code: &str,
    child_code: &str,
) -> Result<(), HtsError> {
    conn.prepare_cached(
        "INSERT OR IGNORE INTO concept_hierarchy (system_id, parent_code, child_code)
         VALUES (?1, ?2, ?3)",
    )
    .and_then(|mut s| s.execute(rusqlite::params![system_id, parent_code, child_code]))
    .map_err(|e| HtsError::StorageError(e.to_string()))?;
    Ok(())
}

// ── ValueSet write ────────────────────────────────────────────────────────────

#[cfg(feature = "sqlite")]
fn write_value_set(
    conn: &Connection,
    vs: &ParsedValueSet,
    stats: &mut ImportStats,
) -> Result<(), HtsError> {
    let now = utc_now();

    // Synthetic storage id: `<fhir-id>|<version>` (or `<fhir-id>` when version
    // is absent). Mirrors the code_systems strategy so multiple ValueSets that
    // share a canonical URL but differ in version don't collide on either the
    // primary key or the composite UNIQUE index. When two distinct VSes share
    // both a fhir-id AND a version (e.g. tx-ecosystem ships several VSes
    // whose `id` is "version-all" but whose canonical URLs differ), reuse the
    // existing row for the matching (url, version) or mint a fresh UUID so
    // the second import doesn't silently get dropped by INSERT OR IGNORE.
    let preferred_id = storage_id_for(&vs.id, vs.version.as_deref());
    let existing_for_url_version: Option<(String, Option<i32>)> = conn
        .query_row(
            "SELECT id, authority_rank FROM value_sets \
             WHERE url = ?1 AND COALESCE(version, '') = COALESCE(?2, '')",
            rusqlite::params![vs.url, vs.version],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| HtsError::StorageError(e.to_string()))?;
    if let Some((_, Some(existing_rank))) = &existing_for_url_version {
        bundle_parser::check_authority(
            "ValueSet",
            &vs.url,
            vs.version.as_deref(),
            *existing_rank,
            vs.authority_rank,
        )?;
    }
    let storage_id = if let Some((id, _)) = existing_for_url_version {
        id
    } else {
        let preferred_taken: bool = conn
            .query_row(
                "SELECT COUNT(*) FROM value_sets WHERE id = ?1 OR \
                 COALESCE(json_extract(resource_json, '$.id'), id) = ?1",
                rusqlite::params![preferred_id],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|e| HtsError::StorageError(e.to_string()))?
            > 0;
        if preferred_taken {
            uuid::Uuid::new_v4().to_string()
        } else {
            preferred_id
        }
    };

    let public_id = crate::backends::sqlite::resource_identity::allocate(
        conn,
        crate::backends::resource_identity::ResourceKind::ValueSet,
        &storage_id,
        &vs.id,
        &vs.url,
        vs.version.as_deref(),
    )?;
    let mut stored_resource = vs.resource_json.clone();
    stored_resource["id"] = serde_json::Value::String(public_id);
    let resource_json = serde_json::to_string(&stored_resource)
        .map_err(|error| HtsError::StorageError(error.to_string()))?;

    // Drop any materialized expansion derived from the previous content of this
    // ValueSet. `value_set_expansions` cascades on *row delete*, and the upsert
    // below deliberately keeps the row, so without this an expansion computed
    // from the old compose survives a re-import and is served forever. Mirrors
    // what the PostgreSQL `write_value_set` already does. A no-op on first
    // import; one indexed delete on re-import, negligible beside the insert work
    // that follows.
    conn.execute(
        "DELETE FROM value_set_expansions WHERE value_set_id = ?1",
        rusqlite::params![storage_id],
    )
    .map_err(|e| HtsError::StorageError(e.to_string()))?;

    // Upsert keyed on (url, version): a re-import refreshes the existing row
    // for the same version without disturbing sibling versions. The composite
    // UNIQUE index on (url, COALESCE(version,'')) guarantees one storage row
    // per (url, version).
    conn.execute(
        "INSERT OR IGNORE INTO value_sets
         (id, url, version, name, title, status, compose_json, resource_json, created_at, updated_at,
          authority_rank)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10)",
        rusqlite::params![
            storage_id,
            vs.url,
            vs.version,
            vs.name,
            vs.title,
            vs.status,
            vs.compose_json,
            resource_json,
            now,
            vs.authority_rank,
        ],
    )
    .map_err(|e| HtsError::StorageError(e.to_string()))?;

    // INSERT OR IGNORE skipped the metadata refresh on conflict — apply it
    // explicitly so re-imports of the same (url, version) get the latest
    // name/title/status/compose without disturbing siblings.
    // See `write_code_system` for why authority_rank uses MIN over a COALESCE
    // sentinel rather than a plain assignment or a bare MIN.
    let vs_update = format!(
        "UPDATE value_sets SET
           name           = ?1,
           title          = ?2,
           status         = ?3,
           compose_json   = ?4,
           resource_json  = ?5,
           updated_at     = ?6,
           authority_rank = MIN(COALESCE(authority_rank, {unclaimed}), ?9),
           use_refusal    = ?10
         WHERE url = ?7 AND COALESCE(version, '') = COALESCE(?8, '')",
        unclaimed = bundle_parser::AUTHORITY_UNCLAIMED
    );
    conn.execute(
        &vs_update,
        rusqlite::params![
            vs.name,
            vs.title,
            vs.status,
            vs.compose_json,
            resource_json,
            now,
            vs.url,
            vs.version,
            vs.authority_rank,
            crate::modifiers::column_value(&vs.resource_json),
        ],
    )
    .map_err(|e| HtsError::StorageError(e.to_string()))?;

    stats.value_sets += 1;
    Ok(())
}

// ── ConceptMap write ──────────────────────────────────────────────────────────

#[cfg(feature = "sqlite")]
fn write_concept_map(
    conn: &Connection,
    cm: &ParsedConceptMap,
    stats: &mut ImportStats,
) -> Result<(), HtsError> {
    let now = utc_now();

    // `concept_maps.url` is UNIQUE: one row per canonical. The row is found by
    // URL, never by `id` alone, so a bundle that only shares a stored map's
    // `id` cannot replace a map stored under another URL.
    let existing: Option<(String, Option<i32>)> = conn
        .query_row(
            "SELECT id, authority_rank FROM concept_maps WHERE url = ?1",
            [&cm.url],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| HtsError::StorageError(e.to_string()))?;
    if let Some((_, Some(existing_rank))) = &existing {
        bundle_parser::check_authority(
            "ConceptMap",
            &cm.url,
            cm.version.as_deref(),
            *existing_rank,
            cm.authority_rank,
        )?;
    }
    // The stored id follows the strongest source. A map keeps the id it
    // already has unless this import outranks whoever chose it, so an
    // unattributed bundle that arrived first cannot keep an owning package
    // off its own id (or leave the package's map under the bundle's id).
    let map_id = match existing {
        Some((id, _)) if id == cm.id => id,
        Some((id, rank)) => {
            if bundle_parser::claims_id(cm.authority_rank, rank)
                && release_concept_map_id(conn, &cm.id, cm.authority_rank)?
            {
                rekey_concept_map(conn, &id, &cm.id)?;
                cm.id.clone()
            } else {
                id
            }
        }
        None => {
            if release_concept_map_id(conn, &cm.id, cm.authority_rank)? {
                cm.id.clone()
            } else {
                uuid::Uuid::new_v4().to_string()
            }
        }
    };
    let mut stored_resource = cm.resource_json.clone();
    stored_resource["id"] = serde_json::Value::String(map_id.clone());
    let resource_json = serde_json::to_string(&stored_resource)
        .map_err(|e| HtsError::StorageError(e.to_string()))?;

    // authority_rank keeps the strongest claim ever asserted, as for
    // CodeSystems (see `write_code_system`).
    let upsert = format!(
        "INSERT INTO concept_maps
         (id, url, version, name, title, source_uri, target_uri, status, resource_json, created_at,
          authority_rank, use_refusal)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT(id) DO UPDATE SET
           version        = excluded.version,
           name           = excluded.name,
           title          = excluded.title,
           source_uri     = excluded.source_uri,
           target_uri     = excluded.target_uri,
           status         = excluded.status,
           resource_json  = excluded.resource_json,
           use_refusal    = excluded.use_refusal,
           authority_rank = MIN(COALESCE(concept_maps.authority_rank, {unclaimed}),
                                excluded.authority_rank)",
        unclaimed = bundle_parser::AUTHORITY_UNCLAIMED
    );
    conn.prepare_cached(&upsert)
        .and_then(|mut s| {
            s.execute(rusqlite::params![
                map_id,
                cm.url,
                cm.version,
                cm.name,
                cm.title,
                cm.source_uri,
                cm.target_uri,
                cm.status,
                resource_json,
                now,
                cm.authority_rank,
                crate::modifiers::column_value(&cm.resource_json)
            ])
        })
        .map_err(|e| HtsError::StorageError(e.to_string()))?;
    write_concept_map_content(conn, &map_id, cm)?;

    stats.concept_maps += 1;
    Ok(())
}

/// Replace the groups and elements stored for the map `map_id` with those of
/// `cm`, and mark the map as indexed for `$translate`
/// (`concept_maps.groups_indexed`).
///
/// Used by the import and by the migration that indexes the maps of a
/// database written before `concept_map_groups` existed
/// ([`crate::backends::sqlite::translate_store`]).
#[cfg(feature = "sqlite")]
pub(crate) fn write_concept_map_content(
    conn: &Connection,
    map_id: &str,
    cm: &ParsedConceptMap,
) -> Result<(), HtsError> {
    let storage = |e: rusqlite::Error| HtsError::StorageError(e.to_string());
    conn.prepare_cached("DELETE FROM concept_map_elements WHERE map_id = ?1")
        .and_then(|mut s| s.execute([map_id]))
        .map_err(storage)?;
    conn.prepare_cached("DELETE FROM concept_map_groups WHERE map_id = ?1")
        .and_then(|mut s| s.execute([map_id]))
        .map_err(storage)?;

    for group in &cm.groups {
        conn.prepare_cached(
            "INSERT OR IGNORE INTO concept_map_groups
             (map_id, source_system, target_system, source_version, target_version, unmapped)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .and_then(|mut s| {
            s.execute(rusqlite::params![
                map_id,
                group.source_system,
                group.target_system,
                group.source_version,
                group.target_version,
                group.unmapped
            ])
        })
        .map_err(storage)?;
    }

    const INSERT_ELEMENT_SQL: &str = "INSERT OR IGNORE INTO concept_map_elements
         (map_id, source_system, source_code, target_system, target_code, equivalence, extra)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)";
    for el in &cm.elements {
        conn.prepare_cached(INSERT_ELEMENT_SQL)
            .and_then(|mut s| {
                s.execute(rusqlite::params![
                    map_id,
                    el.source_system,
                    el.source_code,
                    el.target_system,
                    el.target_code,
                    el.equivalence,
                    el.extra
                ])
            })
            .map_err(storage)?;
    }
    conn.prepare_cached("UPDATE concept_maps SET groups_indexed = 1 WHERE id = ?1")
        .and_then(|mut s| s.execute([map_id]))
        .map_err(storage)?;
    Ok(())
}

/// Make `id` available to an import of rank `incoming_rank`. `true` when no
/// map holds it, or when its holder is a weaker source: that map keeps its
/// content and moves to a fresh id. `false` when the holder ranks at least as
/// high, so the import must take another id.
#[cfg(feature = "sqlite")]
fn release_concept_map_id(
    conn: &Connection,
    id: &str,
    incoming_rank: i32,
) -> Result<bool, HtsError> {
    let holder: Option<Option<i32>> = conn
        .query_row(
            "SELECT authority_rank FROM concept_maps WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| HtsError::StorageError(e.to_string()))?;
    match holder {
        None => Ok(true),
        Some(rank) if bundle_parser::claims_id(incoming_rank, rank) => {
            rekey_concept_map(conn, id, &uuid::Uuid::new_v4().to_string())?;
            Ok(true)
        }
        Some(_) => Ok(false),
    }
}

/// Move a stored map, with its groups and elements, from `old_id` to the
/// unused `new_id`. Their `map_id` has no `ON UPDATE CASCADE`, so they wait on
/// a placeholder row while the map's primary key changes.
#[cfg(feature = "sqlite")]
fn rekey_concept_map(conn: &Connection, old_id: &str, new_id: &str) -> Result<(), HtsError> {
    let parked = format!("urn:uuid:{}", uuid::Uuid::new_v4());
    let run = |sql: &str, params: &[&dyn rusqlite::ToSql]| {
        conn.execute(sql, params)
            .map_err(|e| HtsError::StorageError(e.to_string()))
    };
    run(
        "INSERT INTO concept_maps (id, url, created_at) VALUES (?1, ?1, '')",
        &[&parked],
    )?;
    run(
        "UPDATE concept_map_elements SET map_id = ?1 WHERE map_id = ?2",
        &[&parked, &old_id],
    )?;
    run(
        "UPDATE concept_map_groups SET map_id = ?1 WHERE map_id = ?2",
        &[&parked, &old_id],
    )?;
    run(
        "UPDATE concept_maps SET id = ?1,
           resource_json = CASE WHEN resource_json IS NULL THEN NULL
                                ELSE json_set(resource_json, '$.id', ?1) END
         WHERE id = ?2",
        &[&new_id, &old_id],
    )?;
    run(
        "UPDATE concept_map_elements SET map_id = ?1 WHERE map_id = ?2",
        &[&new_id, &parked],
    )?;
    run(
        "UPDATE concept_map_groups SET map_id = ?1 WHERE map_id = ?2",
        &[&new_id, &parked],
    )?;
    run("DELETE FROM concept_maps WHERE id = ?1", &[&parked])?;
    Ok(())
}

// ── Normalized-table delete helpers (used by CRUD handlers) ───────────────────

/// Resolve the canonical URL of one public CodeSystem identity.
#[cfg(feature = "sqlite")]
pub(crate) fn get_code_system_url(conn: &Connection, id: &str) -> Result<Option<String>, HtsError> {
    conn.query_row(
        "SELECT url FROM code_systems WHERE COALESCE(json_extract(resource_json, '$.id'), id) = ?1",
        [id],
        |row| row.get(0),
    )
    .optional()
    .map_err(|error| HtsError::StorageError(error.to_string()))
}

/// Invalidate complete stored and implicit expansions containing this system.
///
/// Runs inside the CodeSystem write transaction so content changes and cache
/// eviction commit together before subsequent `$expand` requests.
#[cfg(feature = "sqlite")]
pub(crate) fn invalidate_expansion_cache_for_system(
    conn: &Connection,
    system_url: &str,
) -> Result<(), HtsError> {
    // Any remaining row marks an expansion as populated. Invalidate the whole
    // affected entry, including other systems in the same compose, so the next
    // request recomputes a complete result. Unrelated expansions stay cached.
    conn.execute(
        "DELETE FROM value_set_expansions WHERE value_set_id IN (
             SELECT value_set_id FROM value_set_expansions WHERE system_url = ?1
         )",
        [system_url],
    )
    .map_err(|error| HtsError::StorageError(error.to_string()))?;

    // Remove FTS mirrors before their source rows, while affected URLs can
    // still be identified. The direct condition also clears orphaned mirrors.
    for table in ["implicit_expansion_fts", "implicit_expansion_word_fts"] {
        conn.execute(
            &format!(
                "DELETE FROM {table} WHERE system_url = ?1 OR url IN (
                     SELECT url FROM implicit_expansion_cache WHERE system_url = ?1
                 )"
            ),
            [system_url],
        )
        .map_err(|error| HtsError::StorageError(error.to_string()))?;
    }
    conn.execute(
        "DELETE FROM implicit_expansion_cache WHERE url IN (
             SELECT url FROM implicit_expansion_cache WHERE system_url = ?1
         )",
        [system_url],
    )
    .map_err(|error| HtsError::StorageError(error.to_string()))?;
    Ok(())
}

/// Drop the stored expansions a supplement that declares properties may have
/// made incomplete.
///
/// Compose filters read the property values of the supplements in use
/// (`backends::supplement_filters`). An expansion that such a filter
/// contributed to is never stored, so none holds what a supplement gave. But
/// one stored before a supplement was written may lack the codes its values
/// now select, in a value set of the supplemented code system or in any
/// value set that imports one, and the rows do not say which. The same goes
/// for removing a supplement, or its properties: another one that was not
/// read before, such as an older version of it, may take its place. All
/// stored expansions go; they are a cache.
/// (`?fhir_vs` expansions have no property filters and stay.)
#[cfg(feature = "sqlite")]
pub(crate) fn invalidate_expansions_for_property_supplement(
    conn: &Connection,
) -> Result<(), HtsError> {
    let storage = |error: rusqlite::Error| HtsError::StorageError(error.to_string());
    conn.execute("DELETE FROM value_set_expansions", [])
        .map_err(storage)?;
    for table in ["implicit_expansion_fts", "implicit_expansion_word_fts"] {
        conn.execute(
            &format!("DELETE FROM {table} WHERE url LIKE 'inline-compose:%'"),
            [],
        )
        .map_err(storage)?;
    }
    conn.execute(
        "DELETE FROM implicit_expansion_cache WHERE url LIKE 'inline-compose:%'",
        [],
    )
    .map_err(storage)?;
    Ok(())
}

/// Delete one CodeSystem and its child rows by public logical ID.
#[cfg(feature = "sqlite")]
pub(crate) fn delete_code_system(conn: &Connection, id: &str) -> Result<(), HtsError> {
    // Closure and concept FTS tables have no foreign keys, so retain the exact
    // storage ID for their cleanup after deleting the CodeSystem. This leaves
    // derived rows for other versions of the same canonical URL untouched.
    let system_ids: Vec<String> = conn
        .prepare(
            "SELECT id FROM code_systems \
             WHERE COALESCE(json_extract(resource_json, '$.id'), id) = ?1",
        )
        .and_then(|mut s| {
            s.query_map(rusqlite::params![id], |r| r.get::<_, String>(0))
                .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
        })
        .map_err(|error| HtsError::StorageError(error.to_string()))?;

    conn.execute(
        "DELETE FROM code_systems \
         WHERE COALESCE(json_extract(resource_json, '$.id'), id) = ?1",
        rusqlite::params![id],
    )
    .map_err(|e| HtsError::StorageError(e.to_string()))?;

    for sid in &system_ids {
        conn.execute("DELETE FROM concept_closure WHERE system_id = ?1", [sid])
            .map_err(|error| HtsError::StorageError(error.to_string()))?;
        conn.execute(
            "DELETE FROM concept_closure_stale WHERE system_id = ?1",
            [sid],
        )
        .map_err(|error| HtsError::StorageError(error.to_string()))?;
        crate::backends::sqlite::schema::clear_refused_closure(conn, sid)
            .map_err(|error| HtsError::StorageError(error.to_string()))?;
        for table in [
            "concepts_fts",
            "concepts_word_fts",
            "concepts_search_fts",
            "concepts_fts_built",
        ] {
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?1)",
                    [table],
                    |row| row.get(0),
                )
                .map_err(|error| HtsError::StorageError(error.to_string()))?;
            if exists {
                conn.execute(&format!("DELETE FROM {table} WHERE system_id = ?1"), [sid])
                    .map_err(|error| HtsError::StorageError(error.to_string()))?;
            }
        }
    }

    Ok(())
}

/// Delete a ValueSet and its materialized expansion cache by FHIR resource `id`.
#[cfg(feature = "sqlite")]
pub(crate) fn delete_value_set(conn: &Connection, id: &str) -> Result<(), HtsError> {
    conn.execute(
        "DELETE FROM value_sets WHERE COALESCE(json_extract(resource_json, '$.id'), id) = ?1",
        [id],
    )
    .map_err(|error| HtsError::StorageError(error.to_string()))?;
    Ok(())
}

/// Delete a ConceptMap and all its element rows by FHIR resource `id`.
#[cfg(feature = "sqlite")]
pub(crate) fn delete_concept_map(conn: &Connection, id: &str) -> Result<(), HtsError> {
    conn.execute(
        "DELETE FROM concept_maps WHERE id = ?1",
        rusqlite::params![id],
    )
    .map_err(|e| HtsError::StorageError(e.to_string()))?;
    Ok(())
}

/// Strict replacement on the caller's active resource transaction. A code
/// system whose closure would take more than `max_closure_rows` rows, or more
/// than [`MAX_REST_CLOSURE_ROWS`], is refused with [`HtsError::TooCostly`]; the
/// caller rolls back.
#[cfg(feature = "sqlite")]
pub(crate) fn write_resource_in_transaction(
    conn: &Connection,
    resource_type: &str,
    content: &serde_json::Value,
    replace_id: Option<&str>,
    max_closure_rows: usize,
) -> Result<(), HtsError> {
    let parsed = crate::import::parse_crud_resource(resource_type, content)?;
    let kind = ResourceKind::from_resource_type(resource_type).ok_or_else(|| {
        HtsError::InvalidRequest(format!("Unsupported resource type: {resource_type}"))
    })?;
    let id = content["id"]
        .as_str()
        .ok_or_else(|| HtsError::InvalidRequest("Resource id is required".into()))?;
    let version_column = if matches!(kind, ResourceKind::ConceptMap) {
        "''"
    } else {
        "version"
    };
    let canonical_version = if matches!(kind, ResourceKind::ConceptMap) {
        None
    } else {
        content.get("version").and_then(serde_json::Value::as_str)
    };
    let owner: Option<String> = conn
        .query_row(
            &format!(
                "SELECT {} FROM {} WHERE url = ?1 AND COALESCE({version_column}, '') = \
                 COALESCE(?2, '')",
                kind.sqlite_identity_expression(),
                kind.table()
            ),
            rusqlite::params![content["url"].as_str(), canonical_version],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| HtsError::StorageError(error.to_string()))?;
    if owner.as_deref().is_some_and(|owner| owner != id) {
        return Err(HtsError::Conflict(
            "Canonical URL and version already belong to another resource id".into(),
        ));
    }
    if replace_id.is_none() {
        let exists: bool = conn
            .query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM {} WHERE {} = ?1)",
                    kind.table(),
                    kind.sqlite_identity_expression()
                ),
                [id],
                |row| row.get(0),
            )
            .map_err(|error| HtsError::StorageError(error.to_string()))?;
        if exists {
            return Err(HtsError::InvalidRequest(
                "Resource id already identifies an imported resource".into(),
            ));
        }
    }
    // Asked before the row is deleted. A write holds one resource.
    let mut replaces_same_supplement = false;
    if let Some(id) = replace_id {
        if let [cs] = parsed.code_systems.as_slice() {
            replaces_same_supplement =
                supplement_stored_as(conn, cs, &cs.resource_json.to_string())?;
        }
        delete_resource_in_transaction(conn, kind, id, replaces_same_supplement)?;
    }
    let mut stats = ImportStats::default();
    for cs in &parsed.code_systems {
        write_code_system(conn, cs, &mut stats, false, false, replaces_same_supplement)?;
        let sid: String = conn
            .query_row(
                "SELECT id FROM code_systems WHERE url = ?1 AND \
                 COALESCE(version, '') = COALESCE(?2, '')",
                rusqlite::params![cs.url, cs.version],
                |row| row.get(0),
            )
            .map_err(|error| HtsError::StorageError(error.to_string()))?;
        let max_rows = max_closure_rows.min(MAX_REST_CLOSURE_ROWS);
        schema::write_concept_closure(conn, &sid, max_rows)
            .map_err(|e| rest_refusal_of(&cs.url, e))?;
    }
    for vs in &parsed.value_sets {
        write_value_set(conn, vs, &mut stats)?;
    }
    for cm in &parsed.concept_maps {
        write_concept_map(conn, cm, &mut stats)?;
    }
    let assigned: String = conn
        .query_row(
            &format!(
                "SELECT {} FROM {} WHERE url = ?1 AND COALESCE({version_column}, '') = \
                 COALESCE(?2, '')",
                kind.sqlite_identity_expression(),
                kind.table()
            ),
            rusqlite::params![content["url"].as_str(), canonical_version],
            |row| row.get(0),
        )
        .map_err(|error| HtsError::StorageError(error.to_string()))?;
    if assigned != id {
        return Err(HtsError::InvalidRequest(
            "Resource id is reserved by another terminology resource".into(),
        ));
    }
    Ok(())
}

/// Delete exactly one identity, including derived data, in the caller's transaction.
/// `rewrites_same_supplement` is true when the caller writes the supplement
/// again as it is stored, which leaves the stored expansions right.
#[cfg(feature = "sqlite")]
pub(crate) fn delete_resource_in_transaction(
    conn: &Connection,
    kind: crate::backends::resource_identity::ResourceKind,
    id: &str,
    rewrites_same_supplement: bool,
) -> Result<(), HtsError> {
    match kind {
        ResourceKind::CodeSystem => {
            let url = get_code_system_url(conn, id)?;
            // Asked before the row is deleted.
            let drops_expansions = !rewrites_same_supplement
                && stored_supplement_declares_properties(
                    conn,
                    "COALESCE(json_extract(resource_json, '$.id'), id) = ?1",
                    [id],
                )?;
            delete_code_system(conn, id)?;
            if drops_expansions {
                invalidate_expansions_for_property_supplement(conn)?;
            }
            if let Some(url) = url {
                invalidate_expansion_cache_for_system(conn, &url)?;
            }
            Ok(())
        }
        ResourceKind::ValueSet => delete_value_set(conn, id),
        ResourceKind::ConceptMap => delete_concept_map(conn, id),
    }
}

// ── Timestamp helper ───────────────────────────────────────────────────────────

#[cfg(feature = "sqlite")]
fn utc_now() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Build a multi-version-safe storage id for a CodeSystem.
///
/// The HTS schema permits multiple `code_systems` rows that share a canonical
/// `url` provided each row has a distinct `version`. Tx-ecosystem fixtures
/// frequently ship the same FHIR `id` (e.g. `"version"`) for every version of
/// a CodeSystem, so a 1:1 use of `id` would collide on the PK. Suffixing the
/// version makes the storage id deterministic per (url, version) without
/// forcing callers to thread the URL through.
///
/// A SNOMED CT edition version URI
/// (`http://snomed.info/sct/{module}/version/{date}`, see
/// [`crate::snomed_edition`]) is shortened to `{module}/{date}`, and to the
/// bare `{date}` for the International Edition. The storage id is repeated as
/// `system_id` in every concept, hierarchy, closure and full-text row, and
/// SNOMED CT is the largest system by far, so the 50 constant bytes of the
/// URI would be paid millions of times per release. The module and the date
/// are all that tells two such URIs apart. The International form is also the
/// id such a release had before edition URIs (`snomed-ct|20250101`), which is
/// the id a migrated row keeps.
pub(crate) fn storage_id_for(fhir_id: &str, version: Option<&str>) -> String {
    use crate::snomed_edition::{EditionVersion, INTERNATIONAL_EDITION};
    match version {
        Some(v) if !v.is_empty() => match crate::snomed_edition::parse(v) {
            Some(EditionVersion {
                module: INTERNATIONAL_EDITION,
                date: Some(date),
            }) => format!("{fhir_id}|{date}"),
            Some(EditionVersion {
                module,
                date: Some(date),
            }) => format!("{fhir_id}|{module}/{date}"),
            _ => format!("{fhir_id}|{v}"),
        },
        _ => fhir_id.to_owned(),
    }
}

#[cfg(test)]
mod storage_id_tests {
    use super::storage_id_for;

    #[test]
    fn storage_id_suffixes_the_version() {
        assert_eq!(storage_id_for("version", None), "version");
        assert_eq!(storage_id_for("version", Some("")), "version");
        assert_eq!(storage_id_for("version", Some("1.0.0")), "version|1.0.0");
        assert_eq!(
            storage_id_for("snomed-ct", Some("20250101")),
            "snomed-ct|20250101"
        );
    }

    /// A SNOMED CT edition version URI keeps only its module and date (the
    /// date alone for the International Edition), so the
    /// id that every concept and closure row repeats stays short. Two editions
    /// of one date, and two dates of one edition, still get distinct ids.
    #[test]
    fn storage_id_shortens_a_snomed_edition_version_uri() {
        let int = storage_id_for(
            "snomed-ct",
            Some("http://snomed.info/sct/900000000000207008/version/20250101"),
        );
        // The International Edition keeps the id it had before edition URIs.
        assert_eq!(int, "snomed-ct|20250101");
        let de = storage_id_for(
            "snomed-ct",
            Some("http://snomed.info/sct/11000274103/version/20250101"),
        );
        let de_newer = storage_id_for(
            "snomed-ct",
            Some("http://snomed.info/sct/11000274103/version/20251115"),
        );
        assert_eq!(de, "snomed-ct|11000274103/20250101");
        assert_ne!(de, de_newer);
        // An edition URI without a release is not a stored version; it is
        // kept as it is, like any other version string.
        assert_eq!(
            storage_id_for("x", Some("http://snomed.info/sct/11000274103")),
            "x|http://snomed.info/sct/11000274103"
        );
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use crate::backends::sqlite::SqliteTerminologyBackend;
    use crate::import::BundleImportBackend;
    use crate::traits::CodeSystemOperations;
    use crate::types::LookupRequest;
    use helios_persistence::tenant::TenantContext;

    fn backend() -> SqliteTerminologyBackend {
        SqliteTerminologyBackend::in_memory().expect("in-memory backend should initialise")
    }

    fn ctx() -> TenantContext {
        TenantContext::system()
    }

    fn minimal_bundle_json() -> &'static str {
        r#"{
          "resourceType": "Bundle",
          "type": "collection",
          "entry": [
            {
              "resource": {
                "resourceType": "CodeSystem",
                "id": "cs-test",
                "url": "http://example.org/cs",
                "version": "1.0",
                "name": "TestCS",
                "status": "active",
                "content": "complete",
                "concept": [
                  {
                    "code": "A",
                    "display": "Concept A",
                    "definition": "First concept",
                    "concept": [
                      {
                        "code": "B",
                        "display": "Concept B",
                        "concept": [
                          { "code": "C", "display": "Concept C" }
                        ]
                      }
                    ]
                  }
                ]
              }
            },
            {
              "resource": {
                "resourceType": "ValueSet",
                "id": "vs-test",
                "url": "http://example.org/vs",
                "status": "active",
                "compose": {
                  "include": [{ "system": "http://example.org/cs" }]
                }
              }
            },
            {
              "resource": {
                "resourceType": "ConceptMap",
                "id": "cm-test",
                "url": "http://example.org/cm",
                "status": "active",
                "group": [{
                  "source": "http://example.org/cs",
                  "target": "http://example.org/other",
                  "element": [{
                    "code": "A",
                    "target": [{ "code": "Z", "equivalence": "equivalent" }]
                  }]
                }]
              }
            }
          ]
        }"#
    }

    #[tokio::test]
    async fn import_bundle_inserts_all_resource_types() {
        let b = backend();
        let ctx = ctx();
        let stats = b
            .import_bundle(&ctx, minimal_bundle_json().as_bytes())
            .await
            .unwrap();

        assert_eq!(stats.code_systems, 1);
        assert_eq!(stats.value_sets, 1);
        assert_eq!(stats.concept_maps, 1);
        assert_eq!(stats.concepts, 3); // A + B + C
        assert!(stats.errors.is_empty());
    }

    #[tokio::test]
    async fn import_then_lookup_end_to_end() {
        let b = backend();
        let ctx = ctx();
        b.import_bundle(&ctx, minimal_bundle_json().as_bytes())
            .await
            .unwrap();

        let resp = b
            .lookup(
                &ctx,
                LookupRequest {
                    system: "http://example.org/cs".into(),
                    code: "A".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(resp.display.as_deref(), Some("Concept A"));
    }

    /// #295 (Leg A): re-importing a CodeSystem must invalidate that system's
    /// concept FTS — both the content rows and the `concepts_fts_built` tracker
    /// — so a subsequent build reflects the new data instead of serving stale
    /// display/synonym rows. Proven directly: after a re-import the tracker row
    /// is gone (which forces a rebuild) and the stale display is no longer
    /// indexed; a rebuild then indexes the new display.
    #[tokio::test]
    async fn reimport_invalidates_concept_fts() {
        let b = backend();
        let ctx = ctx();

        // Same id/url/version each time → a stable storage system_id, so the
        // concept is updated in place (the case per-system invalidation covers).
        let cs_bundle = |display: &str| {
            format!(
                r#"{{"resourceType":"Bundle","type":"collection","entry":[
                    {{"resource":{{"resourceType":"CodeSystem","id":"cs-x",
                        "url":"http://example.org/csx","version":"1.0",
                        "status":"active","content":"complete",
                        "concept":[{{"code":"A","display":"{display}"}}]}}}}]}}"#
            )
        };

        let tracker_rows = |b: &SqliteTerminologyBackend| -> i64 {
            let conn = b.pool().get().unwrap();
            conn.query_row(
                "SELECT COUNT(*) FROM concepts_fts_built cfb \
                 JOIN code_systems cs ON cfb.system_id = cs.id \
                 WHERE cs.url = 'http://example.org/csx'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        let fts_display_count = |b: &SqliteTerminologyBackend, display: &str| -> i64 {
            let conn = b.pool().get().unwrap();
            conn.query_row(
                "SELECT COUNT(*) FROM concepts_fts WHERE display = ?1",
                [display],
                |r| r.get(0),
            )
            .unwrap()
        };

        // Import + build FTS.
        b.import_bundle(&ctx, cs_bundle("Original A").as_bytes())
            .await
            .unwrap();
        b.finalize_after_bootstrap().unwrap();
        assert_eq!(tracker_rows(&b), 1, "system tracked after first build");
        assert_eq!(
            fts_display_count(&b, "Original A"),
            1,
            "original display indexed"
        );

        // Re-import the same system with a changed display.
        b.import_bundle(&ctx, cs_bundle("Changed A").as_bytes())
            .await
            .unwrap();

        // Leg A must have cleared this system's tracker row AND its FTS content.
        assert_eq!(
            tracker_rows(&b),
            0,
            "re-import must clear the concepts_fts_built tracker row"
        );
        assert_eq!(
            fts_display_count(&b, "Original A"),
            0,
            "stale FTS content must be removed on re-import"
        );

        // A rebuild reflects the new display.
        b.finalize_after_bootstrap().unwrap();
        assert_eq!(tracker_rows(&b), 1, "system re-tracked after rebuild");
        assert_eq!(
            fts_display_count(&b, "Changed A"),
            1,
            "new display indexed after rebuild"
        );
    }

    #[tokio::test]
    async fn import_invalid_json_returns_error() {
        let b = backend();
        let ctx = ctx();
        let result = b.import_bundle(&ctx, b"not json").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn import_non_bundle_returns_error() {
        let b = backend();
        let ctx = ctx();
        let data = br#"{"resourceType":"Patient","id":"p1"}"#;
        let result = b.import_bundle(&ctx, data).await;
        assert!(result.is_err());
    }

    /// Two CodeSystems sharing a canonical URL but declaring distinct
    /// `version` values (and the same FHIR `id`) must coexist.
    ///
    /// Mirrors `tx-ecosystem/tests/version/codesystem-version-{1,2}.json`,
    /// which both ship `"id":"version"` + the same `url`. The legacy
    /// `UNIQUE(url)` constraint dropped one of them; the new composite
    /// `(url, version)` index lets both survive.
    #[tokio::test]
    async fn import_two_versions_same_url_keeps_both() {
        let b = backend();
        let ctx = ctx();

        let bundle = r#"{
          "resourceType": "Bundle",
          "type": "collection",
          "entry": [
            {
              "resource": {
                "resourceType": "CodeSystem",
                "id": "version",
                "url": "http://example.org/cs/multi",
                "version": "1.0.0",
                "status": "active",
                "content": "complete",
                "concept": [{ "code": "code1", "display": "Display 1 (1.0)" }]
              }
            },
            {
              "resource": {
                "resourceType": "CodeSystem",
                "id": "version",
                "url": "http://example.org/cs/multi",
                "version": "1.2.0",
                "status": "active",
                "content": "complete",
                "concept": [
                  { "code": "code1", "display": "Display 1 (1.2)" },
                  { "code": "code3", "display": "Display 3 (1.2)" }
                ]
              }
            }
          ]
        }"#;

        let stats = b.import_bundle(&ctx, bundle.as_bytes()).await.unwrap();
        assert_eq!(stats.code_systems, 2);
        assert!(
            stats.errors.is_empty(),
            "no errors expected, got: {:?}",
            stats.errors
        );

        let conn = b.pool().get().unwrap();
        let row_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM code_systems WHERE url = 'http://example.org/cs/multi'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(row_count, 2, "both versions must coexist");

        // Each version owns its own concept set.
        let v1_concepts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM concepts c JOIN code_systems s ON c.system_id = s.id \
                 WHERE s.url = 'http://example.org/cs/multi' AND s.version = '1.0.0'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let v2_concepts: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM concepts c JOIN code_systems s ON c.system_id = s.id \
                 WHERE s.url = 'http://example.org/cs/multi' AND s.version = '1.2.0'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v1_concepts, 1);
        assert_eq!(v2_concepts, 2);
    }

    #[tokio::test]
    async fn hierarchy_materialized_from_nesting() {
        let b = backend();
        let ctx = ctx();
        b.import_bundle(&ctx, minimal_bundle_json().as_bytes())
            .await
            .unwrap();

        // Multi-version storage_id is opaque, so resolve it via URL first.
        let conn = b.pool().get().unwrap();
        let system_id: String = conn
            .query_row(
                "SELECT id FROM code_systems WHERE url = 'http://example.org/cs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM concept_hierarchy WHERE system_id = ?1",
                [&system_id],
                |r| r.get(0),
            )
            .unwrap();
        // A→B and B→C
        assert_eq!(count, 2, "Two hierarchy edges should be materialized");
    }

    /// A bundle with one CodeSystem whose single concept carries the given
    /// designations and properties. Used to verify re-import replacement.
    fn cs_with_concept_extras(designations: &str, properties: &str) -> String {
        format!(
            r#"{{
              "resourceType": "Bundle",
              "type": "collection",
              "entry": [{{
                "resource": {{
                  "resourceType": "CodeSystem",
                  "url": "http://example.org/cs",
                  "version": "1.0",
                  "status": "active",
                  "content": "complete",
                  "concept": [{{
                    "code": "A",
                    "display": "Alpha",
                    "designation": [{designations}],
                    "property": [{properties}]
                  }}]
                }}
              }}]
            }}"#
        )
    }

    fn count_rows(b: &SqliteTerminologyBackend, table: &str) -> i64 {
        let conn = b.pool().get().unwrap();
        let sql = format!(
            "SELECT COUNT(*) FROM {table} d \
             JOIN concepts c ON c.id = d.concept_id \
             JOIN code_systems s ON s.id = c.system_id \
             WHERE s.url = 'http://example.org/cs'"
        );
        conn.query_row(&sql, [], |r| r.get(0)).unwrap()
    }

    /// Re-importing a concept must *replace* its designations and properties,
    /// not accumulate or leave stale rows — even when the new set is smaller or
    /// empty (the filtered-language re-import case). Regression for the
    /// `has_props`/`has_desigs` guards that previously skipped the delete when
    /// the incoming slice was empty.
    #[tokio::test]
    async fn reimport_replaces_designations_and_properties() {
        let b = backend();
        let ctx = ctx();

        // First import: two designations (en + de) and one property.
        let first = cs_with_concept_extras(
            r#"{ "language": "en", "value": "Alpha" },
               { "language": "de", "value": "Alpha-DE" }"#,
            r#"{ "code": "p1", "valueString": "v1" }"#,
        );
        b.import_bundle(&ctx, first.as_bytes()).await.unwrap();
        assert_eq!(count_rows(&b, "concept_designations"), 2);
        assert_eq!(count_rows(&b, "concept_properties"), 1);

        // Re-import with a narrower set: only the English designation, no
        // properties. The German designation and the property must be gone.
        let second = cs_with_concept_extras(r#"{ "language": "en", "value": "Alpha" }"#, "");
        b.import_bundle(&ctx, second.as_bytes()).await.unwrap();
        assert_eq!(
            count_rows(&b, "concept_designations"),
            1,
            "stale German designation must be removed on re-import"
        );
        assert_eq!(
            count_rows(&b, "concept_properties"),
            0,
            "stale property must be removed on re-import"
        );
    }

    /// A CodeSystem with an `is-a` hierarchy `A > A.0`, as posted to `/import`.
    fn hierarchical_cs_bundle() -> String {
        serde_json::json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [{ "resource": hierarchical_cs() }]
        })
        .to_string()
    }

    fn hierarchical_cs() -> serde_json::Value {
        serde_json::json!({
            "resourceType": "CodeSystem",
            "id": "s3",
            "url": "http://ex.org/s3",
            "status": "active",
            "content": "complete",
            "hierarchyMeaning": "is-a",
            "concept": [{
                "code": "A",
                "concept": [{ "code": "A.0" }]
            }]
        })
    }

    async fn subsumes_a_a0(b: &SqliteTerminologyBackend) -> crate::types::SubsumptionOutcome {
        b.subsumes(
            &ctx(),
            crate::types::SubsumesRequest {
                system: "http://ex.org/s3".into(),
                version: None,
                code_a: "A".into(),
                code_b: "A.0".into(),
            },
        )
        .await
        .unwrap()
        .outcome
    }

    /// Re-posting an existing CodeSystem to `/import` must leave its closure
    /// usable. It used to delete the closure and defer the rebuild to the next
    /// startup, so `$subsumes` answered `not-subsumed` in between (#2128).
    #[tokio::test]
    async fn reimport_keeps_closure_current() {
        use crate::types::SubsumptionOutcome;
        let b = backend();
        let bundle = hierarchical_cs_bundle();

        b.import_bundle(&ctx(), bundle.as_bytes()).await.unwrap();
        assert_eq!(subsumes_a_a0(&b).await, SubsumptionOutcome::Subsumes);

        b.import_bundle(&ctx(), bundle.as_bytes()).await.unwrap();
        assert_eq!(
            subsumes_a_a0(&b).await,
            SubsumptionOutcome::Subsumes,
            "re-import must rebuild the closure it deletes"
        );
    }

    /// A deferred batch that removes the system's last hierarchy edge must
    /// still be rebuilt on finalize. The rebuild used to select only systems
    /// that still had edges, so the kept closure went on answering `subsumes`
    /// for the removed edge through every later finalize and restart. The
    /// expansions persisted from the kept closure go with it.
    #[tokio::test]
    async fn deferred_reimport_dropping_last_edge_rebuilds_on_finalize() {
        use crate::types::SubsumptionOutcome;
        let b = backend();
        b.import_bundle(&ctx(), hierarchical_cs_bundle().as_bytes())
            .await
            .unwrap();
        assert_eq!(subsumes_a_a0(&b).await, SubsumptionOutcome::Subsumes);

        // A.0 again, now with no parent: the only edge is gone.
        let mut cs = hierarchical_cs();
        cs["concept"] = serde_json::json!([{ "code": "A.0" }]);
        let flat = serde_json::json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [{ "resource": cs }]
        })
        .to_string();
        b.import_bundle_deferred(&ctx(), flat.as_bytes())
            .await
            .unwrap();
        // An `is-a` expansion answered from the kept closure, as persisted.
        b.pool()
            .get()
            .unwrap()
            .execute(
                "INSERT INTO implicit_expansion_cache (url, system_url, code, display)
                 VALUES ('http://ex.org/s3?fhir_vs=isa/A', 'http://ex.org/s3', 'A.0', NULL)",
                [],
            )
            .unwrap();

        b.finalize_after_bootstrap().unwrap();
        let count = |sql: &str| -> i64 {
            b.pool()
                .get()
                .unwrap()
                .query_row(sql, [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count("SELECT COUNT(*) FROM concept_closure_stale"), 0);
        assert_eq!(count("SELECT COUNT(*) FROM implicit_expansion_cache"), 0);
        assert_eq!(subsumes_a_a0(&b).await, SubsumptionOutcome::NotSubsumed);
    }

    /// A deferred batch of an existing system keeps the closure it has, marks
    /// it stale, and leaves the rebuild to `finalize_after_bootstrap`, which
    /// the chunked CLI / bootstrap loads run once at the end.
    #[tokio::test]
    async fn deferred_reimport_rebuilds_on_finalize() {
        use crate::types::SubsumptionOutcome;
        let b = backend();
        let bundle = hierarchical_cs_bundle();

        b.import_bundle(&ctx(), bundle.as_bytes()).await.unwrap();
        b.import_bundle_deferred(&ctx(), bundle.as_bytes())
            .await
            .unwrap();
        let count = |sql: &str| -> i64 {
            b.pool()
                .get()
                .unwrap()
                .query_row(sql, [], |r| r.get(0))
                .unwrap()
        };
        assert!(
            count("SELECT COUNT(*) FROM concept_closure") > 0,
            "a deferred batch keeps the closure it found"
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM concept_closure_stale"),
            1,
            "a deferred batch marks the closure stale"
        );
        assert_eq!(subsumes_a_a0(&b).await, SubsumptionOutcome::Subsumes);

        b.finalize_after_bootstrap().unwrap();
        assert_eq!(count("SELECT COUNT(*) FROM concept_closure_stale"), 0);
        assert_eq!(subsumes_a_a0(&b).await, SubsumptionOutcome::Subsumes);
    }

    /// Strict CRUD normalization builds closure before its transaction commits.
    #[tokio::test]
    async fn crud_import_code_system_builds_closure() {
        use crate::types::SubsumptionOutcome;
        let b = backend();
        {
            let conn = b.pool().get().unwrap();
            let resource = hierarchical_cs();
            for replace_id in [None, resource["id"].as_str()] {
                let tx = conn.unchecked_transaction().unwrap();
                super::write_resource_in_transaction(
                    &tx,
                    "CodeSystem",
                    &resource,
                    replace_id,
                    super::MAX_REST_CLOSURE_ROWS,
                )
                .unwrap();
                tx.commit().unwrap();
            }
        }
        crate::traits::TerminologyCaches::invalidate_caches(&b);
        assert_eq!(subsumes_a_a0(&b).await, SubsumptionOutcome::Subsumes);
    }

    /// A bundle for `http://example.org/cs/moves` whose concepts are given as
    /// `(code, parents)` pairs, with parents expressed as `parent` properties.
    fn cs_with_parents(concepts: &[(&str, &[&str])]) -> String {
        let concepts: Vec<serde_json::Value> = concepts
            .iter()
            .map(|(code, parents)| {
                let props: Vec<serde_json::Value> = parents
                    .iter()
                    .map(|p| serde_json::json!({"code": "parent", "valueCode": p}))
                    .collect();
                serde_json::json!({"code": code, "display": code, "property": props})
            })
            .collect();
        serde_json::json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [{"resource": {
                "resourceType": "CodeSystem",
                "url": "http://example.org/cs/moves",
                "version": "1.0",
                "status": "active",
                "content": "complete",
                "property": [{"code": "parent", "type": "code"}],
                "concept": concepts
            }}]
        })
        .to_string()
    }

    fn hierarchy_edges(b: &SqliteTerminologyBackend) -> Vec<(String, String)> {
        let conn = b.pool().get().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT h.parent_code, h.child_code FROM concept_hierarchy h \
                 JOIN code_systems s ON s.id = h.system_id \
                 WHERE s.url = 'http://example.org/cs/moves' \
                 ORDER BY h.parent_code, h.child_code",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn edges(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(p, c)| (p.to_string(), c.to_string()))
            .collect()
    }

    /// Re-importing a CodeSystem with a reversed edge must replace the old
    /// edge, not add the new one beside it and form a cycle (#2129).
    #[tokio::test]
    async fn reimport_replaces_reversed_hierarchy_edge() {
        let b = backend();
        let ctx = ctx();

        b.import_bundle(
            &ctx,
            cs_with_parents(&[("P", &[]), ("C", &["P"])]).as_bytes(),
        )
        .await
        .unwrap();
        assert_eq!(hierarchy_edges(&b), edges(&[("P", "C")]));

        b.import_bundle(
            &ctx,
            cs_with_parents(&[("P", &["C"]), ("C", &[])]).as_bytes(),
        )
        .await
        .unwrap();
        assert_eq!(
            hierarchy_edges(&b),
            edges(&[("C", "P")]),
            "the stale P>C edge must be gone, or P and C are each other's parent"
        );
    }

    /// A concept that moves to a different parent loses the old edge, and a
    /// concept with several parents keeps all of them.
    #[tokio::test]
    async fn reimport_replaces_moved_parent_and_keeps_polyhierarchy() {
        let b = backend();
        let ctx = ctx();

        let first = cs_with_parents(&[("A", &[]), ("B", &[]), ("X", &["A"]), ("Y", &["A", "B"])]);
        b.import_bundle(&ctx, first.as_bytes()).await.unwrap();
        assert_eq!(
            hierarchy_edges(&b),
            edges(&[("A", "X"), ("A", "Y"), ("B", "Y")])
        );

        let second = cs_with_parents(&[("A", &[]), ("B", &[]), ("X", &["B"]), ("Y", &["A", "B"])]);
        b.import_bundle(&ctx, second.as_bytes()).await.unwrap();
        assert_eq!(
            hierarchy_edges(&b),
            edges(&[("A", "Y"), ("B", "X"), ("B", "Y")])
        );
    }

    /// Chunked loads send each concept in exactly one batch, so a later batch
    /// must not remove edges written by an earlier one.
    #[tokio::test]
    async fn later_batch_keeps_earlier_batch_edges() {
        let b = backend();
        let ctx = ctx();

        b.import_bundle(
            &ctx,
            cs_with_parents(&[("A", &[]), ("B", &["A"])]).as_bytes(),
        )
        .await
        .unwrap();
        b.import_bundle(&ctx, cs_with_parents(&[("C", &["B"])]).as_bytes())
            .await
            .unwrap();
        assert_eq!(hierarchy_edges(&b), edges(&[("A", "B"), ("B", "C")]));
    }
}
