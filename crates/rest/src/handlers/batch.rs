//! Batch and transaction processing handler.
//!
//! Implements the FHIR [batch/transaction interaction](https://hl7.org/fhir/http.html#transaction):
//! `POST [base]` with a Bundle of type "batch" or "transaction"

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{
    Json,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures::stream::{self, StreamExt};
use helios_audit::{AuditAction, AuditCorrelation, AuditEventBuilder};

use crate::audit::AttributeToPrincipal;
use helios_auth::{AccessScope, FhirOperation, Principal, SmartScopePolicy};
use helios_fhir::FhirVersion;
use helios_persistence::core::{
    BundleEntry, BundleEntryEffect, BundleEntryResult, BundleMethod, BundleProvider,
    ConditionalCreateResult, ConditionalDeleteResult, ConditionalInteraction,
    ConditionalPatchPreparation, ConditionalStorage, ConditionalUpdateResult,
    EntityTagPrecondition, IncludeProvider, PatchCandidateValidator, ResourceStorage,
    RevincludeProvider, SearchProvider, SystemHistoryProvider, WriteKind, WriteNotice,
    apply_patch_for_version, bundle_if_match_gate, bundle_read_result, conditional_update_entry,
    decode_bundle_patch_resource, delete_under_precondition, precondition_failed_entry,
};
use helios_persistence::error::{
    ResourceError, StorageError, TooLargeForCacheCause, TransactionError,
};
use helios_persistence::types::{SearchParameter, StoredResource};
use serde_json::Value;
use tracing::{debug, error, warn};

use crate::chain_access::ChainAccess;
use crate::error::{RestError, RestResult, create_operation_outcome};
use crate::extractors::{FhirVersionExtractor, TenantExtractor};
use crate::fhir_types::{
    admit_resource_type, is_valid_resource_type, is_valid_resource_type_for_version,
};
use crate::handlers::bundle_operation::{OperationCall, PreparedOperation};
use crate::handlers::extract_patient_from_resource;
use crate::handlers::history::{HistoryLevel, execute_history_bundle, parse_history_query};
use crate::handlers::patch::StoredContentGrant;
use crate::handlers::vread::execute_vread;
use crate::middleware::prefer::PreferHeader;
use crate::patient_compartment::PatientCompartment;
use crate::state::AppState;

/// Reads the request body, capped at `max_body_size` (`HFS_MAX_BODY_SIZE`,
/// measured after decompression).
///
/// An over-limit body is a 413 like on every other write endpoint (#1662):
/// rejected up front when the declared `Content-Length` already exceeds the
/// limit, or when the stream crosses it while being read. Any other read
/// failure (a corrupt compressed stream, an I/O error) stays a 400.
async fn read_body_within_limit(
    request: Request,
    max_body_size: usize,
) -> RestResult<axum::body::Bytes> {
    let declared = request
        .headers()
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    if declared.is_some_and(|len| len > max_body_size as u64) {
        return Err(body_too_large(max_body_size));
    }

    axum::body::to_bytes(request.into_body(), max_body_size)
        .await
        .map_err(|e| {
            if exceeds_length_limit(&e) {
                body_too_large(max_body_size)
            } else {
                RestError::BadRequest {
                    message: "Failed to read request body".to_string(),
                }
            }
        })
}

/// Whether a body-read error is the length limit of `to_bytes`, wherever it
/// sits in the source chain.
fn exceeds_length_limit(error: &axum::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(e) = source {
        if e.is::<http_body_util::LengthLimitError>() {
            return true;
        }
        source = e.source();
    }
    false
}

fn body_too_large(max_body_size: usize) -> RestError {
    RestError::PayloadTooLarge {
        message: format!(
            "Request body exceeds the maximum allowed size of {max_body_size} bytes (HFS_MAX_BODY_SIZE)"
        ),
    }
}

/// Checks a transaction PATCH candidate inside the storage transaction: the
/// write validation every write gets and, for a Subscription or a topic, the
/// writer's authority over the resource types the topic names (see
/// `subscription_authority`). The candidate is the document the backend
/// computed from the row it read inside the transaction, so the document
/// judged is the document stored.
struct RestPatchValidator<'a> {
    validation: &'a crate::validation::ValidationService,
    default_fhir_version: FhirVersion,
    authority: &'a (dyn Fn(&str, &Value) -> RestResult<()> + Send + Sync),
    /// The caller, whose `read` grant on the patched type decides whether a
    /// validation failure keeps its issue text (see `StoredContentGrant`).
    principal: Option<&'a Principal>,
    /// The authority refusal of the entry that failed the transaction, kept
    /// so the bundle answers with it rather than with the `422` a rejected
    /// candidate is given.
    authority_refusal: std::sync::Mutex<Option<RestError>>,
    /// The references the bundle's patch documents can introduce, looked up
    /// before the transaction opened (#3609). `None` with
    /// `HFS_REFERENCE_POLICY` off, and outside a transaction, where the
    /// caller checks the candidate itself.
    references: Option<&'a crate::reference_integrity::IntroducedReferences>,
}

impl RestPatchValidator<'_> {
    fn take_authority_refusal(&self) -> Option<RestError> {
        self.authority_refusal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }
}

#[async_trait::async_trait]
impl PatchCandidateValidator for RestPatchValidator<'_> {
    fn prepare_patch_candidate(
        &self,
        version: FhirVersion,
        resource_type: &str,
        current: &Value,
        candidate: &mut Value,
    ) {
        super::subscription_activation::apply_with_default(
            self.default_fhir_version,
            version,
            resource_type,
            candidate,
            Some(current),
        );
    }

    async fn validate_patch_candidate(
        &self,
        tenant: &helios_persistence::tenant::TenantContext,
        version: FhirVersion,
        resource_type: &str,
        candidate: &Value,
    ) -> Result<(), Value> {
        let read = StoredContentGrant::of(self.principal, resource_type);
        let invalid = |error: RestError| read.unseen_validation_refusal(error).client_outcome().1;
        self.validation
            .check_write(
                tenant.tenant_id().as_str(),
                version,
                resource_type,
                candidate,
            )
            .await
            .map_err(invalid)?;
        super::sof::reject_unknown_view_definition_resource(resource_type, candidate)
            .map_err(invalid)?;
        if super::subscription_authority::is_judged(resource_type)
            && let Err(refusal) = (self.authority)(resource_type, candidate)
        {
            let outcome = refusal.client_outcome().1;
            *self
                .authority_refusal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(refusal);
            return Err(outcome);
        }
        match self.references {
            Some(references) => references
                .check(resource_type, candidate)
                .map_err(|error| error.client_outcome().1),
            None => Ok(()),
        }
    }
}

/// Reads the body of `POST [base]` in the format its `Content-Type` names.
///
/// XML goes through the same bounded read as a single resource. Any other type,
/// or none, is read as JSON.
fn parse_bundle_body(content_type: &str, body: &[u8]) -> RestResult<Value> {
    if !content_type.contains("xml") {
        return Ok(serde_json::from_slice(body)?);
    }
    #[cfg(feature = "xml")]
    {
        let xml = std::str::from_utf8(body).map_err(|e| RestError::BadRequest {
            message: format!("Invalid XML: {e}"),
        })?;
        crate::responses::format::xml_to_value(xml)
            .map_err(|message| RestError::BadRequest { message })
    }
    #[cfg(not(feature = "xml"))]
    {
        Err(RestError::UnsupportedMediaType {
            content_type: content_type.to_string(),
        })
    }
}

/// Handler for batch/transaction processing.
///
/// Processes a Bundle of type "batch" or "transaction".
///
/// # HTTP Request
///
/// `POST [base]`
///
/// # Request Body
///
/// A Bundle resource with type "batch" or "transaction" containing entries
/// with request information, as JSON or, when the `xml` feature is on, as XML.
///
/// # Response
///
/// Returns a Bundle of type "batch-response" or "transaction-response"
/// with the results of each operation.
///
/// # Batch vs Transaction
///
/// - **Batch**: Each entry is processed independently. Failures don't affect other entries.
/// - **Transaction**: All entries are processed atomically. Any failure rolls back all changes.
pub async fn batch_handler<S>(
    State(state): State<AppState<S>>,
    tenant: TenantExtractor,
    version: FhirVersionExtractor,
    prefer: PreferHeader,
    request: Request,
) -> RestResult<Response>
where
    S: ResourceStorage
        + SearchProvider
        + IncludeProvider
        + RevincludeProvider
        + BundleProvider
        + ConditionalStorage
        + SystemHistoryProvider
        + Send
        + Sync,
{
    // Extract the Principal from request extensions (set by auth middleware).
    // If present, per-entry scope checks will be enforced.
    let principal = request.extensions().get::<Principal>().cloned();

    // One bundle, one version: every entry the bundle creates or updates is
    // stamped with the request's negotiated version, exactly as a
    // single-resource endpoint would stamp it (#350).
    let fhir_version = version.storage_version_or(state.config().default_fhir_version);

    // Owned, because reading the body consumes the request.
    let content_type = request
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();

    let body = read_body_within_limit(request, state.config().max_body_size).await?;
    let body_len = body.len();
    let _large_bundle_permit = match state.large_bundle_gate() {
        Some(gate) if body_len >= crate::memory_trim::TRIM_AFTER_BYTES => Some(
            Arc::clone(gate)
                .acquire_owned()
                .await
                .expect("the large-Bundle gate is never closed"),
        ),
        _ => None,
    };
    let bundle = parse_bundle_body(&content_type, &body)?;
    drop(body);
    // Validate it's a Bundle
    let resource_type = bundle
        .get("resourceType")
        .and_then(|v| v.as_str())
        .ok_or_else(|| RestError::BadRequest {
            message: "Request must be a Bundle resource".to_string(),
        })?;

    if resource_type != "Bundle" {
        return Err(RestError::BadRequest {
            message: format!("Expected Bundle, got {}", resource_type),
        });
    }

    // Get Bundle type
    let bundle_type = bundle
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| RestError::BadRequest {
            message: "Bundle must have a type".to_string(),
        })?
        .to_string();

    let result = match bundle_type.as_str() {
        "batch" => {
            process_batch(
                &state,
                tenant,
                fhir_version,
                &prefer,
                bundle,
                principal.as_ref(),
            )
            .await
        }
        "transaction" => {
            process_transaction(
                &state,
                tenant,
                fhir_version,
                &prefer,
                bundle,
                principal.as_ref(),
            )
            .await
        }
        _ => Err(RestError::BadRequest {
            message: format!(
                "Bundle type must be 'batch' or 'transaction', got '{}'",
                bundle_type
            ),
        }),
    };

    // A large Bundle leaves gigabytes freed but kept by the allocator; hand
    // them back once the body and its parse are gone (#2020). The body was
    // dropped right after the parse, and the parse was consumed by the arm.
    if body_len >= crate::memory_trim::TRIM_AFTER_BYTES {
        crate::memory_trim::release_free_memory();
    }
    result
}

/// Hard ceiling on batch entry concurrency, independent of configuration.
///
/// Caps the damage a backend could do by returning an absurd
/// [`ResourceStorage::bulk_write_concurrency`], and bounds a `ServerConfig`
/// built programmatically without going through `validate()`.
const MAX_BATCH_CONCURRENCY: usize = 64;

/// Resolves how many entries of this bundle may execute at once.
///
/// The backend states its own tolerance via
/// [`ResourceStorage::bulk_write_concurrency`] — SQLite keeps the default of 1
/// (a single writer behind synchronous rusqlite, whose storage calls contain no
/// await points, so they could not interleave regardless), PostgreSQL, MongoDB
/// and Elasticsearch declare 8, S3 declares 32, and a composite delegates to
/// its primary — raised to at least 8 when it syncs search synchronously, so the
/// per-write Elasticsearch refresh waits overlap. `HFS_BATCH_MAX_CONCURRENCY` caps that answer; it never raises
/// it, because only the backend knows what its pool absorbs.
///
/// The floor of 1 is load-bearing: `buffered(0)` never polls its inner futures,
/// so a zero bound would hang the request until the timeout — precisely the
/// symptom this bound exists to remove.
fn batch_concurrency<S>(state: &AppState<S>, entries: &[Value]) -> usize
where
    S: ResourceStorage + Send + Sync,
{
    // A StructureDefinition written by entry i is folded into the tenant
    // profile registry by `upsert_stored_profile` (the POST and PUT arms of
    // `process_batch_entry`) before entry i+1's `check_write` resolves against
    // it. That read-your-writes is the only cross-entry dependency on this
    // path, and it is a server-side conformance side effect rather than a
    // resource read, so FHIR's "entries are independent" does not sanction
    // racing it. Fall back to today's exact semantics for exactly the bundles
    // that rely on it.
    //
    // Keyed off `request.url` through the same `parse_request_url` the side
    // effect itself keys off, so the scan and the write cannot disagree. Since
    // #503 that parse strips the query, so `StructureDefinition?url=…` matches
    // here where it did not before. Such an entry is refused as conditional
    // before it writes, which makes the clamp conservative rather than
    // load-bearing — but the scan and the write still agree, which is the
    // invariant this is keyed for.
    //
    // A conditional entry (`PUT/DELETE [type]?[criteria]`, or `POST` with
    // `ifNoneExist`) is a read-then-write inside the backend, not a
    // compare-and-swap. Two such entries racing in one bundle can both resolve
    // their criteria against the same pre-bundle state and both write — two
    // `ifNoneExist` creates with the same identifier would yield two
    // resources, which is precisely what the client asked the server to
    // prevent. Serialize the bundle when any entry is conditional (#511).
    //
    // NOTE: extend this scan in lockstep with any new cross-entry
    // `state.validation()` mutation added to `process_batch_entry`.
    let needs_serial = entries.iter().any(|entry| {
        let Some(request) = entry.get("request") else {
            return false;
        };
        if request.get("ifNoneExist").and_then(Value::as_str).is_some() {
            return true;
        }
        let Ok(method) = parse_entry_method(request) else {
            return false;
        };
        let Some(url) = request.get("url").and_then(Value::as_str) else {
            return false;
        };
        let Ok((resource_type, id)) = parse_bundle_request_url(&method, url) else {
            return false;
        };
        resource_type == "StructureDefinition"
            || (!matches!(method, BundleMethod::Get) && conditional_criteria(url, &id).is_some())
    });
    if needs_serial {
        return 1;
    }

    state
        .storage()
        .bulk_write_concurrency()
        .min(state.config().batch_max_concurrency)
        .clamp(1, MAX_BATCH_CONCURRENCY)
}

/// Records how far a batch got, and says so if the handler future is dropped.
///
/// On expiry the `TimeoutLayer` (`crate::lib`) drops the handler without
/// propagating an error and manufactures an empty-bodied 408, so the
/// batch-response Bundle naming the entries that committed is discarded before
/// the client ever sees it. `Drop` still runs; this is the only place that can
/// leave a trace of what landed.
struct BatchProgress {
    total: usize,
    completed: AtomicUsize,
    bundle_id: String,
    finished: bool,
}

impl BatchProgress {
    fn new(total: usize, bundle_id: String) -> Self {
        Self {
            total,
            completed: AtomicUsize::new(0),
            bundle_id,
            finished: false,
        }
    }

    fn record(&self) {
        self.completed.fetch_add(1, Ordering::Relaxed);
    }
}

impl Drop for BatchProgress {
    fn drop(&mut self) {
        if !self.finished {
            warn!(
                completed = self.completed.load(Ordering::Relaxed),
                total = self.total,
                bundle_id = %self.bundle_id,
                "Batch abandoned before completion (request timed out or client \
                 disconnected). Entries already written are durable and were not \
                 rolled back; where auditing is enabled, their events carry this \
                 bundle-id."
            );
        }
    }
}

/// Processes a batch Bundle.
async fn process_batch<S>(
    state: &AppState<S>,
    tenant: TenantExtractor,
    fhir_version: FhirVersion,
    prefer: &PreferHeader,
    bundle: Value,
    principal: Option<&Principal>,
) -> RestResult<Response>
where
    S: ResourceStorage
        + SearchProvider
        + IncludeProvider
        + RevincludeProvider
        + ConditionalStorage
        + SystemHistoryProvider
        + Send
        + Sync,
{
    debug!(
        tenant = %tenant.tenant_id(),
        "Processing batch request"
    );
    let correlation = AuditCorrelation::new("batch");

    let entries = bundle_entries(bundle);

    let public_base = state.public_base_url_for_request(&tenant);
    let base_url = public_base.as_str();
    let concurrency = batch_concurrency(state, &entries);
    let mut progress = BatchProgress::new(entries.len(), correlation.bundle_id.clone());

    // Re-borrow the owned locals. The per-entry closure is `FnMut`, so it can
    // only capture things it may reproduce on every call — shared references
    // are `Copy`, so they qualify while the values themselves would not.
    //
    // `buffered` polls its futures in place on this task and never spawns, so
    // nothing here needs `'static` or an `Arc` clone, and dropping the handler
    // drops every in-flight entry synchronously.
    let entries_ref = &entries;
    let tenant = &tenant;
    let correlation = &correlation;
    let progress_ref = &progress;
    // The Bundle request's `Prefer: handling`, which a GET entry honours like
    // the direct request does: a history read (#2380), a search and a
    // compartment search (#3466).
    let strict = prefer.is_strict();

    // Entries are independent per the FHIR spec ("the server may process the
    // entries in any order"), so they run with bounded concurrency. The stream
    // is driven over indices rather than over `entries.iter()` deliberately:
    // a closure whose returned future borrows its *argument* needs a
    // higher-ranked lifetime that inference cannot supply here, and the
    // resulting error is reported against the route registration in
    // `routing::fhir_routes` rather than against this function.
    //
    // `buffered` — NOT `buffer_unordered` — is backed by `FuturesOrdered` and
    // yields in submission order, so response entry i answers request entry i
    // by construction.
    let results: Vec<(usize, Value)> = stream::iter(0..entries_ref.len())
        .map(|index| async move {
            let entry = &entries_ref[index];
            let mut audit_target = None;
            let result = process_batch_entry(
                state,
                tenant,
                fhir_version,
                entry,
                index,
                principal,
                strict,
                &mut audit_target,
            )
            .await;

            // Audit is emitted inside the entry future rather than after
            // collection. `emit_batch_entry_audit` hands off to a detached
            // task and carries position as an explicit `entry-index` detail,
            // so completion-order emission costs nothing — and it means an
            // entry whose write committed before a timeout still gets its
            // event, which post-collection emission would drop for the whole
            // bundle.
            let correlation_details = EntryAuditCorrelation::from_bundle(correlation, index);
            emit_batch_entry_audit(
                state,
                tenant.tenant_id(),
                entry,
                &result,
                audit_target.as_ref(),
                principal,
                None,
                Some(&correlation_details),
            );

            progress_ref.record();
            (index, bundle_entry_result_to_json(result, base_url, prefer))
        })
        .buffered(concurrency)
        .collect()
        .await;

    // The positional contract is guaranteed by the combinator; assert it rather
    // than trust it. Nothing in the response entry carries an index, so a
    // regression here would be invisible to every existing test and to most
    // clients.
    debug_assert!(
        results
            .iter()
            .enumerate()
            .all(|(position, (index, _))| position == *index),
        "batch response entries must remain positional"
    );

    let response_entries: Vec<Value> = results.into_iter().map(|(_, entry)| entry).collect();
    progress.finished = true;

    let response_bundle = serde_json::json!({
        "resourceType": "Bundle",
        "type": "batch-response",
        "entry": response_entries
    });

    debug!(
        entries = response_entries.len(),
        concurrency, "Batch processing completed"
    );

    Ok((StatusCode::OK, Json(response_bundle)).into_response())
}

/// Processes a transaction Bundle.
///
/// Transactions are atomic - all entries succeed or all fail.
/// Per the FHIR specification, entries are processed in this order:
/// 1. DELETE operations
/// 2. POST (create) operations
/// 3. PUT/PATCH (update) operations
/// 4. GET operations
async fn process_transaction<S>(
    state: &AppState<S>,
    tenant: TenantExtractor,
    fhir_version: FhirVersion,
    prefer: &PreferHeader,
    bundle: Value,
    principal: Option<&Principal>,
) -> RestResult<Response>
where
    S: ResourceStorage
        + SearchProvider
        + IncludeProvider
        + RevincludeProvider
        + BundleProvider
        + ConditionalStorage
        + SystemHistoryProvider
        + Send
        + Sync,
{
    debug!(
        tenant = %tenant.tenant_id(),
        "Processing transaction request"
    );
    let correlation = AuditCorrelation::new("transaction");

    let json_entries = bundle_entries(bundle);

    // Parse entries and track their original indices for response ordering.
    // The fourth element is the GET entry to run after the commit, classified
    // and scoped here, once (#2380); it is `None` for a write and for an
    // instance read, which runs inside the storage transaction.
    let mut parsed_entries: Vec<(usize, BundleEntry, Option<String>, Option<DeferredGet>)> =
        Vec::with_capacity(json_entries.len());
    // The PATCH entries whose patched resource the caller may not read; their
    // response entries carry no resource.
    let mut withheld_patch_bodies: std::collections::HashSet<usize> =
        std::collections::HashSet::new();
    // The entries that invoke an operation (#868). They are authorized and
    // their inputs judged here, where a refusal fails the bundle before any
    // write. The operations dispatched only read: one whose answer depends on
    // what is stored runs after the commit with the deferred GET entries, any
    // other before it.
    let mut deferred_operations: Vec<(usize, BundleEntry, PreparedOperation)> = Vec::new();
    let mut leading_operations: Vec<(usize, BundleEntry, PreparedOperation)> = Vec::new();

    for (index, mut entry) in json_entries.into_iter().enumerate() {
        if let Some((call, bundle_entry)) = take_operation_entry(&mut entry) {
            let operation = call
                .prepare(
                    state,
                    &tenant,
                    fhir_version,
                    principal,
                    bundle_entry.resource.as_ref(),
                    &format!("transaction entry {index}"),
                )
                .map_err(|error| operation_entry_error(index, error))?;
            if operation.reads_storage() {
                deferred_operations.push((index, bundle_entry, operation));
            } else {
                leading_operations.push((index, bundle_entry, operation));
            }
            continue;
        }
        match parse_bundle_entry(entry) {
            Ok((mut bundle_entry, full_url)) => {
                // A GET entry is a search, read, vread or history read by its
                // URL (#478, #2380). A `_history` URL that is none of the
                // history shapes fails the whole bundle, as any malformed
                // entry does here, before it is judged for scope.
                let get_target = if matches!(bundle_entry.method, BundleMethod::Get) {
                    match classify_get_entry_url(&bundle_entry.url) {
                        Ok(target) => Some(target),
                        Err(message) => {
                            return Err(RestError::InvalidElementValue {
                                message: format!("Entry {index}: {message}"),
                            });
                        }
                    }
                } else {
                    None
                };

                // A query string on a non-GET entry is either conditional
                // criteria on a type-level URL (`PUT Patient?identifier=…`) or
                // a control parameter on an instance URL
                // (`PUT Patient/123?_format=json`). Every backend's `parse_url`
                // is query-blind and takes the last two path segments, so
                // neither may reach storage as written: the first committed a
                // row typed `Patient?identifier=http:` before #503 declined
                // both up front. Criteria now go to the backend typed, on
                // `BundleEntry::criteria`, and are resolved inside the open
                // transaction (#859); a control parameter is dropped from the
                // URL, because the entry addresses the instance either way.
                //
                // GET is exempt: a search, vread or history entry is
                // partitioned out below and runs against the committed state
                // (#478, #2380).
                //
                // A conditional entry first passes the per-interaction check the
                // CapabilityStatement is built from, before anything else about
                // it is decided, as every conditional request and batch entry
                // does — so the transaction arm cannot serve an interaction
                // `/metadata` says this deployment lacks (#1384, #1535).
                if let Some(interaction) = transaction_conditional_interaction(&bundle_entry) {
                    super::conditional_support::require(state.storage(), interaction)?;
                    if principal.is_some() {
                        let (resource_type, _) =
                            parse_request_url(&bundle_entry.url).map_err(|e| {
                                RestError::InvalidElementValue {
                                    message: format!("Entry {index}: {e}"),
                                }
                            })?;
                        super::conditional_support::require_search_grant(
                            principal,
                            &resource_type,
                            interaction,
                            Some(&format!("transaction entry {index}")),
                        )?;
                    }
                }
                if !matches!(bundle_entry.method, BundleMethod::Get) {
                    match conditional_entry_criteria(
                        state,
                        &tenant,
                        fhir_version,
                        index,
                        &bundle_entry,
                    )? {
                        Some(criteria) => bundle_entry.criteria = Some(criteria),
                        None => {
                            if let Some((path, _)) = bundle_entry.url.split_once('?') {
                                bundle_entry.url = path.to_string();
                            }
                        }
                    }
                }
                // A PUT of a type whose ids only the server assigns may update
                // and never create (`HFS_UPDATE_CREATE`, #3611). The executor
                // enforces it, on the row it reads inside the transaction; this
                // only tells it which entries. A conditional PUT carrying no id
                // is exempt, as on `PUT [type]?[criteria]`: with no match the
                // server assigns the id, which is a plain create.
                if matches!(bundle_entry.method, BundleMethod::Put)
                    && let Ok((resource_type, _)) = parse_request_url(&bundle_entry.url)
                {
                    bundle_entry.update_only = match &bundle_entry.resource {
                        Some(resource) if bundle_entry.criteria.is_some() => {
                            !super::update::conditional_update_may_create(
                                state,
                                &resource_type,
                                resource,
                            )
                        }
                        _ => !state.allows_update_create(&resource_type),
                    };
                }

                // Enforce per-entry scope authorization for transactions.
                // Transactions are atomic so any denied entry rejects the whole bundle.
                //
                // The compartment is this entry's own: a token can confine some
                // types and not others (`user/Observation.rs patient/*.rs`), so
                // what one entry's scope confines says nothing of the next
                // entry's, exactly as in a batch.
                let mut entry_compartment = PatientCompartment::unconfined();
                if let Some(principal) = principal {
                    let (resource_type, _) = parse_request_url(&bundle_entry.url).map_err(|e| {
                        // `value`, not its parent `invalid`: `request.url` is
                        // present and its value cannot be used. Its batch twin
                        // makes the same choice, so the arms classify it
                        // identically (#504).
                        RestError::InvalidElementValue {
                            message: format!("Entry {}: {}", index, e),
                        }
                    })?;
                    let operation = entry_operation(&bundle_entry.method, get_target.as_ref());
                    let scope_type = entry_scope_type(&resource_type, get_target.as_ref());
                    let scope = SmartScopePolicy::check(principal, scope_type, operation).map_err(
                        |_| RestError::Forbidden {
                            message: format!(
                                "Insufficient scope for {} on {} (transaction entry {})",
                                operation, scope_type, index
                            ),
                        },
                    )?;
                    // A grant confined to a patient compartment (#1618) is
                    // honoured for search, vread and instance history entries,
                    // which run in the REST layer after the commit through the
                    // same confined code as `GET [type]`, `GET [type]/[id]/_history/[vid]`
                    // and `GET [type]/[id]/_history` (#2380). Every other
                    // entry of a transaction executes inside the storage
                    // layer, which cannot judge compartment membership, so
                    // the bundle is refused whole — transactions are atomic.
                    // (A type or system history entry is refused here too: it
                    // cannot be confined at all.)
                    if let AccessScope::PatientCompartment { patient_id } = scope {
                        // A bare `[type]` url is a search for GET and a create
                        // for POST, so the method decides, not the url alone:
                        // `get_target` is `Some` for a GET only.
                        if matches!(
                            get_target,
                            Some(
                                GetEntryTarget::Search { .. }
                                    | GetEntryTarget::CompartmentSearch { .. }
                                    | GetEntryTarget::Vread { .. }
                                    | GetEntryTarget::History {
                                        level: HistoryLevel::Instance { .. },
                                        ..
                                    }
                            )
                        ) {
                            entry_compartment = PatientCompartment::confined_to(patient_id);
                        } else {
                            return Err(RestError::Forbidden {
                                message: format!(
                                    "{} {} (transaction entry {}) is not available under a patient/ scope: only searches, vreads and instance history can be confined to the launch patient's compartment in a transaction; use the single-resource endpoints",
                                    bundle_entry.method, bundle_entry.url, index
                                ),
                            });
                        }
                    }
                    // A PATCH entry is applied inside the storage transaction,
                    // so what it may disclose is judged here: a patch that
                    // tests or relocates stored content needs `read`, and so
                    // does the patched resource in the response.
                    if bundle_entry.method == BundleMethod::Patch {
                        let read = StoredContentGrant::of(Some(principal), &resource_type);
                        if let Some(document) = &bundle_entry.resource
                            && let Ok(patch) = decode_bundle_patch_resource(document, fhir_version)
                        {
                            read.admit_unseen_use(
                                &resource_type,
                                &patch,
                                Some(&format!("transaction entry {index}")),
                            )?;
                        }
                        if !read.is_unconfined() {
                            withheld_patch_bodies.insert(index);
                        }
                    }
                }
                if let Some(principal) = principal {
                    admit_subscription_authority_entry(
                        state,
                        &tenant,
                        fhir_version,
                        index,
                        &bundle_entry,
                        principal,
                    )
                    .await?;
                }
                // An instance read runs inside the storage transaction on
                // `bundle_entry.url`; it reads the address judged above and
                // nothing else.
                if let Some(GetEntryTarget::Read { resource_type, id }) = &get_target {
                    bundle_entry.url = format!("{resource_type}/{id}");
                }
                // Everything but an instance read runs after the commit (see
                // below), with the compartment judged above.
                let deferred = get_target
                    .filter(|target| !matches!(target, GetEntryTarget::Read { .. }))
                    .map(|target| DeferredGet {
                        target,
                        compartment: entry_compartment,
                    });
                parsed_entries.push((index, bundle_entry, full_url, deferred));
            }
            Err(e) => {
                // For transactions, any parse error fails the whole bundle.
                // Rendered through the error itself rather than flattened to a
                // 400: a HEAD entry is 405 here exactly as it is per-entry in a
                // batch, which is the agreement #502 asks for.
                return Err(e.into_rest_error(index));
            }
        }
    }

    // A backend that cannot honour a transaction's atomicity refuses the
    // bundle here, before conditional references are resolved or entries
    // validated: on S3 the resolver's search used to answer first, with the
    // misleading "Feature 'search' is not implemented" (#1590). The storage
    // layer keeps its own refusal for callers that reach it directly.
    if !state.storage().supports_atomic_transactions() {
        return transaction_error_to_response(TransactionError::AtomicityUnsupported {
            backend_name: state.storage().backend_name().to_string(),
        });
    }

    // A backend that cannot resolve criteria inside its transaction — its
    // search index lives in a secondary backend, so an in-transaction search
    // would find nothing and every conditional write would duplicate — says
    // so through `supports_conditional_in_transaction`. Decline the bundle
    // intact here, at the 501 the backend would otherwise answer from inside
    // the transaction after earlier entries had executed (#511, #859).
    if !state.storage().supports_conditional_in_transaction()
        && let Some((index, entry, _, _)) = parsed_entries
            .iter()
            .find(|(_, entry, _, _)| entry.criteria.is_some() || entry.if_none_exist.is_some())
    {
        return Err(RestError::NotImplemented {
            feature: format!(
                "Transaction entry {} ({} {}) is a conditional interaction, which the \
                 configured storage backend ('{}') cannot resolve inside a transaction \
                 because its search index is held by a secondary backend, so no entries \
                 were applied. Submit it in a batch Bundle, or address the instance \
                 directly.",
                index,
                bundle_method_to_http_method(&entry.method),
                entry.url,
                state.storage().backend_name()
            ),
        });
    }

    // Admit every mutation before reference resolution, configurable
    // validation, or storage. A transaction with one invalid write is declined
    // whole, so none of its otherwise valid siblings can commit or delete.
    for (index, entry, _, _) in &parsed_entries {
        if !matches!(
            entry.method,
            BundleMethod::Post | BundleMethod::Put | BundleMethod::Patch | BundleMethod::Delete
        ) {
            continue;
        }
        let (resource_type, entry_id) =
            parse_request_url(&entry.url).map_err(|error| RestError::BadRequest {
                message: format!("Entry {index}: {error}"),
            })?;
        admit_bundle_mutation(
            &entry.method,
            &resource_type,
            (!entry_id.is_empty()).then_some(entry_id.as_str()),
            entry.resource.as_ref(),
            fhir_version,
        )
        .map_err(|error| match error {
            RestError::BadRequest { message } => RestError::BadRequest {
                message: format!("Entry {index}: {message}"),
            },
            RestError::MissingElement { message } => RestError::MissingElement {
                message: format!("Entry {index}: {message}"),
            },
            RestError::InvalidElementValue { message } => RestError::InvalidElementValue {
                message: format!("Entry {index}: {message}"),
            },
            other => other,
        })?;
    }

    // GET entries other than an instance read (searches such as
    // `Patient?name=x` or bare `Patient`, vreads, and history reads) cannot run
    // inside the storage transaction, which only knows `[type]/[id]`; the spec
    // orders GETs after all writes, so they execute against the just-committed
    // state instead (#478, #2380). Their queries are still validated up front,
    // where a malformed search or history parameter can reject the whole
    // bundle before anything executes.
    let mut indexed_entries: Vec<(usize, BundleEntry, Option<String>)> =
        Vec::with_capacity(parsed_entries.len());
    let mut deferred_gets: Vec<(usize, BundleEntry, DeferredGet)> = Vec::new();
    for (index, entry, full_url, deferred) in parsed_entries {
        match deferred {
            Some(deferred) => deferred_gets.push((index, entry, deferred)),
            None => indexed_entries.push((index, entry, full_url)),
        }
    }
    for (index, entry, deferred) in &deferred_gets {
        match &deferred.target {
            GetEntryTarget::Search {
                resource_type: search_type,
                pairs,
            } => {
                let reg = state.storage().search_param_registry(tenant.context());
                let registry = reg.read();
                // The builder's error keeps its own variant — and so its issue
                // code — with the entry named in front. Re-wrapping it as
                // `BadRequest` from `client_response().2` was the same
                // code-discard #504 removed from the per-entry paths.
                // Against the version `execute_search_bundle` will run the
                // entry in, so what passes here is what executes (#1366).
                crate::extractors::build_search_query_from_pairs(
                    search_type,
                    // As `execute_search_bundle` will (#1380).
                    &crate::extractors::drop_empty_parameters(pairs.clone()),
                    &registry,
                    state.config().default_fhir_version,
                )
                .map_err(|e| match e {
                    RestError::InvalidParameter { param, message } => RestError::InvalidParameter {
                        param,
                        message: format!("entry {} search '{}': {}", index, entry.url, message),
                    },
                    other => other,
                })?;
            }
            // The history query is judged as `execute_history_bundle` will
            // judge it, with the Bundle request's `Prefer: handling`, so a
            // refused or invalid parameter fails the bundle before any write.
            GetEntryTarget::History { pairs, .. } => {
                parse_history_query(pairs, prefer.is_strict()).map_err(|e| match e {
                    RestError::InvalidParameter { param, message } => RestError::InvalidParameter {
                        param,
                        message: format!("entry {} history '{}': {}", index, entry.url, message),
                    },
                    other => other,
                })?;
            }
            // A typed compartment search is judged as the handler will judge
            // it: the target must be a member of the compartment and the
            // query must build. The all-types form skips member types a
            // parameter does not fit, so only its execution can refuse it.
            GetEntryTarget::CompartmentSearch {
                compartment_type,
                target_type,
                pairs,
                ..
            } if target_type != "*" => {
                let fhir_version = state.config().default_fhir_version;
                if helios_fhir::get_compartment_params(fhir_version, compartment_type, target_type)
                    .is_empty()
                {
                    return Err(RestError::BadRequest {
                        message: format!(
                            "entry {index} search '{}': resource type '{target_type}' is not a \
                             member of the '{compartment_type}' compartment",
                            entry.url
                        ),
                    });
                }
                let reg = state.storage().search_param_registry(tenant.context());
                let registry = reg.read();
                crate::extractors::build_search_query_from_pairs(
                    target_type,
                    &crate::extractors::drop_empty_parameters(pairs.clone()),
                    &registry,
                    fhir_version,
                )
                .map_err(|e| match e {
                    RestError::InvalidParameter { param, message } => RestError::InvalidParameter {
                        param,
                        message: format!("entry {} search '{}': {}", index, entry.url, message),
                    },
                    other => other,
                })?;
            }
            // Nothing to validate: a vread has no query, and the version it
            // names is looked up after the commit. (An instance read is never
            // deferred.)
            GetEntryTarget::Vread { .. }
            | GetEntryTarget::Read { .. }
            | GetEntryTarget::CompartmentSearch { .. } => {}
        }
    }

    // Conditional references (`Type?query`) resolve against the server's
    // content before anything executes, per the transaction processing rules:
    // exactly one match rewrites the reference to `Type/id`; zero or several
    // fail the bundle (#459). They used to be stored verbatim — unsearchable
    // and unresolvable. References to entries created by this same bundle use
    // `fullUrl`s, which the storage layer resolves during processing. Runs on
    // the write entries only — the deferred GET entries were partitioned out
    // above, and their query strings are searches, not conditional references.
    // Each lookup is judged against the caller's scopes as `GET [type]?query`
    // would be, before any of them runs.
    resolve_conditional_references(
        state,
        &tenant,
        fhir_version,
        principal,
        &mut indexed_entries,
    )
    .await?;

    // Empty-element cleanup (#2554) and write-path validation: transactions
    // are atomic, so any invalid write entry rejects the whole bundle before
    // anything executes. A PATCH entry's document is not stored; its result
    // is cleaned by the patch engine.
    for (index, entry, _) in &mut indexed_entries {
        if !matches!(entry.method, BundleMethod::Post | BundleMethod::Put) {
            continue;
        }
        let Some(resource) = entry.resource.as_mut() else {
            continue;
        };
        let (resource_type, id) =
            parse_request_url(&entry.url).map_err(|e| RestError::InvalidElementValue {
                message: format!("Entry {}: {}", index, e),
            })?;
        state
            .validation()
            .prepare_write(tenant.tenant_id(), fhir_version, &resource_type, resource)
            .await?;
        if entry.method == BundleMethod::Put && entry.criteria.is_none() && !id.is_empty() {
            super::subscription_activation::apply_to_update(
                state,
                tenant.context(),
                fhir_version,
                &resource_type,
                &id,
                resource,
            )
            .await;
        } else {
            super::subscription_activation::apply(
                state,
                fhir_version,
                &resource_type,
                resource,
                None,
            );
        }
    }

    // #3609: referential integrity. Runs on the cleaned documents with their
    // conditional references already resolved, and before anything executes,
    // so one broken reference stores nothing.
    let introduced_references =
        check_transaction_references(state, &tenant, fhir_version, principal, &indexed_entries)
            .await?;

    // The terminology operations that depend on nothing stored here (#4230).
    // Everything else the bundle asks for has been accepted, and nothing is
    // written yet, so a failure still fails the bundle as a whole. They run
    // outside the storage transaction, which would otherwise stay open for as
    // long as the terminology server takes.
    let mut leading_results: Vec<(usize, BundleEntry, BundleEntryResult)> =
        Vec::with_capacity(leading_operations.len());
    for (index, entry, operation) in leading_operations {
        let answer = Box::pin(operation.execute(state, &tenant))
            .await
            .map_err(|error| operation_entry_error(index, error))?;
        leading_results.push((index, entry, searchset_result(answer)));
    }

    // Sort by processing order: DELETE -> POST -> PUT/PATCH -> GET
    indexed_entries.sort_by_key(|(_, entry, _)| method_processing_order(&entry.method));

    // Build the entries list for processing, setting full_url on each entry
    let entries_for_processing: Vec<BundleEntry> = indexed_entries
        .iter()
        .cloned()
        .map(|(_, mut entry, full_url)| {
            entry.full_url = full_url;
            entry
        })
        .collect();

    // Call the persistence layer
    let patch_authority = |resource_type: &str, candidate: &Value| {
        super::subscription_authority::admit_write(
            state,
            &tenant,
            fhir_version,
            resource_type,
            candidate,
            principal,
        )
    };
    let patch_validator = RestPatchValidator {
        validation: state.validation(),
        default_fhir_version: state.config().default_fhir_version,
        authority: &patch_authority,
        principal,
        authority_refusal: std::sync::Mutex::new(None),
        references: introduced_references.as_ref(),
    };
    let result = state
        .storage()
        .process_transaction_with_patch_validator(
            tenant.context(),
            entries_for_processing,
            fhir_version,
            Some(&patch_validator),
        )
        .await;
    if result.is_err()
        && let Some(refusal) = patch_validator.take_authority_refusal()
    {
        return Err(refusal);
    }

    match result {
        Ok(bundle_result) => {
            // Stored StructureDefinitions feed the tenant's profile registry.
            for ((_, entry, _), result) in indexed_entries.iter().zip(bundle_result.entries.iter())
            {
                if matches!(entry.method, BundleMethod::Post | BundleMethod::Put)
                    && let Some(resource) = &result.resource
                    && resource.get("resourceType").and_then(Value::as_str)
                        == Some("StructureDefinition")
                {
                    state.validation().upsert_stored_profile(
                        tenant.tenant_id(),
                        fhir_version,
                        resource,
                    );
                }
                if entry.method == BundleMethod::Delete
                    && let Ok((resource_type, id)) =
                        parse_bundle_request_url(&entry.method, &entry.url)
                    && resource_type == "StructureDefinition"
                {
                    if id.is_empty() {
                        state.validation().reset_stored_profiles(tenant.tenant_id());
                    } else {
                        state
                            .validation()
                            .remove_stored_profile(tenant.tenant_id(), &id);
                    }
                }
                if entry.method == BundleMethod::Patch
                    && let Ok((resource_type, id)) = parse_request_url(&entry.url)
                    && resource_type == "StructureDefinition"
                {
                    match state
                        .storage()
                        .read(tenant.context(), &resource_type, &id)
                        .await
                    {
                        Ok(Some(stored)) => state.validation().upsert_stored_profile(
                            tenant.tenant_id(),
                            stored.fhir_version(),
                            stored.content(),
                        ),
                        Ok(None) => {
                            warn!(resource_id = %id, "committed PATCH target missing during profile refresh")
                        }
                        Err(error) => {
                            warn!(resource_id = %id, %error, "could not refresh profile after committed PATCH")
                        }
                    }
                }
            }

            // Report each committed write to the post-commit write observer
            // (#1023, #1078). The batch arm reports per-entry as it writes; the
            // transaction path commits atomically in the persistence layer and
            // returns results, so its reports happen here, once the bundle has
            // committed, against those results. `indexed_entries` and
            // `bundle_result.entries` share an order (the writes, sorted the
            // same way).
            for ((_, entry, _), result) in indexed_entries.iter().zip(bundle_result.entries.iter())
            {
                if let Some((resource_type, live_delta, notice)) =
                    transaction_entry_write(entry, result)
                {
                    if let Some(notice) = notice.as_ref().filter(|_| {
                        matches!(
                            result.effect,
                            BundleEntryEffect::Created | BundleEntryEffect::Updated
                        )
                    }) {
                        super::subscription_authority::record_writer(
                            state,
                            tenant.context(),
                            &resource_type,
                            &notice.resource_id,
                            principal,
                        )
                        .await;
                    }
                    super::write_event::report(
                        state,
                        tenant.context(),
                        fhir_version,
                        &resource_type,
                        live_delta,
                        notice,
                    );
                }
            }

            // The deferred GET entries (searches, vreads, history reads) run
            // against the committed state (see above), through the same code
            // the batch arm uses. A failure here cannot roll the transaction
            // back, so it surfaces as that entry's own error outcome rather
            // than a misleading whole-bundle failure for writes that did
            // commit.
            //
            // `entry_failure` renders it through the funnel like every other
            // entry failure. #481's second code-discarding call site was here:
            // this loop bypasses the backend executor, so it is the first
            // *reachable* per-entry outcome on the transaction arm.
            //
            // Each runs under its own compartment, as it does in a batch.
            let mut deferred_results = leading_results;
            deferred_results.reserve(deferred_gets.len() + deferred_operations.len());
            for (index, entry, deferred) in deferred_gets {
                let result = execute_get_entry(
                    state,
                    &tenant,
                    &deferred.compartment,
                    &ChainAccess::for_principal(principal),
                    deferred.target,
                    prefer.is_strict(),
                    entry.if_none_match.as_deref(),
                )
                .await;
                deferred_results.push((index, entry, result));
            }
            for (index, entry, operation) in deferred_operations {
                let result = operation_result(operation.execute(state, &tenant).await);
                deferred_results.push((index, entry, result));
            }

            // Reorder results back to original entry order
            let mut ordered_results: Vec<(usize, &BundleEntry, &BundleEntryResult)> =
                indexed_entries
                    .iter()
                    .zip(bundle_result.entries.iter())
                    .map(|((orig_idx, entry, _), result)| (*orig_idx, entry, result))
                    .collect();
            for (orig_idx, entry, result) in &deferred_results {
                ordered_results.push((*orig_idx, entry, result));
            }
            ordered_results.sort_by_key(|(idx, _, _)| *idx);

            for (orig_idx, entry, result) in &ordered_results {
                let correlation_details =
                    EntryAuditCorrelation::from_bundle(&correlation, *orig_idx);
                emit_transaction_entry_audit(
                    state,
                    tenant.tenant_id(),
                    entry,
                    result,
                    principal,
                    None,
                    Some(&correlation_details),
                );
            }

            drop(ordered_results);
            let mut owned_results: Vec<(usize, BundleEntryResult)> = indexed_entries
                .iter()
                .map(|(orig_idx, _, _)| *orig_idx)
                .zip(bundle_result.entries)
                .collect();
            owned_results.extend(
                deferred_results
                    .into_iter()
                    .map(|(orig_idx, _, result)| (orig_idx, result)),
            );
            owned_results.sort_by_key(|(idx, _)| *idx);
            let public_base = state.public_base_url_for_request(&tenant);
            let response_entries: Vec<Value> = owned_results
                .into_iter()
                .map(|(orig_idx, result)| {
                    if withheld_patch_bodies.contains(&orig_idx) {
                        bundle_entry_result_to_json(without_resource(&result), &public_base, prefer)
                    } else {
                        bundle_entry_result_to_json(result, &public_base, prefer)
                    }
                })
                .collect();

            let response_bundle = serde_json::json!({
                "resourceType": "Bundle",
                "type": "transaction-response",
                "entry": response_entries
            });

            debug!(
                entries = response_entries.len(),
                "Transaction processing completed successfully"
            );

            Ok((StatusCode::OK, Json(response_bundle)).into_response())
        }
        Err(e) => {
            let e = with_client_entry_indices(e, |index| {
                indexed_entries
                    .get(index)
                    .map_or(index, |(original, _, _)| *original)
            });
            // Derive a sanitized reason so backend detail carried by a
            // rolled-back/internal transaction error never reaches the client
            // response, the audit trail, or the entry outcome. The raw detail is
            // preserved server-side by the `error!` log below.
            //
            // The status and the code come from the same triple as the reason,
            // so this synthetic per-entry result cannot contradict the
            // whole-bundle response it accompanies — a rollback is `transient`
            // and retryable, where the hardcoded `processing` it carried meant
            // "there is no point resubmitting the same content unchanged".
            // Audit-only: the client gets `transaction_error_to_response(e)`
            // below, so nothing here is observable on the wire (#504).
            //
            // The prefix follows the variant: "rolled back" is false when the
            // commit's outcome is unknown, so that one reads "Transaction
            // failed" (`transaction_failure_description`).
            let (failure_status, failure_code, failure_reason) =
                transaction_error_response_parts(&e);
            let failure_description = transaction_failure_description(&e, &failure_reason);
            let failure_result = BundleEntryResult::error(
                failure_status.as_u16(),
                create_operation_outcome("error", failure_code, &failure_description),
            );
            let deferred_entries = deferred_gets
                .iter()
                .map(|(index, entry, _)| (index, entry))
                .chain(
                    deferred_operations
                        .iter()
                        .map(|(index, entry, _)| (index, entry)),
                )
                .chain(
                    leading_results
                        .iter()
                        .map(|(index, entry, _)| (index, entry)),
                );
            for (orig_idx, entry) in indexed_entries
                .iter()
                .map(|(index, entry, _)| (index, entry))
                .chain(deferred_entries)
            {
                let correlation_details =
                    EntryAuditCorrelation::from_bundle(&correlation, *orig_idx);
                emit_transaction_entry_audit(
                    state,
                    tenant.tenant_id(),
                    entry,
                    &failure_result,
                    principal,
                    Some(&failure_description),
                    Some(&correlation_details),
                );
            }
            error!(error = %e, "Transaction failed");
            transaction_error_to_response(e)
        }
    }
}

