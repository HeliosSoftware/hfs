//! Stored spellings of codes in code systems that are not case sensitive
//! (PostgreSQL). The rules are in [`crate::backends::code_case`]; the SQLite
//! twin is `backends/sqlite/code_case.rs`.
//!
//! Nothing here runs for a code that is found as written.

use std::collections::HashMap;
use std::sync::RwLock;

use serde_json::Value;
use tokio_postgres::GenericClient;

use super::error_chain;
use crate::backends::code_case::{self, SupplementSpellings};
use crate::error::HtsError;

/// What one backend instance knows about the case sensitivity of its stored
/// code systems: `system_id` → whether codes that differ by case are one code
/// there. Cleared with every other cache
/// ([`crate::traits::TerminologyCaches::invalidate_caches`]).
///
/// It belongs to the backend instance, not to the process: two databases may
/// store different code systems under one id.
#[derive(Default)]
pub(crate) struct CaseFlags {
    by_id: RwLock<HashMap<String, bool>>,
    /// Code system URL → whether any stored version of it is not case
    /// sensitive.
    by_url: RwLock<HashMap<String, bool>>,
}

/// Entries kept per map before it starts over. An entry is one stored code
/// system, so only a server with more code systems than this re-reads any.
const CASE_FLAGS_MAX: usize = 8192;

impl CaseFlags {
    pub(crate) fn clear(&self) {
        for map in [&self.by_id, &self.by_url] {
            if let Ok(mut guard) = map.write() {
                guard.clear();
            }
        }
    }

    fn get(map: &RwLock<HashMap<String, bool>>, key: &str) -> Option<bool> {
        map.read().ok()?.get(key).copied()
    }

    fn put(map: &RwLock<HashMap<String, bool>>, key: &str, value: bool) {
        if let Ok(mut guard) = map.write() {
            if guard.len() >= CASE_FLAGS_MAX {
                guard.clear();
            }
            guard.insert(key.to_owned(), value);
        }
    }
}

/// `caseSensitive` as `resource_json->>'caseSensitive'` returns it.
pub(super) fn stated(value: Option<String>) -> Option<bool> {
    match value.as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    }
}

