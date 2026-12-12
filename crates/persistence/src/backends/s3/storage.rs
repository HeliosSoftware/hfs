//! ResourceStorage, VersionedStorage, and history provider implementations
//! for the S3 backend, plus shared helper methods for JSON serialization,
//! object I/O, and history index maintenance.

use std::sync::Arc;

use async_trait::async_trait;
use helios_fhir::FhirVersion;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tracing::Instrument;
use uuid::Uuid;

use crate::core::history::{
    HistoryEntry, HistoryMethod, HistoryPage, HistoryParams, InstanceHistoryProvider,
    SystemHistoryProvider, TypeHistoryProvider,
};
use crate::core::{
    PurgableStorage, ResourceStorage, VersionedStorage, if_match_field_satisfied, normalize_etag,
};
use crate::error::{
    BackendError, ConcurrencyError, ResourceError, SearchError, StorageError, StorageResult,
};
use crate::search::SearchParameterLoader;
use crate::search::reindex::{ReindexSource, ResourcePage};
use crate::tenant::{Operation, TenantContext, TenantId, TenantPermissions};
use crate::types::{
    CursorValue, Page, PageCursor, PageInfo, Pagination, PaginationMode, ResourceMethod,
    StoredResource, merge_update_meta,
};

use super::backend::{ResourceLocation, S3Backend};
use super::client::{ListObjectItem, ObjectData, ObjectMetadata, S3ClientError};
use super::keyspace::KeyspaceLayout;
use super::models::HistoryIndexEvent;

/// Most per-shard listings a sharded-layout sweep keeps in flight.
const SHARD_LIST_CONCURRENCY: usize = 16;

/// Aborts the wrapped task when dropped, so a future that owns one is
/// cancelled with it.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A loaded current resource together with its S3 ETag.
///
/// The ETag is used as the optimistic concurrency token for subsequent
/// conditional writes (`If-Match` on update, `If-None-Match: *` on create).
#[derive(Debug, Clone)]
pub(crate) struct CurrentResourceWithMeta {
    /// The stored resource content and metadata.
    pub resource: StoredResource,
    /// S3 ETag of the object at the time it was fetched.
    pub etag: Option<String>,
}

impl S3Backend {
    /// Soft-deletes a resource, optionally only at `expected_version`
    /// ([`ResourceStorage::delete`] / [`ResourceStorage::delete_versioned`]).
    ///
    /// The tombstone is a conditional PUT on the ETag of the object loaded
    /// here, and `expected_version` is compared on that same object — so a
    /// writer landing after the comparison changes the ETag and the PUT is
    /// refused (`OptimisticLockFailure`) rather than deleting a version the
    /// caller never saw (#1404). That guarantee is the object store's
    /// conditional write: a store that ignores `If-Match` on PUT gives none.
    async fn soft_delete(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: Option<&str>,
    ) -> StorageResult<()> {
        tenant.check_permission(Operation::Delete, resource_type)?;

        let location = self.resource_location(tenant).await?;
        let current_key = location.keyspace.current_resource_key(resource_type, id);

        // Never stored and already deleted are one answer, `NotFound`, as
        // every other backend gives and `ResourceStorage::delete` documents.
        // This was `Gone` for a tombstone, which surfaced as `410` on a
        // repeated `DELETE` where the other backends answered `404`; the REST
        // layer answers both as a no-op `204` now (#2523).
        let actual = match self
            .load_current_with_meta(tenant, resource_type, id)
            .await?
        {
            Some(actual) if !actual.resource.is_deleted() => actual,
            _ => {
                return Err(StorageError::Resource(ResourceError::NotFound {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                }));
            }
        };

        if let Some(expected) = expected_version
            && expected != actual.resource.version_id()
        {
            return Err(StorageError::Concurrency(
                ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: expected.to_string(),
                    actual_version: actual.resource.version_id().to_string(),
                },
            ));
        }

        let deleted = actual.resource.mark_deleted();
        let payload = self.serialize_json(&deleted)?;

