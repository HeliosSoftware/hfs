//! Stored spellings of codes in code systems that are not case sensitive
//! (SQLite). The rules are in [`crate::backends::code_case`]; the PostgreSQL
//! twin is `backends/postgres/code_case.rs`.
//!
//! Nothing here runs for a code that is found as written, and nothing but a
//! cached flag is read for a code system that is case sensitive.

use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

use crate::backends::code_case::{self, ComposeSpellings, SupplementSpellings};
use crate::error::HtsError;

/// The name of the partial index the second probe uses, see
/// [`super::schema::ensure_code_case_index`].
pub(crate) const CODE_CASE_INDEX: &str = "idx_concepts_code_nocase";

/// What is known about the case sensitivity of stored code systems, per
/// database file.
#[derive(Default)]
struct CaseCache {
    /// `system_id` → whether codes that differ by case are one code there.
    by_id: HashMap<String, bool>,
    /// Supplement URL → the stored supplements of that URL: `(system_id,
    /// not case sensitive)`.
    supplements: HashMap<String, Vec<(String, bool)>>,
}

/// Entries kept per database before the memo starts over. A memo entry is one
/// stored code system, so only a server with more code systems than this
/// re-reads any.
const CASE_CACHE_MAX: usize = 8192;

static CASE_CACHE: OnceLock<RwLock<HashMap<String, CaseCache>>> = OnceLock::new();

fn case_cache() -> &'static RwLock<HashMap<String, CaseCache>> {
    CASE_CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Forget what is known about case sensitivity. Called with every other
/// cache invalidation: a write may have changed `caseSensitive`, or which
/// code system a supplement supplements.
pub(crate) fn invalidate_case_cache() {
    if let Some(cache) = CASE_CACHE.get()
        && let Ok(mut w) = cache.write()
    {
        w.clear();
    }
}

/// The database file to memoise under. `None` for an in-memory database,
/// which has no name to tell it from another one (tests each open their own).
fn db_key(conn: &Connection) -> Option<&str> {
    conn.path().filter(|p| !p.is_empty())
}

fn cached<T>(conn: &Connection, read: impl FnOnce(&CaseCache) -> Option<T>) -> Option<T> {
    let db = db_key(conn)?;
    let guard = case_cache().read().ok()?;
    read(guard.get(db)?)
}

fn remember(conn: &Connection, write: impl FnOnce(&mut CaseCache)) {
    let Some(db) = db_key(conn) else {
        return;
    };
    if super::request_scope::cancelled() {
        return;
    }
    if let Ok(mut guard) = case_cache().write() {
        let entry = guard.entry(db.to_owned()).or_default();
        if entry.by_id.len() + entry.supplements.len() >= CASE_CACHE_MAX {
            *entry = CaseCache::default();
        }
        write(entry);
    }
}

/// `caseSensitive` as SQLite's `json_extract` returns a JSON boolean.
fn stated(value: Option<i64>) -> Option<bool> {
    value.map(|v| v != 0)
}

/// What a stored code system says about itself: `content`, `caseSensitive`
/// (stated, or known for its URL) and `supplements`.
type CaseRow = (Option<String>, Option<bool>, Option<String>);

fn case_row(conn: &Connection, system_id: &str) -> Option<CaseRow> {
    conn.query_row(
        "SELECT content, json_extract(resource_json, '$.caseSensitive'), \
                json_extract(resource_json, '$.supplements'), url \
         FROM code_systems WHERE id = ?1",
        [system_id],
        |row| {
            let url: String = row.get(3)?;
            Ok((
                row.get::<_, Option<String>>(0)?,
                code_case::stated_or_known(
                    &url,
                    stated(row.get::<_, Option<i64>>(1).unwrap_or(None)),
                ),
                row.get::<_, Option<String>>(2).unwrap_or(None),
            ))
        },
    )
    .optional()
    .ok()
    .flatten()
}

