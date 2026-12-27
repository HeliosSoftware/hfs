//! SQLite storage of the closure tables `$closure` maintains.
//!
//! The request is read and its limits are kept by
//! [`crate::backends::closure`]; this module is the SQL. The ancestors of the
//! request's concepts are loaded before the write transaction starts, so the
//! write lock is held only while rows are written; the transaction then checks
//! that the table is still the one the ancestors were loaded for.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension};

use crate::backends::closure::{
    self, AncestorBudget, ClosureCall, ConceptAncestors, EntryGroups, MAX_CLOSURE_TABLES,
    MAX_CLOSURE_TARGETS, TableState, TxHierarchies,
};
use crate::error::HtsError;
use crate::types::{ClosureRequest, ClosureResponse};

use super::value_set::with_immediate_txn;

fn db(e: rusqlite::Error) -> HtsError {
    HtsError::StorageError(format!("DB error: {e}"))
}

/// Answers one `$closure` request.
pub(super) fn closure_sync(
    conn: &Connection,
    req: &ClosureRequest,
) -> Result<ClosureResponse, HtsError> {
    match ClosureCall::of(req)? {
        ClosureCall::Dispose => {
            with_immediate_txn(conn, |conn| drop_table(conn, &req.name))?;
            Ok(ClosureResponse::new(&req.name, 0, Vec::new()))
        }
        ClosureCall::Resync(raw) => with_immediate_txn(conn, |conn| resync(conn, req, &raw)),
        ClosureCall::Initialise => {
            let resources = closure::stored_resources(&req.tx_resources)?;
            let kept = TxHierarchies::from_resources(&req.tx_resources);
            let concepts = load_ancestors(conn, req, &kept)?;
            with_immediate_txn(conn, |conn| {
                let table = create_table(conn, &req.name, &resources)?;
                add(conn, &req.name, table, &concepts)
            })
        }
        ClosureCall::Add => {
            let read =
                find_table(conn, &req.name)?.ok_or_else(|| closure::unknown_table(&req.name))?;
            let kept = TxHierarchies::from_stored(&table_resources(conn, read.id)?);
            let concepts = load_ancestors(conn, req, &kept)?;
            with_immediate_txn(conn, |conn| {
                let table = find_table(conn, &req.name)?
                    .ok_or_else(|| closure::unknown_table(&req.name))?;
                if table.id != read.id {
                    return Err(closure::table_replaced(&req.name));
                }
                add(conn, &req.name, table, &concepts)
            })
        }
    }
}

fn find_table(conn: &Connection, name: &str) -> Result<Option<TableState>, HtsError> {
    conn.prepare_cached(
        "SELECT id, version, concept_count, ancestor_count, entry_count
         FROM closure_tables WHERE name = ?1",
    )
    .map_err(db)?
    .query_row(rusqlite::params![name], |row| {
        Ok(TableState {
            id: row.get(0)?,
            version: row.get::<_, i64>(1)? as u64,
            concepts: row.get::<_, i64>(2)? as usize,
            ancestors: row.get::<_, i64>(3)? as usize,
            entries: row.get::<_, i64>(4)? as usize,
        })
    })
    .optional()
    .map_err(db)
}

fn table_resources(conn: &Connection, table_id: i64) -> Result<Vec<String>, HtsError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT resource_json FROM closure_table_resources WHERE table_id = ?1 ORDER BY seq",
        )
        .map_err(db)?;
    let rows = stmt
        .query_map(rusqlite::params![table_id], |row| row.get::<_, String>(0))
        .map_err(db)?;
    rows.collect::<Result<_, _>>().map_err(db)
}

/// Deletes the table named `name` with everything it holds, if there is one.
fn drop_table(conn: &Connection, name: &str) -> Result<(), HtsError> {
    let Some(table) = find_table(conn, name)? else {
        return Ok(());
    };
    for sql in [
        "DELETE FROM closure_table_entries WHERE table_id = ?1",
        "DELETE FROM closure_table_ancestors WHERE table_id = ?1",
        "DELETE FROM closure_table_concepts WHERE table_id = ?1",
        "DELETE FROM closure_table_resources WHERE table_id = ?1",
        "DELETE FROM closure_tables WHERE id = ?1",
    ] {
        conn.execute(sql, rusqlite::params![table.id]).map_err(db)?;
    }
    Ok(())
}

