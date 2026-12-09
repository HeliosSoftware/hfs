//! Batched `$bulk-submit` ingest for the MongoDB backend (#1000).
//!
//! # Why this module exists
//!
//! The per-entry path this replaces called [`ResourceStorage::read`],
//! [`ResourceStorage::create`] or [`ResourceStorage::update`], `record_change`
//! and `store_entry_result` once per NDJSON line. Each of those is at least one
//! round trip, and `create` alone is five — existence probe, resource insert,
//! history insert, search-index delete, search-index insert — plus a transaction
//! commit. Nine round trips per resource against a server answering in ~2 ms is
//! ~60 resources/s no matter how idle the server is, which is exactly what
//! #1000 measured: `mongod` at 32 % CPU with HFS idle.
//!
//! So the fix is not to make any single operation faster. It is to stop paying
//! per resource for what can be paid per batch: this module plans a whole batch
//! in memory, then writes it with a fixed, small number of commands — one `find`
//! to resolve what already exists, then one `insert` or `update` per collection
//! — however many entries the batch holds.
//!
//! # Durability shape
//!
//! The flush is a sequence of independent commands, not one transaction. That is
//! deliberate:
//!
//! * The path it replaces was not atomic across a batch either. It opened a
//!   *best-effort* per-resource transaction — none at all on a standalone
//!   `mongod` — and wrote the rollback log and the receipt outside it.
//! * Multi-document transactions need a replica set, and a 1 000-entry batch is
//!   tens of thousands of documents — past what one transaction should carry.
//!
//! What keeps a transient error from losing work is retry plus replay rules,
//! not atomicity (#1001). Every command runs through the bounded, cancel-aware
//! retry in [`super::retry`], and a retry never duplicates what an earlier
//! attempt landed:
//!
//! * `resources`: a duplicate id or an unmatched version guard on a retry is
//!   settled by re-reading the row — ours (same version, the batch's own
//!   `last_updated`, same content) is a success, anything else is still the
//!   conflict the per-entry path reported.
//! * `resource_history` and the rollback log: both have a unique key the batch
//!   minted itself, so a chunk that reports only duplicates on a retry has
//!   landed.
//! * `search_index` has no unique key, so a retry clears the batch's rows
//!   before re-inserting.
//! * Receipts are keyed by `(manifest, file_url, line)`: a batch inserts
//!   them, and any that already exist (a re-walked file, a retry after a lost
//!   acknowledgement) are upserted instead, so the end state is the upsert's.
//!
//! When a stage outlives its retries the batch does not take the file with it:
//! every entry gets a `processing-error` receipt (issue code `transient` when
//! the error was) and the next batch runs. Re-ingesting the file converges —
//! resources upsert by id and version guard, history and rollback rows dedupe
//! on their unique indexes. The commands are ordered so that is always true:
//! resources first, then history, the derived search index and the rollback
//! log — those three concurrently, since each has its own replay rule and
//! none reads another's rows — then the receipts, which land last so an
//! interrupted batch is re-processed rather than falsely reported done.
//!
//! # Where a batch spends its time
//!
//! With the search index written inline, extraction is CPU and the inserts
//! are server time, so the batch extracts on the backend's rayon prepare
//! pool (`HFS_MONGODB_REINDEX_PREPARE_THREADS`, shared with `$reindex`) and
//! keeps `HFS_MONGODB_BULK_INGEST_INDEX_CONCURRENCY` `insert` commands in
//! flight: one command at a time left `mongod` idle more than half the wall
//! (#945). Each resource is converted to BSON once, in planning, and that
//! document serves both the `resources` row and its history row.
//!
//! Nothing orders a batch against a tenant purge either (#2310).
//! `purge_tenant_data` deletes the tenant's manifests before anything else a
//! batch writes, and a batch reads its own manifest once more after its last
//! write. A manifest that is still there means every write of the batch ran
//! before the purge's deletes, which then remove it. A manifest that is gone
//! means the purge ran: the batch removes exactly what it wrote
//! ([`BatchWrites`]) and ends with `ManifestNotFound`, the error the next batch
//! of the file gets. The price is one `find` per batch, on the primary.
//! The submit worker is not told that a purged manifest's lease is lost until
//! the batches running for it on this instance have returned (see
//! `bulk_submit::ManifestWritesInFlight`), so it cannot drop a batch before its
//! check has run.
//!
//! # Working memory
//!
//! A batch is planned before any of it is written, so it holds the batch's
//! payloads several times over — the parsed entries, the rows the pre-read
//! found, the planned content, one `resource_history` document per version, and
//! the previous content each rollback record carries. The per-entry path already
//! buffered the entries themselves (`process_ndjson_stream` fills a
//! `Vec<NdjsonEntry>` before calling in), so this is a constant factor on top of
//! a batch that was always batch-sized; `HFS_BULK_SUBMIT_BATCH_SIZE` is the knob
//! if a corpus of very large resources makes that factor matter (#995).
//!
//! # Equivalence with the per-entry path
//!
//! Entries are planned in input order against an overlay carrying writes staged
//! earlier *in the same batch*, so a repeated id behaves as it did when each
//! entry ran on its own. Repeated ids are then coalesced into a single
//! `resources` write carrying the last version's content — the same end state
//! the per-entry path reached by overwriting the row once per entry — while
//! `resource_history`, the rollback log and the receipts still get one document
//! per entry.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use futures::stream::{StreamExt, TryStreamExt};
use helios_fhir::FhirVersion;
use mongodb::{
    Database,
    bson::{Bson, Document, doc, oid::ObjectId},
    error::ErrorKind,
};
use serde_json::Value;

use crate::core::ResourceStorage;
use crate::core::bulk_submit::CancelToken;
use crate::core::{
    BulkEntryResult, BulkProcessingOptions, NdjsonEntry, SubmissionChange, SubmissionId,
};
use crate::error::{
    BackendError, BulkSubmitError, ConcurrencyError, ResourceError, StorageError, StorageResult,
};
use crate::perf::{self, Phase};
use crate::tenant::{Operation, TenantContext};
use crate::types::StoredResource;

use super::MongoBackend;
use super::retry::{Attempted, BULK_INGEST_RETRY, exhausted, or_exhausted, retry_transient_with};
use super::storage::{
    SearchIndexDocuments, bson_to_chrono, chrono_to_bson, document_to_value,
    ensure_resource_identity, extract_created_at, extract_fhir_version, internal_error,
    next_version, value_to_document,
};

/// Receipt upserts per `update` command.
///
/// The server accepts 100 000 statements, but the command document is capped at
/// 16 MB and a receipt carries an `OperationOutcome` when the entry failed, so
/// the cap that binds is size. 500 keeps even an all-failed batch inside it with
/// room to spare, and any batch at or below that goes in a single command.
const UPDATE_STATEMENTS_PER_COMMAND: usize = 500;

/// Documents per `insert_many`.
///
/// `insert_many` splits oversized input itself, but a chunk here bounds how much
/// the driver serializes at once — a batch's `search_index` documents run to
/// ~21 per resource.
const INSERT_DOCS_PER_COMMAND: usize = 5_000;

/// Smallest `search_index` chunk the concurrent insert path sends: below this
/// a command's fixed cost outweighs the parallelism, so a small batch runs
/// fewer commands than the configured concurrency.
const MIN_INDEX_DOCS_PER_COMMAND: usize = 500;

/// What a batch does to one `(resource_type, id)`.
struct ResourcePlan {
    resource_type: String,
    id: String,
    /// `Some(v)`: the row existed at version `v` before the batch and the batch
    /// updates it. `None`: the batch creates the row.
    base_version: Option<String>,
    /// Version the stored row carries once the batch lands.
    version: String,
    /// Content the stored row carries once the batch lands.
    content: Value,
    created_at: DateTime<Utc>,
    last_updated: DateTime<Utc>,
    fhir_version: FhirVersion,
    /// `content` as BSON, converted once in planning; taken by the
    /// `resources` write (the history document already holds its own copy).
    payload: Option<Document>,
}

/// A resource row as the batch found it, projected to what planning needs.
struct ExistingResource {
    version_id: String,
    content: Value,
    created_at: DateTime<Utc>,
    fhir_version: FhirVersion,
    is_deleted: bool,
}

/// The whole batch, resolved but not yet written.
struct PlannedBatch {
    results: Vec<BulkEntryResult>,
    plans: Vec<ResourcePlan>,
    /// Index extraction shared by each resource write and its later index write.
    search_documents: Vec<SearchIndexDocuments>,
    /// `(plan index, history document)` — one per written version.
    history: Vec<(usize, Document)>,
    /// `(plan index, result index, change)` — one per entry that wrote.
    changes: Vec<(usize, usize, SubmissionChange)>,
    /// Plans the `resources` stage could not apply, with the diagnostics
    /// their entries' receipts carry. Empty until that stage has run.
    failed: HashMap<usize, String>,
    error_count: u32,
    aborted_on_max_errors: bool,
}

