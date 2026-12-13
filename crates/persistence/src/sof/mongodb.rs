//! MongoDB in-DB SQL-on-FHIR runner.
//!
//! [`MongoInDbRunner`] compiles a ViewDefinition to a MongoDB aggregation
//! pipeline (via [`compile_view_definition_mongo`](super::compiler::compile_view_definition_mongo))
//! and executes it directly against the `resources` collection, bypassing
//! in-process FHIRPath evaluation. Resources are stored as native BSON
//! sub-documents under `data`, so the emitted pipeline navigates them with
//! `$getField`/dotted paths.
//!
//! The runtime filters that depend on the request (tenant, `_since`, stored
//! FHIR version, row limit) are layered onto the compiled pipeline here: a
//! leading `$match` constrains the tenant (`last_updated` for `since`,
//! `fhir_version` for a version-restricted run), and a trailing `$limit` caps
//! the output.
//!
//! The cursor loop runs in a `tokio::spawn` task whose `JoinHandle` is watched
//! by [`watch_row_producer`](crate::core::sof_runner::watch_row_producer) so a
//! panic or cancellation reaches the consumer as an `Err` item instead of a
//! silent end of stream.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::FutureExt as _;
use mongodb::bson::{Bson, DateTime as BsonDateTime, Document, doc};
use mongodb::event::{EventHandler, sdam::SdamEvent};
use mongodb::options::Hint;
use mongodb::{Client, Collection};
use tokio::sync::OnceCell;
use tracing::{debug, warn};

use crate::backends::mongodb::backend::{MongoBackend, MongoBackendConfig, connect_client};
use crate::backends::mongodb::schema::{RESOURCES_IDENTITY_INDEX, RESOURCES_LIVENESS_INDEX};
use crate::core::sof_runner::{
    CohortSource, PageBound, RowBatcher, RowStream, SofError, SofRunner, ViewFilters, ViewRow,
    ViewSlice, row_batch_channel, row_stream, watch_row_producer,
};
use crate::tenant::TenantContext;

use super::compiler::compile_view_definition_mongo;
use super::emit::repeat_limit_refusal;

/// Per-page resource cap for MongoDB `unionAll` (`$facet`) views so a single
/// `$facet` document stays well below MongoDB's 16 MiB BSON document limit.
pub const MONGO_UNION_MAX_SLICE_PAGE: usize = 1024;

/// Byte budget (8 MiB, half of MongoDB's 16 MiB BSON document limit) for any
/// `$in` array sent to MongoDB (leaf `ViewSlice::Ids` and cohort ID/reference
/// probes), leaving headroom for surrounding query stages and BSON framing.
pub const MONGO_IN_LIST_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Conservative per-element BSON overhead for one string in an array:
/// 1-byte type tag + up to 10-byte index cstring + NUL + 4-byte length + NUL,
/// rounded up to 24 bytes to cover document/array framing.
const BSON_STR_ELEMENT_OVERHEAD: usize = 24;

/// Conservative BSON byte size of one string entry inside an `$in` array.
pub(crate) fn bson_string_array_element_bytes(s: &str) -> usize {
    s.len().saturating_add(BSON_STR_ELEMENT_OVERHEAD)
}

/// Conservative BSON byte size of one `"Patient/<id>"` reference entry inside
/// a compartment `value_reference: { $in: [...] }` probe. Always at least as
/// large as [`bson_string_array_element_bytes`], so budgeting `FirstK` against
/// this guarantees the same reduced cohort fits both `Patient` bare-ID and
/// compartment prefixed-reference `$in` lists identically.
pub(crate) fn bson_patient_ref_element_bytes(id: &str) -> usize {
    const PATIENT_PREFIX_LEN: usize = "Patient/".len();
    let ref_len = if id.starts_with("Patient/") {
        id.len()
    } else {
        id.len().saturating_add(PATIENT_PREFIX_LEN)
    };
    ref_len.saturating_add(BSON_STR_ELEMENT_OVERHEAD)
}

/// Conservative total BSON byte size of a string slice sent in an `$in` array.
pub(crate) fn bson_in_list_bytes(items: &[String]) -> usize {
    items.iter().fold(0usize, |acc, item| {
        acc.saturating_add(bson_string_array_element_bytes(item))
    })
}

/// Truncates `items` in place so its conservative BSON `$in` array size stays
/// at or below `max_bytes`. Returns `true` if at least one item was dropped.
pub(crate) fn truncate_in_list_to_bson_budget(items: &mut Vec<String>, max_bytes: usize) -> bool {
    let mut used = 0usize;
    for (keep, item) in items.iter().enumerate() {
        let entry = bson_string_array_element_bytes(item);
        if used.saturating_add(entry) > max_bytes {
            items.truncate(keep);
            return true;
        }
        used += entry;
    }
    false
}

/// MongoDB server error codes that report an expired time budget.
const MONGO_MAX_TIME_MS_EXPIRED: i32 = 50;
const MONGO_EXCEEDED_TIME_LIMIT: i32 = 262;
const MONGO_BAD_VALUE: i32 = 2;

/// True when `error` reports a server-side deadline expiry
/// (`MaxTimeMSExpired` = 50 or `ExceededTimeLimit` = 262).
pub(crate) fn is_mongo_timeout_error(error: &mongodb::error::Error) -> bool {
    match error.kind.as_ref() {
        mongodb::error::ErrorKind::Command(cmd) => {
            matches!(
                cmd.code,
                MONGO_MAX_TIME_MS_EXPIRED | MONGO_EXCEEDED_TIME_LIMIT
            )
        }
        _ => false,
    }
}

