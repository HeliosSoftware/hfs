//! Elasticsearch index schema and mapping definitions.
//!
//! Defines the index structure for FHIR resources in Elasticsearch.
//! Uses nested objects for search parameters to ensure correct multi-value matching.

use elasticsearch::indices::{
    IndicesCreateParts, IndicesExistsParts, IndicesGetMappingParts, IndicesGetSettingsParts,
    IndicesPutMappingParts, IndicesPutSettingsParts, IndicesPutTemplateParts, IndicesStatsParts,
};
use elasticsearch::params::Level;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

use crate::error::{BackendError, StorageResult};
use crate::search::IndexState;

use super::backend::ElasticsearchBackend;

/// Version of the index mapping built by `create_index_mapping`.
///
/// Every index HFS creates carries this number in its mapping `_meta` under
/// [`SCHEMA_VERSION_META_KEY`]. At startup, and the first time a process touches
/// an index in `ensure_index`, `reconcile_index_mappings` /
/// `reconcile_index` compare the stored number with this one and `PUT
/// _mapping` the current mapping onto any index that is behind. An index with
/// no marker predates the mechanism and counts as version `0`.
///
/// # When to bump
///
/// Bump this by one in the same commit as **any** edit to the `mappings` half
/// of `create_index_mapping`. Without the bump, existing indices never see
/// the change (#1335: `ignore_malformed` from #1314 reached new indices only).
/// Edits to the `settings` half do not need a bump: settings are not part of
/// `PUT _mapping`, and the dynamic ones have their own passes
/// (`raise_nested_objects_limit`, `apply_refresh_interval`).
///
/// # What a bump can and cannot deliver
///
/// Elasticsearch only accepts *additive* mapping changes on a live index.
/// Verified by hand against 7.17.29 and 8.15.0, which behave the same:
///
/// - **Applies in place:** a new field, a new sub-field (`fields`), `_meta`,
///   and these parameters of an existing field: `ignore_malformed` (including
///   on a date inside a `nested` object), `ignore_above`, `coerce`, `meta`.
///   It affects documents indexed from then on; nothing is re-indexed.
/// - **Rejected with a `400`** (`illegal_argument_exception` "Cannot update
///   parameter [...]" / "cannot be changed from type", `mapper_exception`):
///   a field's `type`, `format`, `analyzer`, `normalizer`, `null_value`,
///   `index`, `doc_values`, `store`, an object's `enabled`, and `object` ⇄
///   `nested`. Such a change needs a new index and a `$reindex`; a bump alone
///   only produces the error below for every existing index, on every start.
/// - A mapping that references a *new* analyzer or normalizer is rejected too
///   (`mapper_parsing_exception`): analysis settings are static.
///
/// Two properties of `PUT _mapping` shape the implementation. `_meta` is
/// **replaced**, not merged, so the marker is merged into whatever `_meta` an
/// index already has. And an updatable parameter that is *omitted* is reset to
/// its default, so an older build must never re-apply its mapping over a newer
/// one: an index whose stored version is at or above this one is left alone.
///
/// # Failure policy
///
/// Reconciliation never blocks startup and never fails a write. A failure is
/// logged at `error` with the index name and the server carries on with that
/// index on its old mapping.
///
/// # History
///
/// - `1` — first versioned mapping; delivers `ignore_malformed` on
///   `search_params.date.value` and `search_params.composite.date` (#1314) to
///   indices created before it.
/// - `2` — `search_params.date.end`, the end of the range a date value covers
///   (#1391). Documents indexed before it have no `end`, and a date search
///   compares against it for every prefix but `lt` and `sa`: they are not
///   found by those prefixes until a `$reindex`. A `Period` indexed before it
///   is still two independent points, so `lt` and `sa` are only right for
///   point values until then.
/// - `3` — `search_params.reference.reference_target`, the `Type/id` an
///   absolute `http(s)` reference points at (#2394). Documents indexed before
///   it lack the field, so a reference search or `_revinclude` does not match
///   their absolute references (`http://host/fhir/Patient/p1`) until a
///   `$reindex`; relative references are unaffected.
/// - `4` — `search_params.quantity.high` and `.canonical_high`, the upper end
///   of the interval a quantity row covers (#2602). A `Range` is indexed as
///   `[low, high]`; a `Quantity` or `Age` is a point (`high = value`).
///   Documents indexed before it have no `high`, and the quantity search
///   falls back to `value` for them, so `Quantity` and `Age` results do not
///   change; a stored `Range` produced no row at all and is not found until a
///   `$reindex`. Also `.range_high` and `.canonical_range_high`, written only
///   on a Range (`high != value`), which `ap` reads for the Ranges that start
///   below its window; a point or a pre-upgrade document is found by `value`
///   alone. Also `.sort_name`: a Range with `low != high` adds a second,
///   sort-only entry (`sort_name` and its upper bound as `value`, no `name`)
///   that a descending sort reads, so every sort reads `value` and no
///   document is rewritten on upgrade.
pub const SCHEMA_VERSION: u64 = 4;

/// The key, in an index mapping's `_meta`, that holds [`SCHEMA_VERSION`].
pub const SCHEMA_VERSION_META_KEY: &str = "hfs_schema_version";

/// Creates the index mapping for FHIR resources.
///
/// The mapping includes:
/// - Top-level metadata fields (resource_type, resource_id, version_id, etc.)
/// - `content`: raw FHIR JSON (stored but not indexed)
/// - `narrative_text`: extracted text from resource.text.div for `_text` search
/// - `content_text`: full resource string content for `_content` search
/// - `search_params`: nested fields for each search parameter type
pub fn create_index_mapping(config: &super::backend::ElasticsearchConfig) -> serde_json::Value {
    json!({
        "settings": {
            "number_of_shards": config.number_of_shards,
            "number_of_replicas": config.number_of_replicas,
            "index.max_result_window": config.max_result_window,
            "index.max_terms_count": config.max_terms_count,
            "index.mapping.nested_objects.limit": config.nested_objects_limit,
            "refresh_interval": config.refresh_interval,
            "analysis": {
                "normalizer": {
                    "lowercase_normalizer": {
                        "type": "custom",
                        "filter": ["lowercase"]
                    }
                }
            }
        },
        "mappings": {
            // Any edit below needs a `SCHEMA_VERSION` bump to reach existing
            // indices — see its docs.
            "_meta": { SCHEMA_VERSION_META_KEY: SCHEMA_VERSION },
            "properties": {
                // Metadata fields
                "resource_type": { "type": "keyword" },
                "resource_id": { "type": "keyword" },
                "tenant_id": { "type": "keyword" },
                "version_id": { "type": "keyword" },
                "last_updated": { "type": "date" },
                "fhir_version": { "type": "keyword" },
                "is_deleted": { "type": "boolean" },

                // `_contained` search: a doc extracted from a container's
                // `contained[]` entry is flagged `is_contained` and carries the
                // container's identity plus the contained resource's local id.
                // Its `resource_type`/`search_params` describe the contained
                // resource (so it lands in that type's index and matches normally).
                "is_contained": { "type": "boolean" },
                "container_type": { "type": "keyword" },
                "container_id": { "type": "keyword" },
                "contained_local_id": { "type": "keyword" },

                // Raw FHIR JSON - stored but not indexed
                "content": { "type": "object", "enabled": false },

                // Full-text search fields
                "narrative_text": {
                    "type": "text",
                    "analyzer": "standard"
                },
                "content_text": {
                    "type": "text",
                    "analyzer": "standard"
                },

                // Search parameter fields - all nested for correct multi-value matching
                "search_params": {
                    "properties": {
                        "string": {
                            "type": "nested",
                            "properties": {
                                "name": { "type": "keyword" },
                                "value": {
                                    "type": "text",
                                    "analyzer": "standard",
                                    "fields": {
                                        "keyword": {
                                            "type": "keyword"
                                        },
                                        "lowercase": {
                                            "type": "keyword",
                                            "normalizer": "lowercase_normalizer"
                                        }
                                    }
                                },
                                // Case- and accent-folded value (NFD + combining-mark
                                // stripping, computed by the writer) for accent-
                                // insensitive string search.
                                "folded": { "type": "keyword" }
                            }
                        },
                        "token": {
                            "type": "nested",
                            "properties": {
                                "name": { "type": "keyword" },
                                "system": { "type": "keyword" },
                                "code": { "type": "keyword" },
                                "display": {
                                    "type": "text",
                                    "analyzer": "standard",
                                    "fields": {
                                        "keyword": { "type": "keyword" }
                                    }
                                },
                                "identifier_type_system": { "type": "keyword" },
                                "identifier_type_code": { "type": "keyword" }
                            }
                        },
                        "date": {
                            "type": "nested",
                            "properties": {
                                "name": { "type": "keyword" },
                                // The writer only ever sends a complete UTC
                                // instant (`es_index_date`). `ignore_malformed`
                                // is the net under it: a value Elasticsearch
                                // cannot parse costs the document that one
                                // field instead of rejecting the whole
                                // document (#1314). Existing indices get it
                                // from the reconcile pass (#1335).
                                "value": {
                                    "type": "date",
                                    "format": "strict_date_optional_time||epoch_millis||yyyy||yyyy-MM||yyyy-MM-dd",
                                    "ignore_malformed": true
                                },
                                // Where the range the value covers ends
                                // (exclusive): one unit of its precision after
                                // `value` for a point, the end of a `Period`
                                // (#1391).
                                "end": {
                                    "type": "date",
                                    "format": "strict_date_optional_time||epoch_millis||yyyy||yyyy-MM||yyyy-MM-dd",
                                    "ignore_malformed": true
                                },
                                "precision": { "type": "keyword" }
                            }
                        },
                        "number": {
                            "type": "nested",
                            "properties": {
                                "name": { "type": "keyword" },
                                "value": { "type": "double" }
                            }
                        },
                        "quantity": {
                            "type": "nested",
                            "properties": {
                                "name": { "type": "keyword" },
                                // The interval a row covers, `[value, high]` (#2602):
                                // a point for a Quantity or Age, the bounds of a
                                // Range otherwise (an open side is a finite
                                // sentinel, ES cannot store ±Inf).
                                "value": { "type": "double" },
                                "high": { "type": "double" },
                                // Only on a proper Range (`high != value`): its
                                // upper end again, in a field no point has, so
                                // `ap` reads the Ranges alone (`range_high` for
                                // the raw unit, `canonical_range_high` for the
                                // UCUM-canonical one).
                                "range_high": { "type": "double" },
                                // Sort-only entries (no `name`, so no filter or
                                // `:missing` ever selects one): a Range's upper
                                // bound as an extra `value`, tagged with the
                                // parameter name here, for descending sorts.
                                "sort_name": { "type": "keyword" },
                                "unit": { "type": "keyword" },
                                "system": { "type": "keyword" },
                                "code": { "type": "keyword" },
                                // UCUM-canonical value/unit (computed by the writer)
                                // for unit-equivalent quantity search (g ⇄ mg).
                                "canonical_value": { "type": "double" },
                                "canonical_high": { "type": "double" },
                                "canonical_range_high": { "type": "double" },
                                "canonical_unit": { "type": "keyword" }
                            }
                        },
                        "reference": {
                            "type": "nested",
                            "properties": {
                                "name": { "type": "keyword" },
                                "reference": { "type": "keyword" },
                                "resource_type": { "type": "keyword" },
                                "resource_id": { "type": "keyword" },
                                // `Type/id` of an absolute http(s) reference (#2394).
                                "reference_target": { "type": "keyword" },
                                "display": { "type": "text" }
                            }
                        },
                        "uri": {
                            "type": "nested",
                            "properties": {
                                "name": { "type": "keyword" },
                                "value": {
                                    "type": "keyword",
                                    "fields": {
                                        "text": { "type": "text" }
                                    }
                                }
                            }
                        },
                        "composite": {
                            "type": "nested",
                            "properties": {
                                "name": { "type": "keyword" },
                                "group_id": { "type": "integer" },
                                // Component values stored inline (as arrays) so a
                                // single nested query matches all components of the
                                // same composite instance.
                                "token_system": { "type": "keyword" },
                                "token_code": { "type": "keyword" },
                                "string": {
                                    "type": "keyword",
                                    "fields": {
                                        "lowercase": {
                                            "type": "keyword",
                                            "normalizer": "lowercase_normalizer"
                                        }
                                    }
                                },
                                "number": { "type": "double" },
                                "quantity_value": { "type": "double" },
                                "quantity_unit": { "type": "keyword" },
                                "quantity_system": { "type": "keyword" },
                                "date": {
                                    "type": "date",
                                    "format": "strict_date_optional_time||epoch_millis||yyyy||yyyy-MM||yyyy-MM-dd",
                                    "ignore_malformed": true
                                },
                                "reference": { "type": "keyword" },
                                "uri": { "type": "keyword" }
                            }
                        }
                    }
                }
            }
        }
    })
}