/// What a batch has written so far, kept outside the batch's result so that it
/// survives a stage that failed after earlier stages landed (the plan is gone
/// by then). When the manifest check at the end of the batch finds the manifest
/// gone (a tenant purge ran, #2310), this is all the batch removes, so it
/// names rows by what the batch itself minted and nothing else:
///
/// * `resources`: only the rows the batch created, by id and by the batch's
///   own `last_updated`. An update the purge outran matched nothing and wrote
///   nothing.
/// * `resource_history`: every version the batch wrote, by id and the same
///   `last_updated`. An update can land before the purge and its history after.
/// * `search_index` and `search_index_contained`: the `_id`s the batch assigned
///   to its rows before inserting them.
/// * `bulk_submission_changes` and `bulk_entry_results`: the manifest's rows.
///   The manifest is gone, so no other writer owns them, and its id is a UUID
///   minted by the server.
///
/// Another tenant's rows, and rows of a resource that still exists under a
/// newer write, match none of these.
#[derive(Default)]
struct BatchWrites {
    /// Ids of the resources the batch creates, per resource type.
    created: HashMap<String, Vec<Bson>>,
    /// Ids of every resource the batch plans a version of, per resource type.
    written: HashMap<String, Vec<Bson>>,
    /// The `last_updated` values of the batch's plans. `plan_batch` mints one,
    /// the list does not depend on that.
    stamps: Vec<Bson>,
    /// `_id`s of the `search_index` documents the batch inserts.
    own_rows: Vec<Bson>,
    /// `_id`s of the `search_index_contained` documents the batch inserts.
    contained_rows: Vec<Bson>,
}

impl BatchWrites {
    /// Records what the plan is about to write, before any of it is.
    fn record_plans(&mut self, plans: &[ResourcePlan]) {
        for plan in plans {
            let id = Bson::from(plan.id.as_str());
            if plan.base_version.is_none() {
                self.created
                    .entry(plan.resource_type.clone())
                    .or_default()
                    .push(id.clone());
            }
            self.written
                .entry(plan.resource_type.clone())
                .or_default()
                .push(id);
            let stamp = Bson::DateTime(chrono_to_bson(plan.last_updated));
            if !self.stamps.contains(&stamp) {
                self.stamps.push(stamp);
            }
        }
    }
}

/// Ids per `delete` of a batch's undo.
const UNDO_IDS_PER_COMMAND: usize = 1_000;

/// Outcome of ingesting one batch.
pub(super) struct BatchOutcome {
    /// One result per entry, in input order.
    pub results: Vec<BulkEntryResult>,
    /// The resources the batch wrote, exactly as stored, in plan (first-seen
    /// input) order — only when some batch observer asked for them
    /// ([`BulkProcessingOptions::wants_committed_resources`]); empty
    /// otherwise, and empty when the flush failed.
    pub resources: Vec<StoredResource>,
    /// How many of them are errors.
    pub error_count: u32,
    /// The batch stopped early because `max_errors` was reached with
    /// `continue_on_error` off. Everything planned before that point was still
    /// written, exactly as the per-entry path left it.
    pub aborted_on_max_errors: bool,
}

impl MongoBackend {
    /// Ingests one batch of NDJSON entries in a fixed number of commands.
    ///
    /// See the [module docs](self) for the write order, the retry rules and
    /// why the batch is not one transaction.
    ///
    /// A flush that fails after its retries does not fail the batch: every
    /// entry gets a `processing-error` receipt naming the stage and the error,
    /// the manifest's counters charge them, and the file continues with its
    /// next batch. Only the receipt write itself still propagates — with it
    /// gone there is nothing left to record into.
    ///
    /// The last thing a batch does is read its manifest again (#2310). A tenant
    /// purge deletes the manifests before the rest of the tenant, so a manifest
    /// that is still there proves the purge's later deletes will remove what the
    /// batch wrote, and a manifest that is gone sends the batch to remove it
    /// itself ([`Self::undo_batch`]) and end with `ManifestNotFound`.
    pub(super) async fn ingest_batch(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        entries: &[NdjsonEntry],
        options: &BulkProcessingOptions,
    ) -> StorageResult<BatchOutcome> {
        let db = self.get_database().await?;

        let mut writes = BatchWrites::default();
        let (results, resources, error_count, aborted_on_max_errors) = match self
            .write_batch(
                &db,
                tenant,
                submission_id,
                manifest_id,
                entries,
                options,
                &mut writes,
            )
            .await
        {
            Ok(planned) => {
                let resources = if options.wants_committed_resources() {
                    committed_resources(tenant, planned.plans, &planned.failed)
                } else {
                    Vec::new()
                };
                (
                    planned.results,
                    resources,
                    planned.error_count,
                    planned.aborted_on_max_errors,
                )
            }
            Err(err) => {
                tracing::warn!(
                    manifest_id,
                    entries = entries.len(),
                    "batch flush failed; recording every entry as processing-error: {err}"
                );
                (
                    all_failed(entries, &err),
                    Vec::new(),
                    entries.len() as u32,
                    false,
                )
            }
        };

        // A SearchParameter write may change a tenant's overlay. The per-entry
        // path reloaded the cache once per such resource; once per batch is the
        // same invalidation for a fraction of the reloads. The `resources` stage
        // can commit before a later stage fails, and the plan is gone on error,
        // so decide from the input entries, and reload before a failed receipt
        // write can return early. A batch that wrote nothing reloads harmlessly.
        if entries
            .iter()
            .any(|entry| entry.resource_type == "SearchParameter")
            && let Err(e) = self
                .reload_stored_cache_for_tenant(tenant.tenant_id().as_str())
                .await
        {
            tracing::warn!("SearchParameter cache reload failed: {e}");
        }

        let receipts = {
            let _span = perf::span(Phase::BookkeepingResult);
            self.write_entry_results(&db, tenant, submission_id, manifest_id, options, &results)
                .await
        };

        // Held back until the manifest check: a batch whose manifest is gone
        // must undo its writes whether or not its receipts landed.
        if !entries.is_empty()
            && !self
                .manifest_exists(&db, tenant, submission_id, manifest_id)
                .await?
        {
            tracing::warn!(
                manifest_id,
                entries = entries.len(),
                "the manifest is gone (its tenant or submission was purged); removing what this batch wrote"
            );
            self.undo_batch(&db, tenant, submission_id, manifest_id, &writes)
                .await?;
            return Err(StorageError::BulkSubmit(
                BulkSubmitError::ManifestNotFound {
                    submission_id: submission_id.submission_id.clone(),
                    manifest_id: manifest_id.to_string(),
                },
            ));
        }
        receipts?;

        Ok(BatchOutcome {
            results,
            resources,
            error_count,
            aborted_on_max_errors,
        })
    }

    /// Everything from the pre-read through the rollback log. Fails as a whole
    /// when a stage exhausts its retries; [`Self::ingest_batch`] turns that
    /// into receipts.
    #[allow(clippy::too_many_arguments)]
    async fn write_batch(
        &self,
        db: &Database,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        entries: &[NdjsonEntry],
        options: &BulkProcessingOptions,
        writes: &mut BatchWrites,
    ) -> StorageResult<PlannedBatch> {
        let tenant_id = tenant.tenant_id().as_str();
        let cancel = options.cancel.as_ref();

        let existing = {
            let _span = perf::span(Phase::EntryRead);
            self.load_existing(db, tenant_id, entries, cancel).await?
        };
        let mut planned = {
            let _span = perf::span(Phase::Serialize);
            self.plan_batch(tenant, manifest_id, entries, &existing, options)?
        };
        writes.record_plans(&planned.plans);

        let failed = {
            let _span = perf::span(Phase::ResourceInsert);
            self.write_resources(db, tenant_id, &mut planned, cancel)
                .await?
        };

        // History, the search index and the rollback log depend only on which
        // `resources` writes landed, never on one another, and each has its
        // own replay rule (module docs), so they go out together. The first
        // failure in the order they used to run in is the one reported.
        let history_documents: Vec<Document> = std::mem::take(&mut planned.history)
            .into_iter()
            .filter(|(plan_idx, _)| !failed.contains_key(plan_idx))
            .map(|(_, document)| document)
            .collect();
        let change_documents = self.change_documents(tenant, submission_id, &planned, &failed)?;
        let history = async {
            let _span = perf::span(Phase::HistoryInsert);
            insert_documents(
                db,
                MongoBackend::RESOURCE_HISTORY_COLLECTION,
                history_documents,
                "insert batch resource history",
                cancel,
            )
            .await
        };
        // The index stage takes the plan's extracted documents (and records
        // the row ids it assigns for the purge undo); the other two stages
        // already own what they write, so nothing else borrows `planned`.
        let index = async {
            let _span = perf::span(Phase::Index);
            self.write_search_index(db, tenant_id, &mut planned, &failed, options, writes)
                .await
        };
        let changes = async {
            let _span = perf::span(Phase::BookkeepingChange);
            insert_documents(
                db,
                super::bulk_submit::CHANGES_COLLECTION,
                change_documents,
                "insert batch rollback log",
                cancel,
            )
            .await
        };
        let (history, index, changes) = futures::future::join3(history, index, changes).await;
        history?;
        index?;
        changes?;

        // A resource the batch could not write takes its entry's result down
        // with it: the per-entry path reported the same failure per entry, and
        // its history, index, rollback and receipt rows were never written.
        for (plan_idx, result_idx, _) in &planned.changes {
            if let Some(diagnostics) = failed.get(plan_idx) {
                let plan = &planned.plans[*plan_idx];
                planned.results[*result_idx] = BulkEntryResult::processing_error(
                    planned.results[*result_idx].line_number,
                    &plan.resource_type,
                    serde_json::json!({
                        "resourceType": "OperationOutcome",
                        "issue": [{
                            "severity": "error",
                            "code": "exception",
                            "diagnostics": diagnostics
                        }]
                    }),
                );
                planned.error_count += 1;
            }
        }

        planned.failed = failed;
        Ok(planned)
    }