/// True when MongoDB rejected a hinted index name because that index does not
/// exist (for example `idx_resources_live_id` when `search_offloaded = true`).
pub(crate) fn is_mongo_hint_rejected(error: &mongodb::error::Error) -> bool {
    match error.kind.as_ref() {
        mongodb::error::ErrorKind::Command(cmd) => {
            cmd.code == MONGO_BAD_VALUE
                && cmd
                    .message
                    .contains("hint provided does not correspond to an existing index")
        }
        _ => false,
    }
}

/// Clamps a positive duration to at least 1 ms because MongoDB treats
/// `maxTimeMS: 0` as "no timeout".
pub(crate) fn mongo_max_time(budget: Duration) -> Duration {
    budget.max(Duration::from_millis(1))
}

/// Remaining duration until `deadline`, or `SofError::Timeout` if expired.
pub(crate) fn remaining_mongo_budget(
    deadline: Option<Instant>,
    context: &str,
) -> Result<Option<Duration>, SofError> {
    let Some(deadline) = deadline else {
        return Ok(None);
    };
    match deadline.checked_duration_since(Instant::now()) {
        Some(rem) if !rem.is_zero() => Ok(Some(mongo_max_time(rem))),
        _ => Err(SofError::Timeout(format!("{context}: time budget expired"))),
    }
}

/// A failure of the running pipeline under `context`: a server-side timeout
/// (codes 50 / 262) becomes [`SofError::Timeout`], a `repeat` traversal
/// refusal becomes [`SofError::InvalidViewDefinition`], else
/// [`SofError::Backend`].
pub(crate) fn pipeline_error(context: &str, e: mongodb::error::Error) -> SofError {
    if is_mongo_timeout_error(&e) {
        return SofError::Timeout(format!("{context}: {e}"));
    }
    let text = e.to_string();
    repeat_limit_refusal(&text).unwrap_or_else(|| SofError::Backend(format!("{context}: {text}")))
}

/// True when a ViewDefinition JSON contains any non-empty `unionAll` clause.
pub(crate) fn view_has_union_all(view: &serde_json::Value) -> bool {
    match view {
        serde_json::Value::Object(map) => {
            if map
                .get("unionAll")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|arr| !arr.is_empty())
            {
                return true;
            }
            map.values().any(view_has_union_all)
        }
        serde_json::Value::Array(items) => items.iter().any(view_has_union_all),
        _ => false,
    }
}

/// Builds the final MongoDB aggregation pipeline from a compiled view pipeline
/// and request-level [`ViewFilters`].
///
/// Merges `tenant_id`, optional slice `id` bounds, `_since`, and stored
/// `fhir_version` into stage 0's `$match` (alongside `resource_type` and
/// `is_deleted: false`) so the liveness/identity index serves the scan directly.
/// When a slice is active, inserts `$sort: { id: 1 }` immediately after stage 0
/// so rows within the page are emitted in deterministic order. When `limit` is
/// set, pushes `{ "$limit": limit }` into every `$facet` branch sub-pipeline as
/// well as at the outer pipeline tail so wide `unionAll` views cannot overflow
/// MongoDB's 16 MiB `$facet` document cap.
pub(crate) fn build_mongo_pipeline(
    mut compiled_pipeline: Vec<Document>,
    tenant_id: &str,
    filters: &ViewFilters,
) -> Vec<Document> {
    let mut stage0 = doc! { "tenant_id": tenant_id };
    if compiled_pipeline
        .first()
        .and_then(|d| d.get_document("$match").ok())
        .is_some()
    {
        let lead = compiled_pipeline.remove(0);
        if let Ok(lead_match) = lead.get_document("$match") {
            for (k, v) in lead_match {
                stage0.insert(k.clone(), v.clone());
            }
        }
    }

    match &filters.slice {
        Some(ViewSlice::Range { after, through }) => {
            let id_bounds = if after.is_empty() {
                doc! { "$lte": through }
            } else {
                doc! { "$gt": after, "$lte": through }
            };
            stage0.insert("id", id_bounds);
        }
        Some(ViewSlice::Ids(ids)) => {
            stage0.insert("id", doc! { "$in": ids.as_ref() });
        }
        None => {}
    }

    if let Some(since) = filters.since {
        stage0.insert(
            "last_updated",
            doc! { "$gte": BsonDateTime::from_millis(since.timestamp_millis()) },
        );
    }

    if let Some(version) = filters.fhir_version {
        stage0.insert("fhir_version", version.as_mime_param());
    }

    let extra = usize::from(filters.slice.is_some()) + usize::from(filters.limit.is_some()) + 1;
    let mut pipeline = Vec::with_capacity(compiled_pipeline.len() + extra);
    pipeline.push(doc! { "$match": stage0 });

    if filters.slice.is_some() {
        pipeline.push(doc! { "$sort": { "id": 1 } });
    }

    for mut stage in compiled_pipeline {
        if let Some(limit) = filters.limit
            && let Ok(facet) = stage.get_document_mut("$facet")
        {
            for (_, branch) in facet.iter_mut() {
                if let Bson::Array(stages) = branch {
                    stages.push(Bson::Document(doc! { "$limit": limit as i64 }));
                }
            }
        }
        pipeline.push(stage);
    }

    if let Some(limit) = filters.limit {
        pipeline.push(doc! { "$limit": limit as i64 });
    }

    pipeline
}

