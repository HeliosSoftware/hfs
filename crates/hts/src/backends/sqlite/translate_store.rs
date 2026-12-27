//! What `$translate` reads beside the element rows: `concept_map_groups`,
//! the `extra` column of `concept_map_elements`, and the migration that
//! brings a database written before they existed up to date.
//!
//! The importer writes all of it with every ConceptMap
//! ([`crate::import::fhir_bundle::write_concept_map_content`]). [`migrate`]
//! adds the table and columns to an older database and indexes the maps
//! already there, from the resource each one was imported from.
//! `concept_maps.groups_indexed` says which maps are done; the reads treat a
//! map that is not (a row written by other means) as having the groups its
//! element rows show.

use rusqlite::{Connection, OptionalExtension};

use crate::backends::{MAX_TRANSLATE_GROUPS, MAX_TRANSLATE_ROWS, ensure_translate_within};
use crate::error::HtsError;
use crate::import::bundle_parser::parse_concept_map_value;
use crate::import::fhir_bundle::write_concept_map_content;
use crate::types::{MapGroupQuery, StoredMap, StoredMapElement, StoredMapGroup};

/// Maps indexed per transaction, so a writer waits for one batch at most.
const INDEX_BATCH: usize = 50;

/// Progress of the upgrade is logged every this many maps.
const LOG_EVERY: usize = 500;

/// `ConceptMap.group` without its elements: how `$translate` finds the maps
/// that go from a code system, and what a group does with a code it has no
/// element for (`unmapped`, JSON). One row per group; two groups of a map
/// may differ in the versions of their systems only.
const GROUPS_DDL: &str = "
CREATE TABLE IF NOT EXISTS concept_map_groups (
    map_id         TEXT NOT NULL REFERENCES concept_maps(id) ON DELETE CASCADE,
    source_system  TEXT NOT NULL,
    target_system  TEXT NOT NULL,
    source_version TEXT,
    target_version TEXT,
    unmapped       TEXT
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_map_groups_key
    ON concept_map_groups(map_id, source_system, target_system,
                          COALESCE(source_version, ''), COALESCE(target_version, ''));
CREATE INDEX IF NOT EXISTS idx_map_groups_source
    ON concept_map_groups(source_system, target_system);
CREATE INDEX IF NOT EXISTS idx_map_groups_target
    ON concept_map_groups(target_system, source_system);
-- `value_sets_resolvable` looks code systems up by the value set of all
-- their codes; without this it reads every stored CodeSystem resource.
CREATE INDEX IF NOT EXISTS idx_code_systems_value_set
    ON code_systems(json_extract(resource_json, '$.valueSet'));
";

fn storage_error(error: rusqlite::Error) -> HtsError {
    HtsError::StorageError(error.to_string())
}

/// Adds the columns and the partial index, then indexes every stored map
/// that is not indexed yet.
///
/// Idempotent. After the first run the indexing finds nothing through
/// `idx_concept_maps_unindexed` and costs one index probe.
pub(crate) fn migrate(conn: &Connection) -> Result<(), HtsError> {
    // A group is told apart by its systems and their versions: one map may
    // hold a group per version of a code system (#4262). A build that keyed
    // the table by the systems alone merged such groups; its table is
    // dropped here and every map indexed again.
    let earlier_form: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master
                            WHERE type = 'table' AND name = 'concept_map_groups'
                              AND sql LIKE '%PRIMARY KEY%')",
            [],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    if earlier_form {
        conn.execute_batch("DROP TABLE concept_map_groups;")
            .map_err(storage_error)?;
    }
    conn.execute_batch(GROUPS_DDL).map_err(storage_error)?;
    for sql in [
        "ALTER TABLE concept_map_elements ADD COLUMN extra TEXT",
        "ALTER TABLE concept_maps ADD COLUMN groups_indexed INTEGER",
    ] {
        match conn.execute_batch(sql) {
            Ok(()) => {}
            Err(e) if e.to_string().contains("duplicate column name") => {}
            Err(e) => return Err(storage_error(e)),
        }
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_concept_maps_unindexed ON concept_maps(id)
           WHERE groups_indexed IS NULL;",
    )
    .map_err(storage_error)?;
    if earlier_form {
        conn.execute_batch("UPDATE concept_maps SET groups_indexed = NULL;")
            .map_err(storage_error)?;
    }
    index_stored_maps(conn)
}

