//! PostgreSQL storage of the closure tables `$closure` maintains.
//!
//! The request is read and its limits are kept by
//! [`crate::backends::closure`]; this module is the SQL, the counterpart of
//! `backends/sqlite/closure_table.rs`. The ancestors of the request's
//! concepts are loaded before the transaction starts; the transaction takes a
//! lock on the table's name, so that calls on one table run one after the
//! other on every server sharing the database, and then checks that the table
//! is still the one the ancestors were loaded for.

#![cfg(feature = "postgres")]

use std::collections::{HashMap, HashSet};

use tokio_postgres::{GenericClient, Transaction};

use crate::backends::closure::{
    self, AncestorBudget, ClosureCall, ConceptAncestors, EntryGroups, MAX_CLOSURE_TABLES,
    MAX_CLOSURE_TARGETS, TableState, TxHierarchies,
};
use crate::error::HtsError;
use crate::types::{ClosureRequest, ClosureResponse};

use super::error_chain;

fn db(e: tokio_postgres::Error) -> HtsError {
    HtsError::StorageError(format!("DB error: {}", error_chain(&e)))
}

/// Answers one `$closure` request.
pub(super) async fn closure(
    client: &mut tokio_postgres::Client,
    req: &ClosureRequest,
) -> Result<ClosureResponse, HtsError> {
    match ClosureCall::of(req)? {
        ClosureCall::Dispose => {
            let tx = locked(client, &req.name).await?;
            drop_table(&tx, &req.name).await?;
            tx.commit().await.map_err(db)?;
            Ok(ClosureResponse::new(&req.name, 0, Vec::new()))
        }
        ClosureCall::Resync(raw) => {
            let tx = locked(client, &req.name).await?;
            resync(&tx, req, &raw).await
        }
        ClosureCall::Initialise => {
            let resources = closure::stored_resources(&req.tx_resources)?;
            let kept = TxHierarchies::from_resources(&req.tx_resources);
            let concepts = load_ancestors(&*client, req, &kept).await?;
            let tx = locked(client, &req.name).await?;
            let table = create_table(&tx, &req.name, &resources).await?;
            let answer = add(&tx, &req.name, table, &concepts).await?;
            tx.commit().await.map_err(db)?;
            Ok(answer)
        }
        ClosureCall::Add => {
            let read = find_table(&*client, &req.name)
                .await?
                .ok_or_else(|| closure::unknown_table(&req.name))?;
            let kept = TxHierarchies::from_stored(&table_resources(&*client, read.id).await?);
            let concepts = load_ancestors(&*client, req, &kept).await?;
            let tx = locked(client, &req.name).await?;
            let table = find_table(&tx, &req.name)
                .await?
                .ok_or_else(|| closure::unknown_table(&req.name))?;
            if table.id != read.id {
                return Err(closure::table_replaced(&req.name));
            }
            let answer = add(&tx, &req.name, table, &concepts).await?;
            tx.commit().await.map_err(db)?;
            Ok(answer)
        }
    }
}

/// Starts a transaction that holds the lock of closure table `name` until it
/// ends. A transaction dropped without a commit is rolled back.
///
/// The transaction also takes its row locks on the closure relations up
/// front, in the order the schema creates them. A server that starts on the
/// same database applies the schema in one transaction, and each
/// `CREATE INDEX IF NOT EXISTS` in it locks its table against writes: taken
/// one statement at a time, in another order, the two would deadlock.
async fn locked<'a>(
    client: &'a mut tokio_postgres::Client,
    name: &str,
) -> Result<Transaction<'a>, HtsError> {
    let tx = client.transaction().await.map_err(db)?;
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
        &[&format!("hts-closure-table:{name}")],
    )
    .await
    .map_err(db)?;
    tx.batch_execute(
        "LOCK TABLE closure_tables, closure_table_resources, closure_table_concepts,
                    closure_table_ancestors, closure_table_entries
         IN ROW EXCLUSIVE MODE",
    )
    .await
    .map_err(db)?;
    Ok(tx)
}