/// Creates an index template so new indices automatically get the correct mapping.
pub async fn create_index_template(backend: &ElasticsearchBackend) -> StorageResult<()> {
    let template_name = format!("{}_template", backend.config().index_prefix);
    let pattern = format!("{}_*", backend.config().index_prefix);
    let mapping = create_index_mapping(backend.config());

    let template_body = json!({
        "index_patterns": [pattern],
        "settings": mapping["settings"],
        "mappings": mapping["mappings"]
    });

    let response = backend
        .client()
        .indices()
        .put_template(IndicesPutTemplateParts::Name(&template_name))
        .body(template_body)
        .send()
        .await
        .map_err(|e| {
            crate::error::StorageError::Backend(BackendError::Internal {
                backend_name: "elasticsearch".to_string(),
                message: format!("Failed to create index template: {}", e),
                source: None,
            })
        })?;

    let status = response.status_code();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(crate::error::StorageError::Backend(
            BackendError::Internal {
                backend_name: "elasticsearch".to_string(),
                message: format!(
                    "Failed to create index template (status {}): {}",
                    status, body
                ),
                source: None,
            },
        ));
    }

    tracing::info!(
        "Created Elasticsearch index template '{}' for pattern '{}'",
        template_name,
        pattern
    );

    // Startup is the one moment an operator is reading these logs, so it is where
    // a pre-fix index layout gets surfaced. Best effort — never fails startup.
    warn_on_misplaced_documents(backend).await;

    Ok(())
}

/// The index setting capping how many nested objects one document may hold.
const NESTED_OBJECTS_LIMIT_SETTING: &str = "index.mapping.nested_objects.limit";

/// Raises the nested-object limit on every existing index under the configured
/// prefix whose current limit is below the configured one, and returns how many
/// indices were raised.
///
/// New indices take the limit from the index template, but a template only
/// applies when an index is created. A deployment that indexed data before
/// #1050 keeps Elasticsearch's default of 10000 on those indices, and keeps
/// silently dropping large resources from search on the next write or
/// `$reindex`. The setting is dynamic, so it changes on a live index without
/// closing or reindexing it.
///
/// The limit is only ever raised: an index an operator already set higher by
/// hand is left alone.
pub async fn raise_nested_objects_limit(backend: &ElasticsearchBackend) -> StorageResult<usize> {
    /// Index names per update request, keeping the request URL short.
    const INDICES_PER_REQUEST: usize = 50;

    let target = u64::from(backend.config().nested_objects_limit);
    let pattern = format!("{}_*", backend.config().index_prefix);

    let response = backend
        .client()
        .indices()
        .get_settings(IndicesGetSettingsParts::IndexName(
            &[&pattern],
            &[NESTED_OBJECTS_LIMIT_SETTING],
        ))
        .include_defaults(true)
        .flat_settings(true)
        .allow_no_indices(true)
        .ignore_unavailable(true)
        .send()
        .await
        .map_err(|e| settings_error(format!("Failed to read index settings: {e}")))?;
    let status = response.status_code();
    let body: serde_json::Value = response
        .json()
        .await
        .map_err(|e| settings_error(format!("Failed to parse index settings: {e}")))?;
    if !status.is_success() {
        return Err(settings_error(format!(
            "Reading index settings failed (status {status}): {body}"
        )));
    }

    let below = indices_below_nested_limit(&body, target);
    for chunk in below.chunks(INDICES_PER_REQUEST) {
        let names: Vec<&str> = chunk.iter().map(String::as_str).collect();
        let mut settings = serde_json::Map::new();
        settings.insert(NESTED_OBJECTS_LIMIT_SETTING.to_string(), json!(target));
        let response = backend
            .client()
            .indices()
            .put_settings(IndicesPutSettingsParts::Index(&names))
            .body(serde_json::Value::Object(settings))
            .send()
            .await
            .map_err(|e| {
                settings_error(format!(
                    "Failed to raise {NESTED_OBJECTS_LIMIT_SETTING}: {e}"
                ))
            })?;
        let status = response.status_code();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(settings_error(format!(
                "Raising {NESTED_OBJECTS_LIMIT_SETTING} failed (status {status}): {text}"
            )));
        }
    }
    Ok(below.len())
}

/// The indices in a `GET _settings?include_defaults=true&flat_settings=true`
/// response whose nested-object limit is below `target`, sorted by name.
///
/// An explicit per-index value wins over the cluster default. An index that
/// reports the setting in neither place is left alone rather than guessed at.
fn indices_below_nested_limit(body: &serde_json::Value, target: u64) -> Vec<String> {
    let Some(indices) = body.as_object() else {
        return Vec::new();
    };
    let mut below: Vec<String> = indices
        .iter()
        .filter_map(|(name, entry)| {
            let value = entry
                .get("settings")
                .and_then(|s| s.get(NESTED_OBJECTS_LIMIT_SETTING))
                .or_else(|| {
                    entry
                        .get("defaults")
                        .and_then(|d| d.get(NESTED_OBJECTS_LIMIT_SETTING))
                })?;
            let current = value
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .or_else(|| value.as_u64())?;
            (current < target).then(|| name.clone())
        })
        .collect();
    below.sort();
    below
}

/// The index setting `refresh_interval` is reported under with `flat_settings`.
const REFRESH_INTERVAL_SETTING: &str = "index.refresh_interval";

/// Sets the configured `refresh_interval` on every existing index under the
/// configured prefix that has a different one, and returns how many indices
/// were changed (#1749).
///
/// The interval goes into the settings an index is created with, so an index
/// made under an earlier value keeps it. Under `wait_for` writes that value is
/// what every interactive write waits for. The setting is dynamic, so it
/// changes on a live index.
///
/// Unlike [`raise_nested_objects_limit`] this sets the value rather than only
/// raising it, so it overwrites one an operator set by hand on any index
/// matching `{prefix}_*`.
pub async fn apply_refresh_interval(backend: &ElasticsearchBackend) -> StorageResult<usize> {
    /// Index names per update request, keeping the request URL short.
    const INDICES_PER_REQUEST: usize = 50;

    let target = backend.config().refresh_interval.as_str();
    let pattern = format!("{}_*", backend.config().index_prefix);

    let response = backend
        .client()
        .indices()
        .get_settings(IndicesGetSettingsParts::IndexName(
            &[&pattern],
            &[REFRESH_INTERVAL_SETTING],
        ))
        .include_defaults(true)
        .flat_settings(true)
        .allow_no_indices(true)
        .ignore_unavailable(true)
        .send()
        .await
        .map_err(|e| settings_error(format!("Failed to read index settings: {e}")))?;
    let status = response.status_code();
    let body: serde_json::Value = response
        .json()
        .await
        .map_err(|e| settings_error(format!("Failed to parse index settings: {e}")))?;
    if !status.is_success() {
        return Err(settings_error(format!(
            "Reading index settings failed (status {status}): {body}"
        )));
    }

    let differing = indices_with_other_refresh_interval(&body, target);
    for chunk in differing.chunks(INDICES_PER_REQUEST) {
        let names: Vec<&str> = chunk.iter().map(String::as_str).collect();
        let mut settings = serde_json::Map::new();
        settings.insert(REFRESH_INTERVAL_SETTING.to_string(), json!(target));
        let response = backend
            .client()
            .indices()
            .put_settings(IndicesPutSettingsParts::Index(&names))
            .body(serde_json::Value::Object(settings))
            .send()
            .await
            .map_err(|e| {
                settings_error(format!("Failed to set {REFRESH_INTERVAL_SETTING}: {e}"))
            })?;
        let status = response.status_code();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(settings_error(format!(
                "Setting {REFRESH_INTERVAL_SETTING} failed (status {status}): {text}"
            )));
        }
    }
    Ok(differing.len())
}

/// The indices in a `GET _settings?include_defaults=true&flat_settings=true`
/// response whose refresh interval is not `target`, sorted by name.
///
/// Intervals are compared as durations, so `1000ms` matches `1s`; a value
/// either side that is not a time value this crate reads is compared as text.
/// An explicit per-index value wins over the cluster default. An index that
/// reports the setting in neither place is left alone rather than guessed at.
fn indices_with_other_refresh_interval(body: &serde_json::Value, target: &str) -> Vec<String> {
    use super::backend::parse_refresh_interval;

    let Some(indices) = body.as_object() else {
        return Vec::new();
    };
    let wanted = parse_refresh_interval(target);
    let mut differing: Vec<String> = indices
        .iter()
        .filter_map(|(name, entry)| {
            let current = entry
                .get("settings")
                .and_then(|s| s.get(REFRESH_INTERVAL_SETTING))
                .or_else(|| {
                    entry
                        .get("defaults")
                        .and_then(|d| d.get(REFRESH_INTERVAL_SETTING))
                })?
                .as_str()?;
            let same = match (wanted, parse_refresh_interval(current)) {
                (Some(wanted), Some(current)) => wanted == current,
                _ => current.trim() == target.trim(),
            };
            (!same).then(|| name.clone())
        })
        .collect();
    differing.sort();
    differing
}