/// Gives every map without `groups_indexed` its groups, in id order and
/// [`INDEX_BATCH`] maps per transaction.
///
/// A map that has the resource it was imported from is written again from
/// it, which also stores what the older importer left out (`noMap`,
/// comments, value sets, `unmapped`, the scopes). A map without one keeps
/// its element rows and gets the groups they show.
fn index_stored_maps(conn: &Connection) -> Result<(), HtsError> {
    let pending: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM concept_maps WHERE groups_indexed IS NULL",
            [],
            |row| row.get(0),
        )
        .map_err(storage_error)?;
    if pending > 0 {
        tracing::info!(
            maps = pending,
            "Indexing stored ConceptMaps for $translate (once, after an upgrade); the server \
             answers when this is done"
        );
    }
    let mut indexed = 0usize;
    loop {
        // Every map of a batch is marked, so the next batch starts after it.
        let batch: Vec<String> = conn
            .prepare_cached(&format!(
                "SELECT id FROM concept_maps WHERE groups_indexed IS NULL
                  ORDER BY id LIMIT {INDEX_BATCH}"
            ))
            .and_then(|mut stmt| stmt.query_map([], |row| row.get(0))?.collect())
            .map_err(storage_error)?;
        if batch.is_empty() {
            break;
        }
        let transaction = conn.unchecked_transaction().map_err(storage_error)?;
        for id in &batch {
            let resource: Option<String> = transaction
                .query_row(
                    "SELECT resource_json FROM concept_maps WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(storage_error)?
                .flatten();
            let parsed = resource
                .as_deref()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                .and_then(|value| parse_concept_map_value(&value))
                .filter(|map| !map.groups.is_empty());
            match parsed {
                Some(map) => {
                    write_concept_map_content(&transaction, id, &map)?;
                    transaction
                        .execute(
                            "UPDATE concept_maps SET source_uri = ?1, target_uri = ?2 WHERE id = ?3",
                            rusqlite::params![map.source_uri, map.target_uri, id],
                        )
                        .map_err(storage_error)?;
                }
                None => {
                    transaction
                        .execute(
                            "INSERT OR IGNORE INTO concept_map_groups
                                 (map_id, source_system, target_system)
                             SELECT DISTINCT map_id, source_system, target_system
                               FROM concept_map_elements WHERE map_id = ?1",
                            [id],
                        )
                        .map_err(storage_error)?;
                    transaction
                        .execute(
                            "UPDATE concept_maps SET groups_indexed = 1 WHERE id = ?1",
                            [id],
                        )
                        .map_err(storage_error)?;
                }
            }
        }
        transaction.commit().map_err(storage_error)?;
        indexed += batch.len();
        if indexed % LOG_EVERY < batch.len() {
            tracing::info!(
                indexed,
                of = pending,
                "Indexing stored ConceptMaps for $translate"
            );
        }
    }
    if indexed > 0 {
        tracing::info!(maps = indexed, "Indexed stored ConceptMaps for $translate");
    }
    Ok(())
}

/// See [`crate::traits::ConceptMapOperations::value_sets_resolvable`].
/// `urls` is a JSON array of strings, bound as one value.
pub(crate) fn value_sets_resolvable(
    conn: &Connection,
    urls: &str,
) -> Result<Vec<String>, HtsError> {
    conn.prepare_cached(
        "SELECT url FROM value_sets
          WHERE url IN (SELECT value FROM json_each(?1))
         UNION
         SELECT json_extract(resource_json, '$.valueSet') FROM code_systems
          WHERE json_extract(resource_json, '$.valueSet')
                IN (SELECT value FROM json_each(?1))",
    )
    .and_then(|mut stmt| stmt.query_map([urls], |row| row.get(0))?.collect())
    .map_err(storage_error)
}