async fn find_table<C: GenericClient>(
    client: &C,
    name: &str,
) -> Result<Option<TableState>, HtsError> {
    let row = client
        .query_opt(
            "SELECT id, version, concept_count, ancestor_count, entry_count
             FROM closure_tables WHERE name = $1",
            &[&name],
        )
        .await
        .map_err(db)?;
    Ok(row.map(|row| TableState {
        id: row.get(0),
        version: row.get::<_, i64>(1) as u64,
        concepts: row.get::<_, i64>(2) as usize,
        ancestors: row.get::<_, i64>(3) as usize,
        entries: row.get::<_, i64>(4) as usize,
    }))
}

async fn table_resources<C: GenericClient>(
    client: &C,
    table_id: i64,
) -> Result<Vec<String>, HtsError> {
    let rows = client
        .query(
            "SELECT resource_json FROM closure_table_resources WHERE table_id = $1 ORDER BY seq",
            &[&table_id],
        )
        .await
        .map_err(db)?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// Deletes the table named `name` with everything it holds, if there is one.
async fn drop_table(tx: &Transaction<'_>, name: &str) -> Result<(), HtsError> {
    let Some(table) = find_table(tx, name).await? else {
        return Ok(());
    };
    for sql in [
        "DELETE FROM closure_table_entries WHERE table_id = $1",
        "DELETE FROM closure_table_ancestors WHERE table_id = $1",
        "DELETE FROM closure_table_concepts WHERE table_id = $1",
        "DELETE FROM closure_table_resources WHERE table_id = $1",
        "DELETE FROM closure_tables WHERE id = $1",
    ] {
        tx.execute(sql, &[&table.id]).await.map_err(db)?;
    }
    Ok(())
}

/// Creates the empty table `name`, in place of one of that name, keeping
/// `resources` with it.
async fn create_table(
    tx: &Transaction<'_>,
    name: &str,
    resources: &[String],
) -> Result<TableState, HtsError> {
    drop_table(tx, name).await?;
    // The table's own lock orders calls on one name only. Counting and
    // inserting under one more lock, the same for every name, keeps
    // initialisations of different names from each finding room for the last
    // table. It is taken after the name's lock by every caller, and is
    // released with the transaction.
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtextextended('hts-closure-table-count', 0))",
        &[],
    )
    .await
    .map_err(db)?;
    let tables: i64 = tx
        .query_one("SELECT COUNT(*) FROM closure_tables", &[])
        .await
        .map_err(db)?
        .get(0);
    if tables as usize >= MAX_CLOSURE_TABLES {
        return Err(closure::too_many_tables());
    }
    let id: i64 = tx
        .query_one(
            "INSERT INTO closure_tables (name) VALUES ($1) RETURNING id",
            &[&name],
        )
        .await
        .map_err(db)?
        .get(0);
    for (seq, resource) in resources.iter().enumerate() {
        tx.execute(
            "INSERT INTO closure_table_resources (table_id, seq, resource_json)
             VALUES ($1, $2, $3)",
            &[&id, &(seq as i64), resource],
        )
        .await
        .map_err(db)?;
    }
    Ok(TableState {
        id,
        version: 0,
        concepts: 0,
        ancestors: 0,
        entries: 0,
    })
}

/// The distinct concepts of `req`, each with its ancestors: from the code
/// system kept with the table when there is one for its URL, from the stored
/// hierarchy otherwise. A concept of a code system the server does not have
/// has none.
async fn load_ancestors<C: GenericClient>(
    client: &C,
    req: &ClosureRequest,
    kept: &TxHierarchies,
) -> Result<Vec<ConceptAncestors>, HtsError> {
    let mut system_ids: HashMap<&str, Option<String>> = HashMap::new();
    let mut budget = AncestorBudget::default();
    let mut concepts = Vec::new();
    // Whether each code system is not case sensitive, read once per request
    // and only for a code that has letters and no ancestors.
    let mut case_insensitive: HashMap<String, bool> = HashMap::new();
    for (system, code) in closure::distinct_concepts(&req.concept) {
        let mut code = code.to_string();
        let ancestors = match kept.ancestors(system, &code) {
            Some(ancestors) => ancestors,
            None => {
                let system_id = match system_ids.get(system) {
                    Some(id) => id.clone(),
                    None => {
                        let id = stored_system_id(client, system).await?;
                        system_ids.insert(system, id.clone());
                        id
                    }
                };
                match system_id {
                    Some(system_id) => {
                        let mut ancestors = stored_ancestors(client, &system_id, &code).await?;
                        // A code without ancestors may be one the code system
                        // writes in another case, when it is not case
                        // sensitive: the table then holds the code as the
                        // code system writes it, which is what the ancestors
                        // of other concepts name (#4130).
                        if ancestors.is_empty()
                            && crate::backends::code_case::can_differ_by_case(&code)
                        {
                            let insensitive = match case_insensitive.get(&system_id) {
                                Some(known) => *known,
                                None => {
                                    let read = super::code_case::is_case_insensitive(
                                        client, None, &system_id,
                                    )
                                    .await;
                                    case_insensitive.insert(system_id.clone(), read);
                                    read
                                }
                            };
                            if let Some(stored) = super::code_case::spelling_of(
                                client,
                                &system_id,
                                &code,
                                insensitive,
                            )
                            .await?
                                && stored != code
                            {
                                ancestors = stored_ancestors(client, &system_id, &stored).await?;
                                code = stored;
                            }
                        }
                        ancestors
                    }
                    None => Vec::new(),
                }
            }
        };
        budget.charge(ancestors.len())?;
        concepts.push(ConceptAncestors {
            system: system.to_string(),
            code,
            ancestors,
        });
    }
    Ok(concepts)
}