/// `caseSensitive` of the code system a supplement supplements: `None` when
/// that code system is not stored, `Some(stated)` when it is.
pub(super) fn supplemented_case_sensitive(
    conn: &Connection,
    supplements: &str,
) -> Option<Option<bool>> {
    let (url, version) = match supplements.split_once('|') {
        Some((url, version)) if !version.is_empty() => (url, Some(version)),
        Some((url, _)) => (url, None),
        None => (supplements, None),
    };
    let sql = format!(
        "SELECT json_extract(resource_json, '$.caseSensitive') FROM code_systems \
         WHERE url = ?1 AND content <> 'supplement' AND (?2 IS NULL OR version = ?2) \
         ORDER BY {} LIMIT 1",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    let read = |version: Option<&str>| {
        conn.query_row(&sql, rusqlite::params![url, version], |row| {
            row.get::<_, Option<i64>>(0)
        })
        .optional()
        .ok()
        .flatten()
        .map(|value| code_case::stated_or_known(url, stated(value)))
    };
    // A pinned version that is not stored: the supplement does not apply
    // (that is reported elsewhere); the case rule of the code system as
    // stored is the best answer here.
    read(version).or_else(|| version.and_then(|_| read(None)))
}

/// Whether codes that differ only by case are one code in the stored code
/// system `system_id`.
///
/// A supplement has the case sensitivity of the code system it supplements,
/// whatever it states itself. `false` for a row that cannot be read.
pub(super) fn is_case_insensitive(conn: &Connection, system_id: &str) -> bool {
    if let Some(known) = cached(conn, |c| c.by_id.get(system_id).copied()) {
        return known;
    }
    let Some((content, own, supplements)) = case_row(conn, system_id) else {
        return false;
    };
    let effective = match supplements.filter(|_| content.as_deref() == Some("supplement")) {
        Some(target) => supplemented_case_sensitive(conn, &target).unwrap_or(own),
        None => own,
    };
    let insensitive = code_case::is_case_insensitive(effective);
    remember(conn, |c| {
        c.by_id.insert(system_id.to_owned(), insensitive);
    });
    insensitive
}

/// The first probe: the codes of a JSON list that `?1` stores as written,
/// through the unique `(system_id, code)` index.
const AS_WRITTEN_SQL: &str = "SELECT code FROM concepts \
     WHERE system_id = ?1 AND code IN (SELECT value FROM json_each(?2))";

/// The second probe: the stored codes with an upper-case letter that are one
/// of a JSON list of codes when case is ignored, through [`CODE_CASE_INDEX`].
///
/// The `code <> lower(code)` term is the predicate of the partial index,
/// repeated so that the planner may use it; `lower()` and `NOCASE` fold the
/// ASCII letters only.
const OTHER_CASE_SQL: &str = "SELECT code FROM concepts \
     WHERE system_id = ?1 AND code <> lower(code) \
       AND code COLLATE NOCASE IN (SELECT value FROM json_each(?2))";

fn storage(e: rusqlite::Error) -> HtsError {
    HtsError::StorageError(e.to_string())
}

/// The stored codes of `system_id` that are the same code as one of `codes`
/// when case is ignored.
///
/// With `as_written`, the codes stored exactly as written are part of the
/// answer, and the second probe is skipped when every code is. Without it
/// (the caller already looked for them as written) only other spellings are
/// looked for.
///
/// Two index probes, see the module docs of [`crate::backends::code_case`]:
/// the unique `(system_id, code)` index for the lower-case forms, and the
/// partial index [`CODE_CASE_INDEX`] for stored codes with an upper-case
/// letter.
fn stored_codes_like(
    conn: &Connection,
    system_id: &str,
    codes: &[&str],
    as_written: bool,
) -> Result<Vec<String>, HtsError> {
    let mut found: Vec<String> = Vec::new();
    if codes.is_empty() {
        return Ok(found);
    }

    let mut exact: Vec<String> = code_case::lower_case_probes(codes);
    if as_written {
        exact.extend(codes.iter().map(|c| (*c).to_owned()));
        exact.sort_unstable();
        exact.dedup();
    }
    if !exact.is_empty() {
        let list = Value::from(exact).to_string();
        let mut stmt = conn.prepare_cached(AS_WRITTEN_SQL).map_err(storage)?;
        let rows = stmt
            .query_map(rusqlite::params![system_id, list], |row| {
                row.get::<_, String>(0)
            })
            .map_err(storage)?;
        for row in rows {
            found.push(row.map_err(storage)?);
        }
        if as_written && codes.iter().all(|c| found.iter().any(|f| f == c)) {
            return Ok(found);
        }
    }

    let list = Value::from(codes.to_vec()).to_string();
    let mut stmt = conn.prepare_cached(OTHER_CASE_SQL).map_err(storage)?;
    let rows = stmt
        .query_map(rusqlite::params![system_id, list], |row| {
            row.get::<_, String>(0)
        })
        .map_err(storage)?;
    for row in rows {
        let code = row.map_err(storage)?;
        if !found.contains(&code) {
            found.push(code);
        }
    }
    Ok(found)
}

/// The spelling `system_id` stores `code` under, for a code that was looked
/// for as written and not found. `None` when the code system is case
/// sensitive or has no such code in any case.
pub(super) fn stored_spelling(
    conn: &Connection,
    system_id: &str,
    code: &str,
) -> Result<Option<String>, HtsError> {
    if !code_case::can_differ_by_case(code) || !is_case_insensitive(conn, system_id) {
        return Ok(None);
    }
    let stored = stored_codes_like(conn, system_id, &[code], false)?;
    Ok(code_case::stored_spelling(code, stored.iter().map(String::as_str)).map(str::to_owned))
}

/// The spelling `system_id` stores `code` under, for a code that has not
/// been looked for yet: the code as written when it is stored that way,
/// otherwise as [`stored_spelling`].
pub(super) fn spelling_of(
    conn: &Connection,
    system_id: &str,
    code: &str,
) -> Result<Option<String>, HtsError> {
    if !code_case::can_differ_by_case(code) || !is_case_insensitive(conn, system_id) {
        return Ok(None);
    }
    let stored = stored_codes_like(conn, system_id, &[code], true)?;
    Ok(code_case::stored_spelling(code, stored.iter().map(String::as_str)).map(str::to_owned))
}

/// [`spelling_of`] over every stored version of the code system `url`, for
/// the helpers that look a code up by URL: the code as written when a
/// version that is not case sensitive stores it that way, otherwise its one
/// other spelling. Storage errors read as "no other spelling".
pub(super) fn stored_spelling_in_url(conn: &Connection, url: &str, code: &str) -> Option<String> {
    if !code_case::can_differ_by_case(code) {
        return None;
    }
    let sql = format!(
        "SELECT id FROM code_systems WHERE url = ?1 ORDER BY {}",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    let ids: Vec<String> = {
        let mut stmt = conn.prepare_cached(&sql).ok()?;
        stmt.query_map([url], |row| row.get::<_, String>(0))
            .ok()?
            .filter_map(Result::ok)
            .collect()
    };
    ids.iter()
        .find_map(|id| spelling_of(conn, id, code).ok().flatten())
}

/// Those of `codes` that the code system `system_id` stores in another case
/// than written, as they are written in `codes`. Empty for a case sensitive
/// code system. For codes that were looked for as written and not found;
/// the same two index probes whatever the number of codes.
pub(super) fn written_in_another_case(
    conn: &Connection,
    system_id: &str,
    codes: &[&str],
) -> Result<Vec<String>, HtsError> {
    let codes: Vec<&str> = codes
        .iter()
        .copied()
        .filter(|code| code_case::can_differ_by_case(code))
        .collect();
    if codes.is_empty() || !is_case_insensitive(conn, system_id) {
        return Ok(Vec::new());
    }
    let stored = stored_codes_like(conn, system_id, &codes, false)?;
    Ok(code_case::respell(&codes, &stored).into_keys().collect())
}

/// The stored spellings of the codes a compose writes in another case than
/// the code system stores them, per code system version. Empty when there is
/// nothing to rewrite, which is the usual answer and is reached without a
/// statement for a compose whose code systems are case sensitive.
///
/// `resolve` gives the storage id of the code system version a clause names,
/// the way the expansion resolves it.
pub(super) fn compose_spellings(
    conn: &Connection,
    compose: &Value,
    mut resolve: impl FnMut(&str, Option<&str>) -> Result<Option<String>, HtsError>,
) -> Result<ComposeSpellings, HtsError> {
    let mut spellings = ComposeSpellings::new();
    for system in code_case::compose_systems_with_codes(compose) {
        let Some(system_id) = resolve(&system.0, system.1.as_deref())? else {
            continue;
        };
        if !is_case_insensitive(conn, &system_id) {
            continue;
        }
        let codes = code_case::compose_codes(compose, &system);
        let stored = stored_codes_like(conn, &system_id, &codes, true)?;
        let map = code_case::respell(&codes, &stored);
        if !map.is_empty() {
            spellings.insert(system, map);
        }
    }
    Ok(spellings)
}

/// The stored supplements with one of `supplement_urls` whose code system is
/// not case sensitive, as storage ids.
fn case_insensitive_supplements(
    conn: &Connection,
    supplement_urls: &[String],
) -> Result<Vec<String>, HtsError> {
    let mut out = Vec::new();
    for url in supplement_urls {
        let rows = match cached(conn, |c| c.supplements.get(url).cloned()) {
            Some(rows) => rows,
            None => {
                let ids: Vec<String> = {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT id FROM code_systems \
                             WHERE url = ?1 AND content = 'supplement'",
                        )
                        .map_err(storage)?;
                    stmt.query_map([url], |row| row.get::<_, String>(0))
                        .map_err(storage)?
                        .collect::<rusqlite::Result<_>>()
                        .map_err(storage)?
                };
                let rows: Vec<(String, bool)> = ids
                    .into_iter()
                    .map(|id| {
                        let insensitive = is_case_insensitive(conn, &id);
                        (id, insensitive)
                    })
                    .collect();
                remember(conn, |c| {
                    c.supplements.insert(url.clone(), rows.clone());
                });
                rows
            }
        };
        out.extend(
            rows.into_iter()
                .filter(|(_, insensitive)| *insensitive)
                .map(|(id, _)| id),
        );
    }
    Ok(out)
}

/// The stored spellings of those of `codes` that the code system `system_id`
/// stores in another case than written. Empty for a case sensitive one.
pub(super) fn system_spellings(
    conn: &Connection,
    system_id: &str,
    codes: &[&str],
) -> Result<HashMap<String, String>, HtsError> {
    let codes: Vec<&str> = codes
        .iter()
        .copied()
        .filter(|c| code_case::can_differ_by_case(c))
        .collect();
    if codes.is_empty() || !is_case_insensitive(conn, system_id) {
        return Ok(HashMap::new());
    }
    let stored = stored_codes_like(conn, system_id, &codes, true)?;
    Ok(code_case::respell(&codes, &stored))
}

/// How the supplements of a code system that is not case sensitive spell the
/// `codes` a caller asks about: stored spelling → the asked codes it stands
/// for. Only spellings that differ from the asked code are listed, and only
/// for supplements whose code system is not case sensitive; a supplement of a
/// case sensitive code system is matched as written.
///
/// A caller adds the keys to the codes it queries and files what comes back
/// under the asked codes as well, see [`SupplementSpellings::under_asked`].
pub(super) fn supplement_spellings(
    conn: &Connection,
    supplement_urls: &[String],
    codes: &[String],
) -> Result<SupplementSpellings, HtsError> {
    let asked: Vec<&str> = codes
        .iter()
        .map(String::as_str)
        .filter(|c| code_case::can_differ_by_case(c))
        .collect();
    let mut out = SupplementSpellings::default();
    if asked.is_empty() {
        return Ok(out);
    }
    for system_id in case_insensitive_supplements(conn, supplement_urls)? {
        let stored = stored_codes_like(conn, &system_id, &asked, false)?;
        // The usual supplement writes its codes as the code system does.
        if !stored.iter().any(|s| !asked.contains(&s.as_str())) {
            continue;
        }
        // Which concept each of these spellings is about is for the code
        // system to say.
        let Some(base_id) = supplemented_system_id(conn, &system_id) else {
            continue;
        };
        let mut codes: Vec<&str> = asked.clone();
        codes.extend(stored.iter().map(String::as_str));
        let base_codes = stored_codes_like(conn, &base_id, &codes, true)?;
        out.note(&asked, &stored, &base_codes);
    }
    Ok(out)
}

/// The storage id of the code system the stored supplement `supplement_id`
/// supplements, as [`supplemented_case_sensitive`] resolves it.
fn supplemented_system_id(conn: &Connection, supplement_id: &str) -> Option<String> {
    let (_, _, supplements) = case_row(conn, supplement_id)?;
    let supplements = supplements?;
    let (url, version) = match supplements.split_once('|') {
        Some((url, version)) if !version.is_empty() => (url, Some(version)),
        Some((url, _)) => (url, None),
        None => (supplements.as_str(), None),
    };
    let sql = format!(
        "SELECT id FROM code_systems \
         WHERE url = ?1 AND content <> 'supplement' AND (?2 IS NULL OR version = ?2) \
         ORDER BY {} LIMIT 1",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    let read = |version: Option<&str>| {
        conn.query_row(&sql, rusqlite::params![url, version], |row| {
            row.get::<_, String>(0)
        })
        .optional()
        .ok()
        .flatten()
    };
    read(version).or_else(|| version.and_then(|_| read(None)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::sqlite::SqliteTerminologyBackend;

    /// One code system, `caseSensitive` as given, with the codes `codes`.
    fn seed(conn: &Connection, id: &str, case_sensitive: Option<bool>, codes: &[&str]) {
        let resource = match case_sensitive {
            Some(value) => format!(r#"{{"resourceType":"CodeSystem","caseSensitive":{value}}}"#),
            None => r#"{"resourceType":"CodeSystem"}"#.to_string(),
        };
        conn.execute(
            "INSERT INTO code_systems
                 (id, url, version, name, status, content, resource_json, created_at, updated_at)
             VALUES (?1, ?2, '1', 'n', 'active', 'complete', ?3, 't', 't')",
            rusqlite::params![id, format!("http://example.org/{id}"), resource],
        )
        .unwrap();
        for code in codes {
            conn.execute(
                "INSERT INTO concepts (system_id, code, display) VALUES (?1, ?2, ?2)",
                rusqlite::params![id, code],
            )
            .unwrap();
        }
    }

    fn plan(conn: &Connection, sql: &str) -> Vec<String> {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map(rusqlite::params!["cs", "[\"a\"]"], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// Neither probe reads the concepts of a code system one by one: each is
    /// a lookup in an index, also without statistics.
    #[test]
    fn both_probes_are_index_lookups() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let conn = backend.pool().get().unwrap();

        let as_written = plan(&conn, AS_WRITTEN_SQL);
        assert!(
            as_written
                .iter()
                .any(|step| step.contains("sqlite_autoindex_concepts_1 (system_id=? AND code=?)")),
            "{as_written:#?}"
        );
        let other_case = plan(&conn, OTHER_CASE_SQL);
        assert!(
            other_case
                .iter()
                .any(|step| step
                    .contains(&format!("INDEX {CODE_CASE_INDEX} (system_id=? AND code=?)"))),
            "{other_case:#?}"
        );
        for step in as_written.iter().chain(&other_case) {
            assert!(
                !step.contains("SCAN concepts") && !step.contains("SCAN c"),
                "{step}"
            );
        }
    }

    #[test]
    fn the_stored_spelling_is_found_by_ascii_folding_only() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let conn = backend.pool().get().unwrap();
        seed(
            &conn,
            "ci",
            Some(false),
            &["Alpha", "lower", "UPPER", "ÄB", "123"],
        );
        seed(&conn, "unstated", None, &["Alpha"]);
        seed(&conn, "cs", Some(true), &["Alpha"]);

        let spelling = |id: &str, code: &str| stored_spelling(&conn, id, code).unwrap();
        assert_eq!(spelling("ci", "alpha").as_deref(), Some("Alpha"));
        assert_eq!(spelling("ci", "ALPHA").as_deref(), Some("Alpha"));
        assert_eq!(spelling("ci", "LOWER").as_deref(), Some("lower"));
        assert_eq!(spelling("ci", "upper").as_deref(), Some("UPPER"));
        assert_eq!(spelling("ci", "Äb").as_deref(), Some("ÄB"));
        assert_eq!(spelling("ci", "äb"), None, "Ä and ä are different");
        assert_eq!(spelling("ci", "äB"), None, "Ä and ä are different");
        assert_eq!(spelling("ci", "nothing"), None);
        assert_eq!(spelling("ci", "123"), None, "no letter, no other spelling");
        assert_eq!(spelling("unstated", "ALPHA").as_deref(), Some("Alpha"));
        assert_eq!(spelling("cs", "alpha"), None, "case sensitive");
    }

    /// A code system that (wrongly) has several spellings of one code: each
    /// is found as written, and a spelling it does not store is not found.
    #[test]
    fn one_of_several_spellings_is_never_guessed() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let conn = backend.pool().get().unwrap();
        seed(
            &conn,
            "ci",
            Some(false),
            &["code", "CODE", "Code", "m", "M"],
        );
        assert_eq!(
            spelling_of(&conn, "ci", "Code").unwrap().as_deref(),
            Some("Code")
        );
        assert_eq!(spelling_of(&conn, "ci", "cODE").unwrap(), None);
        assert_eq!(stored_spelling(&conn, "ci", "cODE").unwrap(), None);
        // Each of a pair is itself, also by URL.
        for code in ["m", "M"] {
            assert_eq!(
                spelling_of(&conn, "ci", code).unwrap().as_deref(),
                Some(code)
            );
            assert_eq!(
                stored_spelling_in_url(&conn, "http://example.org/ci", code).as_deref(),
                Some(code)
            );
        }
    }

    /// The codes without an upper-case letter are not in the index: a
    /// numeric code system adds nothing to it.
    #[test]
    fn only_codes_with_an_upper_case_letter_are_indexed() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let conn = backend.pool().get().unwrap();
        seed(
            &conn,
            "ci",
            Some(false),
            &["123", "45-6", "lower", "Mixed", "ÄB", "ä"],
        );
        let indexed: i64 = conn
            .query_row(
                &format!(
                    "SELECT COUNT(*) FROM concepts INDEXED BY {CODE_CASE_INDEX} \
                     WHERE system_id = 'ci' AND code <> lower(code)"
                ),
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(indexed, 2, "Mixed and ÄB");
    }

    /// The stored expansions and the index change together: when the index
    /// cannot be built, the expansions of the older release are still there
    /// for the next start to drop, and there is no index to say "done".
    #[test]
    fn an_index_build_that_fails_leaves_the_stored_expansions_for_the_next_start() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let conn = backend.pool().get().unwrap();
        let index_exists = || -> bool {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
                [CODE_CASE_INDEX],
                |row| row.get(0),
            )
            .unwrap()
        };
        let stored = |table: &str| -> i64 {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
        };
        seed(&conn, "ci", Some(false), &["Alpha"]);
        conn.execute_batch(&format!(
            "INSERT INTO value_sets (id, url, version, name, status, created_at, updated_at)
             VALUES ('vs', 'http://example.org/vs', '1', 'n', 'active', 't', 't');
             INSERT INTO value_set_expansions (value_set_id, system_url, code)
             VALUES ('vs', 'http://example.org/ci', 'Alpha');
             DROP INDEX {CODE_CASE_INDEX};
             -- A table of that name makes CREATE INDEX fail.
             CREATE TABLE {CODE_CASE_INDEX} (x);"
        ))
        .unwrap();

        assert!(crate::backends::sqlite::schema::ensure_code_case_index(&conn).is_err());
        assert!(!index_exists());
        assert_eq!(stored("value_set_expansions"), 1, "rolled back");

        conn.execute_batch(&format!("DROP TABLE {CODE_CASE_INDEX}"))
            .unwrap();
        crate::backends::sqlite::schema::ensure_code_case_index(&conn).unwrap();
        assert!(index_exists());
        assert_eq!(stored("value_set_expansions"), 0);

        // With the index there, stored expansions are kept.
        conn.execute_batch(
            "INSERT INTO value_set_expansions (value_set_id, system_url, code)
             VALUES ('vs', 'http://example.org/ci', 'Alpha');",
        )
        .unwrap();
        crate::backends::sqlite::schema::ensure_code_case_index(&conn).unwrap();
        assert_eq!(stored("value_set_expansions"), 1);
    }

    /// A database from before the index: the first start builds it and drops
    /// the stored expansions, later starts do nothing.
    #[test]
    fn the_index_is_built_once_on_an_existing_database() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("hts.db");
        let path = path.to_str().unwrap();
        let index_exists = |conn: &Connection| -> bool {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = ?1)",
                [CODE_CASE_INDEX],
                |row| row.get(0),
            )
            .unwrap()
        };
        let stored_expansions = |conn: &Connection| -> i64 {
            conn.query_row("SELECT COUNT(*) FROM value_set_expansions", [], |row| {
                row.get(0)
            })
            .unwrap()
        };
        let add_expansion = |conn: &Connection| {
            conn.execute_batch(
                "INSERT OR IGNORE INTO value_sets
                     (id, url, version, name, status, created_at, updated_at)
                 VALUES ('vs', 'http://example.org/vs', '1', 'n', 'active', 't', 't');
                 INSERT INTO value_set_expansions (value_set_id, system_url, code)
                 VALUES ('vs', 'http://example.org/ci', 'Alpha');",
            )
            .unwrap();
        };

        {
            let backend = SqliteTerminologyBackend::new(path).unwrap();
            let conn = backend.pool().get().unwrap();
            assert!(index_exists(&conn));
            seed(&conn, "ci", Some(false), &["Alpha"]);
            add_expansion(&conn);
            // As an older release left it.
            conn.execute_batch(&format!("DROP INDEX {CODE_CASE_INDEX}"))
                .unwrap();
        }
        {
            let backend = SqliteTerminologyBackend::new(path).unwrap();
            let conn = backend.pool().get().unwrap();
            assert!(index_exists(&conn));
            assert_eq!(stored_expansions(&conn), 0, "computed under the old rule");
            assert_eq!(
                stored_spelling(&conn, "ci", "ALPHA").unwrap().as_deref(),
                Some("Alpha")
            );
            add_expansion(&conn);
        }
        {
            let backend = SqliteTerminologyBackend::new(path).unwrap();
            let conn = backend.pool().get().unwrap();
            assert!(index_exists(&conn));
            assert_eq!(stored_expansions(&conn), 1, "nothing is dropped again");
        }
    }

    /// UCUM as an earlier release imported it has no `caseSensitive`; it is
    /// case sensitive all the same.
    #[test]
    fn a_code_system_known_to_be_case_sensitive_needs_no_statement() {
        let backend = SqliteTerminologyBackend::in_memory().unwrap();
        let conn = backend.pool().get().unwrap();
        conn.execute(
            "INSERT INTO code_systems
                 (id, url, version, name, status, content, resource_json, created_at, updated_at)
             VALUES ('ucum', 'http://unitsofmeasure.org', '1', 'n', 'active', 'complete',
                     '{\"resourceType\":\"CodeSystem\"}', 't', 't')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO concepts (system_id, code, display) VALUES ('ucum', 'mm', 'mm')",
            [],
        )
        .unwrap();
        assert!(!is_case_insensitive(&conn, "ucum"));
        assert_eq!(stored_spelling(&conn, "ucum", "MM").unwrap(), None);
    }
}