/// Chooses the initial index hint for MongoDB slice queries: the identity
/// index when `search_offloaded` is enabled (because `idx_resources_live_id`
/// is not created in that mode), else the covering liveness index (with
/// automatic fallback to the identity index if the server rejects the hint).
pub(crate) fn initial_slice_hint(search_offloaded: bool) -> &'static str {
    if search_offloaded {
        RESOURCES_IDENTITY_INDEX
    } else {
        RESOURCES_LIVENESS_INDEX
    }
}

/// Computes the next [`PageBound`] for `resource_type` after `after` on
/// MongoDB, choosing the initial index hint from `search_offloaded` and
/// falling back from [`RESOURCES_LIVENESS_INDEX`] to
/// [`RESOURCES_IDENTITY_INDEX`] when the liveness index is absent.
pub(crate) async fn mongo_peek_page_bound(
    collection: &Collection<Document>,
    tenant: &TenantContext,
    resource_type: &str,
    after: &str,
    max: usize,
    budget: Option<Duration>,
    search_offloaded: bool,
) -> Result<PageBound, SofError> {
    let deadline = budget.map(|b| Instant::now() + b);
    let mut filter = doc! {
        "tenant_id": tenant.tenant_id().as_str(),
        "resource_type": resource_type,
        "is_deleted": false,
    };
    if !after.is_empty() {
        filter.insert("id", doc! { "$gt": after });
    }

    let probe_limit = i64::try_from(max.saturating_add(1)).unwrap_or(i64::MAX);

    let mut hint_name = initial_slice_hint(search_offloaded);
    let mut cursor = loop {
        let mut op = collection
            .find(filter.clone())
            .sort(doc! { "id": 1 })
            .projection(doc! { "id": 1, "_id": 0 })
            .limit(probe_limit)
            .hint(Hint::Name(hint_name.to_owned()));
        if let Some(rem) = remaining_mongo_budget(deadline, "peek_page_bound")? {
            op = op.max_time(rem);
        }
        match op.await {
            Ok(cursor) => break cursor,
            Err(e) if hint_name == RESOURCES_LIVENESS_INDEX && is_mongo_hint_rejected(&e) => {
                warn!(
                    error = %e,
                    hint = hint_name,
                    fallback = RESOURCES_IDENTITY_INDEX,
                    "Liveness index missing for peek_page_bound; falling back to identity index"
                );
                hint_name = RESOURCES_IDENTITY_INDEX;
            }
            Err(e) => return Err(pipeline_error("peek_page_bound", e)),
        }
    };

    let mut count = 0usize;
    let mut through: Option<String> = None;
    let mut has_more = false;
    while cursor
        .advance()
        .await
        .map_err(|e| pipeline_error("peek_page_bound cursor", e))?
    {
        if count == max {
            has_more = true;
            break;
        }
        let doc = cursor
            .deserialize_current()
            .map_err(|e| SofError::Backend(format!("peek_page_bound decode: {e}")))?;
        let id = doc
            .get_str("id")
            .map_err(|e| SofError::Backend(format!("peek_page_bound missing id: {e}")))?;
        through = Some(id.to_owned());
        count += 1;
    }

    Ok(PageBound {
        count,
        through,
        has_more,
    })
}

/// SQL-on-FHIR runner that compiles ViewDefinitions to MongoDB aggregation
/// pipelines.
pub struct MongoInDbRunner {
    /// Shared (lazily initialised) client cell — the same pool the backend uses.
    client: Arc<OnceCell<Client>>,
    config: MongoBackendConfig,
    /// The backend's topology-event handler (#2411), registered on the shared
    /// client if this runner is the one that builds it. `None` for a runner made
    /// with [`Self::new`] alone: a client it builds registers none.
    topology_events: Option<EventHandler<SdamEvent>>,
    /// Where a run with `patient`/`group` filters goes: the pipeline compiler
    /// has no compartment predicate yet, so those runs are handed to another
    /// runner (the backend wires the in-process engine over a scan of the
    /// same collection) instead of failing as uncompilable.
    compartment_fallback: Option<Arc<dyn SofRunner>>,
    /// Optional per-statement time limit installed by
    /// [`SofRunner::with_statement_timeout`].
    statement_timeout: Option<Duration>,
}

impl MongoInDbRunner {
    /// Creates a runner sharing the backend's client cell and configuration.
    pub fn new(client: Arc<OnceCell<Client>>, config: MongoBackendConfig) -> Self {
        Self {
            client,
            config,
            topology_events: None,
            compartment_fallback: None,
            statement_timeout: None,
        }
    }

    /// Registers `handler` on the shared client if this runner builds it
    /// (#2411). The backend passes its own, so the client reports to that
    /// backend's write-topology memo whichever collaborator builds it first.
    pub(crate) fn with_topology_events(mut self, handler: EventHandler<SdamEvent>) -> Self {
        self.topology_events = Some(handler);
        self
    }

    /// Routes runs that carry `patient`/`group` filters to `runner`. Without
    /// one, such a run is refused as uncompilable.
    pub fn with_compartment_fallback(mut self, runner: Arc<dyn SofRunner>) -> Self {
        self.compartment_fallback = Some(runner);
        self
    }

    /// Resolves the `resources` collection, initialising the shared client on
    /// first use.
    async fn resources(&self) -> Result<Collection<Document>, SofError> {
        let client = self
            .client
            .get_or_try_init(|| connect_client(&self.config, self.topology_events.clone()))
            .await
            .map_err(|e| SofError::Storage(e.to_string()))?;
        Ok(client
            .database(&self.config.database_name)
            .collection(MongoBackend::RESOURCES_COLLECTION))
    }