/// A batch entry's `ifMatch` that held: the precondition, and the stored row it
/// was evaluated against. The entry's write is pinned to `current`.
struct HeldIfMatch {
    precondition: EntityTagPrecondition,
    current: StoredResource,
}

/// Evaluates a batch entry's `ifMatch` precondition against stored state.
///
/// Returns `Err` when the entry must not proceed — either the 412 the gate
/// produced, or a storage error rendered as an entry result. Returns
/// `Ok(None)` when there was no precondition to check, and `Ok(Some(held))`
/// when it was satisfied, carrying the row it was satisfied by.
///
/// `ifMatch` is a list, satisfied when any listed tag matches (#311), and `*`
/// requires a current representation — so a supplied `ifMatch` against an
/// absent or deleted resource fails rather than silently creating.
///
/// **The caller writes against `held.current`, not against whatever is current
/// when it writes** (#2527). The `PUT` arm hands it to
/// [`ResourceStorage::update`] and the `DELETE` arm to
/// [`delete_under_precondition`], whose compare-and-swap is keyed on its
/// version, as `handlers::update` and `handlers::delete` do for the single
/// requests (#1404). A writer that lands between this read and the write, from
/// another request or from another entry of the same bundle (entries run
/// concurrently, #505), therefore ends the entry in `VersionConflict` → 409
/// rather than in a write over a version the client never saw; a resource
/// deleted in that window is 404 for a `PUT`, not a revival. Before #2527 the
/// row was dropped here and the arms wrote unconditionally.
///
/// [`delete_under_precondition`]: helios_persistence::core::delete_under_precondition
async fn check_entry_if_match<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    resource_type: &str,
    id: &str,
    if_match: Option<&str>,
) -> Result<Option<HeldIfMatch>, Box<BundleEntryResult>>
where
    S: ResourceStorage + Send + Sync,
{
    // Entries that send no precondition pay nothing — not even the read.
    let Some(raw) = if_match else {
        return Ok(None);
    };

    let current = match state
        .storage()
        .read(tenant.context(), resource_type, id)
        .await
    {
        Ok(current) => current,
        // A deleted resource has no current representation, which is a failed
        // precondition rather than a storage error — the same mapping
        // `handlers::update` and the backends' own batch arms make.
        Err(StorageError::Resource(ResourceError::Gone { .. })) => None,
        Err(e) => return Err(Box::new(entry_storage_failure(e))),
    };

    if let Some(failure) = bundle_if_match_gate(Some(raw), current.as_ref().map(|r| r.version_id()))
    {
        return Err(Box::new(failure));
    }

    // The gate parsed `raw` and found it satisfied, so this parse succeeds and
    // `current` is `Some`: `*` requires a current version and no tag matches
    // `None`. Neither fallback can run; both fail closed rather than panic.
    let precondition = conditional_entry_if_match(Some(raw))?;
    let current = current.ok_or_else(|| {
        Box::new(precondition_failed_entry(
            "If-Match precondition failed: the resource has no current version",
        ))
    })?;
    Ok(Some(HeldIfMatch {
        precondition,
        current,
    }))
}

/// The notice kind a committed transaction write announces, or `None` when
/// the entry is not an announcing write (a non-2xx result, or a method other
/// than POST/PUT). A create answers 201, an update — a conditional PUT that
/// matched an existing resource — answers 200. DELETE is handled apart from
/// this: it carries no body, so its notice is built from the URL instead.
///
/// This is the status-based rule subscription announcements have always used
/// on the transaction path (#1023); it is kept unchanged even though a `200`
/// also answers an `ifNoneExist` POST that matched and wrote nothing.
fn transaction_write_event_type(method: BundleMethod, status: u16) -> Option<WriteKind> {
    if !(200..300).contains(&status) {
        return None;
    }
    match method {
        BundleMethod::Post | BundleMethod::Put | BundleMethod::Patch => Some(if status == 201 {
            WriteKind::Create
        } else {
            WriteKind::Update
        }),
        _ => None,
    }
}

/// The notice one committed transaction entry announces (#1023).
///
/// The atomic transaction path returns `BundleEntryResult`s rather than
/// `StoredResource`s, so the notice is built from the entry's method and the
/// result's stored JSON. Only 2xx write entries announce; a POST or a PUT that
/// created answers 201 (Create), an update answers 200 (Update). A DELETE
/// carries no body, so its id comes from the entry URL — or, for a conditional
/// delete whose URL carries criteria rather than an id, from the `location`
/// the backend names the resource it deleted through (#859, #862). It
/// announces only when it removed a live resource: a delete of something
/// absent or already deleted is a `204` no-op (#2523) and announces nothing,
/// and a conditional delete that matched nothing has no location and nothing
/// to announce. Conditional POST, PUT and PATCH entries return their resource,
/// so they announce through the same arm as their unconditional siblings.
fn transaction_entry_notice(
    entry: &BundleEntry,
    result: &BundleEntryResult,
) -> Option<WriteNotice> {
    match entry.method {
        BundleMethod::Post | BundleMethod::Put | BundleMethod::Patch => {
            let kind = transaction_write_event_type(entry.method, result.status)?;
            let (_, notice) = super::write_event::json_notice(kind, result.resource.as_ref()?)?;
            Some(notice)
        }
        BundleMethod::Delete if result.effect == BundleEntryEffect::Deleted => {
            let (_, id) = parse_request_url(&entry.url).ok()?;
            let id = if id.is_empty() {
                entry
                    .criteria
                    .as_ref()
                    .and(result.location.as_deref())
                    .and_then(AuditTarget::from_location)?
                    .id
            } else {
                id
            };
            (!id.is_empty()).then(|| super::write_event::delete_notice(&id, None))
        }
        _ => None,
    }
}

/// What one committed transaction entry reports to the write observer, as
/// `(resource_type, live_delta, notice)`, or `None` when it neither wrote,
/// changed a live count, nor announces.
///
/// The two facts are decided independently. The live delta comes from the
/// entry's typed [`BundleEntryEffect`] (#1078), so an `ifNoneExist` POST that
/// matched, or a delete of a resource that was not there, moves no count. The
/// notice keeps the status-based rule of [`transaction_entry_notice`]. The
/// type comes from the stored resource when the result carries one, else from
/// the URL.
fn transaction_entry_write(
    entry: &BundleEntry,
    result: &BundleEntryResult,
) -> Option<(String, i64, Option<WriteNotice>)> {
    let notice = transaction_entry_notice(entry, result);
    let live_delta = result.effect.live_count_delta();
    if live_delta == 0 && notice.is_none() && !result.effect.is_write() {
        return None;
    }
    let resource_type = result
        .resource
        .as_ref()
        .and_then(|r| r.get("resourceType"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            parse_request_url(&entry.url)
                .ok()
                .map(|(resource_type, _)| resource_type)
        })
        .filter(|resource_type| !resource_type.is_empty())?;
    Some((resource_type, live_delta, notice))
}

/// Processes a single batch entry, returning a structured BundleEntryResult.
///
/// `audit_target` is an out-parameter for the one case where neither the
/// request URL nor the response body names the entity the entry acted on: a
/// conditional DELETE answers 204 with no body, and its URL carries criteria
/// rather than an id. `emit_entry_audit` reads it after everything else.
///
/// `strict` is whether the Bundle request sent `Prefer: handling=strict`, which
/// a GET entry honours like the direct request does: a history read (#2380), a
/// search and a compartment search (#3466).
#[allow(clippy::too_many_arguments)]
async fn process_batch_entry<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    fhir_version: FhirVersion,
    entry: &Value,
    index: usize,
    principal: Option<&Principal>,
    strict: bool,
    audit_target: &mut Option<AuditTarget>,
) -> BundleEntryResult
where
    S: ResourceStorage
        + SearchProvider
        + IncludeProvider
        + RevincludeProvider
        + ConditionalStorage
        + SystemHistoryProvider
        + Send
        + Sync,
{
    let request = match entry.get("request") {
        Some(r) => r,
        None => {
            return entry_failure(missing_request(index));
        }
    };

    // Resolved through the shared seam, so this arm and the transaction arm
    // accept exactly the same set of codes and refuse the rest with the same
    // status (#502). It runs before the URL parse below, so an entry that is
    // wrong in both ways now reports the method rather than the URL.
    let method = match parse_entry_method(request) {
        Ok(method) => method,
        Err(refusal) => {
            return entry_failure(refusal.into_rest_error(index));
        }
    };
    // An absent `request.url` is a cardinality violation (1..1), reported as
    // `required` — distinct from a url that is present and unusable, which
    // `parse_request_url` refuses below as `value`. Splitting them also closes
    // a divergence: an absent url was caught by `parse_bundle_entry` on the
    // transaction arm and, one line later, by `unwrap_or("")` here, so the two
    // arms described the same entry differently (#504).
    let Some(url) = request.get("url").and_then(|v| v.as_str()) else {
        return entry_failure(missing_url(index));
    };
    let if_match = request.get("ifMatch").and_then(|v| v.as_str());
    let if_none_match = request.get("ifNoneMatch").and_then(|v| v.as_str());
    let if_none_exist = request.get("ifNoneExist").and_then(|v| v.as_str());

    // An operation this server runs from a Bundle entry (#868).
    if let Some(call) = OperationCall::parse(bundle_method_to_http_method(&method), url) {
        let prepared = call.prepare(
            state,
            tenant,
            fhir_version,
            principal,
            entry.get("resource"),
            &format!("batch entry {index}"),
        );
        return match prepared {
            // Boxed: a walk's future is large, and this one is polled inside
            // every batch entry's.
            Ok(operation) => operation_result(Box::pin(operation.execute(state, tenant)).await),
            Err(e) => entry_failure(e),
        };
    }

    // Any other URL that names an operation is refused before anything reads it as a
    // type, an id or a search: the URL parsers below keep only the first or the
    // last two segments and would answer `GET Patient/p1/$everything` as a read
    // of `Patient/p1` (#868). The transaction arm refuses the same URLs through
    // `parse_bundle_entry`, with the same error.
    if let Err(refusal) = refuse_operation_url(&method, url) {
        return entry_failure(refusal.into_rest_error(index));
    }

    // Parse the URL to extract resource type and ID
    let (resource_type, id) = match parse_bundle_request_url(&method, url) {
        Ok(parsed) => parsed,
        Err(e) => {
            return entry_failure(RestError::InvalidElementValue { message: e });
        }
    };

    // A GET entry is a search, read, vread or history read by its URL, decided
    // once here, as the router decides the direct request (#2380). A `_history`
    // URL of none of the history shapes is the same 400 as a malformed URL, and
    // like it is judged before the scope check.
    let get_target = if matches!(method, BundleMethod::Get) {
        match classify_get_entry_url(url) {
            Ok(target) => Some(target),
            Err(message) => {
                return entry_failure(RestError::InvalidElementValue { message });
            }
        }
    } else {
        None
    };

    // Enforce per-entry scope authorization
    let mut compartment = PatientCompartment::unconfined();
    if let Some(principal) = principal {
        // The same enum-typed table the transaction arm uses. The raw-string
        // copy this replaced ended in `_ => FhirOperation::Read`, which was only
        // safe while an unsupported method was caught further down — with the
        // catch-all gone, a method that slipped through would have been
        // authorized as a read and then executed as whatever it was.
        let operation = entry_operation(&method, get_target.as_ref());
        let scope_type = entry_scope_type(&resource_type, get_target.as_ref());
        match SmartScopePolicy::check(principal, scope_type, operation) {
            Ok(AccessScope::Unrestricted) => {}
            // A grant confined to a patient compartment (#1618): a GET entry
            // is confined like its single-resource twin (the search filtered,
            // the read judged on the stored payload below); a write entry is
            // refused, since the batch arm's writes go to storage without the
            // membership checks the single-resource handlers run.
            Ok(AccessScope::PatientCompartment { patient_id }) => {
                if !matches!(method, BundleMethod::Get) {
                    return entry_failure(RestError::Forbidden {
                        message: format!(
                            "{method} {url} (batch entry {index}) is not available under a patient/ scope: writes in a bundle cannot be confined to the launch patient's compartment; use the single-resource endpoints"
                        ),
                    });
                }
                compartment = PatientCompartment::confined_to(patient_id);
            }
            Err(_) => {
                // `forbidden` is a child of `security`; `processing` is not an
                // ancestor of it in any supported version, so a client filtering
                // `code is-a security` to trigger re-auth or re-consent saw a
                // false negative on this denial and only this one (#504).
                return entry_failure(RestError::Forbidden {
                    message: format!(
                        "Insufficient scope for {} on {} (batch entry {})",
                        operation, scope_type, index
                    ),
                });
            }
        }
    }

    // A query on a type-level URL is FHIR conditional criteria (#511). It goes
    // to the backend exactly as written, as the resource endpoints pass their
    // raw query: the shared criteria builder decodes it, once, after splitting
    // it into pairs. Decoding here and re-joining the pairs let a decoded `&`
    // or `=` inside a value become a pair boundary (#1322). GET is exempt — a
    // query there is a search, executed below.
    let criteria = if matches!(method, BundleMethod::Get) {
        None
    } else {
        conditional_criteria(url, &id)
    };

    if let Some(criteria) = criteria {
        // FHIR defines no `POST [type]?[criteria]`; a conditional create is
        // expressed through `request.ifNoneExist`. Refuse rather than guess.
        if matches!(method, BundleMethod::Post) {
            // `value`, not `not-supported`: this is not a spec-defined
            // interaction the server declines, it is a url carrying something
            // FHIR gives no meaning for this method. `not-supported` would
            // invite the client to retry elsewhere; there is nowhere (#504).
            return entry_failure(RestError::InvalidElementValue {
                message: format!(
                    "Entry {index}: POST {url} carries criteria, but a conditional \
                     create is expressed through request.ifNoneExist, not the URL. \
                     Nothing was written."
                ),
            });
        }
        if helios_persistence::search::parse_conditional_criteria(criteria).is_empty() {
            // `Patient?&` decodes to nothing. Empty criteria would match every
            // resource of the type on a literal reading; no conditional
            // interaction means that.
            //
            // `value`: the url is present and its value cannot address what the
            // method needs — the same call the `PUT Patient` guard below makes.
            return entry_failure(RestError::InvalidElementValue {
                message: format!("Entry {index}: {method} {url} carries no usable criteria"),
            });
        }
    }

    let conditional_interaction = match method {
        BundleMethod::Post => if_none_exist.map(|_| ConditionalInteraction::Create),
        BundleMethod::Put => criteria.map(|_| ConditionalInteraction::Update),
        BundleMethod::Patch => criteria.map(|_| ConditionalInteraction::Patch),
        BundleMethod::Delete => criteria.map(|_| ConditionalInteraction::Delete),
        BundleMethod::Get => None,
    };
    if let Some(interaction) = conditional_interaction
        && let Err(error) = super::conditional_support::require_search_grant(
            principal,
            &resource_type,
            interaction,
            Some(&format!("batch entry {index}")),
        )
    {
        return entry_failure(error);
    }

    // `ifMatch` on a conditional update or delete is honoured below, against
    // the resource the criteria resolve to (#1381). What is left to refuse is
    // the pairing FHIR gives no meaning: a precondition on a version beside
    // `ifNoneExist`, or beside criteria on a method with no conditional write.
    let conditional_write = criteria.is_some()
        && matches!(
            method,
            BundleMethod::Put | BundleMethod::Patch | BundleMethod::Delete
        );
    if if_match.is_some() && !conditional_write && (criteria.is_some() || if_none_exist.is_some()) {
        // `invalid` — the parent — rather than either child: both elements are
        // individually well-formed, so neither "a required element is missing"
        // nor one unusable value names the fault. It is the combination (#504).
        return entry_failure(RestError::BadRequest {
            message: format!(
                "Entry {index}: ifMatch cannot be combined with a conditional \
                 interaction ({method} {url}); address the instance directly"
            ),
        });
    }

    // All declared Bundle methods are handled; parse_entry_method rejects unknown codes.
    match method {
        BundleMethod::Get => {
            // A GET entry is a search (`Patient?name=x`, bare `Patient`), an
            // instance read (`Patient/123`), a vread or a history read, per
            // the spec's "read or search" wording for bundle GETs (#478,
            // #2380). `classify_get_entry_url` decided which, above.
            execute_get_entry(
                state,
                tenant,
                &compartment,
                &ChainAccess::for_principal(principal),
                get_target.expect("GET entries are classified above"),
                strict,
                if_none_match,
            )
            .await
        }
        BundleMethod::Post => {
            // Create operation
            let mut resource = match entry.get("resource") {
                Some(r) => r.clone(),
                None => {
                    // `invalid`, not `required`: `Bundle.entry.resource` is
                    // 0..1, and only R5/R6's bdl-3c makes it mandatory for a
                    // POST/PUT/PATCH entry. R4 and R4B have no equivalent —
                    // bdl-5 is satisfied by a request-only entry — so a single
                    // call site serving four versions must not claim a rule
                    // half of them do not have.
                    return entry_failure(RestError::BadRequest {
                        message: "POST entry missing resource".to_string(),
                    });
                }
            };

            // http.html#create: the server ignores an id supplied on a POST and
            // assigns its own — exactly as a standalone create and the
            // transaction executor's `parse_entry` both do. This batch path
            // reads the raw entry resource rather than the parse-time-stripped
            // copy, so without this the create lands under the client id and a
            // later import of the same id silently overwrites it as v2 (#1223).
            if let Some(obj) = resource.as_object_mut() {
                obj.remove("id");
            }

            if let Err(error) =
                admit_bundle_mutation(&method, &resource_type, None, Some(&resource), fhir_version)
            {
                return entry_failure(error);
            }
            if let Err(error) = super::subscription_authority::admit_write(
                state,
                tenant,
                fhir_version,
                &resource_type,
                &resource,
                principal,
            ) {
                return entry_failure(error);
            }

            // Write-path validation (per-entry outcome in batch semantics).
            //
            // The error carries the validator's own multi-issue outcome —
            // per-issue code, severity and `expression` — and
            // `client_outcome` surfaces it verbatim. It used to be flattened
            // to a joined string of `details.text` and re-wrapped under
            // `processing`, which is the lossiest case in #504.
            if let Err(e) = state
                .validation()
                .prepare_write(
                    tenant.tenant_id(),
                    fhir_version,
                    &resource_type,
                    &mut resource,
                )
                .await
            {
                return entry_failure(e);
            }
            super::subscription_activation::apply(
                state,
                fhir_version,
                &resource_type,
                &mut resource,
                None,
            );

            // #3609: referential integrity, per entry in batch semantics.
            if let Err(e) = crate::reference_integrity::check_write(
                state,
                tenant,
                principal,
                &resource_type,
                None,
                &resource,
            )
            .await
            {
                return entry_failure(e);
            }

            // Conditional create. The criteria are passed verbatim, as the
            // resource endpoint passes its `If-None-Exist` header and as the
            // transaction executors pass the same field: it is a form-urlencoded
            // query string by definition, which the shared criteria builder
            // decodes (#1322).
            if let Some(criteria) = if_none_exist {
                if let Err(e) = super::conditional_support::require_create(state.storage()) {
                    return entry_failure(e);
                }
                return match state
                    .storage()
                    .conditional_create(
                        tenant.context(),
                        &resource_type,
                        resource,
                        criteria,
                        fhir_version,
                    )
                    .await
                {
                    Ok(ConditionalCreateResult::Created(stored)) => {
                        super::subscription_authority::record_writer(
                            state,
                            tenant.context(),
                            &resource_type,
                            stored.id(),
                            principal,
                        )
                        .await;
                        // Announced like the unconditional POST below (#862).
                        super::write_event::report(
                            state,
                            tenant.context(),
                            fhir_version,
                            &resource_type,
                            1,
                            Some(super::write_event::stored_notice(
                                WriteKind::Create,
                                &stored,
                            )),
                        );
                        record_stored_profile(state, tenant, fhir_version, &stored);
                        BundleEntryResult::created(stored)
                    }
                    // The match is answered as the resource endpoint answers
                    // it (200, no write) — with the match's location, which the
                    // transaction executors also set through
                    // `bundle_if_none_exist_gate`.
                    Ok(ConditionalCreateResult::Exists(stored)) => {
                        BundleEntryResult::matched_existing(stored)
                    }
                    Ok(ConditionalCreateResult::MultipleMatches(count)) => {
                        entry_failure(RestError::MultipleMatches {
                            operation: "create".to_string(),
                            count,
                        })
                    }
                    Err(e) => conditional_create_entry_failure(e),
                };
            }

            match state
                .storage()
                .create(tenant.context(), &resource_type, resource, fhir_version)
                .await
            {
                Ok(stored) => {
                    super::subscription_authority::record_writer(
                        state,
                        tenant.context(),
                        &resource_type,
                        stored.id(),
                        principal,
                    )
                    .await;
                    // A Bundle write reaches subscribers just as a direct
                    // `POST` does (#1023).
                    super::write_event::report(
                        state,
                        tenant.context(),
                        fhir_version,
                        &resource_type,
                        1,
                        Some(super::write_event::stored_notice(
                            WriteKind::Create,
                            &stored,
                        )),
                    );
                    record_stored_profile(state, tenant, fhir_version, &stored);
                    BundleEntryResult::created(stored)
                }
                Err(e) => entry_storage_failure(e),
            }
        }
        BundleMethod::Put => {
            // Update operation
            let mut resource = match entry.get("resource") {
                Some(r) => r.clone(),
                None => {
                    // See the POST arm: `invalid` rather than `required`,
                    // because R4 and R4B do not require the element.
                    return entry_failure(RestError::BadRequest {
                        message: "PUT entry missing resource".to_string(),
                    });
                }
            };

            if let Err(error) = admit_bundle_mutation(
                &method,
                &resource_type,
                (!id.is_empty()).then_some(id.as_str()),
                Some(&resource),
                fhir_version,
            ) {
                return entry_failure(error);
            }
            if let Err(error) = super::subscription_authority::admit_write(
                state,
                tenant,
                fhir_version,
                &resource_type,
                &resource,
                principal,
            ) {
                return entry_failure(error);
            }

            // Conditional update, mirroring `conditional_update_handler`:
            // upsert, so no match creates (201) and one match updates (200).
            if let Some(criteria) = criteria {
                if let Err(e) = super::conditional_support::require_update(state.storage()) {
                    return entry_failure(e);
                }

                // Ahead of validation, as on the unconditional PUT below: a
                // malformed precondition is a 412, not a 422.
                let if_match = match conditional_entry_if_match(if_match) {
                    Ok(if_match) => if_match,
                    Err(failure) => return *failure,
                };

                if let Err(e) = state
                    .validation()
                    .prepare_write(
                        tenant.tenant_id(),
                        fhir_version,
                        &resource_type,
                        &mut resource,
                    )
                    .await
                {
                    // Same funnel as the unconditional PUT below: the
                    // validator's own multi-issue outcome, verbatim (#504).
                    return entry_failure(e);
                }
                super::subscription_activation::apply(
                    state,
                    fhir_version,
                    &resource_type,
                    &mut resource,
                    None,
                );

                // #3609: referential integrity, per entry in batch semantics.
                if let Err(e) = crate::reference_integrity::check_write(
                    state,
                    tenant,
                    principal,
                    &resource_type,
                    resource.get("id").and_then(Value::as_str),
                    &resource,
                )
                .await
                {
                    return entry_failure(e);
                }

                let upsert =
                    super::update::conditional_update_may_create(state, &resource_type, &resource);
                return match state
                    .storage()
                    .conditional_update(
                        tenant.context(),
                        &resource_type,
                        resource,
                        criteria,
                        upsert,
                        fhir_version,
                        &if_match,
                    )
                    .await
                {
                    Ok(ConditionalUpdateResult::Updated(stored)) => {
                        super::subscription_authority::record_writer(
                            state,
                            tenant.context(),
                            &resource_type,
                            stored.id(),
                            principal,
                        )
                        .await;
                        // Announced like the unconditional PUT below (#862).
                        super::write_event::report(
                            state,
                            tenant.context(),
                            fhir_version,
                            &resource_type,
                            0,
                            Some(super::write_event::stored_notice(
                                WriteKind::Update,
                                &stored,
                            )),
                        );
                        record_stored_profile(state, tenant, fhir_version, &stored);
                        // The versioned location, as the transaction path's
                        // `conditional_update_entry` answers it (#2517).
                        conditional_update_entry(stored)
                    }
                    Ok(ConditionalUpdateResult::Created(stored)) => {
                        super::subscription_authority::record_writer(
                            state,
                            tenant.context(),
                            &resource_type,
                            stored.id(),
                            principal,
                        )
                        .await;
                        // The upsert created: announced as a create (#862).
                        super::write_event::report(
                            state,
                            tenant.context(),
                            fhir_version,
                            &resource_type,
                            1,
                            Some(super::write_event::stored_notice(
                                WriteKind::Create,
                                &stored,
                            )),
                        );
                        record_stored_profile(state, tenant, fhir_version, &stored);
                        BundleEntryResult::created(stored)
                    }
                    // Only reached without upsert: the body named an id
                    // this deployment does not let a client assign (#3611).
                    Ok(ConditionalUpdateResult::NoMatch) => {
                        entry_failure(RestError::UpdateCreateNotAllowed {
                            target: format!("{resource_type}?{criteria}"),
                        })
                    }
                    Ok(ConditionalUpdateResult::MultipleMatches(count)) => {
                        entry_failure(RestError::MultipleMatches {
                            operation: "update".to_string(),
                            count,
                        })
                    }
                    Err(e) => {
                        entry_failure(super::update::conditional_write_error(e, &resource_type))
                    }
                };
            }

            // `PUT Patient` names no instance to update. Left to fall through it
            // reaches `create_or_update` with an empty id, and that writes a row
            // rather than rejecting: the backend inserts `"id": ""` into the
            // resource before delegating to `create`, whose id fallback fires on
            // an absent id, not an empty one. Every later such entry then reads
            // that row back and overwrites it (#503).
            if id.is_empty() {
                // `value`: the element is present and its value cannot address
                // what the method needs. Its sibling guard on DELETE makes the
                // same choice.
                return entry_failure(RestError::InvalidElementValue {
                    message: "PUT entry request.url must address an instance ('[type]/[id]')"
                        .to_string(),
                });
            }

            // Ahead of validation, because every backend evaluates `ifMatch`
            // first: a stale precondition carrying an invalid body is a 412,
            // not a 422.
            let held =
                match check_entry_if_match(state, tenant, &resource_type, &id, if_match).await {
                    Ok(held) => held,
                    Err(failure) => return *failure,
                };

            // Write-path validation (per-entry outcome in batch semantics).
            if let Err(e) = state
                .validation()
                .prepare_write(
                    tenant.tenant_id(),
                    fhir_version,
                    &resource_type,
                    &mut resource,
                )
                .await
            {
                return entry_failure(e);
            }
            super::subscription_activation::apply_to_update(
                state,
                tenant.context(),
                fhir_version,
                &resource_type,
                &id,
                &mut resource,
            )
            .await;

            // #3609: referential integrity, per entry in batch semantics.
            if let Err(e) = crate::reference_integrity::check_write(
                state,
                tenant,
                principal,
                &resource_type,
                Some(&id),
                &resource,
            )
            .await
            {
                return entry_failure(e);
            }

            // With a held `ifMatch` the write is a compare-and-swap against the
            // row the precondition was evaluated on, as `handlers::update`
            // does (#2527): a version written since is `VersionConflict` → 409,
            // a delete since is `NotFound` → 404 rather than a revival.
            // Without one it is the last-writer-wins upsert it always was.
            let written = match held {
                Some(held) => state
                    .storage()
                    .update(tenant.context(), &held.current, resource)
                    .await
                    .map(|stored| (stored, false)),
                // Only the server assigns ids for this type (#3611): the
                // entry may replace a current resource and nothing else.
                None if !state.allows_update_create(&resource_type) => {
                    match super::update::update_existing_only(
                        state,
                        tenant.context(),
                        &resource_type,
                        &id,
                        resource,
                    )
                    .await
                    {
                        Ok(stored) => Ok((stored, false)),
                        Err(refused) => return entry_failure(refused),
                    }
                }
                None => {
                    state
                        .storage()
                        .create_or_update(
                            tenant.context(),
                            &resource_type,
                            &id,
                            resource,
                            fhir_version,
                        )
                        .await
                }
            };
            match written {
                Ok((stored, created)) => {
                    super::subscription_authority::record_writer(
                        state,
                        tenant.context(),
                        &resource_type,
                        stored.id(),
                        principal,
                    )
                    .await;
                    super::write_event::report(
                        state,
                        tenant.context(),
                        fhir_version,
                        &resource_type,
                        i64::from(created),
                        Some(super::write_event::stored_notice(
                            super::write_event::upsert_kind(created),
                            &stored,
                        )),
                    );
                    record_stored_profile(state, tenant, fhir_version, &stored);
                    if created {
                        BundleEntryResult::created(stored)
                    } else {
                        // For updates, include location with versioned URL
                        // (#2517): `[type]/[id]/_history/[vid]`, the form the
                        // created arm and every conditional arm answer.
                        let location = stored.versioned_url();
                        let mut result = BundleEntryResult::updated(stored);
                        result.location = Some(location);
                        result
                    }
                }
                // Also closes a divergence internal to the batch arm: an
                // optimistic-lock failure surfacing here now answers 412 +
                // `conflict`, the pair the `ifMatch` gate above already
                // answers, where it used to answer 412 + `processing`.
                Err(e) => entry_storage_failure(e),
            }
        }
        BundleMethod::Delete => {
            if let Err(error) =
                admit_bundle_mutation(&method, &resource_type, None, None, fhir_version)
            {
                return entry_failure(error);
            }

            // Conditional delete, mirroring `conditional_delete_handler`: no
            // match is a success (R4 §3.1.0.7.1), several matches are 412
            // because `/metadata` elects `conditionalDelete: "single"`.
            if let Some(criteria) = criteria {
                if let Err(e) = super::conditional_support::require_delete(state.storage()) {
                    return entry_failure(e);
                }

                let if_match = match conditional_entry_if_match(if_match) {
                    Ok(if_match) => if_match,
                    Err(failure) => return *failure,
                };

                return match state
                    .storage()
                    .conditional_delete(tenant.context(), &resource_type, criteria, &if_match)
                    .await
                {
                    Ok(ConditionalDeleteResult::Deleted(deleted)) => {
                        if resource_type == "StructureDefinition" {
                            state
                                .validation()
                                .remove_stored_profile(tenant.tenant_id(), deleted.id());
                        }
                        // Announced like the unconditional DELETE below (#862),
                        // naming the resource the criteria resolved to, with the
                        // pre-delete content the result carries.
                        super::write_event::report(
                            state,
                            tenant.context(),
                            fhir_version,
                            &resource_type,
                            -1,
                            Some(super::write_event::delete_notice(
                                deleted.id(),
                                Some(deleted.content().clone()),
                            )),
                        );
                        *audit_target = Some(AuditTarget::from_stored(&deleted));
                        BundleEntryResult::deleted()
                    }
                    Ok(ConditionalDeleteResult::NoMatch) => BundleEntryResult::delete_not_found(),
                    Ok(ConditionalDeleteResult::MultipleMatches(count)) => {
                        entry_failure(RestError::MultipleMatches {
                            operation: "delete".to_string(),
                            count,
                        })
                    }
                    Err(e) => {
                        entry_failure(super::update::conditional_write_error(e, &resource_type))
                    }
                };
            }

            // Mirror of the PUT guard above. FHIR defines no unconditional
            // type-level delete, and an empty id would otherwise target the
            // empty-id row a pre-#503 conditional PUT could have written.
            if id.is_empty() {
                return entry_failure(RestError::InvalidElementValue {
                    message: "DELETE entry request.url must address an instance ('[type]/[id]')"
                        .to_string(),
                });
            }

            // Honour `ifMatch` on DELETE: a client asking to delete only the
            // version it reviewed must not destroy a concurrent amendment.
            let held =
                match check_entry_if_match(state, tenant, &resource_type, &id, if_match).await {
                    Ok(held) => held,
                    Err(failure) => return *failure,
                };

            // With a held `ifMatch` the delete is pinned to the version just
            // evaluated, as `handlers::delete` does (#1404, #2527): a version
            // written since is `VersionConflict` → 409 and survives. Without
            // one it is the plain delete it always was.
            let deleted = match held {
                Some(held) => {
                    delete_under_precondition(
                        state.storage(),
                        tenant.context(),
                        &held.precondition,
                        &held.current,
                    )
                    .await
                }
                None => {
                    state
                        .storage()
                        .delete(tenant.context(), &resource_type, &id)
                        .await
                }
            };
            match deleted {
                Ok(()) => {
                    if resource_type == "StructureDefinition" {
                        state
                            .validation()
                            .remove_stored_profile(tenant.tenant_id(), &id);
                    }
                    super::write_event::report(
                        state,
                        tenant.context(),
                        fhir_version,
                        &resource_type,
                        -1,
                        Some(super::write_event::delete_notice(&id, None)),
                    );
                    BundleEntryResult::deleted()
                }
                // Nothing to delete — never there, or already deleted — is the
                // same successful no-op as `DELETE [type]/[id]` (#2523) and the
                // conditional no-match above: `204`, and nothing announced.
                // With `ifMatch` the same error is not a no-op: an absent
                // resource already answered `412` at the gate, and one deleted
                // after the gate lost a delete pinned to a version, so it keeps
                // its storage mapping (`404`), as `handlers::delete` does.
                Err(StorageError::Resource(
                    ResourceError::NotFound { .. } | ResourceError::Gone { .. },
                )) if if_match.is_none() => BundleEntryResult::delete_not_found(),
                Err(e) => entry_storage_failure(e),
            }
        }
        BundleMethod::Patch => {
            process_batch_patch(
                state,
                tenant,
                fhir_version,
                entry,
                index,
                &resource_type,
                &id,
                criteria,
                if_match,
                principal,
                audit_target,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_batch_patch<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    fhir_version: FhirVersion,
    entry: &Value,
    index: usize,
    resource_type: &str,
    id: &str,
    criteria: Option<&str>,
    if_match: Option<&str>,
    principal: Option<&Principal>,
    audit_target: &mut Option<AuditTarget>,
) -> BundleEntryResult
where
    S: ResourceStorage + SearchProvider + ConditionalStorage + Send + Sync,
{
    if let Err(error) = admit_bundle_mutation(
        &BundleMethod::Patch,
        resource_type,
        None,
        entry.get("resource"),
        fhir_version,
    ) {
        return entry_failure(error);
    }
    let Some(document) = entry.get("resource") else {
        return entry_failure(RestError::BadRequest {
            message: "PATCH entry missing resource".to_string(),
        });
    };
    let patch = match decode_bundle_patch_resource(document, fhir_version) {
        Ok(patch) => patch,
        Err(error) => return entry_failure(error.into()),
    };
    let read = StoredContentGrant::of(principal, resource_type);
    if let Err(error) =
        read.admit_unseen_use(resource_type, &patch, Some(&format!("batch entry {index}")))
    {
        return entry_failure(error);
    }

    let (current, candidate) = if let Some(criteria) = criteria {
        if let Err(error) = super::conditional_support::require_patch(state.storage()) {
            return entry_failure(error);
        }
        let if_match = match conditional_entry_if_match(if_match) {
            Ok(if_match) => if_match,
            Err(failure) => return *failure,
        };
        match state
            .storage()
            .prepare_conditional_patch(tenant.context(), resource_type, criteria, &patch, &if_match)
            .await
        {
            Ok(ConditionalPatchPreparation::Ready { current, patched }) => (current, patched),
            Ok(ConditionalPatchPreparation::NoMatch) => {
                return entry_failure(RestError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: "conditional".to_string(),
                });
            }
            Ok(ConditionalPatchPreparation::MultipleMatches(count)) => {
                return entry_failure(RestError::MultipleMatches {
                    operation: "patch".to_string(),
                    count,
                });
            }
            Err(error) => {
                return entry_failure(super::update::conditional_write_error(error, resource_type));
            }
        }
    } else {
        if id.is_empty() {
            return entry_failure(RestError::InvalidElementValue {
                message: "PATCH entry request.url must address an instance ('[type]/[id]')"
                    .to_string(),
            });
        }
        let current = match state
            .storage()
            .read(tenant.context(), resource_type, id)
            .await
        {
            Ok(Some(current)) => current,
            Ok(None) => {
                return entry_failure(RestError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                });
            }
            Err(error) => return entry_storage_failure(error),
        };
        if let Some(failure) = bundle_if_match_gate(if_match, Some(current.version_id())) {
            return failure;
        }
        let candidate =
            match apply_patch_for_version(current.content(), &patch, current.fhir_version()) {
                Ok(candidate) => candidate,
                Err(error) => return entry_failure(error.into()),
            };
        (current, candidate)
    };

    if let Err(error) = super::subscription_authority::admit_write(
        state,
        tenant,
        current.fhir_version(),
        resource_type,
        &candidate,
        principal,
    ) {
        return entry_failure(error);
    }

    let judged_above = |_: &str, _: &Value| -> RestResult<()> { Ok(()) };
    let validator = RestPatchValidator {
        validation: state.validation(),
        default_fhir_version: state.config().default_fhir_version,
        authority: &judged_above,
        principal,
        authority_refusal: std::sync::Mutex::new(None),
        references: None,
    };
    let mut candidate = candidate;
    validator.prepare_patch_candidate(
        current.fhir_version(),
        resource_type,
        current.content(),
        &mut candidate,
    );
    if let Err(outcome) = validator
        .validate_patch_candidate(
            tenant.context(),
            current.fhir_version(),
            resource_type,
            &candidate,
        )
        .await
    {
        return BundleEntryResult::error(422, outcome);
    }
    // #3609: the references this patch introduces resolve in this tenant.
    if let Err(error) = crate::reference_integrity::check_patch(
        state,
        tenant,
        principal,
        &patch,
        resource_type,
        &candidate,
    )
    .await
    {
        return entry_failure(error);
    }
    let stored = match state
        .storage()
        .update(tenant.context(), &current, candidate)
        .await
    {
        Ok(stored) => stored,
        Err(error) => return entry_storage_failure(error),
    };
    *audit_target = Some(AuditTarget::from_stored(&stored));
    super::subscription_authority::record_writer(
        state,
        tenant.context(),
        resource_type,
        stored.id(),
        principal,
    )
    .await;
    super::write_event::report(
        state,
        tenant.context(),
        stored.fhir_version(),
        resource_type,
        0,
        Some(super::write_event::stored_notice(
            WriteKind::Update,
            &stored,
        )),
    );
    record_stored_profile(state, tenant, stored.fhir_version(), &stored);
    let location = criteria.is_none().then(|| stored.versioned_url());
    let mut result = BundleEntryResult::updated(stored);
    result.location = location;
    if !read.is_unconfined() {
        result.resource = None;
    }
    result
}

/// `result` without its resource, for a response entry whose resource the
/// caller may not read.
fn without_resource(result: &BundleEntryResult) -> BundleEntryResult {
    BundleEntryResult {
        status: result.status,
        location: result.location.clone(),
        etag: result.etag.clone(),
        last_modified: result.last_modified.clone(),
        resource: None,
        outcome: result.outcome.clone(),
        effect: result.effect,
    }
}

/// Applies the type and immutability gates shared by batch and transaction
/// mutations. The caller decides whether the error belongs to one batch entry
/// or rejects the whole transaction.
/// Folds a written StructureDefinition into the tenant profile registry so
/// later entries' `check_write` resolve against it. Every write arm calls this;
/// `batch_concurrency` serializes the bundle when one of them will.
fn record_stored_profile<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    fhir_version: FhirVersion,
    stored: &helios_persistence::types::StoredResource,
) where
    S: ResourceStorage + Send + Sync,
{
    if stored.resource_type() == "StructureDefinition" {
        state.validation().upsert_stored_profile(
            tenant.tenant_id(),
            fhir_version,
            stored.content(),
        );
    }
}