/// The internal id of the code system with this URL, the latest version by
/// precedence when several are stored.
async fn stored_system_id<C: GenericClient>(
    client: &C,
    system_url: &str,
) -> Result<Option<String>, HtsError> {
    let sql = format!(
        "SELECT id FROM code_systems WHERE url = $1 ORDER BY {} LIMIT 1",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    let row = client.query_opt(&sql, &[&system_url]).await.map_err(db)?;
    Ok(row.map(|row| row.get(0)))
}

/// The (possibly transitive) ancestors of `code` in the given code system,
/// without `code` itself. `UNION` stops the walk at a cycle and yields each
/// ancestor once.
async fn stored_ancestors<C: GenericClient>(
    client: &C,
    system_id: &str,
    code: &str,
) -> Result<Vec<String>, HtsError> {
    let rows = client
        .query(
            "WITH RECURSIVE ancestors(code) AS (
                SELECT parent_code
                FROM concept_hierarchy
                WHERE system_id = $1 AND child_code = $2
                UNION
                SELECT ch.parent_code
                FROM concept_hierarchy ch
                INNER JOIN ancestors a ON ch.child_code = a.code
                WHERE ch.system_id = $1
            )
            SELECT code FROM ancestors",
            &[&system_id, &code],
        )
        .await
        .map_err(db)?;
    Ok(rows
        .iter()
        .map(|row| row.get::<_, String>(0))
        .filter(|ancestor| ancestor != code)
        .collect())
}

/// The entries a new version brings: every (concept, ancestor) pair of the
/// table in which both are concepts of the table and one of them was added by
/// that version. The first statement finds the pairs whose narrower concept
/// is new, the second those whose broader concept is; a pair of two new
/// concepts is found by both and kept once.
const NEW_ENTRIES_SQL: [&str; 2] = [
    "INSERT INTO closure_table_entries (table_id, system_url, source_code, target_code, version)
     SELECT a.table_id, a.system_url, a.code, a.ancestor, $2
     FROM closure_table_concepts s
     JOIN closure_table_ancestors a
       ON a.table_id = s.table_id AND a.system_url = s.system_url AND a.code = s.code
     JOIN closure_table_concepts t
       ON t.table_id = a.table_id AND t.system_url = a.system_url AND t.code = a.ancestor
     WHERE s.table_id = $1 AND s.version = $2
     ON CONFLICT DO NOTHING",
    "INSERT INTO closure_table_entries (table_id, system_url, source_code, target_code, version)
     SELECT a.table_id, a.system_url, a.code, a.ancestor, $2
     FROM closure_table_concepts t
     JOIN closure_table_ancestors a
       ON a.table_id = t.table_id AND a.system_url = t.system_url AND a.ancestor = t.code
     JOIN closure_table_concepts s
       ON s.table_id = a.table_id AND s.system_url = a.system_url AND s.code = a.code
     WHERE t.table_id = $1 AND t.version = $2
     ON CONFLICT DO NOTHING",
];