/// `caseSensitive` of the code system a supplement supplements: `None` when
/// that code system is not stored, `Some(stated)` when it is.
pub(super) async fn supplemented_case_sensitive<C: GenericClient>(
    client: &C,
    supplements: &str,
) -> Option<Option<bool>> {
    let (url, version) = match supplements.split_once('|') {
        Some((url, version)) if !version.is_empty() => (url, Some(version)),
        Some((url, _)) => (url, None),
        None => (supplements, None),
    };
    let sql = format!(
        "SELECT resource_json->>'caseSensitive' FROM code_systems \
         WHERE url = $1 AND content <> 'supplement' \
           AND ($2::text IS NULL OR version = $2) \
         ORDER BY {} LIMIT 1",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    let read = async |version: Option<&str>| {
        client
            .query_opt(&sql, &[&url, &version])
            .await
            .ok()
            .flatten()
            .map(|row| code_case::stated_or_known(url, stated(row.get::<_, Option<String>>(0))))
    };
    // A pinned version that is not stored: the supplement does not apply
    // (that is reported elsewhere); the case rule of the code system as
    // stored is the best answer here.
    match read(version).await {
        Some(found) => Some(found),
        None if version.is_some() => read(None).await,
        None => None,
    }
}

/// Whether codes that differ only by case are one code in the stored code
/// system `system_id`.
///
/// A supplement has the case sensitivity of the code system it supplements,
/// whatever it states itself. `false` for a row that cannot be read. With
/// `flags`, the answer is remembered.
pub(super) async fn is_case_insensitive<C: GenericClient>(
    client: &C,
    flags: Option<&CaseFlags>,
    system_id: &str,
) -> bool {
    if let Some(known) = flags.and_then(|f| CaseFlags::get(&f.by_id, system_id)) {
        return known;
    }
    let Some(row) = client
        .query_opt(
            "SELECT content, resource_json->>'caseSensitive', resource_json->>'supplements', \
                    url \
             FROM code_systems WHERE id = $1",
            &[&system_id],
        )
        .await
        .ok()
        .flatten()
    else {
        return false;
    };
    let content: Option<String> = row.get(0);
    let url: String = row.get(3);
    let own = code_case::stated_or_known(&url, stated(row.get::<_, Option<String>>(1)));
    let supplements: Option<String> = row.get(2);
    let effective = match supplements.filter(|_| content.as_deref() == Some("supplement")) {
        Some(target) => supplemented_case_sensitive(client, &target)
            .await
            .unwrap_or(own),
        None => own,
    };
    let insensitive = code_case::is_case_insensitive(effective);
    if let Some(flags) = flags {
        CaseFlags::put(&flags.by_id, system_id, insensitive);
    }
    insensitive
}

/// Whether a stored version of the code system `url` is not case sensitive.
/// `false` for a URL that is not stored.
pub(super) async fn url_is_case_insensitive(
    client: &tokio_postgres::Client,
    flags: &CaseFlags,
    url: &str,
) -> bool {
    if let Some(known) = CaseFlags::get(&flags.by_url, url) {
        return known;
    }
    let Ok(rows) = client
        .query(
            "SELECT DISTINCT resource_json->>'caseSensitive' FROM code_systems WHERE url = $1",
            &[&url],
        )
        .await
    else {
        return false;
    };
    let insensitive = rows.iter().any(|row| {
        code_case::is_case_insensitive(code_case::stated_or_known(
            url,
            stated(row.get::<_, Option<String>>(0)),
        ))
    });
    CaseFlags::put(&flags.by_url, url, insensitive);
    insensitive
}

fn storage(e: tokio_postgres::Error) -> HtsError {
    HtsError::StorageError(error_chain(&e))
}

/// The stored codes of `system_id` that are the same code as one of `codes`
/// when case is ignored.
///
/// With `as_written`, the codes stored exactly as written are part of the
/// answer. Without it (the caller already looked for them as written) only
/// other spellings are looked for.
///
/// One statement, two index probes, see the module docs of
/// [`crate::backends::code_case`]: the unique `(system_id, code)` index for
/// the lower-case forms, and the partial index [`super::schema::CODE_CASE_INDEX`] for stored
/// codes with an upper-case letter. The `COLLATE "C"` terms are those of the
/// index: `lower()` under the C collation folds ASCII letters only, whatever
/// the locale of the database.
async fn stored_codes_like<C: GenericClient>(
    client: &C,
    system_id: &str,
    codes: &[&str],
    as_written: bool,
) -> Result<Vec<String>, HtsError> {
    if codes.is_empty() {
        return Ok(Vec::new());
    }
    let mut exact: Vec<String> = code_case::lower_case_probes(codes);
    if as_written {
        exact.extend(codes.iter().map(|c| (*c).to_owned()));
        exact.sort_unstable();
        exact.dedup();
    }
    let mut folded: Vec<String> = codes
        .iter()
        .map(|c| code_case::fold(c).into_owned())
        .collect();
    folded.sort_unstable();
    folded.dedup();
    let rows = client
        .query(
            super::schema::CODE_CASE_PROBE_SQL,
            &[&system_id, &exact, &folded],
        )
        .await
        .map_err(storage)?;
    Ok(rows.into_iter().map(|row| row.get(0)).collect())
}

/// The spelling `system_id` stores `code` under, for a code that was looked
/// for as written and not found. `None` when the code system is case
/// sensitive or has no such code in any case.
pub(super) async fn stored_spelling(
    client: &tokio_postgres::Client,
    flags: Option<&CaseFlags>,
    system_id: &str,
    code: &str,
) -> Result<Option<String>, HtsError> {
    if !code_case::can_differ_by_case(code) || !is_case_insensitive(client, flags, system_id).await
    {
        return Ok(None);
    }
    let stored = stored_codes_like(client, system_id, &[code], false).await?;
    Ok(code_case::stored_spelling(code, stored.iter().map(String::as_str)).map(str::to_owned))
}

/// The spelling `system_id` stores `code` under, for a code that has not
/// been looked for yet: the code as written when it is stored that way,
/// otherwise as [`stored_spelling`]. `case_insensitive` is what the caller
/// knows about the code system ([`is_case_insensitive`]).
pub(super) async fn spelling_of<C: GenericClient>(
    client: &C,
    system_id: &str,
    code: &str,
    case_insensitive: bool,
) -> Result<Option<String>, HtsError> {
    if !case_insensitive || !code_case::can_differ_by_case(code) {
        return Ok(None);
    }
    let stored = stored_codes_like(client, system_id, &[code], true).await?;
    Ok(code_case::stored_spelling(code, stored.iter().map(String::as_str)).map(str::to_owned))
}

/// [`stored_spelling`] over every stored version of the code system `url`,
/// for the helpers that look a code up by URL: the spelling of the first
/// version, in the server's order of preference, that is not case sensitive
/// and has the code. Storage errors read as "no other spelling".
///
/// One statement (the same two index probes, for every version of the URL),
/// so that a code that is simply not there costs a case sensitive code system
/// one read.
pub(super) async fn stored_spelling_in_url(
    client: &tokio_postgres::Client,
    url: &str,
    code: &str,
) -> Option<String> {
    if !code_case::can_differ_by_case(code) {
        return None;
    }
    let folded = code_case::fold(code).into_owned();
    let sql = format!(
        "SELECT s.id, s.content, s.resource_json->>'caseSensitive', m.code \
           FROM code_systems s \
           JOIN LATERAL ( \
                SELECT c.code FROM concepts c \
                 WHERE c.system_id = s.id AND c.code = $2 \
                UNION \
                SELECT c.code FROM concepts c \
                 WHERE c.system_id = s.id \
                   AND c.code COLLATE \"C\" <> lower(c.code COLLATE \"C\") \
                   AND lower(c.code COLLATE \"C\") = $2 \
           ) m ON true \
          WHERE s.url = $1 \
          ORDER BY {}",
        crate::backends::cs_precedence_order_by("s")
    );
    let rows = client.query(&sql, &[&url, &folded]).await.ok()?;
    // Rows of one code system version are adjacent: the first version that
    // is not case sensitive answers.
    let mut index = 0;
    while index < rows.len() {
        let id: String = rows[index].get(0);
        let mut codes: Vec<String> = Vec::new();
        let start = index;
        while index < rows.len() && rows[index].get::<_, String>(0) == id {
            codes.push(rows[index].get(3));
            index += 1;
        }
        let content: Option<String> = rows[start].get(1);
        let insensitive = if content.as_deref() == Some("supplement") {
            is_case_insensitive(client, None, &id).await
        } else {
            code_case::is_case_insensitive(code_case::stated_or_known(
                url,
                stated(rows[start].get::<_, Option<String>>(2)),
            ))
        };
        if !insensitive {
            continue;
        }
        if let Some(stored) = code_case::stored_spelling(code, codes.iter().map(String::as_str)) {
            return Some(stored.to_owned());
        }
    }
    None
}

/// The spelling the stored version `version` of the code system `url` has
/// `code` under, when it is not there as written.
pub(super) async fn stored_spelling_at_version(
    client: &tokio_postgres::Client,
    url: &str,
    version: &str,
    code: &str,
) -> Option<String> {
    if !code_case::can_differ_by_case(code) {
        return None;
    }
    let row = client
        .query_opt(
            "SELECT id FROM code_systems WHERE url = $1 AND version = $2 LIMIT 1",
            &[&url, &version],
        )
        .await
        .ok()
        .flatten()?;
    let id: String = row.get(0);
    let any_case = is_case_insensitive(client, None, &id).await;
    spelling_of(client, &id, code, any_case)
        .await
        .ok()
        .flatten()
}

/// The stored spellings of the codes an include or exclude `clause` writes
/// in another case than the code system `system_id` stores them. Empty when
/// there is nothing to rewrite: no statement for a clause over codes without
/// letters, one for a case sensitive code system.
///
/// `case_sensitive` is `Some(CodeSystem.caseSensitive)` when the caller has
/// read it already (for a code system that is not a supplement), which saves
/// the statement that reads it.
pub(super) async fn clause_spellings(
    client: &tokio_postgres::Client,
    system_id: &str,
    clause: &Value,
    case_sensitive: Option<Option<bool>>,
) -> Result<HashMap<String, String>, HtsError> {
    let codes = code_case::clause_codes_once(clause);
    if codes.is_empty() {
        return Ok(HashMap::new());
    }
    let insensitive = match case_sensitive {
        Some(stated) => code_case::is_case_insensitive(stated),
        None => is_case_insensitive(client, None, system_id).await,
    };
    if !insensitive {
        return Ok(HashMap::new());
    }
    let stored = stored_codes_like(client, system_id, &codes, true).await?;
    Ok(code_case::respell(&codes, &stored))
}

/// Those of `codes` that the code system `system_id` stores in another case
/// than written, as they are written in `codes`. Empty for a case sensitive
/// code system. For codes that were looked for as written and not found; one
/// statement whatever the number of codes.
pub(super) async fn written_in_another_case(
    client: &tokio_postgres::Client,
    flags: &CaseFlags,
    system_id: &str,
    codes: &[&str],
) -> Result<Vec<String>, HtsError> {
    let codes: Vec<&str> = codes
        .iter()
        .copied()
        .filter(|code| code_case::can_differ_by_case(code))
        .collect();
    if codes.is_empty() || !is_case_insensitive(client, Some(flags), system_id).await {
        return Ok(Vec::new());
    }
    let stored = stored_codes_like(client, system_id, &codes, false).await?;
    Ok(code_case::respell(&codes, &stored).into_keys().collect())
}

/// The stored spellings of those of `codes` that the code system `system_id`
/// stores in another case than written. Empty for a case sensitive one.
pub(super) async fn system_spellings(
    client: &tokio_postgres::Client,
    flags: Option<&CaseFlags>,
    system_id: &str,
    codes: &[&str],
) -> Result<HashMap<String, String>, HtsError> {
    if !codes.iter().any(|c| code_case::can_differ_by_case(c))
        || !is_case_insensitive(client, flags, system_id).await
    {
        return Ok(HashMap::new());
    }
    let stored = stored_codes_like(client, system_id, codes, true).await?;
    Ok(code_case::respell(codes, &stored))
}

/// `clause` with its codes in the spelling of the code system `system_id`,
/// or `None` when it has them that way already. See [`clause_spellings`].
pub(super) async fn respelled_clause(
    client: &tokio_postgres::Client,
    system_id: &str,
    clause: &Value,
    case_sensitive: Option<Option<bool>>,
) -> Result<Option<Value>, HtsError> {
    let map = clause_spellings(client, system_id, clause, case_sensitive).await?;
    if map.is_empty() {
        return Ok(None);
    }
    let mut respelled = clause.clone();
    code_case::respell_clause(&mut respelled, &map);
    Ok(Some(respelled))
}

/// How the supplements of a code system that is not case sensitive spell the
/// `codes` a caller asks about. Only spellings that differ from the asked
/// code are listed, and only for supplements whose code system is not case
/// sensitive; a supplement of a case sensitive code system is matched as
/// written.
///
/// A caller adds the keys to the codes it queries and files what comes back
/// under the asked codes as well, see [`SupplementSpellings::under_asked`].
pub(super) async fn supplement_spellings(
    client: &tokio_postgres::Client,
    flags: &CaseFlags,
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
    let rows = client
        .query(
            "SELECT id FROM code_systems WHERE url = ANY($1::text[]) AND content = 'supplement'",
            &[&supplement_urls],
        )
        .await
        .map_err(storage)?;
    for row in rows {
        let system_id: String = row.get(0);
        if !is_case_insensitive(client, Some(flags), &system_id).await {
            continue;
        }
        let stored = stored_codes_like(client, &system_id, &asked, false).await?;
        // The usual supplement writes its codes as the code system does.
        if !stored.iter().any(|s| !asked.contains(&s.as_str())) {
            continue;
        }
        // Which concept each of these spellings is about is for the code
        // system to say.
        let Some(base_id) = supplemented_system_id(client, &system_id).await else {
            continue;
        };
        let mut codes: Vec<&str> = asked.clone();
        codes.extend(stored.iter().map(String::as_str));
        let base_codes = stored_codes_like(client, &base_id, &codes, true).await?;
        out.note(&asked, &stored, &base_codes);
    }
    Ok(out)
}

/// The storage id of the code system the stored supplement `supplement_id`
/// supplements, as [`supplemented_case_sensitive`] resolves it.
async fn supplemented_system_id(
    client: &tokio_postgres::Client,
    supplement_id: &str,
) -> Option<String> {
    let supplements: String = client
        .query_opt(
            "SELECT resource_json->>'supplements' FROM code_systems WHERE id = $1",
            &[&supplement_id],
        )
        .await
        .ok()
        .flatten()?
        .get::<_, Option<String>>(0)?;
    let (url, version) = match supplements.split_once('|') {
        Some((url, version)) if !version.is_empty() => (url, Some(version)),
        Some((url, _)) => (url, None),
        None => (supplements.as_str(), None),
    };
    let sql = format!(
        "SELECT id FROM code_systems \
         WHERE url = $1 AND content <> 'supplement' \
           AND ($2::text IS NULL OR version = $2) \
         ORDER BY {} LIMIT 1",
        crate::backends::cs_precedence_order_by("code_systems")
    );
    let read = async |version: Option<&str>| {
        client
            .query_opt(&sql, &[&url, &version])
            .await
            .ok()
            .flatten()
            .map(|row| row.get::<_, String>(0))
    };
    match read(version).await {
        Some(found) => Some(found),
        None if version.is_some() => read(None).await,
        None => None,
    }
}