    /// Resolves the `search_index` collection, initialising the shared client
    /// on first use.
    async fn search_index(&self) -> Result<Collection<Document>, SofError> {
        let client = self
            .client
            .get_or_try_init(|| connect_client(&self.config, self.topology_events.clone()))
            .await
            .map_err(|e| SofError::Storage(e.to_string()))?;
        Ok(client
            .database(&self.config.database_name)
            .collection(MongoBackend::SEARCH_INDEX_COLLECTION))
    }
}

#[async_trait::async_trait]
impl SofRunner for MongoInDbRunner {
    fn runner_name(&self) -> &'static str {
        "mongo-indb"
    }

    fn with_statement_timeout(&self, budget: Duration) -> Option<Arc<dyn SofRunner>> {
        let compartment_fallback = self.compartment_fallback.as_ref().map(|runner| {
            runner
                .with_statement_timeout(budget)
                .unwrap_or_else(|| Arc::clone(runner))
        });
        Some(Arc::new(Self {
            client: Arc::clone(&self.client),
            config: self.config.clone(),
            topology_events: self.topology_events.clone(),
            compartment_fallback,
            statement_timeout: Some(budget),
        }))
    }

    fn supports_slices(&self) -> bool {
        true
    }

    fn supports_cohort(&self) -> bool {
        !self.config.search_offloaded
    }

    async fn cohort_resource_ids(
        &self,
        tenant: &TenantContext,
        fhir_version: helios_fhir::FhirVersion,
        resource_type: &str,
        source: CohortSource<'_>,
        cap: usize,
    ) -> Result<Option<(Vec<String>, bool)>, SofError> {
        if !self.supports_cohort() {
            return Ok(None);
        }
        let deadline = self.statement_timeout.map(|b| Instant::now() + b);
        match source {
            CohortSource::FirstK {
                k,
                stored_version,
                since,
            } => {
                let limit = k.min(cap);
                let probe_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
                let collection = self.resources().await?;
                let mut filter = doc! {
                    "tenant_id": tenant.tenant_id().as_str(),
                    "resource_type": resource_type,
                    "is_deleted": false,
                };
                if let Some(version) = stored_version {
                    filter.insert("fhir_version", version.as_mime_param());
                }
                if let Some(since) = since {
                    filter.insert(
                        "last_updated",
                        doc! { "$gte": BsonDateTime::from_millis(since.timestamp_millis()) },
                    );
                }
                let mut hint_name = initial_slice_hint(false);
                let mut cursor = loop {
                    let mut op = collection
                        .find(filter.clone())
                        .sort(doc! { "id": 1 })
                        .projection(doc! { "id": 1, "_id": 0 })
                        .limit(probe_limit)
                        .hint(Hint::Name(hint_name.to_owned()));
                    if let Some(rem) = remaining_mongo_budget(deadline, "cohort FirstK")? {
                        op = op.max_time(rem);
                    }
                    match op.await {
                        Ok(c) => break c,
                        Err(e)
                            if hint_name == RESOURCES_LIVENESS_INDEX
                                && is_mongo_hint_rejected(&e) =>
                        {
                            hint_name = RESOURCES_IDENTITY_INDEX;
                        }
                        Err(e) => return Err(pipeline_error("cohort FirstK", e)),
                    }
                };
                let mut ids = Vec::with_capacity(limit.min(1024));
                let mut used_bytes = 0usize;
                let mut capped = false;
                while cursor
                    .advance()
                    .await
                    .map_err(|e| pipeline_error("cohort FirstK cursor", e))?
                {
                    if ids.len() == limit {
                        capped = true;
                        break;
                    }
                    let doc = cursor
                        .deserialize_current()
                        .map_err(|e| SofError::Backend(format!("cohort FirstK decode: {e}")))?;
                    let id = doc
                        .get_str("id")
                        .map_err(|e| SofError::Backend(format!("cohort FirstK missing id: {e}")))?;
                    let entry_bytes = bson_patient_ref_element_bytes(id);
                    if used_bytes.saturating_add(entry_bytes) > MONGO_IN_LIST_MAX_BYTES {
                        capped = true;
                        break;
                    }
                    used_bytes += entry_bytes;
                    ids.push(id.to_owned());
                }
                Ok(Some((ids, capped)))
            }
            CohortSource::Patients(patient_ids) => {
                if resource_type == "Patient" {
                    let mut bare: Vec<String> = patient_ids
                        .iter()
                        .map(|p| p.strip_prefix("Patient/").unwrap_or(p).to_string())
                        .collect();
                    bare.sort();
                    bare.dedup();
                    let input_capped =
                        truncate_in_list_to_bson_budget(&mut bare, MONGO_IN_LIST_MAX_BYTES);
                    if bare.is_empty() {
                        return Ok(Some((Vec::new(), input_capped)));
                    }
                    let probe_limit = i64::try_from(cap.saturating_add(1)).unwrap_or(i64::MAX);
                    let collection = self.resources().await?;
                    let filter = doc! {
                        "tenant_id": tenant.tenant_id().as_str(),
                        "resource_type": "Patient",
                        "is_deleted": false,
                        "id": { "$in": bare },
                    };
                    let mut op = collection
                        .find(filter)
                        .sort(doc! { "id": 1 })
                        .projection(doc! { "id": 1, "_id": 0 })
                        .limit(probe_limit);
                    if let Some(rem) = remaining_mongo_budget(deadline, "cohort PatientIds")? {
                        op = op.max_time(rem);
                    }
                    let mut cursor = op
                        .await
                        .map_err(|e| pipeline_error("cohort PatientIds", e))?;
                    let mut ids = Vec::with_capacity(cap.min(1024));
                    let mut used_bytes = 0usize;
                    let mut capped = input_capped;
                    while cursor
                        .advance()
                        .await
                        .map_err(|e| pipeline_error("cohort PatientIds cursor", e))?
                    {
                        if ids.len() == cap {
                            capped = true;
                            break;
                        }
                        let doc = cursor.deserialize_current().map_err(|e| {
                            SofError::Backend(format!("cohort PatientIds decode: {e}"))
                        })?;
                        let id = doc.get_str("id").map_err(|e| {
                            SofError::Backend(format!("cohort PatientIds missing id: {e}"))
                        })?;
                        let entry_bytes = bson_string_array_element_bytes(id);
                        if used_bytes.saturating_add(entry_bytes) > MONGO_IN_LIST_MAX_BYTES {
                            capped = true;
                            break;
                        }
                        used_bytes += entry_bytes;
                        ids.push(id.to_owned());
                    }
                    Ok(Some((ids, capped)))
                } else {
                    let params =
                        helios_fhir::compartment_params(fhir_version, "Patient", resource_type);
                    if params.is_empty() {
                        return Ok(None);
                    }
                    let mut refs: Vec<String> = patient_ids
                        .iter()
                        .map(|p| {
                            if p.starts_with("Patient/") {
                                p.clone()
                            } else {
                                format!("Patient/{p}")
                            }
                        })
                        .collect();
                    refs.sort();
                    refs.dedup();
                    let input_capped =
                        truncate_in_list_to_bson_budget(&mut refs, MONGO_IN_LIST_MAX_BYTES);
                    if refs.is_empty() {
                        return Ok(Some((Vec::new(), input_capped)));
                    }
                    let param_names: Vec<&str> = params.to_vec();
                    let collection = self.search_index().await?;
                    let filter = doc! {
                        "tenant_id": tenant.tenant_id().as_str(),
                        "resource_type": resource_type,
                        "param_name": { "$in": param_names },
                        "value_reference": { "$exists": true, "$in": refs },
                    };
                    const REF_INDEX_V2: &str = "idx_search_reference_v2";
                    let mut use_hint = true;
                    let mut cursor = loop {
                        let mut op = collection
                            .find(filter.clone())
                            .projection(doc! { "resource_id": 1, "_id": 0 })
                            .sort(doc! { "resource_id": 1 });
                        if use_hint {
                            op = op.hint(Hint::Name(REF_INDEX_V2.to_owned()));
                        }
                        if let Some(rem) = remaining_mongo_budget(deadline, "cohort_resource_ids")?
                        {
                            op = op.max_time(rem);
                        }
                        match op.await {
                            Ok(c) => break c,
                            Err(e) if use_hint && is_mongo_hint_rejected(&e) => {
                                warn!(
                                    error = %e,
                                    hint = REF_INDEX_V2,
                                    "Reference v2 index missing for cohort_resource_ids; retrying unhinted"
                                );
                                use_hint = false;
                            }
                            Err(e) => return Err(pipeline_error("cohort_resource_ids", e)),
                        }
                    };

                    let mut ids = Vec::with_capacity(cap.min(1024));
                    let mut used_bytes = 0usize;
                    let mut last: Option<String> = None;
                    let mut capped = input_capped;
                    while cursor
                        .advance()
                        .await
                        .map_err(|e| pipeline_error("cohort_resource_ids cursor", e))?
                    {
                        let doc = cursor.deserialize_current().map_err(|e| {
                            SofError::Backend(format!("cohort_resource_ids decode: {e}"))
                        })?;
                        let id = doc.get_str("resource_id").map_err(|e| {
                            SofError::Backend(format!(
                                "cohort_resource_ids missing resource_id: {e}"
                            ))
                        })?;
                        if last.as_deref() == Some(id) {
                            continue;
                        }
                        if ids.len() == cap {
                            capped = true;
                            break;
                        }
                        let entry_bytes = bson_string_array_element_bytes(id);
                        if used_bytes.saturating_add(entry_bytes) > MONGO_IN_LIST_MAX_BYTES {
                            capped = true;
                            break;
                        }
                        used_bytes += entry_bytes;
                        let owned = id.to_owned();
                        last = Some(owned.clone());
                        ids.push(owned);
                    }
                    Ok(Some((ids, capped)))
                }
            }
        }
    }

    fn max_slice_page(&self, view_definition: &serde_json::Value) -> Option<usize> {
        view_has_union_all(view_definition).then_some(MONGO_UNION_MAX_SLICE_PAGE)
    }

    async fn peek_page_bound(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        after: &str,
        max: usize,
    ) -> Result<PageBound, SofError> {
        let collection = self.resources().await?;
        mongo_peek_page_bound(
            &collection,
            tenant,
            resource_type,
            after,
            max,
            self.statement_timeout,
            self.config.search_offloaded,
        )
        .await
    }

    async fn run_view(
        &self,
        tenant: &TenantContext,
        view_definition: serde_json::Value,
        filters: ViewFilters,
    ) -> Result<RowStream, SofError> {
        if !filters.patient.is_empty() || !filters.group.is_empty() {
            // Compartment filtering has no pipeline form yet: hand the run to
            // the fallback runner when the backend wired one.
            return match &self.compartment_fallback {
                Some(runner) => {
                    debug!(
                        runner = runner.runner_name(),
                        tenant = %tenant.tenant_id(),
                        "patient/group filters: delegating the view run"
                    );
                    runner.run_view(tenant, view_definition, filters).await
                }
                None => Err(SofError::Uncompilable {
                    reason: "patient/group filters are not yet supported by the MongoDB runner"
                        .to_string(),
                }),
            };
        }

        // A run restricted to one stored version (#2254) reads the view in
        // that version too, so its field types are that version's.
        let compiled = compile_view_definition_mongo(
            &view_definition,
            filters.fhir_version.unwrap_or(self.config.fhir_version),
        )?;

        match &filters.slice {
            Some(ViewSlice::Range { after, through }) if after == through || through.is_empty() => {
                return Ok(Box::pin(futures::stream::empty()));
            }
            Some(ViewSlice::Ids(ids)) if ids.is_empty() => {
                return Ok(Box::pin(futures::stream::empty()));
            }
            Some(ViewSlice::Ids(ids)) if bson_in_list_bytes(ids) > MONGO_IN_LIST_MAX_BYTES => {
                return Err(SofError::Uncompilable {
                    reason: format!(
                        "ViewSlice::Ids exceeds MongoDB {MONGO_IN_LIST_MAX_BYTES}-byte BSON $in budget"
                    ),
                });
            }
            _ => {}
        }

        debug!(
            runner = "mongo-indb",
            tenant = %tenant.tenant_id(),
            "executing compiled ViewDefinition"
        );

        let is_sliced = filters.slice.is_some();
        let pipeline =
            build_mongo_pipeline(compiled.pipeline, tenant.tenant_id().as_str(), &filters);

        let collection = self.resources().await?;
        let (tx, rx) = row_batch_channel();
        let guard_tx = tx.clone();

        let batch_size = self.config.sof_cursor_batch_size;
        let statement_timeout = self.statement_timeout;
        let search_offloaded = self.config.search_offloaded;
        let producer = tokio::spawn(async move {
            let mut batcher = RowBatcher::new(tx);
            let deadline = statement_timeout.map(|b| Instant::now() + b);
            let mut hint_name = is_sliced.then(|| initial_slice_hint(search_offloaded));
            let mut cursor = loop {
                let mut op = collection
                    .aggregate(pipeline.clone())
                    .batch_size(batch_size)
                    .with_type::<ViewRow>();
                if let Some(name) = hint_name {
                    op = op.hint(Hint::Name(name.to_owned()));
                }
                match remaining_mongo_budget(deadline, "aggregate failed") {
                    Ok(Some(rem)) => op = op.max_time(rem),
                    Ok(None) => {}
                    Err(e) => {
                        batcher.error(e).await;
                        return;
                    }
                }
                match op.await {
                    Ok(c) => break c,
                    Err(e)
                        if hint_name == Some(RESOURCES_LIVENESS_INDEX)
                            && is_mongo_hint_rejected(&e) =>
                    {
                        warn!(
                            error = %e,
                            hint = RESOURCES_LIVENESS_INDEX,
                            fallback = RESOURCES_IDENTITY_INDEX,
                            "Liveness index missing for sliced aggregate; falling back to identity index"
                        );
                        hint_name = Some(RESOURCES_IDENTITY_INDEX);
                    }
                    Err(e) => {
                        batcher.error(pipeline_error("aggregate failed", e)).await;
                        return;
                    }
                }
            };

            let mut count = 0usize;
            loop {
                // Poll the pinned `advance` future once; if it is waiting on a
                // getMore, deliver the pending rows (without awaiting, so no
                // pool connection is held while the consumer is slow), then
                // keep polling the same future. It is never re-created after
                // a partial poll, which would restart a half-started getMore.
                // (Returning on a closed receiver drops it mid-poll; harmless
                // because the cursor is dropped too.)
                let advanced = {
                    let mut advance = std::pin::pin!(cursor.advance());
                    match (&mut advance).now_or_never() {
                        Some(r) => r,
                        None => {
                            if !batcher.try_flush() {
                                return; // receiver dropped
                            }
                            advance.await
                        }
                    }
                };
                match advanced {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e) => {
                        batcher.error(pipeline_error("cursor advance", e)).await;
                        return;
                    }
                }

                // Decoded straight from the raw BSON reply: no intermediate `Document`.
                let row = match cursor.deserialize_current() {
                    Ok(v) => v,
                    Err(e) => {
                        batcher
                            .error(SofError::Backend(format!("row decode: {e}")))
                            .await;
                        return;
                    }
                };

                count += 1;
                if !batcher.push(row).await {
                    // Receiver dropped (client disconnected) — stop iterating.
                    return;
                }
            }

            batcher.finish().await;
            debug!(
                runner = "mongo-indb",
                rows = count,
                "in-DB view run complete"
            );
        });
        watch_row_producer(self.runner_name(), guard_tx, producer);

        Ok(row_stream(rx))
    }
}