        match self
            .put_json_object(
                &location.bucket,
                &current_key,
                &payload,
                actual.etag.as_deref(),
                None,
            )
            .await
        {
            Ok(_) => {
                self.put_history_and_indexes(&location, &deleted, HistoryMethod::Delete)
                    .await?;
                self.maybe_reload_search_param_cache(tenant, resource_type, None)
                    .await;
                Ok(())
            }
            Err(StorageError::Backend(BackendError::QueryError { .. })) => Err(
                StorageError::Concurrency(ConcurrencyError::OptimisticLockFailure {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_etag: actual.etag.unwrap_or_default(),
                    actual_etag: None,
                }),
            ),
            Err(err) => Err(err),
        }
    }

    /// Serialises `value` to a JSON byte vector.
    pub(crate) fn serialize_json<T: Serialize>(&self, value: &T) -> StorageResult<Vec<u8>> {
        serde_json::to_vec(value).map_err(|e| {
            StorageError::Backend(BackendError::SerializationError {
                message: format!("failed to serialize JSON payload: {e}"),
            })
        })
    }

    /// Deserialises a JSON byte slice into `T`.
    pub(crate) fn deserialize_json<T: DeserializeOwned>(&self, bytes: &[u8]) -> StorageResult<T> {
        serde_json::from_slice(bytes).map_err(|e| {
            StorageError::Backend(BackendError::SerializationError {
                message: format!("failed to deserialize JSON payload: {e}"),
            })
        })
    }

    /// Writes a JSON byte payload to `key` with optional ETag preconditions.
    ///
    /// - `if_match`: the object must exist with exactly this ETag.
    /// - `if_none_match`: typically `"*"` to prevent overwriting an existing
    ///   object.
    pub(crate) async fn put_json_object(
        &self,
        bucket: &str,
        key: &str,
        value: &[u8],
        if_match: Option<&str>,
        if_none_match: Option<&str>,
    ) -> StorageResult<ObjectMetadata> {
        self.client
            .put_object(
                bucket,
                key,
                value.to_vec(),
                Some("application/json"),
                if_match,
                if_none_match,
            )
            .await
            .map_err(|e| self.map_client_error(e))
    }

    /// Writes raw bytes to `key` with the given content type.
    ///
    /// No conditional preconditions are applied; used for bulk export NDJSON
    /// output parts and raw NDJSON archival.
    pub(crate) async fn put_bytes_object(
        &self,
        bucket: &str,
        key: &str,
        value: &[u8],
        content_type: Option<&str>,
    ) -> StorageResult<ObjectMetadata> {
        self.client
            .put_object(bucket, key, value.to_vec(), content_type, None, None)
            .await
            .map_err(|e| self.map_client_error(e))
    }

    /// Downloads and deserialises a JSON object, returning `None` if not found.
    pub(crate) async fn get_json_object<T: DeserializeOwned>(
        &self,
        bucket: &str,
        key: &str,
    ) -> StorageResult<Option<(T, ObjectMetadata)>> {
        let fetched = self.client.get_object(bucket, key).await;
        self.decode_json_object(fetched)
    }

    /// Turns the result of a `GetObject` into the deserialised value and its
    /// metadata; shared by [`Self::get_json_object`] and
    /// [`Self::get_json_object_limited`].
    fn decode_json_object<T: DeserializeOwned>(
        &self,
        fetched: Result<Option<ObjectData>, S3ClientError>,
    ) -> StorageResult<Option<(T, ObjectMetadata)>> {
        match fetched {
            Ok(Some(object)) => {
                let value = self.deserialize_json::<T>(&object.bytes)?;
                Ok(Some((value, object.metadata)))
            }
            Ok(None) => Ok(None),
            Err(err) => Err(self.map_client_error(err)),
        }
    }

    /// The most `GetObject`s the read fan-outs may have in flight at once
    /// (`HFS_S3_SCAN_CONCURRENCY`, #2063). It is both the width of each
    /// fan-out and the size of the backend-wide permit pool, so one scan alone
    /// uses the whole budget and concurrent scans share it.
    pub(crate) fn scan_concurrency(&self) -> usize {
        self.config.scan_concurrency
    }

    /// Like [`Self::get_json_object`], but the `GetObject` runs under one
    /// permit of the backend-wide read limit ([`S3Backend::scan_limit`]).
    ///
    /// - The permit covers this one `GetObject` only: never a LIST, a second
    ///   GET, or the JSON decode, which happens afterwards in the caller.
    /// - The GET runs on its own task, and the permit is taken and held inside
    ///   it. So the GET finishes and returns its permit even when the caller
    ///   stops polling: a scan whose consumer is resolving references or
    ///   waiting on a full channel (the in-process SQL-on-FHIR runner does both)
    ///   must not hold permits that its own nested reads are waiting for.
    ///   Taking the permit in the caller's future instead would deadlock,
    ///   because the semaphore hands released permits to queued waiters whether
    ///   or not anything polls them.
    /// - Dropping the returned future aborts the task, so a cancelled caller
    ///   cancels its GET as an inline `GetObject` would have been.
    pub(crate) async fn get_json_object_limited<T: DeserializeOwned>(
        &self,
        bucket: &str,
        key: &str,
    ) -> StorageResult<Option<(T, ObjectMetadata)>> {
        let client = Arc::clone(&self.client);
        let limit = Arc::clone(&self.scan_limit);
        let (bucket, key) = (bucket.to_owned(), key.to_owned());
        // The task keeps the caller's tracing span, so its logs and the
        // client's request events stay attached to the request that asked.
        let mut task = AbortOnDrop(tokio::spawn(
            async move {
                let Ok(_permit) = limit.acquire().await else {
                    return Err(S3ClientError::Internal(
                        "the S3 read limit was closed".to_string(),
                    ));
                };
                client.get_object(&bucket, &key).await
            }
            .in_current_span(),
        ));
        let fetched = match (&mut task.0).await {
            Ok(fetched) => fetched,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(_) => Err(S3ClientError::Unavailable(
                "the S3 read was cancelled before it finished".to_string(),
            )),
        };
        self.decode_json_object(fetched)
    }

    /// Exhaustively lists all objects under `prefix`, auto-paginating through
    /// S3 continuation tokens until the full result set is collected.
    pub(crate) async fn list_objects_all(
        &self,
        bucket: &str,
        prefix: &str,
    ) -> StorageResult<Vec<ListObjectItem>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;

        loop {
            let page = self
                .client
                .list_objects(bucket, prefix, token.as_deref(), Some(1000))
                .await
                .map_err(|e| self.map_client_error(e))?;
            out.extend(page.items);
            token = page.next_continuation_token;
            if token.is_none() {
                break;
            }
        }

        Ok(out)
    }

    /// Lists everything under `whole_prefix`, fanning out over `shards` only
    /// when the listing is big enough to need it.
    ///
    /// A sharded layout makes one LIST per shard possible, but 256 requests
    /// are a loss for the many small types (a type count at startup, the
    /// `SearchParameter` rescan on every write, conditional-create scans). So
    /// the first page of `whole_prefix` decides: if it is not truncated it is
    /// the whole answer (one LIST, as in the flat layout); otherwise it is
    /// discarded and the shards are listed with bounded concurrency.
    /// `buffered` keeps shard order, so the result equals one listing of
    /// `whole_prefix` and offset cursors over it stay stable on either side of
    /// the threshold. With a single shard this is `list_objects_all`.
    pub(crate) async fn list_sharded_adaptive(
        &self,
        bucket: &str,
        whole_prefix: &str,
        shards: Vec<String>,
    ) -> StorageResult<Vec<ListObjectItem>> {
        use futures::stream::{self, StreamExt, TryStreamExt};

        if shards.len() <= 1 {
            return self.list_objects_all(bucket, whole_prefix).await;
        }

        let first = self
            .client
            .list_objects(bucket, whole_prefix, None, Some(1000))
            .await
            .map_err(|e| self.map_client_error(e))?;
        if first.next_continuation_token.is_none() {
            return Ok(first.items);
        }

        let per_shard: Vec<Vec<ListObjectItem>> = stream::iter(shards)
            .map(|prefix| async move { self.list_objects_all(bucket, &prefix).await })
            .buffered(SHARD_LIST_CONCURRENCY)
            .try_collect()
            .await?;
        Ok(per_shard.into_iter().flatten().collect())
    }

    /// Lists the objects directly under `prefix` (no `/` after it), one
    /// delimited page at a time. Unlike [`Self::list_objects_all`] the cost is
    /// independent of what is nested below: deeper keys collapse into one
    /// common prefix per group, which this skips.
    pub(crate) async fn list_direct_children(
        &self,
        bucket: &str,
        prefix: &str,
    ) -> StorageResult<Vec<ListObjectItem>> {
        let mut out = Vec::new();
        let mut start_after: Option<String> = None;

        loop {
            let page = self
                .client
                .list_common_prefixes_page(bucket, prefix, "/", start_after.as_deref(), Some(1000))
                .await
                .map_err(|e| self.map_client_error(e))?;
            let next = last_page_entry(&page).map(start_after_entry);
            out.extend(page.items);
            match next {
                Some(next) if page.is_truncated => start_after = Some(next),
                _ => break,
            }
        }

        Ok(out)
    }

    /// Loads the current resource pointer together with its S3 ETag.
    ///
    /// Returns `None` if the resource has never been created. Does not check
    /// whether the resource is logically deleted — callers must check
    /// `StoredResource::is_deleted()` themselves.
    pub(crate) async fn load_current_with_meta(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<Option<CurrentResourceWithMeta>> {
        let location = self.resource_location(tenant).await?;
        let key = location.keyspace.current_resource_key(resource_type, id);

        let loaded = self
            .get_json_object::<StoredResource>(&location.bucket, &key)
            .await?;

        Ok(loaded.map(|(resource, metadata)| CurrentResourceWithMeta {
            resource,
            etag: metadata.etag,
        }))
    }

    /// [`Self::load_current_with_meta`] with the `GetObject` under the
    /// backend-wide read limit ([`Self::get_json_object_limited`]).
    ///
    /// For the by-id fan-out of `read_resources` only; the write paths keep the
    /// unlimited variant. The tenant location is resolved outside any permit.
    pub(crate) async fn load_current_with_meta_limited(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<Option<CurrentResourceWithMeta>> {
        let location = self.resource_location(tenant).await?;
        let key = location.keyspace.current_resource_key(resource_type, id);

        let loaded = self
            .get_json_object_limited::<StoredResource>(&location.bucket, &key)
            .await?;

        Ok(loaded.map(|(resource, metadata)| CurrentResourceWithMeta {
            resource,
            etag: metadata.etag,
        }))
    }

    /// Writes the versioned history snapshot and both history index event keys
    /// for a resource mutation.
    ///
    /// Three objects are written per mutation under the `V1` layout:
    /// - The immutable history snapshot under `_history/<version>.json`.
    /// - A type-level history index event under `history/type/<type>/…`.
    /// - A system-level history index event under `history/system/…`.
    ///
    /// The `V2` layout has no system-level index (system history is listed
    /// from `history/type/`), so it writes the first two only.
    pub(crate) async fn put_history_and_indexes(
        &self,
        location: &ResourceLocation,
        resource: &StoredResource,
        method: HistoryMethod,
    ) -> StorageResult<()> {
        let history_key = location.keyspace.history_version_key(
            resource.resource_type(),
            resource.id(),
            resource.version_id(),
        );
        let payload = self.serialize_json(resource)?;

        let event = HistoryIndexEvent {
            resource_type: resource.resource_type().to_string(),
            id: resource.id().to_string(),
            version_id: resource.version_id().to_string(),
            timestamp: resource.last_modified(),
            method,
            deleted: resource.is_deleted(),
        };
        let event_payload = self.serialize_json(&event)?;
        let suffix = Uuid::new_v4().simple().to_string();

        let type_key = location.keyspace.history_type_event_key(
            resource.resource_type(),
            resource.last_modified(),
            resource.id(),
            resource.version_id(),
            &suffix,
        );
        let system_key = location.keyspace.history_system_event_key(
            resource.resource_type(),
            resource.last_modified(),
            resource.id(),
            resource.version_id(),
            &suffix,
        );

        // The snapshot lands first, then the index events together: two PUT
        // latencies per mutation instead of three. The snapshot must not
        // share the join with the events. The key-paged `_history` reader
        // counts `total` from index events and only fetches snapshots for the
        // page, so an event whose snapshot PUT failed (a 5xx or timeout while
        // the event PUTs succeeded) would stay counted in every later
        // `_history` total with nothing behind it. Writing the snapshot first
        // keeps "an index event implies its snapshot" for every failure short
        // of the store losing an acknowledged write.
        self.put_json_object(&location.bucket, &history_key, &payload, None, None)
            .await?;
        // The `V2` layout has no system-level index event.
        let system_event = async {
            if let Some(system_key) = &system_key {
                self.put_json_object(&location.bucket, system_key, &event_payload, None, None)
                    .await?;
            }
            Ok::<(), StorageError>(())
        };
        futures::try_join!(
            self.put_json_object(&location.bucket, &type_key, &event_payload, None, None),
            system_event,
        )?;

        Ok(())
    }

    /// Creates `resource_type/id` if no object exists at its key, without the
    /// duplicate-check HEAD [`ResourceStorage::create`] does first: the PUT's
    /// `If-None-Match: *` is the arbiter either way. `Ok(None)` means the key
    /// is taken (a live resource or a tombstone), so a caller that may update
    /// takes its read path. For the bulk-submit create of a fresh id it is one
    /// round trip (plus the history writes) instead of GET + HEAD + PUT.
    pub(crate) async fn try_create_new(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        resource: Value,
        fhir_version: FhirVersion,
    ) -> StorageResult<Option<StoredResource>> {
        // A context that may update but not create still gets its update: the
        // caller's read path then decides (and its `create` reports the
        // permission error when the id is new), as before PUT-first.
        if tenant
            .check_permission(Operation::Create, resource_type)
            .is_err()
        {
            return Ok(None);
        }
        let location = self.resource_location_for_write(tenant).await?;
        self.put_new_resource(tenant, &location, resource_type, id, resource, fhir_version)
            .await
    }

    /// The conditional PUT of a new `current.json` plus its history objects;
    /// `Ok(None)` when the key already exists.
    async fn put_new_resource(
        &self,
        tenant: &TenantContext,
        location: &ResourceLocation,
        resource_type: &str,
        id: &str,
        resource: Value,
        fhir_version: FhirVersion,
    ) -> StorageResult<Option<StoredResource>> {
        let current_key = location.keyspace.current_resource_key(resource_type, id);
        let content = self.ensure_resource_shape(resource_type, id, resource);
        let stored = StoredResource::new(
            resource_type,
            id,
            tenant.tenant_id().clone(),
            content,
            fhir_version,
        );

        let payload = self.serialize_json(&stored)?;
        match self
            .put_json_object(&location.bucket, &current_key, &payload, None, Some("*"))
            .await
        {
            Ok(_) => {
                self.put_history_and_indexes(location, &stored, HistoryMethod::Post)
                    .await?;
                self.maybe_reload_search_param_cache(tenant, resource_type, Some(stored.content()))
                    .await;
                Ok(Some(stored))
            }
            // `put_json_object` maps the 412 of `If-None-Match: *` here.
            Err(StorageError::Backend(BackendError::QueryError { .. })) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Derives the `HistoryMethod` for a stored resource from its own method
    /// field, falling back to `Delete` or `Put` based on the deletion flag.
    pub(crate) fn history_method_for(resource: &StoredResource) -> HistoryMethod {
        match resource.method() {
            Some(ResourceMethod::Post) => HistoryMethod::Post,
            Some(ResourceMethod::Put) => HistoryMethod::Put,
            Some(ResourceMethod::Patch) => HistoryMethod::Patch,
            Some(ResourceMethod::Delete) => HistoryMethod::Delete,
            None => {
                if resource.is_deleted() {
                    HistoryMethod::Delete
                } else {
                    HistoryMethod::Put
                }
            }
        }
    }

    /// Sorts entries by timestamp descending and returns a cursor-paginated page.
    ///
    /// The cursor encodes a simple offset into the sorted list; both forward
    /// and backward cursors are generated so callers can navigate in either
    /// direction.
    pub(crate) fn page_history(
        &self,
        mut entries: Vec<HistoryEntry>,
        pagination: &Pagination,
    ) -> StorageResult<HistoryPage> {
        entries.sort_by_key(|e| std::cmp::Reverse(e.timestamp));

        let total = entries.len();
        let offset = decode_pagination_offset(pagination)?;
        let count = pagination.count as usize;
        let end = offset.saturating_add(count).min(total);

        let items = if offset >= total {
            Vec::new()
        } else {
            entries[offset..end].to_vec()
        };

        Self::history_page_from(items, total, offset, end, count)
    }

    /// Builds a [`HistoryPage`] for the window `[offset, end)` of `total`
    /// newest-first entries, with the offset cursors `page_history` emits.
    fn history_page_from(
        items: Vec<HistoryEntry>,
        total: usize,
        offset: usize,
        end: usize,
        count: usize,
    ) -> StorageResult<HistoryPage> {
        let has_next = end < total;
        let has_previous = offset > 0;

        let next_cursor = if has_next {
            Some(PageCursor::new(vec![CursorValue::Number(end as i64)], end.to_string()).encode())
        } else {
            None
        };

        let previous_cursor = if has_previous {
            let prev = offset.saturating_sub(count);
            Some(PageCursor::new(vec![CursorValue::Number(prev as i64)], prev.to_string()).encode())
        } else {
            None
        };

        Ok(Page::new(
            items,
            PageInfo {
                next_cursor,
                previous_cursor,
                total: Some(total as u64),
                has_next,
                has_previous,
            },
        ))
    }

    /// Returns all keys ending with `/current.json` under the given resource
    /// type prefix (or the entire resource tree if `resource_type` is `None`).
    ///
    /// Known limitation (both layouts): the listing also walks every
    /// `_history/{version}.json` snapshot under the type and filters them out
    /// client-side, so the sweep is O(versions), not O(resources).
    pub(crate) async fn list_current_keys(
        &self,
        location: &ResourceLocation,
        resource_type: Option<&str>,
    ) -> StorageResult<Vec<String>> {
        let objects = if let Some(resource_type) = resource_type {
            self.list_sharded_adaptive(
                &location.bucket,
                &location.keyspace.resource_type_prefix(resource_type),
                location.keyspace.resource_shard_prefixes(resource_type),
            )
            .await?
        } else {
            self.list_objects_all(&location.bucket, &location.keyspace.resources_prefix())
                .await?
        };

        let keys = objects
            .into_iter()
            .map(|i| i.key)
            .filter(|key| key.ends_with("/current.json"))
            .collect();

        Ok(keys)
    }

    /// One page (up to 1000 keys) of the recursive listing under a type's
    /// resource prefix, starting after `after` (or at the continuation
    /// `token`), reduced to the `current.json` keys. Keys come back in S3's
    /// lexicographic order, which is the order an export sorts them in, so a
    /// caller can resume from the last key it handled without listing the
    /// type again from the start.
    pub(crate) async fn list_current_keys_page(
        &self,
        location: &ResourceLocation,
        resource_type: &str,
        after: Option<&str>,
        token: Option<&str>,
    ) -> StorageResult<(Vec<String>, Option<String>)> {
        let page = self
            .client
            .list_objects_after(
                &location.bucket,
                &location.keyspace.resource_type_prefix(resource_type),
                after.unwrap_or(""),
                token,
                Some(1000),
            )
            .await
            .map_err(|e| self.map_client_error(e))?;
        let keys = page
            .items
            .into_iter()
            .map(|i| i.key)
            .filter(|key| key.ends_with("/current.json"))
            .collect();
        Ok((keys, page.next_continuation_token))
    }

    /// Scans every live (non-deleted) resource of `resource_type` for `tenant`
    /// and returns their raw FHIR JSON content.
    ///
    /// Shares the `list_current_keys` walk with bulk export
    /// ([`super::bulk_export`]); used by the in-process SQL-on-FHIR runner to
    /// feed the `helios-sof` engine, and by the SearchParameter overlay reload
    /// (`reload_stored_cache_for_tenant`). Its GETs go through the
    /// backend-wide read limit ([`Self::get_json_object_limited`]), while bulk
    /// export keeps its own fan-out (`bulk_write_concurrency`).
    ///
    /// Fetches concurrently under the backend-wide read limit
    /// (`scan_concurrency`, `HFS_S3_SCAN_CONCURRENCY`, #2063) — a resource type
    /// can hold thousands of objects (every seeded spec `SearchParameter` is a
    /// real, individually-keyed object here, indistinguishable from a stored
    /// one), and one GET per object sequentially turned a same-tenant
    /// SearchParameter write into a ~30s stall that Inferno's client then timed
    /// out on (#787).
    pub(crate) async fn scan_live_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<Vec<Value>> {
        Ok(self
            .scan_live_stored(tenant, resource_type)
            .await?
            .into_iter()
            .map(|resource| resource.content().clone())
            .collect())
    }

    /// [`Self::scan_live_resources`] with the storage envelope kept (version,
    /// timestamps), for callers that hand the resources back as search matches.
    pub(crate) async fn scan_live_stored(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<Vec<StoredResource>> {
        use futures::stream::{self, StreamExt};

        let location = self.resource_location(tenant).await?;
        let keys = self
            .list_current_keys(&location, Some(resource_type))
            .await?;

        let bucket = &location.bucket;
        let fetched: Vec<StorageResult<Option<(StoredResource, ObjectMetadata)>>> =
            stream::iter(keys)
                .map(|key| async move {
                    self.get_json_object_limited::<StoredResource>(bucket, &key)
                        .await
                })
                .buffer_unordered(self.scan_concurrency())
                .collect()
                .await;

        let mut resources = Vec::new();
        for result in fetched {
            let Some((resource, _)) = result? else {
                continue;
            };
            if resource.is_deleted() {
                continue;
            }
            resources.push(resource);
        }
        Ok(resources)
    }

    /// The live resources `criteria` select, at most two — one match and
    /// "more than one" are all a conditional create distinguishes. `_id`
    /// criteria alone read the objects they name; an `identifier` criterion
    /// walks the type's prefix the way [`Self::scan_live_stored`] does, but
    /// stops fetching at the second match.
    async fn conditional_matches(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        criteria: &super::conditional::ScanCriteria,
    ) -> StorageResult<Vec<StoredResource>> {
        use futures::stream::{self, StreamExt};

        if criteria.is_empty() {
            return Ok(Vec::new());
        }
        let location = self.resource_location(tenant).await?;
        let keys = match criteria.candidate_ids() {
            Some(ids) => ids
                .iter()
                .map(|id| location.keyspace.current_resource_key(resource_type, id))
                .collect(),
            None => {
                self.list_current_keys(&location, Some(resource_type))
                    .await?
            }
        };
        let bucket = &location.bucket;
        let mut fetched = stream::iter(keys)
            .map(|key| async move {
                self.get_json_object_limited::<StoredResource>(bucket, &key)
                    .await
            })
            .buffer_unordered(self.scan_concurrency());
        let mut matches = Vec::with_capacity(2);
        while let Some(result) = fetched.next().await {
            let Some((stored, _)) = result? else {
                continue;
            };
            if stored.is_deleted() || !criteria.matches(stored.content()) {
                continue;
            }
            matches.push(stored);
            if matches.len() >= 2 {
                break;
            }
        }
        Ok(matches)
    }

    /// Reloads one tenant's stored active SearchParameters into the sync
    /// `stored_by_tenant` cache, then drops that tenant's cached registry so
    /// it rebuilds against the fresh overlay on next access.
    ///
    /// Runs inside the same `create`/`update`/`delete`/`restore_deleted` call
    /// that wrote the SearchParameter (see `maybe_reload_search_param_cache`),
    /// so — unlike a database-backed backend that could just invalidate and
    /// let a live query resolve it lazily — this scan (`scan_live_resources`,
    /// backed by S3's strongly-consistent LIST+GET) completes and the overlay
    /// is already correct before the write call returns to its caller (#787).
    pub(crate) async fn reload_stored_cache_for_tenant(
        &self,
        tenant: &TenantContext,
    ) -> StorageResult<usize> {
        use crate::search::registry::{SearchParameterSource, SearchParameterStatus};

        let loader = SearchParameterLoader::new(FhirVersion::default_enabled());
        let resources = self.scan_live_resources(tenant, "SearchParameter").await?;

        let mut defs = Vec::new();
        for json in &resources {
            if let Ok(mut def) = loader.parse_resource(json) {
                if def.status == SearchParameterStatus::Active {
                    def.source = SearchParameterSource::Stored;
                    defs.push(def);
                }
            }
        }
        let count = defs.len();

        let tenant_id = tenant.tenant_id().as_str();
        self.stored_by_tenant
            .write()
            .insert(tenant_id.to_string(), defs);
        self.registries.invalidate(tenant_id);
        Ok(count)
    }

    /// Reloads every registered tenant's stored SearchParameters (startup and
    /// the TTL refresh, #235 — S3 never had this at all before #787, since
    /// there was nothing real to refresh). Unlike a database's single
    /// unfiltered query, S3 has no tenant-independent listing, so this
    /// enumerates tenants first (`list_tenants`) and reloads each in turn.
    pub(crate) async fn reload_stored_cache(&self) -> StorageResult<usize> {
        let tenant_ids: Vec<String> = match self.list_tenants().await {
            Ok(records) => records.into_iter().map(|r| r.id).collect(),
            Err(e) => {
                tracing::warn!("Listing tenants for SearchParameter cache reload failed: {e}");
                Vec::new()
            }
        };

        let mut total = 0;
        for tenant_id in tenant_ids {
            let tenant =
                TenantContext::new(TenantId::new(&tenant_id), TenantPermissions::full_access());
            match self.reload_stored_cache_for_tenant(&tenant).await {
                Ok(count) => total += count,
                Err(e) => {
                    tracing::warn!(tenant = %tenant_id, "SearchParameter cache reload failed: {e}")
                }
            }
        }
        Ok(total)
    }

    /// TTL-cache refresh (#235): reload the stored-param cache and drop the
    /// cached per-tenant registries.
    pub async fn refresh_stored_search_parameters(&self) -> StorageResult<usize> {
        self.reload_stored_cache().await
    }

    /// Reloads `tenant`'s stored-param cache when `resource_type` is
    /// `SearchParameter` and the write can affect that tenant's overlay.
    /// `resource` is only consulted for creates — `create_affects_overlay`
    /// gates out inert writes (e.g. re-seeding a spec copy); update, delete,
    /// and restore always reload unconditionally, mirroring every other
    /// backend's SearchParameter write hooks (#787).
    async fn maybe_reload_search_param_cache(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource: Option<&Value>,
    ) {
        if resource_type != "SearchParameter" {
            return;
        }
        let affects_overlay = match resource {
            Some(r) => self.registries.create_affects_overlay(r),
            None => true,
        };
        if !affects_overlay {
            return;
        }
        if let Err(e) = self.reload_stored_cache_for_tenant(tenant).await {
            tracing::warn!("SearchParameter cache reload failed: {e}");
        }
    }

    /// Reads one history entry from its index event key, or `None` when the
    /// event or its version snapshot is gone.
    ///
    /// Only called from the page fan-out of [`Self::history_page_for_events`],
    /// so both GETs go through the backend-wide read limit (one permit each,
    /// never held across the two).
    async fn load_history_entry(
        &self,
        location: &ResourceLocation,
        event_key: &str,
    ) -> StorageResult<Option<HistoryEntry>> {
        let Some((event, _)) = self
            .get_json_object_limited::<HistoryIndexEvent>(&location.bucket, event_key)
            .await?
        else {
            return Ok(None);
        };
        self.load_history_entry_for_event(location, event).await
    }

    /// Reads the version snapshot an already-loaded index event points at, or
    /// `None` when the snapshot is gone.
    ///
    /// Only called from the page fan-out of [`Self::history_page_for_events`];
    /// the GET goes through the backend-wide read limit.
    async fn load_history_entry_for_event(
        &self,
        location: &ResourceLocation,
        event: HistoryIndexEvent,
    ) -> StorageResult<Option<HistoryEntry>> {
        let history_key = location.keyspace.history_version_key(
            &event.resource_type,
            &event.id,
            &event.version_id,
        );
        Ok(self
            .get_json_object_limited::<StoredResource>(&location.bucket, &history_key)
            .await?
            .map(|(resource, _)| HistoryEntry {
                resource,
                method: event.method,
                timestamp: event.timestamp,
            }))
    }

    /// Pages the history index events under `prefix` without reading them all.
    ///
    /// Event keys start with the event time in milliseconds, so one LIST is
    /// enough to order and window the feed, and `since` / `before` are decided
    /// from the key for every event except those in the single millisecond a
    /// bound falls in. Only those boundary events, events whose key does not
    /// parse, and — when deletes are excluded — every event in the window need
    /// their index body (the key carries neither the sub-millisecond time nor
    /// the delete flag), and only that small body is read for them, never the
    /// version snapshot. The snapshots are then fetched for the requested page
    /// alone. Every GET runs concurrently, in page order. The reported `total`
    /// counts the index events that pass the filters.
    ///
    /// This is what keeps system `_history` on an S3 primary inside the
    /// request timeout: the work is bounded by the page, not by how many
    /// mutations the tenant has ever made (#1356).
    ///
    /// `objects` is the already-listed index (one flat prefix under `V1`, the
    /// merged shards or `history/type/` under `V2`), so the same windowing
    /// serves every layout.
    pub(crate) async fn history_page_for_events(
        &self,
        location: &ResourceLocation,
        objects: Vec<ListObjectItem>,
        params: &HistoryParams,
    ) -> StorageResult<HistoryPage> {
        use futures::StreamExt;

        // A bound at millisecond precision. An event's key millis is the floor
        // of its timestamp, so the key alone decides `timestamp >= since` and
        // `timestamp < before` for every millisecond other than the bound's own.
        let since_ms = params.since.map(|t| t.timestamp_millis());
        let before_ms = params.before.map(|t| t.timestamp_millis());

        // One candidate per key that may be on the feed, in LIST order; `event`
        // is filled for the ones whose index body had to be read.
        struct Candidate {
            millis: i64,
            key: String,
            event: Option<HistoryIndexEvent>,
            keep: bool,
        }

        let mut candidates: Vec<Candidate> = Vec::with_capacity(objects.len());
        let mut undecided: Vec<usize> = Vec::new();
        for object in objects {
            let key = object.key;
            match parse_millis_from_event_key(&key) {
                Some(millis) => {
                    let below = since_ms.is_some_and(|since| millis < since);
                    let above = before_ms.is_some_and(|before| millis > before);
                    if below || above {
                        continue;
                    }
                    let on_boundary = since_ms == Some(millis) || before_ms == Some(millis);
                    if on_boundary || !params.include_deleted {
                        undecided.push(candidates.len());
                    }
                    candidates.push(Candidate {
                        millis,
                        key,
                        event: None,
                        keep: true,
                    });
                }
                None => {
                    undecided.push(candidates.len());
                    candidates.push(Candidate {
                        millis: 0,
                        key,
                        event: None,
                        keep: true,
                    });
                }
            }
        }

        // Read the index bodies the key could not decide, concurrently and in
        // order, then apply the exact filters to them.
        let bucket = &location.bucket;
        let undecided_keys: Vec<String> = undecided
            .iter()
            .map(|&i| candidates[i].key.clone())
            .collect();
        let events = futures::stream::iter(undecided_keys)
            .map(|key| async move {
                self.get_json_object_limited::<HistoryIndexEvent>(bucket, &key)
                    .await
                    .map(|found| found.map(|(event, _)| event))
            })
            .buffered(self.scan_concurrency())
            .collect::<Vec<_>>()
            .await;

        for (&i, event) in undecided.iter().zip(events) {
            let candidate = &mut candidates[i];
            match event? {
                Some(event) => {
                    candidate.keep = (params.include_deleted || !event.deleted)
                        && params.since.is_none_or(|since| event.timestamp >= since)
                        && params.before.is_none_or(|before| event.timestamp < before);
                    candidate.millis = event.timestamp.timestamp_millis();
                    candidate.event = Some(event);
                }
                // The event object vanished between LIST and GET.
                None => candidate.keep = false,
            }
        }
        candidates.retain(|c| c.keep);

        // Newest first; ties within a millisecond are ordered by file name and
        // then full key, never by LIST order, so the order does not depend on
        // how the shards were merged. Under `V1` (one prefix) this is the
        // order the LIST gave.
        candidates.sort_by(|a, b| {
            b.millis
                .cmp(&a.millis)
                .then_with(|| event_file_name(&a.key).cmp(event_file_name(&b.key)))
                .then_with(|| a.key.cmp(&b.key))
        });
        let total = candidates.len();
        let offset = decode_pagination_offset(&params.pagination)?;
        let count = params.pagination.count as usize;
        let end = offset.saturating_add(count).min(total);

        let items = if offset >= total {
            Vec::new()
        } else {
            let page: Vec<Candidate> = candidates.drain(offset..end).collect();
            futures::stream::iter(page)
                .map(|candidate| async move {
                    match candidate.event {
                        Some(event) => self.load_history_entry_for_event(location, event).await,
                        None => self.load_history_entry(location, &candidate.key).await,
                    }
                })
                .buffered(self.scan_concurrency())
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .collect::<StorageResult<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect()
        };

        Self::history_page_from(items, total, offset, end, count)
    }

    /// Ensures the resource JSON contains the correct `resourceType` and `id`
    /// fields, inserting them if they are absent or incorrect.
    pub(crate) fn ensure_resource_shape(
        &self,
        resource_type: &str,
        id: &str,
        mut resource: Value,
    ) -> Value {
        if let Some(object) = resource.as_object_mut() {
            object.insert(
                "resourceType".to_string(),
                Value::String(resource_type.to_string()),
            );
            object.insert("id".to_string(), Value::String(id.to_string()));
        }
        resource
    }

    /// Brings a soft-deleted resource back to life with new content.
    ///
    /// FHIR permits a deleted resource to be restored by a subsequent update
    /// ([http.html#delete](https://hl7.org/fhir/http.html#delete)), so a `PUT`
    /// onto a deleted id must succeed instead of failing with `Gone`. The
    /// restored resource continues the existing version chain (the deletion
    /// record keeps its version, the restore gets the next one) and keeps the
    /// FHIR version the resource was originally stored under.
    ///
    /// Returns `NotFound` if no deleted object is present — the caller has
    /// already established one exists, so that only happens under a concurrent
    /// write.
    async fn restore_deleted(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        tenant.check_permission(Operation::Update, resource_type)?;

        let location = self.resource_location(tenant).await?;
        let current_key = location.keyspace.current_resource_key(resource_type, id);

        let Some(actual) = self
            .load_current_with_meta(tenant, resource_type, id)
            .await?
        else {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }));
        };

        if !actual.resource.is_deleted() {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }));
        }

        let deleted_version = actual.resource.version_id().to_string();
        let new_content = self.ensure_resource_shape(resource_type, id, resource);
        // `new_version` clears `deleted_at` — the exact inverse of the
        // `mark_deleted` performed by `delete` — while keeping the original
        // creation time and FHIR version and taking the next version number.
        let restored = actual
            .resource
            .new_version(new_content, ResourceMethod::Put);

        let payload = self.serialize_json(&restored)?;
        match self
            .put_json_object(
                &location.bucket,
                &current_key,
                &payload,
                actual.etag.as_deref(),
                None,
            )
            .await
        {
            Ok(_) => {
                self.put_history_and_indexes(&location, &restored, HistoryMethod::Put)
                    .await?;
                self.maybe_reload_search_param_cache(
                    tenant,
                    resource_type,
                    Some(restored.content()),
                )
                .await;
                Ok(restored)
            }
            Err(StorageError::Backend(BackendError::QueryError { .. })) => {
                let latest = self
                    .load_current_with_meta(tenant, resource_type, id)
                    .await?
                    .map(|v| v.resource.version_id().to_string())
                    .unwrap_or_else(|| "unknown".to_string());
                Err(StorageError::Concurrency(
                    ConcurrencyError::VersionConflict {
                        resource_type: resource_type.to_string(),
                        id: id.to_string(),
                        expected_version: deleted_version,
                        actual_version: latest,
                    },
                ))
            }
            Err(err) => Err(err),
        }
    }

    /// Restores a resource snapshot as the latest version.
    ///
    /// If a current version exists (including tombstones), this writes a new
    /// version from that current pointer. If the resource is missing, this
    /// recreates version `1` from the snapshot content.
    pub(crate) async fn restore_resource_from_snapshot(
        &self,
        tenant: &TenantContext,
        snapshot: &StoredResource,
    ) -> StorageResult<StoredResource> {
        let location = self.resource_location_for_write(tenant).await?;
        let resource_type = snapshot.resource_type();
        let id = snapshot.id();
        let current_key = location.keyspace.current_resource_key(resource_type, id);

        let content = self.ensure_resource_shape(resource_type, id, snapshot.content().clone());

        if let Some(current) = self
            .load_current_with_meta(tenant, resource_type, id)
            .await?
        {
            let restored = current.resource.new_version(content, ResourceMethod::Put);
            let payload = self.serialize_json(&restored)?;
            self.put_json_object(
                &location.bucket,
                &current_key,
                &payload,
                current.etag.as_deref(),
                None,
            )
            .await?;
            self.put_history_and_indexes(&location, &restored, HistoryMethod::Put)
                .await?;
            Ok(restored)
        } else {
            let restored = StoredResource::new(
                resource_type,
                id,
                tenant.tenant_id().clone(),
                content,
                snapshot.fhir_version(),
            );
            let payload = self.serialize_json(&restored)?;
            self.put_json_object(&location.bucket, &current_key, &payload, None, Some("*"))
                .await?;
            self.put_history_and_indexes(&location, &restored, HistoryMethod::Post)
                .await?;
            Ok(restored)
        }
    }
}

