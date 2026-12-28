//! PostgreSQL side of [`crate::backends::supplement_filters`]: the stored
//! supplements that declare properties, what stored value sets ask for, and
//! the codes a supplement selects for one filter. Mirrors
//! `sqlite/supplement_filters.rs`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::{PostgresTerminologyBackend, code_case, error_chain};
use crate::backends::compose_budget::RowBudget;
use crate::backends::supplement_filters::{
    self, MAX_PROPERTY_SUPPLEMENTS, MAX_SUPPLEMENT_FILTER_CODES, MarkedFilter, PropertySupplement,
    PropertySupplements, Scope, SharedPropertySupplements, SupplementSet, Test, asked_for_in,
    too_many_codes, too_many_values,
};
use crate::error::HtsError;
use crate::traits::SupplementInfo;

fn storage(e: tokio_postgres::Error) -> HtsError {
    HtsError::StorageError(error_chain(&e))
}

impl PostgresTerminologyBackend {
    /// The stored supplements that declare properties. One statement the
    /// first time; after that the list comes from memory until terminology
    /// content is written (`invalidate_caches`).
    pub(super) async fn property_supplements(
        &self,
        client: &tokio_postgres::Client,
    ) -> Result<SharedPropertySupplements, HtsError> {
        if let Some(known) = self
            .property_supplements_cache
            .read()
            .ok()
            .and_then(|cached| cached.clone())
        {
            return Ok(known);
        }
        let loaded = Arc::new(load(client).await?);
        if let Ok(mut cache) = self.property_supplements_cache.write() {
            *cache = Some(Arc::clone(&loaded));
        }
        Ok(loaded)
    }
}

/// Read the supplements that declare properties; rows of one URL come in
/// the server's order of preference.
///
/// That order asks whether a row has concepts, which only matters between
/// rows of one URL, so only those are asked. And it is asked in a form that
/// reads one entry of the index on `(system_id, code)` whatever the planner
/// expects: with statistics older than an import of many supplements, a
/// plain `EXISTS` became a scan of `concepts` for each of them (#4320).
async fn load(client: &tokio_postgres::Client) -> Result<PropertySupplements, HtsError> {
    let sql = format!(
        "WITH declaring AS MATERIALIZED ( \
         SELECT id, url, version, content, authority_rank, \
                resource_json->>'supplements' AS supplements, \
                resource_json->>'caseSensitive' AS case_sensitive, \
                resource_json->'property' AS properties, \
                (use_refusal IS NULL OR use_refusal = '') \
                AND resource_json @> jsonb_build_object('extension', jsonb_build_array( \
                        jsonb_build_object('url', $1::text, 'valueBoolean', true))) \
                AS usable_and_global, \
                COUNT(*) OVER (PARTITION BY url) AS rows_of_url \
         FROM code_systems \
         WHERE content = 'supplement' \
           AND jsonb_typeof(resource_json->'property') = 'array' \
           AND jsonb_array_length(resource_json->'property') > 0) \
         SELECT id, url, version, supplements, case_sensitive, properties, \
                usable_and_global \
         FROM declaring \
         ORDER BY url, {} \
         LIMIT {}",
        crate::backends::cs_precedence_order_by_where(
            "declaring",
            "(CASE WHEN declaring.rows_of_url = 1 THEN TRUE ELSE \
                (SELECT TRUE FROM concepts hc WHERE hc.system_id = declaring.id \
                 ORDER BY hc.code LIMIT 1) END)",
        ),
        MAX_PROPERTY_SUPPLEMENTS + 1
    );
    let mut rows = client
        .query(&sql, &[&crate::traits::SUPPLEMENT_GLOBAL_EXTENSION_URL])
        .await
        .map_err(storage)?;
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
    for row in rows {
        let Some(target) = row.get::<_, Option<String>>(3) else {
            continue;
        };
        let url: String = row.get(1);
        let version: Option<String> = row.get(2);
        let properties: Vec<String> = row
            .get::<_, Option<serde_json::Value>>(5)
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
        let mut info = SupplementInfo::from_canonical(&target, &url, version.as_deref());
        let case_sensitive = match row.get::<_, Option<String>>(4).as_deref() {
            Some("true") => Some(true),
            Some("false") => Some(false),
            _ => None,
        };
        if let Some(case_sensitive) = case_sensitive {
            let code_system_states = match stated_by_target.get(&target) {
                Some(states) => *states,
                None => {
                    let states = code_case::supplemented_case_sensitive(client, &target).await;
                    stated_by_target.insert(target.clone(), states);
                    states
                }
            };
            if let Some(states) = code_system_states {
                info = info.with_case_sensitivity(Some(case_sensitive), states);
            }
        }
        found.push(PropertySupplement {
            system_id: row.get(0),
            info,
            global: row.get::<_, Option<bool>>(6).unwrap_or(false),
            properties,
        });
    }
    Ok(PropertySupplements::new(found))
}