#[cfg(test)]
mod tests {
    use mongodb::bson::{self, Bson, doc};

    use super::ViewRow;

    /// The cursor decodes each reply document straight from its raw bytes. For
    /// the JSON-origin values a view column can hold, that must produce the
    /// same `serde_json::Value` as the `Document` -> `from_bson` route it
    /// replaced.
    #[test]
    fn raw_row_decode_matches_the_document_route() {
        let row = doc! {
            "id": "obs-1",
            "text": "a \u{e9} string",
            "int": 42_i32,
            "long": 9_007_199_254_740_993_i64,
            "double": 1.5_f64,
            "flag": true,
            "nothing": Bson::Null,
            "nested": [[1_i32, [2_i32, Bson::Null]], [], ["x"]],
            "object": { "k": [ { "a": 1_i32 }, { "b": Bson::Null } ], "empty": {} },
            // serde_json arbitrary-precision number wrapper, as stored for decimals.
            "decimal": { "$serde_json::private::Number": "0.10" },
        };
        let bytes = bson::to_vec(&row).unwrap();

        let raw: ViewRow = bson::from_slice(&bytes).unwrap();
        let via_document: ViewRow = bson::from_bson(Bson::Document(row)).unwrap();

        assert_eq!(raw, via_document);
        assert_eq!(raw["nested"][0][1][1], serde_json::Value::Null);
        assert_eq!(raw["long"], serde_json::json!(9_007_199_254_740_993_i64));
    }