    /// Resolves in one `find` per resource type which of the batch's ids already
    /// have a row. Replaces two round trips per entry: the `read` the per-entry
    /// path made to decide create-vs-update, and the existence probe `create`
    /// made again for the same id.
    async fn load_existing(
        &self,
        db: &Database,
        tenant_id: &str,
        entries: &[NdjsonEntry],
        cancel: Option<&CancelToken>,
    ) -> StorageResult<HashMap<(String, String), ExistingResource>> {
        let mut ids_by_type: HashMap<&str, HashSet<&str>> = HashMap::new();
        for entry in entries {
            if let Some(id) = entry.resource_id.as_deref() {
                ids_by_type
                    .entry(entry.resource_type.as_str())
                    .or_default()
                    .insert(id);
            }
        }
        if ids_by_type.is_empty() {
            return Ok(HashMap::new());
        }

        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let mut found = HashMap::new();
        for (resource_type, ids) in ids_by_type {
            let ids: Vec<Bson> = ids.into_iter().map(Bson::from).collect();
            let filter = doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "id": { "$in": ids },
            };
            let rows: Vec<Document> = or_exhausted(
                "resolve batch ids",
                retry_transient_with(&BULK_INGEST_RETRY, cancel, "resolve batch ids", || async {
                    resources.find(filter.clone()).await?.try_collect().await
                })
                .await,
            )?;

            let now = Utc::now();
            for document in rows {
                let (Ok(id), Ok(version_id)) =
                    (document.get_str("id"), document.get_str("version_id"))
                else {
                    continue;
                };
                let (id, version_id) = (id.to_string(), version_id.to_string());
                let content = match document.get_document("data") {
                    Ok(payload) => document_to_value(payload)?,
                    Err(_) => Value::Null,
                };
                found.insert(
                    (resource_type.to_string(), id),
                    ExistingResource {
                        version_id,
                        content,
                        created_at: extract_created_at(&document, now),
                        fhir_version: extract_fhir_version(
                            &document,
                            FhirVersion::default_enabled(),
                        ),
                        is_deleted: document.get_bool("is_deleted").unwrap_or(false),
                    },
                );
            }
        }
        Ok(found)
    }

    /// Decides every entry's outcome without touching the database.
    fn plan_batch(
        &self,
        tenant: &TenantContext,
        manifest_id: &str,
        entries: &[NdjsonEntry],
        existing: &HashMap<(String, String), ExistingResource>,
        options: &BulkProcessingOptions,
    ) -> StorageResult<PlannedBatch> {
        let mut planned = PlannedBatch {
            results: Vec::with_capacity(entries.len()),
            plans: Vec::new(),
            search_documents: Vec::new(),
            history: Vec::new(),
            changes: Vec::new(),
            failed: HashMap::new(),
            error_count: 0,
            aborted_on_max_errors: false,
        };
        /// The row's state as an entry sees it: a write staged earlier in the
        /// batch wins over what the pre-read found.
        enum Seen {
            Staged(usize),
            Stored,
            Absent,
        }
        // Ids this batch has already staged a write for.
        let mut plan_for: HashMap<(String, String), usize> = HashMap::new();
        let tenant_id = tenant.tenant_id().as_str();
        // Minted at the precision the rows are stored at, so a resource handed
        // to a batch observer is what a read-back would return.
        let now = bson_to_chrono(&chrono_to_bson(Utc::now()));

        for entry in entries {
            if options.max_errors > 0 && planned.error_count >= options.max_errors {
                if !options.continue_on_error {
                    planned.aborted_on_max_errors = true;
                    break;
                }
                planned.results.push(BulkEntryResult::skipped(
                    entry.line_number,
                    &entry.resource_type,
                    "max errors exceeded",
                ));
                continue;
            }

            if let Some(resource_type) = entry.resource.get("resourceType").and_then(|v| v.as_str())
                && resource_type != entry.resource_type
            {
                planned.results.push(BulkEntryResult::validation_error(
                    entry.line_number,
                    &entry.resource_type,
                    serde_json::json!({
                        "resourceType": "OperationOutcome",
                        "issue": [{
                            "severity": "error",
                            "code": "invalid",
                            "diagnostics": format!(
                                "resourceType mismatch: entry={}, payload={}",
                                entry.resource_type, resource_type
                            )
                        }]
                    }),
                ));
                planned.error_count += 1;
                continue;
            }

            let key = entry
                .resource_id
                .as_deref()
                .map(|id| (entry.resource_type.clone(), id.to_string()));

            let seen = match key.as_ref().and_then(|k| plan_for.get(k)) {
                Some(idx) => Seen::Staged(*idx),
                None => match key.as_ref().and_then(|k| existing.get(k)) {
                    // A tombstoned row is not an update target, and `create`
                    // refuses it too: its existence probe does not filter
                    // `is_deleted`, so it reports AlreadyExists. Reproduced so a
                    // re-import of a deleted resource fails as it does today.
                    Some(row) if row.is_deleted => {
                        planned.results.push(BulkEntryResult::processing_error(
                            entry.line_number,
                            &entry.resource_type,
                            serde_json::json!({
                                "resourceType": "OperationOutcome",
                                "issue": [{
                                    "severity": "error",
                                    "code": "exception",
                                    "diagnostics": StorageError::Resource(
                                        ResourceError::AlreadyExists {
                                            resource_type: entry.resource_type.clone(),
                                            id: entry.resource_id.clone().unwrap_or_default(),
                                        },
                                    ).to_string()
                                }]
                            }),
                        ));
                        planned.error_count += 1;
                        continue;
                    }
                    Some(_) => Seen::Stored,
                    None => Seen::Absent,
                },
            };

            let is_update = !matches!(seen, Seen::Absent);
            if is_update && !options.allow_updates {
                planned.results.push(BulkEntryResult::skipped(
                    entry.line_number,
                    &entry.resource_type,
                    "updates not allowed",
                ));
                continue;
            }

            let operation = if is_update {
                Operation::Update
            } else {
                Operation::Create
            };
            if let Err(e) = tenant.check_permission(operation, &entry.resource_type) {
                planned.results.push(BulkEntryResult::processing_error(
                    entry.line_number,
                    &entry.resource_type,
                    serde_json::json!({
                        "resourceType": "OperationOutcome",
                        "issue": [{
                            "severity": "error",
                            "code": "exception",
                            "diagnostics": e.to_string()
                        }]
                    }),
                ));
                planned.error_count += 1;
                continue;
            }

            let result_idx = planned.results.len();
            let (plan_idx, change, created) = match seen {
                Seen::Staged(plan_idx) => {
                    let (resource_type, id, previous_version, previous_content) = {
                        let plan = &planned.plans[plan_idx];
                        (
                            plan.resource_type.clone(),
                            plan.id.clone(),
                            plan.version.clone(),
                            plan.content.clone(),
                        )
                    };
                    let new_version = next_version(&previous_version)?;
                    let mut content =
                        options.content_to_write(Some(&previous_content), &entry.resource);
                    ensure_resource_identity(&resource_type, &id, &mut content);

                    let change = SubmissionChange::update(
                        manifest_id,
                        &resource_type,
                        &id,
                        previous_version,
                        &new_version,
                        previous_content,
                    );
                    let plan = &mut planned.plans[plan_idx];
                    plan.version = new_version;
                    plan.content = content;
                    plan.last_updated = now;
                    plan.payload = None;
                    (plan_idx, change, false)
                }
                Seen::Stored => {
                    let (resource_type, id) = key.clone().expect("an existing row has an id");
                    let row = &existing[&(resource_type.clone(), id.clone())];
                    let new_version = next_version(&row.version_id)?;
                    let mut content = options.content_to_write(Some(&row.content), &entry.resource);
                    ensure_resource_identity(&resource_type, &id, &mut content);

                    let change = SubmissionChange::update(
                        manifest_id,
                        &resource_type,
                        &id,
                        row.version_id.clone(),
                        &new_version,
                        row.content.clone(),
                    );
                    let plan_idx = planned.plans.len();
                    planned.plans.push(ResourcePlan {
                        resource_type: resource_type.clone(),
                        id: id.clone(),
                        base_version: Some(row.version_id.clone()),
                        version: new_version,
                        content,
                        created_at: row.created_at,
                        last_updated: now,
                        fhir_version: row.fhir_version,
                        payload: None,
                    });
                    plan_for.insert((resource_type, id), plan_idx);
                    (plan_idx, change, false)
                }
                Seen::Absent => {
                    let resource_type = entry.resource_type.clone();
                    let id = entry
                        .resource_id
                        .clone()
                        .unwrap_or_else(crate::types::new_resource_id);
                    let mut content = options.content_to_write(None, &entry.resource);
                    ensure_resource_identity(&resource_type, &id, &mut content);

                    let change = SubmissionChange::create(manifest_id, &resource_type, &id, "1");
                    let plan_idx = planned.plans.len();
                    planned.plans.push(ResourcePlan {
                        resource_type: resource_type.clone(),
                        id: id.clone(),
                        base_version: None,
                        version: "1".to_string(),
                        content,
                        created_at: now,
                        last_updated: now,
                        fhir_version: FhirVersion::default_enabled(),
                        payload: None,
                    });
                    plan_for.insert((resource_type, id), plan_idx);
                    (plan_idx, change, true)
                }
            };

            // One BSON conversion per entry: the history row takes this copy,
            // the `resources` row the one kept on the plan (a repeated id
            // replaces it, so the plan always carries its final content).
            let data = value_to_document(&planned.plans[plan_idx].content)?;
            planned.plans[plan_idx].payload = Some(data.clone());
            let plan = &planned.plans[plan_idx];
            let history = doc! {
                "tenant_id": tenant_id,
                "resource_type": &plan.resource_type,
                "id": &plan.id,
                "version_id": &plan.version,
                "data": Bson::Document(data),
                "created_at": chrono_to_bson(plan.created_at),
                "last_updated": chrono_to_bson(plan.last_updated),
                "is_deleted": false,
                "deleted_at": Bson::Null,
                "fhir_version": plan.fhir_version.as_mime_param(),
            };
            planned.results.push(BulkEntryResult::success(
                entry.line_number,
                &plan.resource_type,
                &plan.id,
                created,
            ));
            planned.history.push((plan_idx, history));
            planned.changes.push((plan_idx, result_idx, change));
        }

        // Extracted once per plan, here, because the `resources` row carries
        // the missing-parameter fields the extraction yields; the index stage
        // later takes the same documents. Runs on the rayon prepare pool
        // (#945, see [`Self::extract_plans`]).
        planned.search_documents = if options.defer_indexing {
            planned
                .plans
                .iter()
                .map(|_| SearchIndexDocuments::default())
                .collect()
        } else {
            let _span = perf::span(Phase::Extract);
            let plans: Vec<&ResourcePlan> = planned.plans.iter().collect();
            self.extract_plans(tenant_id, &plans)
        };
        Ok(planned)
    }

    /// Writes the batch's `resources` rows: one `insert` for the creates, one
    /// `update` per update. Returns the plans neither applied to.
    ///
    /// Attempt 1 keeps the per-entry path's semantics: a duplicate id is the
    /// race the pre-read could not see, and an update that matched nothing is a
    /// version conflict. On a retry the same outcomes are ambiguous — the
    /// earlier attempt may have landed the row before its acknowledgement was
    /// lost — so they are settled by [`Self::confirm_landed`] instead.
    async fn write_resources(
        &self,
        db: &Database,
        tenant_id: &str,
        planned: &mut PlannedBatch,
        cancel: Option<&CancelToken>,
    ) -> StorageResult<HashMap<usize, String>> {
        let mut failed = HashMap::new();
        let mut create_docs = Vec::new();
        let mut create_plans = Vec::new();
        let mut update_ops = Vec::new();

        for (plan_idx, plan) in planned.plans.iter_mut().enumerate() {
            let payload = Bson::Document(match plan.payload.take() {
                Some(document) => document,
                None => value_to_document(&plan.content)?,
            });
            let last_updated = chrono_to_bson(plan.last_updated);
            match &plan.base_version {
                None => {
                    create_plans.push(plan_idx);
                    create_docs.push(planned.search_documents[plan_idx].resource_document(doc! {
                        "tenant_id": tenant_id,
                        "resource_type": &plan.resource_type,
                        "id": &plan.id,
                        "version_id": &plan.version,
                        "data": payload,
                        "created_at": chrono_to_bson(plan.created_at),
                        "last_updated": last_updated,
                        "is_deleted": false,
                        "deleted_at": Bson::Null,
                        "fhir_version": plan.fhir_version.as_mime_param(),
                    }));
                }
                Some(base_version) => {
                    update_ops.push((
                        plan_idx,
                        doc! {
                            "tenant_id": tenant_id,
                            "resource_type": &plan.resource_type,
                            "id": &plan.id,
                            "version_id": base_version,
                            "is_deleted": false,
                        },
                        planned.search_documents[plan_idx].resource_update(doc! { "$set": {
                            "version_id": &plan.version,
                            "data": payload,
                            "last_updated": last_updated,
                            "is_deleted": false,
                            "deleted_at": Bson::Null,
                            "fhir_version": plan.fhir_version.as_mime_param(),
                        }}),
                    ));
                }
            }
        }
        let planned: &PlannedBatch = planned;

        if !create_docs.is_empty() {
            let collection = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
            let mut offset = 0;
            for chunk in create_docs.chunks(INSERT_DOCS_PER_COMMAND) {
                // Unordered: one duplicate id must not stop the rest of the
                // batch, the way one failing entry did not stop the next.
                let Attempted { result, attempts } = retry_transient_with(
                    &BULK_INGEST_RETRY,
                    cancel,
                    "insert batch resources",
                    || async { collection.insert_many(chunk).ordered(false).await },
                )
                .await;
                if let Err(e) = result {
                    // Phase 1: attribute per document without holding `e`
                    // across an await.
                    let needs_confirm = {
                        let ErrorKind::InsertMany(insert_many) = e.kind.as_ref() else {
                            return Err(exhausted("insert batch resources", attempts, &e));
                        };
                        let Some(write_errors) = insert_many.write_errors.as_ref() else {
                            return Err(exhausted("insert batch resources", attempts, &e));
                        };
                        let mut needs_confirm = Vec::new();
                        for write_error in write_errors {
                            let plan_idx = create_plans[offset + write_error.index];
                            if write_error.code == 11000 && attempts > 1 {
                                needs_confirm.push(plan_idx);
                                continue;
                            }
                            let plan = &planned.plans[plan_idx];
                            // A duplicate id means the row appeared between
                            // this batch's pre-read and its insert; the
                            // per-entry path reported the same conflict from
                            // `create`'s existence probe.
                            let diagnostics = if write_error.code == 11000 {
                                already_exists(plan)
                            } else {
                                tracing::warn!(
                                    resource_type = %plan.resource_type,
                                    resource_id = %plan.id,
                                    code = write_error.code,
                                    error = %write_error.message,
                                    "bulk-submit entry failed on an insert write error"
                                );
                                insert_failed(plan)
                            };
                            failed.insert(plan_idx, diagnostics);
                        }
                        needs_confirm
                    };
                    // Phase 2: a duplicate on a retry is either our own earlier
                    // attempt or a concurrent writer.
                    if !needs_confirm.is_empty() {
                        let landed = self
                            .confirm_landed(db, tenant_id, planned, &needs_confirm, cancel)
                            .await?;
                        for plan_idx in needs_confirm {
                            if !landed.contains(&plan_idx) {
                                failed.insert(plan_idx, already_exists(&planned.plans[plan_idx]));
                            }
                        }
                    }
                }
                offset += chunk.len();
            }
        }

        if !update_ops.is_empty() {
            let collection = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
            let concurrency = self.bulk_write_concurrency().clamp(1, 16);
            let cancel_owned = cancel.cloned();
            let applied: Vec<(usize, Attempted<mongodb::results::UpdateResult>)> =
                futures::stream::iter(update_ops)
                    .map(|(plan_idx, filter, update)| {
                        let collection = collection.clone();
                        let cancel_owned = cancel_owned.clone();
                        async move {
                            let attempted = retry_transient_with(
                                &BULK_INGEST_RETRY,
                                cancel_owned.as_ref(),
                                "update batch resource",
                                || {
                                    let filter = filter.clone();
                                    let update = update.clone();
                                    let collection = collection.clone();
                                    async move { collection.update_one(filter, update).await }
                                },
                            )
                            .await;
                            (plan_idx, attempted)
                        }
                    })
                    .buffer_unordered(concurrency)
                    .collect()
                    .await;

            let mut needs_confirm = Vec::new();
            for (plan_idx, Attempted { result, attempts }) in applied {
                let plan = &planned.plans[plan_idx];
                match result {
                    Ok(outcome) if outcome.matched_count == 1 => {}
                    Ok(_) if attempts > 1 => needs_confirm.push(plan_idx),
                    // The guard matched nothing: another writer moved the row
                    // between this batch's pre-read and its write. There is no
                    // way to see that from a batched `update`'s aggregate
                    // counts — two batches that both read version N both target
                    // N+1, so the row carrying N+1 afterwards does not say whose
                    // write put it there — which is why each update is its own
                    // statement. They still go out `bulk_write_concurrency` at a
                    // time, and a fresh import has none of them at all.
                    Ok(_) => {
                        failed.insert(plan_idx, version_conflict(plan));
                    }
                    Err(e) => {
                        failed.insert(
                            plan_idx,
                            detail(&exhausted("update batch resource", attempts, &e)),
                        );
                    }
                }
            }
            if !needs_confirm.is_empty() {
                let landed = self
                    .confirm_landed(db, tenant_id, planned, &needs_confirm, cancel)
                    .await?;
                for plan_idx in needs_confirm {
                    if !landed.contains(&plan_idx) {
                        failed.insert(plan_idx, version_conflict(&planned.plans[plan_idx]));
                    }
                }
            }
        }

        Ok(failed)
    }

    /// Which of `plan_idxs` the batch's own earlier attempt already wrote.
    ///
    /// A row counts as ours only when its version, its `last_updated` and its
    /// content all match the plan. The timestamp is the batch's own, minted
    /// once in `plan_batch`, so an unrelated writer's identical-content write
    /// carries a different one — except within the same millisecond, which is
    /// accepted: that collision at attempt 1 reports the conflict, and the
    /// window only exists inside a retry that already needed a transient error.
    async fn confirm_landed(
        &self,
        db: &Database,
        tenant_id: &str,
        planned: &PlannedBatch,
        plan_idxs: &[usize],
        cancel: Option<&CancelToken>,
    ) -> StorageResult<HashSet<usize>> {
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        let mut by_type: HashMap<&str, Vec<usize>> = HashMap::new();
        for &plan_idx in plan_idxs {
            by_type
                .entry(planned.plans[plan_idx].resource_type.as_str())
                .or_default()
                .push(plan_idx);
        }

        let mut landed = HashSet::new();
        for (resource_type, idxs) in by_type {
            let ids: Vec<Bson> = idxs
                .iter()
                .map(|&i| Bson::from(planned.plans[i].id.as_str()))
                .collect();
            let filter = doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "id": { "$in": ids },
            };
            let rows: Vec<Document> = or_exhausted(
                "confirm batch writes",
                retry_transient_with(
                    &BULK_INGEST_RETRY,
                    cancel,
                    "confirm batch writes",
                    || async {
                        resources
                            .find(filter.clone())
                            .projection(
                                doc! { "id": 1, "version_id": 1, "last_updated": 1, "data": 1 },
                            )
                            .await?
                            .try_collect()
                            .await
                    },
                )
                .await,
            )?;
            let by_id: HashMap<&str, &Document> = rows
                .iter()
                .filter_map(|row| row.get_str("id").ok().map(|id| (id, row)))
                .collect();
            for plan_idx in idxs {
                let plan = &planned.plans[plan_idx];
                if let Some(row) = by_id.get(plan.id.as_str())
                    && row_matches_plan(row, plan)?
                {
                    landed.insert(plan_idx);
                }
            }
        }
        Ok(landed)
    }

    /// Rebuilds the `search_index` rows for everything the batch wrote: one
    /// `delete` for the ids that already had rows, one `insert` for all of them.
    ///
    /// Under `defer_indexing` (`HFS_BULK_SUBMIT_DEFER_INDEXING`, #903) this
    /// writes nothing and the worker's post-manifest reindex rebuilds the index
    /// instead — the switch was a no-op on this backend until #1000, because the
    /// per-entry path reached the index through `create`/`update`, which have no
    /// way to be told to skip it.
    async fn write_search_index(
        &self,
        db: &Database,
        tenant_id: &str,
        planned: &mut PlannedBatch,
        failed: &HashMap<usize, String>,
        options: &BulkProcessingOptions,
        writes: &mut BatchWrites,
    ) -> StorageResult<()> {
        if options.defer_indexing || self.is_search_offloaded() {
            return Ok(());
        }

        let collection = db.collection::<Document>(MongoBackend::SEARCH_INDEX_COLLECTION);
        let contained_collection =
            db.collection::<Document>(MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION);

        // Only ids that carried rows before the batch need clearing; a create
        // has nothing to delete, which is the whole of a first import. The
        // per-entry path issued this delete unconditionally, once per resource.
        let mut stale_by_type: HashMap<&str, Vec<Bson>> = HashMap::new();
        for (plan_idx, plan) in planned.plans.iter().enumerate() {
            if plan.base_version.is_some() && !failed.contains_key(&plan_idx) {
                stale_by_type
                    .entry(plan.resource_type.as_str())
                    .or_default()
                    .push(Bson::from(plan.id.as_str()));
            }
        }
        if !stale_by_type.is_empty() {
            let _span = perf::span(Phase::IndexDelete);
            for (resource_type, ids) in stale_by_type {
                let filter = doc! {
                    "tenant_id": tenant_id,
                    "resource_type": resource_type,
                    "resource_id": { "$in": ids },
                };
                or_exhausted(
                    "clear batch search index",
                    retry_transient_with(
                        &BULK_INGEST_RETRY,
                        options.cancel.as_ref(),
                        "clear batch search index",
                        || async { collection.delete_many(filter.clone()).await },
                    )
                    .await,
                )?;
                // Contained rows key the same way (#1160 Task 4), so the
                // same filter clears their stale rows too.
                or_exhausted(
                    "clear batch contained search index",
                    retry_transient_with(
                        &BULK_INGEST_RETRY,
                        options.cancel.as_ref(),
                        "clear batch contained search index",
                        || async { contained_collection.delete_many(filter.clone()).await },
                    )
                    .await,
                )?;
            }
        }

        // Ids of every plan the batch wrote, for the replay delete below. The
        // documents were extracted in planning (on the rayon prepare pool,
        // see [`Self::extract_plans`]); this only collects them.
        let mut written_by_type: HashMap<&str, Vec<Bson>> = HashMap::new();
        let mut documents = Vec::new();
        let mut contained_documents = Vec::new();
        for (plan_idx, plan) in planned.plans.iter().enumerate() {
            if failed.contains_key(&plan_idx) {
                continue;
            }
            written_by_type
                .entry(plan.resource_type.as_str())
                .or_default()
                .push(Bson::from(plan.id.as_str()));
            let docs = std::mem::take(&mut planned.search_documents[plan_idx]);
            documents.extend(docs.own);
            contained_documents.extend(docs.contained);
        }
        if documents.is_empty() && contained_documents.is_empty() {
            return Ok(());
        }
        let concurrency = self.config().bulk_ingest_index_concurrency.max(1);
        // Every row gets its `_id` now, before the first insert, so the batch
        // knows which rows are its own even when an insert reports an error
        // (see [`BatchWrites`]).
        writes.own_rows = assign_row_ids(&mut documents);
        writes.contained_rows = assign_row_ids(&mut contained_documents);

        // `search_index` has no unique key, so a replayed insert would
        // duplicate rows. The retry unit is therefore the whole insert phase,
        // and every attempt after the first clears the batch's rows first —
        // creates included, since their rows may have partially landed.
        let mut first = true;
        or_exhausted(
            "insert batch search index",
            retry_transient_with(
                &BULK_INGEST_RETRY,
                options.cancel.as_ref(),
                "insert batch search index",
                || {
                    let replay = !std::mem::replace(&mut first, false);
                    let collection = collection.clone();
                    let contained_collection = contained_collection.clone();
                    let written_by_type = &written_by_type;
                    let documents = &documents;
                    let contained_documents = &contained_documents;
                    async move {
                        if replay {
                            // A replay clears the batch's rows in both
                            // collections before the chunked inserts below
                            // re-write them (#1160 Task 4) — creates
                            // included, since their rows may have partially
                            // landed.
                            for (resource_type, ids) in written_by_type {
                                let filter = doc! {
                                    "tenant_id": tenant_id,
                                    "resource_type": *resource_type,
                                    "resource_id": { "$in": ids.clone() },
                                };
                                collection.delete_many(filter.clone()).await?;
                                contained_collection.delete_many(filter).await?;
                            }
                        }
                        let _span = perf::span(Phase::IndexInsert);
                        perf::add_rows(
                            Phase::IndexInsert,
                            (documents.len() + contained_documents.len()) as u64,
                        );
                        insert_chunks_concurrently(&collection, documents, concurrency).await?;
                        insert_chunks_concurrently(
                            &contained_collection,
                            contained_documents,
                            concurrency,
                        )
                        .await?;
                        Ok(())
                    }
                },
            )
            .await,
        )
    }

    /// Extracts the search-index documents of `plans`, in order, on the
    /// backend's reindex prepare pool when it has one and the runtime can
    /// park this task meanwhile; on the calling thread otherwise (a
    /// current-thread runtime, a width-1 pool, a single plan). Extraction
    /// per resource is pure CPU — the same `search_index_documents` call
    /// either way, so the documents are identical by construction.
    fn extract_plans(&self, tenant_id: &str, plans: &[&ResourcePlan]) -> Vec<SearchIndexDocuments> {
        let extract = |plan: &ResourcePlan| {
            self.search_index_documents(tenant_id, &plan.resource_type, &plan.id, &plan.content)
        };
        match self.reindex_prepare_pool() {
            Some(pool)
                if plans.len() >= 2
                    && crate::search::reindex_prepare::tokio_multi_thread_runtime() =>
            {
                use rayon::prelude::*;
                // Extraction stamps the `missing_params` fingerprint, whose
                // first use is recorded by a task spawned on the runtime a
                // writer last ran on; remember this one before leaving it,
                // so a rayon worker can still spawn that record.
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    self.missing_fp_runtime.get_or_init(|| handle);
                }
                tokio::task::block_in_place(|| {
                    pool.install(|| plans.par_iter().map(|plan| extract(plan)).collect())
                })
            }
            _ => plans.iter().map(|plan| extract(plan)).collect(),
        }
    }

    /// The batch's rollback-log documents, one per entry whose resource
    /// write landed.
    fn change_documents(
        &self,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        planned: &PlannedBatch,
        failed: &HashMap<usize, String>,
    ) -> StorageResult<Vec<Document>> {
        let mut documents = Vec::new();
        for (plan_idx, _, change) in &planned.changes {
            if failed.contains_key(plan_idx) {
                continue;
            }
            documents.push(self.change_document(tenant, submission_id, change)?);
        }
        Ok(documents)
    }

    /// Writes the batch's per-line receipts: an unordered `insert` of the
    /// receipt documents, then an `update` of upserts for exactly the lines
    /// that already had one.
    ///
    /// A fresh file never has any, and 1 000 inserts are one command where
    /// the upserts were 1 000 individually planned statements (2 s of server
    /// time per 72k resources, #945). The fallback is the previous path
    /// verbatim, so a re-walked file still overwrites its own earlier rows
    /// and a retry after a lost acknowledgement — whose duplicates are the
    /// batch's own rows — rewrites them with the same content.
    async fn write_entry_results(
        &self,
        db: &Database,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        options: &BulkProcessingOptions,
        results: &[BulkEntryResult],
    ) -> StorageResult<()> {
        if results.is_empty() {
            return Ok(());
        }
        const CONTEXT: &str = "store batch entry results";
        let file_url = options.file_url.as_deref().unwrap_or("");
        let cancel = options.cancel.as_ref();
        let mut documents = Vec::with_capacity(results.len());
        for result in results {
            documents.push(self.entry_result_document(
                tenant,
                submission_id,
                manifest_id,
                file_url,
                result,
            )?);
        }

        let collection = db.collection::<Document>(super::bulk_submit::ENTRY_RESULTS_COLLECTION);
        let mut existing = Vec::new();
        for (chunk_idx, chunk) in documents.chunks(INSERT_DOCS_PER_COMMAND).enumerate() {
            let chunk_offset = chunk_idx * INSERT_DOCS_PER_COMMAND;
            let Attempted { result, .. } =
                retry_transient_with(&BULK_INGEST_RETRY, cancel, CONTEXT, || async {
                    collection.insert_many(chunk).ordered(false).await
                })
                .await;
            if let Err(err) = result {
                // No per-document answer (the connection dropped, the retries
                // ran out, or the run was cancelled during a backoff): the
                // whole chunk takes the upsert path, which is the receipt
                // write as it was before the insert existed, so a batch whose
                // receipts could always be recorded still is — and that path
                // reports its own error if the server is really gone.
                let whole_chunk = || chunk_offset..chunk_offset + chunk.len();
                let ErrorKind::InsertMany(insert_many) = err.kind.as_ref() else {
                    existing.extend(whole_chunk());
                    continue;
                };
                let Some(write_errors) = insert_many.write_errors.as_ref() else {
                    existing.extend(whole_chunk());
                    continue;
                };
                let write_errors: Vec<(usize, i32, String)> = write_errors
                    .iter()
                    .map(|e| (e.index, e.code, e.message.clone()))
                    .collect();
                existing.extend(receipt_fallback_indices(chunk_offset, write_errors)?);
            }
        }

        if existing.is_empty() {
            return Ok(());
        }
        let statements: Vec<Document> = existing
            .iter()
            .map(|&idx| {
                self.entry_result_statement(
                    tenant,
                    submission_id,
                    manifest_id,
                    file_url,
                    &results[idx],
                )
            })
            .collect::<StorageResult<_>>()?;
        for chunk in statements.chunks(UPDATE_STATEMENTS_PER_COMMAND) {
            let applied = run_update_command(
                db,
                super::bulk_submit::ENTRY_RESULTS_COLLECTION,
                chunk,
                CONTEXT,
                cancel,
            )
            .await?;
            if let Some((index, message)) = applied.failures.first() {
                return Err(internal_error(format!(
                    "{CONTEXT}: statement {index} failed: {message}"
                )));
            }
        }
        Ok(())
    }
}

