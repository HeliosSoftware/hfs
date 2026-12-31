//! The `use_refusal` column: which stored resources operations refuse to use.
//!
//! See [`crate::modifiers`] for the rule. The importer writes the column with
//! every CodeSystem, ValueSet and ConceptMap (`write_code_system` and its
//! siblings in [`super`]); [`migrate`] adds it to a database that predates it
//! and assesses the rows already there; [`load`] reads the refused rows into
//! the index the operations consult. Mirrors `backends::sqlite::use_refusal`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio_postgres::Client;
use tokio_postgres::error::SqlState;

use super::error_chain;
use super::schema::HTS_SCHEMA_LOCK;
use crate::error::HtsError;
use crate::modifiers::{Refusal, RefusedIndex, RefusedResource, column_value_of_text};

/// (table, resource type) of the three resource tables.
const TABLES: [(&str, &str); 3] = [
    ("code_systems", "CodeSystem"),
    ("value_sets", "ValueSet"),
    ("concept_maps", "ConceptMap"),
];

/// Rows assessed per statement, so a writer waits for one batch at most.
const ASSESS_BATCH: i64 = 500;

/// How long one attempt of a DDL statement waits for its table lock. While
/// it waits, every other statement on the table queues behind it.
const DDL_LOCK_TIMEOUT: Duration = Duration::from_secs(3);

/// Attempts of a DDL statement before the start fails.
const DDL_ATTEMPTS: u32 = 20;

/// Pause between two attempts, for the statements that queued to run.
const DDL_RETRY_PAUSE: Duration = Duration::from_secs(1);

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

/// Runs one DDL statement on `table` with a bounded wait for its lock.
///
/// Without the bound the statement would queue behind any long statement or
/// open transaction of a running instance, and every other statement on the
/// table would queue behind it for as long. Each attempt gives up after
/// [`DDL_LOCK_TIMEOUT`] and lets the queue drain before the next.
pub(super) async fn run_ddl(client: &Client, table: &str, statement: &str) -> Result<(), HtsError> {
    let batch = format!(
        "BEGIN; SET LOCAL lock_timeout = '{}ms'; {statement}; COMMIT",
        DDL_LOCK_TIMEOUT.as_millis()
    );
    for attempt in 1..=DDL_ATTEMPTS {
        match client.batch_execute(&batch).await {
            Ok(()) => return Ok(()),
            Err(error) => {
                let _ = client.batch_execute("ROLLBACK").await;
                if error.code() != Some(&SqlState::LOCK_NOT_AVAILABLE) {
                    return Err(storage_error(error));
                }
                tracing::warn!(
                    table,
                    attempt,
                    attempts = DDL_ATTEMPTS,
                    "waiting for a lock on the table to change its schema; \
                     another session is using it"
                );
                tokio::time::sleep(DDL_RETRY_PAUSE).await;
            }
        }
    }
    Err(HtsError::StorageError(format!(
        "Could not lock {table} to change its schema ({statement}): another session \
         held the table through {DDL_ATTEMPTS} attempts of {} s each. End the long-running \
         statement or transaction on this database and start the server again; nothing was \
         left half done.",
        DDL_LOCK_TIMEOUT.as_secs()
    )))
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
            run_ddl(
                client,
                table,
                &format!("ALTER TABLE {table} ADD COLUMN IF NOT EXISTS use_refusal TEXT"),
            )
            .await?;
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
                run_ddl(
                    client,
                    table,
                    &format!("CREATE INDEX IF NOT EXISTS {index} ON {definition}"),
                )
                .await?;
            }
        }
        assess(client, table).await?;
    }
    Ok(())
}