#[async_trait]
impl ResourceStorage for S3Backend {
    fn backend_name(&self) -> &'static str {
        "s3"
    }

    async fn readiness_check(&self) -> Result<(), BackendError> {
        <Self as crate::core::Backend>::health_check(self).await
    }

    fn is_cluster_shared(&self) -> bool {
        // S3 is a networked object store shared by every instance; `count` (and
        // thus the console `count_by_types` totals) reads the shared bucket, so
        // the counts this backend produces are cluster-consistent.
        true
    }

    fn sof_terminology_store(
        &self,
    ) -> Option<std::sync::Arc<dyn crate::core::sof_terminology::SofTerminologyStore>> {
        Some(std::sync::Arc::new(self.clone()))
    }

    fn subscription_authority_store(
        &self,
    ) -> Option<std::sync::Arc<dyn crate::core::subscription_authority::SubscriptionAuthorityStore>>
    {
        Some(std::sync::Arc::new(self.clone()))
    }

    fn sof_runner(&self) -> Option<std::sync::Arc<dyn crate::core::sof_runner::SofRunner>> {
        use crate::sof::in_process::{InProcessSofRunner, ResourceScan};
        use crate::sof::reference_resolver::StorageBackedResolver;
        // S3 is object storage with no query engine, so SQL-on-FHIR runs
        // in-process over the scanned resources via the `helios-sof` engine.
        let scan: std::sync::Arc<dyn ResourceScan> = std::sync::Arc::new(self.clone());
        // Enable storage-backed `resolve()`: the same S3 backend serves as the
        // tenant-scoped reference resolver, so a view's `reference.resolve()` can
        // dereference a stored `Type/id` that is not in the scanned set.
        let resolver = std::sync::Arc::new(StorageBackedResolver::new(
            std::sync::Arc::new(self.clone()),
            crate::sof::in_process::BATCH_REFERENCE_FANOUT,
        ));
        tracing::info!(
            runner = "s3-in-process",
            fhir_version = ?self.fhir_version,
            "Creating SofRunner"
        );
        Some(std::sync::Arc::new(
            InProcessSofRunner::new(scan, self.fhir_version, "s3-in-process")
                .with_reference_resolver(resolver),
        ))
    }

    fn resource_scan(&self) -> Option<std::sync::Arc<dyn crate::sof::in_process::ResourceScan>> {
        Some(std::sync::Arc::new(self.clone()))
    }

    async fn create(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource: Value,
        fhir_version: FhirVersion,
    ) -> StorageResult<StoredResource> {
        tenant.check_permission(Operation::Create, resource_type)?;

        let location = self.resource_location_for_write(tenant).await?;

        let id = resource
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| Uuid::new_v4().to_string());

        let current_key = location.keyspace.current_resource_key(resource_type, &id);

        if self
            .client
            .head_object(&location.bucket, &current_key)
            .await
            .map_err(|e| self.map_client_error(e))?
            .is_some()
        {
            return Err(StorageError::Resource(ResourceError::AlreadyExists {
                resource_type: resource_type.to_string(),
                id,
            }));
        }

        match self
            .put_new_resource(
                tenant,
                &location,
                resource_type,
                &id,
                resource,
                fhir_version,
            )
            .await?
        {
            Some(stored) => Ok(stored),
            None => Err(StorageError::Resource(ResourceError::AlreadyExists {
                resource_type: resource_type.to_string(),
                id,
            })),
        }
    }

    async fn create_or_update(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        resource: Value,
        fhir_version: FhirVersion,
    ) -> StorageResult<(StoredResource, bool)> {
        match self.read(tenant, resource_type, id).await {
            Ok(Some(current)) => {
                let updated = self.update(tenant, &current, resource).await?;
                Ok((updated, false))
            }
            Ok(None) => {
                let created = self
                    .create(
                        tenant,
                        resource_type,
                        self.ensure_resource_shape(resource_type, id, resource),
                        fhir_version,
                    )
                    .await?;
                Ok((created, true))
            }
            // A deleted resource is brought back to life by a subsequent update
            // (FHIR http.html#delete), continuing the existing version chain
            // rather than being rejected with `Gone`.
            Err(StorageError::Resource(ResourceError::Gone { .. })) => {
                let restored = self
                    .restore_deleted(tenant, resource_type, id, resource)
                    .await?;
                Ok((restored, true))
            }
            Err(err) => Err(err),
        }
    }

    async fn read(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<Option<StoredResource>> {
        let Some(current) = self
            .load_current_with_meta(tenant, resource_type, id)
            .await?
        else {
            return Ok(None);
        };

        if current.resource.is_deleted() {
            return Err(StorageError::Resource(ResourceError::Gone {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
                deleted_at: current.resource.deleted_at(),
            }));
        }

        Ok(Some(current.resource))
    }

    async fn update(
        &self,
        tenant: &TenantContext,
        current: &StoredResource,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        // Tags and security labels the update leaves out are kept (#2562).
        let mut resource = resource;
        merge_update_meta(current.content(), &mut resource);
        self.store_update(tenant, current, resource).await
    }

    async fn update_verbatim(
        &self,
        tenant: &TenantContext,
        current: &StoredResource,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        self.store_update(tenant, current, resource).await
    }

    async fn delete(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<()> {
        self.soft_delete(tenant, resource_type, id, None).await
    }

    async fn delete_versioned(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: &str,
    ) -> StorageResult<()> {
        self.soft_delete(tenant, resource_type, id, Some(expected_version))
            .await
    }

    async fn count(
        &self,
        tenant: &TenantContext,
        resource_type: Option<&str>,
    ) -> StorageResult<u64> {
        use futures::stream::{self, StreamExt};

        let location = self.resource_location(tenant).await?;
        let keys = self.list_current_keys(&location, resource_type).await?;

        // One GET per current pointer to skip deleted resources, fanned out
        // like the scans: the conformance seed counts each type on every
        // start (#1838), and ~1,400 sequential GETs per tenant is a slow boot
        // on real S3.
        let bucket = &location.bucket;
        let mut reads = stream::iter(keys)
            .map(|key| async move {
                self.get_json_object_limited::<StoredResource>(bucket, &key)
                    .await
            })
            .buffer_unordered(self.scan_concurrency());
        let mut count = 0u64;
        while let Some(read) = reads.next().await {
            if let Some((resource, _)) = read? {
                if !resource.is_deleted() {
                    count += 1;
                }
            }
        }

        Ok(count)
    }

    async fn count_by_tenant(&self) -> StorageResult<Vec<(String, u64)>> {
        // Feeds tenant discovery on the maintenance page (#330): tenants whose
        // data outlives their registration must stay visible and purgeable.
        //
        // LIST-only by design — one delimiter LIST enumerates the tenant
        // prefixes, then paginated LISTs count each tenant's current-pointer
        // objects. No per-object GETs (see #326), which means delete tombstones
        // are counted too: a tombstone is still an object in the bucket, and
        // "this tenant still has purgeable data" is exactly what this count
        // exists to say.
        //
        // `BucketPerTenant` stays unsupported (empty result), matching the
        // tenant-registry carve-out for that mode: tenants live in a static
        // bucket map there, so there is no bucket to discover strays in.
        let super::config::S3TenancyMode::PrefixPerTenant { bucket } = &self.config.tenancy_mode
        else {
            return Ok(Vec::new());
        };

        let root = match self.global_prefix() {
            Some(prefix) => format!("{}/", prefix),
            None => String::new(),
        };

        let tenant_prefixes = self
            .client
            .list_common_prefixes(bucket, &root, "/")
            .await
            .map_err(|e| self.map_client_error(e))?;

        let mut out = Vec::new();
        for tenant_prefix in tenant_prefixes {
            let segment = tenant_prefix
                .strip_prefix(&root)
                .unwrap_or(&tenant_prefix)
                .trim_end_matches('/');
            if segment.is_empty() {
                continue;
            }

            // Only the resources namespace: non-tenant top-level groups (the
            // tenant registry, user settings, bulk-submit state) have no
            // `resources/` subtree and naturally count zero.
            let resources_prefix = format!("{}resources/", tenant_prefix);
            let mut count = 0u64;
            let mut continuation: Option<String> = None;
            loop {
                let page = self
                    .client
                    .list_objects(bucket, &resources_prefix, continuation.as_deref(), None)
                    .await
                    .map_err(|e| self.map_client_error(e))?;
                count += page
                    .items
                    .iter()
                    .filter(|item| item.key.ends_with("/current.json"))
                    .count() as u64;
                match page.next_continuation_token {
                    Some(token) => continuation = Some(token),
                    None => break,
                }
            }

            if count > 0 {
                out.push((segment.to_string(), count));
            }
        }

        Ok(out)
    }

    async fn discover_tenants(
        &self,
        req: &crate::core::DiscoveryRequest,
    ) -> StorageResult<crate::core::TenantDiscovery> {
        // Presence, not counts (#1672): one delimiter page enumerates tenant
        // groups and one `MaxKeys=1` LIST of `<group>resources/` per group
        // proves data, so the work is O(groups), independent of how many
        // resources each tenant holds. `/admin/tenants` and the console tenant
        // metrics read this (#1913); `count_by_tenant` above keeps its
        // exhaustive current-pointer count for its remaining callers.
        //
        // `BucketPerTenant` is a capability boundary, not an empty store:
        // tenants live in a static bucket map there, and enumerating account
        // buckets to find strays is out of bounds.
        let super::config::S3TenancyMode::PrefixPerTenant { bucket } = &self.config.tenancy_mode
        else {
            return Ok(crate::core::TenantDiscovery::unsupported(
                "s3-bucket-per-tenant-discovery",
            ));
        };
        self.discover_tenant_groups(bucket, req).await
    }

    async fn tenant_has_resources(&self, tenant: &TenantContext) -> StorageResult<bool> {
        // The tenant-scoped counterpart of `count_by_tenant` above (#1912), so
        // it shares that method's scope: bucket-per-tenant mode discovers
        // nothing there, and answers `false` here.
        if !matches!(
            self.config.tenancy_mode,
            super::config::S3TenancyMode::PrefixPerTenant { .. }
        ) {
            return Ok(false);
        }

        // The same `MaxKeys=1` presence probe `discover_tenants` runs per group
        // (#1672), aimed at this tenant's own `resources/` prefix: presence,
        // not a count, and no GETs. Any object there is resource data — a
        // current pointer (a delete tombstone included, as in
        // `count_by_tenant`) or a version beside it — and is what
        // `purge_tenant_data` sweeps. An empty but truncated page proves
        // nothing, so the probe follows its continuation token until a key
        // appears or the listing ends.
        let location = self.tenant_location(tenant)?;
        let resources = location.keyspace.resources_prefix();
        let mut continuation = None;
        loop {
            match self
                .probe_resources(&location.bucket, &resources, continuation.as_deref())
                .await?
            {
                ProbeOutcome::Present => return Ok(true),
                ProbeOutcome::Absent => return Ok(false),
                ProbeOutcome::Undecided(token) => continuation = Some(token),
            }
        }
    }

    // ---- Tenant registry ----------------------------------------------------
    //
    // One JSON object per registered tenant at `[prefix/]tenants/<id>.json`,
    // outside any tenant prefix (see `S3Backend::registry_location`). In
    // bucket-per-tenant mode without a default system bucket there is nowhere
    // cross-tenant to keep the records, so the registry is unsupported there.

    fn bulk_write_concurrency(&self) -> usize {
        // One PUT per resource; S3 absorbs parallel writers trivially, and this
        // turns a ~1.4k-object conformance seed from minutes into seconds.
        // Reads fan out under `scan_concurrency` instead (#2063).
        32
    }

    fn supports_tenant_registry(&self) -> bool {
        self.registry_location().is_some()
    }

    async fn list_tenants(&self) -> StorageResult<Vec<crate::core::TenantRecord>> {
        let Some(location) = self.registry_location() else {
            return Ok(Vec::new());
        };
        let prefix = location.keyspace.tenant_registry_prefix();
        let items = self.list_direct_children(&location.bucket, &prefix).await?;
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            if !item.key.ends_with(".json") {
                continue;
            }
            // Registry records are direct children of the registry prefix; every
            // tenant-scoped key is nested at least one segment deeper (see
            // `S3Keyspace::tenant_registry_prefix`). The delimited listing above
            // already returns direct children only, so a large legacy tenant
            // named `tenants` costs no LIST of its own data (#1672); this check
            // stays as the guard that keeps that tenant's resource and history
            // objects from ever reading back as registry records (issue #271).
            let Some(relative) = item.key.strip_prefix(&prefix) else {
                continue;
            };
            if relative.contains('/') {
                continue;
            }
            match self
                .get_json_object::<crate::core::TenantRecord>(&location.bucket, &item.key)
                .await
            {
                Ok(Some((record, _))) => out.push(record),
                Ok(None) => {}
                // Degrade per record only for a payload we cannot parse — a
                // foreign object, a truncated write, a future schema change.
                // One such object must not make the whole tenant list fail
                // permanently, which is the unrecoverable half of #271.
                //
                // Transport and permission failures still propagate: silently
                // dropping a tenant because S3 hiccuped would under-report the
                // registry, which is worse than returning an error the caller
                // can retry.
                Err(StorageError::Backend(BackendError::SerializationError { message })) => {
                    tracing::warn!(
                        key = %item.key,
                        error = %message,
                        "skipping unparseable tenant registry record"
                    );
                }
                Err(e) => return Err(e),
            }
        }
        // A tenant registered before the `sanitize` fix and re-registered after it
        // would have a record under both key shapes; report it once, keeping the
        // earliest registration. Group by id first — `dedup_by` only collapses
        // adjacent entries, and the display order below is by timestamp.
        out.sort_by(|a, b| {
            a.id.cmp(&b.id)
                .then_with(|| a.created_at.cmp(&b.created_at))
        });
        out.dedup_by(|a, b| a.id == b.id);
        out.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(out)
    }

    async fn get_tenant(&self, id: &str) -> StorageResult<Option<crate::core::TenantRecord>> {
        let Some(location) = self.registry_location() else {
            return Ok(None);
        };
        let key = location.keyspace.tenant_registry_key(id);
        if let Some((record, _)) = self
            .get_json_object::<crate::core::TenantRecord>(&location.bucket, &key)
            .await?
        {
            return Ok(Some(record));
        }
        // Fall back to the pre-escaping key so records written before the
        // `sanitize` fix stay readable. Only ids containing `/`, `\`, or space
        // differ between the two shapes, so this is a miss-only extra GET for
        // every other tenant.
        let legacy = location.keyspace.legacy_tenant_registry_key(id);
        if legacy == key {
            return Ok(None);
        }
        // The legacy key is ambiguous: `sanitize` mapped `a/b` to `a_b`, which is
        // also the *canonical* key of a tenant literally named `a_b`. So the key
        // alone cannot establish ownership — the record body decides. Without
        // this check the fallback would re-open the very cross-tenant read the
        // escaping change closes.
        Ok(self
            .get_json_object::<crate::core::TenantRecord>(&location.bucket, &legacy)
            .await?
            .map(|(record, _)| record)
            .filter(|record| record.id == id))
    }

    async fn register_tenant(
        &self,
        id: &str,
        display_name: Option<&str>,
    ) -> StorageResult<crate::core::TenantRecord> {
        // Backstop for the canonical tenant-id contract (issue #385). S3 is the
        // backend with the most to lose here: `with_tenant_prefix` gives `/`
        // structural meaning, so tenant `a/resources` would store under
        // `a/resources/…` — inside the prefix tenant `a` lists and
        // `purge_tenant_data("a")` deletes. `TenantId::parse` rejects the
        // reserved segment, making that shape unconstructible.
        self.ensure_canonical_tenant_id(id)?;
        // Bucket-per-tenant: a tenant outside the map has no bucket, so a
        // registration would be a record for a tenant every request then
        // refuses. Refuse the registration instead, with the error that names
        // the fix (map it and restart). The admin handler turns it into a 400.
        self.ensure_tenant_mapped(id)?;
        let location = self
            .registry_location()
            .ok_or_else(|| self.tenant_registry_unsupported())?;
        let record = crate::core::TenantRecord {
            id: id.to_string(),
            display_name: display_name.map(str::to_string),
            // RFC 3339, matching the SQL registries' `created_at` format.
            created_at: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        };
        let key = location.keyspace.tenant_registry_key(id);
        let bytes = self.serialize_json(&record)?;
        // `If-None-Match: *` so a concurrent double-register surfaces as a
        // precondition failure; the admin handler pre-checks existence and
        // returns 409, so reaching here with a duplicate is a race and a 500
        // is acceptable.
        self.put_json_object(&location.bucket, &key, &bytes, None, Some("*"))
            .await?;
        Ok(record)
    }

    async fn deregister_tenant(&self, id: &str) -> StorageResult<bool> {
        crate::tenant::ensure_mutable_tenant(id)?;
        let location = self
            .registry_location()
            .ok_or_else(|| self.tenant_registry_unsupported())?;
        // Delete both key shapes so deregistering a tenant registered before the
        // `sanitize` fix actually removes its record. S3 deletes are silently
        // idempotent, so probe each first to report whether anything was removed.
        //
        // The probe is not just a nicety here: the legacy key is ambiguous —
        // `sanitize` mapped `a/b` to `a_b`, which is also the *canonical* key of
        // a tenant named `a_b` — so the record body must confirm ownership
        // before deleting. Skipping that would make deregistering `a/b` silently
        // destroy `a_b`'s registration.
        let key = location.keyspace.tenant_registry_key(id);
        let legacy = location.keyspace.legacy_tenant_registry_key(id);
        let mut candidates = vec![key.clone()];
        if legacy != key {
            candidates.push(legacy);
        }
        let mut removed = false;
        for candidate in candidates {
            let Some((record, _)) = self
                .get_json_object::<crate::core::TenantRecord>(&location.bucket, &candidate)
                .await?
            else {
                continue;
            };
            if record.id != id {
                continue;
            }
            self.client
                .delete_object(&location.bucket, &candidate)
                .await
                .map_err(|e| self.map_client_error(e))?;
            removed = true;
        }
        Ok(removed)
    }

    async fn purge_tenant_data(&self, id: &str) -> StorageResult<u64> {
        crate::tenant::ensure_mutable_tenant(id)?;
        // Resolve the tenant's data location exactly as request handling does.
        let tenant = TenantContext::new(TenantId::new(id), TenantPermissions::full_access());
        let location = self.resource_location(&tenant).await?;
        let marker_key = location.keyspace.base().layout_marker_key();
        // Count current-version pointers first (tombstones included, mirroring
        // the SQLite purge) so we can report what was removed.
        let removed = self.list_current_keys(&location, None).await?.len() as u64;
        // Sweep resources and history; the bulk submission objects follow below.
        for prefix in [
            location.keyspace.resources_prefix(),
            location.keyspace.history_root_prefix(),
        ] {
            for item in self.list_objects_all(&location.bucket, &prefix).await? {
                // The layout marker is the tenant's keyspace identity, not
                // data: other instances have it cached, so deleting it would
                // let a later write choose a different layout than the
                // objects they still resolve to.
                if item.key == marker_key {
                    continue;
                }
                self.client
                    .delete_object(&location.bucket, &item.key)
                    .await
                    .map_err(|e| self.map_client_error(e))?;
            }
        }
        // Bulk Data Submit state, including the raw input batches and the full
        // prior bodies in the change log (#2279), and the provider-side
        // submission documents. Two explicit prefixes, not the whole `bulk/`
        // root, so the terminology registry keeps its own ordered purge below.
        let base = location.keyspace.base();
        self.delete_prefix(&location.bucket, &base.submit_root_prefix())
            .await?;
        self.delete_prefix(&location.bucket, &base.bulk_provider_prefix())
            .await?;
        self.pin_legacy_layout_after_purge(&location, &marker_key)
            .await?;
        // SQL query terminology relations live under the tenant's `bulk/`
        // root, which the sweep above leaves alone (#2185).
        self.purge_tenant_sof_terminology(&tenant).await?;
        // So do the recorded authorities of its Subscription writers (#3021).
        self.purge_tenant_subscription_authority(&tenant).await?;
        // Per-user settings live outside every tenant prefix (they are
        // user-global), so the sweep above structurally cannot reach them — see
        // `S3Keyspace::user_settings_key`. They nonetheless hold PHI-derived
        // query strings belonging to this tenant, so each object is *edited* to
        // drop this tenant's subtree (issue #313). Never deleted: the same object
        // holds other tenants' content and the user's global preferences.
        let settings = crate::core::SettingsStore::purge_tenant_settings(self, id).await?;
        if settings > 0 {
            tracing::info!(
                tenant = %id,
                objects = settings,
                "purged tenant-scoped content from user settings objects"
            );
        }
        Ok(removed)
    }
}