/// What one walk down the references of a compose knows about the
/// supplements whose property values its filters read. The PostgreSQL
/// counterpart of SQLite's `SupplementWalk`.
#[derive(Default)]
pub(super) struct SupplementWalk {
    /// The stored supplements that declare properties; `None` when there
    /// are none, and then filters are evaluated as if supplements did not
    /// exist.
    catalog: Option<SharedPropertySupplements>,
    /// The supplements asked for where the walk is: the request's, and
    /// those of the value sets entered on the way.
    pub(super) scope: Scope,
    /// What stored value sets ask for, by storage id, once read.
    asked_by: HashMap<String, Vec<String>>,
    /// Set once a filter was evaluated over a supplement.
    applied: bool,
}

impl SupplementWalk {
    /// For a request that asks for `use_supplements` (`useSupplement`).
    pub(super) fn of_request(
        catalog: SharedPropertySupplements,
        use_supplements: &[String],
    ) -> Self {
        Self {
            catalog: (!catalog.is_empty()).then_some(catalog),
            scope: Scope::of_request(use_supplements),
            ..Default::default()
        }
    }

    /// False when no stored supplement declares a property.
    pub(super) fn active(&self) -> bool {
        self.catalog.is_some()
    }

    /// True once a filter was evaluated over a supplement. The codes then
    /// depend on that supplement and on who asked for it, so they are not
    /// kept in a cache that is keyed by the value set alone.
    pub(super) fn applied(&self) -> bool {
        self.applied
    }

    fn asked(&self) -> bool {
        self.catalog
            .as_deref()
            .is_some_and(|catalog| !catalog.asked_in(&self.scope).is_empty())
    }

    /// Read what the stored value sets entered so far ask for: one
    /// statement for those not read before in this request.
    async fn settle(&mut self, client: &tokio_postgres::Client) -> Result<(), HtsError> {
        if self.scope.unread().is_empty() {
            return Ok(());
        }
        let missing: Vec<String> = self
            .scope
            .unread()
            .iter()
            .filter(|id| !self.asked_by.contains_key(*id))
            .cloned()
            .collect();
        if !missing.is_empty() {
            let rows = client
                .query(
                    "SELECT id, resource_json->'extension', \
                            resource_json->'compose'->'extension' FROM value_sets \
                     WHERE id = ANY($1::text[])",
                    &[&missing],
                )
                .await
                .map_err(storage)?;
            for id in missing {
                self.asked_by.entry(id).or_default();
            }
            for row in rows {
                self.asked_by
                    .insert(row.get(0), asked_for_in(row.get(1), row.get(2)));
            }
        }
        let asked: Vec<String> = self
            .scope
            .unread()
            .iter()
            .filter_map(|id| self.asked_by.get(id))
            .flatten()
            .cloned()
            .collect();
        self.scope.read(asked.iter().map(String::as_str));
        Ok(())
    }

    /// The supplements asked for where the walk is, when `needed` (an empty
    /// set otherwise, and then nothing is read).
    pub(super) async fn asked_here(
        &mut self,
        client: &tokio_postgres::Client,
        needed: bool,
    ) -> Result<SupplementSet, HtsError> {
        let Some(catalog) = self.catalog.clone().filter(|_| needed) else {
            return Ok(SupplementSet::default());
        };
        self.settle(client).await?;
        Ok(catalog.asked_in(&self.scope))
    }

    /// Mark the filters of `compose` that read supplements in scope (and
    /// remove marks that arrived with it). True when one was marked. `budget`
    /// learns which supplements the filters would read if asked for.
    pub(super) async fn mark(
        &mut self,
        client: &tokio_postgres::Client,
        compose: &mut serde_json::Value,
        budget: &RowBudget,
    ) -> Result<bool, HtsError> {
        let Some(catalog) = self.catalog.clone() else {
            supplement_filters::unmark(compose);
            return Ok(false);
        };
        if !catalog.has_candidates(compose) {
            supplement_filters::unmark(compose);
            return Ok(false);
        }
        budget.note_supplements(&catalog.read_if_asked(compose));
        self.settle(client).await?;
        let marked = supplement_filters::mark(compose, &catalog, &self.scope);
        self.applied |= marked;
        Ok(marked)
    }

    /// Whether the codes of the value set a request names depend on
    /// supplements in a way the stored expansion does not record, so that
    /// it is neither read nor written: one of its own filters reads a
    /// supplement, or it imports value sets while a supplement that declares
    /// properties is asked for (the request's apply to the imports too).
    ///
    /// Reads nothing when no stored supplement declares a property.
    pub(super) async fn bypasses_stored_expansion(
        &mut self,
        client: &tokio_postgres::Client,
        compose: &serde_json::Value,
    ) -> Result<bool, HtsError> {
        let Some(catalog) = self.catalog.clone() else {
            return Ok(false);
        };
        if catalog.has_candidates(compose) {
            self.settle(client).await?;
            let mut probe = compose.clone();
            if supplement_filters::mark(&mut probe, &catalog, &self.scope) {
                return Ok(true);
            }
        }
        let imports = ["include", "exclude"].iter().any(|key| {
            compose[*key].as_array().is_some_and(|clauses| {
                clauses
                    .iter()
                    .any(|clause| clause["valueSet"].as_array().is_some_and(|a| !a.is_empty()))
            })
        });
        Ok(imports && self.asked())
    }
}