/// The entity a batch entry acted on, when neither its URL nor its response
/// body says: a conditional DELETE's 204 has no body and its URL carries
/// criteria, not an id.
struct AuditTarget {
    resource_type: String,
    id: String,
    patient_reference: Option<String>,
}

impl AuditTarget {
    /// The entity a `[type]/[id]` or `[type]/[id]/_history/[v]` location
    /// names. The patient reference is left to the response body, when the
    /// entry has one.
    fn from_location(location: &str) -> Option<Self> {
        let mut segments = location.split('/').filter(|s| !s.is_empty());
        let resource_type = segments.next()?;
        let id = segments.next()?;
        Some(Self {
            resource_type: resource_type.to_string(),
            id: id.to_string(),
            patient_reference: None,
        })
    }

    fn from_stored(stored: &helios_persistence::types::StoredResource) -> Self {
        Self {
            resource_type: stored.resource_type().to_string(),
            id: stored.id().to_string(),
            patient_reference: extract_patient_from_resource(
                stored.resource_type(),
                stored.content(),
            ),
        }
    }
}

/// The conditional interaction a transaction entry asks for, read off its
/// request before any of it is parsed: `ifNoneExist` on a `POST` is a
/// conditional create, and a query on a type-level `PUT`/`DELETE`/`PATCH` URL
/// a conditional update, delete or patch.
fn transaction_conditional_interaction(entry: &BundleEntry) -> Option<ConditionalInteraction> {
    if matches!(entry.method, BundleMethod::Post) {
        return entry
            .if_none_exist
            .is_some()
            .then_some(ConditionalInteraction::Create);
    }
    let type_level =
        entry.url.contains('?') && parse_request_url(&entry.url).is_ok_and(|(_, id)| id.is_empty());
    if !type_level {
        return None;
    }
    match entry.method {
        BundleMethod::Put => Some(ConditionalInteraction::Update),
        BundleMethod::Delete => Some(ConditionalInteraction::Delete),
        BundleMethod::Patch => Some(ConditionalInteraction::Patch),
        BundleMethod::Get | BundleMethod::Post => None,
    }
}

/// Admits and parses a transaction entry's URL-borne conditional criteria.
///
/// `Ok(None)` for an entry that carries none: an instance URL (its query, if
/// any, is a control parameter) or a bare type URL. `Ok(Some)` carries the
/// typed criteria a backend resolves inside its transaction (#859).
///
/// The criteria go through [`build_conditional_query`], the builder every
/// backend's `ConditionalStorage` uses for the batch arm and the resource
/// endpoints, so a transaction admits exactly what a batch admits: unknown
/// parameters, modifiers the type does not define and valueless criteria are
/// refused, result parameters (`_format`, `_count`, …) are dropped, and a chain
/// is `501`. Criteria that leave nothing to match on are a `400` rather than
/// "matches nothing", which on a `PUT` would create.
///
/// `ifMatch` is allowed: the backend evaluates it against the resource the
/// criteria resolve to, as the batch arm does (#1381).
///
/// [`build_conditional_query`]: helios_persistence::search::build_conditional_query
fn conditional_entry_criteria<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    fhir_version: FhirVersion,
    index: usize,
    entry: &BundleEntry,
) -> RestResult<Option<Vec<SearchParameter>>>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    let (resource_type, id) = parse_request_url(&entry.url).map_err(|e| RestError::BadRequest {
        message: format!("Entry {index}: {e}"),
    })?;
    if !entry.url.contains('?') || !id.is_empty() {
        return Ok(None);
    }
    let method = bundle_method_to_http_method(&entry.method);
    let url = &entry.url;
    if matches!(entry.method, BundleMethod::Post) {
        return Err(RestError::BadRequest {
            message: format!(
                "Entry {index}: POST {url} carries criteria, but a conditional create is \
                 expressed through request.ifNoneExist, not the URL"
            ),
        });
    }
    let no_usable_criteria = || RestError::BadRequest {
        message: format!("Entry {index}: {method} {url} carries no usable criteria"),
    };
    let Some(raw) = conditional_criteria(url, &id) else {
        return Err(no_usable_criteria());
    };

    let registry = state.storage().search_param_registry(tenant.context());
    let registry = registry.read();
    let query = helios_persistence::search::build_conditional_query(
        &registry,
        &resource_type,
        raw,
        helios_persistence::search::ResourceTypeScope::version(fhir_version),
    )
    .map_err(|e| {
        let error = RestError::from(e);
        let (status, _, message) = error.client_response();
        if status == StatusCode::BAD_REQUEST {
            RestError::BadRequest {
                message: format!("Entry {index}: {method} {url}: {message}"),
            }
        } else {
            error
        }
    })?;
    match query {
        Some(query) => Ok(Some(query.parameters)),
        None => Err(no_usable_criteria()),
    }
}

fn admit_bundle_mutation(
    method: &BundleMethod,
    resource_type: &str,
    url_id: Option<&str>,
    resource: Option<&Value>,
    fhir_version: FhirVersion,
) -> RestResult<()> {
    if matches!(method, BundleMethod::Post | BundleMethod::Put) {
        let resource = resource.ok_or_else(|| RestError::BadRequest {
            message: format!("{method} entry missing resource"),
        })?;

        admit_resource_type(resource_type, resource, fhir_version)?;

        if matches!(method, BundleMethod::Put)
            && let Some(url_id) = url_id
        {
            match resource.get("id") {
                None => {
                    return Err(RestError::MissingElement {
                        message: format!(
                            "PUT {resource_type}/{url_id} requires the resource to carry an id matching the URL; it has none"
                        ),
                    });
                }
                Some(body_id) => match body_id.as_str() {
                    None => {
                        return Err(RestError::InvalidElementValue {
                            message: format!(
                                "PUT {resource_type}/{url_id} requires the resource id to be a string matching the URL"
                            ),
                        });
                    }
                    Some(body_id) if body_id != url_id => {
                        return Err(RestError::BadRequest {
                            message: format!(
                                "Resource ID in body ({body_id}) does not match URL ({resource_type}/{url_id})"
                            ),
                        });
                    }
                    Some(_) => {}
                },
            }
        }
    }

    // A DELETE entry has no payload to admit the type through, and a URL
    // deeper than `[type]/[id]` is read as its last two segments, so without
    // this `DELETE Patient/p1/foo` deleted id `foo` of type `p1` and answered
    // 204 for a resource type that does not exist.
    if matches!(method, BundleMethod::Patch | BundleMethod::Delete)
        && !is_valid_resource_type_for_version(resource_type, fhir_version)
    {
        return Err(RestError::UnknownResourceType {
            resource_type: resource_type.to_string(),
            version: fhir_version,
        });
    }

    if resource_type == "AuditEvent"
        && matches!(
            method,
            BundleMethod::Post | BundleMethod::Put | BundleMethod::Patch | BundleMethod::Delete
        )
    {
        return Err(RestError::MethodNotAllowed {
            method: bundle_method_to_http_method(method).to_string(),
            resource_type: resource_type.to_string(),
        });
    }

    Ok(())
}

#[derive(Debug, Clone)]
struct EntryAuditCorrelation {
    bundle_id: String,
    bundle_type: String,
    entry_index: usize,
}

impl EntryAuditCorrelation {
    fn from_bundle(correlation: &AuditCorrelation, entry_index: usize) -> Self {
        Self {
            bundle_id: correlation.bundle_id.clone(),
            bundle_type: correlation.bundle_type.clone(),
            entry_index,
        }
    }
}

/// Emits an audit event for a processed batch entry.
#[allow(clippy::too_many_arguments)]
fn emit_batch_entry_audit<S>(
    state: &AppState<S>,
    tenant: &str,
    entry: &Value,
    result: &BundleEntryResult,
    audit_target: Option<&AuditTarget>,
    principal: Option<&Principal>,
    failure_desc: Option<&str>,
    correlation: Option<&EntryAuditCorrelation>,
) where
    S: ResourceStorage + Send + Sync,
{
    let request = match entry.get("request") {
        Some(request) => request,
        None => return,
    };
    let method = request.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let url = request.get("url").and_then(|v| v.as_str()).unwrap_or("");
    let request_resource = entry.get("resource");
    emit_entry_audit(
        state,
        tenant,
        method,
        url,
        request_resource,
        result,
        audit_target,
        principal,
        failure_desc,
        correlation,
    );
}

/// Emits an audit event for a processed transaction entry.
///
/// `failure_desc` is the finished outcome text of a transaction-level failure
/// ([`transaction_failure_description`]); it also marks the event as a failure
/// whatever the entry's own status.
fn emit_transaction_entry_audit<S>(
    state: &AppState<S>,
    tenant: &str,
    entry: &BundleEntry,
    result: &BundleEntryResult,
    principal: Option<&Principal>,
    failure_desc: Option<&str>,
    correlation: Option<&EntryAuditCorrelation>,
) where
    S: ResourceStorage + Send + Sync,
{
    // A conditional entry's URL carries criteria, not an id, and a delete's
    // 204 has no body; the backend names the resource it resolved through
    // `location` (#859).
    let target = entry
        .criteria
        .as_ref()
        .and(result.location.as_deref())
        .and_then(AuditTarget::from_location);
    emit_entry_audit(
        state,
        tenant,
        bundle_method_to_http_method(&entry.method),
        &entry.url,
        entry.resource.as_ref(),
        result,
        target.as_ref(),
        principal,
        failure_desc,
        correlation,
    );
}

/// Builds and records an audit event for a bundle entry result.
///
/// `failure_desc`, when present, is the whole `outcomeDesc` of a
/// transaction-level failure and overrides the entry's own outcome text.
#[allow(clippy::too_many_arguments)]
fn emit_entry_audit<S>(
    state: &AppState<S>,
    tenant: &str,
    method: &str,
    url: &str,
    request_resource: Option<&Value>,
    result: &BundleEntryResult,
    audit_target: Option<&AuditTarget>,
    principal: Option<&Principal>,
    failure_desc: Option<&str>,
    correlation: Option<&EntryAuditCorrelation>,
) where
    S: ResourceStorage + Send + Sync,
{
    let Some(sink) = state.audit_sink() else {
        return;
    };

    // A vread or history entry is audited as the direct request is (#2380). The
    // audit middleware records those through `balp::detect_interaction`, which
    // calls all of them a query (`E`) and names `Type/id` for a vread and an
    // instance history, the type alone for a type history and nothing for a
    // system history. A compartment search is a query that names no entity
    // (#3051). Read and type-search entries keep the Read action.
    let get_target = (method == "GET")
        .then(|| classify_get_entry_url(url).ok())
        .flatten();
    // An operation entry is audited as an execution on the type and id its URL
    // names, as the direct request is (#868).
    let operation_call = OperationCall::parse(method, url);
    let history_audit = match &operation_call {
        Some(call) => {
            let patient = call.everything_patient(principal);
            Some(HistoryAudit {
                action: helios_audit::balp::detect_interaction(
                    call.method(),
                    &call.path(),
                    Some(call.resource_type()),
                    call.id(),
                ),
                resource_type: call.resource_type(),
                id: call.id(),
                answers_with_bundle: true,
                patient: patient.map(|id| format!("Patient/{id}")),
            })
        }
        None => get_target.as_ref().and_then(GetEntryTarget::history_audit),
    };

    let action = history_audit
        .as_ref()
        .map_or_else(|| method_to_audit_action(method), |audit| audit.action);
    let outcome = if failure_desc.is_some() || result.status >= 400 {
        "8"
    } else {
        "0"
    };

    let (mut resource_type, mut resource_id) = match &history_audit {
        Some(audit) => (
            audit.resource_type.to_string(),
            audit.id.map(str::to_string),
        ),
        None => {
            let parsed = parse_request_url(url).ok();
            (
                parsed
                    .as_ref()
                    .map(|(rt, _)| rt.clone())
                    .unwrap_or_default(),
                parsed
                    .as_ref()
                    .and_then(|(_, id)| (!id.is_empty()).then_some(id.clone())),
            )
        }
    };

    // The resource the entry answers with names the entity, unless it is a
    // `history` Bundle: that names no entity, and taking it for one audited an
    // instance history as `Bundle/p1` and a type history as `Bundle/_history`.
    // A vread's body is the version itself, so it still names its entity.
    if let Some(resource) = result
        .resource
        .as_ref()
        .or_else(|| (method != "PATCH").then_some(request_resource).flatten())
        .filter(|_| {
            !history_audit
                .as_ref()
                .is_some_and(|audit| audit.answers_with_bundle)
        })
    {
        if let Some(rt) = resource.get("resourceType").and_then(|v| v.as_str()) {
            resource_type = rt.to_string();
        }
        if let Some(id) = resource.get("id").and_then(|v| v.as_str()) {
            resource_id = Some(id.to_string());
        }
    }

    // An explicit target wins: it exists precisely because the URL and the
    // body name nothing (conditional DELETE).
    if let Some(target) = audit_target {
        resource_type = target.resource_type.clone();
        resource_id = Some(target.id.clone());
    }

    let patient_ref = result
        .resource
        .as_ref()
        .and_then(|resource| {
            let rt = resource
                .get("resourceType")
                .and_then(|v| v.as_str())
                .unwrap_or(&resource_type);
            extract_patient_from_resource(rt, resource)
        })
        .or_else(|| {
            (method != "PATCH")
                .then_some(request_resource)
                .flatten()
                .and_then(|resource| {
                    let rt = resource
                        .get("resourceType")
                        .and_then(|v| v.as_str())
                        .unwrap_or(&resource_type);
                    extract_patient_from_resource(rt, resource)
                })
        })
        // A vread or history entry has no body naming the patient (a history
        // Bundle names none), so it falls back to the entity, as the audit
        // middleware does for the direct request (#2380).
        .or_else(|| {
            history_audit.as_ref().and_then(|audit| {
                audit.patient.clone().or_else(|| {
                    helios_audit::patient::PatientResolver::resolve(
                        &resource_type,
                        resource_id.as_deref(),
                        None,
                        None,
                    )
                })
            })
        });

    let mut builder = AuditEventBuilder::new(state.audit_source_observer())
        .action(action)
        .outcome(outcome);

    if let Some(desc) = failure_desc {
        builder = builder.outcome_desc(desc);
    } else if let Some(desc) = extract_outcome_description(result.outcome.as_ref()) {
        builder = builder.outcome_desc(desc);
    }

    if let Some(id) = resource_id.as_deref()
        && !resource_type.is_empty()
    {
        builder = builder.resource(&resource_type, id);
    }
    if let Some(correlation) = correlation {
        builder = builder
            .detail("bundle-id", &correlation.bundle_id)
            .detail("bundle-type", &correlation.bundle_type)
            .detail("entry-index", correlation.entry_index.to_string());
    }

    if let Some(patient_ref) =
        patient_ref.or_else(|| audit_target.and_then(|t| t.patient_reference.clone()))
    {
        builder = builder.patient(patient_ref);
    }
    if let Some(principal) = principal {
        builder = builder.principal(principal);
    }
    // After the principal: the tenant the entry actually ran in wins over the
    // token's claim (they agree whenever the claim is present).
    builder = builder.tenant(tenant);

    let sink = Arc::clone(sink);
    let event = builder.build();
    tokio::spawn(async move {
        sink.record(event).await;
    });
}

fn method_to_audit_action(method: &str) -> AuditAction {
    match method {
        "GET" => AuditAction::Read,
        "POST" => AuditAction::Create,
        "PUT" | "PATCH" => AuditAction::Update,
        "DELETE" => AuditAction::Delete,
        _ => AuditAction::Execute,
    }
}

fn bundle_method_to_http_method(method: &BundleMethod) -> &'static str {
    match method {
        BundleMethod::Get => "GET",
        BundleMethod::Post => "POST",
        BundleMethod::Put => "PUT",
        BundleMethod::Patch => "PATCH",
        BundleMethod::Delete => "DELETE",
    }
}

/// Reads the first issue's text for an audit event's `outcomeDesc`.
///
/// Falls back to `diagnostics`. The one batch entry outcome #504 deliberately
/// leaves alone — the 412 from
/// [`helios_persistence::core::preconditions::precondition_failed_entry`] —
/// writes its text there rather than to `details.text`, so a failed `ifMatch`
/// produced an AuditEvent with no description at all.
fn extract_outcome_description(outcome: Option<&Value>) -> Option<String> {
    let issue = outcome?.get("issue")?.as_array()?.first()?;
    issue
        .get("details")
        .and_then(|details| details.get("text"))
        .and_then(|text| text.as_str())
        .or_else(|| issue.get("diagnostics").and_then(Value::as_str))
        .map(ToString::to_string)
}

/// Parses a request URL to extract resource type and optional ID.
///
/// The query string is split off **before** the path is parsed. FHIR conditional
/// criteria routinely contain `/` — the spec's own transaction example carries
/// `Patient?identifier=http:/example.org/fhir/ids|456456` — so splitting the raw
/// URL on `/` first folds the criteria into the resource type, and the caller
/// then addresses storage with a type like `Patient?identifier=http:` (#503).
///
/// Empty segments are dropped rather than yielded, so a leading `/` and the
/// `[type]/?[criteria]` form that `http.html` prints for conditional delete both
/// reduce to the type alone instead of producing an empty id.
///
/// The query itself is deliberately not returned. Callers recover conditional
/// criteria via [`conditional_criteria`] and resolve them separately (#511).
fn parse_request_url(url: &str) -> Result<(String, String), String> {
    let path = url.split_once('?').map_or(url, |(path, _)| path);
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());

    // Unlike the previous `Vec`-and-`match` shape, this arm is reachable: an
    // absent or empty `request.url` used to parse as the resource type `""`,
    // which the POST arm then created a row under.
    let resource_type = segments
        .next()
        .ok_or_else(|| "Entry request.url is empty".to_string())?;

    // The first two segments are the address: the instance a mutation writes.
    // A GET entry is classified by `classify_get_entry_url` before dispatch, so
    // for `Patient/123/_history/1` this address is only the resource type the
    // scope check judges, never a read of the current `Patient/123` (#2380).
    Ok((
        resource_type.to_string(),
        segments.next().unwrap_or_default().to_string(),
    ))
}

/// Parses the target of a Bundle request using the method's URL shape.
///
/// Mutation URLs may be absolute or carry a server path prefix. POST targets
/// the final path segment as a resource type, while PUT, PATCH, and DELETE
/// target the final two segments as `[type]/[id]`. This matches the transaction
/// backends. GET keeps the first-two-segment address; `classify_get_entry_url`
/// decides what a GET entry is.
fn parse_bundle_request_url(
    method: &BundleMethod,
    request_url: &str,
) -> Result<(String, String), String> {
    if matches!(method, BundleMethod::Get) {
        return parse_request_url(request_url);
    }

    let path = match url::Url::parse(request_url) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https") => parsed.path().to_string(),
        Ok(_) => return Err("Entry request.url uses an unsupported absolute scheme".to_string()),
        Err(_) => request_url
            .split_once('?')
            .map_or(request_url, |(path, _)| path)
            .to_string(),
    };
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();

    match method {
        BundleMethod::Post => segments
            .last()
            .map(|resource_type| ((*resource_type).to_string(), String::new()))
            .ok_or_else(|| "Entry request.url is empty".to_string()),
        BundleMethod::Put | BundleMethod::Patch | BundleMethod::Delete => {
            // A `_history` segment addresses nothing a mutation entry can act
            // on; read as the last two segments, `Observation/o1/_history`
            // was the instance `_history` of type `o1`, which answered 204
            // and erased nothing. The history deletes have no Bundle form.
            // Only the literal segment is refused: an id or a path prefix that
            // merely starts with `_` is addressed as before (ids are #2525's
            // decision, prefixes #2750's).
            if segments.contains(&"_history") {
                return Err(format!(
                    "{method} entry request.url cannot address '_history': a Bundle entry \
                     writes or deletes an instance ('[type]/[id]') or by criteria \
                     ('[type]?[parameters]'); history is erased through the instance endpoint"
                ));
            }
            if request_url
                .split_once('?')
                .is_some_and(|(_, query)| !query.is_empty())
                && segments
                    .last()
                    .is_some_and(|segment| is_valid_resource_type(segment))
            {
                return Ok((
                    segments.last().expect("checked above").to_string(),
                    String::new(),
                ));
            }
            if segments.len() < 2 {
                return Err(format!(
                    "{method} entry request.url must address an instance ('[type]/[id]')"
                ));
            }
            let len = segments.len();
            Ok((segments[len - 2].to_string(), segments[len - 1].to_string()))
        }
        BundleMethod::Get => unreachable!("GET returned above"),
    }
}

/// Rewrites a mutation URL to the relative form every transaction backend
/// parses identically. The query is retained so existing refusal and
/// conditional-interaction checks still see it before storage.
fn canonical_bundle_mutation_url(
    method: &BundleMethod,
    request_url: &str,
) -> Result<String, String> {
    let (resource_type, id) = parse_bundle_request_url(method, request_url)?;
    let mut canonical = if id.is_empty() {
        resource_type
    } else {
        format!("{resource_type}/{id}")
    };
    if let Some((_, query)) = request_url.split_once('?') {
        canonical.push('?');
        canonical.push_str(query);
    }
    Ok(canonical)
}

/// Returns the conditional criteria an entry URL carries, if any.
///
/// A query on a **type-level** URL (`Patient?identifier=x`) is FHIR conditional
/// criteria. A query on an **instance** URL (`Patient/123?_format=json`) is a
/// control parameter — the entry addresses a known resource either way — so it
/// is not reported here.
///
/// A bare `Patient?` carries no criteria and is not conditional; treating it as
/// one would match every resource of the type.
fn conditional_criteria<'a>(url: &'a str, id: &str) -> Option<&'a str> {
    if !id.is_empty() {
        return None;
    }
    url.split_once('?')
        .map(|(_, query)| query)
        .filter(|query| !query.is_empty())
}

/// Why a bundle entry's `request.method` was refused.
///
/// The refusal carries its own status so the batch and transaction arms cannot
/// disagree about it. Batch renders it as a per-entry response and transaction
/// as the whole-bundle error, but the status is decided once, here — which is
/// the divergence #502 is about.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryMethodRefusal {
    /// `request.method` is absent, or is not a JSON string.
    Missing,
    /// Present, but not an `http-verb` code. Carries the raw spelling so the
    /// message can show the client exactly what was sent.
    NotCanonical(String),
    /// `HEAD` — a legal `http-verb` code this server does not accept in a Bundle.
    Head,
}

impl EntryMethodRefusal {
    /// Renders the refusal as the error **both** arms report.
    ///
    /// #515 gave this type a `status()` beside this function and pinned the two
    /// with a test — agreement by hand. There is now one function, so the
    /// status *and* the issue code are decided once, by the [`RestError`] this
    /// produces: the batch arm wraps it with [`entry_failure`] and the
    /// transaction arm returns it as the whole-bundle error (#504).
    ///
    /// The per-variant text was previously a separate `message()`, whose `Head`
    /// arm this function computed and then discarded — which is why the batch
    /// arm printed HEAD guidance the transaction arm never showed.
    fn into_rest_error(self, index: usize) -> RestError {
        match self {
            // 405 + `not-supported`. HEAD is a legal `http-verb` code, so the
            // entry is well-formed instance data and it is the interaction the
            // server does not implement inside a Bundle. The guidance rides in
            // `resource_type` because `MethodNotAllowed` renders
            // "Method {method} not allowed on {resource_type}" and has no
            // detail slot — that is how both arms come to print it.
            Self::Head => RestError::MethodNotAllowed {
                method: "HEAD".to_string(),
                resource_type: format!(
                    "a Bundle entry (entry {index}) — use GET, or send HEAD to the \
                     instance endpoint directly"
                ),
            },
            // 400 + `required`: `Bundle.entry.request.method` is 1..1 in every
            // supported version, so an absent code is a cardinality violation
            // rather than an unusable value.
            Self::Missing => RestError::MissingElement {
                message: format!("Entry {index}: request.method is required"),
            },
            // 400 + `value`: the element is present and its value fails the
            // required binding. Deliberately not `code-invalid`, which names
            // that mechanism precisely but is a **child of `processing`** —
            // emitting it would move a malformed-instance failure back into the
            // branch #504 exists to escape.
            Self::NotCanonical(raw) => RestError::InvalidElementValue {
                message: format!(
                    "Entry {index}: '{raw}' is not an http-verb code. \
                     Bundle.entry.request.method is a code with a required binding to \
                     http://hl7.org/fhir/ValueSet/http-verb, and FHIR codes are \
                     case-sensitive — use GET, POST, PUT, PATCH or DELETE."
                ),
            },
        }
    }
}

/// `Bundle.entry.request` is absent.
///
/// Shared by both arms so the batch entry outcome and the whole-bundle
/// transaction error carry one message and one code. `request` is 0..1 in the
/// StructureDefinition, but it is mandatory for these bundle types — `bdl-3` in
/// R4/R4B, and transitively `bdl-3c` in R5/R6, which requires
/// `request.method.exists()`. The invariant key stays out of the message: the
/// handler serves all four versions and `bdl-3` does not exist in R5 or R6.
fn missing_request(index: usize) -> RestError {
    RestError::MissingElement {
        message: format!(
            "Entry {index}: request is required — a batch or transaction entry must carry it."
        ),
    }
}

/// `Bundle.entry.request.url` is absent.
///
/// Distinct from a url that is present but names nothing (`""`, `"/"`,
/// `"?identifier=x"`), which [`parse_request_url`] refuses as `value`.
fn missing_url(index: usize) -> RestError {
    RestError::MissingElement {
        message: format!("Entry {index}: request.url is required (it is 1..1)."),
    }
}

/// Parses a bundle entry's `request.method` into a [`BundleMethod`].
///
/// **This is the only `&str` -> `BundleMethod` table in this crate.** Both the
/// batch and the transaction arm go through it, which is the point: they used
/// to carry two independently-written matchers that disagreed, so the same
/// Bundle succeeded as a `transaction` and failed as a `batch` (#502).
///
/// The match is deliberately **case-sensitive**. `Bundle.entry.request.method`
/// is a `code` with a *required* binding to `http://hl7.org/fhir/ValueSet/http-verb`,
/// whose concepts are `caseSensitive: true` and uppercase in every FHIR version
/// this server supports. A lowercase `"post"` is therefore invalid instance
/// data, not a valid entry a strict server wrongly rejects — so the previous
/// `to_uppercase()` on the transaction path was the non-conformant matcher, and
/// removing it is the fix rather than copying it across.
fn parse_entry_method(request: &Value) -> Result<BundleMethod, EntryMethodRefusal> {
    let Some(raw) = request.get("method").and_then(Value::as_str) else {
        return Err(EntryMethodRefusal::Missing);
    };

    match raw {
        "GET" => Ok(BundleMethod::Get),
        "POST" => Ok(BundleMethod::Post),
        "PUT" => Ok(BundleMethod::Put),
        "PATCH" => Ok(BundleMethod::Patch),
        "DELETE" => Ok(BundleMethod::Delete),
        // A legal code, but one no bundle arm implements. HEAD *is* served on
        // the instance-read route; it is Bundle entries it is refused in.
        "HEAD" => Err(EntryMethodRefusal::Head),
        _ => Err(EntryMethodRefusal::NotCanonical(raw.to_string())),
    }
}