impl S3Backend {
    /// Stores `resource` as the next version of `current`, exactly as given.
    ///
    /// The body of both [`ResourceStorage::update`] (which merges `current`'s
    /// tags and security labels in first, #2562) and
    /// [`ResourceStorage::update_verbatim`].
    async fn store_update(
        &self,
        tenant: &TenantContext,
        current: &StoredResource,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        let resource_type = current.resource_type();
        tenant.check_permission(Operation::Update, resource_type)?;

        let location = self.resource_location(tenant).await?;
        let id = current.id();
        let current_key = location.keyspace.current_resource_key(resource_type, id);

        let Some(actual) = self
            .load_current_with_meta(tenant, resource_type, id)
            .await?
        else {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }));
        };

        if actual.resource.is_deleted() {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }));
        }

        if actual.resource.version_id() != current.version_id() {
            return Err(StorageError::Concurrency(
                ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: current.version_id().to_string(),
                    actual_version: actual.resource.version_id().to_string(),
                },
            ));
        }

        let new_content = self.ensure_resource_shape(resource_type, id, resource);
        let updated = actual
            .resource
            .new_version(new_content, ResourceMethod::Put);

        let payload = self.serialize_json(&updated)?;
        match self
            .put_json_object(
                &location.bucket,
                &current_key,
                &payload,
                actual.etag.as_deref(),
                None,
            )
            .await
        {
            Ok(_) => {
                self.put_history_and_indexes(&location, &updated, HistoryMethod::Put)
                    .await?;
                self.maybe_reload_search_param_cache(tenant, resource_type, None)
                    .await;
                Ok(updated)
            }
            Err(StorageError::Backend(BackendError::QueryError { .. })) => {
                let latest = self
                    .load_current_with_meta(tenant, resource_type, id)
                    .await?
                    .map(|v| v.resource.version_id().to_string())
                    .unwrap_or_else(|| "unknown".to_string());
                Err(StorageError::Concurrency(
                    ConcurrencyError::VersionConflict {
                        resource_type: resource_type.to_string(),
                        id: id.to_string(),
                        expected_version: current.version_id().to_string(),
                        actual_version: latest,
                    },
                ))
            }
            Err(err) => Err(err),
        }
    }
}