fn settings_error(message: String) -> crate::error::StorageError {
    crate::error::StorageError::Backend(BackendError::Internal {
        backend_name: "elasticsearch".to_string(),
        message,
        source: None,
    })
}

/// The cluster could not be reached, timed out, or asked to be retried (`429`,
/// `5xx`) while an index was checked or created.
///
/// Distinct from a rejection because `ensure_index` runs before every page a
/// rebuild writes: reported as `Internal`, a network blip here failed the whole
/// page as *permanently* rejected resources, and the rebuild never retried them
/// (#1125).
///
/// `context` names the step and is the only text the client sees, beside a fixed
/// "temporarily unavailable; retry" sentence. `detail` (the index name, the
/// transport error, or the Elasticsearch response body) goes to the log and never
/// into the client text: the transport error names the Elasticsearch host and the
/// index (#2385).
fn index_unavailable(context: &str, detail: &dyn std::fmt::Display) -> crate::error::StorageError {
    crate::error::StorageError::Backend(crate::error::elasticsearch_unavailable(context, detail))
}

/// What reconciling one index's mapping came to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ReconcileOutcome {
    /// Already at [`SCHEMA_VERSION`] or newer; nothing was sent.
    Current,
    /// The current mapping was applied and the version marker written.
    Updated,
    /// The index disappeared between being listed and being updated.
    Gone,
    /// The cluster could not answer (transport failure, `409`, `429`, `5xx`).
    /// Worth trying again: the next startup, or the next `ensure_index`, does.
    Transient(String),
    /// Elasticsearch refused the mapping (`400`: a change that cannot be made
    /// in place) or the request (`401`/`403`: no `manage` privilege). Trying
    /// again cannot help.
    Rejected(String),
}

/// Totals of one startup [`reconcile_index_mappings`] pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Indices already at [`SCHEMA_VERSION`] or newer.
    pub current: usize,
    /// Indices brought up to [`SCHEMA_VERSION`].
    pub updated: usize,
    /// Indices left on their old mapping; each was logged.
    pub failed: usize,
}

/// `filter_path` that keeps a `GET _mapping` response to a few bytes per index:
/// the `_meta` holding the version marker, plus one field every HFS index has.
/// The second entry keeps an index with no `_meta` in the response (a filter
/// that matches nothing drops the index altogether) and leaves out an index
/// under the prefix that HFS did not create.
const RECONCILE_FILTER_PATH: &[&str] = &[
    "*.mappings._meta",
    "*.mappings.properties.resource_type.type",
];

/// The [`SCHEMA_VERSION`] an index's mapping `_meta` records; `0` when it
/// records none.
fn stored_schema_version(meta: Option<&Value>) -> u64 {
    meta.and_then(|m| m.get(SCHEMA_VERSION_META_KEY))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// The HFS indices in a filtered `GET _mapping` response whose stored version
/// is below [`SCHEMA_VERSION`], each with its existing `_meta`, sorted by name;
/// and how many HFS indices are already current.
fn stale_indices(body: &Value) -> (Vec<(String, Option<Value>)>, usize) {
    let mut stale = Vec::new();
    let mut current = 0;
    for (name, entry) in body.as_object().into_iter().flatten() {
        if entry
            .pointer("/mappings/properties/resource_type")
            .is_none()
        {
            continue;
        }
        let meta = entry.pointer("/mappings/_meta");
        if stored_schema_version(meta) >= SCHEMA_VERSION {
            current += 1;
        } else {
            stale.push((name.clone(), meta.cloned()));
        }
    }
    stale.sort_by(|a, b| a.0.cmp(&b.0));
    (stale, current)
}

/// The `PUT _mapping` body for an index: the current mapping, with the version
/// marker merged into the `_meta` the index already has. `PUT _mapping`
/// replaces `_meta` wholesale, so sending only the marker would erase any
/// other key an operator put there.
fn reconcile_mapping_body(
    config: &super::backend::ElasticsearchConfig,
    existing_meta: Option<&Value>,
) -> Value {
    let mut mappings = create_index_mapping(config)["mappings"].clone();
    let mut meta = existing_meta
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    meta.insert(SCHEMA_VERSION_META_KEY.to_string(), json!(SCHEMA_VERSION));
    mappings["_meta"] = Value::Object(meta);
    mappings
}

/// Whether an existing `_meta` holds anything besides the version marker, in
/// which case the index needs a `PUT _mapping` body of its own.
fn has_foreign_meta(meta: Option<&Value>) -> bool {
    meta.and_then(Value::as_object)
        .is_some_and(|m| m.keys().any(|k| k != SCHEMA_VERSION_META_KEY))
}

/// Classifies a non-success `PUT _mapping` (or `GET _mapping`) answer.
fn classify_mapping_failure(status: u16, body: &str) -> ReconcileOutcome {
    let detail = format!("status {status}: {body}");
    match status {
        404 => ReconcileOutcome::Gone,
        // `409`: a concurrent cluster-state update won; the same request
        // succeeds once it has settled.
        409 | 429 | 500..=599 => ReconcileOutcome::Transient(detail),
        _ => ReconcileOutcome::Rejected(detail),
    }
}

/// Sends one `PUT _mapping` to `indices`.
///
/// Idempotent, which is what makes several HFS instances starting together
/// safe: they all read the same stale version and all send the same body, and
/// Elasticsearch serialises the mapping updates on the master — the second one
/// is a no-op.
async fn put_mapping(
    backend: &ElasticsearchBackend,
    indices: &[&str],
    body: Value,
) -> ReconcileOutcome {
    let response = match backend
        .client()
        .indices()
        .put_mapping(IndicesPutMappingParts::Index(indices))
        .body(body)
        .send()
        .await
    {
        Ok(response) => response,
        Err(e) => return ReconcileOutcome::Transient(e.to_string()),
    };
    let status = response.status_code();
    if status.is_success() {
        return ReconcileOutcome::Updated;
    }
    let text = response.text().await.unwrap_or_default();
    classify_mapping_failure(status.as_u16(), &text)
}

/// Reads the filtered mapping of `target` (an index name or a glob).
async fn read_schema_versions(
    backend: &ElasticsearchBackend,
    target: &str,
) -> Result<Value, ReconcileOutcome> {
    let response = backend
        .client()
        .indices()
        .get_mapping(IndicesGetMappingParts::Index(&[target]))
        .filter_path(RECONCILE_FILTER_PATH)
        .allow_no_indices(true)
        .ignore_unavailable(true)
        .send()
        .await
        .map_err(|e| ReconcileOutcome::Transient(e.to_string()))?;
    let status = response.status_code();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        return Err(classify_mapping_failure(status.as_u16(), &text));
    }
    response
        .json::<Value>()
        .await
        .map_err(|e| ReconcileOutcome::Transient(format!("unreadable mapping response: {e}")))
}

/// Logs an index that stays on its old mapping, and records the ones that a
/// retry cannot fix so `ensure_index` does not ask again on every write.
fn note_reconcile_outcome(backend: &ElasticsearchBackend, index: &str, outcome: &ReconcileOutcome) {
    match outcome {
        ReconcileOutcome::Current | ReconcileOutcome::Updated => {
            backend.mark_schema_checked(index);
        }
        ReconcileOutcome::Gone => {}
        ReconcileOutcome::Transient(detail) => tracing::error!(
            index,
            schema_version = SCHEMA_VERSION,
            detail,
            "could not reconcile the Elasticsearch index mapping; the index keeps its old \
             mapping until the next attempt (next write to it, or next startup)"
        ),
        ReconcileOutcome::Rejected(detail) => {
            backend.mark_schema_checked(index);
            tracing::error!(
                index,
                schema_version = SCHEMA_VERSION,
                detail,
                "Elasticsearch refused the current index mapping; the index keeps its old \
                 mapping. A `400` means the change cannot be made in place (recreate the index \
                 and `$reindex`); a `401`/`403` means the HFS user lacks the `manage` index \
                 privilege"
            );
        }
    }
}

/// The first [`SCHEMA_VERSION`] whose documents carry `search_params.date.end`
/// (#1391). A document in an index recorded below it has no `end`.
const DATE_END_SCHEMA_VERSION: u64 = 2;

/// Whether an index whose mapping `_meta` is `meta` was laid out before
/// [`DATE_END_SCHEMA_VERSION`], so that the documents it holds were indexed
/// without `search_params.date.end`. Not the same question as "is stale": an
/// index recorded at a later version than that one is stale for other reasons
/// and its dates are fine.
fn predates_date_range_end(meta: Option<&Value>) -> bool {
    stored_schema_version(meta) < DATE_END_SCHEMA_VERSION
}

/// The first [`SCHEMA_VERSION`] whose documents carry
/// `search_params.reference.reference_target` (#2394).
const REFERENCE_TARGET_SCHEMA_VERSION: u64 = 3;

/// Whether an index whose mapping `_meta` is `meta` was laid out before
/// [`REFERENCE_TARGET_SCHEMA_VERSION`], so that its documents were indexed
/// without `search_params.reference.reference_target`.
fn predates_reference_target(meta: Option<&Value>) -> bool {
    stored_schema_version(meta) < REFERENCE_TARGET_SCHEMA_VERSION
}

/// The first [`SCHEMA_VERSION`] whose documents carry
/// `search_params.quantity.high` (#2602).
const QUANTITY_RANGE_SCHEMA_VERSION: u64 = 4;

/// Whether an index whose mapping `_meta` is `meta` was laid out before
/// [`QUANTITY_RANGE_SCHEMA_VERSION`], so that a `Range` it holds was never
/// indexed as a quantity.
fn predates_quantity_range(meta: Option<&Value>) -> bool {
    stored_schema_version(meta) < QUANTITY_RANGE_SCHEMA_VERSION
}

/// Document counts per index out of a filtered `GET {indices}/_stats/docs`
/// response (`indices.<name>.primaries.docs.count`). An index the response does
/// not list has no entry.
fn parse_document_counts(body: &Value) -> std::collections::BTreeMap<String, u64> {
    body.get("indices")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(name, stats)| {
            let count = stats.pointer("/primaries/docs/count")?.as_u64()?;
            Some((name.clone(), count))
        })
        .collect()
}

/// Which of `candidates` — indices that predate `search_params.date.end`
/// ([`predates_date_range_end`]) — hold any document. An index whose count is
/// unknown (`counts` has no entry: it could not be read) is kept, since a
/// warning that turns out to be moot costs less than silence about documents
/// that cannot be found.
fn indices_holding_documents(
    candidates: &[String],
    counts: &std::collections::BTreeMap<String, u64>,
) -> Vec<String> {
    candidates
        .iter()
        .filter(|name| counts.get(*name).is_none_or(|count| *count > 0))
        .cloned()
        .collect()
}