/// Why a bundle entry's `request.url` was refused for what it says about an
/// operation (#868).
///
/// A URL whose **last** path segment begins with `$` names an operation
/// (`$lookup`, `[type]/$expand`, `[type]/[id]/$purge`). The few a Bundle entry
/// runs are taken out first ([`OperationCall::parse`]); the rest are not
/// dispatched. They are refused honestly rather than left to the
/// entry parsers, which know only resources: the POST parser takes the last
/// segment for a resource type, the GET parser keeps the first two segments of
/// an address and so answered `GET Patient/p1/$everything` as a read of
/// `Patient/p1`, and the backends' transaction parser takes the last two
/// segments of any URL as `[type]/[id]`.
///
/// Like [`EntryMethodRefusal`], the refusal carries its own status and wording,
/// so the batch arm (a per-entry outcome) and the transaction arm (the
/// whole-bundle error) cannot disagree about it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OperationUrlRefusal {
    /// The last path segment names an operation. Carries the operation as
    /// spelled (`$lookup`), the entry's HTTP method and its URL as sent.
    Operation {
        operation: String,
        method: &'static str,
        url: String,
    },
    /// A segment other than the last begins with `$`. No FHIR URL has an
    /// operation name before its end, and an id cannot begin with `$`, so the
    /// URL is malformed and is not guessed at.
    MisplacedOperation { segment: String, url: String },
}

impl OperationUrlRefusal {
    /// Renders the refusal as the error **both** arms report.
    ///
    /// An operation is `501` + `not-supported` ([`RestError::NotImplemented`]):
    /// a spec-defined interaction the server does not dispatch from a Bundle
    /// entry yet, which is that variant's documented meaning, and the status
    /// the transaction arm already answers for an entry its backend cannot
    /// honour (a conditional interaction on a backend that cannot resolve it
    /// inside a transaction). A client reading it learns the operation exists
    /// and is not available *here*; the guidance says where it is.
    ///
    /// A misplaced `$` segment is `400` + `value`, as every other malformed
    /// entry URL is.
    fn into_rest_error(self, index: usize) -> RestError {
        match self {
            // `NotImplemented` renders "Feature '{feature}' is not implemented.",
            // so the text is a clause that reads inside it, as the conditional
            // refusal's does. It names the client's entry index: both arms call
            // this before entries are reordered.
            Self::Operation {
                operation,
                method,
                url,
            } => RestError::NotImplemented {
                feature: format!(
                    "operation {operation} is not supported in Bundle entries \
                     (entry {index}: {method} {url}); invoke it directly against the REST API"
                ),
            },
            Self::MisplacedOperation { segment, url } => RestError::InvalidElementValue {
                message: format!(
                    "Entry {index}: request.url '{url}' has the segment '{segment}' before its \
                     last path segment. A '$' segment names an operation and can only end a URL."
                ),
            },
        }
    }
}

/// Refuses a Bundle entry URL that names an operation, or that puts a `$`
/// segment where none can be (#868).
///
/// This is the one place the URL's `$` segments are judged, and both bundle
/// arms call it, for **every** method, before anything parses the URL as a
/// resource type, an id or a search. The query string is not part of the path,
/// so `Observation/$lastn?max=3` is an operation and `Patient?name=$x` is
/// still a search. A leading `/`, an absolute `http(s)` URL with a base path,
/// and a percent-encoded `%24` for the `$` are the same operation, because the
/// direct route would decode them to it.
///
/// A `$` segment is an operation only as the last one. A `$` anywhere else is a
/// malformed URL, not an operation: valid FHIR ids are `[A-Za-z0-9\-.]{1,64}`,
/// so no id begins with `$` either.
fn refuse_operation_url(method: &BundleMethod, url: &str) -> Result<(), OperationUrlRefusal> {
    let path = entry_url_path(url);
    let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let Some(last) = segments.pop() else {
        return Ok(());
    };

    if let Some(segment) = segments.into_iter().find(|s| is_operation_segment(s)) {
        return Err(OperationUrlRefusal::MisplacedOperation {
            segment: operation_name(segment),
            url: url.to_string(),
        });
    }
    if is_operation_segment(last) {
        return Err(OperationUrlRefusal::Operation {
            operation: operation_name(last),
            method: bundle_method_to_http_method(method),
            url: url.to_string(),
        });
    }
    Ok(())
}

/// The path of an entry URL, without its query: the part `$` segments are read in.
///
/// An absolute `http(s)` URL contributes its path (the base path included);
/// anything else is taken as written, as the entry URL parsers take it.
fn entry_url_path(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https") => parsed.path().to_string(),
        _ => url
            .split_once('?')
            .map_or(url, |(path, _)| path)
            .to_string(),
    }
}

/// Whether a path segment is an operation name: it begins with `$`, written
/// plainly or percent-encoded (`%24`, either case of the hex digits).
fn is_operation_segment(segment: &str) -> bool {
    segment.starts_with('$')
        || segment
            .get(..3)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("%24"))
}

/// The operation name of a segment [`is_operation_segment`] accepted, with a
/// percent-encoded `$` written plainly (`%24lookup` -> `$lookup`).
fn operation_name(segment: &str) -> String {
    match segment.get(..3) {
        Some(prefix) if prefix.eq_ignore_ascii_case("%24") => format!("${}", &segment[3..]),
        _ => segment.to_string(),
    }
}

/// Why a bundle entry could not be parsed at all.
///
/// Split from a bare `String` so the method refusal keeps its status across the
/// transaction boundary; flattening it there is what would re-create #502's
/// divergence in a new place.
#[derive(Debug)]
enum EntryParseError {
    Method(EntryMethodRefusal),
    /// `Bundle.entry.request` is absent.
    MissingRequest,
    /// `Bundle.entry.request.url` is absent.
    MissingUrl,
    /// `Bundle.entry.request.url` is present but names nothing a mutation
    /// can address (from [`canonical_bundle_mutation_url`]).
    MalformedUrl(String),
    /// `Bundle.entry.request.url` names an operation, or puts a `$` segment
    /// where no operation can be (#868).
    OperationUrl(OperationUrlRefusal),
}

impl EntryParseError {
    fn into_rest_error(self, index: usize) -> RestError {
        match self {
            Self::Method(refusal) => refusal.into_rest_error(index),
            Self::OperationUrl(refusal) => refusal.into_rest_error(index),
            // Both arms now reach the same helper, so an absent element is
            // described once rather than by whichever arm noticed it first.
            Self::MissingRequest => missing_request(index),
            Self::MissingUrl => missing_url(index),
            // The batch arm renders the same parser's error as
            // `InvalidElementValue` (400 `value`); keep the arms agreeing.
            Self::MalformedUrl(message) => RestError::InvalidElementValue {
                message: format!("Entry {}: {}", index, message),
            },
        }
    }
}

/// What a `GET` entry's `request.url` asks for, decided once before dispatch the
/// way the router decides the direct request (#478, #2380).
#[derive(Debug, Clone, PartialEq, Eq)]
enum GetEntryTarget {
    /// `[type]` or `[type]?[params]`: a type-level search.
    Search {
        resource_type: String,
        pairs: Vec<(String, String)>,
    },
    /// `[type]/[id]`: an instance read.
    Read { resource_type: String, id: String },
    /// `[type]/[id]/_history/[vid]`: a version read.
    Vread {
        resource_type: String,
        id: String,
        version_id: String,
    },
    /// `[type]/[id]/_history`, `[type]/_history` or `_history`.
    History {
        level: HistoryLevel,
        pairs: Vec<(String, String)>,
    },
    /// `[compartment-type]/[id]/[type]` or `[compartment-type]/[id]/*`: a
    /// compartment search, judged and answered as the direct request is.
    CompartmentSearch {
        compartment_type: String,
        compartment_id: String,
        target_type: String,
        pairs: Vec<(String, String)>,
    },
}

/// A transaction's GET entry that runs after the commit: what it asks for and
/// the compartment its own scope confines it to, both decided once, in the
/// transaction's first loop (#2380).
///
/// The compartment is per entry, as in a batch. A token such as
/// `user/Observation.rs patient/*.rs` confines a `Patient` entry and leaves an
/// `Observation` entry unconfined, in the same Bundle.
struct DeferredGet {
    target: GetEntryTarget,
    compartment: PatientCompartment,
}

/// Classifies a `GET` entry's `request.url`.
///
/// A leading `/` is tolerated and empty segments are dropped. The history
/// shapes are `_history`, `[type]/_history`, `[type]/[id]/_history` and
/// `[type]/[id]/_history/[vid]`; a path with a `_history` segment in any other
/// place is an error, because answering it as a read of its first two segments
/// would return different data from what the URL asks for. One segment is a
/// search, exactly two are a read, and three whose first and last are
/// resource types (the last may be `*`) are a compartment search, as the
/// router reads the direct request; any other deeper path is an error for the
/// same reason, since the storage layer reads the last two segments of an
/// entry URL. A query on a read or vread is ignored.
///
/// The error is the message of the `400` / `value` entry (batch) or of the
/// failed bundle (transaction).
fn classify_get_entry_url(url: &str) -> Result<GetEntryTarget, String> {
    let (path, query) = match url.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (url, None),
    };
    let segments: Vec<&str> = path
        .trim_start_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let pairs = || crate::extractors::query_pairs::parse_query_pairs(query);

    match segments.as_slice() {
        [] => Err("Entry request.url is empty".to_string()),
        ["_history"] => Ok(GetEntryTarget::History {
            level: HistoryLevel::System,
            pairs: pairs(),
        }),
        [resource_type, "_history"] if *resource_type != "_history" => {
            Ok(GetEntryTarget::History {
                level: HistoryLevel::Type {
                    resource_type: (*resource_type).to_string(),
                },
                pairs: pairs(),
            })
        }
        [resource_type, id, "_history"] if *resource_type != "_history" && *id != "_history" => {
            Ok(GetEntryTarget::History {
                level: HistoryLevel::Instance {
                    resource_type: (*resource_type).to_string(),
                    id: (*id).to_string(),
                },
                pairs: pairs(),
            })
        }
        [resource_type, id, "_history", version_id]
            if *resource_type != "_history" && *id != "_history" && *version_id != "_history" =>
        {
            Ok(GetEntryTarget::Vread {
                resource_type: (*resource_type).to_string(),
                id: (*id).to_string(),
                version_id: (*version_id).to_string(),
            })
        }
        _ if segments.contains(&"_history") => Err(format!(
            "GET {url} is not a read, vread, history or search URL: _history may only end a \
             [type]/[id], [type] or system URL, or be followed by a version id"
        )),
        [resource_type] => Ok(GetEntryTarget::Search {
            resource_type: (*resource_type).to_string(),
            pairs: pairs(),
        }),
        // Exactly the address the scope check judges: the storage layer
        // parsers take the last two segments of an entry URL, so a deeper
        // path would be judged on one type and read on another.
        [resource_type, id] => Ok(GetEntryTarget::Read {
            resource_type: (*resource_type).to_string(),
            id: (*id).to_string(),
        }),
        [compartment_type, compartment_id, target_type]
            if is_valid_resource_type(compartment_type)
                && (*target_type == "*" || is_valid_resource_type(target_type)) =>
        {
            Ok(GetEntryTarget::CompartmentSearch {
                compartment_type: (*compartment_type).to_string(),
                compartment_id: (*compartment_id).to_string(),
                target_type: (*target_type).to_string(),
                pairs: pairs(),
            })
        }
        _ => Err(format!(
            "GET {url} is not a read, vread, history or search URL: a read is [type]/[id] and \
             a compartment search [compartment-type]/[id]/[type]"
        )),
    }
}

/// How the audit trail names a vread, history or compartment-search `GET`
/// entry or an operation entry, which is not how it names a plain read or type
/// search (#2380, #3051, #868).
struct HistoryAudit<'a> {
    /// What the audit middleware records for the direct request.
    action: AuditAction,
    resource_type: &'a str,
    id: Option<&'a str>,
    /// The entry answers with a `history` Bundle, which names no entity. A
    /// vread's body is the version itself, and does. A compartment search
    /// answers with a `searchset` Bundle, which names none either, and neither
    /// does an operation's answer.
    answers_with_bundle: bool,
    /// The patient a search of a `Patient` compartment is about; `None` for
    /// every other shape, whose patient comes from the entity.
    patient: Option<String>,
}

impl GetEntryTarget {
    /// How the audit event of this entry is named, as the audit middleware
    /// names the direct request; `None` for a read or a type search, which
    /// keep their own action and the entity the URL and the body give.
    ///
    /// A compartment search is a query (`E`) with no resource entity: neither
    /// the resource that names the compartment nor the `searchset` Bundle is
    /// what was read. A `Patient` compartment names its patient.
    ///
    /// `balp::detect_interaction` calls a vread and every history read a query
    /// (`E`), because it matches any `/_history` path. A vread and an instance
    /// history name `Type/id`, a type history the type alone (no entity) and a
    /// system history nothing.
    fn history_audit(&self) -> Option<HistoryAudit<'_>> {
        let (path, resource_type, id) = match self {
            Self::Vread {
                resource_type,
                id,
                version_id,
            } => (
                format!("/{resource_type}/{id}/_history/{version_id}"),
                resource_type.as_str(),
                Some(id.as_str()),
            ),
            Self::History { level, .. } => match level {
                HistoryLevel::Instance { resource_type, id } => (
                    format!("/{resource_type}/{id}/_history"),
                    resource_type.as_str(),
                    Some(id.as_str()),
                ),
                HistoryLevel::Type { resource_type } => (
                    format!("/{resource_type}/_history"),
                    resource_type.as_str(),
                    None,
                ),
                HistoryLevel::System => ("/_history".to_string(), "", None),
            },
            Self::CompartmentSearch {
                compartment_type,
                compartment_id,
                target_type,
                ..
            } => {
                return Some(HistoryAudit {
                    action: helios_audit::balp::detect_interaction(
                        "GET",
                        &format!("/{compartment_type}/{compartment_id}/{target_type}"),
                        Some(compartment_type.as_str()),
                        Some(compartment_id.as_str()),
                    ),
                    resource_type: target_type.as_str(),
                    id: None,
                    answers_with_bundle: true,
                    patient: (compartment_type.as_str() == "Patient")
                        .then(|| format!("Patient/{compartment_id}")),
                });
            }
            Self::Search { .. } | Self::Read { .. } => {
                return None;
            }
        };
        Some(HistoryAudit {
            action: helios_audit::balp::detect_interaction(
                "GET",
                &path,
                (!resource_type.is_empty()).then_some(resource_type),
                id,
            ),
            resource_type,
            id,
            answers_with_bundle: matches!(self, Self::History { .. }),
            patient: None,
        })
    }
}

/// Answers a classified `GET` entry.
///
/// Shared by the batch arm and the transaction's post-commit GET loop, so one
/// URL is answered one way whichever Bundle it arrives in. A vread and a
/// history read go through [`execute_vread`] and [`execute_history_bundle`], the
/// code the direct handlers call (#2380).
///
/// `strict` is the Bundle request's `Prefer: handling=strict`, honoured as the
/// direct handler honours it: by a history read (#2380), by a search, where an
/// unknown parameter, an unsupported `_sort` or a failed terminology expansion
/// becomes this entry's error (#3466), and by a compartment search, where an
/// unknown parameter does. A read and a vread take no parameters to judge.
///
/// `if_none_match` is the entry's `ifNoneMatch`, honoured on an instance read
/// only (#869): `GET [type]/[id]` answers `If-None-Match` and the other three
/// targets do not, so neither does their entry. The transaction arm runs an
/// instance read inside the storage transaction, not here; the backends reach
/// the same answer through [`bundle_read_result`].
async fn execute_get_entry<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    compartment: &PatientCompartment,
    chains: &ChainAccess,
    target: GetEntryTarget,
    strict: bool,
    if_none_match: Option<&str>,
) -> BundleEntryResult
where
    S: ResourceStorage
        + SearchProvider
        + IncludeProvider
        + RevincludeProvider
        + SystemHistoryProvider
        + Send
        + Sync,
{
    match target {
        GetEntryTarget::Search {
            resource_type,
            pairs,
        } => {
            match crate::handlers::search::execute_search_bundle(
                state,
                tenant,
                compartment,
                chains,
                &resource_type,
                pairs,
                // The Bundle request's `Prefer: handling`, honoured as a direct
                // search honours it: under strict an unknown parameter, an
                // unsupported `_sort` or a failed terminology expansion of a
                // `:in` / `:below` / `:above` parameter fails this entry
                // (#3466) instead of answering a wider searchset.
                strict,
                None,
            )
            .await
            {
                Ok(bundle) => searchset_result(bundle),
                // Rendered through the funnel like every other entry
                // failure. #481 wrote this as `let (status, _, details) =
                // e.client_response()` — the same code-discard #504
                // deleted everywhere else, which would have made a search
                // entry the one path still answering `processing`.
                Err(e) => entry_failure(e),
            }
        }
        GetEntryTarget::CompartmentSearch {
            compartment_type,
            compartment_id,
            target_type,
            pairs,
        } => {
            match crate::handlers::compartment::execute_compartment_search_bundle(
                state,
                tenant,
                state.config().default_fhir_version,
                compartment,
                chains,
                &compartment_type,
                &compartment_id,
                &target_type,
                pairs,
                // `Prefer: handling`, as for the search entry above: under
                // strict an unknown parameter fails this entry (#3466).
                strict,
            )
            .await
            {
                Ok(bundle) => searchset_result(bundle),
                Err(e) => entry_failure(e),
            }
        }
        GetEntryTarget::Read { resource_type, id } => {
            // Read operation
            match state
                .storage()
                .read(tenant.context(), &resource_type, &id)
                .await
            {
                // Under a compartment-confined grant the stored payload is
                // judged exactly as `GET [type]/[id]` judges it (#1618).
                Ok(Some(stored)) => match compartment.assert_member(
                    || state.storage().search_param_registry(tenant.context()),
                    stored.fhir_version(),
                    stored.content(),
                    "read",
                ) {
                    Ok(()) => bundle_read_result(stored, if_none_match),
                    Err(e) => entry_failure(e),
                },
                // The one expression this PR changes on the arm #478/#481 is
                // rewriting. `not-found` is the only issue-type code whose
                // definition names HTTP 404, and all three backends already
                // emit it for the byte-identical condition inside their own
                // transaction executors — this entry was the outlier.
                Ok(None) => entry_failure(RestError::NotFound {
                    resource_type: resource_type.clone(),
                    id: id.clone(),
                }),
                Err(e) => entry_failure(compartment.read_error(e, state.return_gone())),
            }
        }
        GetEntryTarget::Vread {
            resource_type,
            id,
            version_id,
        } => {
            if let Err(e) = check_entry_resource_type(state, &resource_type) {
                return entry_failure(e);
            }
            match execute_vread(state, tenant, compartment, &resource_type, &id, &version_id).await
            {
                // The same etag and lastModified as a read entry.
                Ok(stored) => BundleEntryResult::ok(stored),
                Err(e) => entry_failure(e),
            }
        }
        GetEntryTarget::History { level, pairs } => {
            // A system history names no type.
            let typed = match &level {
                HistoryLevel::Instance { resource_type, .. }
                | HistoryLevel::Type { resource_type } => Some(resource_type.as_str()),
                HistoryLevel::System => None,
            };
            if let Some(resource_type) = typed
                && let Err(e) = check_entry_resource_type(state, resource_type)
            {
                return entry_failure(e);
            }
            match execute_history_bundle(state, tenant, compartment, &level, &pairs, strict).await {
                Ok(history) => searchset_result(history.bundle),
                Err(e) => entry_failure(e),
            }
        }
    }
}

/// Refuses a resource type the server does not serve, as the router does for a
/// direct request.
///
/// The router's `reject_unknown_resource_type` never sees a Bundle entry, so
/// `Patinet/1/_history/1` and `Patinet/_history` would otherwise reach storage
/// and answer `404` / `not-found` or an empty history, where the direct request
/// is `404` / `not-supported` (#989).
///
/// The type is judged against the server's default FHIR version
/// (`ServerConfig::default_fhir_version`), as `execute_search_bundle` judges a
/// search entry's, and not against the Bundle request's negotiated version: a
/// type that exists only in another version than the default is refused here
/// even in a Bundle that asked for that version.
fn check_entry_resource_type<S>(state: &AppState<S>, resource_type: &str) -> Result<(), RestError>
where
    S: ResourceStorage + Send + Sync,
{
    let version = state.config().default_fhir_version;
    if is_valid_resource_type_for_version(resource_type, version) {
        Ok(())
    } else {
        Err(RestError::UnknownResourceType {
            resource_type: resource_type.to_string(),
            version,
        })
    }
}

/// Takes a transaction entry that invokes an operation a Bundle entry runs
/// (#868), leaving any other entry, malformed ones included, to
/// [`parse_bundle_entry`].
///
/// The submitted resource is an operation input, not a resource to create, so
/// it keeps the `id` a `POST` entry's resource loses.
fn take_operation_entry(entry: &mut Value) -> Option<(OperationCall, BundleEntry)> {
    let request = entry.get("request")?;
    let method = parse_entry_method(request).ok()?;
    let url = request.get("url")?.as_str()?.to_string();
    let call = OperationCall::parse(bundle_method_to_http_method(&method), &url)?;
    let resource = entry.get_mut("resource").map(Value::take);
    let bundle_entry = BundleEntry {
        method,
        url,
        resource,
        if_match: None,
        if_none_match: None,
        if_none_exist: None,
        full_url: None,
        criteria: None,
        update_only: false,
    };
    Some((call, bundle_entry))
}

/// The failure of a transaction that rests on the operation of entry `index`,
/// saying so.
fn operation_entry_error(index: usize, error: RestError) -> RestError {
    match error {
        RestError::BadRequest { message } => RestError::BadRequest {
            message: format!("Entry {index}: {message}"),
        },
        RestError::ServiceUnavailable { message } => RestError::ServiceUnavailable {
            message: format!("Entry {index}: {message}"),
        },
        RestError::TerminologyOperationFailed {
            status,
            mut outcome,
        } => {
            // An upstream expression is relative to the request sent there.
            for issue in outcome["issue"].as_array_mut().into_iter().flatten() {
                if let Some(issue) = issue.as_object_mut() {
                    issue.remove("location");
                    issue.insert(
                        "expression".to_string(),
                        serde_json::json!([format!("Bundle.entry[{index}]")]),
                    );
                }
            }
            RestError::TerminologyOperationFailed { status, outcome }
        }
        other => other,
    }
}

/// The entry result of an operation: `200` with the resource it answers with,
/// or its failure.
fn operation_result(outcome: RestResult<Value>) -> BundleEntryResult {
    match outcome {
        Ok(resource) => searchset_result(resource),
        Err(e) => entry_failure(e),
    }
}

/// Builds the entry result embedding a searchset Bundle (bundle GET search) or
/// a history Bundle (bundle GET history, #2380).
fn searchset_result(bundle: Value) -> BundleEntryResult {
    BundleEntryResult {
        status: 200,
        location: None,
        etag: None,
        last_modified: None,
        resource: Some(bundle),
        outcome: None,
        effect: BundleEntryEffect::Read,
    }
}

/// Renders a failed Bundle entry.
///
/// **Replaces `create_error_result`,** which hardcoded `"code": "processing"`
/// across nineteen call sites, so a scope denial, a missing resource, a
/// malformed entry and an unsupported method were distinguishable only by
/// `response.status` and free-text English (#504).
///
/// The status and the OperationOutcome both come from
/// [`RestError::client_outcome`] — the same function `impl IntoResponse for
/// RestError` uses — so a per-entry outcome and the single-resource response
/// for the identical failure are produced by one mapping rather than by two
/// kept in step by review. That is what makes the two describable as the same
/// error rather than two errors that happen to agree.
fn entry_failure(err: RestError) -> BundleEntryResult {
    let (status, outcome) = err.client_outcome();
    BundleEntryResult::error(status.as_u16(), outcome)
}

/// Parses the `ifMatch` of a conditional entry (`PUT`/`DELETE [type]?[criteria]`)
/// into the precondition [`ConditionalStorage`] evaluates against the resource
/// the criteria resolve to (#1381).
///
/// A malformed value is the entry's `412`, worded as
/// [`bundle_if_match_gate`] words it for an instance entry — never an absent
/// precondition.
fn conditional_entry_if_match(
    if_match: Option<&str>,
) -> Result<helios_persistence::core::EntityTagPrecondition, Box<BundleEntryResult>> {
    helios_persistence::core::EntityTagPrecondition::parse(if_match).map_err(|e| {
        Box::new(helios_persistence::core::precondition_failed_entry(
            &format!("If-Match precondition failed: {e}"),
        ))
    })
}

/// Renders a storage error as a failed Bundle entry.
///
/// **Replaces `entry_error`,** which called `client_response()`, bound the
/// correct FHIR issue code to `_code` and discarded it, after which
/// `create_error_result` stamped `processing` over the result. Deleting that
/// one underscore-binding corrects five call sites by construction.
///
/// The sanitizing behaviour is unchanged and is now strictly stronger: the code
/// comes from the same sanitized triple as the message, so it cannot classify
/// an error more specifically than the message is permitted to describe it.
fn entry_storage_failure(err: StorageError) -> BundleEntryResult {
    entry_failure(RestError::from(err))
}

/// A conditional create (`If-None-Exist`) that fails because the active storage
/// backend cannot resolve the match criteria — it has neither a search backend
/// nor a conditional store (e.g. `s3`, or `mongodb` with no search backend). The
/// raw `UnsupportedCapability` surfaces through the generic mapping as
/// "Feature 'search' is not implemented" (or 'conditional_create'), which blames
/// a capability the client never invoked; this names the operation it did ask
/// for. Still a 501 `not-supported`, per entry. Whether these backends should
/// gain identifier-scoped conditional create is a separate product decision
/// (#1225).
fn conditional_create_entry_failure(err: StorageError) -> BundleEntryResult {
    if matches!(
        &err,
        StorageError::Backend(
            helios_persistence::error::BackendError::UnsupportedCapability { .. }
        )
    ) {
        return entry_failure(RestError::NotImplemented {
            feature: "conditional create (If-None-Exist) on this storage backend".to_string(),
        });
    }
    entry_storage_failure(err)
}

/// Returns HTTP status text for a status code.
///
/// Every status [`RestError::client_response`] can produce for an entry has an
/// arm here; anything else renders as `"<code> Unknown"`. The 413/429/503/504
/// arms were missing while every entry error carried `processing`, so nothing
/// noticed — an entry hitting an exhausted pool rendered `"503 Unknown"`
/// beside a correct `transient` code once the codes were threaded (#504).
fn status_text(code: &str) -> &'static str {
    match code {
        "200" => "OK",
        "201" => "Created",
        "204" => "No Content",
        "304" => "Not Modified",
        "400" => "Bad Request",
        "401" => "Unauthorized",
        "403" => "Forbidden",
        "404" => "Not Found",
        "405" => "Method Not Allowed",
        "406" => "Not Acceptable",
        "409" => "Conflict",
        "410" => "Gone",
        "412" => "Precondition Failed",
        "413" => "Payload Too Large",
        "415" => "Unsupported Media Type",
        "422" => "Unprocessable Entity",
        "429" => "Too Many Requests",
        "500" => "Internal Server Error",
        "501" => "Not Implemented",
        "503" => "Service Unavailable",
        "504" => "Gateway Timeout",
        _ => "Unknown",
    }
}

/// Parses a bundle entry from JSON into a BundleEntry struct.
///
/// Returns the BundleEntry and optionally the fullUrl for reference resolution.
/// Resolves conditional references (`Type?query`) in the bundle's resources
/// against the server's content, per the transaction processing rules:
/// exactly one match rewrites the reference to `Type/id`, zero or several
/// fail the bundle (#459). They used to pass through into storage verbatim,
/// where nothing can search or resolve them.
///
/// Each lookup is a search on the referenced type and is authorized as
/// `GET [type]?query` is: the token needs a search grant on that type, and a
/// grant confined to the launch patient's compartment confines the lookup.
/// Every reference is judged before any lookup runs, so a token without the
/// grant is refused whole and learns nothing about the referenced type — not
/// whether a match exists, how many, nor its id. A chained or `_has`
/// parameter in the reference searches other types too; each of those hops
/// is judged as that search judges it ([`ChainAccess`]).
async fn resolve_conditional_references<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    fhir_version: FhirVersion,
    principal: Option<&Principal>,
    indexed_entries: &mut [(usize, BundleEntry, Option<String>)],
) -> RestResult<()>
where
    S: ResourceStorage + helios_persistence::core::SearchProvider + Send + Sync,
{
    use std::collections::HashMap;

    // Collect every distinct conditional reference first: bundles repeat the
    // same one heavily (every Synthea entry names its location), and each
    // lookup is a search.
    let mut conditionals: HashMap<String, Option<String>> = HashMap::new();
    for (_, entry, _) in indexed_entries.iter() {
        if let Some(resource) = &entry.resource {
            collect_conditional_references(resource, &mut conditionals);
        }
    }
    if conditionals.is_empty() {
        return Ok(());
    }

    let mut compartments: HashMap<String, PatientCompartment> = HashMap::new();
    for reference in conditionals.keys() {
        let (resource_type, _) = reference.split_once('?').expect("collected with a '?'");
        if compartments.contains_key(resource_type) {
            continue;
        }
        let compartment = match principal {
            Some(principal) => {
                let scope =
                    SmartScopePolicy::check(principal, resource_type, FhirOperation::Search)
                        .map_err(|_| RestError::Forbidden {
                            message: format!(
                                "Insufficient scope for search on {resource_type} (conditional reference '{reference}')"
                            ),
                        })?;
                PatientCompartment::from_access_scope(Some(&scope))
            }
            None => PatientCompartment::unconfined(),
        };
        compartments.insert(resource_type.to_string(), compartment);
    }

    // Each lookup below is a search, and a search reads the index — which
    // on a composite backend is a secondary that lags the store the server
    // has already returned `201` from. Resolving against that lag rejected
    // transactions naming resources committed seconds earlier, with a
    // diagnostic that said the resource did not exist (#1047). Ask storage
    // to make its acknowledged writes visible first, for exactly the types
    // the references name; consistent backends answer this for free.
    let mut referenced_types: Vec<&str> = conditionals
        .keys()
        .filter_map(|reference| reference.split_once('?').map(|(head, _)| head))
        .collect();
    referenced_types.sort_unstable();
    referenced_types.dedup();
    state
        .storage()
        .ensure_writes_visible(tenant.context(), &referenced_types)
        .await
        .map_err(RestError::from)?;

    let chains = ChainAccess::for_principal(principal);
    let hop_guard = chains.guard(fhir_version);
    for (reference, resolved) in conditionals.iter_mut() {
        let (resource_type, query_string) =
            reference.split_once('?').expect("collected with a '?'");
        let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query_string.as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        // `_in` is resolved by the search handlers, not here: refuse it rather
        // than let it reach the backend unresolved.
        if pairs
            .iter()
            .any(|(k, _)| k.split(':').next() == Some("_in"))
        {
            return Err(RestError::BadRequest {
                message: format!(
                    "Conditional reference '{reference}' is not a valid search: \
                     '_in' is not supported in conditional references"
                ),
            });
        }
        let registry = state.storage().search_param_registry(tenant.context());
        let query = {
            let registry = registry.read();
            crate::extractors::build_search_query_from_pairs(
                resource_type,
                &pairs,
                &registry,
                state.config().default_fhir_version,
            )
            .map_err(|e| RestError::BadRequest {
                message: format!("Conditional reference '{reference}' is not a valid search: {e}"),
            })?
        };
        // Confined before the chains are resolved, as a type search is.
        let mut query = query;
        // A conditional reference names a top-level resource of its type.
        // `_contained` would resolve it to whatever resource contains a
        // match, of any type and outside the token's grants
        // (GHSA-hjqv-wmqg-j54h); it is a result parameter, ignored here as
        // the other conditional criteria ignore it.
        query.contained = helios_persistence::types::ContainedMode::Off;
        query.contained_return = helios_persistence::types::ContainedReturn::Container;
        compartments
            .get(resource_type)
            .expect("judged above")
            .confine_query(fhir_version, &mut query)?;
        // `search()` does not read a chain or `_has` (#1389): resolve them
        // into an `_id` filter first, as a type search does, with every hop
        // judged against the token as that search judges it (#2501).
        let options = helios_persistence::search::ChainResolveOptions {
            hop_guard: hop_guard
                .as_ref()
                .map(|g| g as &dyn helios_persistence::search::ChainHopGuard),
            ..Default::default()
        };
        let mut query = helios_persistence::search::resolve_chains_with(
            state.storage(),
            tenant.context(),
            &query,
            options,
        )
        .await
        .map_err(RestError::from)?;
        // Two is enough to prove the match is not unique.
        query.count = Some(2);
        let result = state
            .storage()
            .search(tenant.context(), &query)
            .await
            .map_err(RestError::from)?;
        match result.resources.items.as_slice() {
            [only] => {
                *resolved = Some(format!("{}/{}", only.resource_type(), only.id()));
            }
            [] => {
                return Err(RestError::BadRequest {
                    message: format!(
                        "Conditional reference '{reference}' matches no existing resource"
                    ),
                });
            }
            _ => {
                return Err(RestError::BadRequest {
                    message: format!(
                        "Conditional reference '{reference}' matches more than one resource"
                    ),
                });
            }
        }
    }

    for (_, entry, _) in indexed_entries.iter_mut() {
        if let Some(resource) = &mut entry.resource {
            rewrite_conditional_references(resource, &conditionals);
        }
    }
    Ok(())
}

/// Holds a transaction's write entries to `HFS_REFERENCE_POLICY` (#3609).
///
/// POST and PUT entries are checked whole, here. A PATCH entry's result only
/// exists inside the storage transaction, where nothing can be looked up, so
/// what its patch document can introduce is resolved here and returned for
/// [`RestPatchValidator`] to judge the patched candidate with.
async fn check_transaction_references<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    fhir_version: FhirVersion,
    principal: Option<&Principal>,
    indexed_entries: &[(usize, BundleEntry, Option<String>)],
) -> RestResult<Option<crate::reference_integrity::IntroducedReferences>>
where
    S: ResourceStorage + SearchProvider + Send + Sync,
{
    use crate::reference_integrity::{BundleScope, ReferenceGuard, Write};

    let Some(guard) = ReferenceGuard::for_request(state, tenant, principal) else {
        return Ok(None);
    };

    // What the bundle itself settles: the entries a reference may name, and
    // the resources it removes. Built twice, since the PATCH entries' share
    // outlives this function.
    let scope = || {
        let mut scope = BundleScope::default();
        for (_, entry, full_url) in indexed_entries {
            let instance = parse_bundle_request_url(&entry.method, &entry.url)
                .ok()
                .filter(|(_, id)| !id.is_empty());
            match entry.method {
                BundleMethod::Post | BundleMethod::Put => {
                    if let Some(full_url) = full_url {
                        scope.writes_full_url(full_url);
                    }
                    if let (BundleMethod::Put, Some((resource_type, id))) =
                        (&entry.method, &instance)
                    {
                        scope.writes(resource_type, id);
                    }
                }
                BundleMethod::Delete => {
                    if let Some((resource_type, id)) = &instance {
                        scope.deletes(resource_type, id);
                    }
                }
                _ => {}
            }
        }
        scope
    };

    let mut targets = Vec::new();
    let mut patches = Vec::new();
    for (index, entry, _) in indexed_entries {
        let Some(resource) = &entry.resource else {
            continue;
        };
        match entry.method {
            BundleMethod::Post | BundleMethod::Put => {
                // An entry whose URL does not parse is refused by its own arm.
                if let Ok(target) = parse_bundle_request_url(&entry.method, &entry.url) {
                    targets.push((*index, target, resource));
                }
            }
            BundleMethod::Patch => {
                // Likewise a patch document that does not decode.
                if let Ok(patch) = decode_bundle_patch_resource(resource, fhir_version) {
                    patches.push(patch);
                }
            }
            _ => {}
        }
    }
    let writes: Vec<Write<'_>> = targets
        .iter()
        .map(|(index, (resource_type, id), resource)| Write {
            resource_type,
            id: (!id.is_empty()).then_some(id.as_str()),
            content: resource,
            label: Some(format!("Entry {index}")),
        })
        .collect();
    guard.check(&writes, Some(&scope())).await?;

    if patches.is_empty() {
        return Ok(None);
    }
    guard
        .introduced_by(patches.iter(), Some(scope()))
        .await
        .map(Some)
}

/// Whether a reference literal is a conditional reference (`Type?query`).
fn is_conditional_reference(reference: &str) -> bool {
    match reference.split_once('?') {
        Some((head, query)) => {
            !head.is_empty()
                && !query.is_empty()
                && head.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                && head.chars().all(|c| c.is_ascii_alphanumeric())
        }
        None => false,
    }
}

/// Walks a resource collecting conditional `reference` literals.
fn collect_conditional_references(
    value: &Value,
    out: &mut std::collections::HashMap<String, Option<String>>,
) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(reference)) = map.get("reference")
                && is_conditional_reference(reference)
            {
                out.entry(reference.clone()).or_insert(None);
            }
            for v in map.values() {
                collect_conditional_references(v, out);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                collect_conditional_references(item, out);
            }
        }
        _ => {}
    }
}

/// Rewrites collected conditional `reference` literals to their resolutions.
fn rewrite_conditional_references(
    value: &mut Value,
    resolved: &std::collections::HashMap<String, Option<String>>,
) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(reference)) = map.get("reference")
                && let Some(Some(target)) = resolved.get(reference)
            {
                map.insert("reference".to_string(), Value::String(target.clone()));
            }
            for v in map.values_mut() {
                rewrite_conditional_references(v, resolved);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                rewrite_conditional_references(item, resolved);
            }
        }
        _ => {}
    }
}