// ============================================================================
// Tenant discovery (#1672)
// ============================================================================

/// Most presence probes one discovery call keeps in flight. Small on purpose:
/// discovery runs in the background next to request traffic (the original QA
/// run was an import), and the budget, not the fan-out, bounds the total work.
const DISCOVERY_PROBE_CONCURRENCY: usize = 8;

/// Entries per delimiter page of tenant groups: S3's own per-response maximum.
const DISCOVERY_PAGE_KEYS: i32 = 1000;

/// The smallest request budget that can make progress: one delimiter page plus
/// one presence probe. Smaller budgets are raised to it, so a resumed walk
/// advances instead of returning the same cursor forever (unless one probe
/// alone needs more requests than the budget; see `discover_tenant_groups`).
const MIN_DISCOVERY_REQUESTS: u32 = 2;

/// The `StartAfter` key that resumes a delimited listing just past `entry`
/// (a full key or common prefix).
///
/// `StartAfter` compares against object keys, and every key inside a group
/// sorts after the group's own prefix, so resuming from the prefix `acme/`
/// itself could list the group again. Replacing its trailing `/` with the next
/// byte, `0`, gives a bound past every `acme/…` key and before every later
/// group (`acme0/` still sorts after it). The only key it skips is the one
/// equal to the bound, `acme0`: a direct object, never a group.
fn start_after_entry(entry: &str) -> String {
    match entry.strip_suffix('/') {
        Some(group) => format!("{group}0"),
        None => entry.to_string(),
    }
}

/// The greatest entry of a delimited page, from which the next page resumes.
fn last_page_entry(page: &super::client::DelimitedListPage) -> Option<&str> {
    let group = page.common_prefixes.last().map(String::as_str);
    let item = page.items.last().map(|item| item.key.as_str());
    group.max(item)
}

/// What a presence probe of one `<group>resources/` prefix has shown so far.
enum ProbeOutcome {
    /// At least one object exists under the prefix.
    Present,
    /// The listing ended with no object under the prefix.
    Absent,
    /// The page came back empty but truncated: S3 may return fewer keys than
    /// `MaxKeys`, even none, with a continuation token (a run of delete
    /// markers on a versioned bucket, lifecycle-expired objects awaiting
    /// removal). Nothing is proven yet; the token continues the listing.
    Undecided(String),
}

impl S3Backend {
    /// One `MaxKeys=1` page of the presence probe of `resources`, continuing
    /// from `continuation` when given.
    async fn probe_resources(
        &self,
        bucket: &str,
        resources: &str,
        continuation: Option<&str>,
    ) -> StorageResult<ProbeOutcome> {
        let page = self
            .client
            .list_objects(bucket, resources, continuation, Some(1))
            .await
            .map_err(|e| self.map_client_error(e))?;
        if !page.items.is_empty() {
            return Ok(ProbeOutcome::Present);
        }
        match page.next_continuation_token {
            None => Ok(ProbeOutcome::Absent),
            // Following a token that does not advance would loop forever.
            Some(token) if continuation == Some(token.as_str()) => {
                Err(StorageError::Backend(BackendError::Internal {
                    backend_name: "s3".to_string(),
                    message: format!(
                        "S3 repeated the continuation token of an empty listing of {resources}"
                    ),
                    source: None,
                }))
            }
            Some(token) => Ok(ProbeOutcome::Undecided(token)),
        }
    }

    /// Walks the tenant groups under `[prefix/]` in `bucket`, proving data
    /// presence per group within `req.max_requests` LIST requests.
    ///
    /// - **Cost**: `ceil(groups / 1000)` delimiter pages plus one `MaxKeys=1`
    ///   probe per group. No `GET`s and no walk of any `resources/` subtree.
    ///   `max_requests` counts both kinds; `None` walks to completion.
    /// - **Empty truncated probes**: S3 may answer a probe with no key and a
    ///   continuation token (delete markers on a versioned bucket). That
    ///   proves nothing, so the probe follows the token, one more request per
    ///   page, until a key appears or the listing ends. If the budget runs out
    ///   first, the slice ends `Partial` with a cursor just before that group,
    ///   so the next slice probes it again; it is never reported absent, and
    ///   never under `Complete`. A group whose run of empty pages needs more
    ///   requests than one slice's budget keeps returning that cursor; an
    ///   unbudgeted call always finishes.
    /// - **Evidence**: `Present { ResourceObjects }` — any object under
    ///   `<group>resources/` (a live pointer, a history version or a delete
    ///   tombstone) is purgeable data. Never a number.
    /// - **Exclusion is structural**: the registry (`tenants/`) and the
    ///   control-plane groups (`_system.*`) hold no `resources/` subtree, so
    ///   their probes come back empty. A legacy tenant literally named
    ///   `tenants` or `_system.bulk-submit` that wrote data is still found.
    /// - **Resumption**: when the budget runs out the result is `Partial` with
    ///   a cursor holding the last listed entry relative to the root, used as
    ///   `StartAfter` next time. It is a key, not a token, so it stays valid
    ///   across refreshes, but it is not a snapshot.
    /// - **Errors**: a failed page or probe fails the whole call; no partial
    ///   success.
    ///
    /// Known identity limits, shared with `count_by_tenant` (pre-existing):
    /// ids are the raw top-level key segment. A hierarchical tenant such as
    /// `acme/research` stores under `acme/research/resources/`, which the probe
    /// of `acme/resources/` does not see, so it is never discovered itself;
    /// `acme` appears only when that parent tenant holds data of its own. An
    /// id the keyspace escapes (`/acme`, `acme/resources`) is reported as its
    /// stored segment (`%2Facme`, `acme%2Fresources`), not decoded.
    async fn discover_tenant_groups(
        &self,
        bucket: &str,
        req: &crate::core::DiscoveryRequest,
    ) -> StorageResult<crate::core::TenantDiscovery> {
        use crate::core::{
            DiscoveredTenant, DiscoveryCoverage, DiscoveryCursor, PresenceBasis,
            TenantDataEvidence, TenantDiscovery,
        };
        use futures::stream::{self, StreamExt, TryStreamExt};

        let root = match self.global_prefix() {
            Some(prefix) => format!("{}/", prefix),
            None => String::new(),
        };
        let mut remaining = req
            .max_requests
            .map(|budget| budget.get().max(MIN_DISCOVERY_REQUESTS));
        // Last listed entry, relative to `root`.
        let mut position = req.resume.as_ref().map(|c| c.as_str().to_string());
        let mut tenants = Vec::new();

        let partial = |tenants, position: Option<String>| TenantDiscovery {
            tenants,
            coverage: DiscoveryCoverage::Partial {
                resume: position.map(DiscoveryCursor::new),
            },
        };

        loop {
            if remaining.is_some_and(|budget| budget < MIN_DISCOVERY_REQUESTS) {
                return Ok(partial(tenants, position));
            }
            let start_after = position.as_deref().and_then(|entry| match entry {
                // From the start of the walk.
                "" if root.is_empty() => None,
                // A marker object at the root key itself: resume right after it.
                "" => Some(root.clone()),
                entry => Some(start_after_entry(&format!("{root}{entry}"))),
            });
            let page = self
                .client
                .list_common_prefixes_page(
                    bucket,
                    &root,
                    "/",
                    start_after.as_deref(),
                    Some(DISCOVERY_PAGE_KEYS),
                )
                .await
                .map_err(|e| self.map_client_error(e))?;
            if let Some(budget) = remaining.as_mut() {
                *budget -= 1;
            }

            let Some(page_end) = last_page_entry(&page).map(str::to_string) else {
                if page.is_truncated {
                    // Nothing to resume from: looping would repeat this page.
                    return Err(StorageError::Backend(BackendError::Internal {
                        backend_name: "s3".to_string(),
                        message: "S3 reported a truncated tenant listing with no entries"
                            .to_string(),
                        source: None,
                    }));
                }
                return Ok(TenantDiscovery {
                    tenants,
                    coverage: DiscoveryCoverage::Complete,
                });
            };

            // Groups this page lists, each with its tenant segment. An empty
            // segment (a stray `root//…` key) is no tenant and costs no probe.
            let groups: Vec<(&str, &str)> = page
                .common_prefixes
                .iter()
                .filter(|group| {
                    start_after
                        .as_deref()
                        .is_none_or(|after| group.as_str() > after)
                })
                .filter_map(|group| {
                    let segment = group.strip_prefix(&root)?.strip_suffix('/')?;
                    Some((group.as_str(), segment))
                })
                .collect();

            // Cover as many groups as the remaining budget can probe.
            let mut covered = 0;
            let mut probes = 0u32;
            for (_, segment) in &groups {
                if !segment.is_empty() {
                    if remaining.is_some_and(|budget| probes >= budget) {
                        break;
                    }
                    probes += 1;
                }
                covered += 1;
            }
            if let Some(budget) = remaining.as_mut() {
                *budget -= probes;
            }

            // Probe targets, each with its index in `groups`.
            let targets: Vec<(usize, String, String)> = groups[..covered]
                .iter()
                .enumerate()
                .filter(|(_, (_, segment))| !segment.is_empty())
                .map(|(index, (group, segment))| {
                    (index, format!("{group}resources/"), segment.to_string())
                })
                .collect();
            // Owned prefixes: the probe futures must not borrow the page.
            let prefixes: Vec<String> = targets.iter().map(|t| t.1.clone()).collect();
            let mut outcomes: Vec<ProbeOutcome> = stream::iter(prefixes)
                .map(
                    |resources| async move { self.probe_resources(bucket, &resources, None).await },
                )
                .buffered(DISCOVERY_PROBE_CONCURRENCY)
                .try_collect()
                .await?;

            // Settle, in key order, the probes whose first page came back
            // empty but truncated. Each follow-up page is one more request.
            let mut unsettled = None;
            'settle: for (target, outcome) in outcomes.iter_mut().enumerate() {
                while let ProbeOutcome::Undecided(token) = outcome {
                    if remaining == Some(0) {
                        unsettled = Some(target);
                        break 'settle;
                    }
                    if let Some(budget) = remaining.as_mut() {
                        *budget -= 1;
                    }
                    let token = token.clone();
                    *outcome = self
                        .probe_resources(bucket, &targets[target].1, Some(&token))
                        .await?;
                }
            }
            let settled = unsettled.unwrap_or(targets.len());
            tenants.extend(
                targets[..settled]
                    .iter()
                    .zip(&outcomes)
                    .filter(|(_, outcome)| matches!(outcome, ProbeOutcome::Present))
                    .map(|((_, _, segment), _)| DiscoveredTenant {
                        id: segment.clone(),
                        evidence: TenantDataEvidence::Present {
                            basis: PresenceBasis::ResourceObjects,
                        },
                    }),
            );

            if let Some(target) = unsettled {
                // The budget ran out before this group's probe proved anything:
                // it is unknown, not empty. Resume just before it so the next
                // slice probes it again, and drop what was learnt about the
                // groups after it (the next slice lists them again).
                let index = targets[target].0;
                position = match index.checked_sub(1) {
                    Some(previous) => groups[previous].0.strip_prefix(&root).map(str::to_string),
                    // The first group of this page: resume where the page
                    // started. `""` restarts from the root.
                    None => Some(position.unwrap_or_default()),
                };
                return Ok(partial(tenants, position));
            }

            if covered < groups.len() {
                // The budget ran out inside this page: resume after the last
                // group probed, so the rest of the page is listed again.
                if let Some(&(group, _)) = covered.checked_sub(1).and_then(|i| groups.get(i)) {
                    position = group.strip_prefix(&root).map(str::to_string);
                }
                return Ok(partial(tenants, position));
            }
            position = page_end.strip_prefix(&root).map(str::to_string);
            if !page.is_truncated {
                return Ok(TenantDiscovery {
                    tenants,
                    coverage: DiscoveryCoverage::Complete,
                });
            }
        }
    }
}

#[async_trait]
impl VersionedStorage for S3Backend {
    async fn vread(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        version_id: &str,
    ) -> StorageResult<Option<StoredResource>> {
        let location = self.resource_location(tenant).await?;
        let key = location
            .keyspace
            .history_version_key(resource_type, id, version_id);

        let resource = self
            .get_json_object::<StoredResource>(&location.bucket, &key)
            .await?
            .map(|(r, _)| r);

        Ok(resource)
    }

    async fn update_with_match(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: &str,
        resource: Value,
    ) -> StorageResult<StoredResource> {
        let Some(actual) = self
            .load_current_with_meta(tenant, resource_type, id)
            .await?
        else {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }));
        };

        if actual.resource.is_deleted() {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }));
        }

        // `expected_version` is the client's `If-Match` field value, which is a
        // LIST and is satisfied when any listed tag matches (issue #311).
        let actual_version = actual.resource.version_id();
        if !if_match_field_satisfied(expected_version, actual_version) {
            return Err(StorageError::Concurrency(
                ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: normalize_etag(expected_version).to_string(),
                    actual_version: actual_version.to_string(),
                },
            ));
        }

        self.update(tenant, &actual.resource, resource).await
    }

    async fn delete_with_match(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        expected_version: &str,
    ) -> StorageResult<()> {
        let Some(actual) = self
            .load_current_with_meta(tenant, resource_type, id)
            .await?
        else {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }));
        };

        // `expected_version` is the client's `If-Match` field value, which is a
        // LIST and is satisfied when any listed tag matches (issue #311).
        let actual_version = actual.resource.version_id();
        if !if_match_field_satisfied(expected_version, actual_version) {
            return Err(StorageError::Concurrency(
                ConcurrencyError::VersionConflict {
                    resource_type: resource_type.to_string(),
                    id: id.to_string(),
                    expected_version: normalize_etag(expected_version).to_string(),
                    actual_version: actual_version.to_string(),
                },
            ));
        }

        // Delete exactly the version the precondition was evaluated against,
        // not whatever is current by the time `delete` loads it again (#1404).
        let actual_version = actual_version.to_string();
        self.delete_versioned(tenant, resource_type, id, &actual_version)
            .await
    }

    async fn list_versions(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<Vec<String>> {
        let location = self.resource_location(tenant).await?;
        let prefix = location.keyspace.history_versions_prefix(resource_type, id);

        let mut versions = Vec::new();
        for object in self.list_objects_all(&location.bucket, &prefix).await? {
            let Some(version) = parse_version_from_history_key(&object.key) else {
                continue;
            };
            versions.push(version);
        }

        versions.sort_by_key(|v| v.parse::<u64>().unwrap_or_default());
        versions.dedup();
        Ok(versions)
    }
}

