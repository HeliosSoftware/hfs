//! What `$translate` reads beside the element rows: `concept_map_groups`,
//! the `extra` column of `concept_map_elements`, and the migration that
//! brings a database written before they existed up to date. Mirrors
//! `backends::sqlite::translate_store`.
//!
//! The importer writes all of it with every ConceptMap
//! ([`super::write_concept_map_content`]). [`migrate`] adds the table, the
//! columns and the indexes to an older database and indexes the maps already
//! there, from the resource each one was imported from.
//! `concept_maps.groups_indexed` says which maps are done; the reads treat a
//! map that is not (a row written by other means, or by an older server on
//! the same database) as having the groups its element rows show.

use tokio_postgres::Client;

use super::error_chain;
use super::schema::HTS_SCHEMA_LOCK;
use super::use_refusal::run_ddl;
use crate::backends::{MAX_TRANSLATE_GROUPS, MAX_TRANSLATE_ROWS, ensure_translate_within};
use crate::error::HtsError;
use crate::import::bundle_parser::parse_concept_map_value;
use crate::types::{MapGroupQuery, StoredMap, StoredMapElement, StoredMapGroup};

/// Maps indexed per round trip of the migration.
const INDEX_BATCH: i64 = 20;

/// Progress of the upgrade is logged every this many maps.
const LOG_EVERY: usize = 500;

fn storage_error(error: tokio_postgres::Error) -> HtsError {
    HtsError::StorageError(error_chain(&error))
}

/// Adds the table, the columns and the indexes, then indexes every stored
/// map that is not indexed yet.
///
/// Idempotent, and serialized with the schema DDL of other instances by the
/// schema advisory lock. After the first run nothing is locked or changed:
/// each object is looked for before it is created, and the indexing finds
/// nothing through `idx_concept_maps_unindexed`.
pub(crate) async fn migrate(client: &mut Client) -> Result<(), HtsError> {
    client
        .execute("SELECT pg_advisory_lock($1)", &[&HTS_SCHEMA_LOCK])
        .await
        .map_err(storage_error)?;
    let result = migrate_locked(client).await;
    let _ = client
        .execute("SELECT pg_advisory_unlock($1)", &[&HTS_SCHEMA_LOCK])
        .await;
    result
}

async fn relation_exists(client: &Client, name: &str) -> Result<bool, HtsError> {
    Ok(client
        .query_one("SELECT to_regclass($1) IS NOT NULL", &[&name])
        .await
        .map_err(storage_error)?
        .get(0))
}

async fn migrate_locked(client: &mut Client) -> Result<(), HtsError> {
    // A group is told apart by its systems and their versions: one map may
    // hold a group per version of a code system (#4262). A build that keyed
    // the table by the systems alone merged such groups; its table is
    // dropped here and every map indexed again.
    let earlier_form = client
        .query_opt(
            "SELECT 1 FROM pg_constraint
              WHERE conrelid = to_regclass('concept_map_groups') AND contype = 'p'",
            &[],
        )
        .await
        .map_err(storage_error)?
        .is_some();
    if earlier_form {
        run_ddl(client, "concept_maps", "DROP TABLE concept_map_groups").await?;
    }
    if !relation_exists(client, "concept_map_groups").await? {
        run_ddl(
            client,
            "concept_maps",
            "CREATE TABLE IF NOT EXISTS concept_map_groups (
                 map_id         TEXT NOT NULL REFERENCES concept_maps(id) ON DELETE CASCADE,
                 source_system  TEXT NOT NULL,
                 target_system  TEXT NOT NULL,
                 source_version TEXT,
                 target_version TEXT,
                 unmapped       TEXT
             )",
        )
        .await?;
    }
    if !relation_exists(client, "idx_map_groups_key").await? {
        run_ddl(
            client,
            "concept_map_groups",
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_map_groups_key
                 ON concept_map_groups(map_id, source_system, target_system,
                                       COALESCE(source_version, ''), COALESCE(target_version, ''))",
        )
        .await?;
    }
    for (table, column, definition) in [
        ("concept_map_elements", "extra", "TEXT"),
        ("concept_maps", "groups_indexed", "INTEGER"),
    ] {
        let column_exists = client
            .query_opt(
                "SELECT 1 FROM pg_attribute
                  WHERE attrelid = to_regclass($1) AND attname = $2 AND NOT attisdropped",
                &[&table, &column],
            )
            .await
            .map_err(storage_error)?
            .is_some();
        if !column_exists {
            run_ddl(
                client,
                table,
                &format!("ALTER TABLE {table} ADD COLUMN IF NOT EXISTS {column} {definition}"),
            )
            .await?;
        }
    }
    // The two element indexes are what an unnamed `$translate` and a reverse
    // one look codes up with; SQLite has had them from the start.
    for (index, table, definition) in [
        (
            "idx_map_groups_source",
            "concept_map_groups",
            "concept_map_groups(source_system, target_system)",
        ),
        (
            "idx_map_groups_target",
            "concept_map_groups",
            "concept_map_groups(target_system, source_system)",
        ),
        (
            "idx_map_elements_source_code",
            "concept_map_elements",
            "concept_map_elements(source_code, source_system, map_id)",
        ),
        (
            "idx_map_elements_target_code",
            "concept_map_elements",
            "concept_map_elements(target_code, target_system, map_id)",
        ),
        (
            "idx_concept_maps_unindexed",
            "concept_maps",
            "concept_maps(id) WHERE groups_indexed IS NULL",
        ),
        // `value_sets_resolvable` looks code systems up by the value set of
        // all their codes; without this it reads every CodeSystem resource.
        (
            "idx_code_systems_value_set",
            "code_systems",
            "code_systems((resource_json->>'valueSet'))",
        ),
    ] {
        if !relation_exists(client, index).await? {
            run_ddl(
                client,
                table,
                &format!("CREATE INDEX IF NOT EXISTS {index} ON {definition}"),
            )
            .await?;
        }
    }
    if earlier_form {
        client
            .execute("UPDATE concept_maps SET groups_indexed = NULL", &[])
            .await
            .map_err(storage_error)?;
    }
    index_stored_maps(client).await
}

