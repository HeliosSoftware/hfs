//! The `use_refusal` column: which stored resources operations refuse to use.
//!
//! See [`crate::modifiers`] for the rule. The importer writes the column with
//! every CodeSystem, ValueSet and ConceptMap ([`crate::import::fhir_bundle`]);
//! [`migrate`] adds it to a database that predates it and assesses the rows
//! already there; [`load`] reads the refused rows into the index the
//! operations consult.

use std::collections::HashMap;
use std::sync::Arc;

use rusqlite::Connection;

use crate::error::HtsError;
use crate::modifiers::{Refusal, RefusedIndex, RefusedResource, column_value_of_text};

/// (table, resource type) of the three resource tables.
const TABLES: [(&str, &str); 3] = [
    ("code_systems", "CodeSystem"),
    ("value_sets", "ValueSet"),
    ("concept_maps", "ConceptMap"),
];

/// Rows assessed per transaction, so a writer waits for one batch at most.
const ASSESS_BATCH: usize = 500;

fn storage_error(error: rusqlite::Error) -> HtsError {
    HtsError::StorageError(error.to_string())
}

/// Adds `use_refusal` and its partial indexes, then assesses every stored
/// resource that has no verdict yet.
///
/// Idempotent. After the first run the assessment finds nothing through
/// `idx_<table>_unassessed` and costs one index probe per table. Must run
/// after the migrations that rebuild `code_systems` / `value_sets` from a
/// fixed column list.
pub(crate) fn migrate(conn: &Connection) -> Result<(), HtsError> {
    for (table, _) in TABLES {
        match conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN use_refusal TEXT")) {
            Ok(()) => {}
            Err(e) if e.to_string().contains("duplicate column name") => {}
            Err(e) => return Err(storage_error(e)),
        }
        conn.execute_batch(&format!(
            "CREATE INDEX IF NOT EXISTS idx_{table}_use_refusal ON {table}(url)
               WHERE use_refusal IS NOT NULL AND use_refusal <> '';
             CREATE INDEX IF NOT EXISTS idx_{table}_unassessed ON {table}(id)
               WHERE use_refusal IS NULL AND resource_json IS NOT NULL;"
        ))
        .map_err(storage_error)?;
    }
    assess(conn)
}