/// Gives a verdict to every row of `table` that has a resource and none yet,
/// in id order and [`ASSESS_BATCH`] rows per statement, each statement its
/// own transaction.
///
/// A resource whose text mentions neither `"modifierExtension"` nor
/// `"implicitRules"` is settled without leaving the database. The others are
/// fetched as text and scanned ([`column_value_of_text`]), one at a time.
async fn assess(client: &Client, table: &str) -> Result<(), HtsError> {
    // Every later start ends here, with one probe of the partial index.
    let pending = client
        .query_opt(
            &format!(
                "SELECT 1 FROM {table}
                  WHERE use_refusal IS NULL AND resource_json IS NOT NULL LIMIT 1"
            ),
            &[],
        )
        .await
        .map_err(storage_error)?;
    if pending.is_none() {
        return Ok(());
    }
    // The table has no statistics for the column it just got, and without
    // them the planner sorts every remaining row for each batch. With them
    // it walks `idx_<table>_unassessed` in id order.
    client
        .batch_execute(&format!("ANALYZE {table}"))
        .await
        .map_err(storage_error)?;
    // The text of a resource is only looked at for the rows of the batch:
    // the expression is above the LIMIT, so whatever plan finds the rows,
    // no other row is read out of its TOAST storage.
    let select = format!(
        "SELECT id, position('\"modifierExtension\"' in resource_json::text) > 0
                  OR position('\"implicitRules\"' in resource_json::text) > 0
           FROM (SELECT id, resource_json FROM {table}
                  WHERE use_refusal IS NULL AND resource_json IS NOT NULL AND id > $1
                  ORDER BY id LIMIT {ASSESS_BATCH}) batch
          ORDER BY id"
    );
    let mut last_id = String::new();
    loop {
        let batch = client
            .query(&select, &[&last_id])
            .await
            .map_err(storage_error)?;
        let Some(last) = batch.last() else {
            return Ok(());
        };
        last_id = last.get(0);

        let mut clean: Vec<String> = Vec::new();
        for row in &batch {
            let id: String = row.get(0);
            if !row.get::<_, bool>(1) {
                clean.push(id);
                continue;
            }
            let stored = client
                .query_one(
                    &format!("SELECT resource_json::text FROM {table} WHERE id = $1"),
                    &[&id],
                )
                .await
                .map_err(storage_error)?;
            // Scanned in the row as it arrived: no copy of a resource that
            // can be tens of megabytes.
            let verdict = column_value_of_text(stored.get::<_, &str>(0));
            drop(stored);
            client
                .execute(
                    &format!(
                        "UPDATE {table} SET use_refusal = $1
                          WHERE id = $2 AND use_refusal IS NULL"
                    ),
                    &[&verdict, &id],
                )
                .await
                .map_err(storage_error)?;
        }
        if !clean.is_empty() {
            client
                .execute(
                    &format!(
                        "UPDATE {table} SET use_refusal = ''
                          WHERE id = ANY($1) AND use_refusal IS NULL"
                    ),
                    &[&clean],
                )
                .await
                .map_err(storage_error)?;
        }
    }
}

/// The supplements that have the URL of the code system they supplement
/// ([`crate::modifiers::RefusalKind::SupplementUrl`]), marked by an empty
/// fourth column.
const SUPPLEMENT_URL_ROWS: &str =
    "SELECT 'CodeSystem'::text, url, version, ''::text FROM code_systems
      WHERE content = 'supplement'
        AND (resource_json->>'supplements' = url
             OR starts_with(resource_json->>'supplements', url || '|'))";

/// Reads the refused resources: one statement over the three partial
/// indexes `idx_<table>_use_refusal`, which hold nothing else, and the
/// supplements of `code_systems`.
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
        .chain(std::iter::once(SUPPLEMENT_URL_ROWS.to_string()))
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    for row in client.query(&sql, &[]).await.map_err(storage_error)? {
        let column: String = row.get(3);
        let url: String = row.get(1);
        let version: Option<String> = row.get(2);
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
                resource_type: row.get(0),
                version,
                refusal: Arc::new(refusal),
            },
        );
    }
    Ok(index)
}

/// What the stored ValueSets at `urls` reference, all versions of a URL
/// together, in one statement.
pub(crate) async fn value_set_references(
    client: &Client,
    urls: &[String],
) -> Result<HashMap<String, Vec<String>>, HtsError> {
    let rows = client
        .query(
            "SELECT url, compose_json, (resource_json->'extension')::text
               FROM value_sets WHERE url = ANY($1)",
            &[&urls],
        )
        .await
        .map_err(storage_error)?;
    let mut references: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        let compose: Option<String> = row.get(1);
        let extension: Option<String> = row.get(2);
        let found =
            crate::modifiers::value_set_references(compose.as_deref(), extension.as_deref());
        let known = references.entry(row.get(0)).or_default();
        for reference in found {
            if !known.contains(&reference) {
                known.push(reference);
            }
        }
    }
    Ok(references)
}