#[async_trait]
impl InstanceHistoryProvider for S3Backend {
    async fn history_instance(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        params: &HistoryParams,
    ) -> StorageResult<HistoryPage> {
        let versions = self.list_versions(tenant, resource_type, id).await?;
        let mut entries = Vec::new();

        use futures::StreamExt;

        // The snapshots are independent objects: read them concurrently
        // (ordered, so the stable sort in `page_history` sees the same input),
        // each GET under the backend-wide read limit. This is `vread`, with the
        // tenant location resolved once.
        let location = self.resource_location(tenant).await?;
        let location = &location;
        let resources = futures::stream::iter(versions)
            .map(|version| async move {
                let key = location
                    .keyspace
                    .history_version_key(resource_type, id, &version);
                self.get_json_object_limited::<StoredResource>(&location.bucket, &key)
                    .await
                    .map(|found| found.map(|(resource, _)| resource))
            })
            .buffered(self.scan_concurrency())
            .collect::<Vec<_>>()
            .await;

        for resource in resources {
            let Some(resource) = resource? else {
                continue;
            };

            if !params.include_deleted && resource.is_deleted() {
                continue;
            }

            if let Some(since) = params.since {
                if resource.last_modified() < since {
                    continue;
                }
            }
            if let Some(before) = params.before {
                if resource.last_modified() >= before {
                    continue;
                }
            }

            entries.push(HistoryEntry {
                method: Self::history_method_for(&resource),
                timestamp: resource.last_modified(),
                resource,
            });
        }

        self.page_history(entries, &params.pagination)
    }

    async fn history_instance_count(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<u64> {
        Ok(self.list_versions(tenant, resource_type, id).await?.len() as u64)
    }
}

impl S3Backend {
    /// After a tenant purge, makes sure a tenant that was resolved as `V1`
    /// without a marker keeps that identity.
    ///
    /// Under a `V2` default a marker-less tenant is `V1` only because it held
    /// data. Once purged it looks empty, and another instance (or a restart)
    /// would resolve it as `V2` and write sharded keys next to this
    /// instance's flat ones. Stamping `V1` here, conditionally, closes that.
    /// With a `V1` default nothing resolves differently, so nothing is written.
    async fn pin_legacy_layout_after_purge(
        &self,
        location: &ResourceLocation,
        marker_key: &str,
    ) -> StorageResult<()> {
        if location.keyspace.layout() != KeyspaceLayout::V1
            || self.config.default_keyspace_layout != KeyspaceLayout::V2
        {
            return Ok(());
        }
        let present = self
            .client
            .get_object(&location.bucket, marker_key)
            .await
            .map_err(|e| self.map_client_error(e))?
            .is_some();
        if present {
            return Ok(());
        }
        match self
            .client
            .put_object(
                &location.bucket,
                marker_key,
                KeyspaceLayout::V1.marker_body(),
                Some("application/json"),
                None,
                Some("*"),
            )
            .await
        {
            // Someone else stamped it first: theirs stands.
            Ok(_) | Err(S3ClientError::PreconditionFailed) => Ok(()),
            Err(e) => Err(self.map_client_error(e)),
        }
    }

    /// Every type-level history index event of `resource_type`.
    async fn list_type_history_events(
        &self,
        location: &ResourceLocation,
        resource_type: &str,
    ) -> StorageResult<Vec<ListObjectItem>> {
        self.list_sharded_adaptive(
            &location.bucket,
            &location.keyspace.history_type_prefix(resource_type),
            location.keyspace.history_type_shard_prefixes(resource_type),
        )
        .await
    }

    /// Every system-level history index event: the `history/system/` index
    /// under `V1`; under `V2`, which has none, every type-level event
    /// (`history/type/`, one recursive listing).
    async fn list_system_history_events(
        &self,
        location: &ResourceLocation,
    ) -> StorageResult<Vec<ListObjectItem>> {
        let prefix = location
            .keyspace
            .history_system_prefix()
            .unwrap_or_else(|| location.keyspace.history_types_root_prefix());
        self.list_objects_all(&location.bucket, &prefix).await
    }
}

#[async_trait]
impl TypeHistoryProvider for S3Backend {
    async fn history_type(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        params: &HistoryParams,
    ) -> StorageResult<HistoryPage> {
        let location = self.resource_location(tenant).await?;
        let objects = self
            .list_type_history_events(&location, resource_type)
            .await?;
        self.history_page_for_events(&location, objects, params)
            .await
    }

    async fn history_type_count(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<u64> {
        let location = self.resource_location(tenant).await?;
        Ok(self
            .list_type_history_events(&location, resource_type)
            .await?
            .len() as u64)
    }
}

#[async_trait]
impl SystemHistoryProvider for S3Backend {
    async fn history_system(
        &self,
        tenant: &TenantContext,
        params: &HistoryParams,
    ) -> StorageResult<HistoryPage> {
        let location = self.resource_location(tenant).await?;
        let objects = self.list_system_history_events(&location).await?;
        self.history_page_for_events(&location, objects, params)
            .await
    }

    async fn history_system_count(&self, tenant: &TenantContext) -> StorageResult<u64> {
        let location = self.resource_location(tenant).await?;
        Ok(self.list_system_history_events(&location).await?.len() as u64)
    }
}

/// The last path segment of a history index event key.
fn event_file_name(key: &str) -> &str {
    key.rsplit('/').next().unwrap_or(key)
}

/// Extracts the event time (milliseconds) from a history index event key.
///
/// Type and system event filenames both start with `<millis>_`.
fn parse_millis_from_event_key(key: &str) -> Option<i64> {
    key.rsplit('/').next()?.split('_').next()?.parse().ok()
}

/// Extracts the numeric version string from a history key filename.
///
/// History keys have the form `…/_history/<version>.json`; the version is the
/// filename stem. Returns `None` for empty stems or non-`.json` extensions.
fn parse_version_from_history_key(key: &str) -> Option<String> {
    if !key.ends_with(".json") {
        return None;
    }
    let filename = key.rsplit('/').next()?;
    let version = filename.strip_suffix(".json")?;
    if version.is_empty() {
        None
    } else {
        Some(version.to_string())
    }
}

/// Decodes the numeric offset from a history pagination struct.
///
/// Handles both explicit `Offset` mode and `Cursor` mode, where the cursor
/// encodes the offset as a `CursorValue::Number`.
fn decode_pagination_offset(pagination: &Pagination) -> StorageResult<usize> {
    match &pagination.mode {
        PaginationMode::Offset(offset) => Ok(*offset as usize),
        PaginationMode::Cursor(None) => Ok(0),
        PaginationMode::Cursor(Some(cursor)) => {
            if let Some(CursorValue::Number(offset)) = cursor.sort_values().first() {
                return Ok((*offset).max(0) as usize);
            }

            if let Ok(parsed) = cursor.resource_id().parse::<usize>() {
                return Ok(parsed);
            }

            Err(StorageError::Search(SearchError::InvalidCursor {
                cursor: cursor.encode(),
            }))
        }
    }
}

// ---------------------------------------------------------------------------
// Stub trait impls: S3 does not support search or conditional operations
// ---------------------------------------------------------------------------

use crate::core::search::{IncludeProvider, RevincludeProvider, SearchProvider, SearchResult};
use crate::core::storage::{
    ConditionalCreateResult, ConditionalDeleteResult, ConditionalStorage, ConditionalUpdateResult,
};
use crate::types::IncludeDirective;
use crate::types::SearchQuery;

/// The definition and conformance types standalone S3 lists by scanning.
///
/// S3 has no search index, and answering a search by reading every object of a
/// type is not something to do quietly for `Patient` or `Observation`: those
/// stay `501`. These are different in kind: bounded sets the server seeds or
/// operators author. Without a way to list the SQL-on-FHIR definitions the SQL
/// Views, SQL Queries and SQL Export pages render empty, as if nothing had
/// been saved (#1228); without SearchParameter and CompartmentDefinition the
/// Search Parameters and Compartments pages do (#1821).
const SCAN_LISTED_TYPES: [&str; 4] = [
    "ViewDefinition",
    "Library",
    "SearchParameter",
    "CompartmentDefinition",
];

/// Whether `query` is the plain "everything of this type" listing of one of
/// [`SCAN_LISTED_TYPES`]: no filter of any kind, so that a scan returns
/// exactly what a search would.
fn lists_by_scan(query: &SearchQuery) -> bool {
    SCAN_LISTED_TYPES.contains(&query.resource_type.as_str())
        && query.parameters.is_empty()
        && query.compartment.is_none()
        && query.includes.is_empty()
        && query.cursor.is_none()
}

impl S3Backend {
    /// Serves a filterless listing of a definition type from a scan, newest
    /// first like every other backend's default order. `_count` and
    /// `_offset` page it, the reported total is what the scan found, and a
    /// page short of that total says there is a next one, so the Bundle
    /// carries an offset `next` link (#1821).
    async fn list_definitions_by_scan(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<SearchResult> {
        let mut resources = self.scan_live_stored(tenant, &query.resource_type).await?;
        // A client-named FHIR version (#2254) filters the scan before the
        // total and the page are taken, so both describe only that version.
        resources.retain(|resource| query.matches_fhir_version(resource.fhir_version()));
        resources.sort_by(|a, b| {
            b.last_modified()
                .cmp(&a.last_modified())
                .then_with(|| a.id().cmp(b.id()))
        });
        let total = resources.len() as u64;
        let offset = query.offset.unwrap_or(0) as usize;
        let count = query.count.unwrap_or(100) as usize;
        let page: Vec<StoredResource> = resources.into_iter().skip(offset).take(count).collect();
        let mut page_info = crate::types::PageInfo::end();
        page_info.total = Some(total);
        page_info.has_previous = offset > 0;
        page_info.has_next = ((offset + page.len()) as u64) < total;
        Ok(SearchResult {
            resources: crate::types::Page::new(page, page_info),
            included: Vec::new(),
            total: Some(total),
            scores: std::collections::HashMap::new(),
        })
    }
}

#[async_trait]
impl SearchProvider for S3Backend {
    /// S3 does not declare `BasicSearch`: `search` serves only the filterless
    /// listing of [`SCAN_LISTED_TYPES`] and answers `UnsupportedCapability` for
    /// everything else, which is not a search engine to advertise (#514). One
    /// declaration, the list the contract test pins, as for
    /// [`ConditionalStorage::supports_conditional`] (#1384).
    fn supports_search(&self) -> bool {
        crate::core::Backend::supports(self, crate::core::BackendCapability::BasicSearch)
    }

    async fn search(
        &self,
        tenant: &TenantContext,
        query: &SearchQuery,
    ) -> StorageResult<SearchResult> {
        if lists_by_scan(query) {
            return self.list_definitions_by_scan(tenant, query).await;
        }
        Err(StorageError::Backend(BackendError::UnsupportedCapability {
            backend_name: "S3".to_string(),
            capability: "search".to_string(),
        }))
    }

    async fn search_count(
        &self,
        _tenant: &TenantContext,
        _query: &SearchQuery,
    ) -> StorageResult<u64> {
        Err(StorageError::Backend(BackendError::UnsupportedCapability {
            backend_name: "S3".to_string(),
            capability: "search_count".to_string(),
        }))
    }

    fn search_param_registry(
        &self,
        tenant: &crate::tenant::TenantContext,
    ) -> std::sync::Arc<parking_lot::RwLock<crate::search::SearchParameterRegistry>> {
        // S3 standalone does not implement search (`search`/`search_count`
        // above return `UnsupportedCapability`), but the registry itself is
        // real: `base()` is populated by a composite starter (e.g.
        // `start_s3_elasticsearch`) and the per-tenant overlay reflects this
        // tenant's stored SearchParameters (#787). In real deployments S3 is
        // composed with a search backend (e.g. Elasticsearch), which is handed
        // this same `TenantSearchRegistries` via `with_shared_registry` and so
        // resolves through it directly — the composite's `search_param_registry`
        // routing (`CompositeStorage::search_param_registry`) never reaches
        // this method in that case; it exists for standalone S3 and for
        // consistency with every other backend.
        self.registries.for_tenant(tenant.tenant_id().as_str())
    }
}

#[async_trait]
impl IncludeProvider for S3Backend {
    async fn resolve_includes(
        &self,
        _tenant: &TenantContext,
        _resources: &[StoredResource],
        _includes: &[IncludeDirective],
    ) -> StorageResult<Vec<StoredResource>> {
        Err(StorageError::Backend(BackendError::UnsupportedCapability {
            backend_name: "S3".to_string(),
            capability: "_include".to_string(),
        }))
    }
}

#[async_trait]
impl RevincludeProvider for S3Backend {
    async fn resolve_revincludes(
        &self,
        _tenant: &TenantContext,
        _resources: &[StoredResource],
        _revincludes: &[IncludeDirective],
    ) -> StorageResult<Vec<StoredResource>> {
        Err(StorageError::Backend(BackendError::UnsupportedCapability {
            backend_name: "S3".to_string(),
            capability: "_revinclude".to_string(),
        }))
    }
}

#[async_trait]
impl ConditionalStorage for S3Backend {
    fn supports_conditional(&self, interaction: crate::core::ConditionalInteraction) -> bool {
        // One declaration: the capability list the contract test pins (#1384).
        crate::core::Backend::supports(self, interaction.capability())
    }

