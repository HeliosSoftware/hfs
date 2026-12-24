//! The `use_refusal` column: which stored resources operations refuse to use.
//!
//! See [`crate::modifiers`] for the rule. The importer writes the column with
//! every CodeSystem, ValueSet and ConceptMap ([`crate::import::fhir_bundle`]);
//! [`migrate`] adds it to a database that predates it and assesses the rows
//! already there; [`load`] reads the refused rows into the index the
//! operations consult.

use std::sync::Arc;

use rusqlite::Connection;

use crate::error::HtsError;
use crate::modifiers::{Refusal, RefusedIndex, RefusedResource, column_value, value_set_taint};

/// (table, resource type) of the three resource tables.
const TABLES: [(&str, &str); 3] = [
    ("code_systems", "CodeSystem"),
    ("value_sets", "ValueSet"),
    ("concept_maps", "ConceptMap"),
];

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

/// Gives a verdict to every row that has a resource and none yet.
fn assess(conn: &Connection) -> Result<(), HtsError> {
    for (table, _) in TABLES {
        // Nearly every resource mentions neither word; settle those without
        // parsing them.
        conn.execute(
            &format!(
                "UPDATE {table} SET use_refusal = ''
                  WHERE use_refusal IS NULL AND resource_json IS NOT NULL
                    AND instr(resource_json, '\"modifierExtension\"') = 0
                    AND instr(resource_json, '\"implicitRules\"') = 0"
            ),
            [],
        )
        .map_err(storage_error)?;

        let ids: Vec<String> = conn
            .prepare(&format!(
                "SELECT id FROM {table}
                  WHERE use_refusal IS NULL AND resource_json IS NOT NULL"
            ))
            .and_then(|mut stmt| stmt.query_map([], |row| row.get(0))?.collect())
            .map_err(storage_error)?;
        for id in ids {
            let json: String = conn
                .query_row(
                    &format!("SELECT resource_json FROM {table} WHERE id = ?1"),
                    [&id],
                    |row| row.get(0),
                )
                .map_err(storage_error)?;
            // A row whose JSON does not parse is not usable as a resource
            // anyway; record it as assessed.
            let verdict = serde_json::from_str::<serde_json::Value>(&json)
                .map(|resource| column_value(&resource))
                .unwrap_or_default();
            conn.execute(
                &format!("UPDATE {table} SET use_refusal = ?1 WHERE id = ?2"),
                rusqlite::params![verdict, id],
            )
            .map_err(storage_error)?;
        }
    }
    Ok(())
}

/// Reads the refused resources, and the stored ValueSets that depend on them.
///
/// One statement when nothing is refused. Otherwise one more per refused or
/// dependent canonical URL, to find the ValueSets whose `compose` names it.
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
        let Some(refusal) = Refusal::from_column(&column) else {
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

    let mut pending = index.pending_references();
    while let Some((url, refusal)) = pending.pop() {
        let dependents: Vec<(String, Option<String>, String)> = conn
            .prepare_cached(
                "SELECT url, version, compose_json FROM value_sets
                  WHERE compose_json IS NOT NULL AND instr(compose_json, ?1) > 0",
            )
            .and_then(|mut stmt| {
                stmt.query_map([&url], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                    .collect()
            })
            .map_err(storage_error)?;
        for (dependent, version, compose_json) in dependents {
            if value_set_taint(&compose_json, &url)
                && index.add_tainted_value_set(&dependent, version, refusal.clone())
            {
                pending.push((dependent, refusal.clone()));
            }
        }
    }
    Ok(index)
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
    fn load_follows_value_sets_that_name_a_refused_resource() {
        let conn = conn();
        insert(
            &conn,
            "code_systems",
            "cs",
            "http://example.org/cs",
            &json!({"resourceType": "CodeSystem", "version": "1",
                    "modifierExtension": [{"url": UNKNOWN}]}),
        );
        insert(
            &conn,
            "code_systems",
            "csx",
            "http://example.org/cs-other",
            &json!({"resourceType": "CodeSystem"}),
        );
        migrate(&conn).unwrap();
        let vs = |id: &str, compose: serde_json::Value| {
            conn.execute(
                "INSERT INTO value_sets (id, url, compose_json, use_refusal, created_at, updated_at)
                 VALUES (?1, ?2, ?3, '', '', '')",
                rusqlite::params![id, format!("http://example.org/vs/{id}"), compose.to_string()],
            )
            .unwrap();
        };
        vs(
            "direct",
            json!({"include": [{"system": "http://example.org/cs"}]}),
        );
        vs(
            "indirect",
            json!({"include": [{"valueSet": ["http://example.org/vs/direct|1"]}]}),
        );
        vs(
            "other",
            json!({"include": [{"system": "http://example.org/cs-other"}]}),
        );

        let index = load(&conn).unwrap();
        let named = |url: &str| {
            crate::modifiers::request_refusal(&[json!({"name": "url", "valueUri": url})], &index)
                .map(|refusal| refusal.path)
        };
        for url in [
            "http://example.org/cs",
            "http://example.org/vs/direct",
            "http://example.org/vs/indirect",
        ] {
            assert_eq!(named(url).as_deref(), Some("CodeSystem"), "{url}");
        }
        assert_eq!(named("http://example.org/vs/other"), None);
        assert_eq!(named("http://example.org/cs-other"), None);
    }

    #[test]
    fn load_finds_nothing_in_a_store_without_refused_resources() {
        let conn = conn();
        migrate(&conn).unwrap();
        assert!(load(&conn).unwrap().is_empty());
    }
}