/// The codes of the code system `system_id` for which the supplements of
/// `marked` have a value of its property that passes `test`, in the code
/// system's spelling. A code the code system does not have may be among
/// them; [`concepts`] leaves it out.
///
/// At most three statements, each over the supplements' rows for the
/// property alone; fails for more than [`MAX_SUPPLEMENT_FILTER_CODES`]
/// codes.
pub(super) async fn supplement_codes(
    client: &tokio_postgres::Client,
    system_id: &str,
    marked: &MarkedFilter,
    test: &Test,
) -> Result<HashSet<String>, HtsError> {
    let version: Option<String> = if marked.needs_version() {
        client
            .query_opt(
                "SELECT version FROM code_systems WHERE id = $1",
                &[&system_id],
            )
            .await
            .map_err(storage)?
            .and_then(|row| row.get::<_, Option<String>>(0))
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
    let property = marked.property();
    let limit = (MAX_SUPPLEMENT_FILTER_CODES + 1) as i64;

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
            // Driven by `(property, value, concept_id)`, as the code
            // system's own `=` filter is.
            client
                .query(
                    "SELECT DISTINCT c.code \
                       FROM concept_properties cp \
                       JOIN concepts c ON c.id = cp.concept_id \
                      WHERE cp.property = $1 \
                        AND cp.value = ANY($2::text[]) \
                        AND c.system_id = ANY($3::text[]) \
                      LIMIT $4",
                    &[&property, &values, &supplements, &limit],
                )
                .await
                .map_err(storage)?
                .into_iter()
                .map(|row| row.get(0))
                .collect()
        }
        Test::Exists => client
            .query(
                "SELECT DISTINCT c.code FROM concepts c \
                  WHERE c.system_id = ANY($2::text[]) \
                    AND EXISTS (SELECT 1 FROM concept_properties cp \
                                 WHERE cp.concept_id = c.id AND cp.property = $1) \
                  LIMIT $3",
                &[&property, &supplements, &limit],
            )
            .await
            .map_err(storage)?
            .into_iter()
            .map(|row| row.get(0))
            .collect(),
        Test::Regex(pattern) => {
            let regex = crate::backends::regex_filter::compile(pattern)?;
            // One row per value. Every value is matched, so the values
            // bound the work: more of them than the limit on codes is
            // refused, whatever number would match. The same rule as
            // SQLite.
            let rows = client
                .query(
                    "SELECT c.code, cp.value FROM concepts c \
                       JOIN concept_properties cp \
                         ON cp.concept_id = c.id AND cp.property = $1 \
                      WHERE c.system_id = ANY($2::text[]) \
                      LIMIT $3",
                    &[&property, &supplements, &limit],
                )
                .await
                .map_err(storage)?;
            if rows.len() > MAX_SUPPLEMENT_FILTER_CODES {
                return Err(too_many_values(property));
            }
            crate::backends::request_scope::request_blocking(move || {
                let mut matched: HashSet<String> = HashSet::new();
                for row in &rows {
                    crate::backends::request_scope::check()?;
                    if crate::backends::regex_filter::is_match(&regex, row.get::<_, &str>(1))? {
                        matched.insert(row.get(0));
                    }
                }
                Ok::<_, HtsError>(matched.into_iter().collect::<Vec<String>>())
            })
            .await
            .map_err(|e| HtsError::Internal(format!("Blocking task error: {e}")))??
        }
    };
    if codes.len() > MAX_SUPPLEMENT_FILTER_CODES {
        return Err(too_many_codes(property));
    }

    // A supplement of a code system that is not case sensitive may write a
    // code in another case than the code system stores it.
    let spellings = {
        let written: Vec<&str> = codes.iter().map(String::as_str).collect();
        code_case::system_spellings(client, None, system_id, &written).await?
    };
    Ok(codes
        .into_iter()
        .map(|code| spellings.get(&code).cloned().unwrap_or(code))
        .collect())
}

/// The concepts of `system_id` among `codes`, with their displays, ordered
/// by code. One statement.
pub(super) async fn concepts(
    client: &tokio_postgres::Client,
    system_id: &str,
    codes: &[&str],
) -> Result<Vec<(String, Option<String>)>, HtsError> {
    if codes.is_empty() {
        return Ok(Vec::new());
    }
    Ok(client
        .query(
            "SELECT code, display FROM concepts \
              WHERE system_id = $1 AND code = ANY($2::text[]) \
              ORDER BY code",
            &[&system_id, &codes],
        )
        .await
        .map_err(storage)?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect())
}