/// Creates the empty table `name`, in place of one of that name, keeping
/// `resources` with it.
fn create_table(
    conn: &Connection,
    name: &str,
    resources: &[String],
) -> Result<TableState, HtsError> {
    drop_table(conn, name)?;
    let tables: i64 = conn
        .query_row("SELECT COUNT(*) FROM closure_tables", [], |row| row.get(0))
        .map_err(db)?;
    if tables as usize >= MAX_CLOSURE_TABLES {
        return Err(closure::too_many_tables());
    }
    conn.execute(
        "INSERT INTO closure_tables (name, updated_at)
         VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
        rusqlite::params![name],
    )
    .map_err(db)?;
    let id = conn.last_insert_rowid();
    for (seq, resource) in resources.iter().enumerate() {
        conn.execute(
            "INSERT INTO closure_table_resources (table_id, seq, resource_json)
             VALUES (?1, ?2, ?3)",
            rusqlite::params![id, seq as i64, resource],
        )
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
fn load_ancestors(
    conn: &Connection,
    req: &ClosureRequest,
    kept: &TxHierarchies,
) -> Result<Vec<ConceptAncestors>, HtsError> {
    let mut system_ids: HashMap<&str, Option<String>> = HashMap::new();
    let mut budget = AncestorBudget::default();
    let mut concepts = Vec::new();
    for (system, code) in closure::distinct_concepts(&req.concept) {
        super::request_scope::check()?;
        let mut code = code.to_string();
        let ancestors = match kept.ancestors(system, &code) {
            Some(ancestors) => ancestors,
            None => {
                let system_id = match system_ids.get(system) {
                    Some(id) => id.clone(),
                    None => {
                        let id = stored_system_id(conn, system)?;
                        system_ids.insert(system, id.clone());
                        id
                    }
                };
                match system_id {
                    Some(system_id) => {
                        let mut ancestors = stored_ancestors(conn, &system_id, &code)?;
                        // A code without ancestors may be one the code system
                        // writes in another case, when it is not case
                        // sensitive: the table then holds the code as the
                        // code system writes it, which is what the ancestors
                        // of other concepts name (#4130).
                        if ancestors.is_empty()
                            && let Some(stored) =
                                super::code_case::spelling_of(conn, &system_id, &code)?
                            && stored != code
                        {
                            ancestors = stored_ancestors(conn, &system_id, &stored)?;
                            code = stored;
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
fn stored_system_id(conn: &Connection, system_url: &str) -> Result<Option<String>, HtsError> {
    let sql = format!(
        "SELECT id FROM code_systems WHERE url = ?1 ORDER BY {} LIMIT 1",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    conn.query_row(&sql, rusqlite::params![system_url], |row| row.get(0))
        .optional()
        .map_err(db)
}

/// The ancestor walk of [`stored_ancestors`].
///
/// The join order and the index are spelled out because the planner's own
/// choice depends on statistics a code system imported into a running server
/// does not have: it then reads every hierarchy row of the system for each
/// ancestor found. `CROSS JOIN` keeps the recursion row on the outside and
/// `INDEXED BY` makes each step a lookup by child code; either alone leaves
/// the scan.
pub(super) const STORED_ANCESTORS_SQL: &str = "
    WITH RECURSIVE ancestors(code) AS (
        SELECT parent_code
        FROM concept_hierarchy INDEXED BY idx_hierarchy_child
        WHERE system_id = ?1 AND child_code = ?2
        UNION
        SELECT ch.parent_code
        FROM ancestors a
        CROSS JOIN concept_hierarchy ch INDEXED BY idx_hierarchy_child
        WHERE ch.system_id = ?1 AND ch.child_code = a.code
    )
    SELECT code FROM ancestors
";

/// The (possibly transitive) ancestors of `code` in the given code system,
/// without `code` itself.
///
/// One recursive CTE walks *up* from `code`; `UNION` stops it at a cycle and
/// yields each ancestor once.
fn stored_ancestors(
    conn: &Connection,
    system_id: &str,
    code: &str,
) -> Result<Vec<String>, HtsError> {
    let mut stmt = conn.prepare_cached(STORED_ANCESTORS_SQL).map_err(db)?;
    let rows = stmt
        .query_map(rusqlite::params![system_id, code], |row| {
            row.get::<_, String>(0)
        })
        .map_err(db)?;
    let mut found = Vec::new();
    for row in rows {
        let ancestor = row.map_err(db)?;
        if ancestor != code {
            found.push(ancestor);
        }
    }
    Ok(found)
}

/// The entries a new version brings: every (concept, ancestor) pair of the
/// table in which both are concepts of the table and one of them was added by
/// that version. The first statement finds the pairs whose narrower concept
/// is new, the second those whose broader concept is; a pair of two new
/// concepts is found by both and kept once.
const NEW_ENTRIES_SQL: [&str; 2] = [
    "INSERT INTO closure_table_entries (table_id, system_url, source_code, target_code, version)
     SELECT a.table_id, a.system_url, a.code, a.ancestor, ?2
     FROM closure_table_concepts s
     JOIN closure_table_ancestors a
       ON a.table_id = s.table_id AND a.system_url = s.system_url AND a.code = s.code
     JOIN closure_table_concepts t
       ON t.table_id = a.table_id AND t.system_url = a.system_url AND t.code = a.ancestor
     WHERE s.table_id = ?1 AND s.version = ?2
     ON CONFLICT DO NOTHING",
    "INSERT INTO closure_table_entries (table_id, system_url, source_code, target_code, version)
     SELECT a.table_id, a.system_url, a.code, a.ancestor, ?2
     FROM closure_table_concepts t
     JOIN closure_table_ancestors a
       ON a.table_id = t.table_id AND a.system_url = t.system_url AND a.ancestor = t.code
     JOIN closure_table_concepts s
       ON s.table_id = a.table_id AND s.system_url = a.system_url AND s.code = a.code
     WHERE t.table_id = ?1 AND t.version = ?2
     ON CONFLICT DO NOTHING",
];

/// Adds `concepts` to `table` and answers with the entries they make. Runs
/// inside the caller's transaction, which is rolled back when this fails.
fn add(
    conn: &Connection,
    name: &str,
    table: TableState,
    concepts: &[ConceptAncestors],
) -> Result<ClosureResponse, HtsError> {
    let version = (table.version + 1) as i64;
    let mut new_concepts = 0usize;
    let mut new_ancestors = 0usize;
    {
        let mut insert_concept = conn
            .prepare_cached(
                "INSERT INTO closure_table_concepts (table_id, system_url, code, version)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT DO NOTHING",
            )
            .map_err(db)?;
        let mut insert_ancestor = conn
            .prepare_cached(
                "INSERT INTO closure_table_ancestors (table_id, system_url, code, ancestor)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT DO NOTHING",
            )
            .map_err(db)?;
        for concept in concepts {
            let inserted = insert_concept
                .execute(rusqlite::params![
                    table.id,
                    concept.system,
                    concept.code,
                    version
                ])
                .map_err(db)?;
            if inserted == 0 {
                // Already in the table.
                continue;
            }
            new_concepts += 1;
            for ancestor in &concept.ancestors {
                new_ancestors += insert_ancestor
                    .execute(rusqlite::params![
                        table.id,
                        concept.system,
                        concept.code,
                        ancestor
                    ])
                    .map_err(db)?;
            }
        }
    }
    if new_concepts == 0 {
        // Nothing changes, and the version does not move.
        return Ok(ClosureResponse::new(name, table.version, Vec::new()));
    }

    let mut new_entries = 0usize;
    for sql in NEW_ENTRIES_SQL {
        new_entries += conn
            .prepare_cached(sql)
            .map_err(db)?
            .execute(rusqlite::params![table.id, version])
            .map_err(db)?;
    }
    let grown = table.after_add(name, new_concepts, new_ancestors, new_entries)?;
    conn.execute(
        "UPDATE closure_tables
         SET version = ?2, concept_count = ?3, ancestor_count = ?4, entry_count = ?5,
             updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ?1",
        rusqlite::params![
            grown.id,
            grown.version as i64,
            grown.concepts as i64,
            grown.ancestors as i64,
            grown.entries as i64
        ],
    )
    .map_err(db)?;

    let groups = entries(
        conn,
        "SELECT system_url, source_code, target_code FROM closure_table_entries
         WHERE table_id = ?1 AND version = ?2",
        grown.id,
        version,
    )?;
    Ok(ClosureResponse::new(
        name,
        grown.version,
        groups.into_groups(),
    ))
}

/// Every entry added after the version the client names.
fn resync(conn: &Connection, req: &ClosureRequest, raw: &str) -> Result<ClosureResponse, HtsError> {
    let table = find_table(conn, &req.name)?.ok_or_else(|| closure::unknown_table(&req.name))?;
    let since = closure::resync_version(raw, &req.name, table.version)?;
    let groups = entries(
        conn,
        "SELECT system_url, source_code, target_code FROM closure_table_entries
         WHERE table_id = ?1 AND version > ?2
         LIMIT ?3",
        table.id,
        since as i64,
    )?;
    Ok(ClosureResponse::new(
        &req.name,
        table.version,
        groups.into_groups(),
    ))
}

/// Runs `sql`, which selects (system, source, target) for a table id and a
/// version and may take a row limit as its third parameter, and collects the
/// rows. One row past the answer's limit is asked for, so that an answer that
/// would be cut short is refused instead.
fn entries(
    conn: &Connection,
    sql: &str,
    table_id: i64,
    version: i64,
) -> Result<EntryGroups, HtsError> {
    let mut stmt = conn.prepare_cached(sql).map_err(db)?;
    let limit = (MAX_CLOSURE_TARGETS + 1) as i64;
    let mut rows = if stmt.parameter_count() == 3 {
        stmt.query(rusqlite::params![table_id, version, limit])
    } else {
        stmt.query(rusqlite::params![table_id, version])
    }
    .map_err(db)?;
    let mut groups = EntryGroups::default();
    while let Some(row) = rows.next().map_err(db)? {
        let system = row.get_ref(0).and_then(|v| v.as_str().map_err(Into::into));
        let source = row.get_ref(1).and_then(|v| v.as_str().map_err(Into::into));
        let target = row.get_ref(2).and_then(|v| v.as_str().map_err(Into::into));
        groups.push(
            system.map_err(db)?,
            source.map_err(db)?,
            target.map_err(db)?,
        )?;
    }
    Ok(groups)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::sqlite::SqliteTerminologyBackend;
    use crate::traits::ConceptMapOperations;
    use crate::types::{CLOSURE_RELATION, CodingConcept};
    use helios_persistence::tenant::TenantContext;
    use serde_json::{Value, json};

    const CS: &str = "http://example.org/cs";

    /// A stored code system `two` > `two-a` > (`two-a-i`, `two-a-ii`),
    /// `two` > `two-b`, and `one` on its own.
    fn backend() -> SqliteTerminologyBackend {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        backend
            .pool()
            .get()
            .unwrap()
            .execute_batch(
                "INSERT INTO code_systems
                     (id, url, version, name, status, content, created_at, updated_at)
                 VALUES ('cs', 'http://example.org/cs', '1.0', 'CS',
                         'active', 'complete', '2024-01-01', '2024-01-01');
                 INSERT INTO concepts (system_id, code, display)
                 VALUES ('cs', 'one', '1'), ('cs', 'two', '2'), ('cs', 'two-a', '2a'),
                        ('cs', 'two-a-i', '2aI'), ('cs', 'two-a-ii', '2aII'),
                        ('cs', 'two-b', '2b');
                 INSERT INTO concept_hierarchy (system_id, parent_code, child_code)
                 VALUES ('cs', 'two', 'two-a'), ('cs', 'two', 'two-b'),
                        ('cs', 'two-a', 'two-a-i'), ('cs', 'two-a', 'two-a-ii');",
            )
            .unwrap();
        backend
    }

    fn request(name: &str) -> ClosureRequest {
        ClosureRequest {
            name: name.into(),
            ..Default::default()
        }
    }

    fn adding(name: &str, system: &str, codes: &[&str]) -> ClosureRequest {
        ClosureRequest {
            concept: codes
                .iter()
                .map(|code| CodingConcept {
                    system: system.into(),
                    code: (*code).into(),
                    display: None,
                })
                .collect(),
            ..request(name)
        }
    }

    fn resync(name: &str, version: &str) -> ClosureRequest {
        ClosureRequest {
            version: Some(version.into()),
            ..request(name)
        }
    }

    /// The answer as (version, [(narrower, [broader…])…]) of its only group.
    async fn call(
        backend: &SqliteTerminologyBackend,
        req: ClosureRequest,
    ) -> Result<(String, Vec<(String, Vec<String>)>), HtsError> {
        let resp = backend.closure(&TenantContext::system(), req).await?;
        let map = serde_json::to_value(&resp.concept_map).unwrap();
        assert_eq!(map["version"], json!(resp.version.to_string()));
        let groups = map["group"].as_array().cloned().unwrap_or_default();
        assert!(groups.len() <= 1, "{map}");
        let elements = groups
            .first()
            .map(|group| {
                assert_eq!(group["source"], group["target"]);
                group["element"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|element| {
                        let targets = element["target"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|target| {
                                assert_eq!(target[CLOSURE_RELATION.0], CLOSURE_RELATION.1);
                                target["code"].as_str().unwrap().to_string()
                            })
                            .collect();
                        (element["code"].as_str().unwrap().to_string(), targets)
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok((map["version"].as_str().unwrap().to_string(), elements))
    }

    /// Entries as written in a test: (narrower, [broader…]).
    type Pairs<'a> = &'a [(&'a str, &'a [&'a str])];

    fn entries(pairs: Pairs<'_>) -> Vec<(String, Vec<String>)> {
        pairs
            .iter()
            .map(|(code, targets)| {
                (
                    code.to_string(),
                    targets.iter().map(|t| t.to_string()).collect(),
                )
            })
            .collect()
    }

    /// The table is built one concept at a time: each answer holds only the
    /// entries that concept made, with the narrower code as the source, and
    /// the version moves only when a concept is new.
    #[tokio::test]
    async fn a_table_is_built_one_concept_at_a_time() {
        let backend = backend();
        assert_eq!(
            call(&backend, request("t")).await.unwrap(),
            ("0".into(), vec![])
        );

        let steps: [(&str, &str, Pairs<'_>); 7] = [
            ("two-a", "1", &[]),
            ("two-a-i", "2", &[("two-a-i", &["two-a"])]),
            ("two", "3", &[("two-a", &["two"]), ("two-a-i", &["two"])]),
            ("one", "4", &[]),
            ("two-a-ii", "5", &[("two-a-ii", &["two", "two-a"])]),
            ("two-a-i", "5", &[]),
            ("two-b", "6", &[("two-b", &["two"])]),
        ];
        for (code, version, expected) in steps {
            let answer = call(&backend, adding("t", CS, &[code])).await.unwrap();
            assert_eq!(answer, (version.to_string(), entries(expected)), "{code}");
        }

        // A resync replays what was added after the version named.
        assert_eq!(
            call(&backend, resync("t", "2")).await.unwrap(),
            (
                "6".into(),
                entries(&[
                    ("two-a", &["two"]),
                    ("two-a-i", &["two"]),
                    ("two-a-ii", &["two", "two-a"]),
                    ("two-b", &["two"]),
                ])
            )
        );
        assert_eq!(
            call(&backend, resync("t", "0")).await.unwrap().1,
            entries(&[
                ("two-a", &["two"]),
                ("two-a-i", &["two", "two-a"]),
                ("two-a-ii", &["two", "two-a"]),
                ("two-b", &["two"]),
            ])
        );
        assert_eq!(
            call(&backend, resync("t", "6")).await.unwrap(),
            ("6".into(), vec![])
        );
        assert!(matches!(
            call(&backend, resync("t", "7")).await,
            Err(HtsError::InvalidRequest(_))
        ));
    }

    /// Concepts sent together make one version, and the entries between them
    /// are found whichever way round they are listed.
    #[tokio::test]
    async fn concepts_sent_together_are_one_version() {
        let backend = backend();
        call(&backend, request("t")).await.unwrap();
        let answer = call(
            &backend,
            adding("t", CS, &["two", "two-a-i", "two", "two-a"]),
        )
        .await
        .unwrap();
        assert_eq!(
            answer,
            (
                "1".into(),
                entries(&[("two-a", &["two"]), ("two-a-i", &["two", "two-a"])])
            )
        );
    }

    #[tokio::test]
    async fn a_table_that_was_not_initialised_is_not_found() {
        let backend = backend();
        for req in [adding("t", CS, &["two"]), resync("t", "0")] {
            let err = call(&backend, req).await.unwrap_err();
            assert!(matches!(err, HtsError::NotFound(_)), "{err:?}");
        }
    }

    /// Initialising a table again empties it, and tables do not see each
    /// other's concepts.
    #[tokio::test]
    async fn initialising_again_empties_the_table() {
        let backend = backend();
        call(&backend, request("t")).await.unwrap();
        call(&backend, request("other")).await.unwrap();
        call(&backend, adding("t", CS, &["two"])).await.unwrap();
        call(&backend, adding("other", CS, &["two"])).await.unwrap();

        assert_eq!(
            call(&backend, request("t")).await.unwrap(),
            ("0".into(), vec![])
        );
        assert_eq!(
            call(&backend, adding("t", CS, &["two-a"])).await.unwrap(),
            ("1".into(), vec![])
        );
        assert_eq!(
            call(&backend, adding("other", CS, &["two-a"]))
                .await
                .unwrap(),
            ("2".into(), entries(&[("two-a", &["two"])]))
        );
    }

    /// `reset` initialises and then adds the concepts sent with it.
    #[tokio::test]
    async fn reset_with_concepts_starts_the_table_over_with_them() {
        let backend = backend();
        call(&backend, request("t")).await.unwrap();
        call(&backend, adding("t", CS, &["one", "two-b"]))
            .await
            .unwrap();
        let req = ClosureRequest {
            reset: true,
            ..adding("t", CS, &["two", "two-a"])
        };
        assert_eq!(
            call(&backend, req).await.unwrap(),
            ("1".into(), entries(&[("two-a", &["two"])]))
        );
        assert_eq!(
            call(&backend, resync("t", "0")).await.unwrap().1,
            entries(&[("two-a", &["two"])])
        );
    }

    #[tokio::test]
    async fn a_disposed_table_is_gone_with_its_rows() {
        let backend = backend();
        call(&backend, request("t")).await.unwrap();
        call(&backend, adding("t", CS, &["two", "two-a"]))
            .await
            .unwrap();
        let dispose = || ClosureRequest {
            dispose: true,
            ..request("t")
        };
        assert_eq!(
            call(&backend, dispose()).await.unwrap(),
            ("0".into(), vec![])
        );
        // Disposing of a table that is not there is not an error.
        assert_eq!(
            call(&backend, dispose()).await.unwrap(),
            ("0".into(), vec![])
        );
        let err = call(&backend, adding("t", CS, &["two"])).await.unwrap_err();
        assert!(matches!(err, HtsError::NotFound(_)), "{err:?}");

        let conn = backend.pool().get().unwrap();
        for table in [
            "closure_tables",
            "closure_table_resources",
            "closure_table_concepts",
            "closure_table_ancestors",
            "closure_table_entries",
        ] {
            let rows: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(rows, 0, "{table}");
        }
    }

    fn kept_code_system(url: &str) -> Value {
        json!({
            "resourceType": "CodeSystem",
            "url": url,
            "content": "complete",
            "concept": [{"code": "top", "concept": [{"code": "two"}, {"code": "low"}]}]
        })
    }

    /// A code system sent when the table is initialised is kept with it and
    /// answers for its URL on later calls, which do not send it again: for a
    /// URL the server does not store, and in place of the stored hierarchy
    /// for one it does.
    #[tokio::test]
    async fn a_code_system_sent_at_initialisation_is_kept_with_the_table() {
        let backend = backend();
        let unstored = "http://example.org/unstored";
        for system in [unstored, CS] {
            let init = ClosureRequest {
                tx_resources: vec![kept_code_system(system)],
                ..request("t")
            };
            call(&backend, init).await.unwrap();
            call(&backend, adding("t", system, &["low"])).await.unwrap();
            assert_eq!(
                call(&backend, adding("t", system, &["top"])).await.unwrap(),
                ("2".into(), entries(&[("low", &["top"])])),
                "{system}"
            );
            // In the stored hierarchy `two-a` is below `two`; the kept code
            // system has no `two-a`, and puts `two` below `top`.
            assert_eq!(
                call(&backend, adding("t", system, &["two", "two-a"]))
                    .await
                    .unwrap(),
                ("3".into(), entries(&[("two", &["top"])])),
                "{system}"
            );
        }

        // Another table does not see it.
        call(&backend, request("plain")).await.unwrap();
        assert_eq!(
            call(&backend, adding("plain", CS, &["two", "two-a"]))
                .await
                .unwrap()
                .1,
            entries(&[("two-a", &["two"])])
        );
        // And it is accepted only when the table is initialised.
        let late = ClosureRequest {
            tx_resources: vec![kept_code_system(CS)],
            ..adding("plain", CS, &["one"])
        };
        assert!(matches!(
            call(&backend, late).await,
            Err(HtsError::InvalidRequest(_))
        ));
    }

    /// Codes of a code system the server does not have are kept in the table
    /// and relate to nothing.
    #[tokio::test]
    async fn concepts_of_an_unknown_system_relate_to_nothing() {
        let backend = backend();
        call(&backend, request("t")).await.unwrap();
        assert_eq!(
            call(
                &backend,
                adding("t", "http://unknown.org/cs", &["two", "two-a"])
            )
            .await
            .unwrap(),
            ("1".into(), vec![])
        );
    }

    /// An add that would take the table past a limit leaves it as it was.
    #[tokio::test]
    async fn an_add_past_a_limit_changes_nothing() {
        let backend = backend();
        call(&backend, request("t")).await.unwrap();
        call(&backend, adding("t", CS, &["two"])).await.unwrap();
        backend
            .pool()
            .get()
            .unwrap()
            .execute(
                "UPDATE closure_tables SET concept_count = ?1 WHERE name = 't'",
                rusqlite::params![closure::MAX_CLOSURE_TABLE_CONCEPTS as i64],
            )
            .unwrap();
        let err = call(&backend, adding("t", CS, &["two-a"]))
            .await
            .unwrap_err();
        assert!(matches!(err, HtsError::TooCostly(_)), "{err:?}");
        assert_eq!(
            call(&backend, resync("t", "0")).await.unwrap(),
            ("1".into(), vec![])
        );
        let kept: i64 = backend
            .pool()
            .get()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM closure_table_concepts", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(kept, 1);
    }

    #[tokio::test]
    async fn tables_past_the_table_limit_are_refused() {
        let backend = backend();
        {
            let conn = backend.pool().get().unwrap();
            for i in 0..MAX_CLOSURE_TABLES {
                conn.execute(
                    "INSERT INTO closure_tables (name, updated_at) VALUES (?1, '')",
                    rusqlite::params![format!("t{i}")],
                )
                .unwrap();
            }
        }
        let err = call(&backend, request("one-more")).await.unwrap_err();
        assert!(matches!(err, HtsError::TooCostly(_)), "{err:?}");
        // Initialising one that exists again is not one more.
        call(&backend, request("t0")).await.unwrap();
    }

    /// An add checks, once it holds the write lock, that the table is still
    /// the one whose kept code systems its ancestors were loaded with.
    #[test]
    fn a_table_initialised_again_gets_a_new_id() {
        let backend = backend();
        let conn = backend.pool().get().unwrap();
        let first = create_table(&conn, "t", &[]).unwrap();
        let second = create_table(&conn, "t", &[]).unwrap();
        assert_ne!(first.id, second.id);
        drop_table(&conn, "t").unwrap();
        let third = create_table(&conn, "t", &[]).unwrap();
        assert!(third.id > second.id, "{third:?} {second:?}");
    }

    /// Without planner statistics (a system imported since startup), both
    /// steps of the ancestor walk still look hierarchy rows up by child code
    /// rather than reading every row of the system.
    #[test]
    fn closure_ancestor_walk_seeks_by_child_code_without_statistics() {
        let backend = backend();
        let conn = backend.pool().get().unwrap();
        let has_stats: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'sqlite_stat1')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!has_stats, "the plan is checked without statistics");

        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {STORED_ANCESTORS_SQL}"))
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map(rusqlite::params!["cs", "two-a-i"], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let seeks = plan
            .iter()
            .filter(|step| {
                step.contains("USING INDEX idx_hierarchy_child (system_id=? AND child_code=?)")
            })
            .count();
        assert_eq!(seeks, 2, "{plan:#?}");
    }

    /// The entries a new version brings are found from the new concepts, by
    /// index, not by reading every ancestor row of the table.
    #[test]
    fn new_entries_are_found_from_the_new_concepts() {
        let backend = backend();
        let conn = backend.pool().get().unwrap();
        for sql in NEW_ENTRIES_SQL {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let plan: Vec<String> = stmt
                .query_map(rusqlite::params![1, 1], |row| row.get(3))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(
                plan.iter().all(|step| !step.starts_with("SCAN")),
                "{plan:#?}"
            );
        }
    }
}
