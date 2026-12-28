//! SQLite side of [`crate::backends::supplement_filters`]: the stored
//! supplements that declare properties, what stored value sets ask for, and
//! the codes a supplement selects for one filter.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension};

use super::SqliteTerminologyBackend;
use super::code_case;
use crate::backends::supplement_filters::{
    MAX_PROPERTY_SUPPLEMENTS, MAX_SUPPLEMENT_FILTER_CODES, MarkedFilter, PropertySupplement,
    PropertySupplements, SharedPropertySupplements, Test, asked_for_in, too_many_codes,
    too_many_values,
};
use crate::error::HtsError;
use crate::traits::SupplementInfo;
use crate::types::ExpansionContains;

fn storage(e: rusqlite::Error) -> HtsError {
    HtsError::StorageError(e.to_string())
}

impl SqliteTerminologyBackend {
    /// The stored supplements that declare properties, if the list is
    /// loaded. For the paths that answer without a connection.
    pub(super) fn known_property_supplements(&self) -> Option<SharedPropertySupplements> {
        self.property_supplements_cache
            .read()
            .ok()
            .and_then(|cached| cached.clone())
    }

    /// The stored supplements that declare properties. One statement the
    /// first time; after that the list comes from memory until terminology
    /// content is written (`invalidate_caches`).
    pub(super) fn property_supplements(
        &self,
        conn: &Connection,
    ) -> Result<SharedPropertySupplements, HtsError> {
        if let Some(known) = self.known_property_supplements() {
            return Ok(known);
        }
        let loaded = Arc::new(load(conn)?);
        if let Ok(mut cache) = self.property_supplements_cache.write() {
            *cache = Some(Arc::clone(&loaded));
        }
        Ok(loaded)
    }
}

/// Read the supplements that declare properties. `content = 'supplement'`
/// is tested first, so `resource_json` is only parsed for supplements; rows
/// of one URL come in the server's order of preference.
fn load(conn: &Connection) -> Result<PropertySupplements, HtsError> {
    let sql = format!(
        "SELECT id, url, version, \
                json_extract(resource_json, '$.supplements'), \
                json_extract(resource_json, '$.caseSensitive'), \
                json_extract(resource_json, '$.property'), \
                (use_refusal IS NULL OR use_refusal = '') AND EXISTS ( \
                    SELECT 1 FROM json_each(code_systems.resource_json, '$.extension') e \
                    WHERE json_extract(e.value, '$.url') = ?1 \
                      AND json_extract(e.value, '$.valueBoolean') = 1) \
         FROM code_systems \
         WHERE content = 'supplement' \
           AND json_array_length(resource_json, '$.property') > 0 \
         ORDER BY url, {} \
         LIMIT {}",
        crate::backends::cs_precedence_order_by("code_systems"),
        MAX_PROPERTY_SUPPLEMENTS + 1
    );
    type Row = (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<bool>,
        Option<String>,
        bool,
    );
    let mut stmt = conn.prepare_cached(&sql).map_err(storage)?;
    let mut rows: Vec<Row> = stmt
        .query_map(
            rusqlite::params![crate::traits::SUPPLEMENT_GLOBAL_EXTENSION_URL],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get::<_, Option<bool>>(4).unwrap_or(None),
                    row.get(5)?,
                    row.get::<_, Option<bool>>(6)?.unwrap_or(false),
                ))
            },
        )
        .map_err(storage)?
        .collect::<rusqlite::Result<_>>()
        .map_err(storage)?;
    drop(stmt);
    if rows.len() > MAX_PROPERTY_SUPPLEMENTS {
        rows.truncate(MAX_PROPERTY_SUPPLEMENTS);
        tracing::warn!(
            limit = MAX_PROPERTY_SUPPLEMENTS,
            "More CodeSystem supplements declare properties than the server keeps track of; \
             compose filters do not read the rest"
        );
    }
    let mut found: Vec<PropertySupplement> = Vec::with_capacity(rows.len());
    // `caseSensitive` of the supplemented code systems, read once for each:
    // many supplements of one code system cost one statement.
    let mut stated_by_target: HashMap<String, Option<Option<bool>>> = HashMap::new();
    for (system_id, url, version, target, case_sensitive, properties, global) in rows {
        let Some(target) = target else { continue };
        let properties: Vec<String> = properties
            .and_then(|json| serde_json::from_str::<serde_json::Value>(&json).ok())
            .and_then(|declared| {
                declared.as_array().map(|declared| {
                    declared
                        .iter()
                        .filter_map(|p| p.get("code").and_then(|c| c.as_str()))
                        .map(str::to_string)
                        .collect()
                })
            })
            .unwrap_or_default();
        found.push(PropertySupplement {
            system_id,
            info: {
                let info = SupplementInfo::from_canonical(&target, &url, version.as_deref());
                let code_system_states = case_sensitive.and_then(|_| {
                    *stated_by_target
                        .entry(target.clone())
                        .or_insert_with(|| code_case::supplemented_case_sensitive(conn, &target))
                });
                match code_system_states {
                    Some(states) => info.with_case_sensitivity(case_sensitive, states),
                    None => info,
                }
            },
            global,
            properties,
        });
    }
    Ok(PropertySupplements::new(found))
}