/// Which of a receipt insert chunk's documents already existed (duplicate
/// key, code 11000), as indices into the batch's results. Any other write
/// error is the batch's failure: the receipt is what records the entry, and
/// without it the entry would be re-processed rather than reported.
fn receipt_fallback_indices(
    chunk_offset: usize,
    write_errors: impl IntoIterator<Item = (usize, i32, String)>,
) -> StorageResult<Vec<usize>> {
    let mut existing = Vec::new();
    for (index, code, message) in write_errors {
        if code != 11000 {
            return Err(internal_error(format!(
                "store batch entry results: statement {} failed: {message}",
                chunk_offset + index
            )));
        }
        existing.push(chunk_offset + index);
    }
    Ok(existing)
}

/// The resources a flushed batch wrote, as stored, for batch observers: one
/// per plan the `resources` stage applied, in plan order. Timestamps were
/// minted at millisecond precision (the stored precision), so each one is
/// what [`ResourceStorage::read`] would return.
fn committed_resources(
    tenant: &TenantContext,
    plans: Vec<ResourcePlan>,
    failed: &HashMap<usize, String>,
) -> Vec<StoredResource> {
    plans
        .into_iter()
        .enumerate()
        .filter(|(plan_idx, _)| !failed.contains_key(plan_idx))
        .map(|(_, plan)| {
            StoredResource::from_storage(
                plan.resource_type,
                plan.id,
                plan.version,
                tenant.tenant_id().clone(),
                plan.content,
                plan.created_at,
                plan.last_updated,
                None,
                plan.fhir_version,
            )
        })
        .collect()
}