    /// BSON-only types never come out of the pipeline today (the emitter only
    /// produces JSON-derived values). Pin how the two routes treat them: a
    /// `DateTime` keeps a different extended-JSON spelling on the raw route,
    /// and `Decimal128` is rejected by both.
    #[test]
    fn raw_row_decode_of_bson_only_types_is_pinned() {
        use mongodb::bson::{DateTime, Decimal128};

        let row = doc! { "v": DateTime::from_millis(1_700_000_000_000) };
        let raw: ViewRow = bson::from_slice(&bson::to_vec(&row).unwrap()).unwrap();
        let via_document: ViewRow = bson::from_bson(Bson::Document(row)).unwrap();
        assert_eq!(
            raw["v"],
            serde_json::json!({"$date": {"$numberLong": "1700000000000"}})
        );
        assert_eq!(
            via_document["v"],
            serde_json::json!({"$date": "2023-11-14T22:13:20Z"})
        );

        let row = doc! { "v": "1.5".parse::<Decimal128>().unwrap() };
        assert!(bson::from_slice::<ViewRow>(&bson::to_vec(&row).unwrap()).is_err());
        assert!(bson::from_bson::<ViewRow>(Bson::Document(row)).is_err());
    }

    #[cfg(feature = "R4")]
    #[test]
    fn sliced_pipeline_merges_stage0_match_and_sorts_by_id() {
        use super::*;
        use crate::sof::compiler::compile_view_definition_mongo;
        use helios_fhir::FhirVersion;
        use serde_json::json;

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        });
        let compiled = compile_view_definition_mongo(&view, FhirVersion::R4).unwrap();
        let filters = ViewFilters {
            slice: Some(ViewSlice::Range {
                after: "p01".to_string(),
                through: "p10".to_string(),
            }),
            limit: Some(50),
            fhir_version: Some(FhirVersion::R4),
            ..Default::default()
        };

        let pipeline = build_mongo_pipeline(compiled.pipeline, "tenant-a", &filters);
        let stage0 = pipeline[0].get_document("$match").expect("stage 0 $match");
        assert_eq!(stage0.get_str("tenant_id").unwrap(), "tenant-a");
        assert_eq!(stage0.get_str("resource_type").unwrap(), "Patient");
        assert!(!stage0.get_bool("is_deleted").unwrap());
        assert_eq!(stage0.get_str("fhir_version").unwrap(), "4.0");
        assert_eq!(
            stage0.get_document("id").unwrap(),
            &doc! { "$gt": "p01", "$lte": "p10" }
        );

        assert_eq!(pipeline[1], doc! { "$sort": { "id": 1 } });
        assert_eq!(pipeline.last().unwrap(), &doc! { "$limit": 50_i64 });
    }

    #[cfg(feature = "R4")]
    #[test]
    fn sliced_first_page_uses_lte_only_and_caps_each_facet_branch() {
        use super::*;
        use crate::sof::compiler::compile_view_definition_mongo;
        use helios_fhir::FhirVersion;
        use serde_json::json;

        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "unionAll": [
                    {"column": [{"name": "id", "path": "id"}, {"name": "src", "path": "'a'"}]},
                    {"column": [{"name": "id", "path": "id"}, {"name": "src", "path": "'b'"}]}
                ]
            }]
        });
        assert!(view_has_union_all(&view));

        let compiled = compile_view_definition_mongo(&view, FhirVersion::R4).unwrap();
        let filters = ViewFilters {
            slice: Some(ViewSlice::Range {
                after: String::new(),
                through: "p99".to_string(),
            }),
            limit: Some(25),
            ..Default::default()
        };
        let pipeline = build_mongo_pipeline(compiled.pipeline, "t1", &filters);
        let stage0 = pipeline[0].get_document("$match").unwrap();
        assert_eq!(stage0.get_document("id").unwrap(), &doc! { "$lte": "p99" });
        assert_eq!(pipeline[1], doc! { "$sort": { "id": 1 } });

        let facet = pipeline[2]
            .get_document("$facet")
            .expect("stage 2 should be $facet");
        assert_eq!(facet.len(), 2);
        for (_, branch) in facet {
            let stages = branch.as_array().expect("branch pipeline array");
            assert_eq!(
                stages.last().unwrap(),
                &Bson::Document(doc! { "$limit": 25_i64 }),
                "every $facet branch must end with $limit"
            );
        }
        assert_eq!(pipeline.last().unwrap(), &doc! { "$limit": 25_i64 });
    }

    #[test]
    fn max_slice_page_caps_union_views_at_1024() {
        use super::*;
        use serde_json::json;

        let flat = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        });
        let union_view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{
                "unionAll": [
                    {"column": [{"name": "id", "path": "id"}]}
                ]
            }]
        });
        assert!(!view_has_union_all(&flat));
        assert!(view_has_union_all(&union_view));

        let runner = MongoInDbRunner::new(Arc::new(OnceCell::new()), MongoBackendConfig::default());
        assert_eq!(runner.max_slice_page(&flat), None);
        assert_eq!(
            runner.max_slice_page(&union_view),
            Some(MONGO_UNION_MAX_SLICE_PAGE)
        );
    }

    #[test]
    fn server_timeout_codes_map_to_sof_timeout_and_hint_rejection_detected() {
        use super::*;

        for (code, code_name) in [(50, "MaxTimeMSExpired"), (262, "ExceededTimeLimit")] {
            let cmd: mongodb::error::CommandError = bson::from_document(doc! {
                "code": code,
                "codeName": code_name,
                "errmsg": "operation exceeded time limit",
            })
            .unwrap();
            let err: mongodb::error::Error = mongodb::error::ErrorKind::Command(cmd).into();
            assert!(is_mongo_timeout_error(&err));
            assert!(matches!(
                pipeline_error("aggregate", err),
                SofError::Timeout(_)
            ));
        }

        let hint_cmd: mongodb::error::CommandError = bson::from_document(doc! {
            "code": 2,
            "codeName": "BadValue",
            "errmsg": "error processing query: hint provided does not correspond to an existing index",
        })
        .unwrap();
        let hint_err: mongodb::error::Error = mongodb::error::ErrorKind::Command(hint_cmd).into();
        assert!(is_mongo_hint_rejected(&hint_err));
        assert!(!is_mongo_timeout_error(&hint_err));
    }

    #[test]
    fn initial_slice_hint_depends_on_search_offloaded() {
        use super::*;

        assert_eq!(initial_slice_hint(false), RESOURCES_LIVENESS_INDEX);
        assert_eq!(initial_slice_hint(true), RESOURCES_IDENTITY_INDEX);
    }

    #[test]
    fn mongo_runner_capability_reports_no_caller_cohort() {
        use super::*;

        let runner = MongoInDbRunner::new(Arc::new(OnceCell::new()), MongoBackendConfig::default());
        assert!(runner.supports_cohort());
        assert!(!runner.supports_caller_cohort());
    }

    #[test]
    fn bson_in_list_budget_truncates_oversized_short_and_long_id_lists() {
        use super::*;

        let mut short: Vec<String> = (0..100).map(|i| format!("p-{i:04}")).collect();
        assert!(!truncate_in_list_to_bson_budget(
            &mut short,
            MONGO_IN_LIST_MAX_BYTES
        ));
        assert_eq!(short.len(), 100);
        assert!(bson_in_list_bytes(&short) <= MONGO_IN_LIST_MAX_BYTES);

        // 200 entries of 64 KiB each (~12.8 MiB) must be truncated strictly
        // within the 8 MiB BSON budget.
        let mut long_ids: Vec<String> = (0..200)
            .map(|i| format!("id-{i:03}-{}", "x".repeat(65_536)))
            .collect();
        assert!(truncate_in_list_to_bson_budget(
            &mut long_ids,
            MONGO_IN_LIST_MAX_BYTES
        ));
        assert!(long_ids.len() < 200 && !long_ids.is_empty());
        assert!(bson_in_list_bytes(&long_ids) <= MONGO_IN_LIST_MAX_BYTES);

        // C4: Budgeting FirstK with `bson_patient_ref_element_bytes` ensures
        // the exact same reduced cohort fits BOTH bare-ID (`Patient`) and
        // prefixed (`Patient/<id>`) compartment `$in` lists without dropping
        // trailing entries in compartment probes.
        let mut used = 0usize;
        let mut first_k = Vec::new();
        for i in 0..300_000 {
            let id = format!("p-{i:08}");
            let entry = bson_patient_ref_element_bytes(&id);
            if used.saturating_add(entry) > MONGO_IN_LIST_MAX_BYTES {
                break;
            }
            used += entry;
            first_k.push(id);
        }
        assert!(first_k.len() < 300_000 && !first_k.is_empty());
        let mut bare_copy = first_k.clone();
        let mut ref_copy: Vec<String> = first_k.iter().map(|id| format!("Patient/{id}")).collect();
        assert!(!truncate_in_list_to_bson_budget(
            &mut bare_copy,
            MONGO_IN_LIST_MAX_BYTES
        ));
        assert!(!truncate_in_list_to_bson_budget(
            &mut ref_copy,
            MONGO_IN_LIST_MAX_BYTES
        ));
        assert_eq!(bare_copy.len(), first_k.len());
        assert_eq!(ref_copy.len(), first_k.len());
    }

    #[tokio::test]
    async fn run_view_rejects_oversized_ids_slice_before_connecting() {
        use super::*;
        use crate::tenant::{TenantId, TenantPermissions};
        use serde_json::json;

        let runner = MongoInDbRunner::new(Arc::new(OnceCell::new()), MongoBackendConfig::default());
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let view = json!({
            "resourceType": "ViewDefinition",
            "resource": "Patient",
            "status": "active",
            "select": [{"column": [{"name": "id", "path": "id"}]}]
        });
        let oversized: Arc<[String]> = (0..200)
            .map(|i| format!("id-{i:03}-{}", "y".repeat(65_536)))
            .collect::<Vec<_>>()
            .into();
        let err = match runner
            .run_view(
                &tenant,
                view,
                ViewFilters {
                    slice: Some(ViewSlice::Ids(oversized)),
                    ..Default::default()
                },
            )
            .await
        {
            Err(e) => e,
            Ok(_) => panic!("oversized ViewSlice::Ids must fail before hitting MongoDB"),
        };
        assert!(matches!(err, SofError::Uncompilable { .. }), "{err:?}");
    }
}