    /// Identifier-scoped (#1435): `_id` and `identifier` criteria, decided
    /// against the stored objects — see [`super::conditional`]. A create that
    /// matched nothing is an ordinary [`ResourceStorage::create`].
    async fn conditional_create(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        resource: Value,
        search_params: &str,
        fhir_version: FhirVersion,
    ) -> StorageResult<ConditionalCreateResult> {
        let criteria = super::conditional::ScanCriteria::parse(search_params)?;
        let matches = self
            .conditional_matches(tenant, resource_type, &criteria)
            .await?;
        match matches.len() {
            0 => Ok(ConditionalCreateResult::Created(
                self.create(tenant, resource_type, resource, fhir_version)
                    .await?,
            )),
            1 => Ok(ConditionalCreateResult::Exists(
                matches.into_iter().next().expect("one match"),
            )),
            n => Ok(ConditionalCreateResult::MultipleMatches(n)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn conditional_update(
        &self,
        _tenant: &TenantContext,
        _resource_type: &str,
        _resource: Value,
        _search_params: &str,
        _upsert: bool,
        _fhir_version: FhirVersion,
        _if_match: &crate::core::EntityTagPrecondition,
    ) -> StorageResult<ConditionalUpdateResult> {
        Err(StorageError::Backend(BackendError::UnsupportedCapability {
            backend_name: "S3".to_string(),
            capability: "conditional_update".to_string(),
        }))
    }

    async fn conditional_delete(
        &self,
        _tenant: &TenantContext,
        _resource_type: &str,
        _search_params: &str,
        _if_match: &crate::core::EntityTagPrecondition,
    ) -> StorageResult<ConditionalDeleteResult> {
        Err(StorageError::Backend(BackendError::UnsupportedCapability {
            backend_name: "S3".to_string(),
            capability: "conditional_delete".to_string(),
        }))
    }
}

#[async_trait]
impl crate::sof::in_process::ResourceScan for S3Backend {
    async fn scan_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> Result<crate::sof::in_process::ResourceStream, crate::core::sof_runner::SofError> {
        self.scan_resources_of_version(tenant, resource_type, None)
            .await
    }

    async fn read_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
    ) -> Result<Vec<Value>, crate::core::sof_runner::SofError> {
        self.read_resources_of_version(tenant, resource_type, ids, None)
            .await
    }

    /// Every object records the version it was stored under, so a version
    /// filter (#2254) drops the others as each object is read.
    async fn scan_resources_of_version(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        version: Option<FhirVersion>,
    ) -> Result<crate::sof::in_process::ResourceStream, crate::core::sof_runner::SofError> {
        use crate::core::sof_runner::SofError;
        use futures::stream::{self, StreamExt};

        let location = self
            .resource_location(tenant)
            .await
            .map_err(SofError::from_storage)?;

        // The type is listed one LIST page at a time as the stream is read, so
        // the first rows come after the first page, memory holds one page of
        // keys rather than the whole type, and a consumer that stops reading
        // stops the listing too (#1823). The per-object GETs are pipelined via
        // buffer_unordered and yielded one at a time rather than accumulated.
        let prefix = location.keyspace.resource_type_prefix(resource_type);
        let backend = self.clone();
        let bucket = location.bucket.clone();
        let concurrency = self.scan_concurrency();

        let list_backend = self.clone();
        let list_bucket = bucket.clone();
        let keys = stream::unfold(Some(None::<String>), move |token| {
            let backend = list_backend.clone();
            let bucket = list_bucket.clone();
            let prefix = prefix.clone();
            async move {
                let token = token?;
                let page = backend
                    .client
                    .list_objects(&bucket, &prefix, token.as_deref(), Some(1000))
                    .await
                    .map_err(|e| SofError::from_storage(backend.map_client_error(e)));
                Some(match page {
                    Ok(page) => {
                        let keys: Vec<(Result<String, SofError>, Option<String>)> = page
                            .items
                            .into_iter()
                            .filter(|item| item.key.ends_with("/current.json"))
                            .map(|item| (Ok(item.key), item.etag))
                            .collect();
                        let next = page.next_continuation_token.map(Some);
                        (stream::iter(keys), next)
                    }
                    Err(e) => (stream::iter(vec![(Err(e), None)]), None),
                })
            }
        })
        .flatten();

        let scan_stream = keys
            .map(move |(key, etag)| {
                let backend = backend.clone();
                let bucket = bucket.clone();
                async move {
                    let key = key?;
                    // A listed ETag equal to the one remembered for a tombstone
                    // means the object is unchanged and still deleted.
                    if let Some(etag) = &etag {
                        let known = backend
                            .tombstone_etags
                            .read()
                            .get(&(bucket.clone(), key.clone()))
                            .is_some_and(|known| known == etag);
                        if known {
                            return Ok(None);
                        }
                    }
                    let read = backend
                        .get_json_object_limited::<StoredResource>(&bucket, &key)
                        .await
                        .map_err(SofError::from_storage)?;
                    Ok(read.map(|(resource, meta)| {
                        // Remember the tombstone under the ETag the GET saw; the
                        // LIST's ETag matches it when nothing was rewritten.
                        if resource.is_deleted()
                            && let Some(etag) = etag.clone().or(meta.etag)
                        {
                            let mut known = backend.tombstone_etags.write();
                            if known.len() < super::backend::TOMBSTONE_CACHE_CAP {
                                known.insert((bucket.clone(), key.clone()), etag);
                            }
                        }
                        resource
                    }))
                }
            })
            .buffer_unordered(concurrency)
            .filter_map(move |result| async move {
                match result {
                    Err(e) => Some(Err(e)),
                    Ok(None) => None,
                    Ok(Some(resource)) if resource.is_deleted() => None,
                    Ok(Some(resource)) if version.is_some_and(|v| v != resource.fhir_version()) => {
                        None
                    }
                    Ok(Some(resource)) => Some(Ok(resource.into_content_with_meta())),
                }
            });

        Ok(Box::pin(scan_stream))
    }

    async fn read_resources_of_version(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
        version: Option<FhirVersion>,
    ) -> Result<Vec<Value>, crate::core::sof_runner::SofError> {
        use crate::core::sof_runner::SofError;
        use futures::stream::{self, StreamExt};

        // One GET per id against the `current.json` key — no LIST, so the cost
        // is the number of ids rather than the size of the type's keyspace.
        let loaded: Vec<Result<Option<StoredResource>, SofError>> =
            stream::iter(ids.iter().cloned())
                .map(|id| {
                    let backend = self.clone();
                    let tenant = tenant.clone();
                    let resource_type = resource_type.to_string();
                    async move {
                        backend
                            .load_current_with_meta_limited(&tenant, &resource_type, &id)
                            .await
                            .map(|current| {
                                current
                                    .map(|c| c.resource)
                                    .filter(|resource| !resource.is_deleted())
                                    .filter(|resource| {
                                        version.is_none_or(|v| v == resource.fhir_version())
                                    })
                            })
                            .map_err(SofError::from_storage)
                    }
                })
                .buffer_unordered(self.scan_concurrency())
                .collect()
                .await;

        let mut out = Vec::with_capacity(ids.len());
        for result in loaded {
            if let Some(resource) = result? {
                out.push(resource.into_content_with_meta());
            }
        }
        Ok(out)
    }

    fn supports_slices(&self) -> bool {
        true
    }

    async fn page_bound(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        after: &str,
        max: usize,
        budget: Option<std::time::Duration>,
    ) -> Result<crate::core::sof_runner::PageBound, crate::core::sof_runner::SofError> {
        use crate::core::sof_runner::{PageBound, SofError};

        let deadline = budget.map(|b| std::time::Instant::now() + b);
        let location = s3_await_budget(self.resource_location(tenant), deadline, "peek_page_bound")
            .await?
            .map_err(SofError::from_storage)?;

        let type_prefix = location.keyspace.resource_type_prefix(resource_type);
        let parents = self
            .slice_parent_prefixes(
                &location.bucket,
                &type_prefix,
                location.keyspace.layout(),
                after,
                None,
                deadline,
                "peek_page_bound",
            )
            .await?;

        let probe_target = max.saturating_add(1);
        let mut collected: Vec<String> = Vec::with_capacity(probe_target.min(1024));

        for (parent_prefix, mut cursor) in parents {
            loop {
                let need = probe_target.saturating_sub(collected.len());
                if need == 0 {
                    break;
                }
                let max_keys = i32::try_from(need.min(1000)).unwrap_or(1000);
                let page = s3_await_budget(
                    self.client.list_common_prefixes_page_resuming(
                        &location.bucket,
                        &parent_prefix,
                        "/",
                        cursor.as_ref().map(OwnedDelimitedCursor::as_cursor),
                        Some(max_keys),
                    ),
                    deadline,
                    "peek_page_bound",
                )
                .await?
                .map_err(|e| SofError::from_storage(self.map_client_error(e)))?;

                for dir in &page.common_prefixes {
                    if !after.is_empty() && dir.as_str() <= after {
                        continue;
                    }
                    collected.push(dir.clone());
                    if collected.len() >= probe_target {
                        break;
                    }
                }
                if collected.len() >= probe_target {
                    break;
                }
                match next_delimited_cursor(&page)? {
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }
            if collected.len() >= probe_target {
                break;
            }
        }

        let count = collected.len().min(max);
        let through = if count > 0 {
            Some(collected[count - 1].clone())
        } else {
            None
        };
        let has_more = collected.len() > max;

        Ok(PageBound {
            count,
            through,
            has_more,
        })
    }

    async fn scan_range(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        version: Option<FhirVersion>,
        after: &str,
        through: &str,
        budget: Option<std::time::Duration>,
    ) -> Result<crate::sof::in_process::ResourceStream, crate::core::sof_runner::SofError> {
        use crate::core::sof_runner::SofError;
        use futures::stream::{self, StreamExt};
        use std::collections::VecDeque;

        if after == through || through.is_empty() || (!after.is_empty() && after >= through) {
            return Ok(Box::pin(stream::empty()));
        }

        let deadline = budget.map(|b| std::time::Instant::now() + b);
        let location = s3_await_budget(self.resource_location(tenant), deadline, "scan_range")
            .await?
            .map_err(SofError::from_storage)?;

        let type_prefix = location.keyspace.resource_type_prefix(resource_type);
        let parents: VecDeque<(String, Option<OwnedDelimitedCursor>)> = self
            .slice_parent_prefixes(
                &location.bucket,
                &type_prefix,
                location.keyspace.layout(),
                after,
                Some(through),
                deadline,
                "scan_range",
            )
            .await?
            .into();

        let bucket = location.bucket;
        let list_backend = self.clone();
        let list_bucket = bucket.clone();
        let after_owned = after.to_string();
        let through_owned = through.to_string();

        // Stream resource directories in `(after, through]` one delimited LIST
        // page at a time so `_history/` keys never consume pages and stopping
        // early stops listing too.
        let keys = stream::unfold(parents, move |mut queue| {
            let backend = list_backend.clone();
            let bucket = list_bucket.clone();
            let after = after_owned.clone();
            let through = through_owned.clone();
            async move {
                let (parent_prefix, cursor) = queue.pop_front()?;
                let page_res = s3_await_budget(
                    backend.client.list_common_prefixes_page_resuming(
                        &bucket,
                        &parent_prefix,
                        "/",
                        cursor.as_ref().map(OwnedDelimitedCursor::as_cursor),
                        Some(1000),
                    ),
                    deadline,
                    "scan_range",
                )
                .await;

                let page = match page_res {
                    Ok(Ok(page)) => page,
                    Ok(Err(e)) => {
                        let err = SofError::from_storage(backend.map_client_error(e));
                        return Some((stream::iter(vec![Err(err)]), VecDeque::new()));
                    }
                    Err(timeout_err) => {
                        return Some((stream::iter(vec![Err(timeout_err)]), VecDeque::new()));
                    }
                };

                let mut batch: Vec<Result<String, SofError>> =
                    Vec::with_capacity(page.common_prefixes.len());
                let mut passed_through = false;
                for dir in &page.common_prefixes {
                    if !after.is_empty() && dir.as_str() <= after.as_str() {
                        continue;
                    }
                    if dir.as_str() > through.as_str() {
                        passed_through = true;
                        break;
                    }
                    batch.push(Ok(format!("{dir}current.json")));
                }

                if passed_through {
                    queue.clear();
                } else {
                    match next_delimited_cursor(&page) {
                        Ok(Some(next)) => queue.push_front((parent_prefix, Some(next))),
                        Ok(None) => {}
                        Err(e) => {
                            batch.push(Err(e));
                            queue.clear();
                        }
                    }
                }

                Some((stream::iter(batch), queue))
            }
        })
        .flatten();

        let backend = self.clone();
        let concurrency = self.scan_concurrency();

        // Ordered `.buffered(concurrency)` preserves deterministic S3 key order
        // across every page.
        let scan_stream = keys
            .map(move |key_res| {
                let backend = backend.clone();
                let bucket = bucket.clone();
                async move {
                    let key = key_res?;
                    let read = s3_await_budget(
                        backend.get_json_object_limited::<StoredResource>(&bucket, &key),
                        deadline,
                        "scan_range",
                    )
                    .await?
                    .map_err(SofError::from_storage)?;
                    Ok(read.map(|(resource, _meta)| resource))
                }
            })
            .buffered(concurrency)
            .filter_map(move |result| async move {
                match result {
                    Err(e) => Some(Err(e)),
                    Ok(None) => None,
                    Ok(Some(resource)) if resource.is_deleted() => None,
                    Ok(Some(resource)) if version.is_some_and(|v| v != resource.fhir_version()) => {
                        None
                    }
                    Ok(Some(resource)) => Some(Ok(resource.into_content_with_meta())),
                }
            });

        Ok(Box::pin(scan_stream))
    }
}

/// Awaits `fut` within the remaining time until `deadline`, returning
/// [`SofError::Timeout`] if `deadline` has elapsed before or during the call.
async fn s3_await_budget<F, T>(
    fut: F,
    deadline: Option<std::time::Instant>,
    context: &str,
) -> Result<T, crate::core::sof_runner::SofError>
where
    F: std::future::Future<Output = T>,
{
    let Some(deadline) = deadline else {
        return Ok(fut.await);
    };
    let rem = match deadline.checked_duration_since(std::time::Instant::now()) {
        Some(r) if !r.is_zero() => r,
        _ => {
            return Err(crate::core::sof_runner::SofError::Timeout(format!(
                "s3 {context} timed out"
            )));
        }
    };
    tokio::time::timeout(rem, fut)
        .await
        .map_err(|_| crate::core::sof_runner::SofError::Timeout(format!("s3 {context} timed out")))
}

/// Owned cursor for resuming a delimited S3 listing without ever combining
/// `StartAfter` and `ContinuationToken`.
#[derive(Debug, Clone)]
enum OwnedDelimitedCursor {
    StartAfter(String),
    ContinuationToken(String),
}

impl OwnedDelimitedCursor {
    fn as_cursor(&self) -> super::client::DelimitedListCursor<'_> {
        match self {
            Self::StartAfter(after) => super::client::DelimitedListCursor::StartAfter(after),
            Self::ContinuationToken(token) => {
                super::client::DelimitedListCursor::ContinuationToken(token)
            }
        }
    }
}

/// Computes the cursor for the next page of a truncated delimited listing.
///
/// Prefers `next_continuation_token` when S3 supplied one (which handles
/// empty-but-truncated pages over delete markers cleanly and never combines
/// `start_after` with `continuation_token`), falling back to
/// `StartAfter(start_after_entry(last))` only when a truncated non-empty page
/// carried no token.
///
/// A truncated page with neither a token nor an entry to resume after is an
/// error: treating it as the end of the listing would let a peek report
/// `complete=?1` while objects remain.
fn next_delimited_cursor(
    page: &super::client::DelimitedListPage,
) -> Result<Option<OwnedDelimitedCursor>, crate::core::sof_runner::SofError> {
    if !page.is_truncated {
        return Ok(None);
    }
    if let Some(token) = &page.next_continuation_token {
        return Ok(Some(OwnedDelimitedCursor::ContinuationToken(token.clone())));
    }
    match last_page_entry(page) {
        Some(last) => Ok(Some(OwnedDelimitedCursor::StartAfter(start_after_entry(
            last,
        )))),
        None => Err(crate::core::sof_runner::SofError::Storage(
            "S3 returned a truncated, empty listing page without a continuation token".into(),
        )),
    }
}

/// Extracts the V2 shard prefix (`"{type_prefix}{h2}/"`) containing `cursor`,
/// or `None` when `cursor` does not lie under `type_prefix`.
fn v2_shard_prefix_of(type_prefix: &str, cursor: &str) -> Option<String> {
    let rest = cursor.strip_prefix(type_prefix)?;
    let slash = rest.find('/')?;
    Some(format!("{type_prefix}{}", &rest[..=slash]))
}

impl S3Backend {
    /// Returns the ordered `(parent_prefix, initial_cursor)` list to walk
    /// when enumerating resource directories for a slice `(after, through]`.
    ///
    /// - For V1, the single parent is `type_prefix`.
    /// - For V2, active shard prefixes (`{type_prefix}{h2}/`, at most 256) are
    ///   discovered in one delimited LIST (following any continuation tokens
    ///   across empty-but-truncated pages) and filtered to shards overlapping
    ///   `(after, through]`.
    #[allow(clippy::too_many_arguments)]
    async fn slice_parent_prefixes(
        &self,
        bucket: &str,
        type_prefix: &str,
        layout: KeyspaceLayout,
        after: &str,
        through: Option<&str>,
        deadline: Option<std::time::Instant>,
        context: &str,
    ) -> Result<Vec<(String, Option<OwnedDelimitedCursor>)>, crate::core::sof_runner::SofError>
    {
        use crate::core::sof_runner::SofError;

        match layout {
            KeyspaceLayout::V1 => {
                let init = if after.is_empty() {
                    None
                } else {
                    Some(OwnedDelimitedCursor::StartAfter(start_after_entry(after)))
                };
                Ok(vec![(type_prefix.to_string(), init)])
            }
            KeyspaceLayout::V2 => {
                // Discover active shards under `type_prefix` via delimited LIST.
                // There are at most 256 hex shards (`00`..`ff`), so this finishes
                // in a single LIST call unless S3 returns empty truncated pages.
                let mut shards = Vec::new();
                let mut list_cursor: Option<OwnedDelimitedCursor> = None;
                loop {
                    let page = s3_await_budget(
                        self.client.list_common_prefixes_page_resuming(
                            bucket,
                            type_prefix,
                            "/",
                            list_cursor.as_ref().map(OwnedDelimitedCursor::as_cursor),
                            Some(1000),
                        ),
                        deadline,
                        context,
                    )
                    .await?
                    .map_err(|e| SofError::from_storage(self.map_client_error(e)))?;

                    shards.extend(page.common_prefixes.iter().cloned());
                    match next_delimited_cursor(&page)? {
                        Some(next) => list_cursor = Some(next),
                        None => break,
                    }
                }

                let after_shard = if after.is_empty() {
                    None
                } else if let Some(s) = v2_shard_prefix_of(type_prefix, after) {
                    Some(s)
                } else if after < type_prefix {
                    None
                } else {
                    // `after` is past every key under `type_prefix`.
                    return Ok(Vec::new());
                };

                let through_shard = match through {
                    None => None,
                    Some(t) => {
                        if let Some(s) = v2_shard_prefix_of(type_prefix, t) {
                            Some(s)
                        } else if t < type_prefix {
                            return Ok(Vec::new());
                        } else {
                            None
                        }
                    }
                };

                let mut parents = Vec::new();
                for shard in shards {
                    if let Some(a) = &after_shard
                        && shard.as_str() < a.as_str()
                    {
                        continue;
                    }
                    if let Some(t) = &through_shard
                        && shard.as_str() > t.as_str()
                    {
                        break;
                    }
                    let init_cursor = if after_shard.as_deref() == Some(shard.as_str()) {
                        Some(OwnedDelimitedCursor::StartAfter(start_after_entry(after)))
                    } else {
                        None
                    };
                    parents.push((shard, init_cursor));
                }
                Ok(parents)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_key() {
        assert_eq!(
            parse_version_from_history_key("a/b/3.json"),
            Some("3".to_string())
        );
        assert_eq!(parse_version_from_history_key("a/b/.json"), None);
        assert_eq!(parse_version_from_history_key("a/b/3"), None);
    }
}

// ============================================================================
// PurgableStorage
//
// A resource's bytes are spread across four key families in S3:
//
//   resources/{Type}/{id}/current.json            — the current version
//   resources/{Type}/{id}/_history/{version}.json — every prior version
//   history/type/{Type}/{ts}_{id}_{ver}_{sfx}.json — type-history index events
//   history/system/{ts}_{Type}_{id}_{ver}_{sfx}.json — system-history events
//
// That is the `V1` layout. `V2` inserts a shard segment, `h2 = hex(sha256(id))
// [0..2]`, after the type in the first three families
// (`resources/{Type}/{h2}/{id}/…`, `history/type/{Type}/{h2}/…`) and has no
// `history/system/` family: system history is served from `history/type/`.
// `history/_keyspace.json` is the tenant's layout marker; purge never deletes it.
//
// The first two are id-prefixed and delete cleanly. The history *index event*
// objects are not: their keys are timestamp-ordered, and the id is embedded in
// a `sanitize()`d filename segment that is not injective, so two different ids
// can produce the same segment. Matching on the key text would therefore purge
// the wrong resource's events (or miss the right one's). They must be resolved
// by reading each event object and comparing the parsed resource_type/id.
//
// That makes purge O(history events for the tenant). It is the correct cost:
// leaving those objects behind means `_history` keeps returning entries for a
// purged resource, which is silent PHI retention.
// ============================================================================

impl S3Backend {
    /// Deletes every object under `prefix`, returning how many were removed.
    pub(super) async fn delete_prefix(&self, bucket: &str, prefix: &str) -> StorageResult<u64> {
        let objects = self.list_objects_all(bucket, prefix).await?;
        let mut deleted = 0;
        // The S3Api trait exposes only single-key deletes (no DeleteObjects
        // batch), so this is one round trip per object.
        for object in objects {
            self.client
                .delete_object(bucket, &object.key)
                .await
                .map_err(|e| self.map_client_error(e))?;
            deleted += 1;
        }
        Ok(deleted)
    }

    /// Deletes the history index-event objects belonging to `resource_type`,
    /// optionally narrowed to a single `id`.
    ///
    /// Each candidate object is read and matched on its parsed contents rather
    /// than on its key — see the module comment above for why.
    async fn purge_history_events(
        &self,
        location: &ResourceLocation,
        resource_type: &str,
        id: Option<&str>,
    ) -> StorageResult<()> {
        // `V2` lists only the one shard an id's events can be in (still read
        // and compared by body: `sanitize()` is not injective within a shard
        // either) and has no system index to sweep.
        let mut prefixes = vec![match id {
            Some(id) => location
                .keyspace
                .history_type_shard_prefix_for(resource_type, id),
            None => location.keyspace.history_type_prefix(resource_type),
        }];
        prefixes.extend(location.keyspace.history_system_prefix());

        for prefix in prefixes {
            for object in self.list_objects_all(&location.bucket, &prefix).await? {
                let Some((event, _)) = self
                    .get_json_object::<HistoryIndexEvent>(&location.bucket, &object.key)
                    .await?
                else {
                    continue;
                };

                if event.resource_type != resource_type {
                    continue;
                }
                if let Some(id) = id
                    && event.id != id
                {
                    continue;
                }

                self.client
                    .delete_object(&location.bucket, &object.key)
                    .await
                    .map_err(|e| self.map_client_error(e))?;
            }
        }

        Ok(())
    }
}

#[async_trait]
impl PurgableStorage for S3Backend {
    async fn purge(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) -> StorageResult<()> {
        let location = self.resource_location(tenant).await?;

        let current_key = location.keyspace.current_resource_key(resource_type, id);
        let history_prefix = location.keyspace.history_versions_prefix(resource_type, id);

        let has_current = self
            .get_json_object::<StoredResource>(&location.bucket, &current_key)
            .await?
            .is_some();
        let history = self
            .list_objects_all(&location.bucket, &history_prefix)
            .await?;

        if !has_current && history.is_empty() {
            return Err(StorageError::Resource(ResourceError::NotFound {
                resource_type: resource_type.to_string(),
                id: id.to_string(),
            }));
        }

        if has_current {
            self.client
                .delete_object(&location.bucket, &current_key)
                .await
                .map_err(|e| self.map_client_error(e))?;
        }
        self.delete_prefix(&location.bucket, &history_prefix)
            .await?;
        self.purge_history_events(&location, resource_type, Some(id))
            .await?;

        Ok(())
    }

    async fn purge_all(&self, tenant: &TenantContext, resource_type: &str) -> StorageResult<u64> {
        let location = self.resource_location(tenant).await?;

        // Counted over `current.json` keys, so the figure is "resources purged",
        // not "objects purged".
        let count = self
            .list_current_keys(&location, Some(resource_type))
            .await?
            .len() as u64;

        // The type prefix covers both current.json and the nested _history
        // snapshots for every id of this type.
        let type_prefix = location.keyspace.resource_type_prefix(resource_type);
        self.delete_prefix(&location.bucket, &type_prefix).await?;
        self.purge_history_events(&location, resource_type, None)
            .await?;

        Ok(count)
    }
}

// ============================================================================
// ReindexSource
//
// S3 implements the read half only. It has no search index of any kind — no
// index namespace in S3Keyspace, and its SearchProvider returns
// UnsupportedCapability — so it is deliberately NOT a ReindexTarget. On an
// s3+elasticsearch deployment it is the source and Elasticsearch is the target;
// on s3-standalone there is no target at all and `$reindex` has nothing to do.
// ============================================================================

#[async_trait]
impl ReindexSource for S3Backend {
    async fn list_resource_types(&self, tenant: &TenantContext) -> StorageResult<Vec<String>> {
        let location = self.resource_location(tenant).await?;

        let mut types = std::collections::BTreeSet::new();
        for key in self.list_current_keys(&location, None).await? {
            // `…/resources/<type>/<id>/current.json` — the segment after
            // `resources` is the type.
            let parts: Vec<&str> = key.split('/').collect();
            if let Some(pos) = parts.iter().position(|p| *p == "resources")
                && let Some(resource_type) = parts.get(pos + 1)
            {
                types.insert((*resource_type).to_string());
            }
        }

        Ok(types.into_iter().collect())
    }

    /// The number of `current.json` pointers under the type's prefix, from
    /// LISTs alone. It is only the run's progress total, so it does not GET
    /// every object to drop tombstones the way [`ResourceStorage::count`]
    /// does (a soft-deleted resource still counts here; its page skips it).
    async fn count_resources(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
    ) -> StorageResult<u64> {
        let location = self.resource_location(tenant).await?;
        Ok(self
            .list_current_keys(&location, Some(resource_type))
            .await?
            .len() as u64)
    }

    /// One page of the type's live resources, in key order.
    ///
    /// The cursor is the last `current.json` key of the previous page, and the
    /// page is listed with `StartAfter` that key, so a page costs a couple of
    /// LISTs whatever its position (it used to re-list and sort the whole
    /// prefix for every page, O(N²) over a type). ListObjectsV2 returns keys in
    /// UTF-8 binary order — the order the old offset walk sorted into — so
    /// pages hold the same resources in the same order. The page's objects are
    /// fetched concurrently and kept in key order. A pure-digit cursor is an
    /// offset from a run started before the key cursor existed and is still
    /// honoured.
    async fn fetch_resources_page(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        cursor: Option<&str>,
        limit: u32,
    ) -> StorageResult<ResourcePage> {
        let location = self.resource_location(tenant).await?;
        let limit = (limit as usize).max(1);

        let (keys, next_cursor) = match cursor {
            Some(raw) if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) => {
                self.reindex_page_keys_by_offset(&location, resource_type, raw, limit)
                    .await?
            }
            _ => {
                self.reindex_page_keys_after(&location, resource_type, cursor, limit)
                    .await?
            }
        };

        let resources = self.get_live_in_order(&location.bucket, keys).await?;

        Ok(ResourcePage {
            resources,
            next_cursor,
            skipped: Vec::new(),
        })
    }

    /// One GET per id against the `current.json` key, `bulk_write_concurrency()`
    /// at a time — no LIST, so a run named by resources (the deferred rebuild
    /// of a manifest small enough for its receipts to name what it wrote,
    /// #945 L3; the retry of transient failures, #1125) costs the ids it
    /// names rather than the size of the type's keyspace, which the trait's
    /// default would re-list for every batch of ids. Deleted and missing
    /// ids are simply absent, per the contract; order is unspecified.
    async fn fetch_resources_by_ids(
        &self,
        tenant: &TenantContext,
        resource_type: &str,
        ids: &[String],
    ) -> StorageResult<Vec<StoredResource>> {
        use futures::stream::{self, StreamExt};

        let mut unique: Vec<String> = ids.to_vec();
        unique.sort_unstable();
        unique.dedup();
        if unique.is_empty() {
            return Ok(Vec::new());
        }

        let loaded: Vec<StorageResult<Option<StoredResource>>> = stream::iter(unique)
            .map(|id: String| {
                let backend = self.clone();
                let tenant = tenant.clone();
                let resource_type = resource_type.to_string();
                async move {
                    backend
                        .load_current_with_meta(&tenant, &resource_type, &id)
                        .await
                        .map(|current| {
                            current
                                .map(|c| c.resource)
                                .filter(|resource| !resource.is_deleted())
                        })
                }
            })
            .buffer_unordered(self.bulk_write_concurrency())
            .collect()
            .await;

        let mut found = Vec::with_capacity(ids.len());
        for result in loaded {
            if let Some(resource) = result? {
                found.push(resource);
            }
        }
        Ok(found)
    }

    /// The cursor is stateless (a key), and nothing the reindex target writes
    /// lands in S3, so the next page can always be fetched while the current
    /// one is written (#1403).
    fn may_prefetch_page(&self, _cursor: &str) -> bool {
        true
    }
}

impl S3Backend {
    /// Up to `limit` `current.json` keys of `resource_type` after `after`, in
    /// key order, and the cursor of the next page (`None` when no further
    /// `current.json` key exists).
    async fn reindex_page_keys_after(
        &self,
        location: &ResourceLocation,
        resource_type: &str,
        after: Option<&str>,
        limit: usize,
    ) -> StorageResult<(Vec<String>, Option<String>)> {
        let mut keys = Vec::with_capacity(limit);
        let (mut page_keys, mut token) = self
            .list_current_keys_page(location, resource_type, after, None)
            .await?;
        loop {
            for key in page_keys {
                if keys.len() == limit {
                    // A further live pointer exists: the page is full and
                    // another one follows.
                    let next = keys.last().cloned();
                    return Ok((keys, next));
                }
                keys.push(key);
            }
            let Some(next_token) = token else {
                return Ok((keys, None));
            };
            (page_keys, token) = self
                .list_current_keys_page(location, resource_type, None, Some(&next_token))
                .await?;
        }
    }

    /// The pre-key-cursor walk: a page by offset into the sorted key list.
    /// Kept only for an offset cursor persisted by a run that started before
    /// the upgrade; it re-lists the whole prefix per page.
    async fn reindex_page_keys_by_offset(
        &self,
        location: &ResourceLocation,
        resource_type: &str,
        raw: &str,
        limit: usize,
    ) -> StorageResult<(Vec<String>, Option<String>)> {
        let offset: usize = raw.parse().map_err(|_| {
            StorageError::Backend(BackendError::QueryError {
                message: format!("Invalid reindex cursor: {raw}"),
            })
        })?;
        let mut keys = self
            .list_current_keys(location, Some(resource_type))
            .await?;
        keys.sort();
        let start = offset.min(keys.len());
        let end = start.saturating_add(limit).min(keys.len());
        // Continue with a key cursor from here on: the last key of this page.
        let next = (end < keys.len()).then(|| keys[end - 1].clone());
        Ok((keys[start..end].to_vec(), next))
    }

    /// GETs `keys` concurrently and returns the live resources in key order
    /// (missing objects and tombstones dropped).
    async fn get_live_in_order(
        &self,
        bucket: &str,
        keys: Vec<String>,
    ) -> StorageResult<Vec<StoredResource>> {
        use futures::stream::{self, StreamExt};

        let fetched: Vec<StorageResult<Option<(StoredResource, ObjectMetadata)>>> =
            stream::iter(keys)
                .map(
                    |key| async move { self.get_json_object::<StoredResource>(bucket, &key).await },
                )
                .buffered(self.bulk_write_concurrency())
                .collect()
                .await;

        let mut resources = Vec::with_capacity(fetched.len());
        for result in fetched {
            let Some((resource, _)) = result? else {
                continue;
            };
            if resource.is_deleted() {
                continue;
            }
            resources.push(resource);
        }
        Ok(resources)
    }
}