/// Inserts `documents` as unordered `insert` commands, `concurrency` of them
/// in flight. The chunk size follows from the concurrency so every command
/// carries a comparable share, bounded below by
/// [`MIN_INDEX_DOCS_PER_COMMAND`] and above by [`INSERT_DOCS_PER_COMMAND`].
///
/// The caller's retry unit is the whole phase and a replay clears the
/// batch's rows first, so a chunk that fails while others are in flight —
/// or whose acknowledgement is lost when the stream is dropped on the first
/// error — leaves nothing a replay cannot settle.
async fn insert_chunks_concurrently(
    collection: &mongodb::Collection<Document>,
    documents: &[Document],
    concurrency: usize,
) -> mongodb::error::Result<()> {
    if documents.is_empty() {
        return Ok(());
    }
    let chunk = index_chunk_size(documents.len(), concurrency);
    if concurrency <= 1 || documents.len() <= chunk {
        for chunk in documents.chunks(chunk) {
            collection.insert_many(chunk).ordered(false).await?;
        }
        return Ok(());
    }
    // Built up front rather than mapped lazily: a stream closure returning a
    // future that borrows its argument gives the future a higher-ranked
    // lifetime, which rustc cannot prove `Send` (rust-lang/rust#102211).
    let inserts: Vec<_> = documents
        .chunks(chunk)
        .map(|chunk| insert_chunk(collection.clone(), chunk))
        .collect();
    // Every chunk runs to its response before the first error is returned:
    // a replay deletes the batch's rows and inserts them again, and a sibling
    // insert still executing on mongod when that delete runs would land
    // after it and leave duplicate rows (search_index has no unique key).
    let outcomes: Vec<_> = futures::stream::iter(inserts)
        .buffer_unordered(concurrency)
        .collect()
        .await;
    for outcome in outcomes {
        outcome?;
    }
    Ok(())
}