fn bundle_entries(bundle: Value) -> Vec<Value> {
    match bundle {
        Value::Object(mut object) => match object.remove("entry") {
            Some(Value::Array(entries)) => entries,
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn parse_bundle_entry(mut entry: Value) -> Result<(BundleEntry, Option<String>), EntryParseError> {
    let taken_resource = entry.get_mut("resource").map(Value::take);
    let request = entry
        .get("request")
        .ok_or(EntryParseError::MissingRequest)?;

    // Was an independently-written `to_uppercase()` ladder — the second of the
    // two matchers #502 is about. It no longer case-folds: `request.method` is a
    // `code` with a required binding, and folding it was the only thing standing
    // between invalid instance data and a real write. The refusal keeps its
    // status across this boundary so the whole-bundle error the caller raises
    // agrees with the per-entry result the batch arm would produce.
    let method = parse_entry_method(request).map_err(EntryParseError::Method)?;

    let raw_url = request
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or(EntryParseError::MissingUrl)?
        .to_string();
    // Before the URL is canonicalized, and for every method:
    // `canonical_bundle_mutation_url` keeps the last one or two segments of a
    // mutation URL, and a GET URL goes to the backend as written, so either
    // would act on part of an operation URL (#868). The batch arm calls the
    // same function.
    refuse_operation_url(&method, &raw_url).map_err(EntryParseError::OperationUrl)?;
    let url = if matches!(
        method,
        BundleMethod::Post | BundleMethod::Put | BundleMethod::Patch | BundleMethod::Delete
    ) {
        canonical_bundle_mutation_url(&method, &raw_url).map_err(EntryParseError::MalformedUrl)?
    } else {
        raw_url
    };

    let mut resource = taken_resource;
    // Per http.html#create the server ignores an id supplied on a POST — the
    // same strip create_handler applies. Bundles that repeat shared resources
    // under fixed ids (Synthea's Organizations/Practitioners) used to fail
    // whole with "already exists" on the second transaction (#647).
    if matches!(method, BundleMethod::Post)
        && let Some(Value::Object(obj)) = resource.as_mut()
    {
        obj.remove("id");
    }
    let full_url = entry
        .get("fullUrl")
        .and_then(|v| v.as_str())
        .map(String::from);

    // Parse conditional headers
    let if_match = request
        .get("ifMatch")
        .and_then(|v| v.as_str())
        .map(String::from);
    let if_none_match = request
        .get("ifNoneMatch")
        .and_then(|v| v.as_str())
        .map(String::from);
    let if_none_exist = request
        .get("ifNoneExist")
        .and_then(|v| v.as_str())
        .map(String::from);

    Ok((
        BundleEntry {
            method,
            url,
            resource,
            if_match,
            if_none_match,
            if_none_exist,
            full_url: None, // Will be set later
            criteria: None,
            update_only: false,
        },
        full_url,
    ))
}

/// Maps a [`BundleMethod`] to a [`FhirOperation`] for scope checking.
fn bundle_method_to_fhir_operation(method: &BundleMethod) -> FhirOperation {
    match method {
        BundleMethod::Get => FhirOperation::Read,
        BundleMethod::Post => FhirOperation::Create,
        BundleMethod::Put | BundleMethod::Patch => FhirOperation::Update,
        BundleMethod::Delete => FhirOperation::Delete,
    }
}

/// A transaction entry that writes a Subscription or a topic is judged by the
/// writer's authority over the resource types the topic names (see
/// `subscription_authority`). The submitted resource of a POST or PUT is the
/// document the entry will store. A PATCH is judged here on the current
/// document as it reads before the transaction, patched as the batch arm
/// patches it, which refuses the bundle before any entry runs; the candidate
/// the transaction computes from the row it reads is judged again by
/// [`RestPatchValidator`], and that judgement is the one that binds. An entry
/// with nothing to judge yet (no resource, malformed patch, no match) is left
/// to the transaction.
async fn admit_subscription_authority_entry<S>(
    state: &AppState<S>,
    tenant: &TenantExtractor,
    fhir_version: FhirVersion,
    index: usize,
    entry: &BundleEntry,
    principal: &Principal,
) -> RestResult<()>
where
    S: ResourceStorage + ConditionalStorage + Send + Sync,
{
    let (resource_type, id) =
        parse_request_url(&entry.url).map_err(|e| RestError::InvalidElementValue {
            message: format!("Entry {index}: {e}"),
        })?;
    if !super::subscription_authority::is_judged(&resource_type) {
        return Ok(());
    }
    let document = match entry.method {
        BundleMethod::Post | BundleMethod::Put => match &entry.resource {
            Some(resource) => resource.clone(),
            None => return Ok(()),
        },
        BundleMethod::Patch => {
            let Some(document) = &entry.resource else {
                return Ok(());
            };
            let Ok(patch) = decode_bundle_patch_resource(document, fhir_version) else {
                return Ok(());
            };
            let Ok(if_match) =
                helios_persistence::core::EntityTagPrecondition::parse(entry.if_match.as_deref())
            else {
                return Ok(());
            };
            if let Some(criteria) = conditional_criteria(&entry.url, &id) {
                match state
                    .storage()
                    .prepare_conditional_patch(
                        tenant.context(),
                        &resource_type,
                        criteria,
                        &patch,
                        &if_match,
                    )
                    .await
                {
                    Ok(ConditionalPatchPreparation::Ready { patched, .. }) => patched,
                    _ => return Ok(()),
                }
            } else {
                match state
                    .storage()
                    .read(tenant.context(), &resource_type, &id)
                    .await
                {
                    Ok(Some(current)) => {
                        match apply_patch_for_version(
                            current.content(),
                            &patch,
                            current.fhir_version(),
                        ) {
                            Ok(candidate) => candidate,
                            Err(_) => return Ok(()),
                        }
                    }
                    _ => return Ok(()),
                }
            }
        }
        BundleMethod::Get | BundleMethod::Delete => return Ok(()),
    };
    super::subscription_authority::admit_write(
        state,
        tenant,
        fhir_version,
        &resource_type,
        &document,
        Some(principal),
    )
}

/// The interaction a bundle entry is authorized for, as the authorization
/// middleware judges the direct request: a search, a type history and a
/// system history are a `Search` (SMART App Launch 2.2, #2980); a read, a
/// vread and an instance history are a `Read`; the writes follow the method.
fn entry_operation(method: &BundleMethod, get_target: Option<&GetEntryTarget>) -> FhirOperation {
    match get_target {
        Some(
            GetEntryTarget::Search { .. }
            | GetEntryTarget::CompartmentSearch { .. }
            | GetEntryTarget::History {
                level: HistoryLevel::Type { .. } | HistoryLevel::System,
                ..
            },
        ) => FhirOperation::Search,
        _ => bundle_method_to_fhir_operation(method),
    }
}

/// The resource type a bundle entry is authorized on, as the authorization
/// middleware judges the direct request: a compartment search's target type
/// (`*` for every member type), the all-resource type `*` for a system
/// history; otherwise the first segment of the URL.
fn entry_scope_type<'a>(resource_type: &'a str, get_target: Option<&'a GetEntryTarget>) -> &'a str {
    match get_target {
        Some(GetEntryTarget::CompartmentSearch { target_type, .. }) => target_type,
        Some(GetEntryTarget::History {
            level: HistoryLevel::System,
            ..
        }) => "*",
        _ => resource_type,
    }
}

/// Returns a processing order for bundle methods per FHIR spec.
/// DELETE (0) -> POST (1) -> PUT/PATCH (2) -> GET (3)
fn method_processing_order(method: &BundleMethod) -> u8 {
    match method {
        BundleMethod::Delete => 0,
        BundleMethod::Post => 1,
        BundleMethod::Put | BundleMethod::Patch => 2,
        BundleMethod::Get => 3,
    }
}

/// Converts a BundleEntryResult to JSON for the response bundle.
fn bundle_entry_result_to_json(
    mut result: BundleEntryResult,
    base_url: &str,
    prefer: &PreferHeader,
) -> Value {
    let full_url = build_full_url(&result, base_url);
    let taken_resource = result.resource.take();
    let result = &result;
    let mut response = serde_json::Map::new();

    let status_code = result.status.to_string();
    let status_str = format!("{} {}", status_code, status_text(&status_code));
    response.insert("status".to_string(), Value::String(status_str));

    if let Some(ref location) = result.location {
        response.insert("location".to_string(), Value::String(location.clone()));
    }

    if let Some(ref etag) = result.etag {
        response.insert("etag".to_string(), Value::String(etag.clone()));
    }

    if let Some(ref last_modified) = result.last_modified {
        response.insert(
            "lastModified".to_string(),
            Value::String(last_modified.clone()),
        );
    }

    // Place outcome in response.outcome (not entry.resource)
    if let Some(ref outcome) = result.outcome {
        response.insert("outcome".to_string(), outcome.clone());
    }

    let mut entry = serde_json::Map::new();

    // Include resource based on Prefer header
    if let Some(resource) = taken_resource {
        match prefer.return_preference() {
            Some("minimal") => {
                // Omit resource body
            }
            Some("OperationOutcome") => {
                // Return an OperationOutcome instead of the resource
                let outcome = serde_json::json!({
                    "resourceType": "OperationOutcome",
                    "issue": [{
                        "severity": "information",
                        "code": "informational",
                        "details": {
                            "text": format!("Operation completed with status {}", result.status)
                        }
                    }]
                });
                entry.insert("resource".to_string(), outcome);
            }
            _ => {
                // Default: return=representation — include the resource
                entry.insert("resource".to_string(), resource);
            }
        }
    }

    // Build fullUrl from location or resource content
    if let Some(full_url) = full_url {
        entry.insert("fullUrl".to_string(), Value::String(full_url));
    }

    entry.insert("response".to_string(), Value::Object(response));

    Value::Object(entry)
}

/// Builds the fullUrl for a response entry.
///
/// Uses the location (stripping the _history suffix) or falls back to
/// extracting resourceType/id from the resource content.
fn build_full_url(result: &BundleEntryResult, base_url: &str) -> Option<String> {
    let public_url = crate::public_url::PublicUrl::parse(base_url)
        .expect("request public base was built from validated configuration");
    // Try to derive from location (e.g., "Patient/123/_history/1" -> base_url/Patient/123)
    if let Some(ref location) = result.location {
        let resource_url = if let Some(idx) = location.find("/_history/") {
            &location[..idx]
        } else {
            location.as_str()
        };
        return Some(public_url.with_segments(resource_url.split('/').filter(|s| !s.is_empty())));
    }

    // Fall back to resource content
    if let Some(ref resource) = result.resource {
        let resource_type = resource.get("resourceType").and_then(|v| v.as_str());
        let id = resource.get("id").and_then(|v| v.as_str());
        if let (Some(rt), Some(id)) = (resource_type, id) {
            return Some(public_url.with_segments([rt, id]));
        }
    }

    None
}

/// Renames the entries a failed transaction names from the position the
/// executor saw them at to the position the client sent them at (#922).
///
/// The executor receives the entries sorted by [`method_processing_order`], so
/// every index it reports is a position in that list; the client can act only
/// on the index in its own Bundle. `client_index` maps the first to the second.
///
/// Deliberately exhaustive, with no `other => other`: a variant that names an
/// entry and was left to fall through reported the wrong one until it was
/// mapped (`PreconditionFailed`, #922), so a new variant has to be classified
/// here on purpose.
fn with_client_entry_indices(
    err: TransactionError,
    client_index: impl Fn(usize) -> usize,
) -> TransactionError {
    match err {
        TransactionError::BundleError { index, message } => TransactionError::BundleError {
            index: client_index(index),
            message,
        },
        TransactionError::PatchEntry {
            index,
            status,
            outcome,
        } => TransactionError::PatchEntry {
            index: client_index(index),
            status,
            outcome,
        },
        TransactionError::PreconditionFailed { index, message } => {
            TransactionError::PreconditionFailed {
                index: client_index(index),
                message,
            }
        }
        TransactionError::UpdateCreateRefused { index, target } => {
            TransactionError::UpdateCreateRefused {
                index: client_index(index),
                target,
            }
        }
        // Names two entries, and both are positions in the executor's list.
        TransactionError::OverlappingIdentity {
            index,
            entry,
            identity,
            other,
            other_entry,
        } => TransactionError::OverlappingIdentity {
            index: client_index(index),
            entry,
            identity,
            other: client_index(other),
            other_entry,
        },
        // These name no entry.
        unindexed @ (TransactionError::Timeout { .. }
        | TransactionError::RolledBack { .. }
        | TransactionError::Transient { .. }
        | TransactionError::CommitOutcomeUnknown { .. }
        | TransactionError::TooLargeForCache { .. }
        | TransactionError::InvalidTransaction
        | TransactionError::NestedNotSupported
        | TransactionError::MultipleMatches { .. }
        | TransactionError::UnsupportedIsolationLevel { .. }
        | TransactionError::AtomicityUnsupported { .. }) => unindexed,
    }
}

/// The text an audit event or an entry outcome carries for a failed
/// transaction: the sanitized `reason` from [`transaction_error_response_parts`]
/// under a prefix that says what is known about the writes.
///
/// "Transaction rolled back" holds for every failure that ends the transaction
/// before its commit is acknowledged as having applied. It does not hold when
/// the commit's outcome is unknown ([`TransactionError::CommitOutcomeUnknown`]):
/// the bundle may have been stored, and an audit trail that says otherwise is
/// worse than none (#1586). Nor does it hold for a Bundle refused before it ran
/// because its payload is over the configured limit
/// ([`TooLargeForCacheCause::PayloadOverLimit`], #2351): no transaction was
/// started, so nothing was rolled back, and the prefix is "Transaction refused".
fn transaction_failure_description(err: &TransactionError, reason: &str) -> String {
    let prefix = match err {
        TransactionError::CommitOutcomeUnknown { .. } => "Transaction failed",
        TransactionError::TooLargeForCache {
            cause: TooLargeForCacheCause::PayloadOverLimit { .. },
            ..
        } => "Transaction refused",
        _ => "Transaction rolled back",
    };
    format!("{prefix}: {reason}")
}

/// Computes the sanitized `(status, issue code, message)` for a failed
/// transaction.
///
/// Status codes and issue codes preserve the FHIR mapping used for the overall
/// transaction response. The rolled-back, transient, unknown-commit-outcome
/// and too-large-for-cache cases are sanitized: their `reason` can embed raw backend/driver/SQL detail,
/// so it is collapsed to a generic message (the raw detail is logged separately
/// by the caller). Validation, conditional-match, timeout, and not-supported
/// errors keep their specific, non-sensitive message.
fn transaction_error_response_parts(err: &TransactionError) -> (StatusCode, &'static str, String) {
    match err {
        TransactionError::PatchEntry {
            index,
            status,
            outcome,
        } => {
            let code = outcome["issue"][0]["code"].as_str().unwrap_or("processing");
            let code = match code {
                "invalid" => "invalid",
                "not-supported" => "not-supported",
                "not-found" => "not-found",
                "conflict" => "conflict",
                _ => "processing",
            };
            (
                StatusCode::from_u16(*status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                code,
                format!(
                    "Transaction PATCH entry {index} failed: {}",
                    extract_outcome_description(Some(outcome))
                        .unwrap_or_else(|| "patch was not applied".to_string())
                ),
            )
        }
        TransactionError::BundleError { index, message } => (
            StatusCode::BAD_REQUEST,
            "processing",
            format!("Transaction failed at entry {}: {}", index, message),
        ),
        // The same 400 `processing` the overlap was reported as while it was a
        // `BundleError`: only the two entry numbers it names have changed
        // (#922).
        TransactionError::OverlappingIdentity {
            index,
            entry,
            identity,
            other,
            other_entry,
        } => (
            StatusCode::BAD_REQUEST,
            "processing",
            format!(
                "Transaction failed at entry {}: {}",
                index,
                TransactionError::identity_overlap_description(
                    entry,
                    identity,
                    *other,
                    other_entry
                )
            ),
        ),
        TransactionError::RolledBack { .. } => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "transient",
            "The transaction could not be completed and was rolled back.".to_string(),
        ),
        // 503, not the 400 it was: the backend aborted the transaction because
        // it lost a race with concurrent writers, and re-ran it until it ran
        // out of attempts. Nothing in the request was wrong and nothing was
        // applied, so an unchanged resubmit is the right response — which is
        // what `transient` and `Retry-After` (added in
        // `transaction_error_to_response`) tell the client. No entry index:
        // the conflict is not any one entry's fault (#1586).
        TransactionError::Transient { attempts, .. } => (
            StatusCode::SERVICE_UNAVAILABLE,
            "transient",
            crate::error::transient_transaction_message(*attempts),
        ),
        // The commit was sent and its outcome could not be learned, so the
        // bundle may have been applied. Neither "rolled back" (it may not have
        // been) nor an invitation to resubmit blindly (that could apply every
        // entry twice) — the client has to look first (#1586).
        TransactionError::CommitOutcomeUnknown { .. } => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "exception",
            "The transaction's commit outcome is unknown: the server could not confirm whether \
             it was applied. Verify the stored resources before retrying, as resubmitting \
             could apply the entries twice."
                .to_string(),
        ),
        // 500, not the 400 it was: the Bundle's uncommitted writes did not fit
        // in the MongoDB WiredTiger cache and the server rolled the transaction
        // back (#1837). Nothing in the request is malformed and nothing was
        // applied. It is not the retryable `transient` 503 and carries no
        // `Retry-After`; `too-costly` says the request was too large to
        // complete. The rolled-back causes name the cache, the knob and the
        // entry count. What the text says about an unchanged resubmit follows
        // the cause (#1993):
        //
        // - `WriteSetTooLarge` (388) keeps "Resubmitting it unchanged will fail
        //   the same way." on purpose. mongod sends 388 only when the
        //   transaction itself holds more than
        //   `transactionTooLargeForCacheThreshold` (0.75) of the cache's dirty
        //   bytes, so the server has judged the Bundle's own write set too large
        //   for the cache, not the load around it, and an unchanged resubmit
        //   brings the same write set to the same cache.
        // - `LoneEviction` (#1895) is a rollback under cache pressure while no
        //   other transaction Bundle of this server was open. The admission gate
        //   that made it run alone bounds only this server's transaction
        //   Bundles: single-resource writes, batch Bundles, other servers on the
        //   same database and other clients still fill the same cache. A
        //   resubmit is unlikely to fit (49 of 50 such replays failed again in
        //   the benchmark) but can, so the text says that rather than promising
        //   a failure.
        // - `PayloadOverLimit` (#2351) is the opt-in refusal before the
        //   admission: the payload of the Bundle's creates and updates is above
        //   the configured limit. Nothing ran, so the text says that no
        //   transaction was started and no entries were applied, and it does not
        //   say "rolled back". It names the payload and the limit, and an
        //   unchanged resubmit is refused the same way while the limit stays.
        //   `$bulk-submit` can be switched off (it then answers 501), so the
        //   text only offers it "if this server enables it".
        //
        // The two rolled-back causes name the same remedies as
        // `PayloadOverLimit` (the split, `$bulk-submit` "if this server enables
        // it", the cache size), and the split says how to keep references
        // working across Bundles: create the resources with PUT and
        // client-assigned ids, because a POST ignores a client's id (#647) and a
        // reference to a resource in another Bundle needs an id known in advance
        // (#2350).
        //
        // The driver detail in `reason` is logged by the caller, never sent.
        TransactionError::TooLargeForCache { entries, cause, .. } => {
            let noun = if *entries == 1 { "entry" } else { "entries" };
            let message = match cause {
                TooLargeForCacheCause::WriteSetTooLarge => format!(
                    "The transaction Bundle is too large for the server's MongoDB WiredTiger \
                     cache: the uncommitted writes of its {entries} {noun} do not fit, so the \
                     transaction was rolled back and no entries were applied. Resubmitting it \
                     unchanged will fail the same way. Split it into smaller transaction \
                     Bundles (create the resources with PUT and client-assigned ids so that \
                     references between the Bundles resolve), load the resources with \
                     $bulk-submit if this server enables it, or ask the server operator to \
                     raise the cache size (--wiredTigerCacheSizeGB)."
                ),
                TooLargeForCacheCause::LoneEviction => format!(
                    "The transaction Bundle did not fit in the server's MongoDB WiredTiger \
                     cache: the cache ran out of room for the uncommitted writes of its \
                     {entries} {noun} while it was the only transaction Bundle this server \
                     was running, so the transaction was rolled back and no entries were \
                     applied. Resubmitting it unchanged is unlikely to succeed, though it may \
                     if the cache is less busy. Split it into smaller transaction Bundles \
                     (create the resources with PUT and client-assigned ids so that references \
                     between the Bundles resolve), load the resources with $bulk-submit if \
                     this server enables it, or ask the server operator to raise the cache \
                     size (--wiredTigerCacheSizeGB)."
                ),
                TooLargeForCacheCause::PayloadOverLimit {
                    payload_bytes,
                    limit_bytes,
                } => format!(
                    "The transaction Bundle of {entries} {noun} was refused before it ran: the \
                     resources it would create or update come to {payload_bytes} bytes once \
                     encoded for storage, over this server's limit of {limit_bytes} bytes for \
                     one transaction Bundle, set to keep a Bundle within the server's MongoDB \
                     WiredTiger cache. No transaction was started and no entries were applied. \
                     Resubmitting it unchanged will be refused the same way. Split it into \
                     smaller transaction Bundles, load the resources with $bulk-submit if this \
                     server enables it, or ask the server operator to raise the cache size \
                     (--wiredTigerCacheSizeGB) and this limit."
                ),
            };
            (StatusCode::INTERNAL_SERVER_ERROR, "too-costly", message)
        }
        // 504, not 500: the backend is healthy and deliberately stopped work
        // that exceeded its time budget. Kept in step with
        // `From<TransactionError> for RestError`, so a transaction timeout
        // reports the same status whether it surfaces through this bundle path
        // or the single-resource one (issue #353).
        TransactionError::Timeout { timeout_ms } => (
            StatusCode::GATEWAY_TIMEOUT,
            "timeout",
            format!("Transaction timed out after {}ms", timeout_ms),
        ),
        TransactionError::MultipleMatches { operation, count } => (
            StatusCode::PRECONDITION_FAILED,
            "multiple-matches",
            format!("Conditional {} matched {} resources", operation, count),
        ),
        // `conflict`, as `RestError::PreconditionFailed` renders an unsatisfied
        // `If-Match` everywhere else.
        TransactionError::PreconditionFailed { index, message } => (
            StatusCode::PRECONDITION_FAILED,
            "conflict",
            format!("Transaction failed at entry {}: {}", index, message),
        ),
        // 405 + `not-supported`, as `PUT [type]/[id]` answers the same refusal
        // outside a Bundle (#3611).
        TransactionError::UpdateCreateRefused { index, target } => (
            StatusCode::METHOD_NOT_ALLOWED,
            "not-supported",
            format!(
                "Transaction failed at entry {}: {}",
                index,
                helios_persistence::core::update_create_refused_diagnostics(target)
            ),
        ),
        TransactionError::InvalidTransaction => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "exception",
            "Transaction is no longer valid".to_string(),
        ),
        TransactionError::NestedNotSupported => (
            StatusCode::NOT_IMPLEMENTED,
            "not-supported",
            "Nested transactions are not supported".to_string(),
        ),
        TransactionError::UnsupportedIsolationLevel { level } => (
            StatusCode::NOT_IMPLEMENTED,
            "not-supported",
            format!("Isolation level '{}' is not supported", level),
        ),
        // 501 + `not-supported`, matching the two sibling capability gaps
        // above. This is a property of the configured storage backend, not of
        // the request: the same bundle succeeds against a PostgreSQL or MongoDB
        // deployment. The message names `batch` because that is the actionable
        // alternative — it carries no atomicity requirement and every backend
        // supports it (#489).
        //
        // Raised before any entry is written, so a client that retries finds
        // the server in exactly the state it left it.
        TransactionError::AtomicityUnsupported { backend_name } => (
            StatusCode::NOT_IMPLEMENTED,
            "not-supported",
            format!(
                "The configured storage backend ('{}') cannot guarantee the all-or-nothing \
                 semantics a transaction Bundle requires, so no entries were applied. Submit \
                 the entries as a batch Bundle if partial success is acceptable, or use a \
                 backend with transaction support. This server's CapabilityStatement lists \
                 the interactions it supports.",
                backend_name
            ),
        ),
    }
}

/// Converts a TransactionError to an HTTP response with OperationOutcome.
///
/// The twin of [`RestError::client_outcome`] for the one error type that is not
/// a [`RestError`]: it builds the outcome through the same
/// `create_operation_outcome` every other error in this crate uses, rather than
/// carrying its own `json!` literal.
fn transaction_error_to_response(err: TransactionError) -> RestResult<Response> {
    if let TransactionError::PatchEntry {
        status, outcome, ..
    } = &err
    {
        let status = StatusCode::from_u16(*status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return Ok((status, Json(outcome.clone())).into_response());
    }
    let (status_code, issue_code, message) = transaction_error_response_parts(&err);
    let outcome = create_operation_outcome("error", issue_code, &message);
    // This builds the response directly rather than through
    // `RestError::into_response`, so the 503's `Retry-After` is set here, with
    // the same delta-seconds every other 503 carries (#286, #1586).
    if matches!(err, TransactionError::Transient { .. }) {
        return Ok((
            status_code,
            [(
                axum::http::header::RETRY_AFTER,
                axum::http::HeaderValue::from_static(
                    crate::error::SERVICE_UNAVAILABLE_RETRY_AFTER_SECS,
                ),
            )],
            Json(outcome),
        )
            .into_response());
    }
    Ok((status_code, Json(outcome)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    /// #2380: every GET entry shape is sorted once, before dispatch. A
    /// `_history` URL of none of the history shapes is an error, not a read of
    /// its first two segments.
    #[test]
    fn classify_get_entry_url_sorts_every_get_shape() {
        fn pairs(raw: &[(&str, &str)]) -> Vec<(String, String)> {
            raw.iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect()
        }
        fn instance(resource_type: &str, id: &str) -> HistoryLevel {
            HistoryLevel::Instance {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }
        }
        let read = |resource_type: &str, id: &str| GetEntryTarget::Read {
            resource_type: resource_type.to_string(),
            id: id.to_string(),
        };
        let search = |resource_type: &str, raw: &[(&str, &str)]| GetEntryTarget::Search {
            resource_type: resource_type.to_string(),
            pairs: pairs(raw),
        };
        let vread = |version_id: &str| GetEntryTarget::Vread {
            resource_type: "Patient".to_string(),
            id: "p1".to_string(),
            version_id: version_id.to_string(),
        };
        let history = |level: HistoryLevel, raw: &[(&str, &str)]| GetEntryTarget::History {
            level,
            pairs: pairs(raw),
        };

        let cases = [
            // Searches.
            ("Patient", search("Patient", &[])),
            ("/Patient", search("Patient", &[])),
            ("Patient?name=x", search("Patient", &[("name", "x")])),
            // Reads: exactly [type]/[id].
            ("Patient/p1", read("Patient", "p1")),
            ("/Patient/p1", read("Patient", "p1")),
            ("Patient/p1?_format=json", read("Patient", "p1")),
            // Vreads.
            ("Patient/p1/_history/2", vread("2")),
            ("/Patient/p1/_history/2?_format=json", vread("2")),
            // Instance history.
            (
                "Patient/p1/_history",
                history(instance("Patient", "p1"), &[]),
            ),
            (
                "Patient/p1/_history/",
                history(instance("Patient", "p1"), &[]),
            ),
            (
                "Patient/p1/_history?_count=2&_since=x",
                history(
                    instance("Patient", "p1"),
                    &[("_count", "2"), ("_since", "x")],
                ),
            ),
            // Type history.
            (
                "Patient/_history",
                history(
                    HistoryLevel::Type {
                        resource_type: "Patient".to_string(),
                    },
                    &[],
                ),
            ),
            // System history.
            ("_history", history(HistoryLevel::System, &[])),
            (
                "/_history?_count=1",
                history(HistoryLevel::System, &[("_count", "1")]),
            ),
        ];
        for (url, expected) in cases {
            assert_eq!(classify_get_entry_url(url), Ok(expected), "url: {url:?}");
        }

        for url in [
            "Patient/p1/_history/2/extra",
            // Judged on the first two segments, executed on the last two:
            // a deeper path is no read.
            "Patient/p1/foo",
            "Patient/any/Observation/obs-1",
            "Patient/Observation/obs-1",
            "http://localhost:8080/Patient/p1",
            "_history/x",
            "Patient/_history/x",
            "_history/_history",
            "Patient/p1/_history/_history",
            "Patient/p1/x/_history",
            "",
        ] {
            assert!(
                classify_get_entry_url(url).is_err(),
                "url {url:?} must be refused"
            );
        }
        assert_eq!(
            classify_get_entry_url(""),
            Err("Entry request.url is empty".to_string())
        );
    }

    /// #2980: a GET entry is authorized for the permission and type the
    /// authorization middleware judges its direct request on. Type and system
    /// history are a search, system history on the all-resource type `*`.
    #[test]
    fn get_entries_are_authorized_like_their_direct_requests() {
        let cases = [
            ("Patient?name=x", FhirOperation::Search, "Patient"),
            ("Patient/p1", FhirOperation::Read, "Patient"),
            ("Patient/p1/_history/2", FhirOperation::Read, "Patient"),
            ("Patient/p1/_history", FhirOperation::Read, "Patient"),
            ("Patient/_history", FhirOperation::Search, "Patient"),
            ("_history", FhirOperation::Search, "*"),
            ("/_history?_count=1", FhirOperation::Search, "*"),
        ];
        for (url, operation, scope_type) in cases {
            let target = classify_get_entry_url(url).unwrap();
            let (resource_type, _) = parse_request_url(url).unwrap();
            assert_eq!(
                entry_operation(&BundleMethod::Get, Some(&target)),
                operation,
                "{url}"
            );
            assert_eq!(
                entry_scope_type(&resource_type, Some(&target)),
                scope_type,
                "{url}"
            );
        }
    }

    /// #478: the searchset entry result embeds the bundle at 200 with no
    /// location/etag baggage.
    #[test]
    fn searchset_result_embeds_the_bundle() {
        let result = searchset_result(serde_json::json!({
            "resourceType": "Bundle", "type": "searchset"
        }));
        assert_eq!(result.status, 200);
        assert!(result.location.is_none());
        assert_eq!(result.resource.unwrap()["type"], "searchset");
    }

    use async_trait::async_trait;
    use helios_audit::AuditSink;
    use helios_fhir::FhirVersion;
    use helios_fhir::r4::{AuditEvent, AuditEventEntityDetailValue};
    use helios_persistence::core::{
        HistoryPage, HistoryParams, InstanceHistoryProvider, TypeHistoryProvider, VersionedStorage,
    };
    use helios_persistence::error::StorageResult;
    use helios_persistence::tenant::TenantContext;
    use helios_persistence::types::StoredResource;
    use tokio::sync::Mutex;

    struct MockStorage;

    #[async_trait]
    impl ResourceStorage for MockStorage {
        fn backend_name(&self) -> &'static str {
            "mock"
        }

        async fn create(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _resource: Value,
            _fhir_version: FhirVersion,
        ) -> StorageResult<StoredResource> {
            unimplemented!()
        }

        async fn create_or_update(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _id: &str,
            _resource: Value,
            _fhir_version: FhirVersion,
        ) -> StorageResult<(StoredResource, bool)> {
            unimplemented!()
        }

        async fn read(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _id: &str,
        ) -> StorageResult<Option<StoredResource>> {
            unimplemented!()
        }

        async fn update(
            &self,
            _tenant: &TenantContext,
            _current: &StoredResource,
            _resource: Value,
        ) -> StorageResult<StoredResource> {
            unimplemented!()
        }

        async fn delete(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _id: &str,
        ) -> StorageResult<()> {
            unimplemented!()
        }

        async fn count(
            &self,
            _tenant: &TenantContext,
            _resource_type: Option<&str>,
        ) -> StorageResult<u64> {
            unimplemented!()
        }
    }

    struct CollectorSink {
        events: Mutex<Vec<AuditEvent>>,
    }

    #[async_trait]
    impl AuditSink for CollectorSink {
        async fn record(&self, event: AuditEvent) {
            self.events.lock().await.push(event);
        }

        async fn flush(&self) {}

        fn name(&self) -> &str {
            "collector"
        }
    }

    fn detail_map(event: &AuditEvent) -> HashMap<String, String> {
        let mut details = HashMap::new();
        for entity in event.entity.as_ref().into_iter().flatten() {
            for detail in entity.detail.as_ref().into_iter().flatten() {
                let Some(key) = detail.r#type.value.clone() else {
                    continue;
                };
                let value = match &detail.value {
                    Some(AuditEventEntityDetailValue::String(s)) => {
                        s.value.clone().unwrap_or_default()
                    }
                    _ => String::new(),
                };
                details.insert(key, value);
            }
        }
        details
    }

    /// The first issue of an entry result's outcome.
    fn entry_issue(result: &BundleEntryResult) -> &Value {
        &result
            .outcome
            .as_ref()
            .expect("a failed entry carries an outcome")["issue"][0]
    }

    #[test]
    fn entry_storage_failure_sanitizes_backend_detail() {
        // A backend/internal storage error whose Display embeds sensitive DB
        // detail (table/column names, SQL fragments) must be collapsed to the
        // generic client message with a 5xx status.
        use helios_persistence::error::BackendError;

        let raw_detail = "query execution failed: table \"resources\" column x does not exist";
        let err = StorageError::Backend(BackendError::QueryError {
            message: raw_detail.to_string(),
        });

        let result = entry_storage_failure(err);
        assert_eq!(result.status, 500);

        let issue = entry_issue(&result);
        // Threading the code strengthens this guarantee rather than diluting
        // it: the code now comes from the same sanitized `client_response`
        // triple as the message, so it cannot classify the error more
        // specifically than the message is permitted to describe it (#504).
        assert_eq!(issue["code"], "exception");

        let message = issue["details"]["text"].as_str().unwrap();
        assert!(
            !message.contains("resources"),
            "entry outcome leaked raw backend detail: {message}"
        );
        assert!(
            !message.contains("column x"),
            "entry outcome leaked raw backend detail: {message}"
        );
        assert_eq!(
            message,
            "An internal error occurred while processing the request."
        );
    }

    #[test]
    fn entry_storage_failure_preserves_not_found() {
        // Safe error classes keep their specific message and correct status.
        use helios_persistence::error::ResourceError;

        let err = StorageError::Resource(ResourceError::NotFound {
            resource_type: "Patient".to_string(),
            id: "123".to_string(),
        });

        let result = entry_storage_failure(err);
        assert_eq!(result.status, 404);

        let issue = entry_issue(&result);
        assert_eq!(issue["code"], "not-found");
        let message = issue["details"]["text"].as_str().unwrap();
        assert!(message.contains("Patient/123"), "message was: {message}");
    }

    #[test]
    fn test_transaction_rollback_reason_is_sanitized() {
        // The rolled-back reason from the persistence layer can carry backend
        // detail; it must not appear in the transaction response/audit text.
        let raw_detail = "connection failed to postgres: password authentication failed";
        let err = TransactionError::RolledBack {
            reason: raw_detail.to_string(),
        };
        let (status, _code, message) = transaction_error_response_parts(&err);
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            !message.contains("password"),
            "rollback text leaked raw backend detail: {message}"
        );
        assert!(
            !message.contains("postgres"),
            "leaked backend name: {message}"
        );
    }

    #[test]
    fn test_transaction_error_response_parts_maps_every_variant() {
        // Exhaustively map each variant to its (status, code) so a future variant
        // or a re-mapped status is caught. Complements
        // `test_transaction_rollback_reason_is_sanitized`, which covers RolledBack.
        let cases: Vec<(TransactionError, StatusCode, &str)> = vec![
            (
                TransactionError::BundleError {
                    index: 2,
                    message: "boom".to_string(),
                },
                StatusCode::BAD_REQUEST,
                "processing",
            ),
            // 504 since #353 — a backend that stopped over-budget work is not
            // reporting a server defect.
            (
                TransactionError::Timeout { timeout_ms: 1500 },
                StatusCode::GATEWAY_TIMEOUT,
                "timeout",
            ),
            (
                TransactionError::MultipleMatches {
                    operation: "update".to_string(),
                    count: 3,
                },
                StatusCode::PRECONDITION_FAILED,
                "multiple-matches",
            ),
            (
                TransactionError::InvalidTransaction,
                StatusCode::INTERNAL_SERVER_ERROR,
                "exception",
            ),
            (
                TransactionError::NestedNotSupported,
                StatusCode::NOT_IMPLEMENTED,
                "not-supported",
            ),
            (
                TransactionError::UnsupportedIsolationLevel {
                    level: "serializable".to_string(),
                },
                StatusCode::NOT_IMPLEMENTED,
                "not-supported",
            ),
            (
                TransactionError::TooLargeForCache {
                    cause: TooLargeForCacheCause::WriteSetTooLarge,
                    entries: 7412,
                    reason: "x".into(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
                "too-costly",
            ),
            (
                TransactionError::TooLargeForCache {
                    cause: TooLargeForCacheCause::LoneEviction,
                    entries: 1502,
                    reason: "x".into(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
                "too-costly",
            ),
            (
                TransactionError::TooLargeForCache {
                    cause: TooLargeForCacheCause::PayloadOverLimit {
                        payload_bytes: 61_234_567,
                        limit_bytes: 50_000_000,
                    },
                    entries: 22,
                    reason: "x".into(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
                "too-costly",
            ),
        ];

        for (err, want_status, want_code) in cases {
            let (status, code, message) = transaction_error_response_parts(&err);
            assert_eq!(status, want_status, "status for {err:?}");
            assert_eq!(code, want_code, "code for {err:?}");
            assert!(!message.is_empty(), "message for {err:?} must be non-empty");
        }

        // Detail-bearing variants surface their specifics in the message text.
        let (_, _, msg) =
            transaction_error_response_parts(&TransactionError::Timeout { timeout_ms: 1500 });
        assert!(msg.contains("1500"), "timeout message: {msg}");
        let (_, _, msg) =
            transaction_error_response_parts(&TransactionError::UnsupportedIsolationLevel {
                level: "serializable".to_string(),
            });
        assert!(msg.contains("serializable"), "isolation message: {msg}");
    }

    /// The executor's entry positions become the client's Bundle indices for
    /// every variant that names an entry, and both of an overlap's (#922).
    /// `PreconditionFailed` was the variant that fell through unmapped.
    #[test]
    fn with_client_entry_indices_renames_every_entry_a_failure_names() {
        // The executor saw the client's entries 2, 0 and 1 as its 0, 1 and 2.
        let client_index = |index: usize| [2, 0, 1][index];

        let renamed = with_client_entry_indices(
            TransactionError::BundleError {
                index: 0,
                message: "boom".to_string(),
            },
            client_index,
        );
        assert!(
            matches!(&renamed, TransactionError::BundleError { index: 2, message } if message == "boom"),
            "{renamed:?}"
        );

        let renamed = with_client_entry_indices(
            TransactionError::PatchEntry {
                index: 1,
                status: 422,
                outcome: serde_json::json!({"resourceType": "OperationOutcome"}),
            },
            client_index,
        );
        assert!(
            matches!(
                &renamed,
                TransactionError::PatchEntry {
                    index: 0,
                    status: 422,
                    ..
                }
            ),
            "{renamed:?}"
        );

        let renamed = with_client_entry_indices(
            TransactionError::PreconditionFailed {
                index: 0,
                message: "stale".to_string(),
            },
            client_index,
        );
        assert!(
            matches!(&renamed, TransactionError::PreconditionFailed { index: 2, message } if message == "stale"),
            "{renamed:?}"
        );
        let (status, code, text) = transaction_error_response_parts(&renamed);
        assert_eq!(status, StatusCode::PRECONDITION_FAILED);
        assert_eq!(code, "conflict");
        assert_eq!(text, "Transaction failed at entry 2: stale");

        let renamed = with_client_entry_indices(
            TransactionError::OverlappingIdentity {
                index: 1,
                entry: "PUT Patient?identifier=x".to_string(),
                identity: "Patient/p1".to_string(),
                other: 0,
                other_entry: "DELETE Patient/p1".to_string(),
            },
            client_index,
        );
        let (status, code, text) = transaction_error_response_parts(&renamed);
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(code, "processing");
        assert!(
            text.starts_with("Transaction failed at entry 0: PUT Patient?identifier=x resolves to Patient/p1, which entry 2 (DELETE Patient/p1) also addresses;"),
            "{text}"
        );

        // An index the sort did not produce is left as it was.
        let renamed = with_client_entry_indices(
            TransactionError::BundleError {
                index: 7,
                message: "m".to_string(),
            },
            |index| [2, 0, 1].get(index).copied().unwrap_or(index),
        );
        assert!(
            matches!(renamed, TransactionError::BundleError { index: 7, .. }),
            "{renamed:?}"
        );

        // A failure that names no entry is returned as it came.
        let renamed = with_client_entry_indices(
            TransactionError::MultipleMatches {
                operation: "delete".to_string(),
                count: 2,
            },
            client_index,
        );
        assert!(
            matches!(renamed, TransactionError::MultipleMatches { count: 2, .. }),
            "{renamed:?}"
        );
    }

    /// A failed entry carries the issue code the single-resource endpoint
    /// would return for the identical `RestError`.
    ///
    /// This is #504's whole claim in one table. Every row is a `RestError` the
    /// batch arm now constructs, and the pair asserted is the one
    /// [`RestError::client_outcome`] produces — the same function
    /// `impl IntoResponse for RestError` uses to build an HTTP body.
    #[test]
    fn entry_failure_renders_the_single_resource_mapping() {
        let cases: Vec<(RestError, u16, &str)> = vec![
            (
                RestError::MissingElement {
                    message: "m".to_string(),
                },
                400,
                "required",
            ),
            (
                RestError::InvalidElementValue {
                    message: "m".to_string(),
                },
                400,
                "value",
            ),
            (
                RestError::BadRequest {
                    message: "m".to_string(),
                },
                400,
                "invalid",
            ),
            (
                RestError::NotSupported {
                    feature: "m".to_string(),
                },
                400,
                "not-supported",
            ),
            (
                RestError::Forbidden {
                    message: "m".to_string(),
                },
                403,
                "forbidden",
            ),
            (
                RestError::NotFound {
                    resource_type: "Patient".to_string(),
                    id: "ghost".to_string(),
                },
                404,
                "not-found",
            ),
            (
                RestError::MethodNotAllowed {
                    method: "HEAD".to_string(),
                    resource_type: "a Bundle entry".to_string(),
                },
                405,
                "not-supported",
            ),
            (
                RestError::Gone {
                    resource_type: "Patient".to_string(),
                    id: "p1".to_string(),
                },
                410,
                "deleted",
            ),
            (
                RestError::PreconditionFailed {
                    message: "m".to_string(),
                },
                412,
                "conflict",
            ),
            (
                RestError::NotImplemented {
                    feature: "m".to_string(),
                },
                501,
                "not-supported",
            ),
            (
                RestError::ServiceUnavailable {
                    message: "m".to_string(),
                },
                503,
                "transient",
            ),
            (
                RestError::InternalError {
                    message: "m".to_string(),
                },
                500,
                "exception",
            ),
        ];

        for (err, status, code) in cases {
            let label = format!("{err:?}");
            let result = entry_failure(err);
            assert_eq!(result.status, status, "{label}");
            assert!(result.resource.is_none(), "{label}");

            let issue = entry_issue(&result);
            assert_eq!(issue["code"], code, "{label}");
            assert_eq!(issue["severity"], "error", "{label}");
            assert!(
                issue["details"]["text"].is_string(),
                "{label} carried no details.text"
            );
        }
    }

    /// A failed `ifMatch` must still produce an audit description.
    ///
    /// The 412 gate is the one entry outcome #504 leaves alone, and it writes
    /// its text to `diagnostics` rather than `details.text` — so before the
    /// fallback below, `outcomeDesc` was absent for exactly that case.
    #[test]
    fn extract_outcome_description_reads_the_gates_diagnostics() {
        let gate = helios_persistence::core::preconditions::precondition_failed_entry("stale tag");
        assert_eq!(
            extract_outcome_description(gate.outcome.as_ref()),
            Some("stale tag".to_string()),
            "the 412 gate writes to `diagnostics`"
        );

        // `details.text` still wins, and still works on its own.
        let both = serde_json::json!({
            "issue": [{ "details": { "text": "text wins" }, "diagnostics": "ignored" }]
        });
        assert_eq!(
            extract_outcome_description(Some(&both)),
            Some("text wins".to_string())
        );
        assert_eq!(extract_outcome_description(None), None);
    }

    #[test]
    fn test_status_text_covers_known_and_unknown_codes() {
        // The batch response builder renders a reason phrase per entry status; the
        // full table is only exercised when entries produce these codes.
        let known = [
            ("200", "OK"),
            ("201", "Created"),
            ("204", "No Content"),
            ("400", "Bad Request"),
            ("401", "Unauthorized"),
            ("403", "Forbidden"),
            ("404", "Not Found"),
            ("405", "Method Not Allowed"),
            ("406", "Not Acceptable"),
            ("409", "Conflict"),
            ("410", "Gone"),
            ("412", "Precondition Failed"),
            // Reachable, and unmapped until #504. `BackendError::PoolExhausted`
            // / `Unavailable` / `ConnectionFailed` reach an entry as 503 and
            // `Timeout` as 504, so an entry hitting an exhausted pool rendered
            // `"503 Unknown"` beside a correct `transient` code.
            ("413", "Payload Too Large"),
            ("415", "Unsupported Media Type"),
            ("422", "Unprocessable Entity"),
            ("429", "Too Many Requests"),
            ("500", "Internal Server Error"),
            ("501", "Not Implemented"),
            ("503", "Service Unavailable"),
            ("504", "Gateway Timeout"),
        ];
        for (code, phrase) in known {
            assert_eq!(status_text(code), phrase, "reason phrase for {code}");
        }
        // Any unmapped code falls through to the catch-all.
        assert_eq!(status_text("418"), "Unknown");
        // Every status a batch entry can now carry has a phrase.
        for (code, _) in known {
            assert_ne!(status_text(code), "Unknown", "unmapped entry status {code}");
        }
        assert_eq!(status_text(""), "Unknown");
    }

    #[tokio::test]
    async fn test_emit_batch_entry_audit_records_per_entry() {
        let sink = Arc::new(CollectorSink {
            events: Mutex::new(Vec::new()),
        });
        let state = AppState::with_auth_and_audit(
            Arc::new(MockStorage),
            crate::config::ServerConfig::default(),
            helios_auth::AuthConfig::default(),
            None,
            Some(Arc::clone(&sink) as Arc<dyn AuditSink>),
            "Device/hfs",
        );

        let entry_1 = serde_json::json!({
            "request": { "method": "GET", "url": "Patient/123" }
        });
        let entry_2 = serde_json::json!({
            "request": { "method": "POST", "url": "Observation" },
            "resource": {
                "resourceType": "Observation",
                "id": "obs-1",
                "subject": { "reference": "Patient/123" }
            }
        });

        let result_1 = BundleEntryResult {
            status: 200,
            location: None,
            etag: None,
            last_modified: None,
            resource: Some(serde_json::json!({
                "resourceType": "Patient",
                "id": "123"
            })),
            outcome: None,
            effect: BundleEntryEffect::Read,
        };
        let result_2 = BundleEntryResult {
            status: 201,
            location: None,
            etag: None,
            last_modified: None,
            resource: Some(serde_json::json!({
                "resourceType": "Observation",
                "id": "obs-1",
                "subject": { "reference": "Patient/123" }
            })),
            outcome: None,
            effect: BundleEntryEffect::Created,
        };
        let correlation = AuditCorrelation::new("batch");
        let correlation_0 = EntryAuditCorrelation::from_bundle(&correlation, 0);
        let correlation_1 = EntryAuditCorrelation::from_bundle(&correlation, 1);

        emit_batch_entry_audit(
            &state,
            "default",
            &entry_1,
            &result_1,
            None,
            None,
            None,
            Some(&correlation_0),
        );
        emit_batch_entry_audit(
            &state,
            "default",
            &entry_2,
            &result_2,
            None,
            None,
            None,
            Some(&correlation_1),
        );

        for _ in 0..20 {
            if sink.events.lock().await.len() == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let events = sink.events.lock().await;
        assert_eq!(events.len(), 2);

        let event_details: Vec<HashMap<String, String>> = events.iter().map(detail_map).collect();

        let bundle_ids: HashSet<String> = event_details
            .iter()
            .filter_map(|d| d.get("bundle-id").cloned())
            .collect();
        assert_eq!(bundle_ids.len(), 1);

        assert!(event_details.iter().all(|d| {
            d.get("bundle-type")
                .is_some_and(|bundle_type| bundle_type == "batch")
        }));

        let entry_indexes: HashSet<String> = event_details
            .iter()
            .filter_map(|d| d.get("entry-index").cloned())
            .collect();
        assert_eq!(
            entry_indexes,
            HashSet::from_iter(["0".to_string(), "1".to_string()])
        );
    }

    /// The references of the entities of `event` with the given
    /// `AuditEventEntityType` code (`"1"` is the patient, `"2"` the resource).
    fn entity_references(event: &AuditEvent, entity_type: &str) -> Vec<String> {
        event
            .entity
            .iter()
            .flatten()
            .filter(|entity| {
                entity
                    .r#type
                    .as_ref()
                    .and_then(|coding| coding.code.as_ref())
                    .and_then(|code| code.value.as_deref())
                    == Some(entity_type)
            })
            .filter_map(|entity| {
                entity
                    .what
                    .as_ref()
                    .and_then(|what| what.reference.as_ref())
                    .and_then(|reference| reference.value.clone())
            })
            .collect()
    }

    /// #2380: a vread or history entry is audited as the direct request is. The
    /// audit middleware records those as a query (`E`) through
    /// `balp::detect_interaction`, names `Type/id` for a vread and an instance
    /// history, the type alone for a type history (nothing) and nothing for a
    /// system history. The `history` Bundle the entry answers with must not be
    /// taken for the entity: it was audited as `Bundle/p1` and `Bundle/_history`.
    #[tokio::test]
    async fn history_and_vread_entries_are_audited_like_the_direct_requests() {
        let sink = Arc::new(CollectorSink {
            events: Mutex::new(Vec::new()),
        });
        let state = AppState::with_auth_and_audit(
            Arc::new(MockStorage),
            crate::config::ServerConfig::default(),
            helios_auth::AuthConfig::default(),
            None,
            Some(Arc::clone(&sink) as Arc<dyn AuditSink>),
            "Device/hfs",
        );

        let history = serde_json::json!({"resourceType": "Bundle", "type": "history", "total": 0});
        let patient = serde_json::json!({"resourceType": "Patient", "id": "p1"});
        // (url, the resource the entry answered with, expected action code,
        // expected resource entity references)
        let cases = [
            ("Patient/p1/_history", &history, "E", vec!["Patient/p1"]),
            ("Patient/_history", &history, "E", vec![]),
            ("_history", &history, "E", vec![]),
            ("Patient/p1/_history/2", &patient, "E", vec!["Patient/p1"]),
            ("Patient/p1", &patient, "R", vec!["Patient/p1"]),
        ];

        let correlation = AuditCorrelation::new("batch");
        for (index, (url, resource, _, _)) in cases.iter().enumerate() {
            let entry = serde_json::json!({"request": {"method": "GET", "url": url}});
            let result = BundleEntryResult {
                status: 200,
                location: None,
                etag: None,
                last_modified: None,
                resource: Some((*resource).clone()),
                outcome: None,
                effect: BundleEntryEffect::Read,
            };
            emit_batch_entry_audit(
                &state,
                "default",
                &entry,
                &result,
                None,
                None,
                None,
                Some(&EntryAuditCorrelation::from_bundle(&correlation, index)),
            );
        }

        for _ in 0..50 {
            if sink.events.lock().await.len() == cases.len() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let events = sink.events.lock().await;
        assert_eq!(events.len(), cases.len());
        // The events are recorded from detached tasks, so match them to their
        // entries by the `entry-index` detail rather than by position.
        for (index, (url, _, action, resources)) in cases.iter().enumerate() {
            let event = events
                .iter()
                .find(|event| {
                    detail_map(event).get("entry-index").map(String::as_str)
                        == Some(index.to_string().as_str())
                })
                .unwrap_or_else(|| panic!("no audit event for entry {index} ({url})"));
            assert_eq!(
                event.action.as_ref().and_then(|a| a.value.as_deref()),
                Some(*action),
                "{url}: audit action"
            );
            assert_eq!(
                entity_references(event, "2"),
                *resources,
                "{url}: resource entity"
            );
            if *url == "Patient/p1/_history" {
                assert_eq!(
                    entity_references(event, "1"),
                    ["Patient/p1"],
                    "{url}: patient entity"
                );
            }
        }
    }

    /// A compartment-search entry is audited as the direct request is: a query
    /// (`E`) with no resource entity. It was audited as a read of
    /// `Bundle/[compartment-id]`, taking the compartment id from the URL and
    /// the type from the `searchset` Bundle the entry answers with.
    #[tokio::test]
    async fn compartment_search_entries_are_audited_as_queries_without_an_entity() {
        let sink = Arc::new(CollectorSink {
            events: Mutex::new(Vec::new()),
        });
        let state = AppState::with_auth_and_audit(
            Arc::new(MockStorage),
            crate::config::ServerConfig::default(),
            helios_auth::AuthConfig::default(),
            None,
            Some(Arc::clone(&sink) as Arc<dyn AuditSink>),
            "Device/hfs",
        );

        let searchset = serde_json::json!({
            "resourceType": "Bundle",
            "type": "searchset",
            "total": 1,
            "entry": [{"resource": {
                "resourceType": "Observation",
                "id": "o1",
                "subject": {"reference": "Patient/p1"}
            }}]
        });
        // (url, expected patient entity references)
        let cases: [(&str, Vec<&str>); 4] = [
            ("Patient/p1/Observation", vec!["Patient/p1"]),
            ("Patient/p1/Observation?code=1234-5", vec!["Patient/p1"]),
            ("Patient/p1/*", vec!["Patient/p1"]),
            ("Encounter/e1/Observation", vec![]),
        ];

        let correlation = AuditCorrelation::new("batch");
        for (index, (url, _)) in cases.iter().enumerate() {
            let entry = serde_json::json!({"request": {"method": "GET", "url": url}});
            let result = BundleEntryResult {
                status: 200,
                location: None,
                etag: None,
                last_modified: None,
                resource: Some(searchset.clone()),
                outcome: None,
                effect: BundleEntryEffect::Read,
            };
            emit_batch_entry_audit(
                &state,
                "default",
                &entry,
                &result,
                None,
                None,
                None,
                Some(&EntryAuditCorrelation::from_bundle(&correlation, index)),
            );
        }

        for _ in 0..50 {
            if sink.events.lock().await.len() == cases.len() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let events = sink.events.lock().await;
        assert_eq!(events.len(), cases.len());
        for (index, (url, patients)) in cases.iter().enumerate() {
            let event = events
                .iter()
                .find(|event| {
                    detail_map(event).get("entry-index").map(String::as_str)
                        == Some(index.to_string().as_str())
                })
                .unwrap_or_else(|| panic!("no audit event for entry {index} ({url})"));
            assert_eq!(
                event.action.as_ref().and_then(|a| a.value.as_deref()),
                Some("E"),
                "{url}: audit action"
            );
            let subtypes: Vec<&str> = event
                .subtype
                .iter()
                .flatten()
                .filter_map(|coding| coding.code.as_ref().and_then(|c| c.value.as_deref()))
                .collect();
            assert_eq!(subtypes, ["search"], "{url}: subtype");
            assert_eq!(
                entity_references(event, "2"),
                Vec::<String>::new(),
                "{url}: resource entity"
            );
            assert_eq!(
                entity_references(event, "1"),
                *patients,
                "{url}: patient entity"
            );
        }
    }

    /// #1586: the audit text must not say "rolled back" when the commit's
    /// outcome is unknown — the bundle may have been applied. Nor when a Bundle
    /// was refused before it ran for its payload (#2351): no transaction was
    /// started. Every other failure of the transaction keeps "Transaction rolled
    /// back:".
    #[test]
    fn transaction_failure_description_follows_the_error_variant() {
        let description = |err: &TransactionError| {
            let (_, _, reason) = transaction_error_response_parts(err);
            transaction_failure_description(err, &reason)
        };

        let unknown = description(&TransactionError::CommitOutcomeUnknown {
            reason: "raw".to_string(),
        });
        assert!(unknown.starts_with("Transaction failed: "), "{unknown}");
        assert!(
            !unknown.to_lowercase().contains("rolled back"),
            "the commit may have applied: {unknown}"
        );

        let refused = description(&TransactionError::TooLargeForCache {
            cause: TooLargeForCacheCause::PayloadOverLimit {
                payload_bytes: 61_234_567,
                limit_bytes: 50_000_000,
            },
            entries: 22,
            reason: "raw".to_string(),
        });
        assert!(refused.starts_with("Transaction refused: "), "{refused}");
        assert!(
            !refused.to_lowercase().contains("rolled back"),
            "nothing ran, so nothing was rolled back: {refused}"
        );

        for err in [
            TransactionError::RolledBack {
                reason: "raw".to_string(),
            },
            TransactionError::Transient {
                attempts: 3,
                reason: "raw".to_string(),
            },
            TransactionError::BundleError {
                index: 1,
                message: "boom".to_string(),
            },
        ] {
            let text = description(&err);
            assert!(
                text.starts_with("Transaction rolled back: "),
                "{err:?} -> {text}"
            );
        }
    }

    /// The prefix reaches the audit event itself, not just the helper: the
    /// event a transaction entry gets when the commit's outcome is unknown.
    #[tokio::test]
    async fn an_unknown_commit_outcome_is_audited_as_failed_not_rolled_back() {
        let sink = Arc::new(CollectorSink {
            events: Mutex::new(Vec::new()),
        });
        let state = AppState::with_auth_and_audit(
            Arc::new(MockStorage),
            crate::config::ServerConfig::default(),
            helios_auth::AuthConfig::default(),
            None,
            Some(Arc::clone(&sink) as Arc<dyn AuditSink>),
            "Device/hfs",
        );
        let entry = BundleEntry {
            method: BundleMethod::Post,
            url: "Patient".to_string(),
            resource: Some(serde_json::json!({"resourceType": "Patient"})),
            if_match: None,
            if_none_match: None,
            if_none_exist: None,
            criteria: None,
            full_url: None,
            update_only: false,
        };
        let err = TransactionError::CommitOutcomeUnknown {
            reason: "raw driver detail".to_string(),
        };
        let (status, code, reason) = transaction_error_response_parts(&err);
        let description = transaction_failure_description(&err, &reason);
        let result = BundleEntryResult::error(
            status.as_u16(),
            create_operation_outcome("error", code, &description),
        );

        emit_transaction_entry_audit(
            &state,
            "default",
            &entry,
            &result,
            None,
            Some(&description),
            None,
        );

        for _ in 0..20 {
            if !sink.events.lock().await.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let events = sink.events.lock().await;
        assert_eq!(events.len(), 1);
        let desc = events[0]
            .outcome_desc
            .as_ref()
            .and_then(|s| s.value.as_deref())
            .expect("the audit event carries an outcome description");
        assert!(desc.starts_with("Transaction failed: "), "{desc}");
        assert!(!desc.to_lowercase().contains("rolled back"), "{desc}");
        assert!(!desc.contains("raw driver detail"), "{desc}");
    }

    // ---- Batch entry concurrency (#501) ------------------------------------

    /// A backend that makes entry execution observable.
    ///
    /// It declares a `bulk_write_concurrency` — which is what the batch loop
    /// actually consults, so a mock that does not override it pins nothing —
    /// records the high-water mark of simultaneous reads, and delays each read
    /// so that a sequential loop and a concurrent one are distinguishable in
    /// both wall clock and completion order.
    struct DelayStorage {
        concurrency: usize,
        delay: std::time::Duration,
        /// When set, entry `n` of `total` sleeps `(total - n) * delay`, so
        /// entry 0 finishes *last* and completion order is the exact reverse of
        /// request order. That is what distinguishes `buffered` from
        /// `buffer_unordered`.
        reverse_of: Option<usize>,
        in_flight: AtomicUsize,
        peak_in_flight: AtomicUsize,
        /// What every `ConditionalStorage` call answers with (#511). The
        /// default panics, so a test that reaches conditional storage without
        /// scripting it fails loudly rather than exercising a stub.
        conditional_reply: ConditionalReply,
        /// Every `ConditionalStorage` call, as `(operation, resource type,
        /// criteria exactly as received)`.
        conditional_calls: std::sync::Mutex<Vec<(&'static str, String, String)>>,
    }

    /// The scripted outcome of a conditional call on [`DelayStorage`].
    #[derive(Clone, Copy)]
    enum ConditionalReply {
        Unscripted,
        Created,
        Updated,
        Exists,
        NoMatch,
        Deleted,
        MultipleMatches(usize),
        Unsupported,
        /// The storage declares no conditional interaction at all
        /// (`supports_conditional` is `false`), as S3 does for update, delete
        /// and patch (it declares only an identifier-scoped create, #1435).
        /// Its methods are unscripted: reaching one panics.
        Undeclared,
    }

    impl DelayStorage {
        fn new(concurrency: usize, delay_ms: u64) -> Self {
            Self {
                concurrency,
                delay: std::time::Duration::from_millis(delay_ms),
                reverse_of: None,
                in_flight: AtomicUsize::new(0),
                peak_in_flight: AtomicUsize::new(0),
                conditional_reply: ConditionalReply::Unscripted,
                conditional_calls: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn conditional(reply: ConditionalReply) -> Self {
            Self {
                conditional_reply: reply,
                ..Self::new(8, 0)
            }
        }

        fn conditional_calls(&self) -> Vec<(&'static str, String, String)> {
            self.conditional_calls.lock().unwrap().clone()
        }

        fn record_conditional(&self, op: &'static str, resource_type: &str, criteria: &str) {
            self.conditional_calls.lock().unwrap().push((
                op,
                resource_type.to_string(),
                criteria.to_string(),
            ));
        }

        /// The resource a scripted reply hands back: the one the criteria
        /// "matched", under a fixed id so tests can assert locations.
        fn existing(tenant: &TenantContext, resource_type: &str) -> StoredResource {
            StoredResource::new(
                resource_type,
                "existing",
                tenant.tenant_id().clone(),
                serde_json::json!({
                    "resourceType": resource_type,
                    "id": "existing",
                    "name": [{"family": "Existing"}]
                }),
                FhirVersion::default(),
            )
        }

        fn unsupported(capability: &str) -> helios_persistence::error::StorageError {
            helios_persistence::error::StorageError::Backend(
                helios_persistence::error::BackendError::UnsupportedCapability {
                    backend_name: "delay".to_string(),
                    capability: capability.to_string(),
                },
            )
        }

        fn reversing(concurrency: usize, delay_ms: u64, total: usize) -> Self {
            Self {
                reverse_of: Some(total),
                ..Self::new(concurrency, delay_ms)
            }
        }

        fn peak(&self) -> usize {
            self.peak_in_flight.load(Ordering::Relaxed)
        }
    }

    #[async_trait]
    impl ResourceStorage for DelayStorage {
        fn backend_name(&self) -> &'static str {
            "delay"
        }

        fn bulk_write_concurrency(&self) -> usize {
            self.concurrency
        }

        async fn read(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            id: &str,
        ) -> StorageResult<Option<StoredResource>> {
            let entered = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_in_flight.fetch_max(entered, Ordering::SeqCst);

            let delay = match self.reverse_of {
                Some(total) => {
                    let n: usize = id.trim_start_matches('p').parse().unwrap_or(0);
                    self.delay * (total.saturating_sub(n)) as u32
                }
                None => self.delay,
            };
            tokio::time::sleep(delay).await;

            self.in_flight.fetch_sub(1, Ordering::SeqCst);

            Ok(Some(StoredResource::new(
                resource_type,
                id,
                tenant.tenant_id().clone(),
                serde_json::json!({ "resourceType": resource_type, "id": id }),
                FhirVersion::default(),
            )))
        }

        async fn create(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _resource: Value,
            _fhir_version: FhirVersion,
        ) -> StorageResult<StoredResource> {
            unimplemented!()
        }

        async fn create_or_update(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _id: &str,
            _resource: Value,
            _fhir_version: FhirVersion,
        ) -> StorageResult<(StoredResource, bool)> {
            unimplemented!()
        }

        async fn update(
            &self,
            _tenant: &TenantContext,
            _current: &StoredResource,
            _resource: Value,
        ) -> StorageResult<StoredResource> {
            unimplemented!()
        }

        async fn delete(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _id: &str,
        ) -> StorageResult<()> {
            unimplemented!()
        }

        async fn count(
            &self,
            _tenant: &TenantContext,
            _resource_type: Option<&str>,
        ) -> StorageResult<u64> {
            unimplemented!()
        }
    }

    // #478's search-entry dispatch widened `process_batch`'s bound to
    // `SearchProvider + IncludeProvider + RevincludeProvider`, so this mock has
    // to satisfy them. Every method is `unimplemented!()`, which is the same
    // lever the write methods above use: no unit test in this module drives a
    // search entry, and one that started to would panic loudly rather than
    // silently exercising a stub.
    #[async_trait]
    impl helios_persistence::core::SearchProvider for DelayStorage {
        async fn search(
            &self,
            _tenant: &TenantContext,
            _query: &helios_persistence::types::SearchQuery,
        ) -> StorageResult<helios_persistence::core::SearchResult> {
            unimplemented!()
        }

        async fn search_count(
            &self,
            _tenant: &TenantContext,
            _query: &helios_persistence::types::SearchQuery,
        ) -> StorageResult<u64> {
            unimplemented!()
        }

        fn search_param_registry(
            &self,
            _tenant: &TenantContext,
        ) -> Arc<parking_lot::RwLock<helios_persistence::search::SearchParameterRegistry>> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl helios_persistence::core::IncludeProvider for DelayStorage {
        async fn resolve_includes(
            &self,
            _tenant: &TenantContext,
            _resources: &[StoredResource],
            _includes: &[helios_persistence::types::IncludeDirective],
        ) -> StorageResult<Vec<StoredResource>> {
            unimplemented!()
        }
    }

    #[async_trait]
    impl helios_persistence::core::RevincludeProvider for DelayStorage {
        async fn resolve_revincludes(
            &self,
            _tenant: &TenantContext,
            _resources: &[StoredResource],
            _revincludes: &[helios_persistence::types::IncludeDirective],
        ) -> StorageResult<Vec<StoredResource>> {
            unimplemented!()
        }
    }

    // #511 widened the bound to `ConditionalStorage`. Each call records what
    // reached storage and answers with the scripted reply, so tests pin both
    // the criteria the batch arm hands over and the status each outcome maps
    // to, without a search index.
    #[async_trait]
    impl ConditionalStorage for DelayStorage {
        fn supports_conditional(
            &self,
            _interaction: helios_persistence::core::ConditionalInteraction,
        ) -> bool {
            !matches!(self.conditional_reply, ConditionalReply::Undeclared)
        }

        async fn conditional_create(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            resource: Value,
            search_params: &str,
            fhir_version: FhirVersion,
        ) -> StorageResult<ConditionalCreateResult> {
            self.record_conditional("create", resource_type, search_params);
            match self.conditional_reply {
                ConditionalReply::Created => {
                    Ok(ConditionalCreateResult::Created(StoredResource::new(
                        resource_type,
                        "created",
                        tenant.tenant_id().clone(),
                        resource,
                        fhir_version,
                    )))
                }
                ConditionalReply::Exists => Ok(ConditionalCreateResult::Exists(Self::existing(
                    tenant,
                    resource_type,
                ))),
                ConditionalReply::MultipleMatches(n) => {
                    Ok(ConditionalCreateResult::MultipleMatches(n))
                }
                ConditionalReply::Unsupported => Err(Self::unsupported("conditional_create")),
                _ => panic!("conditional_create is not scripted for this test"),
            }
        }

        #[allow(clippy::too_many_arguments)]
        async fn conditional_update(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            resource: Value,
            search_params: &str,
            upsert: bool,
            fhir_version: FhirVersion,
            _if_match: &helios_persistence::core::EntityTagPrecondition,
        ) -> StorageResult<ConditionalUpdateResult> {
            assert!(
                upsert,
                "the batch arm mirrors the resource endpoint: upsert"
            );
            self.record_conditional("update", resource_type, search_params);
            match self.conditional_reply {
                ConditionalReply::Updated => Ok(ConditionalUpdateResult::Updated(Self::existing(
                    tenant,
                    resource_type,
                ))),
                ConditionalReply::Created => {
                    Ok(ConditionalUpdateResult::Created(StoredResource::new(
                        resource_type,
                        "created",
                        tenant.tenant_id().clone(),
                        resource,
                        fhir_version,
                    )))
                }
                ConditionalReply::NoMatch => Ok(ConditionalUpdateResult::NoMatch),
                ConditionalReply::MultipleMatches(n) => {
                    Ok(ConditionalUpdateResult::MultipleMatches(n))
                }
                ConditionalReply::Unsupported => Err(Self::unsupported("conditional_update")),
                _ => panic!("conditional_update is not scripted for this test"),
            }
        }

        async fn conditional_delete(
            &self,
            tenant: &TenantContext,
            resource_type: &str,
            search_params: &str,
            _if_match: &helios_persistence::core::EntityTagPrecondition,
        ) -> StorageResult<ConditionalDeleteResult> {
            self.record_conditional("delete", resource_type, search_params);
            match self.conditional_reply {
                ConditionalReply::Deleted => Ok(ConditionalDeleteResult::Deleted(Self::existing(
                    tenant,
                    resource_type,
                ))),
                ConditionalReply::NoMatch => Ok(ConditionalDeleteResult::NoMatch),
                ConditionalReply::MultipleMatches(n) => {
                    Ok(ConditionalDeleteResult::MultipleMatches(n))
                }
                ConditionalReply::Unsupported => Err(Self::unsupported("conditional_delete")),
                _ => panic!("conditional_delete is not scripted for this test"),
            }
        }
    }

    /// A batch Bundle of `count` GET entries, targeting `Patient/p0..p{count}`.
    fn get_bundle(count: usize) -> Value {
        let entries: Vec<Value> = (0..count)
            .map(|i| {
                serde_json::json!({
                    "request": { "method": "GET", "url": format!("Patient/p{i}") }
                })
            })
            .collect();
        serde_json::json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": entries,
        })
    }

    async fn run_batch<S>(
        state: &AppState<S>,
        bundle: &Value,
        principal: Option<&Principal>,
    ) -> Value
    where
        S: ResourceStorage
            + SearchProvider
            + IncludeProvider
            + RevincludeProvider
            + ConditionalStorage
            + SystemHistoryProvider
            + Send
            + Sync,
    {
        let tenant = TenantExtractor::new("test-tenant", crate::tenant::TenantSource::Default);
        let response = process_batch(
            state,
            tenant,
            FhirVersion::default(),
            &PreferHeader::default(),
            bundle.clone(),
            principal,
        )
        .await
        .expect("batch should always produce a response");

        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        serde_json::from_slice(&bytes).expect("response body is JSON")
    }

    fn state_with(storage: DelayStorage) -> AppState<DelayStorage> {
        AppState::new(Arc::new(storage), crate::config::ServerConfig::default())
    }

    /// Like [`state_with`], but with write-path validation in `enforce` mode.
    /// `ServerConfig::default()`'s validation mode is `off`, so no other test
    /// in this module can reach the 422 arm.
    fn enforcing_state_with(storage: DelayStorage) -> AppState<DelayStorage> {
        AppState::new(
            Arc::new(storage),
            crate::config::ServerConfig {
                validation: crate::config::ValidationConfig {
                    mode: "enforce".to_string(),
                    ..Default::default()
                },
                ..crate::config::ServerConfig::default()
            },
        )
    }

    /// A validation failure carries the validator's own issues, and is refused
    /// before the entry reaches storage.
    ///
    /// The wire-level parity with `POST [base]/Patient` is asserted by
    /// `the_two_surfaces_report_the_same_validation_issues` in
    /// `tests/validation_enforcement_tests.rs`; what this adds is the ordering
    /// guarantee. `DelayStorage::create` is `unimplemented!()`, so a validation
    /// failure moved after dispatch panics here rather than quietly writing,
    /// and `peak() == 0` proves not even a read occurred.
    #[tokio::test]
    async fn a_validation_failure_carries_the_validators_own_issues() {
        let state = enforcing_state_with(DelayStorage::new(8, 0));

        let bundle = serde_json::json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [{
                "request": { "method": "POST", "url": "Patient" },
                "resource": { "resourceType": "Patient", "bogusElement": true }
            }]
        });

        let response = run_batch(&state, &bundle, None).await;
        let entry = &response["entry"][0]["response"];
        assert_eq!(entry["status"], "422 Unprocessable Entity", "{response}");

        let issues = entry["outcome"]["issue"]
            .as_array()
            .expect("the validator's issue array");
        assert!(
            issues.iter().any(|i| {
                i["code"] == "structure" && i["expression"][0] == "Patient.bogusElement"
            }),
            "the entry must carry the validator's coded, located issues: {entry}"
        );

        assert_eq!(
            state.storage().peak(),
            0,
            "the entry must not reach storage"
        );
    }

    /// Response entry *i* must answer request entry *i*, even when entry *i*
    /// finishes last.
    ///
    /// The mock resolves entries in exact reverse order, so this fails under
    /// `buffer_unordered` and passes under `buffered`. Nothing in a response
    /// entry carries its index, so without this test a scramble is invisible.
    #[tokio::test]
    async fn batch_response_entries_stay_positional_under_concurrency() {
        const ENTRIES: usize = 16;

        let state = state_with(DelayStorage::reversing(ENTRIES, 10, ENTRIES));
        let body = run_batch(&state, &get_bundle(ENTRIES), None).await;

        let entries = body["entry"].as_array().expect("entry array");
        assert_eq!(entries.len(), ENTRIES);

        for (i, entry) in entries.iter().enumerate() {
            assert_eq!(
                entry["resource"]["id"].as_str(),
                Some(format!("p{i}").as_str()),
                "response entry {i} answered a different request entry"
            );
        }

        assert!(
            state.storage().peak() > 1,
            "the ordering guarantee is only meaningful if entries really overlapped"
        );
    }

    /// Entries run concurrently, and never more concurrently than the backend
    /// declared.
    #[tokio::test]
    async fn batch_entries_run_concurrently_up_to_the_bound() {
        const ENTRIES: usize = 32;
        const BOUND: usize = 8;
        const DELAY_MS: u64 = 40;

        let state = state_with(DelayStorage::new(BOUND, DELAY_MS));
        let started = std::time::Instant::now();
        let body = run_batch(&state, &get_bundle(ENTRIES), None).await;
        let elapsed = started.elapsed();

        assert_eq!(
            body["entry"].as_array().expect("entry array").len(),
            ENTRIES
        );

        let peak = state.storage().peak();
        assert!(peak > 1, "entries did not overlap at all (peak {peak})");
        assert!(
            peak <= BOUND,
            "exceeded the bound the backend declared: peak {peak} > {BOUND}"
        );

        // Sequential would be ENTRIES * DELAY_MS; half of that is a wide margin
        // that still cannot be met without real concurrency.
        let sequential = std::time::Duration::from_millis(DELAY_MS * ENTRIES as u64);
        assert!(
            elapsed < sequential / 2,
            "no speedup: {elapsed:?} against a sequential floor of {sequential:?}"
        );
    }

    /// A single-writer backend keeps today's behaviour exactly. This is the
    /// claim that lets SQLite stay untouched by this change.
    #[tokio::test]
    async fn sequential_backend_still_processes_entries_one_at_a_time() {
        let state = state_with(DelayStorage::new(1, 1));
        let body = run_batch(&state, &get_bundle(8), None).await;

        assert_eq!(body["entry"].as_array().expect("entry array").len(), 8);
        assert_eq!(
            state.storage().peak(),
            1,
            "a backend declaring 1 must never have two entries in flight"
        );
    }

    /// The configured ceiling lowers a backend's declared tolerance and never
    /// raises it.
    #[test]
    fn batch_concurrency_caps_but_never_raises() {
        // (backend declares, HFS_BATCH_MAX_CONCURRENCY, effective)
        let cases = [
            (32, 4, 4),                          // config lowers
            (1, 32, 1),                          // config cannot raise a single-writer backend
            (32, 32, 32),                        // both agree
            (8, 16, 8),                          // the default ceiling leaves 8 alone
            (32, 0, 1),     // a config that skipped validate() still cannot hang
            (9999, 16, 16), // absurd backend, capped by config first
            (9999, 9999, MAX_BATCH_CONCURRENCY), // then by the hard ceiling
        ];

        for (declared, configured, expected) in cases {
            let config = crate::config::ServerConfig {
                batch_max_concurrency: configured,
                ..Default::default()
            };
            let state = AppState::new(Arc::new(DelayStorage::new(declared, 0)), config);

            assert_eq!(
                batch_concurrency(&state, &[]),
                expected,
                "backend {declared} with config {configured}"
            );
        }
    }

    /// A bundle that writes a StructureDefinition falls back to sequential.
    ///
    /// `upsert_stored_profile` folds the profile into the tenant registry, and
    /// later entries' `check_write` resolve against it — a read-your-writes
    /// dependency that concurrency would make load-dependent.
    #[test]
    fn batch_concurrency_is_one_when_a_structure_definition_is_written() {
        let state = state_with(DelayStorage::new(32, 0));

        let conformance = [serde_json::json!({
            "request": { "method": "POST", "url": "StructureDefinition" },
            "resource": { "resourceType": "StructureDefinition", "id": "sd-1" }
        })];
        assert_eq!(batch_concurrency(&state, &conformance), 1);

        // Keyed off `request.url`, exactly like the side effect it protects —
        // a body without `resourceType` must still be caught.
        let url_only = [serde_json::json!({
            "request": { "method": "PUT", "url": "StructureDefinition/sd-1" },
            "resource": { "id": "sd-1" }
        })];
        assert_eq!(batch_concurrency(&state, &url_only), 1);

        // A conditional conformance write is caught twice over: as a
        // StructureDefinition write and as a conditional entry (#511).
        let conditional = [serde_json::json!({
            "request": { "method": "PUT", "url": "StructureDefinition?url=http://example.org/sd" },
            "resource": { "resourceType": "StructureDefinition" }
        })];
        assert_eq!(batch_concurrency(&state, &conditional), 1);

        // A bundle with no conformance writes resolves normally. Compared
        // against the empty bundle rather than a literal, so this test stays
        // about the carve-out; the cap itself is pinned by
        // `batch_concurrency_caps_but_never_raises`.
        let data_only = [serde_json::json!({
            "request": { "method": "GET", "url": "Patient/p0" }
        })];
        assert_eq!(
            batch_concurrency(&state, &data_only),
            batch_concurrency(&state, &[])
        );
        assert!(batch_concurrency(&state, &data_only) > 1);
    }

    /// The query is split off before the path, so conditional criteria never
    /// ride along in the resource type (#503).
    #[test]
    fn parse_request_url_splits_the_query_off_before_the_path() {
        // The shape from the issue: the `//` inside the criteria produced an
        // empty path segment, and the criteria became the resource type.
        assert_eq!(
            parse_request_url("Patient?identifier=http://example.org|12345").unwrap(),
            ("Patient".to_string(), String::new())
        );
        // The spec's own transaction example carries `/` inside its criteria.
        assert_eq!(
            parse_request_url("Patient?identifier=http:/example.org/fhir/ids|456456").unwrap(),
            ("Patient".to_string(), String::new())
        );
        // `[type]/?[criteria]` is the form `http.html` prints for conditional
        // delete; the empty segment must not become an id.
        assert_eq!(
            parse_request_url("Patient/?identifier=x").unwrap(),
            ("Patient".to_string(), String::new())
        );
        // A query on an instance URL qualifies the request; it is not the id.
        assert_eq!(
            parse_request_url("Patient/p1?_format=json").unwrap(),
            ("Patient".to_string(), "p1".to_string())
        );
    }

    /// The first two segments are the address; what a GET entry is, is decided
    /// by `classify_get_entry_url`.
    #[test]
    fn parse_request_url_addresses_the_first_two_segments() {
        for (url, expected_type, expected_id) in [
            ("Patient", "Patient", ""),
            ("Patient/p1", "Patient", "p1"),
            ("/Patient/p1", "Patient", "p1"),
            // The scope check's address. The GET entry itself is a vread of
            // version 2, not a read of Patient/p1 (#2380).
            ("Patient/p1/_history/2", "Patient", "p1"),
        ] {
            assert_eq!(
                parse_request_url(url).unwrap(),
                (expected_type.to_string(), expected_id.to_string()),
                "url: {url}"
            );
        }
    }

    #[test]
    fn mutation_url_parser_handles_absolute_prefixed_and_type_level_targets() {
        assert_eq!(
            parse_bundle_request_url(&BundleMethod::Post, "https://example.test/fhir/Patient")
                .unwrap(),
            ("Patient".to_string(), String::new())
        );
        assert_eq!(
            parse_bundle_request_url(
                &BundleMethod::Put,
                "https://example.test/fhir/Patient/p1?_format=json"
            )
            .unwrap(),
            ("Patient".to_string(), "p1".to_string())
        );
        assert_eq!(
            parse_bundle_request_url(&BundleMethod::Delete, "fhir/AuditEvent/audit-1").unwrap(),
            ("AuditEvent".to_string(), "audit-1".to_string())
        );
        assert_eq!(
            canonical_bundle_mutation_url(
                &BundleMethod::Delete,
                "https://example.test/fhir/AuditEvent/audit-1"
            )
            .unwrap(),
            "AuditEvent/audit-1"
        );
        assert_eq!(
            canonical_bundle_mutation_url(
                &BundleMethod::Post,
                "https://example.test/fhir/Patient?ignored=value"
            )
            .unwrap(),
            "Patient?ignored=value"
        );
    }

    /// The empty-URL arm used to be unreachable — `str::split` always yields at
    /// least one element, so an absent `request.url` parsed as the resource type
    /// `""` and the POST arm created a row under it.
    #[test]
    fn parse_request_url_rejects_a_url_with_no_resource_type() {
        for url in ["", "/", "?identifier=x"] {
            assert!(parse_request_url(url).is_err(), "url: {url}");
        }
    }

    fn operation_refusal(method: BundleMethod, url: &str) -> Option<OperationUrlRefusal> {
        refuse_operation_url(&method, url).err()
    }

    /// A URL whose last segment begins with `$` names an operation, in every
    /// shape the spec gives one (`$op`, `[type]/$op`, `[type]/[id]/$op`), with
    /// or without a query, on any method, relative or absolute, plain or with
    /// the `$` percent-encoded (#868).
    #[test]
    fn refuse_operation_url_names_the_operation_at_the_end_of_any_shape() {
        for (method, url, operation) in [
            (BundleMethod::Post, "$diff", "$diff"),
            (BundleMethod::Post, "/$export", "$export"),
            (BundleMethod::Post, "ValueSet/$lookup", "$lookup"),
            (
                BundleMethod::Get,
                "ValueSet/$expand?url=http://x/vs",
                "$expand",
            ),
            (BundleMethod::Get, "Observation/$lastn?max=3", "$lastn"),
            (BundleMethod::Get, "Patient/123/$everything", "$everything"),
            (
                BundleMethod::Post,
                "Patient/123/$everything?_count=5",
                "$everything",
            ),
            (BundleMethod::Put, "Patient/123/$purge", "$purge"),
            (BundleMethod::Patch, "Patient/123/$purge", "$purge"),
            (BundleMethod::Delete, "Patient/123/$expunge", "$expunge"),
            (
                BundleMethod::Get,
                "Patient/123/%24everything",
                "$everything",
            ),
            (
                BundleMethod::Get,
                "Patient/123/%24Everything",
                "$Everything",
            ),
            (
                BundleMethod::Get,
                "http://example.test/fhir/Patient/123/$everything",
                "$everything",
            ),
            (
                BundleMethod::Post,
                "https://example.test/fhir/ValueSet/$lookup?x=1",
                "$lookup",
            ),
        ] {
            match operation_refusal(method, url) {
                Some(OperationUrlRefusal::Operation {
                    operation: found,
                    url: echoed,
                    ..
                }) => {
                    assert_eq!(found, operation, "url: {url}");
                    assert_eq!(echoed, url, "the URL is echoed as sent");
                }
                other => panic!("{method} {url}: expected an operation refusal, got {other:?}"),
            }
        }
    }

    /// Nothing that is a resource URL is taken for an operation: a `$` in the
    /// query is a search value, and the URL shapes the entry parsers accept
    /// pass through untouched.
    #[test]
    fn refuse_operation_url_leaves_resource_urls_alone() {
        for (method, url) in [
            (BundleMethod::Post, "Patient"),
            (BundleMethod::Get, "Patient"),
            (BundleMethod::Get, "/Patient/123"),
            (BundleMethod::Get, "Patient?name=$x&_sort=$y"),
            (BundleMethod::Get, "Patient?name=%24x"),
            (BundleMethod::Get, "Patient/123/_history/1"),
            (BundleMethod::Get, "_history"),
            (
                BundleMethod::Put,
                "Patient?identifier=http:/example.org/fhir/ids|456456",
            ),
            (BundleMethod::Delete, "Patient/123"),
            (BundleMethod::Post, "http://example.test/fhir/Patient"),
            (
                BundleMethod::Get,
                "urn:uuid:61ebe359-bfdc-4613-8bf2-c5e300945f0a",
            ),
            // Empty and whitespace-only paths are for the entry parsers to refuse.
            (BundleMethod::Get, ""),
            (BundleMethod::Get, "/"),
            (BundleMethod::Get, "?name=x"),
            // `%24` is only an escape for `$` at the start of a segment; it is
            // the same character mid-segment and is no operation name.
            (BundleMethod::Get, "Patient/12%243"),
            (BundleMethod::Get, "Patient/a$b"),
            // Short and multi-byte segments must not trip the prefix test.
            (BundleMethod::Get, "Patient/%2"),
            (BundleMethod::Get, "Patient/\u{e9}\u{e9}"),
        ] {
            assert_eq!(operation_refusal(method, url), None, "{method} {url}");
        }
    }

    /// A `$` segment before the last is no operation: no FHIR URL has one, and an
    /// id cannot begin with `$`. It is refused as malformed, naming the segment.
    #[test]
    fn refuse_operation_url_rejects_a_dollar_segment_before_the_last() {
        for url in [
            "$everything/Patient",
            "Patient/$everything/123",
            "Patient/$everything/_history",
            "http://example.test/fhir/$export/Patient",
            "Patient/%24everything/123",
        ] {
            match operation_refusal(BundleMethod::Get, url) {
                Some(OperationUrlRefusal::MisplacedOperation {
                    segment,
                    url: echoed,
                }) => {
                    assert!(segment.starts_with('$'), "url: {url}: {segment}");
                    assert_eq!(echoed, url);
                }
                other => panic!("{url}: expected a malformed-URL refusal, got {other:?}"),
            }
        }
    }

    /// An operation is `501` + `not-supported` naming the operation, the
    /// client's entry index, the method and the URL; a misplaced `$` is the
    /// `400` + `value` every other malformed entry URL is. Both are rendered by
    /// the one `RestError` mapping the response body and the per-entry outcome
    /// share, so the arms cannot differ.
    #[test]
    fn operation_url_refusal_renders_its_status_code_and_wording() {
        let (status, outcome) = refuse_operation_url(&BundleMethod::Post, "ValueSet/$lookup")
            .unwrap_err()
            .into_rest_error(7)
            .client_outcome();
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        let issue = &outcome["issue"][0];
        assert_eq!(issue["code"], "not-supported");
        let text = issue["details"]["text"].as_str().unwrap();
        for needle in [
            "$lookup",
            "not supported in Bundle entries",
            "entry 7",
            "POST ValueSet/$lookup",
            "invoke it directly against the REST API",
        ] {
            assert!(text.contains(needle), "missing {needle:?}: {text}");
        }
        assert!(!text.to_lowercase().contains("resource type"), "{text}");

        let (status, outcome) = refuse_operation_url(&BundleMethod::Get, "$everything/Patient")
            .unwrap_err()
            .into_rest_error(3)
            .client_outcome();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(outcome["issue"][0]["code"], "value");
        let text = outcome["issue"][0]["details"]["text"].as_str().unwrap();
        assert!(text.starts_with("Entry 3:"), "{text}");
        assert!(text.contains("'$everything'"), "{text}");
    }

    #[test]
    fn a_mutation_url_with_a_control_segment_is_refused() {
        for method in [BundleMethod::Put, BundleMethod::Patch, BundleMethod::Delete] {
            for url in [
                "Observation/o1/_history",
                "Observation/o1/_history/3",
                "http://h/fhir/Observation/o1/_history",
                "Observation/_history",
                "Observation/Patient/_history",
            ] {
                let err = parse_bundle_request_url(&method, url).expect_err(url);
                assert!(err.contains("_history"), "{method} {url}: {err}");
            }
            // Only the literal `_history` segment is refused: an id or a path
            // prefix that starts with `_` is addressed as before.
            for (url, id) in [
                ("Observation/_o2", "_o2"),
                ("Observation/_history2", "_history2"),
                ("_t/Observation/o1", "o1"),
                ("http://h/_fhir/Observation/o1", "o1"),
            ] {
                assert_eq!(
                    parse_bundle_request_url(&method, url),
                    Ok(("Observation".to_string(), id.to_string())),
                    "{method} {url}"
                );
            }
        }
        assert!(parse_bundle_request_url(&BundleMethod::Delete, "Observation/o1").is_ok());
        assert!(parse_bundle_request_url(&BundleMethod::Delete, "Observation?code=x").is_ok());
    }

    #[test]
    fn a_delete_entry_needs_a_resource_type_of_the_version() {
        let version = FhirVersion::default_enabled();
        let refused = admit_bundle_mutation(&BundleMethod::Delete, "p1", None, None, version)
            .expect_err("p1 is not a resource type");
        assert!(
            matches!(refused, RestError::UnknownResourceType { .. }),
            "{refused:?}"
        );
        assert!(
            admit_bundle_mutation(&BundleMethod::Delete, "Patient", None, None, version).is_ok()
        );
    }

    #[test]
    fn a_put_entry_body_id_is_judged_against_the_url_id() {
        let version = FhirVersion::default_enabled();
        let admit = |url_id: Option<&str>, resource: &Value| {
            admit_bundle_mutation(
                &BundleMethod::Put,
                "Patient",
                url_id,
                Some(resource),
                version,
            )
        };

        let matching = serde_json::json!({"resourceType": "Patient", "id": "p1"});
        assert!(admit(Some("p1"), &matching).is_ok());

        let absent = serde_json::json!({"resourceType": "Patient"});
        let refused = admit(Some("p1"), &absent).expect_err("body has no id");
        assert!(
            matches!(refused, RestError::MissingElement { .. }),
            "{refused:?}"
        );

        let non_string = serde_json::json!({"resourceType": "Patient", "id": 7});
        let refused = admit(Some("p1"), &non_string).expect_err("body id is not a string");
        assert!(
            matches!(refused, RestError::InvalidElementValue { .. }),
            "{refused:?}"
        );

        let mismatched = serde_json::json!({"resourceType": "Patient", "id": "other"});
        let refused = admit(Some("p1"), &mismatched).expect_err("body id names another instance");
        match refused {
            RestError::BadRequest { message } => {
                assert!(
                    message.contains("other") && message.contains("Patient/p1"),
                    "{message}"
                );
            }
            other => panic!("{other:?}"),
        }

        assert!(
            admit(None, &absent).is_ok(),
            "a conditional PUT may omit the body id"
        );
        assert!(
            admit_bundle_mutation(
                &BundleMethod::Post,
                "Patient",
                Some("p1"),
                Some(&absent),
                version
            )
            .is_ok(),
            "only PUT compares the body id"
        );
    }

    /// The transaction arm's parser is the choke point for every method: a
    /// mutation URL is canonicalized to its last one or two segments and a GET
    /// URL is passed on as written, so each would act on part of an operation
    /// URL if it were not refused first.
    #[test]
    fn parse_bundle_entry_refuses_an_operation_url_on_every_method() {
        for (method, url) in [
            ("GET", "Patient/p1/$everything"),
            ("GET", "ValueSet/$expand?url=x"),
            ("POST", "ValueSet/$lookup"),
            ("POST", "$diff"),
            ("PUT", "Patient/p1/$purge"),
            ("PATCH", "Patient/p1/$purge"),
            ("DELETE", "Patient/p1/$expunge"),
        ] {
            let entry = serde_json::json!({
                "request": { "method": method, "url": url },
                "resource": { "resourceType": "Parameters" }
            });
            match parse_bundle_entry(entry) {
                Err(EntryParseError::OperationUrl(OperationUrlRefusal::Operation { .. })) => {}
                other => panic!("{method} {url}: expected an operation refusal, got {other:?}"),
            }
        }

        // A method that is refused wins over the URL, as in the batch arm.
        let head =
            serde_json::json!({ "request": { "method": "HEAD", "url": "Patient/p1/$everything" } });
        assert!(matches!(
            parse_bundle_entry(head),
            Err(EntryParseError::Method(EntryMethodRefusal::Head))
        ));
    }

    /// The notice kind a committed transaction write announces (#1023). A POST
    /// or a PUT that created answers 201 (Create); a PUT that matched answers
    /// 200 (Update). DELETE and non-2xx entries announce nothing here — DELETE
    /// is announced from its URL, and a failed entry never committed.
    #[test]
    fn transaction_write_event_type_maps_status_to_the_right_event() {
        assert_eq!(
            transaction_write_event_type(BundleMethod::Post, 201),
            Some(WriteKind::Create)
        );
        assert_eq!(
            transaction_write_event_type(BundleMethod::Put, 201),
            Some(WriteKind::Create)
        );
        // A conditional PUT that matched an existing resource updates it.
        assert_eq!(
            transaction_write_event_type(BundleMethod::Put, 200),
            Some(WriteKind::Update)
        );
        assert_eq!(
            transaction_write_event_type(BundleMethod::Patch, 200),
            Some(WriteKind::Update)
        );
        // DELETE carries no body; its notice is built from the URL, not here.
        assert_eq!(
            transaction_write_event_type(BundleMethod::Delete, 200),
            None
        );
        // A GET entry is a read, never an announcing write.
        assert_eq!(transaction_write_event_type(BundleMethod::Get, 200), None);
        // A non-2xx entry never committed, so it announces nothing.
        assert_eq!(transaction_write_event_type(BundleMethod::Post, 409), None);
        assert_eq!(transaction_write_event_type(BundleMethod::Put, 412), None);
    }

    /// #1078: a committed transaction entry's live delta comes from its typed
    /// effect, while its notice keeps the status-based rule (#1023).
    #[test]
    fn transaction_entry_write_reads_delta_from_effect_and_notice_from_status() {
        let entry = |method: BundleMethod, url: &str| BundleEntry {
            method,
            url: url.to_string(),
            ..Default::default()
        };
        let result =
            |status: u16, resource: Option<Value>, effect: BundleEntryEffect| BundleEntryResult {
                status,
                location: None,
                etag: None,
                last_modified: None,
                resource,
                outcome: None,
                effect,
            };
        let patient = Some(serde_json::json!({
            "resourceType": "Patient",
            "id": "p1",
            "meta": {"versionId": "3"}
        }));
        let summary = |written: Option<(String, i64, Option<WriteNotice>)>| {
            written.map(|(resource_type, delta, notice)| {
                (
                    resource_type,
                    delta,
                    notice.map(|n| (n.kind, n.resource_id, n.version_id)),
                )
            })
        };
        let notice =
            |kind: WriteKind, version: &str| Some((kind, "p1".to_string(), version.to_string()));

        assert_eq!(
            summary(transaction_entry_write(
                &entry(BundleMethod::Post, "Patient"),
                &result(201, patient.clone(), BundleEntryEffect::Created)
            )),
            Some(("Patient".to_string(), 1, notice(WriteKind::Create, "3")))
        );
        assert_eq!(
            summary(transaction_entry_write(
                &entry(BundleMethod::Put, "Patient/p1"),
                &result(200, patient.clone(), BundleEntryEffect::Updated)
            )),
            Some(("Patient".to_string(), 0, notice(WriteKind::Update, "3")))
        );
        // An `ifNoneExist` POST that matched: nothing written, no count, but
        // the status-based notice is preserved.
        assert_eq!(
            summary(transaction_entry_write(
                &entry(BundleMethod::Post, "Patient"),
                &result(200, patient.clone(), BundleEntryEffect::NoOp)
            )),
            Some(("Patient".to_string(), 0, notice(WriteKind::Update, "3")))
        );
        // The type falls back to the URL when the result carries no body; with
        // no body there is no create/update notice.
        assert_eq!(
            summary(transaction_entry_write(
                &entry(BundleMethod::Post, "Observation"),
                &result(201, None, BundleEntryEffect::Created)
            )),
            Some(("Observation".to_string(), 1, None))
        );
        assert_eq!(
            summary(transaction_entry_write(
                &entry(BundleMethod::Delete, "Patient/p1"),
                &result(204, None, BundleEntryEffect::Deleted)
            )),
            Some((
                "Patient".to_string(),
                -1,
                Some((WriteKind::Delete, "p1".to_string(), String::new()))
            ))
        );
        // A delete of something that was not there is a `204` no-op (#2523):
        // it moves no count and announces nothing, though its status is 2xx.
        assert_eq!(
            summary(transaction_entry_write(
                &entry(BundleMethod::Delete, "Patient/p1"),
                &result(204, None, BundleEntryEffect::NotFound)
            )),
            None
        );
        assert_eq!(
            summary(transaction_entry_write(
                &entry(BundleMethod::Delete, "Patient/p1"),
                &result(404, None, BundleEntryEffect::Failed)
            )),
            None
        );
        assert_eq!(
            summary(transaction_entry_write(
                &entry(BundleMethod::Get, "Patient/p1"),
                &result(200, patient, BundleEntryEffect::Read)
            )),
            None
        );
        assert_eq!(
            summary(transaction_entry_write(
                &entry(BundleMethod::Post, "Patient"),
                &result(409, None, BundleEntryEffect::Failed)
            )),
            None
        );
    }

    /// #862: a conditional DELETE entry's URL carries criteria, not an id, so
    /// its notice names the resource the backend resolved, through `location`.
    /// One that matched nothing has no location and announces nothing.
    #[test]
    fn transaction_conditional_delete_notice_names_the_resolved_resource() {
        let conditional = BundleEntry {
            method: BundleMethod::Delete,
            url: "Patient?identifier=x".to_string(),
            criteria: Some(Vec::new()),
            ..Default::default()
        };
        let result = |location: Option<&str>, effect: BundleEntryEffect| BundleEntryResult {
            location: location.map(str::to_string),
            effect,
            ..BundleEntryResult::deleted()
        };

        let deleted = transaction_entry_write(
            &conditional,
            &result(Some("Patient/p9/_history/3"), BundleEntryEffect::Deleted),
        )
        .expect("a delete that resolved a resource is a write");
        assert_eq!(deleted.0, "Patient");
        assert_eq!(deleted.1, -1);
        let notice = deleted.2.expect("announced");
        assert_eq!(notice.kind, WriteKind::Delete);
        assert_eq!(notice.resource_id, "p9");
        assert!(notice.version_id.is_empty());
        assert!(notice.resource.is_none());

        // No match: a 204 with no location, nothing deleted, nothing announced.
        assert!(
            transaction_entry_write(&conditional, &result(None, BundleEntryEffect::NotFound))
                .is_none()
        );

        // Criteria-less entries still announce from the URL, never from a
        // location.
        let instance = BundleEntry {
            method: BundleMethod::Delete,
            url: "Patient/p1".to_string(),
            ..Default::default()
        };
        let notice = transaction_entry_notice(
            &instance,
            &result(Some("Patient/other/_history/1"), BundleEntryEffect::Deleted),
        )
        .expect("announced");
        assert_eq!(notice.resource_id, "p1");
    }

    #[test]
    fn audit_target_from_location_names_type_and_id() {
        let target = AuditTarget::from_location("Patient/p1/_history/2").expect("target");
        assert_eq!(target.resource_type, "Patient");
        assert_eq!(target.id, "p1");
        assert!(target.patient_reference.is_none());
        assert!(AuditTarget::from_location("Patient").is_none());
    }

    #[test]
    fn conditional_criteria_only_fires_on_a_type_level_url() {
        assert_eq!(
            conditional_criteria("Patient?identifier=x", ""),
            Some("identifier=x")
        );
        // An instance URL already addresses its target.
        assert_eq!(conditional_criteria("Patient/p1?_format=json", "p1"), None);
        // Nothing to condition on. A bare `Patient?` in particular must not be
        // read as criteria — that would match every Patient.
        assert_eq!(conditional_criteria("Patient", ""), None);
        assert_eq!(conditional_criteria("Patient?", ""), None);
    }

    /// `request.method` is a `code` with a required binding to `http-verb`,
    /// whose concepts are case-sensitive and uppercase. Only those five codes
    /// dispatch; everything else is refused, and the refusal carries the status
    /// both bundle arms will use (#502).
    #[test]
    fn parse_entry_method_accepts_only_the_canonical_http_verb_codes() {
        for (raw, expected) in [
            ("GET", BundleMethod::Get),
            ("POST", BundleMethod::Post),
            ("PUT", BundleMethod::Put),
            ("PATCH", BundleMethod::Patch),
            ("DELETE", BundleMethod::Delete),
        ] {
            let request = serde_json::json!({ "method": raw, "url": "Patient" });
            assert_eq!(parse_entry_method(&request), Ok(expected), "raw: {raw}");
        }

        // A legal http-verb code this server does not accept inside a Bundle.
        // HEAD *is* served on the instance-read route.
        let head = serde_json::json!({ "method": "HEAD", "url": "Patient/p1" });
        assert_eq!(parse_entry_method(&head), Err(EntryMethodRefusal::Head));
        // Read through the only remaining source of the status since #504
        // deleted `EntryMethodRefusal::status()`, which held a second copy of
        // it beside `into_rest_error`'s choice of variant.
        assert_eq!(
            EntryMethodRefusal::Head
                .into_rest_error(0)
                .client_response()
                .0,
            StatusCode::METHOD_NOT_ALLOWED
        );

        // Case-folded spellings are invalid instance data, not valid entries a
        // strict server wrongly rejects — this is the premise #502 inverted.
        for raw in ["post", "Post", "get", "Patch", "delete", "FOO", ""] {
            let request = serde_json::json!({ "method": raw, "url": "Patient" });
            assert_eq!(
                parse_entry_method(&request),
                Err(EntryMethodRefusal::NotCanonical(raw.to_string())),
                "raw: {raw}"
            );
        }
        assert_eq!(
            EntryMethodRefusal::NotCanonical("post".to_string())
                .into_rest_error(0)
                .client_response()
                .0,
            StatusCode::BAD_REQUEST
        );

        // Absent or non-string is distinguishable from a bogus code. It used to
        // read as `""` via `unwrap_or("")`, yielding "Unsupported method: ".
        for request in [
            serde_json::json!({ "url": "Patient" }),
            serde_json::json!({ "method": 42, "url": "Patient" }),
            serde_json::json!({ "method": null, "url": "Patient" }),
        ] {
            assert_eq!(
                parse_entry_method(&request),
                Err(EntryMethodRefusal::Missing),
                "request: {request}"
            );
        }
        assert_eq!(
            EntryMethodRefusal::Missing
                .into_rest_error(0)
                .client_response()
                .0,
            StatusCode::BAD_REQUEST
        );
    }

    /// A refusal is rendered identically by both arms — status, issue code and
    /// message.
    ///
    /// #515 pinned only the status, and did it by asserting the `RestError`
    /// *variant* as a proxy for the pair. That assertion survives #504
    /// unchanged while saying nothing about the code, so it is replaced rather
    /// than kept: the batch arm's per-entry outcome and the transaction arm's
    /// whole-bundle error must now agree on all three, which is strictly
    /// stronger than what it replaces.
    #[test]
    fn a_method_refusal_renders_identically_on_both_arms() {
        // (refusal, status, issue code)
        let cases = [
            (
                EntryMethodRefusal::Head,
                StatusCode::METHOD_NOT_ALLOWED,
                "not-supported",
            ),
            (
                EntryMethodRefusal::Missing,
                StatusCode::BAD_REQUEST,
                "required",
            ),
            (
                EntryMethodRefusal::NotCanonical("post".to_string()),
                StatusCode::BAD_REQUEST,
                "value",
            ),
        ];

        for (refusal, status, code) in cases {
            // What the transaction arm returns as the whole-bundle error…
            let (tx_status, tx_code, tx_message) =
                refusal.clone().into_rest_error(7).client_response();
            // …and what the batch arm records for that entry.
            let entry = entry_failure(refusal.clone().into_rest_error(7));
            let issue = entry_issue(&entry);

            assert_eq!(tx_status, status, "{refusal:?}");
            assert_eq!(tx_code, code, "{refusal:?}");
            assert_eq!(entry.status, status.as_u16(), "{refusal:?}");
            assert_eq!(issue["code"], code, "{refusal:?}");
            assert_eq!(
                issue["details"]["text"], tx_message,
                "the two arms must print one sentence for {refusal:?}"
            );
        }
    }

    /// The transaction matcher no longer case-folds. `to_uppercase()` was the
    /// only gate between an invalid `code` and a real write.
    #[test]
    fn the_transaction_matcher_no_longer_accepts_a_lowercase_method() {
        let entry = serde_json::json!({
            "request": { "method": "post", "url": "Patient" },
            "resource": { "resourceType": "Patient" }
        });
        let err = parse_bundle_entry(entry).expect_err("must be refused");
        assert!(matches!(
            err,
            EntryParseError::Method(EntryMethodRefusal::NotCanonical(_))
        ));

        // The canonical spelling still parses.
        let ok = serde_json::json!({
            "request": { "method": "POST", "url": "Patient" },
            "resource": { "resourceType": "Patient" }
        });
        assert_eq!(parse_bundle_entry(ok).unwrap().0.method, BundleMethod::Post);
    }

    /// Refused methods are answered per-entry and never dispatch.
    ///
    /// `DelayStorage`'s write methods are `unimplemented!()`, so a refusal moved
    /// after dispatch panics rather than silently writing.
    #[tokio::test]
    async fn refused_methods_are_answered_per_entry_and_never_reach_storage() {
        let state = state_with(DelayStorage::new(8, 0));

        let bundle = serde_json::json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [
                {
                    "request": { "method": "PATCH", "url": "Patient/p1" },
                    "resource": { "resourceType": "Patient" }
                },
                { "request": { "method": "HEAD", "url": "Patient/p1" } },
                {
                    "request": { "method": "post", "url": "Patient" },
                    "resource": { "resourceType": "Patient" }
                },
                { "request": { "url": "Patient/p1" } },
            ]
        });

        let response = run_batch(&state, &bundle, None).await;
        let entries = response["entry"].as_array().unwrap();
        let statuses: Vec<&str> = entries
            .iter()
            .map(|e| e["response"]["status"].as_str().unwrap())
            .collect();
        assert_eq!(
            statuses,
            vec![
                "400 Bad Request",
                "405 Method Not Allowed",
                "400 Bad Request",
                "400 Bad Request",
            ]
        );
        // The four refusals were indistinguishable below the status line until
        // #504 — every one carried `processing`. PATCH's resource is malformed,
        // HEAD is a capability gap, a lowercase verb is unusable, and an absent
        // method is a missing element.
        let codes: Vec<&str> = entries
            .iter()
            .map(|e| {
                e["response"]["outcome"]["issue"][0]["code"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        assert_eq!(codes, vec!["invalid", "not-supported", "value", "required"]);
        assert_eq!(state.storage().peak(), 0, "no entry may reach storage");
    }

    /// A conditional write is refused per-entry and never reaches storage.
    ///
    /// What is still refused after #511: criteria on a POST (FHIR expresses a
    /// conditional create through `ifNoneExist`), and `ifMatch` paired with
    /// `ifNoneExist` — beside URL criteria on PUT and DELETE it is honoured
    /// (#1381; `tests/conditional_if_match.rs`). `DelayStorage`'s conditional reply is
    /// unscripted, so this panics rather than merely failing if a refusal is
    /// ever moved after dispatch.
    #[tokio::test]
    async fn conditional_entries_that_fhir_leaves_undefined_are_refused_before_storage() {
        let state = state_with(DelayStorage::new(8, 0));

        let bundle = serde_json::json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [
                {
                    "request": { "method": "POST", "url": "Patient?identifier=x" },
                    "resource": { "resourceType": "Patient" }
                },
                {
                    "request": {
                        "method": "POST",
                        "url": "Patient",
                        "ifNoneExist": "identifier=x",
                        "ifMatch": "W/\"1\""
                    },
                    "resource": { "resourceType": "Patient" }
                },
                {
                    "request": { "method": "PUT", "url": "Patient?&" },
                    "resource": { "resourceType": "Patient" }
                },
            ]
        });

        let response = run_batch(&state, &bundle, None).await;
        let entries = response["entry"].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        for (index, entry) in entries.iter().enumerate() {
            assert_eq!(
                entry["response"]["status"], "400 Bad Request",
                "entry {index}: {entry}"
            );
        }
        // The refusals were indistinguishable below the status line until
        // #504 — every one carried `processing`. Two are a url whose value FHIR
        // gives no meaning (`POST` criteria, criteria decoding to nothing); the
        // other is a pairing in which both elements are individually
        // well-formed, so `invalid` — the parent of `value` — is as precise as
        // the fault allows.
        let codes: Vec<&str> = entries
            .iter()
            .map(|e| {
                e["response"]["outcome"]["issue"][0]["code"]
                    .as_str()
                    .unwrap()
            })
            .collect();
        assert_eq!(codes, vec!["value", "invalid", "value"]);
        assert_eq!(state.storage().peak(), 0, "no entry may reach storage");
        assert!(state.storage().conditional_calls().is_empty());
    }

    /// A conditional PUT hands the backend the criteria exactly as written —
    /// still encoded, repeated keys intact; the shared criteria builder decodes
    /// them (#1322) — and maps each `ConditionalUpdateResult` the way
    /// `conditional_update_handler` maps it (#511).
    #[tokio::test]
    async fn conditional_put_passes_criteria_through_and_maps_update_results() {
        let bundle = serde_json::json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [{
                "request": {
                    "method": "PUT",
                    "url": "Patient?identifier=http%3A%2F%2Fexample.org%7C123&identifier=x"
                },
                "resource": { "resourceType": "Patient" }
            }]
        });

        let state = state_with(DelayStorage::conditional(ConditionalReply::Updated));
        let response = run_batch(&state, &bundle, None).await;
        assert_eq!(
            state.storage().conditional_calls(),
            vec![(
                "update",
                "Patient".to_string(),
                "identifier=http%3A%2F%2Fexample.org%7C123&identifier=x".to_string()
            )]
        );
        let entry = &response["entry"][0];
        assert_eq!(entry["response"]["status"], "200 OK", "{entry}");
        assert_eq!(entry["response"]["location"], "Patient/existing/_history/1");
        assert_eq!(entry["resource"]["id"], "existing");

        let state = state_with(DelayStorage::conditional(ConditionalReply::Created));
        let response = run_batch(&state, &bundle, None).await;
        let entry = &response["entry"][0];
        assert_eq!(entry["response"]["status"], "201 Created", "{entry}");
        assert_eq!(entry["response"]["location"], "Patient/created/_history/1");

        let state = state_with(DelayStorage::conditional(
            ConditionalReply::MultipleMatches(2),
        ));
        let response = run_batch(&state, &bundle, None).await;
        let entry = &response["entry"][0];
        assert_eq!(
            entry["response"]["status"], "412 Precondition Failed",
            "{entry}"
        );
        assert!(entry["resource"].is_null());
        assert!(
            entry["response"]["outcome"]
                .to_string()
                .contains("matched 2"),
            "{entry}"
        );
    }

    /// A conditional DELETE answers 204 with no body for both a deletion and
    /// no match, and 412 for several matches (#511).
    #[tokio::test]
    async fn conditional_delete_maps_results() {
        let bundle = serde_json::json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [{ "request": { "method": "DELETE", "url": "Patient?identifier=x" } }]
        });

        for reply in [ConditionalReply::Deleted, ConditionalReply::NoMatch] {
            let state = state_with(DelayStorage::conditional(reply));
            let response = run_batch(&state, &bundle, None).await;
            let entry = &response["entry"][0];
            assert_eq!(entry["response"]["status"], "204 No Content", "{entry}");
            assert!(
                entry.get("resource").is_none(),
                "a 204 carries no body: {entry}"
            );
            assert_eq!(
                state.storage().conditional_calls(),
                vec![("delete", "Patient".to_string(), "identifier=x".to_string())]
            );
        }

        let state = state_with(DelayStorage::conditional(
            ConditionalReply::MultipleMatches(3),
        ));
        let response = run_batch(&state, &bundle, None).await;
        assert_eq!(
            response["entry"][0]["response"]["status"], "412 Precondition Failed",
            "{}",
            response["entry"][0]
        );
    }

    /// `ifNoneExist` reaches storage verbatim — it is a query string by
    /// definition, as the resource endpoint's `If-None-Exist` header is — and a
    /// match answers 200 with the match's location (#511).
    #[tokio::test]
    async fn post_with_if_none_exist_is_passed_verbatim_and_maps_create_results() {
        let bundle = serde_json::json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [{
                "request": {
                    "method": "POST",
                    "url": "Patient",
                    "ifNoneExist": "identifier=http%3A%2F%2Fexample.org|1"
                },
                "resource": { "resourceType": "Patient" }
            }]
        });

        let state = state_with(DelayStorage::conditional(ConditionalReply::Exists));
        let response = run_batch(&state, &bundle, None).await;
        assert_eq!(
            state.storage().conditional_calls(),
            vec![(
                "create",
                "Patient".to_string(),
                "identifier=http%3A%2F%2Fexample.org|1".to_string()
            )]
        );
        let entry = &response["entry"][0];
        assert_eq!(entry["response"]["status"], "200 OK", "{entry}");
        assert_eq!(entry["response"]["location"], "Patient/existing/_history/1");

        let state = state_with(DelayStorage::conditional(ConditionalReply::Created));
        let response = run_batch(&state, &bundle, None).await;
        assert_eq!(response["entry"][0]["response"]["status"], "201 Created");

        let state = state_with(DelayStorage::conditional(
            ConditionalReply::MultipleMatches(2),
        ));
        let response = run_batch(&state, &bundle, None).await;
        assert_eq!(
            response["entry"][0]["response"]["status"],
            "412 Precondition Failed"
        );
    }

    /// A backend whose `ConditionalStorage` is a stub (S3) answers 501 per
    /// entry, through the same error funnel every other storage error takes.
    /// The conditional-*create* entry additionally names the operation the
    /// client asked for rather than the missing `search`/`conditional_create`
    /// capability (#1225).
    #[tokio::test]
    async fn unsupported_conditional_storage_is_reported_as_501_per_entry() {
        let state = state_with(DelayStorage::conditional(ConditionalReply::Unsupported));
        let bundle = serde_json::json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [
                {
                    "request": { "method": "PUT", "url": "Patient?identifier=x" },
                    "resource": { "resourceType": "Patient" }
                },
                { "request": { "method": "DELETE", "url": "Patient?identifier=x" } },
                {
                    "request": { "method": "POST", "url": "Patient", "ifNoneExist": "identifier=x" },
                    "resource": { "resourceType": "Patient" }
                },
            ]
        });

        let response = run_batch(&state, &bundle, None).await;
        for (index, entry) in response["entry"].as_array().unwrap().iter().enumerate() {
            assert_eq!(
                entry["response"]["status"], "501 Not Implemented",
                "entry {index}: {entry}"
            );
        }

        // The If-None-Exist create must not blame `conditional_create`/`search`,
        // a capability the client never invoked — it names the operation it did.
        let create_text =
            response["entry"][2]["response"]["outcome"]["issue"][0]["details"]["text"]
                .as_str()
                .expect("the create entry carries an OperationOutcome text");
        assert!(
            create_text.contains("conditional create (If-None-Exist)"),
            "expected the honest conditional-create wording, got: {create_text}"
        );
        assert!(
            !create_text.contains("'search'") && !create_text.contains("'conditional_create'"),
            "must not surface the raw missing capability: {create_text}"
        );
    }

    // Transactions against `DelayStorage` only ever reach the admission
    // checks: a test that gets as far as executing one fails loudly.
    #[async_trait]
    impl BundleProvider for DelayStorage {
        fn supports_atomic_transactions(&self) -> bool {
            true
        }

        fn supports_conditional_in_transaction(&self) -> bool {
            true
        }

        async fn process_transaction_with_patch_validator(
            &self,
            _tenant: &TenantContext,
            _entries: Vec<BundleEntry>,
            _fhir_version: FhirVersion,
            _validator: Option<&dyn PatchCandidateValidator>,
        ) -> Result<helios_persistence::core::BundleResult, TransactionError> {
            unimplemented!("DelayStorage does not execute transactions")
        }
    }

    // The batch handler is bounded by `SystemHistoryProvider`, like the router
    // (#2380). `DelayStorage` serves no versions or history: a test that
    // reaches one fails loudly.
    #[async_trait]
    impl VersionedStorage for DelayStorage {
        async fn vread(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _id: &str,
            _version_id: &str,
        ) -> StorageResult<Option<StoredResource>> {
            unimplemented!("DelayStorage does not serve history")
        }

        async fn update_with_match(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _id: &str,
            _expected_version: &str,
            _resource: Value,
        ) -> StorageResult<StoredResource> {
            unimplemented!("DelayStorage does not serve history")
        }

        async fn delete_with_match(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _id: &str,
            _expected_version: &str,
        ) -> StorageResult<()> {
            unimplemented!("DelayStorage does not serve history")
        }

        async fn list_versions(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _id: &str,
        ) -> StorageResult<Vec<String>> {
            unimplemented!("DelayStorage does not serve history")
        }
    }

    #[async_trait]
    impl InstanceHistoryProvider for DelayStorage {
        async fn history_instance(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _id: &str,
            _params: &HistoryParams,
        ) -> StorageResult<HistoryPage> {
            unimplemented!("DelayStorage does not serve history")
        }

        async fn history_instance_count(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _id: &str,
        ) -> StorageResult<u64> {
            unimplemented!("DelayStorage does not serve history")
        }
    }

    #[async_trait]
    impl TypeHistoryProvider for DelayStorage {
        async fn history_type(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
            _params: &HistoryParams,
        ) -> StorageResult<HistoryPage> {
            unimplemented!("DelayStorage does not serve history")
        }

        async fn history_type_count(
            &self,
            _tenant: &TenantContext,
            _resource_type: &str,
        ) -> StorageResult<u64> {
            unimplemented!("DelayStorage does not serve history")
        }
    }

    #[async_trait]
    impl SystemHistoryProvider for DelayStorage {
        async fn history_system(
            &self,
            _tenant: &TenantContext,
            _params: &HistoryParams,
        ) -> StorageResult<HistoryPage> {
            unimplemented!("DelayStorage does not serve history")
        }

        async fn history_system_count(&self, _tenant: &TenantContext) -> StorageResult<u64> {
            unimplemented!("DelayStorage does not serve history")
        }
    }

    /// The transaction arm reads the same per-interaction declaration as the
    /// batch arm and `/metadata`: a storage that declares no conditional
    /// interaction declines each conditional transaction entry with the `501`
    /// naming it, before its criteria are parsed or storage is reached (#1535).
    #[tokio::test]
    async fn undeclared_conditional_interactions_decline_a_transaction_with_501() {
        let state = state_with(DelayStorage::conditional(ConditionalReply::Undeclared));
        let tenant = || TenantExtractor::new("test-tenant", crate::tenant::TenantSource::Default);
        for (entry, wording) in [
            (
                serde_json::json!({
                    "request": { "method": "PUT", "url": "Patient?unknown-param=x" },
                    "resource": { "resourceType": "Patient" }
                }),
                "conditional update (PUT [type]?criteria)",
            ),
            (
                serde_json::json!({ "request": { "method": "DELETE", "url": "Patient?identifier=x" } }),
                "conditional delete (DELETE [type]?criteria)",
            ),
            (
                serde_json::json!({
                    "request": { "method": "PATCH", "url": "Patient?identifier=x" },
                    "resource": { "resourceType": "Parameters" }
                }),
                "conditional patch (PATCH [type]?criteria)",
            ),
            (
                serde_json::json!({
                    "request": { "method": "POST", "url": "Patient", "ifNoneExist": "identifier=x" },
                    "resource": { "resourceType": "Patient" }
                }),
                "conditional create (If-None-Exist)",
            ),
        ] {
            let bundle = serde_json::json!({
                "resourceType": "Bundle",
                "type": "transaction",
                "entry": [entry],
            });
            let error = process_transaction(
                &state,
                tenant(),
                FhirVersion::default(),
                &PreferHeader::default(),
                bundle,
                None,
            )
            .await
            .expect_err("an undeclared interaction declines the transaction");
            let (status, code, text) = error.client_response();
            assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{wording}: {text}");
            assert_eq!(code, "not-supported", "{wording}");
            assert!(text.contains(wording), "{wording}: {text}");
        }
        assert!(state.storage().conditional_calls().is_empty());
    }

    /// A storage that *declares* it serves no conditional interaction is
    /// refused from that declaration — the source `/metadata` reads — before
    /// storage is reached, each entry naming the interaction the client asked
    /// for (#1384).
    #[tokio::test]
    async fn undeclared_conditional_interactions_are_501_per_entry_without_reaching_storage() {
        let state = state_with(DelayStorage::conditional(ConditionalReply::Undeclared));
        let bundle = serde_json::json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [
                {
                    "request": { "method": "PUT", "url": "Patient?identifier=x" },
                    "resource": { "resourceType": "Patient" }
                },
                { "request": { "method": "DELETE", "url": "Patient?identifier=x" } },
                {
                    "request": { "method": "POST", "url": "Patient", "ifNoneExist": "identifier=x" },
                    "resource": { "resourceType": "Patient" }
                },
            ]
        });

        let response = run_batch(&state, &bundle, None).await;
        for (index, wording) in [
            "conditional update (PUT [type]?criteria)",
            "conditional delete (DELETE [type]?criteria)",
            "conditional create (If-None-Exist)",
        ]
        .into_iter()
        .enumerate()
        {
            let entry = &response["entry"][index];
            assert_eq!(
                entry["response"]["status"], "501 Not Implemented",
                "entry {index}: {entry}"
            );
            let issue = &entry["response"]["outcome"]["issue"][0];
            assert_eq!(issue["code"], "not-supported", "entry {index}: {entry}");
            let text = issue["details"]["text"].as_str().unwrap_or_default();
            assert!(text.contains(wording), "entry {index}: {text}");
        }
        assert!(
            state.storage().conditional_calls().is_empty(),
            "an undeclared interaction must be refused before storage is asked"
        );
    }

    /// Conditional entries are read-then-write in the backend, so a bundle
    /// carrying one runs serially (#511).
    #[test]
    fn batch_concurrency_is_one_when_an_entry_is_conditional() {
        let state = state_with(DelayStorage::new(32, 0));

        let conditional_put = [serde_json::json!({
            "request": { "method": "PUT", "url": "Patient?identifier=x" },
            "resource": { "resourceType": "Patient" }
        })];
        assert_eq!(batch_concurrency(&state, &conditional_put), 1);

        let conditional_delete = [serde_json::json!({
            "request": { "method": "DELETE", "url": "Patient?identifier=x" }
        })];
        assert_eq!(batch_concurrency(&state, &conditional_delete), 1);

        let if_none_exist = [serde_json::json!({
            "request": { "method": "POST", "url": "Patient", "ifNoneExist": "identifier=x" },
            "resource": { "resourceType": "Patient" }
        })];
        assert_eq!(batch_concurrency(&state, &if_none_exist), 1);

        // A GET with a query is a search, not a condition; an instance URL
        // with a control parameter is not conditional either.
        let not_conditional = [
            serde_json::json!({ "request": { "method": "GET", "url": "Patient?name=x" } }),
            serde_json::json!({ "request": { "method": "GET", "url": "Patient/p1?_format=json" } }),
        ];
        assert_eq!(
            batch_concurrency(&state, &not_conditional),
            batch_concurrency(&state, &[])
        );
    }

    /// A type-level URL with no criteria names no instance. Left to fall
    /// through, `PUT Patient` reached `create_or_update` with an empty id, and
    /// the backend wrote a row rather than rejecting (#503).
    #[tokio::test]
    async fn type_level_writes_without_an_id_are_refused() {
        let state = state_with(DelayStorage::new(8, 0));

        let bundle = serde_json::json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [
                {
                    "request": { "method": "PUT", "url": "Patient" },
                    "resource": { "resourceType": "Patient" }
                },
                { "request": { "method": "DELETE", "url": "Patient" } },
            ]
        });

        let response = run_batch(&state, &bundle, None).await;
        let entries = response["entry"].as_array().unwrap();
        assert_eq!(entries.len(), 2);
        for (index, entry) in entries.iter().enumerate() {
            assert_eq!(
                entry["response"]["status"], "400 Bad Request",
                "entry {index}: {entry}"
            );
            // `request.url` is present; its value cannot address an instance.
            assert_eq!(
                entry["response"]["outcome"]["issue"][0]["code"], "value",
                "entry {index}: {entry}"
            );
        }
        assert_eq!(state.storage().peak(), 0, "no entry may reach storage");
    }

    /// An instance-addressed entry carrying a control parameter still resolves:
    /// the query is dropped, not treated as criteria.
    #[tokio::test]
    async fn an_instance_url_with_a_query_still_addresses_its_instance() {
        let state = state_with(DelayStorage::new(8, 0));

        let bundle = serde_json::json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": [
                { "request": { "method": "GET", "url": "Patient/p1?_format=json" } },
            ]
        });

        let response = run_batch(&state, &bundle, None).await;
        let entry = &response["entry"][0];
        assert_eq!(entry["response"]["status"], "200 OK", "{entry}");
        assert_eq!(entry["resource"]["id"], "p1");
    }

    /// Scope enforcement stays per-entry when entries run concurrently: denied
    /// entries become 403 response entries and permitted ones still succeed.
    ///
    /// `POST [base]` has no upstream authorization gate, so this inline check is
    /// the only one — and there was no test asserting a batch scope denial
    /// before this change made the loop concurrent.
    #[tokio::test]
    async fn batch_scope_denial_is_still_per_entry_under_concurrency() {
        let state = state_with(DelayStorage::new(8, 1));

        let entries: Vec<Value> = (0..8)
            .map(|i| {
                let resource_type = if i % 2 == 0 { "Patient" } else { "Observation" };
                serde_json::json!({
                    "request": { "method": "GET", "url": format!("{resource_type}/p{i}") }
                })
            })
            .collect();
        let bundle = serde_json::json!({
            "resourceType": "Bundle",
            "type": "batch",
            "entry": entries,
        });

        let principal = Principal {
            subject: "client".to_string(),
            issuer: "https://issuer.example".to_string(),
            tenant_id: None,
            scopes: helios_auth::ScopeSet::parse("system/Patient.rs"),
            jti: None,
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
            custom_claims: serde_json::Map::new(),
            ..Default::default()
        };

        let body = run_batch(&state, &bundle, Some(&principal)).await;
        let entries = body["entry"].as_array().expect("entry array");
        assert_eq!(entries.len(), 8);

        for (i, entry) in entries.iter().enumerate() {
            let status = entry["response"]["status"].as_str().unwrap_or_default();
            if i % 2 == 0 {
                assert!(status.starts_with("200"), "entry {i} (Patient): {status}");
            } else {
                assert!(
                    status.starts_with("403"),
                    "entry {i} (Observation) must be denied: {status}"
                );
                // `forbidden` is a child of `security`, and `processing` — what
                // this denial carried until #504 — is not an ancestor of it in
                // any supported version. A client filtering `code is-a
                // security` to trigger re-auth saw a false negative here.
                assert_eq!(
                    entry["response"]["outcome"]["issue"][0]["code"], "forbidden",
                    "entry {i}: {entry}"
                );
            }
        }
    }

    /// A backend that cannot honour transaction atomicity must produce a client
    /// -actionable refusal, not a 500.
    ///
    /// 501 + `not-supported` matches the two sibling capability gaps
    /// (`NestedNotSupported`, `UnsupportedIsolationLevel`) already mapped that
    /// way, and the message has to name `batch` — that is the alternative the
    /// caller can actually act on, and the fallback the Inferno loader uses for
    /// S3 (#489).
    #[test]
    fn atomicity_unsupported_maps_to_501_not_supported() {
        let (status, code, message) =
            transaction_error_response_parts(&TransactionError::AtomicityUnsupported {
                backend_name: "s3".to_string(),
            });

        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(code, "not-supported");
        assert!(message.contains("s3"), "should name the backend: {message}");
        assert!(
            message.contains("batch"),
            "should point at the workable alternative: {message}"
        );
        assert!(
            message.contains("no entries were applied"),
            "must state that nothing was written, so a retry is known-safe: {message}"
        );
    }

    /// Raw driver text of the kind a `MongoError` carries: the code, the
    /// labels, the index that collided, and the server response.
    const RAW_TRANSIENT_DETAIL: &str = "Kind: Command failed: Error code 112 (WriteConflict): \
        Caused by :: Write conflict during plan execution on hfs.search_index \
        idx_search_resource, labels: {\"TransientTransactionError\"}, server response: Some(..)";

    /// #1586: a transaction the backend kept aborting after re-running it is a
    /// retryable `503 transient` — the request was fine and nothing was
    /// applied — never the `400 processing` ("do not resubmit unchanged") it
    /// used to be. The raw driver detail stays out of the body, and there is no
    /// entry index: the conflict is not any one entry's fault.
    #[test]
    fn transient_transaction_maps_to_503_transient_with_a_sanitised_message() {
        let (status, code, message) =
            transaction_error_response_parts(&TransactionError::Transient {
                attempts: 3,
                reason: RAW_TRANSIENT_DETAIL.to_string(),
            });

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(code, "transient");
        for leak in [
            "112",
            "WriteConflict",
            "search_index",
            "idx_",
            "labels",
            "mongo",
        ] {
            assert!(
                !message.contains(leak),
                "503 body leaked {leak:?}: {message}"
            );
        }
        assert!(!message.contains("entry"), "no entry index: {message}");
        assert!(
            message.contains("no entries were applied"),
            "must say nothing was written: {message}"
        );
        assert!(message.contains("Retry"), "must be actionable: {message}");
        // A `\` line continuation inside the literal swallows the newline *and*
        // the next line's indentation; without it the indentation lands in the
        // client message as a run of spaces.
        assert!(
            !message.contains("  "),
            "message holds a run of spaces: {message:?}"
        );
        // Neutral: the server aborted it; the client's request and the other
        // writers are not blamed.
        assert!(!message.contains("concurrent"), "{message}");
        assert!(message.contains("after 3 attempts,"), "{message}");
    }

    /// One attempt (the retry budget left no room for a second) reads as
    /// "1 attempt", not "1 attempts".
    #[test]
    fn transient_transaction_message_uses_the_singular_for_one_attempt() {
        let (_, _, message) = transaction_error_response_parts(&TransactionError::Transient {
            attempts: 1,
            reason: RAW_TRANSIENT_DETAIL.to_string(),
        });
        assert!(message.contains("after 1 attempt,"), "{message}");
        assert!(!message.contains("1 attempts"), "{message}");
        assert!(!message.contains("  "), "{message:?}");
    }

    /// The bundle path builds its response directly (not through
    /// `RestError::into_response`), so the `503` must set `Retry-After` itself,
    /// the same delta-seconds every other 503 carries (#286).
    #[tokio::test]
    async fn transient_transaction_response_carries_retry_after_and_a_clean_body() {
        let response = transaction_error_to_response(TransactionError::Transient {
            attempts: 3,
            reason: RAW_TRANSIENT_DETAIL.to_string(),
        })
        .expect("response");

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let retry_after = response
            .headers()
            .get(axum::http::header::RETRY_AFTER)
            .expect("503 must carry Retry-After")
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(
            retry_after,
            crate::error::SERVICE_UNAVAILABLE_RETRY_AFTER_SECS
        );

        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("response body");
        let body: Value = serde_json::from_slice(&bytes).expect("OperationOutcome JSON");
        assert_eq!(body["resourceType"], "OperationOutcome");
        assert_eq!(body["issue"][0]["code"], "transient");
        let text = body.to_string();
        assert!(
            !text.contains("WriteConflict"),
            "body leaked driver text: {text}"
        );
        assert!(
            !text.contains("search_index"),
            "body leaked driver text: {text}"
        );
    }

    /// Only the transient case earns a `Retry-After`: a plain rollback or a
    /// client error must not invite an immediate resubmit.
    #[tokio::test]
    async fn other_transaction_failures_carry_no_retry_after() {
        for err in [
            TransactionError::BundleError {
                index: 0,
                message: "boom".to_string(),
            },
            TransactionError::RolledBack {
                reason: "x".to_string(),
            },
            TransactionError::CommitOutcomeUnknown {
                reason: "x".to_string(),
            },
            TransactionError::TooLargeForCache {
                cause: TooLargeForCacheCause::WriteSetTooLarge,
                entries: 7412,
                reason: RAW_TOO_LARGE_DETAIL.into(),
            },
            TransactionError::TooLargeForCache {
                cause: TooLargeForCacheCause::LoneEviction,
                entries: 7412,
                reason: RAW_LONE_EVICTION_DETAIL.into(),
            },
            TransactionError::TooLargeForCache {
                cause: TooLargeForCacheCause::PayloadOverLimit {
                    payload_bytes: 61_234_567,
                    limit_bytes: 50_000_000,
                },
                entries: 7412,
                reason: RAW_PAYLOAD_REFUSAL_DETAIL.into(),
            },
        ] {
            let response = transaction_error_to_response(err).expect("response");
            assert!(
                response
                    .headers()
                    .get(axum::http::header::RETRY_AFTER)
                    .is_none()
            );
        }
    }

    /// The raw detail of a Bundle too large for the WiredTiger cache, as the
    /// benchmark log showed it (#1837).
    const RAW_TOO_LARGE_DETAIL: &str = "Entry 6959 processing failed: internal error in mongodb: \
        Failed to insert search index entries: Kind: An error occurred when trying to execute \
        an insert_many operation: InsertManyError { write_errors: Some([IndexedWriteError { \
        index: 0, code: 388, code_name: None, message: \"WiredTigerRecordStore::insertRecord \
        -31800: transaction is too large and will not fit in the storage engine cache\", \
        details: None }]) }";

    /// The raw detail of a lone Bundle rolled back for eviction (#1895), as
    /// `lone_eviction_failure` words it around a 112 on an entry write.
    const RAW_LONE_EVICTION_DETAIL: &str = "Entry 6959 rolled back for eviction while the Bundle \
        ran alone; not replayed: Entry processing failed: internal error in mongodb: Failed to \
        insert search index entries: Kind: Command failed: Error code 112 (WriteConflict): \
        Caused by :: WiredTigerRecordStore::insertRecord -31800: oldest pinned transaction ID \
        rolled back for eviction :: Please retry your operation or multi-document transaction.";

    /// The raw detail of a Bundle refused before admission for its payload
    /// (#2351), as `PayloadLimitRefusal::into_error` words it. Log-only.
    const RAW_PAYLOAD_REFUSAL_DETAIL: &str = "Refused before admission: the Bundle's create and \
        update entries carry 61234567 bytes of resource payload (BSON), over the configured \
        limit of 50000000 bytes; no session or transaction was started";

    /// #1837, wording kept on purpose by #1993: a 388 (`WriteSetTooLarge`) is a
    /// `500 too-costly`, not the `400 processing` echoing driver text it used
    /// to be. The message names the cache, the entry count and every remedy
    /// (`$bulk-submit` and the split with client-assigned ids, since #2350),
    /// carries none of the driver detail, and still says an unchanged resubmit
    /// fails the same way: mongod sends 388 only when the Bundle's own write
    /// set holds most of the cache's dirty bytes.
    #[test]
    fn too_large_for_cache_maps_to_500_too_costly_naming_the_cache_and_the_entry_count() {
        let (status, code, message) =
            transaction_error_response_parts(&TransactionError::TooLargeForCache {
                cause: TooLargeForCacheCause::WriteSetTooLarge,
                entries: 7412,
                reason: RAW_TOO_LARGE_DETAIL.to_string(),
            });

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(code, "too-costly");
        assert_eq!(
            message,
            "The transaction Bundle is too large for the server's MongoDB WiredTiger cache: the \
             uncommitted writes of its 7412 entries do not fit, so the transaction was rolled \
             back and no entries were applied. Resubmitting it unchanged will fail the same way. \
             Split it into smaller transaction Bundles (create the resources with PUT and \
             client-assigned ids so that references between the Bundles resolve), load the \
             resources with $bulk-submit if this server enables it, or ask the server operator \
             to raise the cache size (--wiredTigerCacheSizeGB)."
        );
        for needle in [
            "WiredTiger",
            "--wiredTigerCacheSizeGB",
            "7412 entries",
            "no entries were applied",
            "Split",
            "$bulk-submit",
            "if this server enables it",
            "PUT",
            "client-assigned ids",
        ] {
            assert!(message.contains(needle), "missing {needle:?}: {message}");
        }
        for leak in [
            "388",
            "-31800",
            "insertRecord",
            "InsertMany",
            "IndexedWriteError",
            "search index",
            "search_index",
            "Entry 6959",
        ] {
            assert!(
                !message.contains(leak),
                "400 body leaked {leak:?}: {message}"
            );
        }
        assert!(
            !message.contains("Retry the request"),
            "an unchanged resubmit fails the same way: {message}"
        );
        assert!(
            !message.contains("  "),
            "message holds a run of spaces: {message:?}"
        );
    }

    /// #1993: a lone eviction rollback (#1895) is the same `500 too-costly`
    /// with the same remedies, but its text must not promise that an unchanged
    /// resubmit fails: the admission gate bounds only this server's transaction
    /// Bundles, and other writes share the cache.
    #[test]
    fn too_large_for_cache_after_a_lone_eviction_does_not_claim_a_resubmit_will_fail() {
        let (status, code, message) =
            transaction_error_response_parts(&TransactionError::TooLargeForCache {
                cause: TooLargeForCacheCause::LoneEviction,
                entries: 7412,
                reason: RAW_LONE_EVICTION_DETAIL.to_string(),
            });

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(code, "too-costly");
        assert_eq!(
            message,
            "The transaction Bundle did not fit in the server's MongoDB WiredTiger cache: the \
             cache ran out of room for the uncommitted writes of its 7412 entries while it was \
             the only transaction Bundle this server was running, so the transaction was rolled \
             back and no entries were applied. Resubmitting it unchanged is unlikely to \
             succeed, though it may if the cache is less busy. Split it into smaller \
             transaction Bundles (create the resources with PUT and client-assigned ids so \
             that references between the Bundles resolve), load the resources with \
             $bulk-submit if this server enables it, or ask the server operator to raise the \
             cache size (--wiredTigerCacheSizeGB)."
        );
        for needle in [
            "WiredTiger",
            "--wiredTigerCacheSizeGB",
            "7412 entries",
            "no entries were applied",
            "Split",
            "the only transaction Bundle this server was running",
            "unlikely to succeed",
            "less busy",
            "$bulk-submit",
            "if this server enables it",
            "PUT",
            "client-assigned ids",
        ] {
            assert!(message.contains(needle), "missing {needle:?}: {message}");
        }
        for claim in [
            "fail the same way",
            "will fail",
            "is too large",
            "Retry the request",
        ] {
            assert!(!message.contains(claim), "claims {claim:?}: {message}");
        }
        for leak in [
            "112",
            "365",
            "WriteConflict",
            "TemporarilyUnavailable",
            "-31800",
            "insertRecord",
            "eviction",
            "oldest pinned",
            "Entry 6959",
            "ran alone",
            "not replayed",
            "search index",
            "Please retry",
            "admission",
        ] {
            assert!(!message.contains(leak), "leaked {leak:?}: {message}");
        }
        assert!(
            !message.contains("  "),
            "message holds a run of spaces: {message:?}"
        );

        // The two causes are worded apart on purpose: only 388 promises a
        // failure.
        let (_, _, write_set) =
            transaction_error_response_parts(&TransactionError::TooLargeForCache {
                cause: TooLargeForCacheCause::WriteSetTooLarge,
                entries: 7412,
                reason: RAW_TOO_LARGE_DETAIL.to_string(),
            });
        assert_ne!(message, write_set);
        assert!(
            write_set.contains("Resubmitting it unchanged will fail the same way."),
            "{write_set}"
        );
    }

    /// #2351: a Bundle refused before it ran for its payload is the same
    /// `500 too-costly`, but nothing ran: the text says no transaction was
    /// started and nothing was applied, never "rolled back", names the payload
    /// and the limit, and leaves the log-only detail out.
    #[test]
    fn too_large_for_cache_over_the_payload_limit_says_nothing_ran() {
        let (status, code, message) =
            transaction_error_response_parts(&TransactionError::TooLargeForCache {
                cause: TooLargeForCacheCause::PayloadOverLimit {
                    payload_bytes: 61_234_567,
                    limit_bytes: 50_000_000,
                },
                entries: 7412,
                reason: RAW_PAYLOAD_REFUSAL_DETAIL.to_string(),
            });

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(code, "too-costly");
        assert_eq!(
            message,
            "The transaction Bundle of 7412 entries was refused before it ran: the resources it \
             would create or update come to 61234567 bytes once encoded for storage, over this \
             server's limit of 50000000 bytes for one transaction Bundle, set to keep a Bundle \
             within the server's MongoDB WiredTiger cache. No transaction was started and no \
             entries were applied. Resubmitting it unchanged will be refused the same way. Split \
             it into smaller transaction Bundles, load the resources with $bulk-submit if this \
             server enables it, or ask the server operator to raise the cache size \
             (--wiredTigerCacheSizeGB) and this limit."
        );
        for needle in [
            "7412 entries",
            "61234567 bytes once encoded for storage",
            "50000000 bytes",
            "refused before it ran",
            "No transaction was started",
            "no entries were applied",
            "$bulk-submit",
            "Split",
            "--wiredTigerCacheSizeGB",
        ] {
            assert!(message.contains(needle), "missing {needle:?}: {message}");
        }
        for claim in [
            "rolled back",
            "Retry the request",
            "admission",
            "Refused before admission",
            "HFS_MONGODB",
            "BSON",
            "as stored",
        ] {
            assert!(!message.contains(claim), "says {claim:?}: {message}");
        }
        assert!(
            !message.contains("  "),
            "message holds a run of spaces: {message:?}"
        );
    }

    /// One entry reads as "1 entry", not "1 entries", whatever the cause.
    #[test]
    fn too_large_for_cache_message_uses_the_singular_for_one_entry() {
        for cause in [
            TooLargeForCacheCause::WriteSetTooLarge,
            TooLargeForCacheCause::LoneEviction,
            TooLargeForCacheCause::PayloadOverLimit {
                payload_bytes: 10,
                limit_bytes: 5,
            },
        ] {
            let (_, _, message) =
                transaction_error_response_parts(&TransactionError::TooLargeForCache {
                    cause,
                    entries: 1,
                    reason: RAW_TOO_LARGE_DETAIL.to_string(),
                });
            assert!(message.contains("1 entry "), "{cause:?}: {message}");
            assert!(!message.contains("1 entries"), "{cause:?}: {message}");
            assert!(!message.contains("  "), "{cause:?}: {message:?}");
        }
    }

    /// The Bundle path builds its response directly: a `500 too-costly` with no
    /// `Retry-After` for either cause (a retry would meet a cache that is full
    /// of the same kind of writes) and a clean body.
    #[tokio::test]
    async fn too_large_for_cache_response_is_a_500_with_a_clean_body() {
        for (cause, reason) in [
            (
                TooLargeForCacheCause::WriteSetTooLarge,
                RAW_TOO_LARGE_DETAIL,
            ),
            (
                TooLargeForCacheCause::LoneEviction,
                RAW_LONE_EVICTION_DETAIL,
            ),
            (
                TooLargeForCacheCause::PayloadOverLimit {
                    payload_bytes: 61_234_567,
                    limit_bytes: 50_000_000,
                },
                RAW_PAYLOAD_REFUSAL_DETAIL,
            ),
        ] {
            let response = transaction_error_to_response(TransactionError::TooLargeForCache {
                cause,
                entries: 7412,
                reason: reason.to_string(),
            })
            .expect("response");

            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert!(
                response
                    .headers()
                    .get(axum::http::header::RETRY_AFTER)
                    .is_none(),
                "a capacity limit gets no Retry-After, whatever its cause ({cause:?})"
            );

            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("response body");
            let body: Value = serde_json::from_slice(&bytes).expect("OperationOutcome JSON");
            assert_eq!(body["resourceType"], "OperationOutcome");
            assert_eq!(body["issue"][0]["code"], "too-costly");
            let text = body.to_string();
            for leak in [
                "388",
                "-31800",
                "InsertMany",
                "112",
                "WriteConflict",
                "eviction",
                "ran alone",
            ] {
                assert!(
                    !text.contains(leak),
                    "{cause:?} body leaked {leak:?}: {text}"
                );
            }
        }
    }

    /// #1586: when the commit's outcome could not be learned the bundle may
    /// have been applied, so the response must not claim it was rolled back (the
    /// `RolledBack` text it used to get) — and must not invite a blind resubmit,
    /// which could apply every entry twice.
    #[test]
    fn unknown_commit_outcome_maps_to_500_with_an_honest_message() {
        let (status, code, message) =
            transaction_error_response_parts(&TransactionError::CommitOutcomeUnknown {
                reason: RAW_TRANSIENT_DETAIL.to_string(),
            });

        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(code, "exception");
        assert!(message.contains("unknown"), "must say so: {message}");
        assert!(
            message.contains("Verify"),
            "must tell the client what to do: {message}"
        );
        assert!(
            !message.contains("  "),
            "message holds a run of spaces: {message:?}"
        );
        assert!(
            !message.to_lowercase().contains("rolled back"),
            "the commit may have applied: {message}"
        );
        for leak in ["112", "WriteConflict", "search_index", "labels", "mongo"] {
            assert!(
                !message.contains(leak),
                "500 body leaked {leak:?}: {message}"
            );
        }
    }

    /// The authority refusal of a transaction PATCH candidate fails the
    /// candidate and is kept, so the bundle can answer with it (#3020).
    #[cfg(feature = "subscriptions")]
    #[tokio::test]
    async fn patch_validator_keeps_the_authority_refusal_of_a_judged_candidate() {
        let validation = crate::validation::ValidationService::new();
        let judged = std::sync::Mutex::new(Vec::new());
        let refuse = |resource_type: &str, candidate: &Value| -> RestResult<()> {
            judged
                .lock()
                .unwrap()
                .push((resource_type.to_string(), candidate.clone()));
            Err(RestError::Forbidden {
                message: "no Search grant on Encounter".to_string(),
            })
        };
        let validator = RestPatchValidator {
            validation: &validation,
            default_fhir_version: FhirVersion::default(),
            authority: &refuse,
            principal: None,
            authority_refusal: std::sync::Mutex::new(None),
            references: None,
        };
        let tenant = helios_persistence::tenant::TenantContext::system();
        let candidate = serde_json::json!({"resourceType": "Subscription", "id": "s1"});

        for resource_type in ["Subscription", "SubscriptionTopic", "Basic"] {
            let outcome = validator
                .validate_patch_candidate(
                    &tenant,
                    FhirVersion::default(),
                    resource_type,
                    &candidate,
                )
                .await
                .expect_err("a refused candidate is not stored");
            assert_eq!(outcome["resourceType"], "OperationOutcome", "{outcome}");
            assert!(
                matches!(
                    validator.take_authority_refusal(),
                    Some(RestError::Forbidden { message }) if message.contains("Encounter")
                ),
                "{resource_type}"
            );
            assert!(validator.take_authority_refusal().is_none());
        }
        let judged = judged.lock().unwrap();
        assert_eq!(judged.len(), 3);
        assert!(judged.iter().all(|(_, seen)| seen == &candidate));
    }

    /// An admitted candidate, and a candidate of a type that is not judged,
    /// leave no refusal behind.
    #[cfg(feature = "subscriptions")]
    #[tokio::test]
    async fn patch_validator_keeps_no_refusal_for_an_admitted_or_unjudged_candidate() {
        let validation = crate::validation::ValidationService::new();
        let tenant = helios_persistence::tenant::TenantContext::system();

        let admit = |_: &str, _: &Value| -> RestResult<()> { Ok(()) };
        let validator = RestPatchValidator {
            validation: &validation,
            default_fhir_version: FhirVersion::default(),
            authority: &admit,
            principal: None,
            authority_refusal: std::sync::Mutex::new(None),
            references: None,
        };
        validator
            .validate_patch_candidate(
                &tenant,
                FhirVersion::default(),
                "Subscription",
                &serde_json::json!({"resourceType": "Subscription", "id": "s1"}),
            )
            .await
            .expect("an admitted candidate passes");
        assert!(validator.take_authority_refusal().is_none());

        let refuse = |_: &str, _: &Value| -> RestResult<()> {
            Err(RestError::Forbidden {
                message: "not consulted".to_string(),
            })
        };
        let validator = RestPatchValidator {
            validation: &validation,
            default_fhir_version: FhirVersion::default(),
            authority: &refuse,
            principal: None,
            authority_refusal: std::sync::Mutex::new(None),
            references: None,
        };
        validator
            .validate_patch_candidate(
                &tenant,
                FhirVersion::default(),
                "Patient",
                &serde_json::json!({"resourceType": "Patient", "id": "p1"}),
            )
            .await
            .expect("a Patient is not judged");
        assert!(validator.take_authority_refusal().is_none());
    }

    /// #2020 review: prove the admission gate actually gates. With the only
    /// permit held from outside, a large Bundle must stay parked (and a small
    /// one must not), then complete once the permit is released.
    #[cfg(feature = "sqlite")]
    mod large_bundle_gate {
        use std::path::PathBuf;
        use std::sync::Arc;
        use std::time::Duration;

        use axum::Router;
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
        use tower::ServiceExt;

        use crate::config::{MultitenancyConfig, ServerConfig, TenantRoutingMode};
        use crate::handlers::batch::batch_handler;
        use crate::state::AppState;

        fn gated_router() -> (Router, Arc<tokio::sync::Semaphore>) {
            let data_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .and_then(|p| p.parent())
                .map(|p| p.join("data"))
                .unwrap_or_else(|| PathBuf::from("data"));
            let backend_config = SqliteBackendConfig {
                data_dir: Some(data_dir),
                ..Default::default()
            };
            let backend = SqliteBackend::with_config(":memory:", backend_config)
                .expect("Failed to create SQLite backend");
            backend.init_schema().expect("Failed to init schema");

            let config = ServerConfig {
                multitenancy: MultitenancyConfig {
                    routing_mode: TenantRoutingMode::HeaderOnly,
                    ..Default::default()
                },
                base_url: "http://localhost:8080".to_string(),
                default_tenant: "test-tenant".to_string(),
                large_bundle_concurrency: Some(1),
                ..ServerConfig::default()
            };
            let state = AppState::new(Arc::new(backend), config);
            let gate = Arc::clone(state.large_bundle_gate().expect("gate must be configured"));
            let router = Router::new()
                .route("/", axum::routing::post(batch_handler::<SqliteBackend>))
                .with_state(state);
            (router, gate)
        }

        fn bundle_request(id: &str, pad_past_gate_threshold: bool) -> Request<Body> {
            let bundle = serde_json::json!({
                "resourceType": "Bundle",
                "type": "transaction",
                "entry": [{
                    "resource": {"resourceType": "Patient", "id": id},
                    "request": {"method": "PUT", "url": format!("Patient/{id}")}
                }]
            });
            let mut body = serde_json::to_vec(&bundle).unwrap();
            if pad_past_gate_threshold {
                body.extend(std::iter::repeat_n(b' ', 9 * 1024 * 1024));
            }
            Request::builder()
                .method("POST")
                .uri("/")
                .header("content-type", "application/fhir+json")
                .header("x-tenant-id", "test-tenant")
                .body(Body::from(body))
                .unwrap()
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn held_permit_parks_large_bundles_and_releases_them() {
            let (router, gate) = gated_router();
            let permit = Arc::clone(&gate).acquire_owned().await.unwrap();

            let small = router
                .clone()
                .oneshot(bundle_request("small", false))
                .await
                .unwrap();
            assert_eq!(
                small.status(),
                StatusCode::OK,
                "a small Bundle must bypass the gate"
            );

            let mut parked = tokio::spawn(router.clone().oneshot(bundle_request("parked", true)));
            let elapsed = tokio::time::timeout(Duration::from_millis(300), &mut parked).await;
            assert!(
                elapsed.is_err(),
                "a large Bundle ran while the only permit was held"
            );

            drop(permit);
            let response = parked.await.unwrap().unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
    }
}
