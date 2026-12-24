//! The `use_refusal` column: which stored resources operations refuse to use.
//!
//! See [`crate::modifiers`] for the rule. The importer writes the column with
//! every CodeSystem, ValueSet and ConceptMap (`write_code_system` and its
//! siblings in [`super`]); [`migrate`] adds it to a database that predates it
//! and assesses the rows already there; [`load`] reads the refused rows into
//! the index the operations consult. Mirrors `backends::sqlite::use_refusal`.

use std::sync::Arc;

use tokio_postgres::Client;

use super::error_chain;
use super::schema::HTS_SCHEMA_LOCK;
use crate::error::HtsError;
use crate::modifiers::{Refusal, RefusedIndex, RefusedResource, column_value, value_set_taint};

/// (table, resource type) of the three resource tables.
const TABLES: [(&str, &str); 3] = [
    ("code_systems", "CodeSystem"),
    ("value_sets", "ValueSet"),
    ("concept_maps", "ConceptMap"),
];

fn storage_error(error: tokio_postgres::Error) -> HtsError {
    HtsError::StorageError(error_chain(&error))
}

/// Adds `use_refusal` and its partial indexes, then assesses every stored
/// resource that has no verdict yet.
///
/// Idempotent, and serialized with the schema DDL of other instances by the
/// schema advisory lock. After the first run the assessment finds nothing
/// through `idx_<table>_unassessed`.
pub(crate) async fn migrate(client: &Client) -> Result<(), HtsError> {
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

async fn migrate_locked(client: &Client) -> Result<(), HtsError> {
    for (table, _) in TABLES {
        // `ALTER TABLE … ADD COLUMN IF NOT EXISTS` and `CREATE INDEX IF NOT
        // EXISTS` lock the table even when there is nothing to add, which
        // would stall every request of the servers already running on this
        // database each time another one starts. Look first.
        let column_exists = client
            .query_opt(
                "SELECT 1 FROM pg_attribute
                  WHERE attrelid = to_regclass($1) AND attname = 'use_refusal'
                    AND NOT attisdropped",
                &[&table],
            )
            .await
            .map_err(storage_error)?
            .is_some();
        if !column_exists {
            client
                .batch_execute(&format!("ALTER TABLE {table} ADD COLUMN use_refusal TEXT"))
                .await
                .map_err(storage_error)?;
        }
        for (index, definition) in [
            (
                format!("idx_{table}_use_refusal"),
                format!("{table}(url) WHERE use_refusal IS NOT NULL AND use_refusal <> ''"),
            ),
            (
                format!("idx_{table}_unassessed"),
                format!("{table}(id) WHERE use_refusal IS NULL AND resource_json IS NOT NULL"),
            ),
        ] {
            let index_exists = client
                .query_one("SELECT to_regclass($1) IS NOT NULL", &[&index])
                .await
                .map_err(storage_error)?
                .get::<_, bool>(0);
            if !index_exists {
                client
                    .batch_execute(&format!(
                        "CREATE INDEX IF NOT EXISTS {index} ON {definition}"
                    ))
                    .await
                    .map_err(storage_error)?;
            }
        }

        // Nearly every resource mentions neither word; settle those without
        // fetching them.
        client
            .execute(
                &format!(
                    "UPDATE {table} SET use_refusal = ''
                      WHERE use_refusal IS NULL AND resource_json IS NOT NULL
                        AND position('\"modifierExtension\"' in resource_json::text) = 0
                        AND position('\"implicitRules\"' in resource_json::text) = 0"
                ),
                &[],
            )
            .await
            .map_err(storage_error)?;

        let ids = client
            .query(
                &format!(
                    "SELECT id FROM {table}
                      WHERE use_refusal IS NULL AND resource_json IS NOT NULL"
                ),
                &[],
            )
            .await
            .map_err(storage_error)?;
        for row in ids {
            let id: String = row.get(0);
            let resource: serde_json::Value = client
                .query_one(
                    &format!("SELECT resource_json FROM {table} WHERE id = $1"),
                    &[&id],
                )
                .await
                .map_err(storage_error)?
                .get(0);
            client
                .execute(
                    &format!("UPDATE {table} SET use_refusal = $1 WHERE id = $2"),
                    &[&column_value(&resource), &id],
                )
                .await
                .map_err(storage_error)?;
        }
    }
    Ok(())
}

/// Reads the refused resources, and the stored ValueSets that depend on them.
///
/// One statement when nothing is refused. Otherwise one more per refused or
/// dependent canonical URL, to find the ValueSets whose `compose` names it.
pub(crate) async fn load(client: &Client) -> Result<RefusedIndex, HtsError> {
    let mut index = RefusedIndex::default();
    let sql = TABLES
        .iter()
        .map(|(table, resource_type)| {
            format!(
                "SELECT '{resource_type}'::text, url, version, use_refusal FROM {table}
                  WHERE use_refusal IS NOT NULL AND use_refusal <> ''"
            )
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    for row in client.query(&sql, &[]).await.map_err(storage_error)? {
        let column: String = row.get(3);
        let Some(refusal) = Refusal::from_column(&column) else {
            continue;
        };
        let url: String = row.get(1);
        index.add(
            &url,
            RefusedResource {
                resource_type: row.get(0),
                version: row.get(2),
                refusal: Arc::new(refusal),
            },
        );
    }

    let mut pending = index.pending_references();
    while let Some((url, refusal)) = pending.pop() {
        let dependents = client
            .query(
                "SELECT url, version, compose_json FROM value_sets
                  WHERE compose_json IS NOT NULL AND position($1 in compose_json) > 0",
                &[&url],
            )
            .await
            .map_err(storage_error)?;
        for row in dependents {
            let dependent: String = row.get(0);
            let compose_json: String = row.get(2);
            if value_set_taint(&compose_json, &url)
                && index.add_tainted_value_set(&dependent, row.get(1), refusal.clone())
            {
                pending.push((dependent, refusal.clone()));
            }
        }
    }
    Ok(index)
}