impl MongoBackend {
    /// Whether the batch's manifest still exists, read from the primary at read
    /// concern `local` so that a tenant purge's acknowledged delete is always
    /// seen (see `super::bulk_submit::primary_selection`). The read carries
    /// the batch's retry policy and no cancel token: a batch that was cancelled
    /// after it wrote still needs the answer.
    async fn manifest_exists(
        &self,
        db: &Database,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
    ) -> StorageResult<bool> {
        let manifests = db.collection::<Document>(super::bulk_submit::MANIFESTS_COLLECTION);
        let filter = super::bulk_submit::manifest_filter(tenant, submission_id, manifest_id);
        let found = or_exhausted(
            "check batch manifest",
            retry_transient_with(&BULK_INGEST_RETRY, None, "check batch manifest", || async {
                manifests
                    .find_one(filter.clone())
                    .projection(doc! { "_id": 1 })
                    .selection_criteria(super::bulk_submit::primary_selection())
                    .read_concern(mongodb::options::ReadConcern::local())
                    .await
            })
            .await,
        )?;
        Ok(found.is_some())
    }

    /// Removes what a batch wrote after its manifest turned out to be gone, and
    /// nothing else (see [`BatchWrites`]). Every delete is its own retried
    /// command, without a cancel token.
    async fn undo_batch(
        &self,
        db: &Database,
        tenant: &TenantContext,
        submission_id: &SubmissionId,
        manifest_id: &str,
        writes: &BatchWrites,
    ) -> StorageResult<()> {
        let tenant_id = tenant.tenant_id().as_str();
        let resources = db.collection::<Document>(MongoBackend::RESOURCES_COLLECTION);
        for (resource_type, ids) in &writes.created {
            let scope = doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "last_updated": { "$in": writes.stamps.clone() },
            };
            delete_by_ids(&resources, scope, "id", ids, "undo batch resources").await?;
        }
        let history = db.collection::<Document>(MongoBackend::RESOURCE_HISTORY_COLLECTION);
        for (resource_type, ids) in &writes.written {
            let scope = doc! {
                "tenant_id": tenant_id,
                "resource_type": resource_type,
                "last_updated": { "$in": writes.stamps.clone() },
            };
            delete_by_ids(&history, scope, "id", ids, "undo batch resource history").await?;
        }
        for (collection, ids, context) in [
            (
                MongoBackend::SEARCH_INDEX_COLLECTION,
                &writes.own_rows,
                "undo batch search index",
            ),
            (
                MongoBackend::SEARCH_INDEX_CONTAINED_COLLECTION,
                &writes.contained_rows,
                "undo batch contained search index",
            ),
        ] {
            let collection = db.collection::<Document>(collection);
            let scope = doc! { "tenant_id": tenant_id };
            delete_by_ids(&collection, scope, "_id", ids, context).await?;
        }
        // The rollback log and the receipts are the manifest's own, and the
        // manifest is gone.
        let filter = super::bulk_submit::manifest_filter(tenant, submission_id, manifest_id);
        for (collection, context) in [
            (
                super::bulk_submit::CHANGES_COLLECTION,
                "undo batch rollback log",
            ),
            (
                super::bulk_submit::ENTRY_RESULTS_COLLECTION,
                "undo batch entry results",
            ),
        ] {
            let collection = db.collection::<Document>(collection);
            or_exhausted(
                context,
                retry_transient_with(&BULK_INGEST_RETRY, None, context, || async {
                    collection.delete_many(filter.clone()).await
                })
                .await,
            )?;
        }
        Ok(())
    }
}