/// The number of documents in each of `indices`, read with one filtered
/// `_stats` request per chunk (the chunk keeps the URL short). Infallible: an
/// index whose count could not be read is missing from the result.
async fn document_counts(
    backend: &ElasticsearchBackend,
    indices: &[String],
) -> std::collections::BTreeMap<String, u64> {
    /// Index names per `_stats` request.
    const INDICES_PER_STATS: usize = 50;

    let mut counts = std::collections::BTreeMap::new();
    for chunk in indices.chunks(INDICES_PER_STATS) {
        let names: Vec<&str> = chunk.iter().map(String::as_str).collect();
        let response = backend
            .client()
            .indices()
            .stats(IndicesStatsParts::IndexMetric(&names, &["docs"]))
            .filter_path(&["indices.*.primaries.docs.count"])
            .send()
            .await;
        match response {
            Ok(response) if response.status_code().is_success() => {
                if let Ok(body) = response.json::<Value>().await {
                    counts.extend(parse_document_counts(&body));
                }
            }
            Ok(response) => tracing::debug!(
                status = response.status_code().as_u16(),
                "could not count the documents of Elasticsearch indices being reconciled"
            ),
            Err(e) => tracing::debug!(
                error = %e,
                "could not count the documents of Elasticsearch indices being reconciled"
            ),
        }
    }
    counts
}

/// Warns, once, that the documents of `indices` were indexed before #1391
/// (schema version `2`) and so have no `search_params.date.end`: a date search
/// with `eq`, `ne`, `gt`, `ge`, `le`, `eb` or `ap` compares against it, so
/// they are not found by those prefixes until `$reindex` indexes them again.
/// (`lt` and `sa` read only the start, so they are unaffected for point values;
/// a `Period` indexed before #1391 is still two independent points.)
///
/// Does nothing for no indices: an empty or new index holds nothing to reindex.
fn warn_reindex_needed(indices: &[String]) {
    if indices.is_empty() {
        return;
    }
    const SAMPLE: usize = 5;
    tracing::warn!(
        indices = indices.len(),
        sample = indices[..indices.len().min(SAMPLE)].join(", "),
        schema_version = SCHEMA_VERSION,
        "Elasticsearch indices holding documents indexed before #1391 were upgraded to a \
         mapping with `search_params.date.end`, but those documents have no such field and \
         will not match date searches with the eq, ne, gt, ge, le, eb or ap prefixes until \
         `$reindex` is run, and a Period indexed before #1391 is still two independent \
         point rows, so even lt and sa compare each of its ends on its own"
    );
}

/// Warns, once, that the documents of `indices` were indexed before #2394
/// (schema version `3`) and so have no `search_params.reference.reference_target`:
/// a reference search or `_revinclude` does not match their absolute
/// (`http(s)://...`) references until `$reindex` indexes them again.
fn warn_reference_reindex_needed(indices: &[String]) {
    if indices.is_empty() {
        return;
    }
    const SAMPLE: usize = 5;
    tracing::warn!(
        indices = indices.len(),
        sample = indices[..indices.len().min(SAMPLE)].join(", "),
        schema_version = SCHEMA_VERSION,
        "Elasticsearch indices holding documents indexed before #2394 were upgraded to a \
         mapping with `search_params.reference.reference_target`, but those documents have \
         no such field, so references stored as absolute URLs will not match reference \
         searches or _revinclude until `$reindex` is run"
    );
}

/// Notes, once, that the documents of `indices` were indexed before #2602
/// (schema version `4`): a quantity parameter selecting a `Range` (`onset-age`,
/// `abatement-age`, `context-quantity`) produced no row for them, so such a
/// `Range` is not found until `$reindex` indexes it again. `Quantity` and `Age`
/// values are unaffected: filters fall back to `value` for an entry without
/// `high`, and sorts read `value`.
fn warn_quantity_reindex_needed(indices: &[String]) {
    if indices.is_empty() {
        return;
    }
    const SAMPLE: usize = 5;
    tracing::warn!(
        indices = indices.len(),
        sample = indices[..indices.len().min(SAMPLE)].join(", "),
        schema_version = SCHEMA_VERSION,
        "Elasticsearch indices holding documents indexed before #2602 were upgraded to a \
         mapping with `search_params.quantity.high`, but a Range stored in those documents \
         was never indexed, so it will not match quantity searches (onset-age, \
         abatement-age, context-quantity) until `$reindex` is run"
    );
}

/// Brings every existing HFS index under the configured prefix up to
/// [`SCHEMA_VERSION`]. Run at startup; see [`SCHEMA_VERSION`] for the
/// convention and the failure policy.
///
/// Indices are `{prefix}_{tenant}_{type}` — one per tenant per resource type —
/// so they are discovered with the `{prefix}_*` glob, as the template and
/// [`raise_nested_objects_limit`] do. One request when nothing is stale (the
/// normal start); otherwise one more per `INDICES_PER_PUT` stale indices.
///
/// Infallible by design: every failure is logged and counted, never returned.
pub async fn reconcile_index_mappings(backend: &ElasticsearchBackend) -> ReconcileReport {
    /// Index names per `PUT _mapping`, keeping the request URL short.
    const INDICES_PER_PUT: usize = 50;

    let pattern = format!("{}_*", backend.config().index_prefix);
    let mut report = ReconcileReport::default();

    let body = match read_schema_versions(backend, &pattern).await {
        Ok(body) => body,
        Err(outcome) => {
            // No index could be read, so none is named: log the glob.
            note_reconcile_outcome(backend, &pattern, &outcome);
            report.failed = usize::from(outcome != ReconcileOutcome::Gone);
            return report;
        }
    };
    let (stale, current) = stale_indices(&body);
    report.current = current;
    let previous: std::collections::BTreeMap<String, Option<Value>> =
        stale.iter().cloned().collect();
    let mut updated_names: Vec<String> = Vec::new();

    // Indices with nothing of their own in `_meta` share one body, so they go
    // out in chunks; a failed chunk is redone index by index so the error
    // names the index that caused it.
    let (own_body, shared): (Vec<_>, Vec<_>) = stale
        .into_iter()
        .partition(|(_, meta)| has_foreign_meta(meta.as_ref()));
    let mut singly: Vec<(String, Option<Value>)> = own_body;
    for chunk in shared.chunks(INDICES_PER_PUT) {
        let names: Vec<&str> = chunk.iter().map(|(name, _)| name.as_str()).collect();
        let body = reconcile_mapping_body(backend.config(), None);
        if names.len() > 1 && put_mapping(backend, &names, body).await == ReconcileOutcome::Updated
        {
            for name in names {
                note_reconcile_outcome(backend, name, &ReconcileOutcome::Updated);
            }
            updated_names.extend(chunk.iter().map(|(name, _)| name.clone()));
            report.updated += chunk.len();
        } else {
            singly.extend(chunk.iter().cloned());
        }
    }
    for (name, meta) in singly {
        let body = reconcile_mapping_body(backend.config(), meta.as_ref());
        let outcome = put_mapping(backend, &[&name], body).await;
        note_reconcile_outcome(backend, &name, &outcome);
        match outcome {
            ReconcileOutcome::Updated => {
                updated_names.push(name);
                report.updated += 1;
            }
            ReconcileOutcome::Current | ReconcileOutcome::Gone => {}
            ReconcileOutcome::Transient(_) | ReconcileOutcome::Rejected(_) => report.failed += 1,
        }
    }

    // One warning for the whole pass, and only for indices that held documents
    // written before `search_params.date.end` existed.
    let predating: Vec<String> = updated_names
        .iter()
        .filter(|name| predates_date_range_end(previous.get(*name).and_then(Option::as_ref)))
        .cloned()
        .collect();
    if !predating.is_empty() {
        let counts = document_counts(backend, &predating).await;
        warn_reindex_needed(&indices_holding_documents(&predating, &counts));
    }
    let predating_ref: Vec<String> = updated_names
        .iter()
        .filter(|name| predates_reference_target(previous.get(*name).and_then(Option::as_ref)))
        .cloned()
        .collect();
    if !predating_ref.is_empty() {
        let counts = document_counts(backend, &predating_ref).await;
        warn_reference_reindex_needed(&indices_holding_documents(&predating_ref, &counts));
    }
    let predating_qty: Vec<String> = updated_names
        .iter()
        .filter(|name| predates_quantity_range(previous.get(*name).and_then(Option::as_ref)))
        .cloned()
        .collect();
    if !predating_qty.is_empty() {
        let counts = document_counts(backend, &predating_qty).await;
        warn_quantity_reindex_needed(&indices_holding_documents(&predating_qty, &counts));
    }
    if report.updated > 0 || report.failed > 0 {
        tracing::info!(
            schema_version = SCHEMA_VERSION,
            updated = report.updated,
            failed = report.failed,
            current = report.current,
            "reconciled Elasticsearch index mappings"
        );
    }
    report
}

/// Brings one existing index up to [`SCHEMA_VERSION`], once per process.
///
/// The startup pass covers the indices that exist at startup. This covers the
/// rest: an index an older HFS instance creates afterwards during a rolling
/// upgrade, and one the startup pass could not reach. On the write path, so it
/// never returns an error — see [`SCHEMA_VERSION`].
async fn reconcile_index(backend: &ElasticsearchBackend, index: &str) {
    if backend.is_schema_checked(index) {
        return;
    }
    let mut predates_end = false;
    let mut predates_ref = false;
    let mut predates_qty = false;
    let outcome = match read_schema_versions(backend, index).await {
        Err(outcome) => outcome,
        Ok(body) => match stale_indices(&body) {
            (stale, _) if !stale.is_empty() => {
                let meta = stale[0].1.as_ref();
                predates_end = predates_date_range_end(meta);
                predates_ref = predates_reference_target(meta);
                predates_qty = predates_quantity_range(meta);
                let body = reconcile_mapping_body(backend.config(), meta);
                put_mapping(backend, &[index], body).await
            }
            (_, 1) => ReconcileOutcome::Current,
            // Not an index HFS laid out (no `resource_type` field), or gone.
            _ => ReconcileOutcome::Gone,
        },
    };
    if outcome == ReconcileOutcome::Updated {
        tracing::info!(
            index,
            schema_version = SCHEMA_VERSION,
            "reconciled Elasticsearch index mapping"
        );
        if predates_end || predates_ref || predates_qty {
            let names = [index.to_string()];
            let counts = document_counts(backend, &names).await;
            let holding = indices_holding_documents(&names, &counts);
            if predates_end {
                warn_reindex_needed(&holding);
            }
            if predates_ref {
                warn_reference_reindex_needed(&holding);
            }
            if predates_qty {
                warn_quantity_reindex_needed(&holding);
            }
        }
    }
    note_reconcile_outcome(backend, index, &outcome);
}

/// Attempts [`ensure_index`] gives an index check or creation that the cluster
/// answers `429` or `5xx`, the first included (#2724).
const ENSURE_INDEX_ATTEMPTS: u32 = 5;