/// Gives every map without `groups_indexed` its groups, in id order, each
/// map in its own transaction.
///
/// A map that has the resource it was imported from is written again from
/// it, which also stores what the older importer left out (`noMap`,
/// comments, value sets, `unmapped`, the scopes). A map without one keeps
/// its element rows and gets the groups they show.
async fn index_stored_maps(client: &mut Client) -> Result<(), HtsError> {
    let pending: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM concept_maps WHERE groups_indexed IS NULL",
            &[],
        )
        .await
        .map_err(storage_error)?
        .get(0);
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
        let batch = client
            .query(
                "SELECT id, resource_json FROM concept_maps
                  WHERE groups_indexed IS NULL ORDER BY id LIMIT $1",
                &[&INDEX_BATCH],
            )
            .await
            .map_err(storage_error)?;
        if batch.is_empty() {
            break;
        }
        for row in &batch {
            let id: String = row.get(0);
            let resource: Option<serde_json::Value> = row.get(1);
            let parsed = resource
                .as_ref()
                .and_then(parse_concept_map_value)
                .filter(|map| !map.groups.is_empty());
            let transaction = client.transaction().await.map_err(storage_error)?;
            match parsed {
                Some(map) => {
                    super::write_concept_map_content(&super::InMigration(&transaction), &id, &map)
                        .await?;
                    transaction
                        .execute(
                            "UPDATE concept_maps SET source_uri = $1, target_uri = $2 WHERE id = $3",
                            &[&map.source_uri, &map.target_uri, &id],
                        )
                        .await
                        .map_err(storage_error)?;
                }
                None => {
                    transaction
                        .execute(
                            "INSERT INTO concept_map_groups (map_id, source_system, target_system)
                             SELECT DISTINCT map_id, source_system, target_system
                               FROM concept_map_elements WHERE map_id = $1
                             ON CONFLICT DO NOTHING",
                            &[&id],
                        )
                        .await
                        .map_err(storage_error)?;
                    transaction
                        .execute(
                            "UPDATE concept_maps SET groups_indexed = 1 WHERE id = $1",
                            &[&id],
                        )
                        .await
                        .map_err(storage_error)?;
                }
            }
            transaction.commit().await.map_err(storage_error)?;
        }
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
pub(crate) async fn value_sets_resolvable(
    client: &Client,
    urls: &[String],
) -> Result<Vec<String>, HtsError> {
    Ok(client
        .query(
            // One index probe per URL and table. Written as `= ANY($1)` the
            // planner reads every CodeSystem resource instead, once the
            // array has a few dozen URLs.
            "SELECT u FROM unnest($1::text[]) AS u
              WHERE (SELECT 1 FROM value_sets v WHERE v.url = u LIMIT 1) IS NOT NULL
                 OR (SELECT 1 FROM code_systems c
                      WHERE (c.resource_json->>'valueSet') = u LIMIT 1) IS NOT NULL",
            &[&urls],
        )
        .await
        .map_err(storage_error)?
        .into_iter()
        .map(|row| row.get(0))
        .collect())
}