/// Deletes the documents of `collection` that match `scope` and whose `key`
/// is one of `ids`, [`UNDO_IDS_PER_COMMAND`] ids per command, each command
/// retried under the batch's policy with no cancel token.
async fn delete_by_ids(
    collection: &mongodb::Collection<Document>,
    scope: Document,
    key: &str,
    ids: &[Bson],
    context: &str,
) -> StorageResult<()> {
    for chunk in ids.chunks(UNDO_IDS_PER_COMMAND) {
        let mut filter = scope.clone();
        filter.insert(key, doc! { "$in": chunk.to_vec() });
        or_exhausted(
            context,
            retry_transient_with(&BULK_INGEST_RETRY, None, context, || async {
                collection.delete_many(filter.clone()).await
            })
            .await,
        )?;
    }
    Ok(())
}

/// Documents per `insert` command for `len` documents sent `concurrency` at
/// a time.
fn index_chunk_size(len: usize, concurrency: usize) -> usize {
    len.div_ceil(concurrency.max(1))
        .clamp(MIN_INDEX_DOCS_PER_COMMAND, INSERT_DOCS_PER_COMMAND)
}

/// One unordered `insert` over a borrowed chunk (a named `async fn` so the
/// future is `Send` without an `async move` closure, rust-lang/rust#102211).
async fn insert_chunk(
    collection: mongodb::Collection<Document>,
    chunk: &[Document],
) -> mongodb::error::Result<mongodb::results::InsertManyResult> {
    collection.insert_many(chunk).ordered(false).await
}

/// Gives every document an `_id` now and returns the ids.
fn assign_row_ids(documents: &mut [Document]) -> Vec<Bson> {
    documents
        .iter_mut()
        .map(|document| {
            let id = Bson::ObjectId(ObjectId::new());
            document.insert("_id", id.clone());
            id
        })
        .collect()
}

/// A collection `update` command's outcome.
struct UpdateOutcome {
    /// Statements the server reported a write error for, with its message.
    failures: Vec<(usize, String)>,
}

/// Runs `statements` as one collection `update` command.
///
/// The Rust driver's `bulk_write` is a MongoDB 8.0 command and this backend
/// supports 7.0, so the multi-statement `update` command is how a batch's
/// receipt upserts go over the wire in one round trip. It suits them because
/// they need no per-statement attribution: they are keyed by
/// `(manifest, file_url, line)`, which no other writer contends for.
async fn run_update_command(
    db: &Database,
    collection: &str,
    statements: &[Document],
    context: &str,
    cancel: Option<&CancelToken>,
) -> StorageResult<UpdateOutcome> {
    let command = doc! {
        "update": collection,
        "updates": statements.to_vec(),
        "ordered": false,
    };
    let response = or_exhausted(
        context,
        retry_transient_with(&BULK_INGEST_RETRY, cancel, context, || async {
            db.run_command(command.clone()).await
        })
        .await,
    )?;

    let mut failures = Vec::new();
    if let Ok(write_errors) = response.get_array("writeErrors") {
        for write_error in write_errors {
            if let Some(document) = write_error.as_document() {
                let index = document
                    .get_i32("index")
                    .map(|i| i as usize)
                    .unwrap_or_default();
                let message = document
                    .get_str("errmsg")
                    .unwrap_or("unknown error")
                    .to_string();
                tracing::warn!("{context}: statement {index} failed: {message}");
                failures.push((index, message));
            }
        }
    }
    Ok(UpdateOutcome { failures })
}

/// The failure reason for a per-entry receipt, [`StorageError::client_text`]:
/// for `Unavailable`, its message (which carries the exhausted-attempts count)
/// without the `backend unavailable: <name>: ` prefix; for a server-side
/// fault, a fixed sentence with the detail in the log; `Display` for an error
/// about the submitted content.
fn detail(err: &StorageError) -> String {
    err.client_text()
}

/// One `processing-error` per entry of a batch whose flush failed. `transient`
/// (FHIR issue-type: the sender may resubmit) when the stage outlived its
/// retries on a transient error, `exception` otherwise.
fn all_failed(entries: &[NdjsonEntry], err: &StorageError) -> Vec<BulkEntryResult> {
    let code = match err {
        StorageError::Backend(BackendError::Unavailable { .. }) => "transient",
        _ => "exception",
    };
    let detail = detail(err);
    entries
        .iter()
        .map(|entry| {
            BulkEntryResult::processing_error(
                entry.line_number,
                &entry.resource_type,
                serde_json::json!({
                    "resourceType": "OperationOutcome",
                    "issue": [{
                        "severity": "error",
                        "code": code,
                        "diagnostics": format!("{detail}; re-ingesting this file will retry the entry"),
                    }]
                }),
            )
        })
        .collect()
}

/// True when `row` is exactly what `plan` meant to write: same version, the
/// batch's own `last_updated`, and identical content.
fn row_matches_plan(row: &Document, plan: &ResourcePlan) -> StorageResult<bool> {
    let version_ok = row.get_str("version_id").is_ok_and(|v| v == plan.version);
    let stamp_ok = row
        .get_datetime("last_updated")
        .is_ok_and(|t| *t == chrono_to_bson(plan.last_updated));
    if !(version_ok && stamp_ok) {
        return Ok(false);
    }
    let planned = value_to_document(&plan.content)?;
    Ok(row.get_document("data").is_ok_and(|data| *data == planned))
}

/// The diagnostics an id already occupied by another row gets, whether that
/// surfaces on attempt 1 (the pre-read missed a concurrent insert) or after a
/// retry's duplicate key turns out not to be our own write.
fn already_exists(plan: &ResourcePlan) -> String {
    StorageError::Resource(ResourceError::AlreadyExists {
        resource_type: plan.resource_type.clone(),
        id: plan.id.clone(),
    })
    .to_string()
}

/// The diagnostics a create gets when the server refused its document for a
/// reason other than a duplicate id. The server's write-error message is
/// logged, not served.
fn insert_failed(plan: &ResourcePlan) -> String {
    format!(
        "Failed to insert {}/{}: {}",
        plan.resource_type,
        plan.id,
        crate::error::INTERNAL_STORAGE_TEXT
    )
}

/// The diagnostics an update guard that matched nothing gets, whether that
/// surfaces on attempt 1 or after a retry's unmatched guard turns out not to
/// be our own write landing under it.
fn version_conflict(plan: &ResourcePlan) -> String {
    StorageError::Concurrency(ConcurrencyError::VersionConflict {
        resource_type: plan.resource_type.clone(),
        id: plan.id.clone(),
        expected_version: plan.base_version.clone().unwrap_or_default(),
        actual_version: "unknown".to_string(),
    })
    .to_string()
}