/// One [`ensure_index`] attempt the cluster asked to have repeated: a `429` or
/// `5xx` answer to the existence check or to the create request.
#[derive(Debug)]
struct EnsureIndexRetry {
    /// The client-facing step, status included.
    context: String,
    /// The index and Elasticsearch's answer, for the log only (#2385).
    detail: String,
}

/// Ensures an index exists for the given tenant and resource type, creating it
/// if necessary, and that an existing one carries the current mapping.
///
/// A `429` or `5xx` answer to either request is repeated, up to
/// [`ENSURE_INDEX_ATTEMPTS`] attempts in all, with the doubling, jittered
/// backoff the reads and writes use (100, 200, 400, 800 ms before jitter;
/// at most ~2.25 s of waiting). It is the first write of a type in a tenant
/// that creates the index, and a throttled or busy cluster there failed that
/// write although the same request moments later succeeds (#2724). Every attempt checks existence again, so a create
/// that went through despite its error answer is not sent twice. A transport
/// failure is not repeated: a timeout has already cost the full request
/// timeout. An exhausted retry is the same [`BackendError::Unavailable`] the
/// first failure used to be.
pub async fn ensure_index(
    backend: &ElasticsearchBackend,
    tenant_id: &str,
    resource_type: &str,
) -> StorageResult<()> {
    let index = backend.index_name(tenant_id, resource_type);
    let mut attempt = 0;
    loop {
        let retry = match ensure_index_once(backend, &index).await? {
            None => return Ok(()),
            Some(retry) => retry,
        };
        attempt += 1;
        if attempt >= ENSURE_INDEX_ATTEMPTS {
            return Err(index_unavailable(&retry.context, &retry.detail));
        }
        let delay_ms =
            super::storage::jittered_ms(super::search_impl::RETRY_BASE_DELAY_MS << (attempt - 1));
        tracing::warn!(
            attempt,
            max = ENSURE_INDEX_ATTEMPTS,
            delay_ms,
            index,
            failure = %retry.detail,
            "{}; retrying",
            retry.context
        );
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
    }
}

/// How long [`index_state`] waits for an index whose shards are still starting,
/// as they are for a moment after the node did.
const INDEX_STATE_TIMEOUT: Duration = Duration::from_secs(30);