/// Gives a verdict to every row that has a resource and none yet, in id
/// order and [`ASSESS_BATCH`] rows per transaction.
///
/// A resource whose text mentions neither `"modifierExtension"` nor
/// `"implicitRules"` is settled without being read into the process. The
/// others are scanned as text ([`column_value_of_text`]), one at a time.
fn assess(conn: &Connection) -> Result<(), HtsError> {
    for (table, _) in TABLES {
        let mut last_id = String::new();
        loop {
            let batch: Vec<(String, bool)> = conn
                .prepare_cached(&format!(
                    "SELECT id, instr(resource_json, '\"modifierExtension\"') > 0
                              OR instr(resource_json, '\"implicitRules\"') > 0
                       FROM {table}
                      WHERE use_refusal IS NULL AND resource_json IS NOT NULL AND id > ?1
                      ORDER BY id LIMIT {ASSESS_BATCH}"
                ))
                .and_then(|mut stmt| {
                    stmt.query_map([&last_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                        .collect()
                })
                .map_err(storage_error)?;
            let Some((id, _)) = batch.last() else {
                break;
            };
            last_id = id.clone();

            let transaction = conn.unchecked_transaction().map_err(storage_error)?;
            for (id, mentions) in &batch {
                let verdict = if *mentions {
                    // Scanned where SQLite holds it: no copy of a resource
                    // that can be tens of megabytes.
                    transaction
                        .query_row(
                            &format!("SELECT resource_json FROM {table} WHERE id = ?1"),
                            [id],
                            |row| {
                                let text = row.get_ref(0)?.as_str().map_err(|e| {
                                    rusqlite::Error::FromSqlConversionFailure(
                                        0,
                                        rusqlite::types::Type::Text,
                                        Box::new(e),
                                    )
                                })?;
                                Ok(column_value_of_text(text))
                            },
                        )
                        .map_err(storage_error)?
                } else {
                    String::new()
                };
                transaction
                    .prepare_cached(&format!(
                        "UPDATE {table} SET use_refusal = ?1 WHERE id = ?2 AND use_refusal IS NULL"
                    ))
                    .and_then(|mut stmt| stmt.execute(rusqlite::params![verdict, id]))
                    .map_err(storage_error)?;
            }
            transaction.commit().map_err(storage_error)?;
        }
    }
    Ok(())
}

/// The supplements that have the URL of the code system they supplement
/// ([`crate::modifiers::RefusalKind::SupplementUrl`]), marked by an empty
/// fourth column. `content` is tested first, so `resource_json` is read for
/// supplements only.
const SUPPLEMENT_URL_ROWS: &str = "SELECT 'CodeSystem', url, version, '' FROM code_systems
      WHERE content = 'supplement'
        AND (json_extract(resource_json, '$.supplements') = url
             OR substr(json_extract(resource_json, '$.supplements'), 1, length(url) + 1)
                = url || '|')";

/// Reads the refused resources: one statement over the three partial
/// indexes `idx_<table>_use_refusal`, which hold nothing else, and the
/// supplements of `code_systems`.
pub(crate) fn load(conn: &Connection) -> Result<RefusedIndex, HtsError> {
    let mut index = RefusedIndex::default();
    let sql = TABLES
        .iter()
        .map(|(table, resource_type)| {
            format!(
                "SELECT '{resource_type}', url, version, use_refusal FROM {table}
                  WHERE use_refusal IS NOT NULL AND use_refusal <> ''"
            )
        })
        .chain(std::iter::once(SUPPLEMENT_URL_ROWS.to_string()))
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let rows: Vec<(String, String, Option<String>, String)> = conn
        .prepare_cached(&sql)
        .and_then(|mut stmt| {
            stmt.query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect()
        })
        .map_err(storage_error)?;
    for (resource_type, url, version, column) in rows {
        let refusal = if column.is_empty() {
            Refusal::supplement_url(&url, version.as_deref())
        } else if let Some(refusal) = Refusal::from_column(&column) {
            refusal
        } else {
            continue;
        };
        index.add(
            &url,
            RefusedResource {
                resource_type,
                version,
                refusal: Arc::new(refusal),
            },
        );
    }
    Ok(index)
}

/// What the stored ValueSets at `urls` reference, all versions of a URL
/// together, in one statement.
pub(crate) fn value_set_references(
    conn: &Connection,
    urls: &[String],
) -> Result<HashMap<String, Vec<String>>, HtsError> {
    let urls = serde_json::to_string(urls).map_err(|e| HtsError::Internal(e.to_string()))?;
    let rows: Vec<(String, Option<String>, Option<String>)> = conn
        .prepare_cached(
            "SELECT url, compose_json, json_extract(resource_json, '$.extension')
               FROM value_sets
              WHERE url IN (SELECT value FROM json_each(?1))",
        )
        .and_then(|mut stmt| {
            stmt.query_map([&urls], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect()
        })
        .map_err(storage_error)?;
    let mut references: HashMap<String, Vec<String>> = HashMap::new();
    for (url, compose, extension) in rows {
        let found =
            crate::modifiers::value_set_references(compose.as_deref(), extension.as_deref());
        let known = references.entry(url).or_default();
        for reference in found {
            if !known.contains(&reference) {
                known.push(reference);
            }
        }
    }
    Ok(references)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::sqlite::schema;
    use serde_json::json;

    const UNKNOWN: &str = "http://example.org/StructureDefinition/unknown-modifier";

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        schema::apply(&conn).unwrap();
        // `concept_maps.resource_json` comes from this migration.
        schema::migrate_search_columns(&conn).unwrap();
        conn
    }

    fn insert(conn: &Connection, table: &str, id: &str, url: &str, resource: &serde_json::Value) {
        let created = if table == "concept_maps" {
            "created_at"
        } else {
            "created_at, updated_at"
        };
        let values = if table == "concept_maps" {
            "''"
        } else {
            "'', ''"
        };
        conn.execute(
            &format!(
                "INSERT INTO {table} (id, url, version, resource_json, {created})
                 VALUES (?1, ?2, ?3, ?4, {values})"
            ),
            rusqlite::params![
                id,
                url,
                resource.get("version").and_then(|v| v.as_str()),
                resource.to_string()
            ],
        )
        .unwrap();
    }

    fn verdict(conn: &Connection, table: &str, id: &str) -> Option<String> {
        conn.query_row(
            &format!("SELECT use_refusal FROM {table} WHERE id = ?1"),
            [id],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn migration_assesses_the_rows_already_stored() {
        let conn = conn();
        insert(
            &conn,
            "code_systems",
            "plain",
            "http://example.org/plain",
            &json!({"resourceType": "CodeSystem", "url": "http://example.org/plain"}),
        );
        insert(
            &conn,
            "code_systems",
            "mentions",
            "http://example.org/mentions",
            &json!({"resourceType": "CodeSystem", "description": "about \"modifierExtension\""}),
        );
        insert(
            &conn,
            "code_systems",
            "refused",
            "http://example.org/refused",
            &json!({"resourceType": "CodeSystem", "version": "1",
                    "concept": [{"code": "a", "modifierExtension": [{"url": UNKNOWN}]}]}),
        );
        insert(
            &conn,
            "concept_maps",
            "rules",
            "http://example.org/rules",
            &json!({"resourceType": "ConceptMap", "implicitRules": "http://example.org/r"}),
        );
        conn.execute(
            "INSERT INTO code_systems (id, url, created_at, updated_at)
             VALUES ('native', 'http://example.org/native', '', '')",
            [],
        )
        .unwrap();

        migrate(&conn).unwrap();
        migrate(&conn).unwrap();

        assert_eq!(verdict(&conn, "code_systems", "plain").as_deref(), Some(""));
        assert_eq!(
            verdict(&conn, "code_systems", "mentions").as_deref(),
            Some("")
        );
        assert_eq!(verdict(&conn, "code_systems", "native"), None);
        let refused = verdict(&conn, "code_systems", "refused").unwrap();
        assert_eq!(
            Refusal::from_column(&refused).unwrap().path,
            "CodeSystem.concept[0]"
        );
        let rules = verdict(&conn, "concept_maps", "rules").unwrap();
        assert_eq!(
            Refusal::from_column(&rules).unwrap().path,
            "ConceptMap.implicitRules"
        );
    }

    #[test]
    fn migration_adds_the_column_to_a_database_without_it() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE code_systems (id TEXT PRIMARY KEY, url TEXT NOT NULL,
               version TEXT, resource_json TEXT);
             CREATE TABLE value_sets (id TEXT PRIMARY KEY, url TEXT NOT NULL,
               version TEXT, compose_json TEXT, resource_json TEXT);
             CREATE TABLE concept_maps (id TEXT PRIMARY KEY, url TEXT NOT NULL,
               version TEXT, resource_json TEXT);
             INSERT INTO value_sets (id, url, resource_json) VALUES
               ('vs', 'http://example.org/vs',
                '{\"resourceType\":\"ValueSet\",\"modifierExtension\":[{\"url\":\"u\"}]}');",
        )
        .unwrap();
        migrate(&conn).unwrap();
        let refused = verdict(&conn, "value_sets", "vs").unwrap();
        assert_eq!(Refusal::from_column(&refused).unwrap().path, "ValueSet");
    }

    #[test]
    fn migration_assesses_more_rows_than_one_batch() {
        let conn = conn();
        for n in 0..(2 * ASSESS_BATCH + 7) {
            let flagged = n % 400 == 3;
            let mut resource = json!({"resourceType": "ValueSet"});
            if flagged {
                resource["implicitRules"] = json!("http://example.org/r");
            }
            insert(
                &conn,
                "value_sets",
                &format!("vs{n:05}"),
                &format!("http://example.org/vs/{n}"),
                &resource,
            );
        }
        migrate(&conn).unwrap();
        let (unassessed, refused): (i64, i64) = conn
            .query_row(
                "SELECT sum(use_refusal IS NULL), sum(use_refusal <> '') FROM value_sets",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((unassessed, refused), (0, 3));
    }

    #[test]
    fn load_reads_the_refused_rows_and_references_come_from_compose_and_extension() {
        let conn = conn();
        insert(
            &conn,
            "code_systems",
            "cs",
            "http://example.org/cs",
            &json!({"resourceType": "CodeSystem", "version": "1",
                    "modifierExtension": [{"url": UNKNOWN}]}),
        );
        migrate(&conn).unwrap();
        let vs = |id: &str, version: &str, resource: serde_json::Value| {
            conn.execute(
                "INSERT INTO value_sets (id, url, version, compose_json, resource_json,
                                         use_refusal, created_at, updated_at)
                 VALUES (?1, 'http://example.org/vs', ?2, ?3, ?4, '', '', '')",
                rusqlite::params![
                    id,
                    version,
                    resource.get("compose").map(|c| c.to_string()),
                    resource.to_string()
                ],
            )
            .unwrap();
        };
        vs(
            "v1",
            "1",
            json!({"compose": {"include": [{"system": "http://example.org/cs"}]}}),
        );
        vs(
            "v2",
            "2",
            json!({"extension": [{"url": "http://hl7.org/fhir/StructureDefinition/valueset-supplement",
                                  "valueCanonical": "http://example.org/supplement"}],
                   "compose": {"include": [{"valueSet": ["http://example.org/inner|1"]}]}}),
        );

        let index = load(&conn).unwrap();
        let named = crate::modifiers::request_refusal(
            &[json!({"name": "system", "valueUri": "http://example.org/cs"})],
            &index,
        );
        assert_eq!(named.map(|r| r.path).as_deref(), Some("CodeSystem"));

        let urls = [
            "http://example.org/vs".to_string(),
            "http://example.org/absent".to_string(),
        ];
        let mut references = value_set_references(&conn, &urls).unwrap();
        let mut found = references.remove("http://example.org/vs").unwrap();
        found.sort();
        assert_eq!(
            found,
            [
                "http://example.org/cs",
                "http://example.org/inner|1",
                "http://example.org/supplement",
            ]
        );
        assert!(references.is_empty());
    }

    #[test]
    fn load_finds_nothing_in_a_store_without_refused_resources() {
        let conn = conn();
        migrate(&conn).unwrap();
        assert!(load(&conn).unwrap().is_empty());
    }
}