/// Inserts `documents` in chunked, unordered `insert` commands, each chunk its
/// own retry unit.
///
/// On a retry, duplicate-key errors are the chunk's own rows from the attempt
/// whose acknowledgement was lost — every collection this writes has a unique
/// key the batch minted itself — so a chunk that reports only duplicates has
/// landed.
async fn insert_documents(
    db: &Database,
    collection: &str,
    mut documents: Vec<Document>,
    context: &str,
    cancel: Option<&CancelToken>,
) -> StorageResult<()> {
    if documents.is_empty() {
        return Ok(());
    }
    let collection = db.collection::<Document>(collection);
    while !documents.is_empty() {
        let take = documents.len().min(INSERT_DOCS_PER_COMMAND);
        let chunk: Vec<Document> = documents.drain(..take).collect();
        let Attempted { result, attempts } =
            retry_transient_with(&BULK_INGEST_RETRY, cancel, context, || async {
                collection.insert_many(&chunk).ordered(false).await
            })
            .await;
        if let Err(err) = result {
            let only_duplicates = attempts > 1
                && matches!(
                    err.kind.as_ref(),
                    ErrorKind::InsertMany(insert_many)
                        if insert_many
                            .write_errors
                            .as_ref()
                            .is_some_and(|errors| errors.iter().all(|e| e.code == 11000))
                );
            if !only_duplicates {
                return Err(exhausted(context, attempts, &err));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> ResourcePlan {
        let now = Utc::now();
        ResourcePlan {
            resource_type: "Patient".to_string(),
            id: "p1".to_string(),
            base_version: None,
            version: "1".to_string(),
            content: serde_json::json!({"resourceType": "Patient", "id": "p1", "active": true}),
            created_at: now,
            last_updated: now,
            fhir_version: FhirVersion::default_enabled(),
            payload: None,
        }
    }

    fn row_for(plan: &ResourcePlan) -> Document {
        doc! {
            "id": &plan.id,
            "version_id": &plan.version,
            "last_updated": chrono_to_bson(plan.last_updated),
            "data": Bson::Document(value_to_document(&plan.content).unwrap()),
        }
    }

    #[test]
    fn a_row_with_the_planned_version_stamp_and_content_landed() {
        let plan = plan();
        assert!(row_matches_plan(&row_for(&plan), &plan).unwrap());
    }

    #[test]
    fn a_different_version_did_not_land() {
        let plan = plan();
        let mut row = row_for(&plan);
        row.insert("version_id", "2");
        assert!(!row_matches_plan(&row, &plan).unwrap());
    }

    #[test]
    fn a_different_timestamp_is_another_writer() {
        let plan = plan();
        let mut row = row_for(&plan);
        row.insert(
            "last_updated",
            chrono_to_bson(plan.last_updated + chrono::Duration::milliseconds(1)),
        );
        assert!(!row_matches_plan(&row, &plan).unwrap());
    }

    #[test]
    fn different_content_is_another_writer() {
        let plan = plan();
        let mut row = row_for(&plan);
        row.insert(
            "data",
            Bson::Document(doc! {"resourceType": "Patient", "id": "p1", "active": false}),
        );
        assert!(!row_matches_plan(&row, &plan).unwrap());
    }

    #[test]
    fn receipt_fallback_indices_map_duplicates_through_the_chunk_offset() {
        let dup = |index: usize| (index, 11000, "dup".to_string());
        let existing = receipt_fallback_indices(5_000, [dup(0), dup(7)]).unwrap();
        assert_eq!(existing, vec![5_000, 5_007]);
        assert!(receipt_fallback_indices(0, []).unwrap().is_empty());
    }

    #[test]
    fn a_non_duplicate_receipt_write_error_fails_the_batch() {
        let err = receipt_fallback_indices(
            5_000,
            [
                (0, 11000, "dup".to_string()),
                (3, 16755, "too large".to_string()),
            ],
        )
        .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("statement 5003 failed: too large"), "{text}");
    }

    #[test]
    fn index_chunk_size_shares_the_batch_across_the_concurrency() {
        // 19 400 documents, 4 in flight: four commands of 4 850.
        assert_eq!(index_chunk_size(19_400, 4), 4_850);
        // Eight in flight: 2 425 each.
        assert_eq!(index_chunk_size(19_400, 8), 2_425);
        // A small batch never drops below the floor…
        assert_eq!(index_chunk_size(1_200, 8), MIN_INDEX_DOCS_PER_COMMAND);
        // …and a huge one never exceeds the ceiling, or runs on one connection.
        assert_eq!(index_chunk_size(100_000, 1), INSERT_DOCS_PER_COMMAND);
        assert_eq!(index_chunk_size(100_000, 0), INSERT_DOCS_PER_COMMAND);
    }

    #[test]
    fn committed_resources_skip_failed_plans_and_keep_plan_order() {
        let tenant = TenantContext::new(
            crate::tenant::TenantId::new("t1"),
            crate::tenant::TenantPermissions::full_access(),
        );
        let mut first = plan();
        first.id = "p1".to_string();
        let mut second = plan();
        second.id = "p2".to_string();
        second.version = "3".to_string();
        second.base_version = Some("2".to_string());
        let mut third = plan();
        third.id = "p3".to_string();
        let failed: HashMap<usize, String> = [(1, "conflict".to_string())].into_iter().collect();

        let resources = committed_resources(&tenant, vec![first, second, third], &failed);
        let ids: Vec<&str> = resources.iter().map(StoredResource::id).collect();
        assert_eq!(ids, vec!["p1", "p3"]);
        assert_eq!(resources[0].version_id(), "1");
        assert_eq!(resources[0].tenant_id().as_str(), "t1");
        assert!(!resources[0].is_deleted());
        assert_eq!(
            resources[0].content(),
            &serde_json::json!({"resourceType": "Patient", "id": "p1", "active": true})
        );
    }

    #[test]
    fn the_planning_timestamp_round_trips_through_bson_unchanged() {
        // What `plan_batch` mints: a `DateTime` already at BSON precision.
        let now = bson_to_chrono(&chrono_to_bson(Utc::now()));
        assert_eq!(bson_to_chrono(&chrono_to_bson(now)), now);
        assert_eq!(now.timestamp_subsec_nanos() % 1_000_000, 0);
    }

    #[test]
    fn detail_is_the_unavailable_message_without_the_backend_prefix() {
        let io_error =
            mongodb::error::Error::from(std::io::Error::from(std::io::ErrorKind::TimedOut));
        let err = exhausted("update batch resource", 6, &io_error);
        let text = detail(&err);
        assert!(text.contains("update batch resource"), "{text}");
        assert!(text.contains("(after 6 attempts)"), "{text}");
        // `Display` carries the same reason after the backend prefix.
        assert_eq!(
            err.to_string(),
            format!("backend unavailable: mongodb: {text}")
        );
    }

    #[test]
    fn a_failed_batch_receipt_withholds_the_text_of_a_server_side_fault() {
        let err = StorageError::Backend(BackendError::Internal {
            backend_name: "mongodb".to_string(),
            message: "apply bulk ingest receipts: statement 3 failed: E11000 duplicate key \
                      error collection: fhir.bulk_submit_entry_results index: _id_"
                .to_string(),
            source: None,
        });
        assert_eq!(detail(&err), crate::error::INTERNAL_STORAGE_TEXT);

        let entries = vec![
            NdjsonEntry::new(
                7,
                "Patient",
                serde_json::json!({"resourceType": "Patient", "id": "a"}),
            ),
            NdjsonEntry::new(
                8,
                "Patient",
                serde_json::json!({"resourceType": "Patient", "id": "b"}),
            ),
        ];
        let receipts = all_failed(&entries, &err);
        assert_eq!(receipts.len(), 2);
        for (receipt, line) in receipts.iter().zip([7, 8]) {
            assert_eq!(receipt.line_number, line);
            let issue = &receipt.operation_outcome.as_ref().unwrap()["issue"][0];
            assert_eq!(issue["code"], "exception");
            let diagnostics = issue["diagnostics"].as_str().unwrap();
            assert!(
                diagnostics.starts_with(crate::error::INTERNAL_STORAGE_TEXT),
                "{diagnostics}"
            );
            assert!(!diagnostics.contains("E11000"), "{diagnostics}");
            assert!(
                !diagnostics.contains("bulk_submit_entry_results"),
                "{diagnostics}"
            );
            assert!(
                diagnostics.contains("re-ingesting this file"),
                "{diagnostics}"
            );
        }

        let transient = StorageError::Transaction(crate::error::TransactionError::Transient {
            attempts: 4,
            reason: "WriteConflict at 10.0.3.7:27017".to_string(),
        });
        let text = detail(&transient);
        assert!(!text.contains("WriteConflict"), "{text}");
        assert!(!text.contains("10.0.3.7"), "{text}");

        let text = insert_failed(&plan());
        assert!(text.starts_with("Failed to insert Patient/"), "{text}");
        assert!(
            text.ends_with(crate::error::INTERNAL_STORAGE_TEXT),
            "{text}"
        );
    }
}