/// The state of the index of a tenant's resource type, creating the index if
/// necessary, for [`ReindexTarget::index_state`](crate::search::ReindexTarget::index_state).
pub(super) async fn index_state(
    backend: &ElasticsearchBackend,
    tenant_id: &str,
    resource_type: &str,
) -> StorageResult<IndexState> {
    ensure_index(backend, tenant_id, resource_type).await?;
    let index = backend.index_name(tenant_id, resource_type);
    let names = [index.as_str()];
    let indices = backend.client().indices();
    let settings = index_info(
        &index,
        indices
            .get_settings(IndicesGetSettingsParts::IndexName(
                &names,
                &[
                    "index.uuid",
                    "index.history.uuid",
                    "index.number_of_shards",
                    "index.translog.durability",
                ],
            ))
            .flat_settings(true)
            .send()
            .await,
    )
    .await?;
    let deadline = Instant::now() + INDEX_STATE_TIMEOUT;
    loop {
        let stats = index_info(
            &index,
            indices
                .stats(IndicesStatsParts::IndexMetric(&names, &["docs"]))
                .level(Level::Shards)
                .filter_path(&["indices.*.shards.*.routing", "indices.*.shards.*.seq_no"])
                .send()
                .await,
        )
        .await?;
        if let Some(state) = state_from_answers(&settings, &stats) {
            return Ok(state);
        }
        if Instant::now() >= deadline {
            return Err(index_unavailable(
                "The index does not have all its primary shards started",
                &index,
            ));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// The JSON of a successful answer about `index`.
async fn index_info(
    index: &str,
    response: Result<elasticsearch::http::response::Response, elasticsearch::Error>,
) -> StorageResult<Value> {
    let failed = |e| index_unavailable("Failed to read index state", &format!("{index}: {e}"));
    let response = response.map_err(failed)?;
    let status = response.status_code();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(index_unavailable(
            &format!("Failed to read index state (status {status})"),
            &format!("{index}: {body}"),
        ));
    }
    response.json().await.map_err(failed)
}

/// Puts an [`IndexState`] together from a flat `_settings` answer and a shard
/// level `_stats` one. `None` unless every primary shard has started: one that
/// is still replaying its translog counts fewer writes than it holds.
///
/// `index.uuid` is new whenever an index is created, a snapshot restored under
/// a free name included. Restoring over a closed index keeps it and renews
/// `index.history.uuid`, which only such an index has. Neither changes when a
/// node restarts, or when settings and mappings are updated.
///
/// A shard numbers its writes. With the default translog durability
/// `local_checkpoint` is the last one up to which all are on disk, and it does
/// not count what is still in flight, which a crash may undo. With `async` it
/// lags behind acknowledged writes, so the highest number is used instead.
///
/// An alias answers with the indexes behind it.
fn state_from_answers(settings: &Value, stats: &Value) -> Option<IndexState> {
    let mut identities = Vec::new();
    let mut state = IndexState::default();
    for (name, index) in settings.as_object()? {
        let setting = |key: &str| index.get("settings")?.get(key)?.as_str();
        let uuid = setting("index.uuid")?;
        identities.push(match setting("index.history.uuid") {
            Some(history) => format!("{uuid}/{history}"),
            None => uuid.to_string(),
        });
        let last_kept = match setting("index.translog.durability") {
            Some(durability) if durability.eq_ignore_ascii_case("async") => "max_seq_no",
            _ => "local_checkpoint",
        };
        let shards = stats.get("indices")?.get(name)?.get("shards")?;
        for shard in 0..setting("index.number_of_shards")?.parse::<u32>().ok()? {
            let primary = shards
                .get(shard.to_string())?
                .as_array()?
                .iter()
                .find(|copy| {
                    copy["routing"]["primary"] == true && copy["routing"]["state"] != "INITIALIZING"
                })?;
            let number = |key: &str| primary["seq_no"][key].as_i64();
            let shard = format!("{name}/{shard}");
            state.written.insert(shard.clone(), number(last_kept)?);
            state.reached.insert(shard, number("max_seq_no")?);
        }
    }
    identities.sort_unstable();
    state.identity = identities.join(",");
    (!identities.is_empty()).then_some(state)
}

/// One attempt of [`ensure_index`]: `Ok(None)` when the index exists or was
/// created, `Ok(Some(_))` when the cluster asked for the attempt to be
/// repeated.
async fn ensure_index_once(
    backend: &ElasticsearchBackend,
    index: &str,
) -> StorageResult<Option<EnsureIndexRetry>> {
    // Check if index exists
    let exists_response = backend
        .client()
        .indices()
        .exists(IndicesExistsParts::Index(&[index]))
        .send()
        .await
        .map_err(|e| {
            index_unavailable("Failed to check index existence", &format!("{index}: {e}"))
        })?;

    let exists_status = exists_response.status_code();
    if exists_status.is_success() {
        reconcile_index(backend, index).await;
        return Ok(None);
    }
    // A throttled or failing cluster says nothing about whether the index
    // exists; creating it now would only fail the same way, or worse, race.
    if super::storage::is_transient_bulk_status(u64::from(exists_status.as_u16())) {
        return Ok(Some(EnsureIndexRetry {
            context: format!("Failed to check index existence (status {exists_status})"),
            detail: format!("index {index} answered status {exists_status}"),
        }));
    }

    // Create the index with mappings
    let mapping = create_index_mapping(backend.config());

    let response = backend
        .client()
        .indices()
        .create(IndicesCreateParts::Index(index))
        .body(mapping)
        .send()
        .await
        .map_err(|e| index_unavailable("Failed to create index", &format!("{index}: {e}")))?;

    let status = response.status_code();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        // 400 with "resource_already_exists_exception" is OK (race condition)
        if body.contains("resource_already_exists_exception") {
            return Ok(None);
        }
        if super::storage::is_transient_bulk_status(u64::from(status.as_u16())) {
            return Ok(Some(EnsureIndexRetry {
                context: format!("Failed to create index (status {status})"),
                detail: format!("{index}: {body}"),
            }));
        }
        let message = format!(
            "Failed to create index {} (status {}): {}",
            index, status, body
        );
        return Err(crate::error::StorageError::Backend(
            BackendError::Internal {
                backend_name: "elasticsearch".to_string(),
                message,
                source: None,
            },
        ));
    }

    // The create request waits for the primary shard by itself (the default
    // `wait_for_active_shards=1`), so the write that follows cannot race the
    // allocation. It gives up after its 30 s `timeout` and says so; the index
    // exists all the same, the write waits for the primary again, and a read
    // retries an unstarted shard (#1402) — so this is worth a line, not an
    // error.
    if let Ok(body) = response.json::<Value>().await
        && body.get("shards_acknowledged") == Some(&Value::Bool(false))
    {
        tracing::warn!(
            index,
            "Elasticsearch created the index but its primary shard had not started when \
             the request timed out; reads of it fail until it does"
        );
    }

    // Created from the current mapping, marker included.
    backend.mark_schema_checked(index);
    tracing::debug!("Created Elasticsearch index '{}'", index);
    Ok(None)
}

// `delete_index` — a whole-index `DELETE` addressed by index name alone — was
// removed here (issue #384). It was `#[allow(dead_code)]` with no callers, and it
// was safe only because `index_name` is injective. Keeping an unreachable,
// untested whole-index drop around is a latent footgun: the first caller to wire
// it up would not re-derive that argument. Its plausible use — tenant offboarding
// — is already served, document-level and tenant-term-filtered, by
// `ResourceStorage::purge_tenant_data` and `PurgableStorage::purge_all`.

/// Warns, once at startup, about documents sitting in an index that the current
/// tenant → index derivation would not put them in.
///
/// # Why this exists
///
/// The #384 fix makes the derivation injective. For a tenant id that was already
/// lowercase and Elasticsearch-safe the encoding is the identity, so nothing
/// moves and this reports nothing. A deployment that actually had a
/// non-conforming tenant id, however, now addresses a *different* index, and its
/// pre-upgrade documents stay where the old derivation put them. The symptom is
/// silent: that tenant's search results go empty (or, worse, stay partial) while
/// reads, writes, and history — all served by the primary — look perfectly
/// healthy. Nobody reindexes an index they do not know is wrong.
///
/// # Why this compares documents, not index names
///
/// The obvious check — "is this index name something the encoder could have
/// produced?" — would miss the very case the issue is about. The old derivation
/// *lowercased*, so tenant `ACME` wrote to `{prefix}_acme_patient`, which is a
/// perfectly well-formed name for tenant `acme`. There is no malformed name to
/// spot. What is actually wrong is the *contents*: that index holds documents
/// whose `tenant_id` is `ACME`, which this build would place in
/// `{prefix}_+41+43+4d+45_patient`.
///
/// So this aggregates the distinct `tenant_id` values present in each index and
/// flags any whose encoded form does not match the index's own tenant segment.
/// That detects both the collision case and any stranded-index case, and it needs
/// no heuristic about name shape.
///
/// # Deliberate limits
///
/// - **Best effort; never fails startup.** Misplaced documents are inert — no
///   query path reaches them across a tenant boundary (`read` re-checks
///   `tenant_id`, every glob-scoped query carries a `term` filter), so refusing to
///   boot would turn a search-completeness problem into a total outage. An
///   unreachable cluster is silently ignored here; `health_check` reports that.
/// - **One aggregation, at startup only.** Not on the write path.
/// - It reports the condition; it does not repair it. Remediation is `$reindex`
///   for the affected tenant, then a delete-by-query filtered on that tenant's
///   exact `tenant_id` to remove the strays.
async fn warn_on_misplaced_documents(backend: &ElasticsearchBackend) {
    let prefix = &backend.config().index_prefix;
    let pattern = format!("{prefix}_*");

    let response = match backend
        .client()
        .search(elasticsearch::SearchParts::Index(&[&pattern]))
        .body(json!({
            "size": 0,
            "aggs": {
                "per_index": {
                    "terms": { "field": "_index", "size": 1000 },
                    "aggs": {
                        "tenants": { "terms": { "field": "tenant_id", "size": 100 } }
                    }
                }
            }
        }))
        .allow_no_indices(true)
        .ignore_unavailable(true)
        .send()
        .await
    {
        Ok(r) if r.status_code().is_success() => r,
        // Unreachable cluster, or a cluster with no indices yet. Not this
        // function's job to report — stay silent rather than mislead.
        _ => return,
    };

    let Ok(body) = response.json::<serde_json::Value>().await else {
        return;
    };
    let Some(index_buckets) = body
        .pointer("/aggregations/per_index/buckets")
        .and_then(|b| b.as_array())
    else {
        return;
    };

    let index_prefix = format!("{prefix}_");
    for index_bucket in index_buckets {
        let Some(index) = index_bucket.get("key").and_then(|k| k.as_str()) else {
            continue;
        };
        // `{prefix}_{tenant}_{type}`: the tenant segment is everything between
        // the prefix and the final `_`.
        let Some((tenant_segment, type_segment)) = index
            .strip_prefix(&index_prefix)
            .and_then(|rest| rest.rsplit_once('_'))
        else {
            continue;
        };

        let tenant_buckets = index_bucket
            .pointer("/tenants/buckets")
            .and_then(|b| b.as_array())
            .map(Vec::as_slice)
            .unwrap_or_default();

        for tenant_bucket in tenant_buckets {
            let Some(tenant_id) = tenant_bucket.get("key").and_then(|k| k.as_str()) else {
                continue;
            };
            if super::naming::encode_tenant_segment(tenant_id) == tenant_segment {
                continue;
            }
            tracing::warn!(
                index = %index,
                tenant_id = %tenant_id,
                expected_index = %super::naming::index_name(prefix, tenant_id, type_segment),
                doc_count = tenant_bucket.get("doc_count").and_then(|c| c.as_u64()).unwrap_or(0),
                "Elasticsearch documents predate the injective tenant-index naming fix \
                 (issue #384): they sit in an index this build would not write them to, so \
                 they are invisible to that tenant's searches. Run `$reindex` for this \
                 tenant, then remove the strays with a delete-by-query filtered on this \
                 exact `tenant_id`."
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::elasticsearch::ElasticsearchConfig;

    /// #4342: a restore over a closed index keeps `index.uuid` and is only
    /// visible in `index.history.uuid`; a shard that is not up says nothing.
    #[test]
    fn the_index_state_names_the_index_and_its_last_kept_write() {
        let settings = |extra: Value| {
            let mut settings = json!({ "index.uuid": "a", "index.number_of_shards": "1" });
            settings
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({ "patient": { "settings": settings } })
        };
        let shard = |state: &str| {
            json!({ "indices": { "patient": { "shards": { "0": [
                { "routing": { "primary": false, "state": "STARTED" },
                  "seq_no": { "max_seq_no": 1, "local_checkpoint": 1 } },
                { "routing": { "primary": true, "state": state },
                  "seq_no": { "max_seq_no": 9, "local_checkpoint": 7 } },
            ] } } } })
        };
        let read = |extra: Value| state_from_answers(&settings(extra), &shard("STARTED")).unwrap();

        let state = read(json!({}));
        assert_eq!(state.identity, "a");
        assert_eq!(state.written["patient/0"], 7);
        assert_eq!(state.reached["patient/0"], 9);
        let state = read(json!({ "index.translog.durability": "async" }));
        assert_eq!(state.written["patient/0"], 9);
        let state = read(json!({ "index.history.uuid": "h" }));
        assert_eq!(state.identity, "a/h");

        let up = settings(json!({}));
        assert_eq!(state_from_answers(&up, &shard("INITIALIZING")), None);
        assert_eq!(state_from_answers(&up, &json!({})), None);
        assert_eq!(state_from_answers(&json!({}), &shard("STARTED")), None);
    }

    #[test]
    fn test_create_index_mapping_structure() {
        let config = ElasticsearchConfig::default();
        let mapping = create_index_mapping(&config);

        // Verify settings
        assert_eq!(mapping["settings"]["number_of_shards"], 1);
        assert_eq!(mapping["settings"]["number_of_replicas"], 1);
        // #1050: raised above Elasticsearch's 10000 default, which silently
        // drops resources with many indexed values from search.
        assert_eq!(
            mapping["settings"]["index.mapping.nested_objects.limit"],
            50_000
        );
        // #1749: the configured interval is part of an index's own settings.
        assert_eq!(mapping["settings"]["refresh_interval"], "1s");
        let slow = ElasticsearchConfig {
            refresh_interval: "30s".to_string(),
            ..Default::default()
        };
        assert_eq!(
            create_index_mapping(&slow)["settings"]["refresh_interval"],
            "30s"
        );

        // Verify mappings exist
        let props = &mapping["mappings"]["properties"];
        assert!(props["resource_type"]["type"].as_str() == Some("keyword"));
        assert!(props["resource_id"]["type"].as_str() == Some("keyword"));
        assert!(props["content"]["enabled"].as_bool() == Some(false));
        assert!(props["narrative_text"]["type"].as_str() == Some("text"));

        // Verify nested search params
        let sp = &props["search_params"]["properties"];
        assert_eq!(sp["string"]["type"], "nested");
        assert_eq!(sp["token"]["type"], "nested");
        assert_eq!(sp["date"]["type"], "nested");
        assert_eq!(sp["number"]["type"], "nested");
        assert_eq!(sp["quantity"]["type"], "nested");
        assert_eq!(sp["reference"]["type"], "nested");
        assert_eq!(sp["uri"]["type"], "nested");

        // #1314: one malformed date must not reject a whole document.
        let date = &sp["date"]["properties"]["value"];
        assert_eq!(date["type"], "date");
        assert_eq!(date["ignore_malformed"], true);
        let composite_date = &sp["composite"]["properties"]["date"];
        assert_eq!(composite_date["type"], "date");
        assert_eq!(composite_date["ignore_malformed"], true);

        // Verify normalizer
        assert!(mapping["settings"]["analysis"]["normalizer"]["lowercase_normalizer"].is_object());
    }

    /// #1335: a new index is born at the current version, through both the
    /// create body and the template (which reuse this mapping).
    #[test]
    fn test_index_mapping_carries_schema_version() {
        let mapping = create_index_mapping(&ElasticsearchConfig::default());
        assert_eq!(
            mapping["mappings"]["_meta"][SCHEMA_VERSION_META_KEY],
            SCHEMA_VERSION
        );
    }

    /// #1335: which indices the reconcile pass updates. No marker is version
    /// 0; a newer marker is never downgraded; an index under the prefix that
    /// HFS did not lay out (no `resource_type` field) is not touched.
    #[test]
    fn test_stale_indices() {
        let hfs = json!({ "resource_type": { "type": "keyword" } });
        let body = json!({
            "hfs_t_patient": { "mappings": { "properties": hfs } },
            "hfs_t_observation": { "mappings": {
                "_meta": { "owner": "ops" }, "properties": hfs
            } },
            "hfs_t_encounter": { "mappings": {
                "_meta": { SCHEMA_VERSION_META_KEY: SCHEMA_VERSION }, "properties": hfs
            } },
            "hfs_t_condition": { "mappings": {
                "_meta": { SCHEMA_VERSION_META_KEY: SCHEMA_VERSION + 1 }, "properties": hfs
            } },
            "hfs_not_ours": { "mappings": { "_meta": { "x": 1 } } }
        });

        let (stale, current) = stale_indices(&body);
        assert_eq!(
            stale,
            vec![
                (
                    "hfs_t_observation".to_string(),
                    Some(json!({ "owner": "ops" }))
                ),
                ("hfs_t_patient".to_string(), None),
            ]
        );
        assert_eq!(current, 2);
        assert_eq!(stale_indices(&json!({})), (Vec::new(), 0));
        assert_eq!(stale_indices(&json!("not an object")), (Vec::new(), 0));
    }

    /// #1335: `PUT _mapping` replaces `_meta`, so the marker is merged into
    /// what is there; and the body is the mapping half only.
    #[test]
    fn test_reconcile_mapping_body() {
        let config = ElasticsearchConfig::default();

        let plain = reconcile_mapping_body(&config, None);
        assert_eq!(plain, create_index_mapping(&config)["mappings"]);
        assert!(plain.get("settings").is_none());

        let existing = json!({ "owner": "ops", SCHEMA_VERSION_META_KEY: 0 });
        let merged = reconcile_mapping_body(&config, Some(&existing));
        assert_eq!(
            merged["_meta"],
            json!({ "owner": "ops", SCHEMA_VERSION_META_KEY: SCHEMA_VERSION })
        );
        assert_eq!(merged["properties"], plain["properties"]);

        assert!(has_foreign_meta(Some(&existing)));
        assert!(!has_foreign_meta(Some(
            &json!({ SCHEMA_VERSION_META_KEY: 0 })
        )));
        assert!(!has_foreign_meta(None));
    }

    /// #1335: which `PUT _mapping` failures are worth another attempt.
    #[test]
    fn test_classify_mapping_failure() {
        assert_eq!(classify_mapping_failure(404, ""), ReconcileOutcome::Gone);
        for status in [409, 429, 500, 503] {
            assert!(
                matches!(
                    classify_mapping_failure(status, ""),
                    ReconcileOutcome::Transient(_)
                ),
                "{status}"
            );
        }
        for status in [400, 401, 403] {
            assert!(
                matches!(
                    classify_mapping_failure(status, ""),
                    ReconcileOutcome::Rejected(_)
                ),
                "{status}"
            );
        }
    }

    /// #1391: only an index laid out before `search_params.date.end` holds
    /// documents without it — no marker is version 0, version 1 predates it,
    /// version 2 and later do not.
    #[test]
    fn test_predates_date_range_end() {
        assert!(predates_date_range_end(None));
        assert!(predates_date_range_end(Some(&json!({ "owner": "ops" }))));
        assert!(predates_date_range_end(Some(
            &json!({ SCHEMA_VERSION_META_KEY: 0 })
        )));
        assert!(predates_date_range_end(Some(
            &json!({ SCHEMA_VERSION_META_KEY: 1 })
        )));
        assert!(!predates_date_range_end(Some(
            &json!({ SCHEMA_VERSION_META_KEY: 2 })
        )));
        assert!(!predates_date_range_end(Some(
            &json!({ SCHEMA_VERSION_META_KEY: 3 })
        )));
    }

    /// #2394: an index recorded below version 3 holds documents without
    /// `search_params.reference.reference_target`.
    #[test]
    fn test_predates_reference_target() {
        assert!(predates_reference_target(None));
        assert!(predates_reference_target(Some(
            &json!({ SCHEMA_VERSION_META_KEY: 2 })
        )));
        assert!(!predates_reference_target(Some(
            &json!({ SCHEMA_VERSION_META_KEY: 3 })
        )));
        let mapping = create_index_mapping(&ElasticsearchConfig::default());
        assert_eq!(
            mapping["mappings"]["properties"]["search_params"]["properties"]["reference"]["properties"]
                ["reference_target"]["type"],
            "keyword"
        );
    }

    /// #2602: an index recorded below version 4 holds documents without
    /// `search_params.quantity.high`; the mapping carries both new fields.
    #[test]
    fn test_predates_quantity_range() {
        assert!(predates_quantity_range(None));
        assert!(predates_quantity_range(Some(
            &json!({ SCHEMA_VERSION_META_KEY: 3 })
        )));
        assert!(!predates_quantity_range(Some(
            &json!({ SCHEMA_VERSION_META_KEY: 4 })
        )));
        let mapping = create_index_mapping(&ElasticsearchConfig::default());
        let quantity = &mapping["mappings"]["properties"]["search_params"]["properties"]["quantity"]
            ["properties"];
        assert_eq!(quantity["high"]["type"], "double");
        assert_eq!(quantity["canonical_high"]["type"], "double");
        assert_eq!(quantity["range_high"]["type"], "double");
        assert_eq!(quantity["canonical_range_high"]["type"], "double");
        assert_eq!(quantity["sort_name"]["type"], "keyword");
    }

    /// #2602: the warning names the remedy, once.
    #[test]
    #[tracing_test::traced_test]
    fn test_warn_quantity_reindex_needed_message() {
        warn_quantity_reindex_needed(&[]);
        assert!(!logs_contain("#2602"));
        warn_quantity_reindex_needed(&["hfs_t_condition".to_string()]);
        assert!(logs_contain("quantity.high"));
        assert!(logs_contain("$reindex"));
    }

    /// #2394: the warning names the field and the remedy, once.
    #[test]
    #[tracing_test::traced_test]
    fn test_warn_reference_reindex_needed_message() {
        warn_reference_reindex_needed(&[]);
        assert!(!logs_contain("#2394"));
        warn_reference_reindex_needed(&["hfs_t_patient".to_string()]);
        assert!(logs_contain("reference_target"));
        assert!(logs_contain("$reindex"));
    }

    /// #1391: an empty index has nothing to reindex; one whose count could not
    /// be read is assumed to hold documents.
    #[test]
    fn test_indices_holding_documents() {
        let names = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let counts = parse_document_counts(&json!({ "indices": {
            "hfs_t_full": { "primaries": { "docs": { "count": 7 } } },
            "hfs_t_empty": { "primaries": { "docs": { "count": 0 } } },
            "hfs_t_garbled": { "primaries": {} },
        } }));
        assert_eq!(counts.len(), 2);
        assert_eq!(
            indices_holding_documents(
                &names(&[
                    "hfs_t_empty",
                    "hfs_t_full",
                    "hfs_t_unknown",
                    "hfs_t_garbled"
                ]),
                &counts
            ),
            names(&["hfs_t_full", "hfs_t_unknown", "hfs_t_garbled"])
        );
        assert!(indices_holding_documents(&names(&["hfs_t_empty"]), &counts).is_empty());
        assert!(parse_document_counts(&json!({})).is_empty());
        assert!(parse_document_counts(&json!("nope")).is_empty());
    }

    /// #1391: the warning names what is lost and how to get it back, in one
    /// event, and is never emitted for no index.
    #[test]
    #[tracing_test::traced_test]
    fn test_warn_reindex_needed_message() {
        warn_reindex_needed(&[]);
        assert!(!logs_contain("#1391"));

        let many: Vec<String> = (0..8).map(|n| format!("hfs_t_type{n}")).collect();
        warn_reindex_needed(&many);
        logs_assert(|lines: &[&str]| {
            let warnings: Vec<_> = lines.iter().filter(|l| l.contains("WARN")).collect();
            assert_eq!(warnings.len(), 1, "{lines:?}");
            let line = warnings[0];
            for needle in [
                "before #1391",
                "search_params.date.end",
                "eq, ne, gt, ge, le, eb or ap",
                "$reindex",
                "indices=8",
                "hfs_t_type0, hfs_t_type1, hfs_t_type2, hfs_t_type3, hfs_t_type4",
            ] {
                assert!(line.contains(needle), "{needle:?} missing from {line}");
            }
            assert!(
                !line.contains("hfs_t_type5"),
                "the sample is capped: {line}"
            );
            Ok(())
        });
    }

    // -- The whole pass, against a stub cluster ------------------------------

    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A stub cluster whose `_mapping` lists `indices` (name, `_meta`), whose
    /// `PUT _mapping` answers `put_status`, and whose `_stats` answers with the
    /// given document counts (`None`: the request fails with a `500`).
    async fn stub_cluster(
        indices: &[(&str, Option<Value>)],
        put_status: u16,
        counts: Option<&[(&str, u64)]>,
    ) -> MockServer {
        let server = MockServer::start().await;
        let listing: serde_json::Map<String, Value> = indices
            .iter()
            .map(|(name, meta)| {
                let mut mappings =
                    json!({ "properties": { "resource_type": { "type": "keyword" } } });
                if let Some(meta) = meta {
                    mappings["_meta"] = meta.clone();
                }
                (name.to_string(), json!({ "mappings": mappings }))
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/hfs_*/_mapping"))
            .respond_with(ResponseTemplate::new(200).set_body_json(Value::Object(listing)))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path_regex("^/.+/_mapping$"))
            .respond_with(
                ResponseTemplate::new(put_status).set_body_json(json!({ "acknowledged": true })),
            )
            .mount(&server)
            .await;
        let stats = match counts {
            Some(counts) => ResponseTemplate::new(200).set_body_json(json!({
                "indices": counts.iter().map(|(name, count)| (
                    name.to_string(),
                    json!({ "primaries": { "docs": { "count": count } } }),
                )).collect::<serde_json::Map<_, _>>()
            })),
            None => ResponseTemplate::new(500).set_body_string("stubbed"),
        };
        Mock::given(method("GET"))
            .and(path_regex("^/.+/_stats/docs$"))
            .respond_with(stats)
            .mount(&server)
            .await;
        server
    }

    fn backend_on(server: &MockServer) -> ElasticsearchBackend {
        ElasticsearchBackend::new(ElasticsearchConfig {
            nodes: vec![server.uri()],
            request_timeout_ms: 2_000,
            ..Default::default()
        })
        .expect("client construction is lazy")
    }

    /// The `WARN` lines about documents lacking `search_params.date.end`.
    fn reindex_warnings(lines: &[&str]) -> Vec<String> {
        lines
            .iter()
            .filter(|l| l.contains("WARN") && l.contains("before #1391"))
            .map(|l| l.to_string())
            .collect()
    }

    fn v(version: u64) -> Option<Value> {
        Some(json!({ SCHEMA_VERSION_META_KEY: version }))
    }

    /// #1391: several old indices with documents give one warning for the
    /// pass, naming the indices that hold documents and not the empty one.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn startup_warns_once_for_old_indices_that_hold_documents() {
        let server = stub_cluster(
            &[
                ("hfs_t_patient", v(1)),
                ("hfs_t_encounter", None),
                ("hfs_t_empty", v(1)),
                ("hfs_t_current", v(SCHEMA_VERSION)),
            ],
            200,
            Some(&[
                ("hfs_t_patient", 12),
                ("hfs_t_encounter", 3),
                ("hfs_t_empty", 0),
            ]),
        )
        .await;

        let report = reconcile_index_mappings(&backend_on(&server)).await;
        assert_eq!((report.updated, report.current, report.failed), (3, 1, 0));

        logs_assert(|lines: &[&str]| {
            let warnings = reindex_warnings(lines);
            assert_eq!(warnings.len(), 1, "{lines:?}");
            assert!(warnings[0].contains("indices=2"), "{}", warnings[0]);
            assert!(
                warnings[0].contains("hfs_t_encounter, hfs_t_patient"),
                "{}",
                warnings[0]
            );
            assert!(!warnings[0].contains("hfs_t_empty"), "{}", warnings[0]);
            Ok(())
        });
    }

    /// #2602: upgrading a version-3 index holding documents rewrites no
    /// document: no `_update_by_query` (or any other write) is sent, only the
    /// mapping update and the read-only lookups.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn quantity_upgrade_sends_no_update_by_query() {
        let server = stub_cluster(
            &[("hfs_t_condition", v(3))],
            200,
            Some(&[("hfs_t_condition", 7)]),
        )
        .await;
        let report = reconcile_index_mappings(&backend_on(&server)).await;
        assert_eq!((report.updated, report.failed), (1, 0));
        // Let any (unwanted) spawned background request land.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let requests = server.received_requests().await.unwrap();
        assert!(!requests.is_empty());
        for request in &requests {
            assert!(
                !request.url.path().contains("_update_by_query"),
                "unexpected rewrite: {} {}",
                request.method,
                request.url
            );
            if request.method.as_str() != "GET" {
                assert!(
                    request.url.path().ends_with("/_mapping"),
                    "only the mapping update may write: {} {}",
                    request.method,
                    request.url
                );
            }
        }
    }

    /// #1391: an index with nothing in it, or already at version 2, is not
    /// worth a warning — and a current one is not even counted.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn startup_does_not_warn_for_an_empty_or_current_index() {
        let server = stub_cluster(
            &[("hfs_t_empty", v(1)), ("hfs_t_unmarked_empty", None)],
            200,
            Some(&[("hfs_t_empty", 0), ("hfs_t_unmarked_empty", 0)]),
        )
        .await;
        assert_eq!(
            reconcile_index_mappings(&backend_on(&server)).await.updated,
            2
        );

        let current = stub_cluster(
            &[("hfs_t_patient", v(SCHEMA_VERSION))],
            200,
            Some(&[("hfs_t_patient", 100)]),
        )
        .await;
        assert_eq!(
            reconcile_index_mappings(&backend_on(&current))
                .await
                .current,
            1
        );
        let stats_requests = current
            .received_requests()
            .await
            .expect("request recording is on")
            .into_iter()
            .filter(|r| r.url.path().contains("_stats"))
            .count();
        assert_eq!(stats_requests, 0);

        logs_assert(|lines: &[&str]| {
            assert!(reindex_warnings(lines).is_empty(), "{lines:?}");
            Ok(())
        });
    }

    /// #1391: when the documents cannot be counted the warning is given
    /// anyway.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn startup_warns_when_the_count_is_unknown() {
        let uncounted = stub_cluster(&[("hfs_t_patient", v(1))], 200, None).await;
        reconcile_index_mappings(&backend_on(&uncounted)).await;
        logs_assert(|lines: &[&str]| {
            assert_eq!(reindex_warnings(lines).len(), 1, "{lines:?}");
            Ok(())
        });
    }

    /// When the mapping could not be updated there is no warning: the failure
    /// has its own error, and the index is retried.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn startup_does_not_warn_when_the_mapping_update_failed() {
        let refused = stub_cluster(
            &[("hfs_t_patient", v(1))],
            400,
            Some(&[("hfs_t_patient", 5)]),
        )
        .await;
        let report = reconcile_index_mappings(&backend_on(&refused)).await;
        assert_eq!((report.updated, report.failed), (0, 1));
        logs_assert(|lines: &[&str]| {
            assert!(reindex_warnings(lines).is_empty(), "{lines:?}");
            Ok(())
        });
    }

    /// #1506: an index the startup pass already brought up to date is not read
    /// or warned about again by the write path on the same backend.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn the_write_path_skips_an_index_the_startup_pass_reconciled() {
        let server = stub_cluster(
            &[("hfs_t_patient", v(1))],
            200,
            Some(&[("hfs_t_patient", 4)]),
        )
        .await;
        let backend = backend_on(&server);
        reconcile_index_mappings(&backend).await;
        reconcile_index(&backend, "hfs_t_patient").await;

        let single_reads = server
            .received_requests()
            .await
            .expect("request recording is on")
            .into_iter()
            .filter(|r| r.method.as_str() == "GET" && r.url.path() == "/hfs_t_patient/_mapping")
            .count();
        assert_eq!(single_reads, 0);
        logs_assert(|lines: &[&str]| {
            assert_eq!(reindex_warnings(lines).len(), 1, "{lines:?}");
            Ok(())
        });
    }

    /// #1391: the write path reconciles an index the startup pass did not see;
    /// the same rule applies there, once per index.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn reconcile_index_warns_only_for_an_old_index_with_documents() {
        let server = stub_cluster(
            &[("hfs_t_patient", v(1))],
            200,
            Some(&[("hfs_t_patient", 4)]),
        )
        .await;
        let backend = backend_on(&server);
        // The listing above answers `hfs_t_patient` for any single-index read.
        Mock::given(method("GET"))
            .and(path("/hfs_t_patient/_mapping"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "hfs_t_patient": { "mappings": {
                    "_meta": { SCHEMA_VERSION_META_KEY: 1 },
                    "properties": { "resource_type": { "type": "keyword" } }
                } }
            })))
            .mount(&server)
            .await;
        reconcile_index(&backend, "hfs_t_patient").await;
        reconcile_index(&backend, "hfs_t_patient").await;

        logs_assert(|lines: &[&str]| {
            assert_eq!(reindex_warnings(lines).len(), 1, "{lines:?}");
            Ok(())
        });

        let empty = stub_cluster(
            &[("hfs_t_patient", v(1))],
            200,
            Some(&[("hfs_t_patient", 0)]),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/hfs_t_patient/_mapping"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "hfs_t_patient": { "mappings": {
                    "_meta": { SCHEMA_VERSION_META_KEY: 1 },
                    "properties": { "resource_type": { "type": "keyword" } }
                } }
            })))
            .mount(&empty)
            .await;
        reconcile_index(&backend_on(&empty), "hfs_t_patient").await;
        logs_assert(|lines: &[&str]| {
            assert_eq!(reindex_warnings(lines).len(), 1, "still the one: {lines:?}");
            Ok(())
        });
    }

    /// #1050: which existing indices the startup pass raises. An explicit
    /// value beats the cluster default, an index already above the target is
    /// never lowered, and an index that reports no value is not guessed at.
    #[test]
    fn test_indices_below_nested_limit() {
        let body = json!({
            "hfs_t_provenance": {
                "settings": {},
                "defaults": { "index.mapping.nested_objects.limit": "10000" }
            },
            "hfs_t_observation": {
                "settings": { "index.mapping.nested_objects.limit": "10000" },
                "defaults": {}
            },
            "hfs_t_patient": {
                "settings": { "index.mapping.nested_objects.limit": "80000" },
                "defaults": { "index.mapping.nested_objects.limit": "10000" }
            },
            "hfs_t_encounter": {
                "settings": { "index.mapping.nested_objects.limit": "50000" }
            },
            "hfs_t_unknown": { "settings": {}, "defaults": {} }
        });

        assert_eq!(
            indices_below_nested_limit(&body, 50_000),
            vec![
                "hfs_t_observation".to_string(),
                "hfs_t_provenance".to_string()
            ]
        );
        assert!(indices_below_nested_limit(&json!({}), 50_000).is_empty());
        assert!(indices_below_nested_limit(&json!("not an object"), 50_000).is_empty());
    }

    /// #1749: which existing indices get the configured interval. Durations are
    /// compared, an explicit value beats the cluster default, and an index that
    /// reports no value is not guessed at.
    #[test]
    fn test_indices_with_other_refresh_interval() {
        let body = json!({
            "hfs_t_slow": { "settings": { "index.refresh_interval": "30s" }, "defaults": {} },
            "hfs_t_same": { "settings": { "index.refresh_interval": "1s" } },
            "hfs_t_same_in_ms": { "settings": { "index.refresh_interval": "1000ms" } },
            "hfs_t_off": { "settings": { "index.refresh_interval": "-1" } },
            "hfs_t_default": { "settings": {}, "defaults": { "index.refresh_interval": "1s" } },
            "hfs_t_explicit_over_default": {
                "settings": { "index.refresh_interval": "5s" },
                "defaults": { "index.refresh_interval": "1s" }
            },
            "hfs_t_unknown": { "settings": {}, "defaults": {} }
        });

        assert_eq!(
            indices_with_other_refresh_interval(&body, "1s"),
            vec![
                "hfs_t_explicit_over_default".to_string(),
                "hfs_t_off".to_string(),
                "hfs_t_slow".to_string()
            ]
        );
        assert_eq!(
            indices_with_other_refresh_interval(&body, "-1"),
            vec![
                "hfs_t_default".to_string(),
                "hfs_t_explicit_over_default".to_string(),
                "hfs_t_same".to_string(),
                "hfs_t_same_in_ms".to_string(),
                "hfs_t_slow".to_string()
            ]
        );
        // A target this crate cannot read falls back to comparing text.
        assert_eq!(
            indices_with_other_refresh_interval(&body, "1.5s").len(),
            6,
            "every index with a value differs from an unreadable target"
        );
        assert!(indices_with_other_refresh_interval(&json!({}), "1s").is_empty());
        assert!(indices_with_other_refresh_interval(&json!("nope"), "1s").is_empty());
    }

    /// A stub cluster answering `GET _settings` with `listing` and every
    /// `PUT _settings` with `put_status`.
    async fn settings_cluster(listing: Value, put_status: u16) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex("^/hfs_\\*/_settings/.*$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(listing))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path_regex("^/.+/_settings$"))
            .respond_with(
                ResponseTemplate::new(put_status).set_body_json(json!({ "acknowledged": true })),
            )
            .mount(&server)
            .await;
        server
    }

    async fn settings_puts(server: &MockServer) -> Vec<wiremock::Request> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.method.as_str() == "PUT" && r.url.path().ends_with("/_settings"))
            .collect()
    }

    #[tokio::test]
    async fn apply_refresh_interval_sets_only_the_indices_that_differ() {
        let server = settings_cluster(
            json!({
                "hfs_t_patient": { "settings": { "index.refresh_interval": "30s" } },
                "hfs_t_encounter": { "settings": { "index.refresh_interval": "1000ms" } },
                "hfs_t_basic": { "settings": {}, "defaults": { "index.refresh_interval": "1s" } },
                "hfs_t_group": { "settings": { "index.refresh_interval": "-1" } }
            }),
            200,
        )
        .await;

        let changed = apply_refresh_interval(&backend_on(&server))
            .await
            .expect("apply");
        assert_eq!(changed, 2);

        let puts = settings_puts(&server).await;
        assert_eq!(puts.len(), 1);
        assert_eq!(puts[0].url.path(), "/hfs_t_group,hfs_t_patient/_settings");
        let body: Value = serde_json::from_slice(&puts[0].body).unwrap();
        assert_eq!(body, json!({ "index.refresh_interval": "1s" }));
    }

    #[tokio::test]
    async fn apply_refresh_interval_is_a_no_op_when_every_index_matches() {
        let server = settings_cluster(
            json!({ "hfs_t_patient": { "settings": { "index.refresh_interval": "1s" } } }),
            200,
        )
        .await;
        assert_eq!(
            apply_refresh_interval(&backend_on(&server)).await.unwrap(),
            0
        );
        assert!(settings_puts(&server).await.is_empty());

        // No indices at all.
        let server = settings_cluster(json!({}), 200).await;
        assert_eq!(
            apply_refresh_interval(&backend_on(&server)).await.unwrap(),
            0
        );
        assert!(settings_puts(&server).await.is_empty());
    }

    #[tokio::test]
    async fn apply_refresh_interval_reports_a_failed_read_or_write() {
        let server = settings_cluster(
            json!({ "hfs_t_patient": { "settings": { "index.refresh_interval": "30s" } } }),
            403,
        )
        .await;
        let error = apply_refresh_interval(&backend_on(&server))
            .await
            .expect_err("a refused update is an error");
        assert!(error.to_string().contains("403"), "{error}");

        // The listing itself failing.
        let server = MockServer::start().await;
        let error = apply_refresh_interval(&backend_on(&server))
            .await
            .expect_err("an unanswered read is an error");
        assert!(error.to_string().contains("settings"), "{error}");
    }

    /// Many indices go in chunks, so the request URL stays short.
    #[tokio::test]
    async fn apply_refresh_interval_chunks_large_clusters() {
        let listing: serde_json::Map<String, Value> = (0..120)
            .map(|i| {
                (
                    format!("hfs_t_type{i:03}"),
                    json!({ "settings": { "index.refresh_interval": "30s" } }),
                )
            })
            .collect();
        let server = settings_cluster(Value::Object(listing), 200).await;
        assert_eq!(
            apply_refresh_interval(&backend_on(&server)).await.unwrap(),
            120
        );
        assert_eq!(settings_puts(&server).await.len(), 3);
    }
}