/// See [`crate::traits::ConceptMapOperations::translate_maps`].
pub(crate) async fn maps(
    client: &Client,
    query: &MapGroupQuery,
) -> Result<Vec<StoredMap>, HtsError> {
    const COLUMNS: &str =
        "cm.id, cm.url, cm.version, cm.source_uri, cm.target_uri, cm.authority_rank";
    // A map this server must not use (crate::modifiers) is no candidate.
    let usable = |date: &str| {
        format!(
            "(cm.use_refusal IS NULL OR cm.use_refusal = '')
             AND ({date}::text IS NULL OR (cm.resource_json->>'date') <= {date})"
        )
    };
    // The order is bytewise, as SQLite's is, so both backends consult the
    // maps in the same order.
    const ORDER: &str = "ORDER BY m.url COLLATE \"C\", m.source_system COLLATE \"C\" NULLS FIRST,
                                  m.target_system COLLATE \"C\",
                                  m.source_version COLLATE \"C\" NULLS FIRST,
                                  m.target_version COLLATE \"C\" NULLS FIRST";
    let row_limit = MAX_TRANSLATE_GROUPS + 1;
    // Each statement has two halves: the maps whose groups are indexed, and
    // the maps that are not (none, after `migrate`), whose groups are read
    // off their element rows through the partial index. The column names are
    // chosen here; every value is bound.
    let rows = if let Some(url) = &query.url {
        let usable = usable("$2");
        client
            .query(
                &format!(
                    "SELECT * FROM (
                     SELECT {COLUMNS}, g.source_system, g.target_system,
                            g.source_version, g.target_version, g.unmapped
                       FROM concept_maps cm
                       LEFT JOIN concept_map_groups g ON g.map_id = cm.id
                      WHERE cm.url = $1 AND {usable}
                     UNION ALL
                     SELECT DISTINCT {COLUMNS}, e.source_system, e.target_system,
                            NULL::text, NULL::text, NULL::text
                       FROM concept_maps cm
                       JOIN concept_map_elements e ON e.map_id = cm.id
                      WHERE cm.url = $1 AND cm.groups_indexed IS NULL AND {usable}
                     ) m {ORDER} LIMIT {row_limit}"
                ),
                &[url, &query.date],
            )
            .await
    } else {
        let (near, far) = if query.reverse {
            ("target_system", "source_system")
        } else {
            ("source_system", "target_system")
        };
        let usable = usable("$3");
        client
            .query(
                &format!(
                    "SELECT * FROM (
                     SELECT {COLUMNS}, g.source_system, g.target_system,
                            g.source_version, g.target_version, g.unmapped
                       FROM concept_map_groups g
                       JOIN concept_maps cm ON cm.id = g.map_id
                      WHERE g.{near} = $1 AND ($2::text IS NULL OR g.{far} = $2) AND {usable}
                     UNION ALL
                     SELECT DISTINCT {COLUMNS}, e.source_system, e.target_system,
                            NULL::text, NULL::text, NULL::text
                       FROM concept_maps cm
                       JOIN concept_map_elements e ON e.map_id = cm.id
                      WHERE cm.groups_indexed IS NULL
                        AND e.{near} = $1 AND ($2::text IS NULL OR e.{far} = $2) AND {usable}
                     ) m {ORDER} LIMIT {row_limit}"
                ),
                &[&query.system, &query.other_system, &query.date],
            )
            .await
    }
    .map_err(storage_error)?;
    ensure_translate_within(rows.len(), MAX_TRANSLATE_GROUPS, "ConceptMap groups")?;

    let mut maps: Vec<StoredMap> = Vec::new();
    for row in rows {
        let id: String = row.get(0);
        if maps.last().is_none_or(|map| map.id != id) {
            maps.push(StoredMap {
                id,
                url: row.get(1),
                version: row.get(2),
                source_scope: row.get(3),
                target_scope: row.get(4),
                authority_rank: row.get(5),
                groups: Vec::new(),
            });
        }
        // A named map without groups comes back as one row without a group.
        let source_system: Option<String> = row.get(6);
        let target_system: Option<String> = row.get(7);
        if let (Some(source_system), Some(target_system)) = (source_system, target_system) {
            let groups = &mut maps.last_mut().expect("pushed above").groups;
            let group = StoredMapGroup {
                source_system,
                target_system,
                source_version: row.get(8),
                target_version: row.get(9),
                unmapped: row.get(10),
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
pub(crate) async fn elements(
    client: &Client,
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
          WHERE {code_column} = $1 AND {system_column} = $2
            AND ($3::text IS NULL OR map_id = $3)
          ORDER BY id
          LIMIT {row_limit}",
        row_limit = MAX_TRANSLATE_ROWS + 1,
    );
    let rows: Vec<StoredMapElement> = client
        .query(&sql, &[&code, &system, &map_id])
        .await
        .map_err(storage_error)?
        .into_iter()
        .map(|row| StoredMapElement {
            seq: row.get(0),
            map_id: row.get(1),
            source_system: row.get(2),
            source_code: row.get(3),
            target_system: row.get(4),
            target_code: row.get(5),
            equivalence: row.get(6),
            extra: row.get(7),
        })
        .collect();
    ensure_translate_within(rows.len(), MAX_TRANSLATE_ROWS, "mappings")?;
    Ok(rows)
}