/// The supplements each of the stored value sets `value_set_ids` asks for
/// with `valueset-supplement`, as canonicals, by storage id. One statement.
pub(super) fn asked_by_value_sets(
    conn: &Connection,
    value_set_ids: &[String],
) -> Result<HashMap<String, Vec<String>>, HtsError> {
    if value_set_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let ids = serde_json::Value::from(value_set_ids.to_vec()).to_string();
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, json_extract(resource_json, '$.extension'), \
                    json_extract(resource_json, '$.compose.extension') FROM value_sets \
             WHERE id IN (SELECT value FROM json_each(?1))",
        )
        .map_err(storage)?;
    let rows = stmt
        .query_map([ids], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(storage)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage)?;
    let parsed = |json: Option<String>| json.and_then(|json| serde_json::from_str(&json).ok());
    Ok(rows
        .into_iter()
        .map(|(id, extensions, compose_extensions)| {
            let asked = asked_for_in(parsed(extensions), parsed(compose_extensions));
            (id, asked)
        })
        .collect())
}

/// The codes of the code system `system_id` for which the supplements of
/// `marked` have a value of its property that passes `test`, in the code
/// system's spelling. A code the code system does not have may be among
/// them; [`concepts`] leaves it out.
///
/// At most three statements, each over the supplements' rows for the
/// property alone; fails for more than [`MAX_SUPPLEMENT_FILTER_CODES`]
/// codes.
pub(super) fn supplement_codes(
    conn: &Connection,
    system_id: &str,
    marked: &MarkedFilter,
    test: &Test,
) -> Result<HashSet<String>, HtsError> {
    let version: Option<String> = if marked.needs_version() {
        conn.query_row(
            "SELECT version FROM code_systems WHERE id = ?1",
            [system_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(storage)?
        .flatten()
    } else {
        None
    };
    let supplements: Vec<&str> = marked
        .supplements
        .iter()
        .filter(|s| s.applies_to_version(version.as_deref()))
        .map(|s| s.system_id.as_str())
        .collect();
    if supplements.is_empty() {
        return Ok(HashSet::new());
    }
    let supplements = serde_json::Value::from(supplements).to_string();
    let property = marked.property();
    let limit = MAX_SUPPLEMENT_FILTER_CODES + 1;

    let codes: Vec<String> = match test {
        Test::Equals(_) | Test::In(_) => {
            let values: Vec<&str> = match test {
                Test::Equals(value) => vec![value.as_str()],
                Test::In(values) => values.iter().map(String::as_str).collect(),
                _ => unreachable!("matched above"),
            };
            if values.is_empty() {
                return Ok(HashSet::new());
            }
            let values = serde_json::Value::from(values).to_string();
            // Driven by `idx_concept_properties_value (property, value,
            // concept_id)`, as the code system's own `=` filter is.
            let sql = format!(
                "SELECT DISTINCT c.code \
                 FROM concept_properties cp \
                 JOIN concepts c ON c.id = cp.concept_id \
                 WHERE cp.property = ?1 \
                   AND cp.value IN (SELECT value FROM json_each(?2)) \
                   AND c.system_id IN (SELECT value FROM json_each(?3)) \
                 LIMIT {limit}"
            );
            let mut stmt = conn.prepare_cached(&sql).map_err(storage)?;
            stmt.query_map(rusqlite::params![property, values, supplements], |row| {
                row.get::<_, String>(0)
            })
            .map_err(storage)?
            .collect::<rusqlite::Result<_>>()
            .map_err(storage)?
        }
        Test::Exists => {
            // One index probe per concept of the supplements.
            let sql = format!(
                "SELECT DISTINCT c.code FROM concepts c \
                 WHERE c.system_id IN (SELECT value FROM json_each(?2)) \
                   AND EXISTS (SELECT 1 FROM concept_properties cp \
                               WHERE cp.concept_id = c.id AND cp.property = ?1) \
                 LIMIT {limit}"
            );
            let mut stmt = conn.prepare_cached(&sql).map_err(storage)?;
            stmt.query_map(rusqlite::params![property, supplements], |row| {
                row.get::<_, String>(0)
            })
            .map_err(storage)?
            .collect::<rusqlite::Result<_>>()
            .map_err(storage)?
        }
        Test::Regex(pattern) => {
            let regex = crate::backends::regex_filter::compile(pattern)?;
            // One row per value. Every value is matched, so the values
            // bound the work: more of them than the limit on codes is
            // refused, whatever number would match. The same rule as
            // PostgreSQL.
            let sql = format!(
                "SELECT c.code, cp.value FROM concepts c \
                 JOIN concept_properties cp ON cp.concept_id = c.id AND cp.property = ?1 \
                 WHERE c.system_id IN (SELECT value FROM json_each(?2)) \
                 LIMIT {limit}"
            );
            let mut stmt = conn.prepare_cached(&sql).map_err(storage)?;
            let mut rows = stmt
                .query(rusqlite::params![property, supplements])
                .map_err(storage)?;
            let mut values: Vec<(String, String)> = Vec::new();
            while let Some(row) = rows.next().map_err(storage)? {
                values.push((row.get(0).map_err(storage)?, row.get(1).map_err(storage)?));
            }
            if values.len() > MAX_SUPPLEMENT_FILTER_CODES {
                return Err(too_many_values(property));
            }
            let mut matched: HashSet<String> = HashSet::new();
            for (code, value) in values {
                super::request_scope::check()?;
                if crate::backends::regex_filter::is_match(&regex, &value)? {
                    matched.insert(code);
                }
            }
            matched.into_iter().collect()
        }
    };
    if codes.len() > MAX_SUPPLEMENT_FILTER_CODES {
        return Err(too_many_codes(property));
    }
    super::request_scope::check()?;

    // A supplement of a code system that is not case sensitive may write a
    // code in another case than the code system stores it.
    let spellings = {
        let written: Vec<&str> = codes.iter().map(String::as_str).collect();
        code_case::system_spellings(conn, system_id, &written)?
    };
    Ok(codes
        .into_iter()
        .map(|code| spellings.get(&code).cloned().unwrap_or(code))
        .collect())
}

/// The concepts of `system_id` among `codes`, ordered by code. One
/// statement, one index probe per code.
pub(super) fn concepts(
    conn: &Connection,
    system_url: &str,
    system_id: &str,
    codes: &[&str],
) -> Result<Vec<ExpansionContains>, HtsError> {
    if codes.is_empty() {
        return Ok(Vec::new());
    }
    let list = serde_json::Value::from(codes.to_vec()).to_string();
    let mut stmt = conn
        .prepare_cached(
            "SELECT code, display FROM concepts \
             WHERE system_id = ?1 AND code IN (SELECT value FROM json_each(?2)) \
             ORDER BY code",
        )
        .map_err(storage)?;
    let rows = stmt
        .query_map(rusqlite::params![system_id, list], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        })
        .map_err(storage)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage)?;
    Ok(rows
        .into_iter()
        .map(|(code, display)| ExpansionContains {
            system: system_url.to_owned(),
            version: None,
            code,
            display,
            is_abstract: None,
            inactive: None,
            designations: vec![],
            properties: vec![],
            extensions: vec![],
            contains: vec![],
        })
        .collect())
}