/// See [`crate::traits::ConceptMapOperations::translate_maps`].
pub(crate) fn maps(conn: &Connection, query: &MapGroupQuery) -> Result<Vec<StoredMap>, HtsError> {
    const COLUMNS: &str =
        "cm.id, cm.url, cm.version, cm.source_uri, cm.target_uri, cm.authority_rank";
    // A map this server must not use (crate::modifiers) is no candidate.
    let usable = |date: &str| {
        format!(
            "(cm.use_refusal IS NULL OR cm.use_refusal = '')
             AND ({date} IS NULL OR json_extract(cm.resource_json, '$.date') <= {date})"
        )
    };
    let row_limit = MAX_TRANSLATE_GROUPS + 1;
    // Each statement has two halves: the maps whose groups are indexed, and
    // the maps that are not (none, after `migrate`), whose groups are read
    // off their element rows through the partial index. The column names are
    // chosen here; every value is bound.
    let (sql, params): (String, Vec<&dyn rusqlite::ToSql>) = if let Some(url) = &query.url {
        let usable = usable("?2");
        (
            format!(
                "SELECT {COLUMNS}, g.source_system, g.target_system,
                        g.source_version, g.target_version, g.unmapped
                   FROM concept_maps cm
                   LEFT JOIN concept_map_groups g ON g.map_id = cm.id
                  WHERE cm.url = ?1 AND {usable}
                 UNION ALL
                 SELECT DISTINCT {COLUMNS}, e.source_system, e.target_system, NULL, NULL, NULL
                   FROM concept_maps cm
                   JOIN concept_map_elements e ON e.map_id = cm.id
                  WHERE cm.url = ?1 AND cm.groups_indexed IS NULL AND {usable}
                  ORDER BY 2, 7, 8, 9, 10
                  LIMIT {row_limit}"
            ),
            vec![url, &query.date],
        )
    } else {
        let (near, far) = if query.reverse {
            ("target_system", "source_system")
        } else {
            ("source_system", "target_system")
        };
        let usable = usable("?3");
        (
            format!(
                "SELECT {COLUMNS}, g.source_system, g.target_system,
                        g.source_version, g.target_version, g.unmapped
                   FROM concept_map_groups g
                   JOIN concept_maps cm ON cm.id = g.map_id
                  WHERE g.{near} = ?1 AND (?2 IS NULL OR g.{far} = ?2) AND {usable}
                 UNION ALL
                 SELECT DISTINCT {COLUMNS}, e.source_system, e.target_system, NULL, NULL, NULL
                   FROM concept_maps cm
                   JOIN concept_map_elements e ON e.map_id = cm.id
                  WHERE cm.groups_indexed IS NULL
                    AND e.{near} = ?1 AND (?2 IS NULL OR e.{far} = ?2) AND {usable}
                  ORDER BY 2, 7, 8, 9, 10
                  LIMIT {row_limit}"
            ),
            vec![&query.system, &query.other_system, &query.date],
        )
    };
    let mut stmt = conn.prepare_cached(&sql).map_err(storage_error)?;
    let mut rows = stmt.query(params.as_slice()).map_err(storage_error)?;
    let mut maps: Vec<StoredMap> = Vec::new();
    let mut read = 0usize;
    while let Some(row) = rows.next().map_err(storage_error)? {
        read += 1;
        ensure_translate_within(read, MAX_TRANSLATE_GROUPS, "ConceptMap groups")?;
        let id: String = row.get(0).map_err(storage_error)?;
        if maps.last().is_none_or(|map| map.id != id) {
            maps.push(StoredMap {
                id,
                url: row.get(1).map_err(storage_error)?,
                version: row.get(2).map_err(storage_error)?,
                source_scope: row.get(3).map_err(storage_error)?,
                target_scope: row.get(4).map_err(storage_error)?,
                authority_rank: row.get(5).map_err(storage_error)?,
                groups: Vec::new(),
            });
        }
        // A named map without groups comes back as one row without a group.
        let source_system: Option<String> = row.get(6).map_err(storage_error)?;
        let target_system: Option<String> = row.get(7).map_err(storage_error)?;
        if let (Some(source_system), Some(target_system)) = (source_system, target_system) {
            let groups = &mut maps.last_mut().expect("pushed above").groups;
            let group = StoredMapGroup {
                source_system,
                target_system,
                source_version: row.get(8).map_err(storage_error)?,
                target_version: row.get(9).map_err(storage_error)?,
                unmapped: row.get(10).map_err(storage_error)?,
            };
            // Groups that differ in a version are groups of their own. The
            // rows are in the order of what tells groups apart, so a repeated
            // one follows the first.
            if groups.last().is_none_or(|known| {
                known.source_system != group.source_system
                    || known.target_system != group.target_system
                    || known.source_version != group.source_version
                    || known.target_version != group.target_version
            }) {
                groups.push(group);
            }
        }
    }
    Ok(maps)
}

/// See [`crate::traits::ConceptMapOperations::translate_elements`].
pub(crate) fn elements(
    conn: &Connection,
    system: &str,
    code: &str,
    reverse: bool,
    map_id: Option<&str>,
) -> Result<Vec<StoredMapElement>, HtsError> {
    // The column names are chosen here; every value is bound.
    let (code_column, system_column) = if reverse {
        ("target_code", "target_system")
    } else {
        ("source_code", "source_system")
    };
    let sql = format!(
        "SELECT id, map_id, source_system, source_code, target_system, target_code,
                equivalence, extra
           FROM concept_map_elements
          WHERE {code_column} = ?1 AND {system_column} = ?2
            AND (?3 IS NULL OR map_id = ?3)
          ORDER BY id
          LIMIT {row_limit}",
        row_limit = MAX_TRANSLATE_ROWS + 1,
    );
    let rows: Vec<StoredMapElement> = conn
        .prepare_cached(&sql)
        .and_then(|mut stmt| {
            stmt.query_map(rusqlite::params![code, system, map_id], |row| {
                Ok(StoredMapElement {
                    seq: row.get(0)?,
                    map_id: row.get(1)?,
                    source_system: row.get(2)?,
                    source_code: row.get(3)?,
                    target_system: row.get(4)?,
                    target_code: row.get(5)?,
                    equivalence: row.get(6)?,
                    extra: row.get(7)?,
                })
            })?
            .collect()
        })
        .map_err(storage_error)?;
    ensure_translate_within(rows.len(), MAX_TRANSLATE_ROWS, "mappings")?;
    Ok(rows)
}