/// Adds `concepts` to `table` and answers with the entries they make. Runs
/// inside the caller's transaction, which is rolled back when this fails.
async fn add(
    tx: &Transaction<'_>,
    name: &str,
    table: TableState,
    concepts: &[ConceptAncestors],
) -> Result<ClosureResponse, HtsError> {
    let version = (table.version + 1) as i64;

    // The concepts of each code system go in as one statement, which answers
    // with the ones that were not in the table yet.
    let mut by_system: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut system_index: HashMap<&str, usize> = HashMap::new();
    for concept in concepts {
        let index = *system_index
            .entry(concept.system.as_str())
            .or_insert_with(|| {
                by_system.push((concept.system.as_str(), Vec::new()));
                by_system.len() - 1
            });
        by_system[index].1.push(concept.code.as_str());
    }
    let mut new: HashSet<(&str, String)> = HashSet::new();
    for (system, codes) in &by_system {
        let rows = tx
            .query(
                "INSERT INTO closure_table_concepts (table_id, system_url, code, version)
                 SELECT $1, $2, code, $4 FROM unnest($3::text[]) AS code
                 ON CONFLICT DO NOTHING
                 RETURNING code",
                &[&table.id, system, codes, &version],
            )
            .await
            .map_err(db)?;
        new.extend(rows.iter().map(|row| (*system, row.get::<_, String>(0))));
    }
    if new.is_empty() {
        // Nothing changes, and the version does not move.
        return Ok(ClosureResponse::new(name, table.version, Vec::new()));
    }

    let mut new_ancestors = 0usize;
    for concept in concepts {
        if concept.ancestors.is_empty()
            || !new.contains(&(concept.system.as_str(), concept.code.clone()))
        {
            continue;
        }
        new_ancestors += tx
            .execute(
                "INSERT INTO closure_table_ancestors (table_id, system_url, code, ancestor)
                 SELECT $1, $2, $3, ancestor FROM unnest($4::text[]) AS ancestor
                 ON CONFLICT DO NOTHING",
                &[
                    &table.id,
                    &concept.system,
                    &concept.code,
                    &concept.ancestors,
                ],
            )
            .await
            .map_err(db)? as usize;
    }

    let mut new_entries = 0usize;
    for sql in NEW_ENTRIES_SQL {
        new_entries += tx.execute(sql, &[&table.id, &version]).await.map_err(db)? as usize;
    }
    let grown = table.after_add(name, new.len(), new_ancestors, new_entries)?;
    tx.execute(
        "UPDATE closure_tables
         SET version = $2, concept_count = $3, ancestor_count = $4, entry_count = $5,
             updated_at = now()
         WHERE id = $1",
        &[
            &grown.id,
            &(grown.version as i64),
            &(grown.concepts as i64),
            &(grown.ancestors as i64),
            &(grown.entries as i64),
        ],
    )
    .await
    .map_err(db)?;

    let rows = tx
        .query(
            "SELECT system_url, source_code, target_code FROM closure_table_entries
             WHERE table_id = $1 AND version = $2",
            &[&grown.id, &version],
        )
        .await
        .map_err(db)?;
    Ok(ClosureResponse::new(name, grown.version, groups(&rows)?))
}

/// Every entry added after the version the client names.
async fn resync(
    tx: &Transaction<'_>,
    req: &ClosureRequest,
    raw: &str,
) -> Result<ClosureResponse, HtsError> {
    let table = find_table(tx, &req.name)
        .await?
        .ok_or_else(|| closure::unknown_table(&req.name))?;
    let since = closure::resync_version(raw, &req.name, table.version)?;
    // One row past the answer's limit, so that an answer that would be cut
    // short is refused instead.
    let rows = tx
        .query(
            "SELECT system_url, source_code, target_code FROM closure_table_entries
             WHERE table_id = $1 AND version > $2
             LIMIT $3",
            &[
                &table.id,
                &(since as i64),
                &((MAX_CLOSURE_TARGETS + 1) as i64),
            ],
        )
        .await
        .map_err(db)?;
    Ok(ClosureResponse::new(
        &req.name,
        table.version,
        groups(&rows)?,
    ))
}

fn groups(rows: &[tokio_postgres::Row]) -> Result<Vec<crate::types::ClosureGroup>, HtsError> {
    let mut groups = EntryGroups::default();
    for row in rows {
        groups.push(row.get(0), row.get(1), row.get(2))?;
    }
    Ok(groups.into_groups())
}
