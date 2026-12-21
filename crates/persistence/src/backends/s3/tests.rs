//! Unit tests for the S3 backend using an in-process mock S3 client.
//!
//! All tests run without AWS credentials. [`MockS3Client`] provides a
//! thread-safe in-memory S3 implementation with optional fault injection
//! for concurrency and rollback scenarios.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use helios_fhir::FhirVersion;
use serde_json::{Value, json};
use tokio::io::BufReader;

use crate::backends::s3::backend::S3Backend;
use crate::backends::s3::client::{
    DelimitedListPage, ListObjectItem, ListObjectsResult, ObjectData, ObjectMetadata, S3Api,
    S3ClientError,
};
use crate::backends::s3::config::{S3BackendConfig, S3TenancyMode};
use crate::backends::s3::keyspace::S3Keyspace;
use crate::backends::s3::user_settings::settings_object_id;
use crate::core::bulk_export::{ExportDataProvider, ExportRequest, PatientExportProvider};
use crate::core::bulk_submit::{
    BulkEntryOutcome, BulkEntryResult, BulkProcessingOptions, BulkSubmitProvider,
    BulkSubmitRollbackProvider, CANCELLED_ABORT_REASON, CancelToken, NdjsonEntry,
    StreamingBulkSubmitProvider, SubmissionChange, SubmissionId, SubmissionStatus, UnindexedEntry,
};
use crate::core::history::{
    HistoryPage, HistoryParams, InstanceHistoryProvider, SystemHistoryProvider, TypeHistoryProvider,
};
use crate::core::transaction::{BundleEntry, BundleMethod, BundleProvider};
use crate::core::user_settings::SettingsStore;
use crate::core::{
    Backend, BackendCapability, DiscoveryCoverage, DiscoveryCursor, DiscoveryRequest,
    PresenceBasis, ResourceStorage, TenantDataEvidence, TenantDiscovery, VersionedStorage,
};
use crate::error::{
    BackendError, BulkSubmitError, ConcurrencyError, ResourceError, SearchError, StorageError,
    TenantError, TransactionError,
};
use crate::tenant::{TenantContext, TenantId, TenantPermissions};
use crate::types::{CursorValue, PageCursor, Pagination, PaginationMode, StoredResource};

/// An in-memory representation of a single S3 object.
#[derive(Debug, Clone)]
struct MockObject {
    /// Raw object body.
    body: Vec<u8>,
    /// Monotonically assigned ETag string for conditional write testing.
    etag: String,
    /// Simulated last-modified timestamp.
    last_modified: DateTime<Utc>,
}

/// The preconditions a single `put_object` call carried, recorded so tests can
/// assert that a write was conditional (never a blind overwrite).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedPut {
    /// Key the put targeted.
    key: String,
    /// Value of the `If-Match` precondition, if any.
    if_match: Option<String>,
    /// Value of the `If-None-Match` precondition, if any.
    if_none_match: Option<String>,
}

/// One LIST request the mock received, recorded so tests can assert the exact
/// shape and number of round trips (#1672).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedList {
    /// The `prefix` listed.
    prefix: String,
    /// The delimiter, for a delimited listing.
    delimiter: Option<String>,
    /// The `StartAfter` key, if any.
    start_after: Option<String>,
    /// The `MaxKeys` bound, if any.
    max_keys: Option<i32>,
}

/// A one-shot "thief" run at the start of a `put_object` call, *before* its
/// preconditions are evaluated, simulating a concurrent writer that lands between
/// a caller's read and its write. This is what makes the compare-and-swap retry
/// paths deterministically testable.
type StealHook = Box<dyn FnOnce(&mut MockState) + Send>;

/// Shared mutable state backing `MockS3Client`.
#[derive(Default)]
struct MockState {
    /// Set of buckets that exist in the mock store.
    buckets: HashSet<String>,
    /// Stored objects keyed by `(bucket, key)`.
    objects: HashMap<(String, String), MockObject>,
    /// Monotonic counter used to generate unique ETags.
    etag_counter: u64,
    /// Total number of `put_object` calls received.
    put_count: u64,
    /// Total number of `get_object` calls received.
    get_count: u64,
    /// Total number of LIST requests received: one per `list_objects` and
    /// `list_common_prefixes_page` call, and one per 1,000-entry page an
    /// exhaustive `list_common_prefixes` call would take on real S3.
    list_count: u64,
    /// Every LIST call received, in order.
    recorded_lists: Vec<RecordedList>,
    /// `(prefix, start_after, continuation_token)` for every
    /// `list_common_prefixes_page_resuming` call so tests can verify
    /// `start_after` and `continuation_token` are never combined.
    recorded_delimited_cursors: Vec<(String, Option<String>, Option<String>)>,
    /// LIST calls on exactly these prefixes fail with the given error, simulating
    /// a permission or transport failure on one listing.
    failing_list_prefixes: HashMap<String, S3ClientError>,
    /// `get_object` calls on exactly these keys fail with the given error,
    /// simulating a GET whose body could not be read (#2048). Opt-in: a key not
    /// listed here reads as before.
    failing_get_keys: HashMap<String, S3ClientError>,
    /// `list_objects` on exactly these prefixes first returns this many empty
    /// pages that are still truncated, as S3 can over a run of delete markers
    /// on a versioned bucket, before the real listing.
    empty_truncated_pages: HashMap<String, usize>,
    /// When true, all `delete_object` calls return an internal error.
    fail_deletes: bool,
    /// When true, every `put_object` fails its precondition, simulating a writer
    /// that loses the compare-and-swap race on every attempt.
    fail_all_puts_with_precondition: bool,
    /// `put_object` calls whose key contains one of these fragments wait a
    /// moment (outside the state lock) and then fail with an internal error,
    /// simulating a PUT that dies after a round trip (a 5xx or timeout) while
    /// requests issued alongside it succeed.
    failing_put_key_fragments: Vec<String>,
    /// Conditional `put_object` calls on exactly these keys fail with
    /// `ConditionalConflict` (AWS 409) this many more times, without writing
    /// (#2047).
    conflicting_puts: HashMap<String, usize>,
    /// Preconditions carried by each `put_object` call, in order.
    recorded_puts: Vec<RecordedPut>,
    /// A [`StealHook`] to run before the next `put_object` evaluates its
    /// preconditions, if one has been armed.
    steal_hook: Option<StealHook>,
}

// `steal_hook` holds a boxed closure, which has no `Debug`, so `MockState` is
// formatted without it.
impl std::fmt::Debug for MockState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockState")
            .field("buckets", &self.buckets)
            .field("objects", &self.objects)
            .field("put_count", &self.put_count)
            .field("recorded_puts", &self.recorded_puts)
            .finish_non_exhaustive()
    }
}

/// An in-process S3 mock implementing `S3Api`.
///
/// Designed for deterministic unit tests that exercise the backend logic
/// without an AWS account. Supports optional fault injection to simulate
/// concurrent write conflicts and network errors.
#[derive(Debug, Clone, Default)]
struct MockS3Client {
    /// Shared state, cloneable across multiple backend instances in a test.
    state: Arc<Mutex<MockState>>,
}

impl MockS3Client {
    /// Creates a mock client with the specified buckets pre-seeded.
    fn with_buckets(buckets: &[&str]) -> Self {
        let mut state = MockState::default();
        state.buckets = buckets.iter().map(|b| (*b).to_string()).collect();
        Self {
            state: Arc::new(Mutex::new(state)),
        }
    }

    /// Returns the number of objects currently stored in `bucket`.
    fn bucket_object_count(&self, bucket: &str) -> usize {
        let state = self.state.lock().unwrap();
        state.objects.keys().filter(|(b, _)| b == bucket).count()
    }

    /// Every object key currently stored in `bucket`, sorted.
    ///
    /// Used to assert the *literal* key layout, which
    /// `bucket_object_count` cannot express — the tenant-prefix fidelity tests
    /// (issue #447) need to prove that a safe tenant id still lands on exactly
    /// its pre-fix key, not merely that some object exists.
    fn keys(&self, bucket: &str) -> Vec<String> {
        let state = self.state.lock().unwrap();
        let mut keys: Vec<String> = state
            .objects
            .keys()
            .filter(|(b, _)| b == bucket)
            .map(|(_, k)| k.clone())
            .collect();
        keys.sort();
        keys
    }

    /// Total number of `put_object` calls received so far.
    /// Raw body of one stored object, for tests that re-key an object.
    fn object_body(&self, bucket: &str, key: &str) -> Option<Vec<u8>> {
        self.state
            .lock()
            .unwrap()
            .objects
            .get(&(bucket.to_string(), key.to_string()))
            .map(|o| o.body.clone())
    }

    fn put_count(&self) -> u64 {
        self.state.lock().unwrap().put_count
    }

    fn get_count(&self) -> u64 {
        self.state.lock().unwrap().get_count
    }

    fn list_count(&self) -> u64 {
        self.state.lock().unwrap().list_count
    }

    /// Every LIST call received so far, in order.
    fn recorded_lists(&self) -> Vec<RecordedList> {
        self.state.lock().unwrap().recorded_lists.clone()
    }

    fn recorded_delimited_cursors(&self) -> Vec<(String, Option<String>, Option<String>)> {
        self.state
            .lock()
            .unwrap()
            .recorded_delimited_cursors
            .clone()
    }

    /// Makes every subsequent LIST call on exactly `prefix` fail with `error`.
    fn fail_lists_at(&self, prefix: &str, error: S3ClientError) {
        self.state
            .lock()
            .unwrap()
            .failing_list_prefixes
            .insert(prefix.to_string(), error);
    }

    /// Makes every subsequent `get_object` call on exactly `key` fail with
    /// `error`.
    fn fail_gets_at(&self, key: &str, error: S3ClientError) {
        self.state
            .lock()
            .unwrap()
            .failing_get_keys
            .insert(key.to_string(), error);
    }

    /// Makes every subsequent `list_objects` call on exactly `prefix` return
    /// `pages` empty, truncated pages before the real listing.
    fn empty_truncated_pages_at(&self, prefix: &str, pages: usize) {
        self.state
            .lock()
            .unwrap()
            .empty_truncated_pages
            .insert(prefix.to_string(), pages);
    }

    /// Stores tiny objects at `keys` directly, without counting or recording
    /// puts: seeds thousands of keys in the real layout cheaply.
    fn seed_keys<I, K>(&self, bucket: &str, keys: I)
    where
        I: IntoIterator<Item = K>,
        K: Into<String>,
    {
        let mut state = self.state.lock().unwrap();
        for key in keys {
            state.etag_counter += 1;
            let etag = format!("etag-{}", state.etag_counter);
            state.objects.insert(
                (bucket.to_string(), key.into()),
                MockObject {
                    body: b"{}".to_vec(),
                    etag,
                    last_modified: Utc::now(),
                },
            );
        }
    }

    /// Records one LIST call and returns the injected failure for its prefix,
    /// if any.
    fn record_list(state: &mut MockState, list: RecordedList) -> Result<(), S3ClientError> {
        state.list_count += 1;
        let failure = state.failing_list_prefixes.get(&list.prefix).cloned();
        state.recorded_lists.push(list);
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// The preconditions carried by every `put_object` call so far, in order.
    fn recorded_puts(&self) -> Vec<RecordedPut> {
        self.state.lock().unwrap().recorded_puts.clone()
    }

    /// Makes every subsequent `put_object` fail its precondition, simulating a
    /// writer that loses the compare-and-swap race on every single attempt.
    fn fail_all_puts_with_precondition(&self) {
        self.state.lock().unwrap().fail_all_puts_with_precondition = true;
    }

    /// Makes every subsequent `put_object` whose key contains `fragment` fail
    /// with an internal error after a short delay, so PUTs issued concurrently
    /// with it get to complete first.
    fn fail_puts_after_round_trip_containing(&self, fragment: &str) {
        self.state
            .lock()
            .unwrap()
            .failing_put_key_fragments
            .push(fragment.to_string());
    }

    /// Makes the next `times` *conditional* `put_object` calls on exactly `key`
    /// fail with `ConditionalConflict` (AWS `409 ConditionalRequestConflict`)
    /// without writing; `usize::MAX` means always (#2047). Unconditional puts
    /// never consume the count. The conflicting calls are still counted and
    /// recorded.
    fn conflict_puts_at(&self, key: &str, times: usize) {
        self.state
            .lock()
            .unwrap()
            .conflicting_puts
            .insert(key.to_string(), times);
    }

    /// Arranges for a concurrent writer to overwrite `key` with `body` exactly
    /// once, immediately before the next `put_object` call evaluates its
    /// preconditions.
    ///
    /// This lands the "thief" inside the caller's read-then-write window, which
    /// is the only way to deterministically drive the compare-and-swap conflict
    /// paths: the mock is synchronous, so genuinely concurrent tasks would
    /// otherwise run to completion one after another without interleaving.
    fn steal_once(&self, bucket: &str, key: &str, body: Vec<u8>) {
        let entry_key = (bucket.to_string(), key.to_string());
        let mut state = self.state.lock().unwrap();
        state.steal_hook = Some(Box::new(move |state: &mut MockState| {
            state.etag_counter += 1;
            let etag = format!("etag-{}", state.etag_counter);
            state.objects.insert(
                entry_key,
                MockObject {
                    body,
                    etag,
                    last_modified: Utc::now(),
                },
            );
        }));
    }
}

#[async_trait]
impl S3Api for MockS3Client {
    // The two HEAD operations below report `BucketNotFound` for a missing
    // bucket, mirroring the real client after #284. A HEAD response is bodyless,
    // so real S3 cannot tag it `<Code>NoSuchBucket</Code>` directly — but the
    // real `AwsS3Client` now disambiguates anyway: `head_bucket` treats its own
    // (unambiguous) 404 as `BucketNotFound`, and `head_object`, on a bodyless
    // 404, issues a follow-up `HeadBucket` to tell a missing object apart from a
    // missing bucket. So the mock is not inventing a distinction the real client
    // lacks — it is modelling the outcome the real client now produces.
    async fn head_bucket(&self, bucket: &str) -> Result<(), S3ClientError> {
        let state = self.state.lock().unwrap();
        if state.buckets.contains(bucket) {
            Ok(())
        } else {
            Err(S3ClientError::BucketNotFound(bucket.to_string()))
        }
    }

    async fn head_object(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Option<ObjectMetadata>, S3ClientError> {
        let state = self.state.lock().unwrap();
        // A missing bucket is an error, never `Ok(None)`: the real client reaches
        // this verdict via a follow-up `HeadBucket` on a bodyless 404; the mock
        // reaches it directly from its in-memory bucket set. Either way, a
        // misconfigured store must not read as an absent object.
        if !state.buckets.contains(bucket) {
            return Err(S3ClientError::BucketNotFound(bucket.to_string()));
        }
        Ok(state
            .objects
            .get(&(bucket.to_string(), key.to_string()))
            .map(|object| ObjectMetadata {
                etag: Some(object.etag.clone()),
                last_modified: Some(object.last_modified),
                size: object.body.len() as i64,
            }))
    }

    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Option<ObjectData>, S3ClientError> {
        let mut state = self.state.lock().unwrap();
        state.get_count += 1;
        if !state.buckets.contains(bucket) {
            return Err(S3ClientError::BucketNotFound(bucket.to_string()));
        }
        if let Some(error) = state.failing_get_keys.get(key).cloned() {
            return Err(error);
        }
        Ok(state
            .objects
            .get(&(bucket.to_string(), key.to_string()))
            .map(|object| ObjectData {
                bytes: object.body.clone(),
                metadata: ObjectMetadata {
                    etag: Some(object.etag.clone()),
                    last_modified: Some(object.last_modified),
                    size: object.body.len() as i64,
                },
            }))
    }

    async fn put_object(
        &self,
        bucket: &str,
        key: &str,
        body: Vec<u8>,
        _content_type: Option<&str>,
        if_match: Option<&str>,
        if_none_match: Option<&str>,
    ) -> Result<ObjectMetadata, S3ClientError> {
        let fails_after_round_trip = {
            let state = self.state.lock().unwrap();
            state
                .failing_put_key_fragments
                .iter()
                .any(|fragment| key.contains(fragment.as_str()))
        };
        if fails_after_round_trip {
            self.state.lock().unwrap().put_count += 1;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            return Err(S3ClientError::Internal(format!(
                "injected PUT failure for {key}"
            )));
        }
        let mut state = self.state.lock().unwrap();
        if !state.buckets.contains(bucket) {
            return Err(S3ClientError::BucketNotFound(bucket.to_string()));
        }
        state.put_count += 1;
        state.recorded_puts.push(RecordedPut {
            key: key.to_string(),
            if_match: if_match.map(str::to_string),
            if_none_match: if_none_match.map(str::to_string),
        });
        if state.fail_all_puts_with_precondition {
            return Err(S3ClientError::PreconditionFailed);
        }

        // A concurrent writer landing between the caller's read and this write.
        // It runs before the preconditions below are evaluated, so a caller whose
        // ETag is now stale correctly sees `PreconditionFailed`.
        if let Some(steal) = state.steal_hook.take() {
            steal(&mut state);
        }

        // A conflicting conditional write in flight on this key (#2047): S3
        // answers 409 and writes nothing. Only conditional puts are refused.
        let conditional = if_match.is_some() || if_none_match.is_some();
        if conditional
            && let Some(remaining) = state.conflicting_puts.get_mut(key)
            && *remaining > 0
        {
            *remaining -= 1;
            return Err(S3ClientError::ConditionalConflict(
                "A conflicting conditional operation is currently in progress against this \
                 resource. Try again."
                    .to_string(),
            ));
        }

        let entry_key = (bucket.to_string(), key.to_string());
        let existing = state.objects.get(&entry_key).cloned();

        if let Some("*") = if_none_match {
            if existing.is_some() {
                return Err(S3ClientError::PreconditionFailed);
            }
        }

        if let Some(expected) = if_match {
            let Some(existing) = existing.as_ref() else {
                return Err(S3ClientError::PreconditionFailed);
            };
            if existing.etag != expected {
                return Err(S3ClientError::PreconditionFailed);
            }
        }

        state.etag_counter += 1;
        let etag = format!("etag-{}", state.etag_counter);
        let object = MockObject {
            body,
            etag: etag.clone(),
            last_modified: Utc::now(),
        };
        state.objects.insert(entry_key, object);

        Ok(ObjectMetadata {
            etag: Some(etag),
            last_modified: Some(Utc::now()),
            size: 0,
        })
    }

    async fn delete_object(&self, bucket: &str, key: &str) -> Result<(), S3ClientError> {
        let mut state = self.state.lock().unwrap();
        if state.fail_deletes {
            return Err(S3ClientError::Internal("forced delete failure".to_string()));
        }
        state.objects.remove(&(bucket.to_string(), key.to_string()));
        Ok(())
    }

    async fn list_objects(
        &self,
        bucket: &str,
        prefix: &str,
        continuation: Option<&str>,
        max_keys: Option<i32>,
    ) -> Result<ListObjectsResult, S3ClientError> {
        let mut state = self.state.lock().unwrap();
        Self::record_list(
            &mut state,
            RecordedList {
                prefix: prefix.to_string(),
                delimiter: None,
                start_after: None,
                max_keys,
            },
        )?;
        // Faithful to S3: listing a bucket that does not exist is `NoSuchBucket`,
        // not an empty listing. Otherwise a misconfigured bucket would report zero
        // objects, and `count` would confidently answer "no resources".
        if !state.buckets.contains(bucket) {
            return Err(S3ClientError::BucketNotFound(bucket.to_string()));
        }
        // Leading empty-but-truncated pages: tokens `empty-<served>` walk
        // through them, and the real listing starts after the last one.
        let empty_pages = state
            .empty_truncated_pages
            .get(prefix)
            .copied()
            .unwrap_or(0);
        let served = match continuation {
            None => Some(0),
            Some(token) => token
                .strip_prefix("empty-")
                .map(|n| n.parse::<usize>().expect("mock token")),
        };
        if let Some(served) = served.filter(|served| *served < empty_pages) {
            return Ok(ListObjectsResult {
                items: Vec::new(),
                next_continuation_token: Some(format!("empty-{}", served + 1)),
            });
        }
        let mut keys = state
            .objects
            .iter()
            .filter(|((b, key), _)| b == bucket && key.starts_with(prefix))
            .map(|((_, key), value)| ListObjectItem {
                key: key.clone(),
                etag: Some(value.etag.clone()),
                last_modified: Some(value.last_modified),
                size: value.body.len() as i64,
            })
            .collect::<Vec<_>>();

        keys.sort_by(|a, b| a.key.cmp(&b.key));

        let start = continuation
            .and_then(|token| token.parse::<usize>().ok())
            .unwrap_or(0)
            .min(keys.len());
        let max = max_keys.unwrap_or(1000).max(1) as usize;
        let end = start.saturating_add(max).min(keys.len());

        let items = keys[start..end].to_vec();
        let next_continuation_token = if end < keys.len() {
            Some(end.to_string())
        } else {
            None
        };

        Ok(ListObjectsResult {
            items,
            next_continuation_token,
        })
    }

    async fn list_common_prefixes(
        &self,
        bucket: &str,
        prefix: &str,
        delimiter: &str,
    ) -> Result<Vec<String>, S3ClientError> {
        let mut state = self.state.lock().unwrap();
        Self::record_list(
            &mut state,
            RecordedList {
                prefix: prefix.to_string(),
                delimiter: Some(delimiter.to_string()),
                start_after: None,
                max_keys: None,
            },
        )?;
        if !state.buckets.contains(bucket) {
            return Err(S3ClientError::BucketNotFound(bucket.to_string()));
        }
        let mut prefixes: Vec<String> = state
            .objects
            .keys()
            .filter(|(b, key)| b == bucket && key.starts_with(prefix))
            .filter_map(|(_, key)| {
                key[prefix.len()..]
                    .split_once(delimiter)
                    .map(|(segment, _)| format!("{prefix}{segment}{delimiter}"))
            })
            .collect();
        prefixes.sort();
        prefixes.dedup();
        // The real client follows continuation to exhaustion: one request per
        // 1,000 groups, and the one above already counted the first.
        state.list_count += (prefixes.len().saturating_sub(1) / 1000) as u64;
        Ok(prefixes)
    }

    /// Faithful to `ListObjectsV2` with a delimiter: `start_after` filters
    /// *keys*, so a group is listed again when any of its keys sorts after
    /// `start_after`, and `max_keys` bounds groups and objects together.
    async fn list_common_prefixes_page(
        &self,
        bucket: &str,
        prefix: &str,
        delimiter: &str,
        start_after: Option<&str>,
        max_keys: Option<i32>,
    ) -> Result<DelimitedListPage, S3ClientError> {
        self.list_common_prefixes_page_resuming(
            bucket,
            prefix,
            delimiter,
            start_after.map(super::client::DelimitedListCursor::StartAfter),
            max_keys,
        )
        .await
    }

    async fn list_common_prefixes_page_resuming(
        &self,
        bucket: &str,
        prefix: &str,
        delimiter: &str,
        cursor: Option<super::client::DelimitedListCursor<'_>>,
        max_keys: Option<i32>,
    ) -> Result<DelimitedListPage, S3ClientError> {
        use super::client::DelimitedListCursor;

        let (start_after_arg, token_arg) = match cursor {
            None => (None, None),
            Some(DelimitedListCursor::StartAfter(sa)) => (Some(sa), None),
            Some(DelimitedListCursor::ContinuationToken(tok)) => (None, Some(tok)),
        };

        let mut state = self.state.lock().unwrap();
        state.recorded_delimited_cursors.push((
            prefix.to_string(),
            start_after_arg.map(str::to_string),
            token_arg.map(str::to_string),
        ));
        Self::record_list(
            &mut state,
            RecordedList {
                prefix: prefix.to_string(),
                delimiter: Some(delimiter.to_string()),
                start_after: start_after_arg.map(str::to_string),
                max_keys,
            },
        )?;
        if !state.buckets.contains(bucket) {
            return Err(S3ClientError::BucketNotFound(bucket.to_string()));
        }

        // Emulate leading empty-but-truncated pages (as S3 can return over a
        // run of delete markers on a versioned bucket) before serving real
        // entries.
        let empty_pages = state
            .empty_truncated_pages
            .get(prefix)
            .copied()
            .unwrap_or(0);
        let effective_start_after: Option<String> = match (start_after_arg, token_arg) {
            (sa, None) => {
                if empty_pages > 0 {
                    return Ok(DelimitedListPage {
                        common_prefixes: Vec::new(),
                        items: Vec::new(),
                        is_truncated: true,
                        next_continuation_token: Some(format!("empty-1|{}", sa.unwrap_or(""))),
                    });
                }
                sa.map(str::to_string)
            }
            (None, Some(tok)) => {
                if let Some(rest) = tok.strip_prefix("empty-") {
                    let (n_str, orig_sa) = rest.split_once('|').expect("mock empty token");
                    let served: usize = n_str.parse().expect("mock empty page count");
                    if served < empty_pages {
                        return Ok(DelimitedListPage {
                            common_prefixes: Vec::new(),
                            items: Vec::new(),
                            is_truncated: true,
                            next_continuation_token: Some(format!(
                                "empty-{}|{orig_sa}",
                                served + 1
                            )),
                        });
                    }
                    (!orig_sa.is_empty()).then(|| orig_sa.to_string())
                } else if let Some(after) = tok.strip_prefix("after|") {
                    Some(after.to_string())
                } else {
                    return Err(S3ClientError::Internal(format!(
                        "unexpected mock continuation token: {tok}"
                    )));
                }
            }
            (Some(_), Some(_)) => {
                return Err(S3ClientError::Internal(
                    "start_after and continuation_token must never be combined".to_string(),
                ));
            }
        };

        let mut keys: Vec<(&String, &MockObject)> = state
            .objects
            .iter()
            .filter(|((b, key), _)| {
                b == bucket
                    && key.starts_with(prefix)
                    && effective_start_after
                        .as_deref()
                        .is_none_or(|after| key.as_str() > after)
            })
            .map(|((_, key), object)| (key, object))
            .collect();
        keys.sort_by(|a, b| a.0.cmp(b.0));

        let limit = max_keys.unwrap_or(1000).max(1) as usize;
        let mut page = DelimitedListPage::default();
        let mut entries = 0;
        for (key, object) in keys {
            let rest = &key[prefix.len()..];
            let group = rest
                .split_once(delimiter)
                .map(|(segment, _)| format!("{prefix}{segment}{delimiter}"));
            // Keys of one group are contiguous in key order.
            if group.is_some() && page.common_prefixes.last() == group.as_ref() {
                continue;
            }
            if entries == limit {
                page.is_truncated = true;
                break;
            }
            entries += 1;
            match group {
                Some(group) => page.common_prefixes.push(group),
                None => page.items.push(ListObjectItem {
                    key: key.clone(),
                    etag: Some(object.etag.clone()),
                    last_modified: Some(object.last_modified),
                    size: object.body.len() as i64,
                }),
            }
        }
        if page.is_truncated {
            let last_entry = page
                .common_prefixes
                .last()
                .map(String::as_str)
                .max(page.items.last().map(|i| i.key.as_str()));
            if let Some(last) = last_entry {
                let resume = match last.strip_suffix('/') {
                    Some(group) => format!("{group}0"),
                    None => last.to_string(),
                };
                page.next_continuation_token = Some(format!("after|{resume}"));
            }
        }
        Ok(page)
    }
}

/// Constructs a `PrefixPerTenant` backend backed by the given mock client.
fn make_prefix_backend(mock: Arc<MockS3Client>) -> S3Backend {
    let config = S3BackendConfig {
        tenancy_mode: S3TenancyMode::PrefixPerTenant {
            bucket: "test-bucket".to_string(),
        },
        validate_buckets_on_startup: false,
        ..Default::default()
    };

    S3Backend::with_client(config, mock).expect("backend")
}

/// Constructs a `BucketPerTenant` backend backed by the given mock client
/// with `tenant-a → bucket-a`, `tenant-b → bucket-b`, and a system bucket.
fn make_bucket_backend(mock: Arc<MockS3Client>) -> S3Backend {
    let mut tenant_bucket_map = HashMap::new();
    tenant_bucket_map.insert("tenant-a".to_string(), "bucket-a".to_string());
    tenant_bucket_map.insert("tenant-b".to_string(), "bucket-b".to_string());

    let config = S3BackendConfig {
        tenancy_mode: S3TenancyMode::BucketPerTenant {
            tenant_bucket_map,
            default_system_bucket: Some("system-bucket".to_string()),
        },
        validate_buckets_on_startup: false,
        ..Default::default()
    };

    S3Backend::with_client(config, mock).expect("backend")
}

/// Creates a full-access `TenantContext` for the given tenant ID string.
fn tenant(id: &str) -> TenantContext {
    TenantContext::new(TenantId::new(id), TenantPermissions::full_access())
}

#[cfg(all(feature = "R4", feature = "R5"))]
#[test]
fn configured_fhir_version_controls_sof_compartment() {
    // Generated FHIR resource deserialization needs a larger stack in debug
    // builds. Give the runner's blocking engine thread room without requiring
    // a process-wide RUST_MIN_STACK setting for this regression test.
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .thread_stack_size(16 * 1024 * 1024)
        .build()
        .expect("test runtime")
        .block_on(async {
            use crate::core::sof_runner::ViewFilters;

            for version in [FhirVersion::R4, FhirVersion::R5] {
                let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])))
                    .with_fhir_version(version);
                let tenant = tenant("sof-version");
                for patient in ["p1", "p2"] {
                    backend
                        .create(
                            &tenant,
                            "Patient",
                            json!({"resourceType":"Patient", "id":patient}),
                            version,
                        )
                        .await
                        .expect("seed supporting patient");
                    backend.create(&tenant, "Task", json!({"resourceType":"Task", "id":format!("task-{patient}"),
                        "status":"requested", "intent":"order", "for":{"reference":format!("Patient/{patient}")}}), version)
                        .await.expect("seed task");
                }
                // The runner clones the backend for scanning and resolving references;
                // constructing it from a clone must retain the configured version too.
                let runner = backend.clone().sof_runner().expect("runner");
                let view = json!({"resourceType":"ViewDefinition", "resource":"Task", "status":"active",
                    "select":[{"column":[{"path":"id", "name":"task_id"}]}]});
                let unfiltered = runner
                    .run_view(&tenant, view.clone(), ViewFilters::default())
                    .await
                    .expect("run unfiltered view")
                    .collect::<Vec<_>>()
                    .await;
                assert_eq!(unfiltered.len(), 2);
                for row in unfiltered {
                    row.expect("unfiltered row");
                }
                let mut stream = runner
                    .run_view(
                        &tenant,
                        view,
                        ViewFilters {
                            patient: vec!["Patient/p1".into()],
                            ..Default::default()
                        },
                    )
                    .await
                    .expect("run filtered view");
                let mut ids = Vec::new();
                while let Some(row) = stream.next().await {
                    ids.push(
                        row.expect("filtered row")["task_id"]
                            .as_str()
                            .unwrap()
                            .to_string(),
                    );
                }
                if version == FhirVersion::R5 {
                    assert_eq!(ids, ["task-p1"]);
                } else {
                    assert!(ids.is_empty());
                }
            }
        });
}

#[tokio::test]
async fn crud_happy_path_and_count() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    let created = backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType":"Patient","id":"p1","active":true}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let read = backend
        .read(&tenant, "Patient", "p1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.id(), created.id());

    let updated = backend
        .update(
            &tenant,
            &read,
            json!({"resourceType":"Patient","id":"p1","active":false}),
        )
        .await
        .unwrap();
    assert_eq!(updated.version_id(), "2");

    let count_before_delete = backend.count(&tenant, Some("Patient")).await.unwrap();
    assert_eq!(count_before_delete, 1);

    backend.delete(&tenant, "Patient", "p1").await.unwrap();

    let count_after_delete = backend.count(&tenant, Some("Patient")).await.unwrap();
    assert_eq!(count_after_delete, 0);
}

/// #2523: nothing to delete is `NotFound` on S3, as on every other backend
/// and as `ResourceStorage::delete` documents — also for a tombstone, which
/// used to be `Gone` (`410` on a repeated `DELETE`, where the other backends
/// answered `404`). Nothing is written for it: no history version, no new
/// tombstone. The REST layer answers it as a `204` no-op.
#[tokio::test]
async fn delete_with_nothing_to_delete_is_not_found_and_writes_nothing() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType":"Patient","id":"p1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend.delete(&tenant, "Patient", "p1").await.unwrap();

    let history = || async {
        backend
            .history_instance(
                &tenant,
                "Patient",
                "p1",
                &HistoryParams::new().include_deleted(true),
            )
            .await
            .unwrap()
            .items
            .iter()
            .map(|item| {
                (
                    item.resource.version_id().to_string(),
                    item.resource.last_modified(),
                )
            })
            .collect::<Vec<_>>()
    };
    let before = history().await;
    assert_eq!(before.len(), 2, "{before:?}");

    for id in ["p1", "p1", "never-existed"] {
        let err = backend
            .delete(&tenant, "Patient", id)
            .await
            .expect_err("nothing to delete");
        assert!(
            matches!(err, StorageError::Resource(ResourceError::NotFound { .. })),
            "{id}: {err:?}"
        );
        let err = backend
            .delete_versioned(&tenant, "Patient", id, "2")
            .await
            .expect_err("nothing to delete");
        assert!(
            matches!(err, StorageError::Resource(ResourceError::NotFound { .. })),
            "{id}: {err:?}"
        );
    }
    assert_eq!(history().await, before);
}

/// Regression test for #787 on the S3 backend specifically: creating a
/// SearchParameter must make it immediately visible in that tenant's
/// registry — S3's `create()`/`update()`/`delete()` never invalidated any
/// overlay at all before this fix (S3 had no real per-tenant registry to
/// invalidate; the composite handed Elasticsearch a `base_only()` container
/// whose loader unconditionally returned an empty overlay for every tenant).
#[tokio::test]
async fn search_parameter_write_updates_the_tenant_registry_immediately() {
    use crate::core::search::SearchProvider;

    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    // Not yet registered: creating a Patient under a code the registry
    // doesn't know about must not resolve.
    assert!(
        backend
            .search_param_registry(&tenant)
            .read()
            .get_param("Patient", "nickname-s3")
            .is_none()
    );

    let sp = backend
        .create(
            &tenant,
            "SearchParameter",
            json!({
                "resourceType": "SearchParameter",
                "id": "patient-nickname-s3",
                "url": "http://acme.health/fhir/SearchParameter/patient-nickname-s3",
                "name": "nickname-s3",
                "status": "active",
                "code": "nickname-s3",
                "base": ["Patient"],
                "type": "string",
                "expression": "Patient.name.where(use = 'nickname').given"
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Immediately visible — no separate refresh call, no TTL wait.
    let registered = backend
        .search_param_registry(&tenant)
        .read()
        .get_param("Patient", "nickname-s3")
        .expect("SearchParameter should be registered immediately after create");
    assert_eq!(
        registered.url,
        "http://acme.health/fhir/SearchParameter/patient-nickname-s3"
    );

    // Another tenant never sees it (per-tenant overlay, not a global cache).
    let other_tenant =
        TenantContext::new(TenantId::new("tenant-b"), TenantPermissions::full_access());
    assert!(
        backend
            .search_param_registry(&other_tenant)
            .read()
            .get_param("Patient", "nickname-s3")
            .is_none()
    );

    // Deleting it removes it from the registry immediately too.
    backend
        .delete(&tenant, "SearchParameter", sp.id())
        .await
        .unwrap();
    assert!(
        backend
            .search_param_registry(&tenant)
            .read()
            .get_param("Patient", "nickname-s3")
            .is_none(),
        "a deleted SearchParameter must drop out of the registry immediately"
    );
}

#[tokio::test]
async fn crud_duplicate_create_and_missing_read() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType":"Patient","id":"dup"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let duplicate = backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType":"Patient","id":"dup"}),
            FhirVersion::default(),
        )
        .await;

    assert!(matches!(
        duplicate,
        Err(StorageError::Resource(ResourceError::AlreadyExists { .. }))
    ));

    let missing = backend.read(&tenant, "Patient", "missing").await.unwrap();
    assert!(missing.is_none());
}

#[tokio::test]
async fn crud_concurrent_create_race() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    let b1 = backend.clone();
    let b2 = backend.clone();
    let t1 = tenant.clone();
    let t2 = tenant.clone();

    let fut1 = tokio::spawn(async move {
        b1.create(
            &t1,
            "Patient",
            json!({"resourceType":"Patient","id":"race"}),
            FhirVersion::default(),
        )
        .await
    });
    let fut2 = tokio::spawn(async move {
        b2.create(
            &t2,
            "Patient",
            json!({"resourceType":"Patient","id":"race"}),
            FhirVersion::default(),
        )
        .await
    });

    let r1 = fut1.await.unwrap();
    let r2 = fut2.await.unwrap();

    let success_count = [r1.is_ok(), r2.is_ok()].into_iter().filter(|v| *v).count();
    let exists_count = [r1, r2]
        .into_iter()
        .filter(|r| {
            matches!(
                r,
                Err(StorageError::Resource(ResourceError::AlreadyExists { .. }))
            )
        })
        .count();

    assert_eq!(success_count, 1);
    assert_eq!(exists_count, 1);
}

#[tokio::test]
async fn versioning_vread_and_conflict() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    let created = backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType":"Patient","id":"v1","active":true}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let updated = backend
        .update_with_match(
            &tenant,
            "Patient",
            "v1",
            created.version_id(),
            json!({"resourceType":"Patient","id":"v1","active":false}),
        )
        .await
        .unwrap();

    assert_eq!(updated.version_id(), "2");

    let versions = backend
        .list_versions(&tenant, "Patient", "v1")
        .await
        .unwrap();
    assert_eq!(versions, vec!["1".to_string(), "2".to_string()]);

    let first = backend
        .vread(&tenant, "Patient", "v1", "1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.version_id(), "1");

    let stale = backend
        .update_with_match(
            &tenant,
            "Patient",
            "v1",
            "1",
            json!({"resourceType":"Patient","id":"v1","active":true}),
        )
        .await;

    assert!(matches!(
        stale,
        Err(StorageError::Concurrency(
            ConcurrencyError::VersionConflict { .. }
        ))
    ));
}

#[tokio::test]
async fn versioning_parallel_updates_one_conflicts() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    let current = backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType":"Patient","id":"parallel"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let expected = current.version_id().to_string();

    let b1 = backend.clone();
    let b2 = backend.clone();
    let t1 = tenant.clone();
    let t2 = tenant.clone();

    let f1 = tokio::spawn(async move {
        b1.update_with_match(
            &t1,
            "Patient",
            "parallel",
            &expected,
            json!({"resourceType":"Patient","id":"parallel","a":1}),
        )
        .await
    });

    let f2 = tokio::spawn(async move {
        b2.update_with_match(
            &t2,
            "Patient",
            "parallel",
            "1",
            json!({"resourceType":"Patient","id":"parallel","b":2}),
        )
        .await
    });

    let r1 = f1.await.unwrap();
    let r2 = f2.await.unwrap();

    let successes = [r1.is_ok(), r2.is_ok()].into_iter().filter(|v| *v).count();
    assert_eq!(successes, 1);
}

#[tokio::test]
async fn history_instance_type_system_and_invalid_cursor() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    let created = backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType":"Patient","id":"h1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let updated = backend
        .update(
            &tenant,
            &created,
            json!({"resourceType":"Patient","id":"h1","active":true}),
        )
        .await
        .unwrap();

    backend.delete(&tenant, "Patient", "h1").await.unwrap();

    let history = backend
        .history_instance(
            &tenant,
            "Patient",
            "h1",
            &HistoryParams::new().include_deleted(true),
        )
        .await
        .unwrap();

    assert_eq!(history.items.len(), 3);
    assert_eq!(history.items[0].resource.version_id(), "3");
    assert_eq!(history.items[1].resource.version_id(), updated.version_id());

    let type_history = backend
        .history_type(
            &tenant,
            "Patient",
            &HistoryParams::new().include_deleted(true),
        )
        .await
        .unwrap();
    assert!(type_history.items.len() >= 3);

    let system_history = backend
        .history_system(&tenant, &HistoryParams::new().include_deleted(true))
        .await
        .unwrap();
    assert!(system_history.items.len() >= 3);

    let bad_cursor = PageCursor::new(vec![CursorValue::String("bad".to_string())], "oops").encode();
    let params = HistoryParams {
        pagination: Pagination {
            count: 10,
            mode: PaginationMode::Cursor(Some(PageCursor::decode(&bad_cursor).unwrap())),
        },
        ..HistoryParams::new()
    };

    let invalid = backend
        .history_instance(&tenant, "Patient", "h1", &params)
        .await;

    assert!(matches!(
        invalid,
        Err(StorageError::Search(SearchError::InvalidCursor { .. }))
    ));
}

#[tokio::test]
async fn type_history_reads_only_the_requested_page() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");

    for i in 0..12 {
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType":"Patient","id":format!("p{i}")}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        // Event keys carry the time in milliseconds; keep them distinct.
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
    }

    let params = HistoryParams {
        pagination: Pagination {
            count: 3,
            mode: PaginationMode::Offset(0),
        },
        ..HistoryParams::new().include_deleted(true)
    };

    let gets_before = mock.get_count();
    let page = backend
        .history_type(&tenant, "Patient", &params)
        .await
        .unwrap();
    let gets = mock.get_count() - gets_before;

    assert_eq!(page.items.len(), 3);
    assert_eq!(page.page_info.total, Some(12));
    assert!(page.page_info.has_next);
    let ids: Vec<&str> = page.items.iter().map(|e| e.resource.id()).collect();
    assert_eq!(ids, ["p11", "p10", "p9"]);
    // Two GETs (event + snapshot) per entry on the page, none for the other 9.
    assert_eq!(gets, 6);

    let gets_before = mock.get_count();
    let system = backend.history_system(&tenant, &params).await.unwrap();
    assert_eq!(system.items.len(), 3);
    assert_eq!(mock.get_count() - gets_before, 6);
}

/// A version snapshot PUT that fails after a round trip must not leave its
/// history index events behind. The key-paged `_history` reader counts
/// `total` from the events and only fetches snapshots for the page, so an
/// orphan event would read as `total=1` with no entries on every later
/// `_history` query. Writing the snapshot before the events keeps "an event
/// implies its snapshot"; joining all three PUTs let the events land while
/// the snapshot PUT was still in flight.
#[tokio::test]
async fn failed_history_snapshot_put_leaves_no_index_event() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");
    let started = Utc::now() - chrono::Duration::seconds(5);

    mock.fail_puts_after_round_trip_containing("/_history/");
    let err = backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "id": "orphan"}),
            FhirVersion::default(),
        )
        .await;
    assert!(err.is_err(), "the snapshot PUT failure must surface");

    let events: Vec<String> = mock
        .keys("test-bucket")
        .into_iter()
        .filter(|key| key.contains("/history/"))
        .collect();
    assert!(
        events.is_empty(),
        "no history index event may outlive a failed snapshot PUT: {events:?}"
    );

    for params in [
        HistoryParams::new().include_deleted(true),
        HistoryParams::new(),
        HistoryParams::new().since(started),
    ] {
        let page = backend.history_system(&tenant, &params).await.unwrap();
        assert!(page.items.is_empty());
        assert_eq!(page.page_info.total.unwrap_or(0), 0, "{params:?}");
        let page = backend
            .history_type(&tenant, "Patient", &params)
            .await
            .unwrap();
        assert!(page.items.is_empty());
        assert_eq!(page.page_info.total.unwrap_or(0), 0, "{params:?}");
    }
}

/// Creates `n` Patients a few milliseconds apart so every history event key
/// carries a distinct millisecond, and returns them in creation order.
async fn create_spaced_patients(
    backend: &S3Backend,
    tenant: &TenantContext,
    n: usize,
) -> Vec<StoredResource> {
    let mut created = Vec::with_capacity(n);
    for i in 0..n {
        created.push(
            backend
                .create(
                    tenant,
                    "Patient",
                    json!({"resourceType":"Patient","id":format!("p{i}")}),
                    FhirVersion::default(),
                )
                .await
                .unwrap(),
        );
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
    }
    created
}

fn history_page_params(count: u32, offset: u32) -> HistoryParams {
    HistoryParams {
        pagination: Pagination {
            count,
            mode: PaginationMode::Offset(offset),
        },
        ..HistoryParams::new().include_deleted(true)
    }
}

fn history_ids(page: &HistoryPage) -> Vec<&str> {
    page.items.iter().map(|e| e.resource.id()).collect()
}

/// `_since` / `before` are decided from the event key: only the events in the
/// millisecond a bound falls in have their index body read, and only the page
/// has its snapshots read (#1356).
#[tokio::test]
async fn system_history_since_and_before_window_from_the_keys() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");
    let created = create_spaced_patients(&backend, &tenant, 12).await;

    // `since` is p6's exact timestamp: p6 is in (>=), p0..p5 are out.
    let params = HistoryParams {
        since: Some(created[6].last_modified()),
        ..history_page_params(3, 0)
    };
    let gets_before = mock.get_count();
    let page = backend.history_system(&tenant, &params).await.unwrap();
    let gets = mock.get_count() - gets_before;
    assert_eq!(history_ids(&page), ["p11", "p10", "p9"]);
    assert_eq!(page.page_info.total, Some(6));
    assert!(page.page_info.has_next);
    // p6's index body (the boundary millisecond) plus event + snapshot for the
    // three entries on the page; nothing for the five excluded by key.
    assert_eq!(gets, 1 + 2 * 3);

    // One nanosecond later than p6's timestamp excludes it — the sub-millisecond
    // part is only in the body, so this is what the boundary read is for.
    let params = HistoryParams {
        since: Some(created[6].last_modified() + chrono::Duration::nanoseconds(1)),
        ..history_page_params(10, 0)
    };
    let gets_before = mock.get_count();
    let page = backend.history_system(&tenant, &params).await.unwrap();
    assert_eq!(page.page_info.total, Some(5));
    assert_eq!(history_ids(&page), ["p11", "p10", "p9", "p8", "p7"]);
    assert_eq!(mock.get_count() - gets_before, 1 + 2 * 5);

    // A window: `before` is exclusive, so p9 is out and p6..p8 remain. Both
    // boundary bodies are read, then the page.
    let params = HistoryParams {
        since: Some(created[6].last_modified()),
        before: Some(created[9].last_modified()),
        ..history_page_params(2, 0)
    };
    let gets_before = mock.get_count();
    let page = backend.history_system(&tenant, &params).await.unwrap();
    assert_eq!(page.page_info.total, Some(3));
    assert_eq!(history_ids(&page), ["p8", "p7"]);
    assert!(page.page_info.has_next);
    // p6 (boundary, kept) costs 1 GET for its body and p9 (boundary, dropped)
    // costs 1; the page's two entries cost 2 each.
    assert_eq!(mock.get_count() - gets_before, 2 + 2 * 2);

    // Second page of the window: the kept boundary entry p6 is on it, and its
    // body was already read, so it costs one GET (the snapshot) and p7
    // costs none since it is off the page.
    let params = HistoryParams {
        since: Some(created[6].last_modified()),
        before: Some(created[9].last_modified()),
        ..history_page_params(2, 2)
    };
    let gets_before = mock.get_count();
    let page = backend.history_system(&tenant, &params).await.unwrap();
    assert_eq!(history_ids(&page), ["p6"]);
    assert!(!page.page_info.has_next);
    assert!(page.page_info.has_previous);
    assert_eq!(mock.get_count() - gets_before, 2 + 1);

    // A window nothing falls into reads nothing at all.
    let params = HistoryParams {
        since: Some(created[11].last_modified() + chrono::Duration::seconds(1)),
        ..history_page_params(10, 0)
    };
    let gets_before = mock.get_count();
    let page = backend.history_system(&tenant, &params).await.unwrap();
    assert!(page.items.is_empty());
    assert_eq!(page.page_info.total, Some(0));
    assert_eq!(mock.get_count() - gets_before, 0);
}

/// Excluding deletes needs the delete flag, which is only in the index body:
/// every event in the window has that small body read, but version snapshots
/// are fetched for the page alone (#1356).
#[tokio::test]
async fn system_history_without_deletes_reads_snapshots_only_for_the_page() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");
    create_spaced_patients(&backend, &tenant, 6).await;
    for id in ["p0", "p1"] {
        backend.delete(&tenant, "Patient", id).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
    }

    let params = HistoryParams {
        include_deleted: false,
        ..history_page_params(2, 0)
    };
    let gets_before = mock.get_count();
    let page = backend.history_system(&tenant, &params).await.unwrap();
    let gets = mock.get_count() - gets_before;

    // The two deletes are the newest events and are dropped; total counts the
    // six creates.
    assert_eq!(history_ids(&page), ["p5", "p4"]);
    assert_eq!(page.page_info.total, Some(6));
    assert!(page.page_info.has_next);
    // Eight index bodies (one per event) and two snapshots (the page).
    assert_eq!(gets, 8 + 2);

    // With deletes included the key decides everything: two GETs per entry on
    // the page, nothing else.
    let gets_before = mock.get_count();
    let page = backend
        .history_system(&tenant, &history_page_params(2, 0))
        .await
        .unwrap();
    assert_eq!(history_ids(&page), ["p1", "p0"]);
    assert_eq!(page.page_info.total, Some(8));
    assert_eq!(mock.get_count() - gets_before, 2 * 2);
}

/// An event whose key does not start with a millisecond timestamp still takes
/// part in the feed: it is ordered by the timestamp in its body, and the rest of
/// the feed is still paged from the keys.
#[tokio::test]
async fn system_history_orders_an_unparseable_event_key_by_its_body() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");
    let created = create_spaced_patients(&backend, &tenant, 4).await;

    // Rewrite p1's two system/type index events under a key without the
    // millisecond prefix.
    let location = backend.resource_location(&tenant).await.unwrap();
    let system_prefix = location.keyspace.history_system_prefix().unwrap();
    let p1_key = mock
        .keys("test-bucket")
        .into_iter()
        .find(|k| k.starts_with(&system_prefix) && k.contains("_Patient_p1_"))
        .unwrap();
    let body = mock.object_body("test-bucket", &p1_key).unwrap();
    mock.delete_object("test-bucket", &p1_key).await.unwrap();
    mock.put_object(
        "test-bucket",
        &format!("{system_prefix}legacy-p1.json"),
        body,
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let gets_before = mock.get_count();
    let page = backend
        .history_system(&tenant, &history_page_params(10, 0))
        .await
        .unwrap();
    assert_eq!(history_ids(&page), ["p3", "p2", "p1", "p0"]);
    assert_eq!(page.items[2].timestamp, created[1].last_modified());
    assert_eq!(page.page_info.total, Some(4));
    // p1's body was read once up front and not again for the page.
    assert_eq!(mock.get_count() - gets_before, 1 + 2 * 3 + 1);

    // Off the page it costs only the body read that orders it.
    let gets_before = mock.get_count();
    let page = backend
        .history_system(&tenant, &history_page_params(2, 0))
        .await
        .unwrap();
    assert_eq!(history_ids(&page), ["p3", "p2"]);
    assert_eq!(mock.get_count() - gets_before, 1 + 2 * 2);
}

// The three `bundle_transaction_*` tests were removed here.
//
// They covered `S3Backend::process_transaction`'s happy path, its
// compensation-log rollback, and its rollback-failure reporting. That whole
// path is now unreachable: S3 answers `false` to
// `supports_atomic_transactions` and the method refuses before doing any work,
// because the rollback could never run on the failure mode that mattered — an
// HTTP timeout drops the request future, so cancellation skips every error
// branch (#489).
//
// Replaced by `transaction_bundle_is_refused_without_writing_anything` below,
// which asserts the refusal *and* that nothing was written. Batch is not
// re-asserted here: #501 removed `BundleProvider::process_batch` as
// unreachable, so batch has no S3-level entry point to test. It is covered
// over HTTP in `helios-rest` (`batch_conformance.rs`, `batch_if_match.rs`) and
// end-to-end by the `s3-elasticsearch` Inferno leg.

// `bulk_export_start_manifest_and_delete` was removed: S3 no longer
// implements `BulkExportStorage` (job state lives in SQLite or PostgreSQL).
// The remaining bulk-export surface on the S3 backend is the
// `ExportDataProvider` data-feed, exercised by
// `bulk_export_fetch_batch_cursor` below.

#[tokio::test]
async fn bulk_export_fetch_batch_cursor() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    for i in 0..3 {
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType":"Patient","id":format!("p{}", i)}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    let request = ExportRequest::system();
    let batch1 = backend
        .fetch_export_batch(&tenant, &request, "Patient", None, 2)
        .await
        .unwrap();
    assert_eq!(batch1.lines.len(), 2);
    assert!(!batch1.is_last);

    let batch2 = backend
        .fetch_export_batch(
            &tenant,
            &request,
            "Patient",
            batch1.next_cursor.as_deref(),
            2,
        )
        .await
        .unwrap();
    assert_eq!(batch2.lines.len(), 1);
    assert!(batch2.is_last);
}

/// A full export walks the type once: the key cursor resumes after the last
/// line (no repeats, no losses, deleted resources skipped), each batch reads
/// only the objects it needs instead of the whole type (the sweep used to be
/// O(n²/batch) GETs), and a legacy numeric cursor still pages correctly.
#[tokio::test]
async fn bulk_export_key_cursor_reads_each_object_once() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");

    for i in 0..20 {
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType":"Patient","id":format!("p{i:02}")}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    backend.delete(&tenant, "Patient", "p05").await.unwrap();

    let request = ExportRequest::system();
    let gets_before = mock.get_count();
    let mut cursor: Option<String> = None;
    let mut ids = Vec::new();
    loop {
        let batch = backend
            .fetch_export_batch(&tenant, &request, "Patient", cursor.as_deref(), 4)
            .await
            .unwrap();
        for line in &batch.lines {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            ids.push(v["id"].as_str().unwrap().to_string());
        }
        if batch.is_last {
            break;
        }
        assert!(
            batch.next_cursor.as_deref().unwrap().starts_with("k:"),
            "key cursor, not an offset"
        );
        cursor = batch.next_cursor;
    }
    let gets = mock.get_count() - gets_before;

    let mut expected: Vec<String> = (0..20)
        .filter(|i| *i != 5)
        .map(|i| format!("p{i:02}"))
        .collect();
    expected.sort();
    assert_eq!(ids, expected, "every live resource once, in key order");
    // 19 live + 1 deleted object, plus at most one look-ahead object per
    // batch; the old per-batch full walk cost 20 GETs on each of 5 batches.
    assert!(gets <= 20 + 5, "{gets} GETs for a 20-object type");

    // Legacy offset cursor (an export job started before the upgrade).
    let legacy = backend
        .fetch_export_batch(&tenant, &request, "Patient", Some("4"), 4)
        .await
        .unwrap();
    assert_eq!(legacy.lines.len(), 4);
    assert_eq!(legacy.next_cursor.as_deref(), Some("8"));
}

/// #2140: deciding whether a requested `_type` has anything to export stops at
/// the first live object instead of reading the whole type one GET at a time
/// (35 minutes for 11,704 Patients against real S3). A type is kept on any
/// live resource, window or not, as the SQL and MongoDB backends decide it:
/// the batches apply `_since` / `_until`.
#[tokio::test]
async fn bulk_export_requested_types_probe_stops_at_first_live_object() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");

    for i in 0..50 {
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType":"Patient","id":format!("p{i:02}")}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }
    for i in 0..3 {
        let id = format!("o{i}");
        backend
            .create(
                &tenant,
                "Organization",
                json!({"resourceType":"Organization","id":id}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend.delete(&tenant, "Organization", &id).await.unwrap();
    }

    let types = vec![
        "Patient".to_string(),
        "Organization".to_string(),
        "Location".to_string(),
    ];
    let gets_before = mock.get_count();
    let found = backend
        .list_export_types(&tenant, &ExportRequest::system().with_types(types.clone()))
        .await
        .unwrap();
    assert_eq!(found, vec!["Patient".to_string()]);
    // One GET finds a live Patient; the three deleted Organizations are each
    // read once to rule the type out; Location has nothing to read.
    let gets = mock.get_count() - gets_before;
    assert!(
        gets <= 1 + 3,
        "{gets} GETs to probe 50 Patients and 3 Organizations"
    );

    // Out of the window still counts as present: the batches filter it.
    let past = chrono::DateTime::parse_from_rfc3339("2000-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let request = ExportRequest::system()
        .with_types(vec!["Patient".to_string()])
        .with_until(past);
    assert_eq!(
        backend.list_export_types(&tenant, &request).await.unwrap(),
        vec!["Patient".to_string()]
    );
    let batch = backend
        .fetch_export_batch(&tenant, &request, "Patient", None, 100)
        .await
        .unwrap();
    assert!(batch.lines.is_empty() && batch.is_last);
    assert_eq!(
        backend
            .count_export_resources(&tenant, &request, "Patient")
            .await
            .unwrap(),
        0
    );

    // A live object behind a run of deleted ones is still found.
    backend.delete(&tenant, "Patient", "p00").await.unwrap();
    backend.delete(&tenant, "Patient", "p01").await.unwrap();
    let found = backend
        .list_export_types(&tenant, &ExportRequest::system().with_types(types))
        .await
        .unwrap();
    assert_eq!(found, vec!["Patient".to_string()]);
    assert_eq!(
        backend
            .count_export_resources(&tenant, &ExportRequest::system(), "Patient")
            .await
            .unwrap(),
        48
    );
}

/// #1273: every exported NDJSON line carries the server's `meta.versionId`
/// and `meta.lastUpdated` (the same `meta` a read returns) while keeping
/// client-supplied `meta` members, on both the type-level and the
/// patient-compartment export paths.
#[tokio::test]
async fn bulk_export_lines_carry_server_meta() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");
    // Compartment membership is decided from the CompartmentDefinition (#1122),
    // and a bare `S3Backend` carries no spec parameters, so the Observation
    // compartment would be empty without loading them first.
    {
        let loader = crate::search::SearchParameterLoader::new(FhirVersion::default());
        let data_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let mut registry = backend.tenant_registries().base().write();
        for param in loader.load_embedded().unwrap() {
            let _ = registry.register(param);
        }
        for param in loader.load_from_spec_file(&data_dir).unwrap() {
            let _ = registry.register(param);
        }
    }
    let tag = json!({"system": "http://example.org/tags", "code": "keep-me"});

    let created = backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType": "Patient", "id": "p1", "meta": {"tag": [tag.clone()]}}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let updated = backend
        .update(
            &tenant,
            &created,
            json!({
                "resourceType": "Patient",
                "id": "p1",
                "meta": {"tag": [tag.clone()]},
                "active": true
            }),
        )
        .await
        .unwrap();
    assert_eq!(updated.version_id(), "2");
    let observation = backend
        .create(
            &tenant,
            "Observation",
            json!({
                "resourceType": "Observation",
                "id": "o1",
                "status": "final",
                "code": {"text": "x"},
                "subject": {"reference": "Patient/p1"}
            }),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let assert_meta = |line: &str, version: &str, stored: &crate::types::StoredResource| {
        let value: Value = serde_json::from_str(line).expect("NDJSON line is JSON");
        let meta = &value["meta"];
        assert_eq!(meta["versionId"], version, "line: {line}");
        let last_updated = meta["lastUpdated"].as_str().expect("meta.lastUpdated");
        assert_eq!(
            last_updated,
            stored
                .last_modified()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "line: {line}"
        );
        assert!(last_updated.ends_with('Z'), "UTC with Z: {last_updated}");
        assert_eq!(meta, &stored.content_with_meta()["meta"], "line: {line}");
    };
    let only_line = |lines: &[String]| {
        assert_eq!(lines.len(), 1, "lines: {lines:?}");
        lines[0].clone()
    };

    let request = ExportRequest::system();
    let patient_line = only_line(
        &backend
            .fetch_export_batch(&tenant, &request, "Patient", None, 10)
            .await
            .unwrap()
            .lines,
    );
    assert_meta(&patient_line, "2", &updated);
    let patient_json: Value = serde_json::from_str(&patient_line).unwrap();
    assert_eq!(patient_json["meta"]["tag"], json!([tag.clone()]));
    let obs_line = only_line(
        &backend
            .fetch_export_batch(&tenant, &request, "Observation", None, 10)
            .await
            .unwrap()
            .lines,
    );
    assert_meta(&obs_line, "1", &observation);

    let request = ExportRequest::patient();
    let patients = vec!["p1".to_string()];
    let patient_line = only_line(
        &backend
            .fetch_patient_compartment_batch(&tenant, &request, "Patient", &patients, None, 10)
            .await
            .unwrap()
            .lines,
    );
    assert_meta(&patient_line, "2", &updated);
    let patient_json: Value = serde_json::from_str(&patient_line).unwrap();
    assert_eq!(patient_json["meta"]["tag"], json!([tag]));
    let obs_line = only_line(
        &backend
            .fetch_patient_compartment_batch(&tenant, &request, "Observation", &patients, None, 10)
            .await
            .unwrap()
            .lines,
    );
    assert_meta(&obs_line, "1", &observation);
}

/// #1558: the REST kick-off marks a submission complete right after
/// registering its manifest when the client said submissionStatus=completed;
/// the manifest must still ingest, and only new manifests are refused.
#[tokio::test]
async fn bulk_submit_completed_at_kickoff_still_ingests_its_manifest() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");
    let submission_id = SubmissionId::new("http://example.org|smoke", "smoke-1");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();
    backend
        .complete_submission(&tenant, &submission_id)
        .await
        .unwrap();

    let results = backend
        .process_entries(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            vec![
                NdjsonEntry::new(1, "Patient", json!({"resourceType":"Patient","id":"c1"})),
                NdjsonEntry::new(2, "Patient", json!({"resourceType":"Patient","id":"c2"})),
            ],
            &BulkProcessingOptions::new(),
        )
        .await
        .expect("a completed submission still ingests the manifests it registered");
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|r| r.is_success()));

    let refused = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await;
    assert!(
        matches!(
            refused,
            Err(StorageError::BulkSubmit(
                BulkSubmitError::InvalidState { .. }
            ))
        ),
        "no new manifest after completion: {refused:?}"
    );
}

mod empty_elements_contract {
    use crate as persistence;
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/bulk_submit/empty_elements_contract.rs"
    ));
}

/// See `empty_elements_contract` (#2554). S3 has no `skip_unchanged`.
#[tokio::test]
async fn bulk_submit_merge_applies_the_mode_before_dropping_empty_elements() {
    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    empty_elements_contract::merge_import_applies_the_mode_before_dropping_empty_elements(
        &backend,
        &tenant("tenant-empty-merge"),
    )
    .await;
}

/// See `empty_elements_contract` (#2554).
#[tokio::test]
async fn bulk_submit_replace_drops_empty_elements() {
    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    empty_elements_contract::replace_import_drops_empty_elements(
        &backend,
        &tenant("tenant-empty-replace"),
    )
    .await;
}

#[tokio::test]
async fn bulk_submit_lifecycle_and_processing() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-a", "sub-1");
    let summary = backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    assert_eq!(summary.status, SubmissionStatus::InProgress);

    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    let entries = vec![
        NdjsonEntry::new(1, "Patient", json!({"resourceType":"Patient","id":"bs1"})),
        NdjsonEntry::new(2, "Patient", json!({"resourceType":"Patient","id":"bs2"})),
    ];

    let results = backend
        .process_entries(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            entries,
            &BulkProcessingOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|r| r.is_success()));

    let counts = backend
        .get_entry_counts(&tenant, &submission_id, &manifest.manifest_id)
        .await
        .unwrap();
    assert_eq!(counts.total, 2);
    assert_eq!(counts.success, 2);

    backend
        .complete_submission(&tenant, &submission_id)
        .await
        .unwrap();
    let completed = backend
        .get_submission(&tenant, &submission_id)
        .await
        .unwrap()
        .expect("the completed submission still exists");
    assert_eq!(completed.status, SubmissionStatus::Complete);
}

/// With no per-entry error cap, entries ingest with bounded concurrency to
/// overlap their PUT latencies (#945). However the writes interleave, every
/// entry must be written and the receipts must stay in input (line) order.
#[tokio::test]
async fn bulk_submit_concurrent_ingest_preserves_order_and_writes_all() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-a", "sub-conc");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    let entries: Vec<NdjsonEntry> = (1..=20)
        .map(|i| {
            NdjsonEntry::new(
                i,
                "Patient",
                json!({"resourceType": "Patient", "id": format!("p{i}")}),
            )
        })
        .collect();

    let results = backend
        .process_entries(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            entries,
            // Default options: max_errors == 0, so the concurrent path runs.
            &BulkProcessingOptions::new(),
        )
        .await
        .unwrap();

    assert_eq!(results.len(), 20);
    assert!(results.iter().all(|r| r.is_success()), "{results:?}");
    // Receipts stay in input order despite the concurrent writes.
    let lines: Vec<u64> = results.iter().map(|r| r.line_number).collect();
    assert_eq!(lines, (1..=20).collect::<Vec<u64>>());

    let counts = backend
        .get_entry_counts(&tenant, &submission_id, &manifest.manifest_id)
        .await
        .unwrap();
    assert_eq!((counts.total, counts.success), (20, 20));

    // Every resource is actually stored.
    for i in 1..=20 {
        let read = backend
            .read(&tenant, "Patient", &format!("p{i}"))
            .await
            .unwrap();
        assert!(read.is_some(), "Patient/p{i} should be stored");
    }
}

/// The raw NDJSON archive is one object per batch holding every line (#1429),
/// not one PUT per entry — the coalescing that drops a PUT per resource.
#[tokio::test]
async fn bulk_submit_raw_archive_is_one_object_per_batch() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-a", "sub-raw");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    let entries: Vec<NdjsonEntry> = (1..=3)
        .map(|i| {
            NdjsonEntry::new(
                i,
                "Patient",
                json!({"resourceType": "Patient", "id": format!("r{i}")}),
            )
        })
        .collect();
    backend
        .process_entries(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            entries,
            &BulkProcessingOptions::new(),
        )
        .await
        .unwrap();

    let raw_puts = mock
        .recorded_puts()
        .into_iter()
        .filter(|put| put.key.contains("/raw/"))
        .count();
    assert_eq!(
        raw_puts, 1,
        "the three-entry batch must archive its raw NDJSON in one object, not three"
    );

    // The resources themselves are still all stored.
    for i in 1..=3 {
        assert!(
            backend
                .read(&tenant, "Patient", &format!("r{i}"))
                .await
                .unwrap()
                .is_some(),
            "Patient/r{i} should be stored"
        );
    }
}

/// A batch records its rollback changes in one coalesced object, not one PUT
/// per resource, and `list_changes` still reads every change back (#1429).
#[tokio::test]
async fn bulk_submit_change_log_is_one_object_per_batch() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-a", "sub-changes");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    let entries: Vec<NdjsonEntry> = (1..=3)
        .map(|i| {
            NdjsonEntry::new(
                i,
                "Patient",
                json!({"resourceType": "Patient", "id": format!("c{i}")}),
            )
        })
        .collect();
    backend
        .process_entries(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            entries,
            &BulkProcessingOptions::new(),
        )
        .await
        .unwrap();

    let change_puts = mock
        .recorded_puts()
        .into_iter()
        .filter(|put| put.key.contains("/changes/"))
        .count();
    assert_eq!(
        change_puts, 1,
        "the three-entry batch must record its changes in one object, not three"
    );

    let changes = backend
        .list_changes(&tenant, &submission_id, 10, 0)
        .await
        .unwrap();
    assert_eq!(
        changes.len(),
        3,
        "all three changes must be readable back from the coalesced object"
    );
}

/// #1429: an ingest batch writes its receipts as one object under `results/`,
/// not one per line, and the receipt page, counts, and status manifest read the
/// same set back.
#[tokio::test]
async fn bulk_submit_receipts_are_one_object_per_batch() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-a", "sub-receipts");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    // Three good lines and one whose resourceType does not match its entry —
    // a validation-error receipt — so the batch carries both outcomes.
    let mut entries: Vec<NdjsonEntry> = (1..=3)
        .map(|i| {
            NdjsonEntry::new(
                i,
                "Patient",
                json!({"resourceType": "Patient", "id": format!("r{i}")}),
            )
        })
        .collect();
    entries.push(NdjsonEntry::new(
        4,
        "Patient",
        json!({"resourceType": "Observation", "id": "wrong-type"}),
    ));
    let results = backend
        .process_entries(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            entries,
            &BulkProcessingOptions::new().with_file_url("http://files/Patient.ndjson"),
        )
        .await
        .unwrap();
    assert_eq!(results.len(), 4);

    let receipt_puts: Vec<_> = mock
        .recorded_puts()
        .into_iter()
        .filter(|put| put.key.contains("/results/"))
        .collect();
    assert_eq!(
        receipt_puts.len(),
        1,
        "the four-entry batch must write its receipts in one object, not four"
    );
    assert!(
        receipt_puts[0]
            .key
            .ends_with("/batch-00000000000000000001.json"),
        "keyed by the batch's first line: {}",
        receipt_puts[0].key
    );

    let counts = backend
        .get_entry_counts(&tenant, &submission_id, &manifest.manifest_id)
        .await
        .unwrap();
    assert_eq!(
        (counts.total, counts.success, counts.validation_error),
        (4, 3, 1)
    );

    let page = backend
        .get_entry_results_page(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            None,
            10,
            None,
        )
        .await
        .unwrap();
    let mut lines: Vec<u64> = page.entries.iter().map(|e| e.result.line_number).collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        vec![1, 2, 3, 4],
        "every receipt of the batch reads back"
    );
    let errors = backend
        .get_entry_results_page(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            Some(BulkEntryOutcome::ValidationError),
            10,
            None,
        )
        .await
        .unwrap();
    assert_eq!(errors.entries.len(), 1);
    assert_eq!(errors.entries[0].result.line_number, 4);

    backend
        .complete_submission(&tenant, &submission_id)
        .await
        .unwrap();
    let summary = backend
        .get_submission(&tenant, &submission_id)
        .await
        .unwrap()
        .expect("submission");
    assert_eq!(summary.status, SubmissionStatus::Complete);
    assert_eq!(
        (
            summary.total_entries,
            summary.success_count,
            summary.error_count
        ),
        (4, 3, 1)
    );
}

/// The `results/` readers accept both shapes: a coalesced batch array (#1429)
/// and a legacy per-line receipt object.
#[tokio::test]
async fn bulk_submit_receipts_read_batch_and_legacy_objects() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-a", "sub-receipts-mixed");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    let entries: Vec<NdjsonEntry> = (1..=2)
        .map(|i| {
            NdjsonEntry::new(
                i,
                "Patient",
                json!({"resourceType": "Patient", "id": format!("b{i}")}),
            )
        })
        .collect();
    backend
        .process_entries(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            entries,
            &BulkProcessingOptions::new(),
        )
        .await
        .unwrap();

    // A legacy per-line receipt, as the ingest wrote them before #1429.
    let location = backend.tenant_location(&tenant).unwrap();
    let legacy_key = location.keyspace.submit_result_line_key(
        &submission_id.submitter,
        &submission_id.submission_id,
        &manifest.manifest_id,
        None,
        7,
    );
    let legacy = BulkEntryResult::success(7, "Patient", "legacy-7", true);
    backend
        .put_json_object(
            &location.bucket,
            &legacy_key,
            &serde_json::to_vec(&legacy).unwrap(),
            None,
            None,
        )
        .await
        .unwrap();

    let page = backend
        .get_entry_results_page(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            None,
            10,
            None,
        )
        .await
        .unwrap();
    let mut ids: Vec<String> = page
        .entries
        .iter()
        .filter_map(|e| e.result.resource_id.clone())
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["b1", "b2", "legacy-7"]);
    assert!(
        page.entries.iter().all(|e| e.stored_identity.is_none()),
        "neither a legacy receipt nor one ingested without a file names its input (#2184)"
    );
    let counts = backend
        .get_entry_counts(&tenant, &submission_id, &manifest.manifest_id)
        .await
        .unwrap();
    assert_eq!(counts.success, 3);
}

/// `mark_entries_unindexed` on a coalesced receipt object flips only the
/// receipts that match, rewrites the object once, and leaves it readable.
#[tokio::test]
async fn bulk_submit_unindexed_marking_rewrites_the_receipt_batch_in_place() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-a", "sub-receipts-mark");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    let entries: Vec<NdjsonEntry> = (1..=4)
        .map(|i| {
            NdjsonEntry::new(
                i,
                "Patient",
                json!({"resourceType": "Patient", "id": format!("u{i}")}),
            )
        })
        .collect();
    backend
        .process_entries(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            entries,
            &BulkProcessingOptions::new().with_file_url("https://provider/Patient.ndjson?sig=x"),
        )
        .await
        .unwrap();
    let puts_before = mock.recorded_puts().len();

    let outcome = json!({"resourceType": "OperationOutcome", "issue": [{"severity": "error", "code": "exception", "diagnostics": "index write failed"}]});
    let affected = backend
        .mark_entries_unindexed(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            &[
                UnindexedEntry {
                    resource_type: "Patient".to_string(),
                    resource_id: "u2".to_string(),
                    operation_outcome: outcome.clone(),
                },
                UnindexedEntry {
                    resource_type: "Patient".to_string(),
                    resource_id: "u4".to_string(),
                    operation_outcome: outcome.clone(),
                },
                UnindexedEntry {
                    resource_type: "Observation".to_string(),
                    resource_id: "u1".to_string(),
                    operation_outcome: outcome,
                },
            ],
        )
        .await
        .unwrap();
    assert_eq!(affected, 2, "two receipts match; u1 is a different type");
    let puts_after = mock.recorded_puts();
    let receipt_rewrites: Vec<_> = puts_after[puts_before..]
        .iter()
        .filter(|put| put.key.contains("/results/"))
        .collect();
    assert_eq!(
        receipt_rewrites.len(),
        1,
        "the batch object is rewritten once, not once per receipt"
    );

    let page = backend
        .get_entry_results_page(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            None,
            10,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        page.entries.len(),
        4,
        "the rewritten batch still holds all four"
    );
    for e in &page.entries {
        let id = e.result.resource_id.as_deref().unwrap();
        let flipped = e.result.outcome == BulkEntryOutcome::ProcessingError;
        assert_eq!(flipped, matches!(id, "u2" | "u4"), "{id}");
        assert_eq!(e.result.operation_outcome.is_some(), flipped, "{id}");
        assert_eq!(
            e.stored_identity,
            Some(crate::core::EntryResultCursor {
                file_url: "https://provider/Patient.ndjson?sig=x".to_string(),
                line_number: e.result.line_number,
            }),
            "the rewrite keeps each receipt's input file (#2184): {id}"
        );
    }
    let counts = backend
        .get_entry_counts(&tenant, &submission_id, &manifest.manifest_id)
        .await
        .unwrap();
    assert_eq!((counts.success, counts.processing_error), (2, 2));
}

/// With a per-entry error cap the batch runs serially and, past the cap, the
/// remaining entries are skipped; the skips ride the same receipt object and
/// the counts close.
#[tokio::test]
async fn bulk_submit_receipt_batch_carries_the_max_errors_skips() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-a", "sub-receipts-skips");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    // Line 1 good, line 2 a validation error (hits the cap of 1), lines 3-4
    // skipped.
    let entries = vec![
        NdjsonEntry::new(1, "Patient", json!({"resourceType": "Patient", "id": "s1"})),
        NdjsonEntry::new(
            2,
            "Patient",
            json!({"resourceType": "Observation", "id": "bad"}),
        ),
        NdjsonEntry::new(3, "Patient", json!({"resourceType": "Patient", "id": "s3"})),
        NdjsonEntry::new(4, "Patient", json!({"resourceType": "Patient", "id": "s4"})),
    ];
    let results = backend
        .process_entries(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            entries,
            &BulkProcessingOptions::new()
                .with_max_errors(1)
                .with_continue_on_error(true),
        )
        .await
        .unwrap();
    let outcomes: Vec<BulkEntryOutcome> = results.iter().map(|r| r.outcome).collect();
    assert_eq!(
        outcomes,
        vec![
            BulkEntryOutcome::Success,
            BulkEntryOutcome::ValidationError,
            BulkEntryOutcome::Skipped,
            BulkEntryOutcome::Skipped
        ]
    );
    assert_eq!(
        mock.recorded_puts()
            .iter()
            .filter(|put| put.key.contains("/results/"))
            .count(),
        1
    );
    let counts = backend
        .get_entry_counts(&tenant, &submission_id, &manifest.manifest_id)
        .await
        .unwrap();
    assert_eq!(
        (
            counts.total,
            counts.success,
            counts.validation_error,
            counts.skipped
        ),
        (4, 1, 1, 2)
    );
    let skipped = backend
        .get_entry_results_page(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            Some(BulkEntryOutcome::Skipped),
            10,
            None,
        )
        .await
        .unwrap();
    let mut lines: Vec<u64> = skipped
        .entries
        .iter()
        .map(|e| e.result.line_number)
        .collect();
    lines.sort_unstable();
    assert_eq!(lines, vec![3, 4]);
}

/// Two files of one manifest both start at line 1; their receipt batches are
/// discriminated by `file_url` (#457) so neither overwrites the other.
#[tokio::test]
async fn bulk_submit_receipt_batches_are_kept_apart_per_file() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-a", "sub-receipts-files");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    for (file, id) in [
        ("http://files/a.ndjson", "fa"),
        ("http://files/b.ndjson", "fb"),
    ] {
        backend
            .process_entries(
                &tenant,
                &submission_id,
                &manifest.manifest_id,
                vec![NdjsonEntry::new(
                    1,
                    "Patient",
                    json!({"resourceType": "Patient", "id": id}),
                )],
                &BulkProcessingOptions::new().with_file_url(file),
            )
            .await
            .unwrap();
    }
    let keys: HashSet<String> = mock
        .recorded_puts()
        .into_iter()
        .filter(|put| put.key.contains("/results/"))
        .map(|put| put.key)
        .collect();
    assert_eq!(
        keys.len(),
        2,
        "one distinct batch object per file: {keys:?}"
    );
    let counts = backend
        .get_entry_counts(&tenant, &submission_id, &manifest.manifest_id)
        .await
        .unwrap();
    assert_eq!(counts.success, 2, "both files' line-1 receipts survive");
}

/// `load_changes` reads both shapes under the `changes/` prefix: the coalesced
/// batch array (#1429) and a legacy single-change object — such as one the
/// rollback trait's `record_change` still writes for composite backends.
#[tokio::test]
async fn bulk_submit_change_log_reads_batch_and_legacy_objects() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-a", "sub-mixed");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    // A batch writes the coalesced array form.
    let entries: Vec<NdjsonEntry> = (1..=2)
        .map(|i| {
            NdjsonEntry::new(
                i,
                "Patient",
                json!({"resourceType": "Patient", "id": format!("m{i}")}),
            )
        })
        .collect();
    backend
        .process_entries(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            entries,
            &BulkProcessingOptions::new(),
        )
        .await
        .unwrap();

    // A single change written through the trait method takes the legacy shape.
    let legacy = SubmissionChange::create(&manifest.manifest_id, "Observation", "legacy-1", "1");
    backend
        .record_change(&tenant, &submission_id, &legacy)
        .await
        .unwrap();

    let changes = backend
        .list_changes(&tenant, &submission_id, 10, 0)
        .await
        .unwrap();
    assert_eq!(
        changes.len(),
        3,
        "both the two-change batch object and the one legacy object must be read"
    );
    assert!(
        changes.iter().any(|c| c.resource_id == "legacy-1"),
        "the legacy single-change object must be read back"
    );
    assert!(
        changes.iter().any(|c| c.resource_id == "m1"),
        "the coalesced batch changes must be read back"
    );
}

/// A batch with two entries for the same resource id is order-dependent
/// (last write wins), so it ingests serially even with concurrency enabled —
/// the concurrent path would race them to a non-deterministic result (#945).
#[tokio::test]
async fn bulk_submit_same_id_entries_stay_ordered() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-a", "sub-dup");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    // Same id, different content: the second entry must be the one that lands.
    let entries = vec![
        NdjsonEntry::new(
            1,
            "Patient",
            json!({"resourceType": "Patient", "id": "dup", "gender": "male"}),
        ),
        NdjsonEntry::new(
            2,
            "Patient",
            json!({"resourceType": "Patient", "id": "dup", "gender": "female"}),
        ),
    ];

    let results = backend
        .process_entries(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            entries,
            &BulkProcessingOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(results.len(), 2);

    let stored = backend
        .read(&tenant, "Patient", "dup")
        .await
        .unwrap()
        .expect("the resource is stored");
    assert_eq!(
        stored.content()["gender"],
        "female",
        "the last write in the batch must win"
    );
}

/// The receipt step walks a manifest's result objects once (#1715).
///
/// Each page used to list and read every result object of the manifest, sort
/// all of its receipts and slice 1,000 of them — 9.65 M receipts took ~210 h.
/// With more than one listing page of objects (1,040 two-entry batches across
/// two files), every receipt comes back exactly once, in line order within its
/// file, and a 1,000-entry page reads only the ~500 objects that hold it.
#[tokio::test]
async fn bulk_submit_receipt_pages_walk_the_result_objects_once() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");
    let submission_id = SubmissionId::new("client-a", "sub-single-pass");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    const FILES: [&str; 2] = ["http://provider/a.ndjson", "http://provider/b.ndjson"];
    const BATCHES_PER_FILE: u64 = 520;
    for (f, file) in FILES.iter().enumerate() {
        for batch in 0..BATCHES_PER_FILE {
            let first = batch * 2 + 1;
            let entries = (first..first + 2)
                .map(|line| {
                    NdjsonEntry::new(
                        line,
                        "Patient",
                        json!({"resourceType": "Patient", "id": format!("f{f}-{line:05}")}),
                    )
                })
                .collect();
            backend
                .process_entries(
                    &tenant,
                    &submission_id,
                    &manifest.manifest_id,
                    entries,
                    &BulkProcessingOptions::new().with_file_url(*file),
                )
                .await
                .unwrap();
        }
    }
    let total = (FILES.len() as u64 * BATCHES_PER_FILE * 2) as usize;

    let mut seen: Vec<String> = Vec::new();
    let mut next = None;
    let mut pages = 0;
    loop {
        let gets_before = mock.get_count();
        let page = backend
            .get_entry_results_page(
                &tenant,
                &submission_id,
                &manifest.manifest_id,
                None,
                1000,
                next.as_ref(),
            )
            .await
            .unwrap();
        let gets = mock.get_count() - gets_before;
        assert!(
            gets <= 501,
            "page {pages} read {gets} objects for {} receipts",
            page.entries.len()
        );
        seen.extend(
            page.entries
                .into_iter()
                .filter_map(|entry| entry.result.resource_id),
        );
        pages += 1;
        next = page.next;
        if next.is_none() {
            break;
        }
        assert!(pages < 10, "the traversal must terminate");
    }
    assert_eq!(seen.len(), total, "every receipt exactly once");
    let mut unique = seen.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), total, "no receipt twice");
    for f in 0..FILES.len() {
        let prefix = format!("f{f}-");
        let in_file: Vec<&String> = seen.iter().filter(|id| id.starts_with(&prefix)).collect();
        assert!(
            in_file.windows(2).all(|w| w[0] < w[1]),
            "file {f} comes back in line order"
        );
    }

    // A filter that matches nothing still walks to the end and terminates.
    let none = backend
        .get_entry_results_page(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            Some(BulkEntryOutcome::ValidationError),
            1000,
            None,
        )
        .await
        .unwrap();
    assert!(none.entries.is_empty());
    assert!(none.next.is_none());

    let counts = backend
        .get_entry_counts(&tenant, &submission_id, &manifest.manifest_id)
        .await
        .unwrap();
    assert_eq!(counts.success as usize, total);
}

/// Two output files of one manifest, both starting at line 1, must each keep
/// their own entry result and raw archive (issue #457).
///
/// The S3 shape of that bug is quieter than the SQL backends': a `PutObject`
/// has no primary key to violate, so the second file's line 1 landed on the
/// first file's key and silently replaced it — no error, just an entry result
/// and an audit payload gone, and counts reporting one file's worth of lines
/// instead of the sum.
#[tokio::test]
async fn bulk_submit_entry_results_are_keyed_by_their_output_file() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-a", "sub-multifile");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    for (file, family) in [
        ("http://provider/Patient.ndjson", "FromPatients"),
        ("http://provider/Practitioner.ndjson", "FromPractitioners"),
    ] {
        let entries = vec![NdjsonEntry::new(
            1,
            "Patient",
            json!({"resourceType": "Patient", "name": [{"family": family}]}),
        )];
        let results = backend
            .process_entries(
                &tenant,
                &submission_id,
                &manifest.manifest_id,
                entries,
                &BulkProcessingOptions::new().with_file_url(file),
            )
            .await
            .unwrap_or_else(|e| panic!("file {file} must ingest: {e}"));
        assert!(results.iter().all(|r| r.is_success()), "{file}");
    }

    let counts = backend
        .get_entry_counts(&tenant, &submission_id, &manifest.manifest_id)
        .await
        .unwrap();
    assert_eq!(counts.success, 2, "one stored entry result per file");

    let stored = backend
        .get_entry_results_page(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            None,
            10,
            None,
        )
        .await
        .unwrap();
    assert_eq!(stored.entries.len(), 2, "both files' line 1 must survive");
    let mut expected: Vec<_> = stored
        .entries
        .iter()
        .map(|entry| entry.result.resource_id.clone())
        .collect();
    expected.sort();
    let mut next = None;
    let mut actual = Vec::new();
    let mut identities = Vec::new();
    for page_index in 0..3 {
        let page = backend
            .get_entry_results_page(
                &tenant,
                &submission_id,
                &manifest.manifest_id,
                None,
                1,
                next.as_ref(),
            )
            .await
            .unwrap();
        identities.extend(
            page.entries
                .iter()
                .map(|entry| entry.stored_identity.clone()),
        );
        actual.extend(
            page.entries
                .into_iter()
                .map(|entry| entry.result.resource_id),
        );
        next = page.next;
        if page_index < 2 {
            assert!(
                matches!(next, Some(crate::core::EntryResultContinuation::Listing(_))),
                "{next:?}"
            );
        } else {
            assert!(
                next.is_none(),
                "exact multiple terminates with an empty final page"
            );
        }
    }
    actual.sort();
    assert_eq!(actual, expected);
    identities.sort_by_key(|identity| identity.as_ref().map(|i| i.file_url.clone()));
    assert_eq!(
        identities,
        [
            "http://provider/Patient.ndjson",
            "http://provider/Practitioner.ndjson"
        ]
        .map(|file_url| Some(crate::core::EntryResultCursor {
            file_url: file_url.to_string(),
            line_number: 1,
        }))
        .to_vec(),
        "each receipt names the file it came from (#2184)"
    );
    assert!(
        backend
            .get_entry_results_page(
                &tenant,
                &submission_id,
                &manifest.manifest_id,
                None,
                0,
                None
            )
            .await
            .is_err()
    );
    assert!(
        backend
            .get_entry_results_page(
                &tenant,
                &submission_id,
                &manifest.manifest_id,
                None,
                1,
                Some(&crate::core::EntryResultContinuation::Offset(1))
            )
            .await
            .is_err(),
        "the offset traversal is gone (#1715)"
    );
    assert!(
        backend
            .get_entry_results_page(
                &tenant,
                &submission_id,
                &manifest.manifest_id,
                None,
                1,
                Some(&crate::core::EntryResultContinuation::Keyset(
                    crate::core::EntryResultCursor {
                        file_url: String::new(),
                        line_number: 0,
                    }
                ))
            )
            .await
            .is_err()
    );
    let primary = Arc::new(backend);
    let config = crate::composite::config::CompositeConfig::builder()
        .primary("s3", crate::core::BackendKind::S3)
        .build()
        .unwrap();
    let storage = Arc::new(
        crate::composite::storage::CompositeStorage::new(
            config,
            std::collections::HashMap::from([(
                "s3".to_string(),
                primary.clone() as crate::composite::storage::DynStorage,
            )]),
        )
        .unwrap(),
    );
    let jobs = crate::composite::bulk_submit::CompositeSubmitJobs::new(primary, storage);
    let delegated = jobs
        .get_entry_results_page(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            None,
            1,
            None,
        )
        .await
        .unwrap();
    assert!(delegated.entries[0].stored_identity.is_some());
    assert!(matches!(
        delegated.next,
        Some(crate::core::EntryResultContinuation::Listing(_))
    ));

    // The raw NDJSON archive is discriminated too, so the auditable copy of the
    // first file's payload is not replaced by the second's. Coalesced to one
    // batch object per file (#1429), keyed by the batch's first line.
    let raw_keys: Vec<String> = mock
        .recorded_puts()
        .into_iter()
        .map(|put| put.key)
        .filter(|key| key.contains("/raw/") && key.ends_with("batch-1.ndjson"))
        .collect();
    assert_eq!(raw_keys.len(), 2, "one raw archive put per file");
    assert_ne!(
        raw_keys[0], raw_keys[1],
        "raw archives must not share a key"
    );
}

#[tokio::test]
async fn bulk_submit_duplicate_abort_and_rollback() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-a", "sub-dup");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();

    let duplicate = backend
        .create_submission(&tenant, &submission_id, None)
        .await;
    assert!(matches!(
        duplicate,
        Err(StorageError::BulkSubmit(
            BulkSubmitError::DuplicateSubmission { .. }
        ))
    ));

    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    let entries = vec![NdjsonEntry::new(
        1,
        "Patient",
        json!({"resourceType":"Patient","id":"rollback-submit"}),
    )];
    backend
        .process_entries(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            entries,
            &BulkProcessingOptions::new(),
        )
        .await
        .unwrap();

    let changes = backend
        .list_changes(&tenant, &submission_id, 10, 0)
        .await
        .unwrap();
    assert_eq!(changes.len(), 1);
    let rolled_back = backend
        .rollback_change(&tenant, &submission_id, &changes[0])
        .await
        .unwrap();
    assert!(rolled_back);

    // Keep one manifest pending so abort reports a cancellation count.
    backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    let cancelled = backend
        .abort_submission(&tenant, &submission_id, "test abort")
        .await
        .unwrap();
    assert_eq!(cancelled, 1);
}

#[tokio::test]
async fn bulk_submit_stream_and_parallel_manifests_max_errors() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-stream", "sub-stream");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();

    let m1 = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();
    let m2 = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    let ndjson = "{\"resourceType\":\"Patient\",\"id\":\"stream-1\"}\n";
    let reader = Box::new(BufReader::new(Cursor::new(ndjson.as_bytes().to_vec())));
    let stream_result = backend
        .process_ndjson_stream(
            &tenant,
            &submission_id,
            &m1.manifest_id,
            "Patient",
            reader,
            &BulkProcessingOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(stream_result.counts.success, 1);

    let strict = BulkProcessingOptions::new()
        .with_max_errors(1)
        .with_continue_on_error(false);

    let b1 = backend.clone();
    let b2 = backend.clone();
    let t1 = tenant.clone();
    let t2 = tenant.clone();
    let sub1 = submission_id.clone();
    let sub2 = submission_id.clone();
    let m1_id = m1.manifest_id.clone();
    let m2_id = m2.manifest_id.clone();

    let f1 = tokio::spawn(async move {
        b1.process_entries(
            &t1,
            &sub1,
            &m1_id,
            vec![
                NdjsonEntry::new(
                    1,
                    "Patient",
                    json!({"resourceType":"Observation","id":"x1"}),
                ),
                NdjsonEntry::new(2, "Patient", json!({"resourceType":"Patient","id":"x1"})),
                NdjsonEntry::new(3, "Patient", json!({"resourceType":"Patient","id":"x2"})),
            ],
            &strict,
        )
        .await
    });

    let f2 = tokio::spawn(async move {
        b2.process_entries(
            &t2,
            &sub2,
            &m2_id,
            vec![NdjsonEntry::new(
                1,
                "Patient",
                json!({"resourceType":"Patient","id":"parallel-ok"}),
            )],
            &BulkProcessingOptions::new(),
        )
        .await
    });

    let r1 = f1.await.unwrap();
    let r2 = f2.await.unwrap();

    assert!(matches!(
        r1,
        Err(StorageError::BulkSubmit(
            BulkSubmitError::MaxErrorsExceeded { .. }
        ))
    ));
    assert!(r2.is_ok());
}

/// Wraps a reader so that `token` is tripped the first time the ingest actually
/// reads from the stream.
///
/// That makes "cancelled mid-manifest" deterministic: the pre-loop check still
/// sees an un-cancelled token, the first batch is read and committed, and the
/// between-batches check then sees the cancellation — no sleeps, no races.
struct CancelOnFirstRead<R> {
    inner: R,
    token: CancelToken,
    tripped: bool,
}

impl<R: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for CancelOnFirstRead<R> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if !this.tripped {
            this.tripped = true;
            this.token.cancel();
        }
        std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

/// #968: the S3 ingest loop honours the cancel token, both before it starts and
/// between committed batches.
#[tokio::test]
async fn bulk_submit_stream_honours_cancellation() {
    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-cancel", "sub-cancel");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    let early = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();
    let midway = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();

    let lines: Vec<u8> = (1..=6)
        .map(|i| format!("{{\"resourceType\":\"Patient\",\"id\":\"s3-cancel-{i}\"}}\n"))
        .collect::<String>()
        .into_bytes();

    // Already cancelled when the ingest starts: nothing is read or written.
    let tripped = CancelToken::new();
    tripped.cancel();
    let result = backend
        .process_ndjson_stream(
            &tenant,
            &submission_id,
            &early.manifest_id,
            "Patient",
            Box::new(BufReader::new(Cursor::new(lines.clone()))),
            &BulkProcessingOptions::new()
                .with_batch_size(2)
                .with_cancel(tripped),
        )
        .await
        .unwrap();
    assert!(result.aborted);
    assert_eq!(result.abort_reason.as_deref(), Some(CANCELLED_ABORT_REASON));
    assert_eq!(result.lines_processed, 0);
    assert_eq!(result.counts.total, 0);

    // Cancelled while streaming: the batch already committed survives, the rest
    // is never read.
    let cancel = CancelToken::new();
    let result = backend
        .process_ndjson_stream(
            &tenant,
            &submission_id,
            &midway.manifest_id,
            "Patient",
            Box::new(BufReader::new(CancelOnFirstRead {
                inner: Cursor::new(lines),
                token: cancel.clone(),
                tripped: false,
            })),
            &BulkProcessingOptions::new()
                .with_batch_size(2)
                .with_cancel(cancel),
        )
        .await
        .unwrap();
    assert!(result.aborted);
    assert_eq!(result.abort_reason.as_deref(), Some(CANCELLED_ABORT_REASON));
    assert_eq!(result.counts.success, 2, "the committed batch is kept");
    assert_eq!(result.lines_processed, 2, "the rest was never read");
    assert!(
        backend
            .read(&tenant, "Patient", "s3-cancel-2")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        backend
            .read(&tenant, "Patient", "s3-cancel-3")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn tenancy_prefix_and_bucket_modes() {
    let prefix_mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let prefix_backend = make_prefix_backend(prefix_mock);

    let ta = tenant("tenant-a");
    let tb = tenant("tenant-b");

    prefix_backend
        .create(
            &ta,
            "Patient",
            json!({"resourceType":"Patient","id":"same","a":1}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    prefix_backend
        .create(
            &tb,
            "Patient",
            json!({"resourceType":"Patient","id":"same","b":2}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let ra = prefix_backend
        .read(&ta, "Patient", "same")
        .await
        .unwrap()
        .unwrap();
    let rb = prefix_backend
        .read(&tb, "Patient", "same")
        .await
        .unwrap()
        .unwrap();

    assert_eq!(ra.content()["a"], 1);
    assert_eq!(rb.content()["b"], 2);

    let bucket_mock = Arc::new(MockS3Client::with_buckets(&[
        "bucket-a",
        "bucket-b",
        "system-bucket",
    ]));
    let bucket_backend = make_bucket_backend(bucket_mock.clone());

    bucket_backend
        .create(
            &ta,
            "Patient",
            json!({"resourceType":"Patient","id":"same"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    bucket_backend
        .create(
            &tb,
            "Patient",
            json!({"resourceType":"Patient","id":"same"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    assert!(bucket_mock.bucket_object_count("bucket-a") > 0);
    assert!(bucket_mock.bucket_object_count("bucket-b") > 0);

    let missing_tenant = tenant("tenant-c");
    let missing = bucket_backend
        .create(
            &missing_tenant,
            "Patient",
            json!({"resourceType":"Patient","id":"x"}),
            FhirVersion::default(),
        )
        .await;

    assert!(matches!(
        missing,
        Err(StorageError::Tenant(TenantError::UnmappedTenant { .. }))
    ));
}

/// The map is the provisioning in bucket-per-tenant mode. Registering a tenant
/// the map does not know would leave a registry record for a tenant whose
/// every request fails `UnmappedTenant`; the mint point refuses it with the
/// same error, and the registry stays in step with the map (#1598).
#[tokio::test]
async fn bucket_mode_register_tenant_refuses_an_unmapped_tenant() {
    let mock = Arc::new(MockS3Client::with_buckets(&[
        "bucket-a",
        "bucket-b",
        "system-bucket",
    ]));
    let backend = make_bucket_backend(mock.clone());

    let refused = backend.register_tenant("tenant-c", Some("Unmapped")).await;
    assert!(
        matches!(
            refused,
            Err(StorageError::Tenant(TenantError::UnmappedTenant { .. }))
        ),
        "unexpected: {refused:?}"
    );
    assert!(backend.get_tenant("tenant-c").await.unwrap().is_none());
    assert_eq!(
        mock.bucket_object_count("system-bucket"),
        0,
        "a refused registration must write nothing"
    );

    // A mapped tenant still registers, into the system bucket.
    let record = backend.register_tenant("tenant-a", None).await.unwrap();
    assert_eq!(record.id, "tenant-a");
    assert_eq!(backend.get_tenant("tenant-a").await.unwrap(), Some(record));
}

/// A tenant the map does not name is refused before the "no registry" answer:
/// without a system bucket the registry is unsupported, but an unmapped tenant
/// is unmapped either way, and the more specific error wins.
#[tokio::test]
async fn bucket_mode_unmapped_tenant_is_refused_even_without_a_registry() {
    let mock = Arc::new(MockS3Client::with_buckets(&["bucket-a"]));
    let mut tenant_bucket_map = HashMap::new();
    tenant_bucket_map.insert("tenant-a".to_string(), "bucket-a".to_string());
    let config = S3BackendConfig {
        tenancy_mode: S3TenancyMode::BucketPerTenant {
            tenant_bucket_map,
            default_system_bucket: None,
        },
        validate_buckets_on_startup: false,
        ..Default::default()
    };
    let backend = S3Backend::with_client(config, mock).expect("backend");

    assert!(matches!(
        backend.register_tenant("tenant-c", None).await,
        Err(StorageError::Tenant(TenantError::UnmappedTenant { .. }))
    ));
    assert!(matches!(
        backend.register_tenant("tenant-a", None).await,
        Err(StorageError::Backend(
            BackendError::UnsupportedCapability { .. }
        ))
    ));
}

/// `mapped_tenants` is what the binary provisions at startup: the map's keys,
/// sorted so the registration order (and its log lines) is stable across boots.
#[test]
fn mapped_tenants_lists_the_bucket_map_sorted_and_is_empty_in_prefix_mode() {
    let bucket_backend = make_bucket_backend(Arc::new(MockS3Client::with_buckets(&[])));
    assert_eq!(
        bucket_backend.mapped_tenants(),
        vec!["tenant-a", "tenant-b"]
    );

    let prefix_backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&[])));
    assert!(prefix_backend.mapped_tenants().is_empty());
}

#[tokio::test]
async fn tenant_registry_crud_prefix_mode() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);

    assert!(backend.supports_tenant_registry());

    let a = backend
        .register_tenant("tenant-a", Some("Tenant A"))
        .await
        .unwrap();
    assert_eq!(a.id, "tenant-a");
    assert_eq!(a.display_name.as_deref(), Some("Tenant A"));
    assert!(DateTime::parse_from_rfc3339(&a.created_at).is_ok());

    let b = backend.register_tenant("tenant-b", None).await.unwrap();
    assert_eq!(b.id, "tenant-b");
    assert!(b.display_name.is_none());

    let fetched = backend.get_tenant("tenant-a").await.unwrap().unwrap();
    assert_eq!(fetched, a);

    let listed = backend.list_tenants().await.unwrap();
    assert_eq!(listed, vec![a, b.clone()]);

    assert!(backend.deregister_tenant("tenant-a").await.unwrap());
    assert!(!backend.deregister_tenant("tenant-a").await.unwrap());
    assert!(backend.get_tenant("tenant-a").await.unwrap().is_none());
    assert_eq!(backend.list_tenants().await.unwrap(), vec![b]);
}

#[tokio::test]
async fn tenant_registry_register_duplicate_fails() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);

    backend.register_tenant("tenant-a", None).await.unwrap();

    let duplicate = backend.register_tenant("tenant-a", Some("Again")).await;
    assert!(matches!(
        duplicate,
        Err(StorageError::Backend(BackendError::QueryError { .. }))
    ));
}

/// #1228: standalone S3 has no search, which left the SQL Views, SQL Queries
/// and SQL Export pages empty and every canonical unresolvable. It lists the
/// SQL-on-FHIR definition types by scan — and nothing else: a filter, or a
/// clinical type, still answers `UnsupportedCapability`.
#[tokio::test]
async fn definition_types_list_by_scan_and_everything_else_stays_unsupported() {
    use crate::core::search::SearchProvider;
    use crate::types::{SearchParamType, SearchParameter, SearchPrefix, SearchQuery, SearchValue};

    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    let t = tenant("tenant-a");
    for (id, url) in [
        ("vd-1", "http://example.org/vd-1"),
        ("vd-2", "http://example.org/vd-2"),
    ] {
        backend
            .create(
                &t,
                "ViewDefinition",
                json!({"resourceType": "ViewDefinition", "id": id, "url": url, "resource": "Patient"}),
                FhirVersion::default(),
            )
            .await
            .expect("create ViewDefinition");
    }
    backend
        .create(
            &t,
            "Patient",
            json!({"resourceType": "Patient", "id": "p1"}),
            FhirVersion::default(),
        )
        .await
        .expect("create Patient");

    // The plain listing of a definition type is served, with a total.
    let listed = backend
        .search(&t, &SearchQuery::new("ViewDefinition"))
        .await
        .expect("definition listing");
    assert_eq!(listed.total, Some(2));
    let mut ids: Vec<&str> = listed.resources.items.iter().map(|r| r.id()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["vd-1", "vd-2"]);

    // `_count` bounds the page without changing the total.
    let mut first = SearchQuery::new("ViewDefinition");
    first.count = Some(1);
    let page = backend.search(&t, &first).await.expect("bounded listing");
    assert_eq!(page.resources.items.len(), 1);
    assert_eq!(page.total, Some(2));
    assert!(!page.resources.page_info.has_previous);
    assert!(
        page.resources.page_info.has_next,
        "a short page points at the next (#1821)"
    );

    // `_offset` walks past the first page; the two pages cover both ids once.
    let mut second = SearchQuery::new("ViewDefinition");
    second.count = Some(1);
    second.offset = Some(1);
    let rest = backend.search(&t, &second).await.expect("offset listing");
    assert_eq!(rest.resources.items.len(), 1);
    assert!(rest.resources.page_info.has_previous);
    assert!(
        !rest.resources.page_info.has_next,
        "the last page has no next"
    );
    assert_ne!(rest.resources.items[0].id(), page.resources.items[0].id());

    // Past the end: an empty page that still reports the total.
    let mut beyond = SearchQuery::new("ViewDefinition");
    beyond.offset = Some(5);
    let empty = backend
        .search(&t, &beyond)
        .await
        .expect("listing beyond the end");
    assert!(empty.resources.items.is_empty());
    assert_eq!(empty.total, Some(2));

    // Another tenant sees none of it.
    let other = backend
        .search(&tenant("tenant-b"), &SearchQuery::new("ViewDefinition"))
        .await
        .expect("listing");
    assert_eq!(other.total, Some(0));

    // A filter is a search, and S3 still has none — for the same type too.
    let mut filtered = SearchQuery::new("ViewDefinition");
    filtered.parameters.push(SearchParameter {
        name: "url".to_string(),
        param_type: SearchParamType::Uri,
        modifier: None,
        values: vec![SearchValue::new(
            SearchPrefix::Eq,
            "http://example.org/vd-1",
        )],
        chain: Vec::new(),
        components: Vec::new(),
    });
    for query in [filtered, SearchQuery::new("Patient")] {
        assert!(
            matches!(
                backend.search(&t, &query).await,
                Err(StorageError::Backend(
                    BackendError::UnsupportedCapability { .. }
                ))
            ),
            "{} must stay unsupported on standalone S3",
            query.resource_type
        );
    }
}

/// #1821: the conformance types the Search Parameters and Compartments pages
/// list are served by scan too, so those pages work on standalone S3.
#[tokio::test]
async fn conformance_types_list_by_scan() {
    use crate::core::search::SearchProvider;
    use crate::types::SearchQuery;

    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    let t = tenant("tenant-a");
    backend
        .create(
            &t,
            "SearchParameter",
            json!({"resourceType": "SearchParameter", "id": "sp-1", "url": "http://example.org/sp-1",
                "code": "local", "base": ["Patient"], "type": "token", "expression": "Patient.id", "status": "active"}),
            FhirVersion::default(),
        )
        .await
        .expect("create SearchParameter");
    backend
        .create(
            &t,
            "CompartmentDefinition",
            json!({"resourceType": "CompartmentDefinition", "id": "cd-1", "url": "http://example.org/cd-1",
                "code": "Patient", "search": true, "status": "active"}),
            FhirVersion::default(),
        )
        .await
        .expect("create CompartmentDefinition");

    for (resource_type, id) in [
        ("SearchParameter", "sp-1"),
        ("CompartmentDefinition", "cd-1"),
    ] {
        let listed = backend
            .search(&t, &SearchQuery::new(resource_type))
            .await
            .unwrap_or_else(|e| panic!("{resource_type} listing: {e}"));
        assert_eq!(listed.total, Some(1), "{resource_type}");
        assert_eq!(listed.resources.items[0].id(), id);
    }
}

/// #1228: the hook the REST layer uses to resolve canonicals without search.
#[tokio::test]
async fn resource_scan_hook_returns_the_tenants_live_resources() {
    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    let t = tenant("tenant-a");
    backend
        .create(
            &t,
            "Library",
            json!({"resourceType": "Library", "id": "lib-1", "url": "http://example.org/Library/lib-1"}),
            FhirVersion::default(),
        )
        .await
        .expect("create Library");
    backend
        .create(
            &t,
            "Library",
            json!({"resourceType": "Library", "id": "gone", "url": "http://example.org/Library/gone"}),
            FhirVersion::default(),
        )
        .await
        .expect("create Library");
    backend.delete(&t, "Library", "gone").await.expect("delete");

    let scan = backend
        .resource_scan()
        .expect("standalone S3 resolves canonicals by scan");
    let libraries: Vec<Value> = scan
        .scan_resources(&t, "Library")
        .await
        .expect("scan")
        .map(|r| r.expect("scanned resource"))
        .collect()
        .await;
    let urls: Vec<&str> = libraries
        .iter()
        .filter_map(|r| r.get("url").and_then(|u| u.as_str()))
        .collect();
    assert_eq!(urls, ["http://example.org/Library/lib-1"]);

    let other_tenant: Vec<Value> = scan
        .scan_resources(&tenant("tenant-b"), "Library")
        .await
        .expect("scan")
        .map(|r| r.expect("scanned resource"))
        .collect()
        .await;
    assert!(other_tenant.is_empty());
}

/// Repeated scans of a type do not read its delete tombstones again: the
/// second scan GETs only the live resource, and a recreated id is read anew.
#[tokio::test]
async fn repeated_scans_skip_known_tombstones() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let t = tenant("tenant-a");
    for id in ["live", "gone-1", "gone-2"] {
        backend
            .create(
                &t,
                "Library",
                json!({"resourceType": "Library", "id": id}),
                FhirVersion::default(),
            )
            .await
            .expect("create Library");
    }
    backend
        .delete(&t, "Library", "gone-1")
        .await
        .expect("delete");
    backend
        .delete(&t, "Library", "gone-2")
        .await
        .expect("delete");

    let scan = backend.resource_scan().expect("scan hook");
    let ids = |scan: &Arc<dyn crate::sof::in_process::ResourceScan>| {
        let scan = scan.clone();
        let t = t.clone();
        async move {
            let mut ids: Vec<String> = scan
                .scan_resources(&t, "Library")
                .await
                .expect("scan")
                .map(|r| {
                    r.expect("scanned resource")["id"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
                .collect()
                .await;
            ids.sort();
            ids
        }
    };

    // First scan reads all three objects and learns the two tombstones.
    let before = mock.get_count();
    assert_eq!(ids(&scan).await, ["live"]);
    assert_eq!(mock.get_count() - before, 3);

    // Second scan reads only the live one.
    let before = mock.get_count();
    assert_eq!(ids(&scan).await, ["live"]);
    assert_eq!(mock.get_count() - before, 1);

    // Writing a deleted id again rewrites its pointer, so it is read and returned.
    backend
        .create_or_update(
            &t,
            "Library",
            "gone-1",
            json!({"resourceType": "Library", "id": "gone-1"}),
            FhirVersion::default(),
        )
        .await
        .expect("recreate");
    assert_eq!(ids(&scan).await, ["gone-1", "live"]);
}

/// #1823: the in-process SQL-on-FHIR scan lists the type one page at a time
/// as it is read. The first resource arrives after a single LIST, so a
/// consumer that stops early (a cancelled export) stops the listing too, and
/// reading to the end still yields every resource across the pages.
#[tokio::test]
async fn the_resource_scan_lists_one_page_at_a_time() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let t = tenant("tenant-a");
    const RESOURCES: usize = 1_203;
    for i in 0..RESOURCES {
        backend
            .create(
                &t,
                "Observation",
                json!({"resourceType": "Observation", "id": format!("o{i:05}"), "status": "final"}),
                FhirVersion::default(),
            )
            .await
            .expect("create Observation");
    }
    let scan = backend
        .resource_scan()
        .expect("standalone S3 scans for the in-process runner");

    let lists_before = mock.list_count();
    let mut first = scan.scan_resources(&t, "Observation").await.expect("scan");
    first
        .next()
        .await
        .expect("a first resource")
        .expect("scanned resource");
    assert_eq!(
        mock.list_count() - lists_before,
        1,
        "the first resource needs one LIST page, not the whole type"
    );
    drop(first);

    let lists_before = mock.list_count();
    let all: Vec<Value> = scan
        .scan_resources(&t, "Observation")
        .await
        .expect("scan")
        .map(|r| r.expect("scanned resource"))
        .collect()
        .await;
    assert_eq!(all.len(), RESOURCES, "every resource, across the pages");
    assert!(
        mock.list_count() - lists_before > 1,
        "the type spans several LIST pages"
    );
}

/// Creates Patients `p1` and `p2` and returns the backend, the mock, the tenant
/// and the S3 key of `p1`'s `current.json`, for the object-read failure tests.
async fn two_patients_for_scan() -> (S3Backend, Arc<MockS3Client>, TenantContext, String) {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let t = tenant("tenant-a");
    for id in ["p1", "p2"] {
        backend
            .create(
                &t,
                "Patient",
                json!({"resourceType": "Patient", "id": id}),
                FhirVersion::default(),
            )
            .await
            .expect("create Patient");
    }
    let p1_key = mock
        .keys("test-bucket")
        .into_iter()
        .find(|key| key.ends_with("/Patient/p1/current.json"))
        .expect("p1's current.json key");
    (backend, mock, t, p1_key)
}

/// #2048: an object whose read is unavailable (the S3 client has already retried
/// a failed body read) ends the scan with an `Unavailable` error, so the REST
/// layer answers 503 rather than 500.
#[tokio::test]
async fn a_scan_whose_object_read_is_unavailable_fails_as_unavailable() {
    use crate::core::sof_runner::SofError;

    let (backend, mock, t, p1_key) = two_patients_for_scan().await;
    mock.fail_gets_at(
        &p1_key,
        S3ClientError::Unavailable(
            "failed to read object body after 3 attempts: streaming error".to_string(),
        ),
    );

    let results: Vec<Result<Value, SofError>> = backend
        .resource_scan()
        .expect("standalone S3 exposes a scan")
        .scan_resources(&t, "Patient")
        .await
        .expect("scan")
        .collect()
        .await;

    let error = results
        .into_iter()
        .find_map(Result::err)
        .expect("the unreadable object fails the scan");
    match error {
        SofError::Unavailable(message) => {
            assert!(
                message.contains(crate::error::OBJECT_STORE_UNAVAILABLE_TEXT),
                "the client detail stays in the log: {message}"
            );
            assert!(!message.contains("streaming error"), "message: {message}");
        }
        other => panic!("expected SofError::Unavailable, got {other:?}"),
    }
}

/// #2048: an object read that fails for any other reason is still a server fault
/// (500), not a retryable 503.
#[tokio::test]
async fn a_scan_whose_object_read_fails_internally_stays_a_storage_error() {
    use crate::core::sof_runner::SofError;

    let (backend, mock, t, p1_key) = two_patients_for_scan().await;
    mock.fail_gets_at(&p1_key, S3ClientError::Internal("boom".to_string()));

    let results: Vec<Result<Value, SofError>> = backend
        .resource_scan()
        .expect("standalone S3 exposes a scan")
        .scan_resources(&t, "Patient")
        .await
        .expect("scan")
        .collect()
        .await;

    let error = results
        .into_iter()
        .find_map(Result::err)
        .expect("the failing object fails the scan");
    assert!(
        matches!(error, SofError::Storage(_)),
        "expected SofError::Storage, got {error:?}"
    );
}

/// #2048: the by-id read reports an unavailable object as unavailable too.
#[tokio::test]
async fn read_resources_reports_an_unavailable_object_as_unavailable() {
    use crate::core::sof_runner::SofError;

    let (backend, mock, t, p1_key) = two_patients_for_scan().await;
    mock.fail_gets_at(
        &p1_key,
        S3ClientError::Unavailable("failed to read object body".to_string()),
    );

    let error = backend
        .resource_scan()
        .expect("standalone S3 exposes a scan")
        .read_resources(&t, "Patient", &["p1".to_string()])
        .await
        .expect_err("the unreadable object fails the read");
    assert!(
        matches!(error, SofError::Unavailable(_)),
        "expected SofError::Unavailable, got {error:?}"
    );
}

/// #1453: the by-id half of the scan hook. The in-process SoF runner uses it
/// to build a compartment filter without draining the Patient/Group
/// collections, so it must fetch exactly the ids asked for, skip deleted and
/// absent ones, and stay tenant-scoped.
#[tokio::test]
async fn resource_scan_reads_named_resources_by_id() {
    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    let t = tenant("tenant-a");
    for id in ["p1", "p2", "gone"] {
        backend
            .create(
                &t,
                "Patient",
                json!({"resourceType": "Patient", "id": id}),
                FhirVersion::default(),
            )
            .await
            .expect("create Patient");
    }
    backend.delete(&t, "Patient", "gone").await.expect("delete");

    let scan = backend
        .resource_scan()
        .expect("standalone S3 exposes a scan");
    let ids = ["p1", "gone", "absent"].map(str::to_string);

    let found = scan
        .read_resources(&t, "Patient", &ids)
        .await
        .expect("read by id");
    let mut found_ids: Vec<&str> = found
        .iter()
        .filter_map(|r| r.get("id").and_then(|v| v.as_str()))
        .collect();
    found_ids.sort();
    assert_eq!(
        found_ids,
        ["p1"],
        "only the live, named resource is returned"
    );

    let other_tenant = scan
        .read_resources(&tenant("tenant-b"), "Patient", &ids)
        .await
        .expect("read by id");
    assert!(other_tenant.is_empty(), "reads must not cross tenants");
}

/// Seeds `per_version` Patients and one ViewDefinition under each of R4 and
/// R5 (#2254). Patient ids and ViewDefinition ids carry the version.
#[cfg(feature = "R5")]
async fn seed_two_versions(backend: &S3Backend, t: &TenantContext, per_version: usize) {
    for (version, tag) in [(FhirVersion::R4, "r4"), (FhirVersion::R5, "r5")] {
        for i in 0..per_version {
            backend
                .create(
                    t,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("{tag}-p{i}")}),
                    version,
                )
                .await
                .expect("create Patient");
        }
        for i in 0..per_version {
            backend
                .create(
                    t,
                    "ViewDefinition",
                    json!({
                        "resourceType": "ViewDefinition",
                        "id": format!("{tag}-vd{i}"),
                        "url": format!("http://example.org/{tag}-vd{i}"),
                        "resource": "Patient",
                        "status": "active",
                        "select": [{ "column": [{ "path": "id", "name": "id" }] }],
                    }),
                    version,
                )
                .await
                .expect("create ViewDefinition");
        }
    }
}

/// #2254: the scan-served definition listing honours a version filter before
/// paging, so the total and every page describe that version only; without
/// one, both versions are listed.
#[cfg(feature = "R5")]
#[tokio::test]
async fn definition_listing_filters_by_stored_fhir_version() {
    use crate::core::search::SearchProvider;
    use crate::types::SearchQuery;

    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    let t = tenant("tenant-a");
    seed_two_versions(&backend, &t, 3).await;

    let blind = backend
        .search(&t, &SearchQuery::new("ViewDefinition"))
        .await
        .expect("blind listing");
    assert_eq!(blind.total, Some(6), "no version named: every version");

    for (version, tag) in [(FhirVersion::R4, "r4"), (FhirVersion::R5, "r5")] {
        let query = SearchQuery::new("ViewDefinition").with_fhir_version(version);
        let all = backend.search(&t, &query).await.expect("filtered listing");
        assert_eq!(all.total, Some(3), "{tag}: total counts one version");
        assert!(
            all.resources
                .items
                .iter()
                .all(|r| r.fhir_version() == version && r.id().starts_with(tag)),
            "{tag}: only that version's definitions"
        );

        // Pages of two: the first has a next page, the second is the last,
        // and together they hold the version's three definitions once.
        let mut ids = Vec::new();
        for (offset, has_next) in [(0u32, true), (2, false)] {
            let mut page_query = query.clone();
            page_query.count = Some(2);
            page_query.offset = Some(offset);
            let page = backend.search(&t, &page_query).await.expect("page");
            assert_eq!(page.total, Some(3), "{tag}: page total");
            assert_eq!(
                page.resources.page_info.has_next, has_next,
                "{tag}: has_next at offset {offset}"
            );
            ids.extend(page.resources.items.iter().map(|r| r.id().to_string()));
        }
        ids.sort();
        let expected: Vec<String> = (0..3).map(|i| format!("{tag}-vd{i}")).collect();
        assert_eq!(ids, expected, "{tag}: pages");
    }
}

/// #2254: the scan hook's version-aware methods drop resources stored under
/// another version; `None` is the version-blind scan.
#[cfg(feature = "R5")]
#[tokio::test]
async fn resource_scan_filters_by_stored_fhir_version() {
    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    let t = tenant("tenant-a");
    seed_two_versions(&backend, &t, 2).await;
    let scan = backend.resource_scan().expect("scan hook");

    let scanned = |version: Option<FhirVersion>| {
        let scan = scan.clone();
        let t = t.clone();
        async move {
            let mut ids: Vec<String> = scan
                .scan_resources_of_version(&t, "Patient", version)
                .await
                .expect("scan")
                .map(|r| r.expect("scanned")["id"].as_str().unwrap().to_string())
                .collect()
                .await;
            ids.sort();
            ids
        }
    };
    assert_eq!(scanned(None).await, ["r4-p0", "r4-p1", "r5-p0", "r5-p1"]);
    assert_eq!(scanned(Some(FhirVersion::R4)).await, ["r4-p0", "r4-p1"]);
    assert_eq!(scanned(Some(FhirVersion::R5)).await, ["r5-p0", "r5-p1"]);

    let ids = ["r4-p0", "r5-p0"].map(str::to_string);
    for (version, expected) in [
        (None, vec!["r4-p0", "r5-p0"]),
        (Some(FhirVersion::R4), vec!["r4-p0"]),
        (Some(FhirVersion::R5), vec!["r5-p0"]),
    ] {
        let mut found: Vec<String> = scan
            .read_resources_of_version(&t, "Patient", &ids, version)
            .await
            .expect("read by id")
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_string())
            .collect();
        found.sort();
        assert_eq!(found, expected, "{version:?}");
    }
}

/// #2254: the S3 in-process `$sql-run` runner reads only the rows of the
/// named version, and a `patient` filter naming a Patient stored under
/// another version finds no such Patient.
#[cfg(feature = "R5")]
#[tokio::test]
async fn sof_runner_reads_only_the_named_fhir_version() {
    use crate::core::sof_runner::ViewFilters;

    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    let t = tenant("tenant-a");
    seed_two_versions(&backend, &t, 2).await;
    let runner = backend.sof_runner().expect("S3 has an in-process runner");
    let view = json!({
        "resourceType": "ViewDefinition",
        "resource": "Patient",
        "status": "active",
        "select": [{ "column": [{ "path": "id", "name": "id" }] }],
    });

    let run = |filters: ViewFilters| {
        let runner = runner.clone();
        let t = t.clone();
        let view = view.clone();
        async move {
            let mut ids: Vec<String> = runner
                .run_view(&t, view, filters)
                .await
                .expect("run_view")
                .map(|row| row.expect("row")["id"].as_str().unwrap().to_string())
                .collect()
                .await;
            ids.sort();
            ids
        }
    };

    assert_eq!(
        run(ViewFilters::default()).await,
        ["r4-p0", "r4-p1", "r5-p0", "r5-p1"],
        "no version named: every version"
    );
    for (version, expected) in [
        (FhirVersion::R4, ["r4-p0", "r4-p1"]),
        (FhirVersion::R5, ["r5-p0", "r5-p1"]),
    ] {
        let filters = ViewFilters {
            fhir_version: Some(version),
            ..Default::default()
        };
        assert_eq!(run(filters).await, expected, "{version:?}");
    }

    // The compartment's Patient is read under the run's version too.
    let filters = ViewFilters {
        fhir_version: Some(FhirVersion::R5),
        patient: vec!["Patient/r5-p1".to_string()],
        ..Default::default()
    };
    assert_eq!(run(filters).await, ["r5-p1"]);
}

#[tokio::test]
async fn tenant_registry_unsupported_without_system_bucket() {
    let mock = Arc::new(MockS3Client::with_buckets(&["bucket-a"]));
    let mut tenant_bucket_map = HashMap::new();
    tenant_bucket_map.insert("tenant-a".to_string(), "bucket-a".to_string());

    let config = S3BackendConfig {
        tenancy_mode: S3TenancyMode::BucketPerTenant {
            tenant_bucket_map,
            default_system_bucket: None,
        },
        validate_buckets_on_startup: false,
        ..Default::default()
    };
    let backend = S3Backend::with_client(config, mock).expect("backend");

    assert!(!backend.supports_tenant_registry());
    assert!(matches!(
        backend.register_tenant("tenant-a", None).await,
        Err(StorageError::Backend(
            BackendError::UnsupportedCapability { .. }
        ))
    ));
    assert!(backend.list_tenants().await.unwrap().is_empty());
    assert!(backend.get_tenant("tenant-a").await.unwrap().is_none());
}

#[tokio::test]
async fn tenant_registry_bucket_mode_uses_system_bucket() {
    let mock = Arc::new(MockS3Client::with_buckets(&[
        "bucket-a",
        "bucket-b",
        "system-bucket",
    ]));
    let backend = make_bucket_backend(mock.clone());

    assert!(backend.supports_tenant_registry());

    let record = backend
        .register_tenant("tenant-a", Some("Tenant A"))
        .await
        .unwrap();
    assert_eq!(backend.get_tenant("tenant-a").await.unwrap(), Some(record));
    assert!(mock.bucket_object_count("system-bucket") > 0);
}

#[tokio::test]
async fn purge_tenant_data_sweeps_bulk_submission_objects() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    for name in ["tenant-a", "tenant-b"] {
        let t = tenant(name);
        let id = SubmissionId::new("client", "sub-purge");
        backend.create_submission(&t, &id, None).await.unwrap();
        let manifest = backend.add_manifest(&t, &id, None, None).await.unwrap();
        let entries = vec![NdjsonEntry::new(
            1,
            "Patient",
            json!({"resourceType": "Patient", "id": "p1"}),
        )];
        backend
            .process_entries(
                &t,
                &id,
                &manifest.manifest_id,
                entries,
                &BulkProcessingOptions::new(),
            )
            .await
            .unwrap();
    }
    let under = |prefix: &str| {
        mock.keys("test-bucket")
            .into_iter()
            .filter(|k| k.starts_with(prefix))
            .count()
    };
    assert!(under("tenant-a/bulk/") > 0, "seeding wrote no bulk objects");
    let b_before = under("tenant-b/bulk/");
    assert!(b_before > 0);

    backend.purge_tenant_data("tenant-a").await.unwrap();

    assert_eq!(
        under("tenant-a/bulk/"),
        0,
        "bulk objects survived the purge"
    );
    assert_eq!(under("tenant-b/bulk/"), b_before, "other tenant touched");
}

#[tokio::test]
async fn purge_tenant_data_sweeps_resources_and_history() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let ta = tenant("tenant-a");
    let tb = tenant("tenant-b");

    backend
        .create(
            &ta,
            "Patient",
            json!({"resourceType":"Patient","id":"p1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .create(
            &ta,
            "Observation",
            json!({"resourceType":"Observation","id":"o1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .create(
            &tb,
            "Patient",
            json!({"resourceType":"Patient","id":"p2"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let removed = backend.purge_tenant_data("tenant-a").await.unwrap();
    assert_eq!(removed, 2);

    assert!(backend.read(&ta, "Patient", "p1").await.unwrap().is_none());
    assert!(
        backend
            .read(&ta, "Observation", "o1")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        backend
            .vread(&ta, "Patient", "p1", "1")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(backend.count(&ta, None).await.unwrap(), 0);

    assert!(backend.read(&tb, "Patient", "p2").await.unwrap().is_some());
    assert_eq!(backend.count(&tb, None).await.unwrap(), 1);
}

// ============================================================================
// Tenant prefix fidelity (issue #447)
// ============================================================================
//
// `S3Keyspace::with_tenant_prefix` used `trim_matches('/')`, so `acme`, `/acme`,
// `acme/` and `//acme` all resolved to the data prefix `acme` while the registry
// (injective since #271) held them as four separate tenants. A second defect in
// the same derivation let a tenant named `acme/resources` nest its entire
// keyspace inside the prefix tenant `acme` sweeps and lists.
//
// `keyspace.rs` proves the properties over an adversarial corpus of ids. These
// drive the consequences through the real storage API instead, because that is
// what an operator experiences and what the issue reported: a purge that deletes
// a different tenant than the one named, and a read that returns another
// tenant's resources.

/// Issue #447, consequence 1: `DELETE /admin/tenants/%2Facme?purge=true` used to
/// delete tenant `acme`'s resources *and its version history*, while leaving
/// `acme`'s registry record in place — a still-registered, still-listed tenant
/// whose data was gone, reported to the caller as success.
#[tokio::test]
async fn purging_a_slash_padded_tenant_leaves_the_bare_tenant_intact() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let bare = tenant("acme");

    let created = backend
        .create(
            &bare,
            "Patient",
            json!({"resourceType":"Patient","id":"p1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .update(
            &bare,
            &created,
            json!({"resourceType":"Patient","id":"p1","active":true}),
        )
        .await
        .unwrap();

    // Every id that used to collapse onto `acme`.
    for padded in ["/acme", "acme/", "//acme", "/acme/"] {
        let removed = backend.purge_tenant_data(padded).await.unwrap();
        assert_eq!(removed, 0, "purging {padded:?} must not reach any resource");
    }

    assert!(
        backend
            .read(&bare, "Patient", "p1")
            .await
            .unwrap()
            .is_some(),
        "tenant `acme`'s current resource must survive"
    );
    assert!(
        backend
            .vread(&bare, "Patient", "p1", "1")
            .await
            .unwrap()
            .is_some(),
        "tenant `acme`'s version history must survive"
    );
    assert_eq!(backend.count(&bare, None).await.unwrap(), 1);
}

/// Issue #447: slash-padded ids are distinct tenants in the registry, so they
/// must also be distinct in the data keyspace — writes under one must be
/// invisible to the others.
#[tokio::test]
async fn slash_padded_tenants_do_not_share_resources() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);

    let ids = ["acme", "/acme", "acme/", "//acme"];
    for (i, id) in ids.iter().enumerate() {
        backend
            .create(
                &tenant(id),
                "Patient",
                json!({"resourceType":"Patient","id": format!("p{i}")}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    for (i, id) in ids.iter().enumerate() {
        let ctx = tenant(id);
        assert_eq!(
            backend.count(&ctx, None).await.unwrap(),
            1,
            "tenant {id:?} must see only its own resource"
        );
        assert!(
            backend
                .read(&ctx, "Patient", &format!("p{i}"))
                .await
                .unwrap()
                .is_some()
        );
        for (j, _) in ids.iter().enumerate() {
            if i == j {
                continue;
            }
            assert!(
                backend
                    .read(&ctx, "Patient", &format!("p{j}"))
                    .await
                    .unwrap()
                    .is_none(),
                "tenant {id:?} must not see p{j}"
            );
        }
    }
}

/// The second defect in the same derivation: a tenant whose id carries a
/// keyspace namespace as a later segment used to store its objects *inside* the
/// parent id's radius. `acme` sweeps `acme/resources/` on purge and enumerates
/// it on list, which is exactly where `acme/resources` kept everything — a
/// cross-tenant delete and a cross-tenant read.
///
/// Reachable through the admin API today: `RESERVED_TENANT_IDS` is compared
/// against the whole id, so `acme/resources` provisions cleanly.
#[tokio::test]
async fn a_tenant_named_after_a_sweep_root_survives_its_parents_purge() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let parent = tenant("acme");

    for nested_id in ["acme/resources", "acme/history", "acme/bulk"] {
        let nested = tenant(nested_id);
        backend
            .create(
                &nested,
                "Patient",
                json!({"resourceType":"Patient","id":"nested"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        // The parent must not be able to see it...
        assert_eq!(
            backend.count(&parent, None).await.unwrap(),
            0,
            "tenant `acme` must not enumerate {nested_id:?}'s resources"
        );
        assert!(
            backend
                .read(&parent, "Patient", "nested")
                .await
                .unwrap()
                .is_none()
        );

        // ...nor destroy it by purging itself.
        backend.purge_tenant_data("acme").await.unwrap();
        assert!(
            backend
                .read(&nested, "Patient", "nested")
                .await
                .unwrap()
                .is_some(),
            "purging `acme` must not delete {nested_id:?}'s data"
        );

        backend.purge_tenant_data(nested_id).await.unwrap();
    }
}

/// Hierarchical and ordinary ids must keep their exact prefix, so upgrading
/// relocates nothing that was already stored safely. Asserted through the API:
/// a resource written before the fix is still readable after it.
///
/// `__system__` matters most — it holds the shared terminology resources, and
/// silently orphaning those would be far worse than the defect being fixed.
#[tokio::test]
async fn safe_tenant_ids_still_resolve_to_their_original_prefix() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());

    for id in ["default", "acme", "acme/research", "__system__"] {
        let ctx = tenant(id);
        backend
            .create(
                &ctx,
                "Patient",
                json!({"resourceType":"Patient","id":"p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        assert!(backend.read(&ctx, "Patient", "p1").await.unwrap().is_some());
    }

    // The object keys themselves are unchanged — this is what makes the upgrade
    // a no-op for these tenants rather than a silent relocation.
    let keys = mock.keys("test-bucket");
    for expected in [
        "default/resources/Patient/p1/current.json",
        "acme/resources/Patient/p1/current.json",
        "acme/research/resources/Patient/p1/current.json",
        "__system__/resources/Patient/p1/current.json",
    ] {
        assert!(
            keys.iter().any(|k| k == expected),
            "expected unchanged key {expected:?}; got {keys:?}"
        );
    }
}

// ============================================================================
// Backend error handling — a misconfigured bucket is not an empty store
// ============================================================================
//
// Companion to `tests/backend_error_handling.rs`, which covers the *unreachable
// endpoint* case for every backend. This covers the case that needs a
// responsive-but-misconfigured S3, which only the mock client can express: the
// endpoint answers, but the configured bucket does not exist (a typo, a deleted
// bucket, or credentials that cannot see it).
//
// The danger is specific to S3. `read` legitimately returns `Ok(None)` when an
// object is absent, and S3 reports a missing bucket on the very same code path.
// If the two are conflated, every read against a misconfigured bucket answers
// "this resource does not exist" — a store that is merely pointed at the wrong
// place would look exactly like a store that is empty.
//
// The GET / PUT / LIST paths tell the two apart from the error body's
// `NoSuchBucket` code. The HEAD paths cannot — a HEAD response is bodyless — so
// #284's fix has the real client disambiguate for itself: `head_bucket` treats
// its own 404 as `BucketNotFound`, and `head_object` issues a follow-up
// `HeadBucket` on a 404. The tests below therefore assert the existence checks
// fail at the *check* (no write attempted), not merely because a later write
// happens to fail.

/// A `read` against a bucket that does not exist must error, not report the
/// resource as absent.
#[tokio::test]
async fn s3_missing_bucket_read_is_an_error_not_an_empty_store() {
    // The backend is configured for "test-bucket"; the mock has no buckets at all.
    let mock = Arc::new(MockS3Client::default());
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    let result = backend.read(&tenant, "Patient", "some-id").await;

    assert!(
        !matches!(result, Ok(None)),
        "read against a nonexistent bucket returned Ok(None) — a store pointed at \
         the wrong bucket must not be indistinguishable from an empty one"
    );
    assert!(
        matches!(result, Err(StorageError::Backend(_))),
        "expected a backend error from a nonexistent bucket, got {result:?}"
    );
}

/// The same applies to writes and counts: they must not silently succeed or
/// report zero against a bucket that isn't there.
///
/// `create` now fails at its `head_object` existence check, before any write:
/// the check confirms the bucket and gets `BucketNotFound`, so no `PutObject` is
/// ever attempted. The `put_count == 0` assertion is what distinguishes this
/// from the old behaviour, where the check reported `Ok(None)` and the error
/// only surfaced because the following write failed.
#[tokio::test]
async fn s3_missing_bucket_create_and_count_are_errors() {
    let mock = Arc::new(MockS3Client::default());
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");

    let created = backend
        .create(
            &tenant,
            "Patient",
            json!({"resourceType":"Patient"}),
            FhirVersion::default(),
        )
        .await;
    assert!(
        matches!(created, Err(StorageError::Backend(_))),
        "expected a backend error creating into a nonexistent bucket, got {created:?}"
    );
    assert_eq!(
        mock.put_count(),
        0,
        "create into a nonexistent bucket must fail at the existence check, not \
         at a subsequent write — no PutObject should have been attempted"
    );

    let counted = backend.count(&tenant, Some("Patient")).await;
    assert!(
        !matches!(counted, Ok(0)),
        "count against a nonexistent bucket returned Ok(0) — 'zero resources' is a \
         claim about data we never reached"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// #284: a missing bucket must never masquerade as a missing object on the HEAD
// paths. These pin the client seam (so the mock stays in step with the real
// `AwsS3Client`) and both `head_object` existence-check callers. The real
// client is exercised end-to-end against a live server in `minio_s3_tests.rs`.
// ─────────────────────────────────────────────────────────────────────────────

/// `head_object` against a bucket that does not exist is a bucket-level error,
/// not `Ok(None)`. (Acceptance criterion 1.)
#[tokio::test]
async fn head_object_missing_bucket_is_bucket_not_found() {
    let mock = MockS3Client::default();
    let result = mock.head_object("test-bucket", "some-key").await;
    assert!(
        matches!(&result, Err(S3ClientError::BucketNotFound(b)) if b == "test-bucket"),
        "head_object against a nonexistent bucket must surface BucketNotFound, got {result:?}"
    );
}

/// A genuinely absent object in an existing bucket is still `Ok(None)` — the
/// #284 fix must not turn an ordinary miss into an error.
#[tokio::test]
async fn head_object_absent_object_in_existing_bucket_is_ok_none() {
    let mock = MockS3Client::with_buckets(&["test-bucket"]);
    let result = mock.head_object("test-bucket", "absent-key").await;
    assert!(
        matches!(result, Ok(None)),
        "an absent object in an existing bucket must remain Ok(None), got {result:?}"
    );
}

/// A present object still reports its metadata — guards against the new bucket
/// check short-circuiting a real hit.
#[tokio::test]
async fn head_object_present_object_is_ok_some() {
    let mock = MockS3Client::with_buckets(&["test-bucket"]);
    mock.put_object("test-bucket", "k", b"body".to_vec(), None, None, None)
        .await
        .expect("seed object");
    let result = mock.head_object("test-bucket", "k").await;
    assert!(
        matches!(result, Ok(Some(_))),
        "a present object must report Ok(Some(_)), got {result:?}"
    );
}

/// `head_bucket` against a nonexistent bucket is `BucketNotFound`, so
/// `validate_buckets` can name the bucket. (Underpins acceptance criterion 2.)
#[tokio::test]
async fn head_bucket_missing_is_bucket_not_found() {
    let mock = MockS3Client::default();
    let result = mock.head_bucket("test-bucket").await;
    assert!(
        matches!(&result, Err(S3ClientError::BucketNotFound(b)) if b == "test-bucket"),
        "head_bucket against a nonexistent bucket must be BucketNotFound, got {result:?}"
    );
}

#[tokio::test]
async fn head_bucket_existing_is_ok() {
    let mock = MockS3Client::with_buckets(&["test-bucket"]);
    assert!(mock.head_bucket("test-bucket").await.is_ok());
}

/// `validate_buckets` against a nonexistent bucket reports the bucket as
/// missing, not "resource not found in S3". (Acceptance criterion 2.)
#[tokio::test]
async fn s3_validate_buckets_missing_bucket_is_bucket_flavored_error() {
    let backend = make_prefix_backend(Arc::new(MockS3Client::default()));
    let err = backend
        .validate_buckets()
        .await
        .expect_err("validate_buckets must fail against a nonexistent bucket");
    match &err {
        StorageError::Backend(BackendError::Unavailable { message, .. }) => {
            assert!(
                message.contains("bucket"),
                "expected a bucket-flavored message, got {message:?}"
            );
            assert!(
                !message.contains("resource not found in S3"),
                "validate_buckets must not report a missing bucket as a missing resource, \
                 got {message:?}"
            );
        }
        other => panic!("expected Backend(Unavailable), got {other:?}"),
    }
}

/// The bulk-submit duplicate check (the second `head_object` existence-check
/// caller) also errors at the *check* against a missing bucket, before writing
/// any state. (Acceptance criterion 4, for `create_submission`.)
#[tokio::test]
async fn s3_bulk_submit_missing_bucket_errors_at_the_check() {
    let mock = Arc::new(MockS3Client::default());
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");
    let id = SubmissionId::new("client-a", "sub-1");

    let result = backend.create_submission(&tenant, &id, None).await;
    assert!(
        matches!(result, Err(StorageError::Backend(_))),
        "create_submission into a nonexistent bucket must be a backend error, got {result:?}"
    );
    assert_eq!(
        mock.put_count(),
        0,
        "the duplicate check must fail before any submission state is written"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Per-user settings store
//
// The settings store maps the trait's read-modify-write + monotonic-version
// contract onto S3 conditional writes. These tests cover both the semantics
// shared with the SQLite/PostgreSQL/MongoDB suites and the S3-specific
// compare-and-swap and object-naming behaviour that has no analogue there.
// ─────────────────────────────────────────────────────────────────────────────

/// Builds a settings-store backend over a mock holding `test-bucket`.
fn settings_backend() -> (S3Backend, Arc<MockS3Client>) {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    (make_prefix_backend(mock.clone()), mock)
}

/// The S3 key a user's settings object lives at, for tests that need to reach
/// past the store and manipulate the raw object.
fn settings_key(user_key: &str) -> String {
    S3Keyspace::new(None).user_settings_key(&settings_object_id(user_key))
}

/// Serialises a settings object exactly as the store does, for seeding the mock
/// with a "concurrent writer's" document.
fn settings_body(user_key: &str, document: serde_json::Value, version: i64) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "user_key": user_key,
        "document": document,
        "version": version,
        "updated_at": Utc::now().to_rfc3339(),
    }))
    .expect("serialize settings object")
}

#[tokio::test]
async fn settings_get_returns_none_for_unknown_user() {
    let (backend, _mock) = settings_backend();
    assert!(backend.get_settings("ghost").await.unwrap().is_none());
}

#[tokio::test]
async fn settings_put_then_get_round_trips_document() {
    let (backend, _mock) = settings_backend();
    let doc = json!({"theme": "dark", "recentQueries": {"Patient": ["name=smith"]}});

    let stored = backend.put_settings("u1", doc.clone(), None).await.unwrap();
    assert_eq!(stored.version, 1);

    let fetched = backend.get_settings("u1").await.unwrap().unwrap();
    assert_eq!(fetched.document, doc);
    assert_eq!(fetched.version, 1);
    assert_eq!(fetched.user_key, "u1");
}

#[tokio::test]
async fn settings_version_increments_on_each_write() {
    let (backend, _mock) = settings_backend();
    backend
        .put_settings("u1", json!({"a": 1}), None)
        .await
        .unwrap();
    let second = backend
        .put_settings("u1", json!({"a": 2}), None)
        .await
        .unwrap();
    assert_eq!(second.version, 2);
}

#[tokio::test]
async fn settings_patch_merges_and_deletes_keys() {
    let (backend, _mock) = settings_backend();
    backend
        .put_settings(
            "u1",
            json!({"theme": "dark", "defaultTenant": "acme"}),
            None,
        )
        .await
        .unwrap();

    let patched = backend
        .patch_settings("u1", json!({"theme": "light", "defaultTenant": null}), None)
        .await
        .unwrap();

    assert_eq!(patched.document, json!({"theme": "light"}));
    assert_eq!(patched.version, 2);
}

#[tokio::test]
async fn settings_patch_on_missing_user_creates_document() {
    let (backend, _mock) = settings_backend();
    let patched = backend
        .patch_settings("u1", json!({"theme": "dark"}), None)
        .await
        .unwrap();
    assert_eq!(patched.document, json!({"theme": "dark"}));
    assert_eq!(patched.version, 1);
}

#[tokio::test]
async fn settings_stale_if_match_is_rejected() {
    let (backend, _mock) = settings_backend();
    backend
        .put_settings("u1", json!({"a": 1}), None)
        .await
        .unwrap(); // version 1

    // `Some(0)` asserts "does not exist yet", which is now false.
    let err = backend
        .put_settings("u1", json!({"a": 2}), Some(0))
        .await
        .unwrap_err();

    assert!(matches!(
        err,
        StorageError::Concurrency(ConcurrencyError::OptimisticLockFailure { .. })
    ));
}

#[tokio::test]
async fn settings_matching_if_match_succeeds() {
    let (backend, _mock) = settings_backend();
    // `Some(0)` asserts "does not exist yet" for the first write.
    backend
        .put_settings("u1", json!({"a": 1}), Some(0))
        .await
        .unwrap();
    let updated = backend
        .put_settings("u1", json!({"a": 2}), Some(1))
        .await
        .unwrap();
    assert_eq!(updated.version, 2);
}

/// Every settings write must carry a precondition. An unconditional `PutObject`
/// on this path is exactly what a silent lost update looks like, so this is a
/// regression guard, not a style check.
#[tokio::test]
async fn settings_writes_are_never_unconditional() {
    let (backend, mock) = settings_backend();
    backend
        .put_settings("u1", json!({"a": 1}), None)
        .await
        .unwrap();
    backend
        .patch_settings("u1", json!({"b": 2}), None)
        .await
        .unwrap();

    let puts = mock.recorded_puts();
    assert_eq!(puts.len(), 2);

    // The create asserts the object does not exist; the update pins the ETag it
    // read. Neither is a blind overwrite.
    assert_eq!(puts[0].if_none_match.as_deref(), Some("*"));
    assert!(puts[0].if_match.is_none());
    assert!(puts[1].if_match.is_some());
    assert!(puts[1].if_none_match.is_none());

    for put in puts {
        assert!(
            put.if_match.is_some() || put.if_none_match.is_some(),
            "settings write to {} carried no precondition",
            put.key
        );
    }
}

/// An unconditional write that loses the compare-and-swap must re-read and retry
/// on top of the winner's document — never clobber it.
#[tokio::test]
async fn settings_unconditional_write_retries_and_preserves_concurrent_update() {
    let (backend, mock) = settings_backend();
    backend
        .put_settings("u1", json!({"a": 1}), None)
        .await
        .unwrap(); // version 1

    // A concurrent writer lands version 2 inside our read-then-write window.
    mock.steal_once(
        "test-bucket",
        &settings_key("u1"),
        settings_body("u1", json!({"a": 1, "thief": true}), 2),
    );

    let patched = backend
        .patch_settings("u1", json!({"mine": true}), None)
        .await
        .unwrap();

    // We lost the first CAS, re-read the thief's document, and merged onto it.
    assert_eq!(patched.version, 3);
    assert_eq!(patched.document["thief"], json!(true), "lost update");
    assert_eq!(patched.document["mine"], json!(true));
}

/// A *conditional* write that loses the race must fail the precondition rather
/// than retry: the caller asked to write only if the version was still `n`.
#[tokio::test]
async fn settings_conditional_write_does_not_retry_on_lost_race() {
    let (backend, mock) = settings_backend();
    backend
        .put_settings("u1", json!({"a": 1}), None)
        .await
        .unwrap(); // version 1
    let puts_before = mock.put_count();

    mock.steal_once(
        "test-bucket",
        &settings_key("u1"),
        settings_body("u1", json!({"a": 99}), 2),
    );

    let err = backend
        .put_settings("u1", json!({"a": 2}), Some(1))
        .await
        .unwrap_err();

    match err {
        StorageError::Concurrency(ConcurrencyError::OptimisticLockFailure {
            expected_etag,
            actual_etag,
            ..
        }) => {
            assert_eq!(expected_etag, "W/\"1\"");
            assert_eq!(actual_etag.as_deref(), Some("W/\"2\""));
        }
        other => panic!("expected an optimistic-lock failure, got {other:?}"),
    }

    // Exactly one write attempt: a conditional write must not loop.
    assert_eq!(mock.put_count() - puts_before, 1);
}

#[tokio::test]
async fn settings_get_surfaces_backend_error_for_corrupt_object() {
    let (backend, mock) = settings_backend();
    mock.put_object(
        "test-bucket",
        &settings_key("u1"),
        b"not json".to_vec(),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    match backend.get_settings("u1").await.unwrap_err() {
        StorageError::Backend(BackendError::SerializationError { message }) => assert!(
            message.starts_with("read user_settings:"),
            "error should name the operation, got: {message}"
        ),
        other => panic!("expected a serialization error, got {other:?}"),
    }
}

/// The object body records its owner. If the key derivation ever regressed so
/// that two users shared an object, the read must fail rather than hand back
/// another user's settings.
#[tokio::test]
async fn settings_get_rejects_object_owned_by_another_user() {
    let (backend, mock) = settings_backend();
    mock.put_object(
        "test-bucket",
        &settings_key("u1"),
        settings_body("someone-else", json!({"theme": "dark"}), 1),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    match backend.get_settings("u1").await.unwrap_err() {
        StorageError::Backend(BackendError::Internal { message, .. }) => assert!(
            message.contains("belongs to a different user"),
            "the tripwire should say why it fired, got: {message}"
        ),
        other => panic!("expected an internal error, got {other:?}"),
    }
}

/// The user key is hashed, never embedded. Keys that a lossy sanitiser would
/// collapse together must map to distinct objects — a collision here would let
/// one user read and overwrite another's settings.
#[test]
fn settings_object_id_is_injective_for_keys_a_sanitiser_would_collide() {
    // `sanitize()` maps both '/' and ' ' to '_', so these three would collide.
    let a = settings_object_id("https://idp.example.com/realms/x|alice");
    let b = settings_object_id("https:__idp.example.com_realms_x|alice");
    let c = settings_object_id("https://idp.example.com realms x|alice");
    assert_ne!(a, b);
    assert_ne!(a, c);
    assert_ne!(b, c);

    // Fixed-length, path-safe: no separator can be smuggled into the key, and no
    // user key — however long — can exceed S3's 1024-byte key limit.
    for id in [&a, &b, &c] {
        assert_eq!(id.len(), 64);
        assert!(
            id.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase())
        );
    }

    // A traversal attempt cannot escape the settings namespace.
    let traversal = settings_key("../../resources/Patient/p1/current");
    assert!(!traversal.contains(".."));
    assert!(traversal.starts_with("_system.user-settings/"));
}

/// Settings are user-global: the key must not sit under any tenant prefix, and
/// must not collide with the FHIR resource or history keyspaces.
#[tokio::test]
async fn settings_key_is_tenant_independent_and_outside_the_fhir_keyspace() {
    let (backend, mock) = settings_backend();
    backend
        .put_settings("u1", json!({"theme": "dark"}), None)
        .await
        .unwrap();

    let keyspace = S3Keyspace::new(None);
    let key = settings_key("u1");

    assert!(!key.starts_with(&keyspace.resources_prefix()));
    assert!(!key.starts_with("history/"));
    assert!(!key.starts_with("bulk/"));

    // The object really is where we think it is, and it is the only one written.
    assert_eq!(mock.bucket_object_count("test-bucket"), 1);
    assert!(
        mock.get_object("test-bucket", &key)
            .await
            .unwrap()
            .is_some()
    );

    // The adversarial case: even a tenant named after the settings namespace
    // itself cannot reach these objects, because its keys live under a
    // `resources/`/`history/` sub-prefix while a settings object is a
    // `{digest}.json` leaf. This is the structural invariant the key shape
    // relies on — it does NOT depend on tenant-ID validation.
    let hostile = keyspace.with_tenant_prefix("_system.user-settings");
    assert!(!key.starts_with(&hostile.resources_prefix()));
    assert!(!key.starts_with(&hostile.history_root_prefix()));
    let benign = keyspace.with_tenant_prefix("default");
    assert!(!key.starts_with(&benign.resources_prefix()));
}

/// In bucket-per-tenant mode the settings object has no tenant to key off, so it
/// lands in the tenant-independent system bucket.
#[tokio::test]
async fn settings_bucket_per_tenant_uses_the_system_bucket() {
    let mock = Arc::new(MockS3Client::with_buckets(&[
        "bucket-a",
        "bucket-b",
        "system-bucket",
    ]));
    let backend = make_bucket_backend(mock.clone());

    backend
        .put_settings("u1", json!({"theme": "dark"}), None)
        .await
        .unwrap();

    assert_eq!(mock.bucket_object_count("system-bucket"), 1);
    assert_eq!(mock.bucket_object_count("bucket-a"), 0);
    assert_eq!(mock.bucket_object_count("bucket-b"), 0);
}

/// Bucket-per-tenant without a system bucket has nowhere tenant-independent to
/// put settings. That must be an actionable configuration error, not a panic and
/// not a silent write into some arbitrary tenant's bucket.
#[tokio::test]
async fn settings_bucket_per_tenant_without_system_bucket_is_a_config_error() {
    let mock = Arc::new(MockS3Client::with_buckets(&["bucket-a"]));
    let mut tenant_bucket_map = HashMap::new();
    tenant_bucket_map.insert("tenant-a".to_string(), "bucket-a".to_string());

    let config = S3BackendConfig {
        tenancy_mode: S3TenancyMode::BucketPerTenant {
            tenant_bucket_map,
            default_system_bucket: None,
        },
        validate_buckets_on_startup: false,
        ..Default::default()
    };
    let backend = S3Backend::with_client(config, mock.clone()).expect("backend");

    match backend
        .put_settings("u1", json!({"theme": "dark"}), None)
        .await
        .unwrap_err()
    {
        StorageError::Backend(BackendError::Internal { message, .. }) => assert!(
            message.contains("default_system_bucket"),
            "the error must name the config key to set, got: {message}"
        ),
        other => panic!("expected an internal error, got {other:?}"),
    }
    assert_eq!(mock.bucket_object_count("bucket-a"), 0);

    // And the server must not advertise the store at all in this configuration,
    // so `/_user/settings` reports the explained 501 instead of failing.
    assert!(!backend.supports_user_settings());
}

/// A create that loses the race must retry and update the winner's document
/// rather than fail — the `If-None-Match: *` branch of the compare-and-swap,
/// which the update-path tests never reach.
#[tokio::test]
async fn settings_unconditional_create_retries_when_another_writer_creates_first() {
    let (backend, mock) = settings_backend();

    // No object exists, so our first attempt will be a create. A concurrent
    // writer creates one first, inside our read-then-write window.
    mock.steal_once(
        "test-bucket",
        &settings_key("u1"),
        settings_body("u1", json!({"first": true}), 1),
    );

    let patched = backend
        .patch_settings("u1", json!({"second": true}), None)
        .await
        .unwrap();

    // We lost the create, re-read, and merged onto the winner's document.
    assert_eq!(patched.version, 2);
    assert_eq!(patched.document["first"], json!(true), "lost update");
    assert_eq!(patched.document["second"], json!(true));

    let puts = mock.recorded_puts();
    assert_eq!(puts[0].if_none_match.as_deref(), Some("*"));
    assert!(
        puts[1].if_match.is_some(),
        "retry must pin the winner's ETag"
    );
}

/// A `Some(0)` ("must not exist") create that loses the race must surface an
/// optimistic-lock failure and must not overwrite the winner.
#[tokio::test]
async fn settings_create_only_write_losing_the_race_does_not_overwrite() {
    let (backend, mock) = settings_backend();

    mock.steal_once(
        "test-bucket",
        &settings_key("u1"),
        settings_body("u1", json!({"winner": true}), 1),
    );

    let err = backend
        .put_settings("u1", json!({"loser": true}), Some(0))
        .await
        .unwrap_err();

    match err {
        StorageError::Concurrency(ConcurrencyError::OptimisticLockFailure {
            expected_etag,
            actual_etag,
            ..
        }) => {
            assert_eq!(expected_etag, "W/\"0\"");
            assert_eq!(actual_etag.as_deref(), Some("W/\"1\""));
        }
        other => panic!("expected an optimistic-lock failure, got {other:?}"),
    }

    // The winner's document is intact.
    let stored = backend.get_settings("u1").await.unwrap().unwrap();
    assert_eq!(stored.document, json!({"winner": true}));
    assert_eq!(stored.version, 1);
}

/// A writer that loses every race must give up after a bounded number of
/// attempts with a concurrency error, rather than looping forever.
///
/// `start_paused` lets tokio auto-advance its clock through the retry backoffs,
/// so this exercises all 8 attempts without actually sleeping through them.
#[tokio::test(start_paused = true)]
async fn settings_write_gives_up_after_bounded_attempts() {
    let (backend, mock) = settings_backend();
    mock.fail_all_puts_with_precondition();

    let err = backend
        .put_settings("u1", json!({"a": 1}), None)
        .await
        .unwrap_err();

    match err {
        StorageError::Concurrency(ConcurrencyError::OptimisticLockFailure {
            expected_etag,
            actual_etag,
            ..
        }) => {
            assert_eq!(expected_etag, "W/\"*\"");
            assert!(actual_etag.is_none());
        }
        other => panic!("expected an optimistic-lock failure, got {other:?}"),
    }

    // Bounded: it tried, and stopped.
    assert_eq!(mock.put_count(), 8);
}

/// The settings key must sit under the configured global prefix. Without this,
/// a regression that dropped the prefix would pass every other test, since they
/// all run with no prefix configured.
#[tokio::test]
async fn settings_key_respects_the_configured_global_prefix() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let config = S3BackendConfig {
        tenancy_mode: S3TenancyMode::PrefixPerTenant {
            bucket: "test-bucket".to_string(),
        },
        prefix: Some("hfs-data".to_string()),
        validate_buckets_on_startup: false,
        ..Default::default()
    };
    let backend = S3Backend::with_client(config, mock.clone()).expect("backend");

    backend
        .put_settings("u1", json!({"theme": "dark"}), None)
        .await
        .unwrap();

    let expected = format!(
        "hfs-data/_system.user-settings/{}.json",
        settings_object_id("u1")
    );
    assert!(
        mock.get_object("test-bucket", &expected)
            .await
            .unwrap()
            .is_some(),
        "settings object not found at the prefixed key {expected}"
    );

    // Round-trips through the same prefixed key.
    let stored = backend.get_settings("u1").await.unwrap().unwrap();
    assert_eq!(stored.document, json!({"theme": "dark"}));
}

// ---------------------------------------------------------------------------
// Issue #271 — a tenant whose id names the registry namespace
// ---------------------------------------------------------------------------

/// A tenant named `tenants` writes under `tenants/resources/…`, which shares the
/// registry's list prefix. Its resources must not be read back as registry
/// records.
#[tokio::test]
async fn list_tenants_ignores_data_written_by_a_tenant_named_tenants() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);

    let acme = backend.register_tenant("acme", None).await.unwrap();

    let hostile = tenant("tenants");
    backend
        .create(
            &hostile,
            "Patient",
            json!({"resourceType":"Patient","id":"p1","active":true}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    let listed = backend.list_tenants().await.unwrap();
    assert_eq!(
        listed,
        vec![acme],
        "a resource under `tenants/` must not surface as a registry record"
    );
}

/// The permanent-failure half of #271: a history index event has no
/// `created_at`, so deserializing it as a `TenantRecord` fails. That must skip
/// the object, not abort the listing — otherwise the admin tenant list and the
/// UI tenants page return 500 forever with no operator recovery path.
#[tokio::test]
async fn list_tenants_survives_history_events_under_the_registry_prefix() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);

    let acme = backend.register_tenant("acme", None).await.unwrap();

    // Create, update, and delete so both type- and system-level history index
    // events exist under `tenants/history/…`.
    let hostile = tenant("tenants");
    let created = backend
        .create(
            &hostile,
            "Patient",
            json!({"resourceType":"Patient","id":"p1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .update(
            &hostile,
            &created,
            json!({"resourceType":"Patient","id":"p1","active":true}),
        )
        .await
        .unwrap();
    backend.delete(&hostile, "Patient", "p1").await.unwrap();

    let listed = backend
        .list_tenants()
        .await
        .expect("history events under the registry prefix must not fail the listing");
    assert_eq!(listed, vec![acme]);
}

/// A bucket already poisoned before the upgrade must recover on read alone.
///
/// The hostile objects are written *raw* through the mock client rather than via
/// the backend API, so this keeps testing the real corrupted-bucket shape even if
/// the registry is later relocated.
#[tokio::test]
async fn list_tenants_recovers_from_an_already_poisoned_bucket() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));

    // A resource object: deserializes cleanly into a TenantRecord (both `id` and
    // `created_at` are present), so pre-fix it injected a phantom tenant row.
    mock.put_object(
        "test-bucket",
        "tenants/resources/Patient/p1/current.json",
        serde_json::to_vec(&json!({
            "id": "p1",
            "created_at": "2026-01-01T00:00:00Z",
            "resource": {"resourceType": "Patient", "id": "p1"}
        }))
        .unwrap(),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    // A history index event: no `created_at`, so pre-fix it hard-failed the call.
    mock.put_object(
        "test-bucket",
        "tenants/history/system/1700000000000_Patient_p1_1_abc.json",
        serde_json::to_vec(&json!({
            "id": "p1",
            "resource_type": "Patient",
            "version_id": "1"
        }))
        .unwrap(),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let backend = make_prefix_backend(mock);
    let acme = backend.register_tenant("acme", None).await.unwrap();

    let listed = backend
        .list_tenants()
        .await
        .expect("a poisoned bucket must recover on upgrade, without bucket surgery");
    assert_eq!(listed, vec![acme]);
}

/// `sanitize()` mapped `/` to `_`, so `a/b` and `a_b` shared one registry
/// object. That is a cross-tenant read and delete, not a cosmetic listing bug,
/// so `get_tenant` and `deregister_tenant` are asserted too.
#[tokio::test]
async fn registry_distinguishes_ids_a_sanitiser_would_collide() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);

    let slashed = backend
        .register_tenant("a/b", Some("Slashed"))
        .await
        .unwrap();
    let underscored = backend
        .register_tenant("a_b", Some("Underscored"))
        .await
        .unwrap();

    assert_eq!(backend.list_tenants().await.unwrap().len(), 2);

    let got_slashed = backend.get_tenant("a/b").await.unwrap().unwrap();
    let got_underscored = backend.get_tenant("a_b").await.unwrap().unwrap();
    assert_eq!(got_slashed, slashed);
    assert_eq!(got_underscored, underscored);
    assert_eq!(got_slashed.display_name.as_deref(), Some("Slashed"));

    // Deregistering one must leave the other intact.
    assert!(backend.deregister_tenant("a/b").await.unwrap());
    assert!(backend.get_tenant("a/b").await.unwrap().is_none());
    assert_eq!(
        backend.get_tenant("a_b").await.unwrap(),
        Some(underscored),
        "deregistering `a/b` must not remove `a_b`"
    );
}

/// A record written under the pre-fix key shape stays readable after upgrade, so
/// the escaping change does not orphan existing registrations.
#[tokio::test]
async fn registry_reads_records_written_under_the_legacy_key() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));

    // `a/b` as the old code would have written it: sanitized to `a_b.json`.
    mock.put_object(
        "test-bucket",
        "tenants/a_b.json",
        serde_json::to_vec(&json!({
            "id": "a/b",
            "display_name": "Legacy",
            "created_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap(),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let backend = make_prefix_backend(mock);

    let found = backend
        .get_tenant("a/b")
        .await
        .unwrap()
        .expect("a pre-fix record must remain readable after upgrade");
    assert_eq!(found.display_name.as_deref(), Some("Legacy"));

    let listed = backend.list_tenants().await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "a/b");

    assert!(
        backend.deregister_tenant("a/b").await.unwrap(),
        "deregister must remove a record stored under the legacy key"
    );
    assert!(backend.get_tenant("a/b").await.unwrap().is_none());
}

/// Every sibling namespace of the registry, exercised end to end: writing data
/// as a tenant with that name must never corrupt or fail the registry listing.
#[tokio::test]
async fn list_tenants_survives_tenants_named_after_control_plane_namespaces() {
    for hostile_id in [
        "tenants",
        "resources",
        "history",
        "bulk",
        "_system.user-settings",
        "_system.login-sessions",
    ] {
        let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
        let backend = make_prefix_backend(mock);

        let acme = backend.register_tenant("acme", None).await.unwrap();

        let hostile = tenant(hostile_id);
        backend
            .create(
                &hostile,
                "Patient",
                json!({"resourceType":"Patient","id":"p1"}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        backend.delete(&hostile, "Patient", "p1").await.unwrap();

        let listed = backend
            .list_tenants()
            .await
            .unwrap_or_else(|e| panic!("tenant named {hostile_id:?} broke list_tenants: {e}"));
        assert_eq!(
            listed,
            vec![acme.clone()],
            "tenant named {hostile_id:?} corrupted the registry listing"
        );
    }
}

/// A malformed object sitting *directly* under the registry prefix — a foreign
/// object, a truncated write, or a future schema change — must be skipped, not
/// abort the listing. The direct-child filter cannot catch this one, so it is
/// what keeps a single bad object from making the admin tenant list permanently
/// unavailable.
#[tokio::test]
async fn list_tenants_skips_an_unreadable_record_instead_of_failing() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));

    // Well-formed JSON, but not a TenantRecord (no `created_at`).
    mock.put_object(
        "test-bucket",
        "tenants/not-a-record.json",
        serde_json::to_vec(&json!({"something": "else"})).unwrap(),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    // Not JSON at all.
    mock.put_object(
        "test-bucket",
        "tenants/truncated.json",
        b"{\"id\": \"half-writ".to_vec(),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let backend = make_prefix_backend(mock);
    let acme = backend.register_tenant("acme", None).await.unwrap();

    let listed = backend
        .list_tenants()
        .await
        .expect("one unreadable record must not fail the whole listing");
    assert_eq!(listed, vec![acme]);
}

/// #330: a deregistered tenant's leftover data must stay discoverable.
///  enumerates tenant prefixes with a delimiter LIST and
/// counts each tenant's current-pointer objects — LIST-only, no per-object
/// GETs, which also means delete tombstones count (they are purgeable data).
#[tokio::test]
async fn count_by_tenant_discovers_data_without_registration() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);

    // tenant-a: three current pointers — a live resource, an updated resource
    // (history versions must not inflate the count), and a delete tombstone.
    let a = tenant("tenant-a");
    backend
        .create(
            &a,
            "Patient",
            json!({"resourceType":"Patient","id":"p1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    let p2 = backend
        .create(
            &a,
            "Patient",
            json!({"resourceType":"Patient","id":"p2"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .update(
            &a,
            &p2,
            json!({"resourceType":"Patient","id":"p2","active":true}),
        )
        .await
        .unwrap();
    backend
        .create(
            &a,
            "Observation",
            json!({"resourceType":"Observation","id":"o1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend.delete(&a, "Observation", "o1").await.unwrap();

    // tenant-b: data with no registration — the deregistered-tenant scenario.
    backend
        .create(
            &tenant("tenant-b"),
            "Patient",
            json!({"resourceType":"Patient","id":"q1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();

    // Registered but empty: a registry object under tenants/ with no
    // resources/ subtree — must not surface as a data-discovered tenant here
    // (the maintenance page merges registrations separately).
    backend.register_tenant("tenant-c", None).await.unwrap();

    let mut counts = backend.count_by_tenant().await.unwrap();
    counts.sort();
    assert_eq!(
        counts,
        vec![("tenant-a".to_string(), 3), ("tenant-b".to_string(), 1)]
    );
}

// ---------------------------------------------------------------------------
// Issue #1672 — tenant discovery: presence without exhaustive counts
// ---------------------------------------------------------------------------

/// Presence evidence, the only kind S3 discovery reports.
fn present() -> TenantDataEvidence {
    TenantDataEvidence::Present {
        basis: PresenceBasis::ResourceObjects,
    }
}

/// The discovered ids, in the order the backend reported them.
fn discovered_ids(discovery: &TenantDiscovery) -> Vec<String> {
    discovery.tenants.iter().map(|t| t.id.clone()).collect()
}

/// A request limited to `max_requests` LIST round trips.
fn budget(max_requests: u32, resume: Option<DiscoveryCursor>) -> DiscoveryRequest {
    DiscoveryRequest {
        max_requests: NonZeroU32::new(max_requests),
        resume,
    }
}

async fn create_patient(backend: &S3Backend, tenant_id: &str, id: &str) {
    backend
        .create(
            &tenant(tenant_id),
            "Patient",
            json!({"resourceType":"Patient","id":id}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
}

/// Raw keys for `resources` resources of one tenant in the real layout: the
/// current pointer, one history version and the two history index events, so
/// four objects per resource as a single create writes.
fn tenant_resource_keys(segment_prefix: &str, resources: usize) -> Vec<String> {
    (0..resources)
        .flat_map(|i| {
            [
                format!("{segment_prefix}resources/Patient/p{i:05}/current.json"),
                format!("{segment_prefix}resources/Patient/p{i:05}/_history/1.json"),
                format!("{segment_prefix}history/type/Patient/1700000000000_p{i:05}_1.json"),
                format!("{segment_prefix}history/system/1700000000000_Patient_p{i:05}_1.json"),
            ]
        })
        .collect()
}

/// The LIST calls recorded since `before` (an index into `recorded_lists`).
fn lists_since(mock: &MockS3Client, before: usize) -> Vec<RecordedList> {
    mock.recorded_lists()[before..].to_vec()
}

/// Live, updated and tombstoned data, unregistered data and tombstone-only
/// data are all present; a registered tenant with no data is not; and no
/// number is ever reported.
#[tokio::test]
async fn discover_tenants_reports_presence_without_counts() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());

    // tenant-a: live, updated and deleted resources.
    let a = tenant("tenant-a");
    create_patient(&backend, "tenant-a", "p1").await;
    create_patient(&backend, "tenant-a", "p2").await;
    let p2 = backend.read(&a, "Patient", "p2").await.unwrap().unwrap();
    backend
        .update(
            &a,
            &p2,
            json!({"resourceType":"Patient","id":"p2","active":true}),
        )
        .await
        .unwrap();
    create_patient(&backend, "tenant-a", "p3").await;
    backend.delete(&a, "Patient", "p3").await.unwrap();
    // tenant-b: data with no registration.
    create_patient(&backend, "tenant-b", "q1").await;
    // tenant-c: registered, no data.
    backend.register_tenant("tenant-c", None).await.unwrap();
    // tenant-d: only a delete tombstone left.
    create_patient(&backend, "tenant-d", "r1").await;
    backend
        .delete(&tenant("tenant-d"), "Patient", "r1")
        .await
        .unwrap();

    let gets_before = mock.get_count();
    let discovery = backend
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .unwrap();

    assert_eq!(discovery.coverage, DiscoveryCoverage::Complete);
    assert_eq!(
        discovered_ids(&discovery),
        vec!["tenant-a", "tenant-b", "tenant-d"]
    );
    assert!(
        discovery.tenants.iter().all(|t| t.evidence == present()),
        "presence is never reported as a count: {:?}",
        discovery.tenants
    );
    assert_eq!(mock.get_count(), gets_before, "discovery issues no GETs");
}

/// #330 through the new seam: deregistering keeps the data discoverable until
/// it is purged.
#[tokio::test]
async fn discover_tenants_survives_deregistration_until_purge() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);

    backend.register_tenant("acme", None).await.unwrap();
    create_patient(&backend, "acme", "p1").await;
    assert!(backend.deregister_tenant("acme").await.unwrap());

    let discovery = backend
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .unwrap();
    assert_eq!(discovered_ids(&discovery), vec!["acme"]);

    backend.purge_tenant_data("acme").await.unwrap();
    let discovery = backend
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .unwrap();
    assert_eq!(discovery.coverage, DiscoveryCoverage::Complete);
    assert!(discovery.tenants.is_empty(), "{:?}", discovery.tenants);
}

/// The registry and the control-plane groups never surface as tenants, and
/// the exclusion is structural (no `resources/` subtree), not by name: legacy
/// tenants literally named after those namespaces are still found.
#[tokio::test]
async fn discover_tenants_excludes_control_plane_groups_structurally() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());

    backend.register_tenant("acme", None).await.unwrap();
    backend
        .put_settings("u1", json!({"theme": "dark"}), None)
        .await
        .unwrap();
    mock.seed_keys(
        "test-bucket",
        [
            "_system.bulk-submit/queue/tenant-a/s1.json",
            "_system.login-sessions/session/abc.json",
            "tenants/stray-object.json",
        ],
    );

    let discovery = backend
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .unwrap();
    assert_eq!(discovery.coverage, DiscoveryCoverage::Complete);
    assert!(
        discovery.tenants.is_empty(),
        "control-plane groups must not become tenants: {:?}",
        discovery.tenants
    );

    // A tenant named after a namespace writes under `<name>/resources/`.
    for hostile in ["tenants", "_system.user-settings", "_system.bulk-submit"] {
        create_patient(&backend, hostile, "p1").await;
    }
    let discovery = backend
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .unwrap();
    assert_eq!(
        discovered_ids(&discovery),
        vec!["_system.bulk-submit", "_system.user-settings", "tenants"]
    );
}

/// The work is one delimiter page plus one `MaxKeys=1` probe per group, the
/// same for 10 or 2,000 resources per tenant; `count_by_tenant` (unchanged)
/// pages through every object instead.
#[tokio::test]
async fn discover_tenants_does_not_walk_resource_pages() {
    let mut discovery_lists = Vec::new();
    for resources in [10, 2_000] {
        let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
        for t in ["tenant-a", "tenant-b", "tenant-c"] {
            mock.seed_keys(
                "test-bucket",
                tenant_resource_keys(&format!("{t}/"), resources),
            );
        }
        let backend = make_prefix_backend(mock.clone());

        let before = mock.recorded_lists().len();
        let discovery = backend
            .discover_tenants(&DiscoveryRequest::default())
            .await
            .unwrap();
        let lists = lists_since(&mock, before);
        assert_eq!(discovery.coverage, DiscoveryCoverage::Complete);
        assert_eq!(
            discovered_ids(&discovery),
            vec!["tenant-a", "tenant-b", "tenant-c"]
        );
        assert_eq!(
            lists[0],
            RecordedList {
                prefix: String::new(),
                delimiter: Some("/".to_string()),
                start_after: None,
                max_keys: Some(1000),
            }
        );
        for (probe, t) in lists[1..].iter().zip(["tenant-a", "tenant-b", "tenant-c"]) {
            assert_eq!(
                probe,
                &RecordedList {
                    prefix: format!("{t}/resources/"),
                    delimiter: None,
                    start_after: None,
                    max_keys: Some(1),
                }
            );
        }
        discovery_lists.push(lists.len());

        let before = mock.list_count();
        let counts = backend.count_by_tenant().await.unwrap();
        assert_eq!(counts.len(), 3);
        let count_lists = mock.list_count() - before;
        if resources == 2_000 {
            // 4,000 `resources/` objects per tenant at 1,000 per page.
            assert_eq!(count_lists, 1 + 3 * 4);
        }
    }
    assert_eq!(
        discovery_lists,
        vec![4, 4],
        "discovery cost must not grow with resources per tenant"
    );
}

/// More than 1,000 groups: an unbounded call pages the delimiter listing to
/// completion, and a budgeted walk resumes slice by slice to exactly the same
/// set, each slice within its budget.
#[tokio::test]
async fn discover_tenants_paginates_beyond_1000_groups_and_resumes() {
    const GROUPS: usize = 1_500;
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let expected: Vec<String> = (0..GROUPS).map(|i| format!("tenant-{i:04}")).collect();
    for id in &expected {
        mock.seed_keys("test-bucket", tenant_resource_keys(&format!("{id}/"), 1));
    }
    let backend = make_prefix_backend(mock.clone());
    // Registered-only tenants and control-plane groups ride along unseen.
    backend
        .register_tenant("registered-only", None)
        .await
        .unwrap();
    backend
        .put_settings("u1", json!({"theme": "dark"}), None)
        .await
        .unwrap();

    let before = mock.recorded_lists().len();
    let full = backend
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .unwrap();
    assert_eq!(full.coverage, DiscoveryCoverage::Complete);
    assert_eq!(discovered_ids(&full), expected);
    let lists = lists_since(&mock, before);
    let pages = lists.iter().filter(|l| l.delimiter.is_some()).count();
    // 1,500 tenant groups + `_system.user-settings/` + `tenants/` = 1,502
    // groups: two pages, and one probe per group.
    assert_eq!(pages, 2);
    assert_eq!(lists.len(), 2 + 1_502);
    assert!(
        lists
            .iter()
            .filter(|l| l.delimiter.is_none())
            .all(|l| l.max_keys == Some(1)),
        "every probe is bounded to one key"
    );

    const BUDGET: u32 = 300;
    let mut resume = None;
    let mut seen = Vec::new();
    let mut slices = 0;
    loop {
        slices += 1;
        assert!(slices < 20, "the walk must terminate");
        let before = mock.recorded_lists().len();
        let slice = backend
            .discover_tenants(&budget(BUDGET, resume.take()))
            .await
            .unwrap();
        let spent = lists_since(&mock, before).len();
        assert!(spent <= BUDGET as usize, "slice spent {spent} > {BUDGET}");
        seen.extend(discovered_ids(&slice));
        match slice.coverage {
            DiscoveryCoverage::Partial {
                resume: Some(cursor),
            } => resume = Some(cursor),
            DiscoveryCoverage::Complete => break,
            other => panic!("unexpected coverage {other:?}"),
        }
    }
    assert!(slices > 5, "a 300-request budget needs several slices");
    assert_eq!(
        seen, expected,
        "no duplicates and no omissions across slices"
    );
}

/// The resume cursor skips the whole last group, even though S3's
/// `StartAfter` would list a group again when given its own prefix.
#[tokio::test]
async fn discover_tenants_resume_skips_the_last_group_entirely() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    for id in ["a", "a0", "b"] {
        mock.seed_keys("test-bucket", tenant_resource_keys(&format!("{id}/"), 3));
    }
    let backend = make_prefix_backend(mock.clone());

    // One page plus one probe: the first group only.
    let first = backend.discover_tenants(&budget(2, None)).await.unwrap();
    assert_eq!(discovered_ids(&first), vec!["a"]);
    let DiscoveryCoverage::Partial {
        resume: Some(cursor),
    } = first.coverage
    else {
        panic!("expected a resumable partial, got {:?}", first.coverage);
    };
    assert_eq!(cursor.as_str(), "a/");

    let before = mock.recorded_lists().len();
    let rest = backend
        .discover_tenants(&budget(10, Some(cursor)))
        .await
        .unwrap();
    assert_eq!(rest.coverage, DiscoveryCoverage::Complete);
    // `a0/` sorts right after every `a/…` key and must not be skipped.
    assert_eq!(discovered_ids(&rest), vec!["a0", "b"]);
    assert_eq!(
        lists_since(&mock, before)[0].start_after.as_deref(),
        Some("a0"),
        "resumes past every `a/…` key"
    );
}

/// A budget that ends exactly at the last group completes without an extra
/// request, and a budget below one page plus one probe still makes progress.
#[tokio::test]
async fn discover_tenants_budget_edges() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    for id in ["t1", "t2", "t3"] {
        mock.seed_keys("test-bucket", tenant_resource_keys(&format!("{id}/"), 1));
    }
    let backend = make_prefix_backend(mock.clone());

    let before = mock.recorded_lists().len();
    let exact = backend.discover_tenants(&budget(4, None)).await.unwrap();
    assert_eq!(exact.coverage, DiscoveryCoverage::Complete);
    assert_eq!(discovered_ids(&exact), vec!["t1", "t2", "t3"]);
    assert_eq!(lists_since(&mock, before).len(), 4);

    let before = mock.recorded_lists().len();
    let tiny = backend.discover_tenants(&budget(1, None)).await.unwrap();
    assert_eq!(discovered_ids(&tiny), vec!["t1"]);
    assert_eq!(
        tiny.coverage,
        DiscoveryCoverage::Partial {
            resume: Some(DiscoveryCursor::new("t1/"))
        }
    );
    assert_eq!(
        lists_since(&mock, before).len(),
        2,
        "a budget of 1 is raised to the 2 requests progress needs"
    );
}

/// A probe page with no key but a continuation token (S3 over a run of delete
/// markers on a versioned bucket) proves nothing: the probe follows the token
/// until a key appears or the listing ends, one request per page.
#[tokio::test]
async fn discover_tenants_follows_an_empty_truncated_probe() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    for id in ["t1", "t2", "t3"] {
        mock.seed_keys("test-bucket", tenant_resource_keys(&format!("{id}/"), 1));
    }
    // Only delete markers left under `gone/resources/`: no tenant data.
    mock.seed_keys(
        "test-bucket",
        ["gone/history/system/1700000000000_Patient_p1_1.json"],
    );
    mock.empty_truncated_pages_at("t2/resources/", 3);
    mock.empty_truncated_pages_at("gone/resources/", 2);
    let backend = make_prefix_backend(mock.clone());

    let before = mock.recorded_lists().len();
    let discovery = backend
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .unwrap();
    assert_eq!(discovery.coverage, DiscoveryCoverage::Complete);
    assert_eq!(discovered_ids(&discovery), vec!["t1", "t2", "t3"]);
    let lists = lists_since(&mock, before);
    let probes_of = |prefix: &str| lists.iter().filter(|l| l.prefix == prefix).count();
    assert_eq!(probes_of("t2/resources/"), 4, "3 empty pages, then the key");
    assert_eq!(
        probes_of("gone/resources/"),
        3,
        "2 empty pages, then the end"
    );
    assert_eq!(probes_of("t1/resources/"), 1);
    assert!(
        lists
            .iter()
            .filter(|l| l.delimiter.is_none())
            .all(|l| l.max_keys == Some(1)),
        "every probe page is bounded to one key"
    );
}

/// When the budget runs out while a probe has only seen empty truncated
/// pages, that group is unknown: the slice is `Partial`, never `Complete`,
/// and resuming probes the group again and finds its data.
#[tokio::test]
async fn discover_tenants_budget_exhausted_mid_probe_resumes_at_that_group() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    for id in ["a", "b", "c"] {
        mock.seed_keys("test-bucket", tenant_resource_keys(&format!("{id}/"), 1));
    }
    mock.empty_truncated_pages_at("b/resources/", 3);
    let backend = make_prefix_backend(mock.clone());

    // One page plus the three first probes: `b` is still undecided.
    let before = mock.recorded_lists().len();
    let first = backend.discover_tenants(&budget(4, None)).await.unwrap();
    assert_eq!(lists_since(&mock, before).len(), 4);
    assert_eq!(
        discovered_ids(&first),
        vec!["a"],
        "nothing past the undecided group is reported"
    );
    assert_eq!(
        first.coverage,
        DiscoveryCoverage::Partial {
            resume: Some(DiscoveryCursor::new("a/"))
        }
    );

    // The undecided group is the first of the slice: no progress, same cursor.
    let stalled = backend
        .discover_tenants(&budget(2, Some(DiscoveryCursor::new("a/"))))
        .await
        .unwrap();
    assert!(stalled.tenants.is_empty(), "{:?}", stalled.tenants);
    assert_eq!(
        stalled.coverage,
        DiscoveryCoverage::Partial {
            resume: Some(DiscoveryCursor::new("a/"))
        }
    );

    // Enough budget to follow `b`'s probe: page + 2 probes + 3 follow-ups.
    let before = mock.recorded_lists().len();
    let rest = backend
        .discover_tenants(&budget(10, Some(DiscoveryCursor::new("a/"))))
        .await
        .unwrap();
    assert_eq!(rest.coverage, DiscoveryCoverage::Complete);
    assert_eq!(discovered_ids(&rest), vec!["b", "c"]);
    let lists = lists_since(&mock, before);
    assert_eq!(lists.len(), 6);
    assert_eq!(lists[0].start_after.as_deref(), Some("a0"));
}

/// An undecided probe of the very first group resumes from the start of the
/// walk: a cursor, not `None` (which would mean "cannot resume").
#[tokio::test]
async fn discover_tenants_undecided_first_group_resumes_from_the_start() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    for id in ["a", "b"] {
        mock.seed_keys("test-bucket", tenant_resource_keys(&format!("{id}/"), 1));
    }
    mock.empty_truncated_pages_at("a/resources/", 1);
    let backend = make_prefix_backend(mock.clone());

    let first = backend.discover_tenants(&budget(2, None)).await.unwrap();
    assert!(first.tenants.is_empty(), "{:?}", first.tenants);
    let DiscoveryCoverage::Partial {
        resume: Some(cursor),
    } = first.coverage
    else {
        panic!("expected a resumable partial, got {:?}", first.coverage);
    };

    let before = mock.recorded_lists().len();
    let rest = backend
        .discover_tenants(&budget(10, Some(cursor)))
        .await
        .unwrap();
    assert_eq!(rest.coverage, DiscoveryCoverage::Complete);
    assert_eq!(discovered_ids(&rest), vec!["a", "b"]);
    assert_eq!(
        lists_since(&mock, before)[0].start_after,
        None,
        "restarts the delimiter listing from the root"
    );
}

/// Bucket-per-tenant has no shared bucket to enumerate: the answer is
/// `Unsupported`, never an empty store, and no LIST is issued.
#[tokio::test]
async fn discover_tenants_bucket_mode_is_unsupported() {
    let mock = Arc::new(MockS3Client::with_buckets(&[
        "bucket-a",
        "bucket-b",
        "system-bucket",
    ]));
    let backend = make_bucket_backend(mock.clone());
    create_patient(&backend, "tenant-a", "p1").await;

    let before = mock.list_count();
    let discovery = backend
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .unwrap();
    assert_eq!(
        discovery,
        TenantDiscovery::unsupported("s3-bucket-per-tenant-discovery")
    );
    assert_ne!(discovery.coverage, DiscoveryCoverage::Complete);
    assert_eq!(mock.list_count(), before, "no account-bucket enumeration");
}

/// Only groups under the configured global prefix are tenants; every LIST
/// stays inside it.
#[tokio::test]
async fn discover_tenants_honours_the_global_prefix() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let config = S3BackendConfig {
        tenancy_mode: S3TenancyMode::PrefixPerTenant {
            bucket: "test-bucket".to_string(),
        },
        prefix: Some("/hfs-data/".to_string()),
        validate_buckets_on_startup: false,
        ..Default::default()
    };
    let backend = S3Backend::with_client(config, mock.clone()).expect("backend");
    create_patient(&backend, "acme", "p1").await;
    // Another deployment sharing the bucket, and a stray tenant at the root.
    mock.seed_keys("test-bucket", tenant_resource_keys("other-hfs/beta/", 1));
    mock.seed_keys("test-bucket", tenant_resource_keys("stray/", 1));

    let before = mock.recorded_lists().len();
    let discovery = backend
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .unwrap();
    assert_eq!(discovery.coverage, DiscoveryCoverage::Complete);
    assert_eq!(discovered_ids(&discovery), vec!["acme"]);
    assert!(
        lists_since(&mock, before)
            .iter()
            .all(|l| l.prefix.starts_with("hfs-data/")),
        "every LIST stays under the global prefix"
    );

    // The cursor is relative to the prefix, and resuming stays inside it.
    create_patient(&backend, "beta", "p1").await;
    let first = backend.discover_tenants(&budget(2, None)).await.unwrap();
    assert_eq!(discovered_ids(&first), vec!["acme"]);
    let DiscoveryCoverage::Partial { resume } = first.coverage else {
        panic!("expected partial");
    };
    assert_eq!(resume, Some(DiscoveryCursor::new("acme/")));
    let rest = backend.discover_tenants(&budget(10, resume)).await.unwrap();
    assert_eq!(discovered_ids(&rest), vec!["beta"]);
    assert_eq!(rest.coverage, DiscoveryCoverage::Complete);
}

/// The bulk-provider store's errors go through the client error mapping:
/// the operation is named, the SDK and provider detail stay in the log, and
/// nothing is rendered with Rust `Debug` syntax.
#[tokio::test]
async fn bulk_provider_store_errors_carry_the_fixed_text_not_the_client_detail() {
    use crate::core::BulkProviderStore;

    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");
    let prefix = backend
        .tenant_location(&tenant)
        .unwrap()
        .keyspace
        .bulk_provider_prefix();
    mock.fail_lists_at(
        &prefix,
        S3ClientError::Unavailable(
            "connection failed: DispatchFailure { 127.0.0.1:59759 ConnectionRefused }".to_string(),
        ),
    );
    let err = backend
        .list_provider_submissions(&tenant)
        .await
        .expect_err("the list fails")
        .to_string();
    assert!(err.contains("list provider submissions"), "{err}");
    assert!(!err.contains("DispatchFailure"), "{err}");
    assert!(!err.contains("127.0.0.1"), "{err}");
    assert!(!err.contains("Backend("), "{err}");
}

/// A failed delimiter page or a failed probe fails the call: never an empty
/// or partial success.
#[tokio::test]
async fn discover_tenants_propagates_list_errors() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    for id in ["tenant-a", "tenant-b", "tenant-c"] {
        create_patient(&backend, id, "p1").await;
    }

    mock.fail_lists_at(
        "tenant-b/resources/",
        S3ClientError::Unavailable("access denied: AccessDenied".to_string()),
    );
    let err = backend
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .expect_err("a failed probe is a discovery error");
    assert!(
        matches!(err, StorageError::Backend(BackendError::Unavailable { .. })),
        "{err:?}"
    );

    mock.fail_lists_at(
        "",
        S3ClientError::Unavailable("connection failed".to_string()),
    );
    let err = backend
        .discover_tenants(&budget(5, None))
        .await
        .expect_err("a failed delimiter page is a discovery error");
    assert!(
        matches!(err, StorageError::Backend(BackendError::Unavailable { .. })),
        "{err:?}"
    );

    // A missing bucket is an error too, never an empty store.
    let missing = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&[])));
    assert!(
        missing
            .discover_tenants(&DiscoveryRequest::default())
            .await
            .is_err()
    );
}

/// Known identity limits (pre-existing, shared with `count_by_tenant`; see
/// `discover_tenant_groups`): ids are the raw top-level key segment.
///
/// - A hierarchical tenant `acme/research` stores under
///   `acme/research/resources/`, which the probe of `acme/resources/` cannot
///   see: it is never discovered on its own, and its parent group only when
///   the parent holds data itself.
/// - An id the keyspace escapes is reported as its stored segment, not
///   decoded: `/acme` as `%2Facme`, `acme/resources` as `acme%2Fresources`.
///
/// Discovery must lose nothing `count_by_tenant` finds.
#[tokio::test]
async fn discover_tenants_documents_nested_and_escaped_identity_limits() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);

    create_patient(&backend, "acme/research", "p1").await;
    let discovery = backend
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .unwrap();
    assert!(
        discovery.tenants.is_empty(),
        "limit: a nested tenant with data only under its own prefix is not \
         discovered ({:?})",
        discovery.tenants
    );
    assert!(backend.count_by_tenant().await.unwrap().is_empty());

    create_patient(&backend, "acme", "p1").await;
    create_patient(&backend, "/acme", "p1").await;
    create_patient(&backend, "acme/resources", "p1").await;
    let discovery = backend
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .unwrap();
    // Key order: `%` and then `acme%` sort before `acme/`.
    assert_eq!(
        discovered_ids(&discovery),
        vec!["%2Facme", "acme%2Fresources", "acme"],
        "escaped ids surface as their stored segment; `acme/research` is \
         still only visible through `acme`"
    );

    let mut counted: Vec<String> = backend
        .count_by_tenant()
        .await
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    counted.sort();
    let mut discovered = discovered_ids(&discovery);
    discovered.sort();
    assert_eq!(counted, discovered, "no new identity loss");
}

/// An `S3Api` implementor that keeps the trait's default
/// `list_common_prefixes_page`, delegating everything else to the mock.
struct DefaultPageClient(Arc<MockS3Client>);

#[async_trait]
impl S3Api for DefaultPageClient {
    async fn head_bucket(&self, bucket: &str) -> Result<(), S3ClientError> {
        self.0.head_bucket(bucket).await
    }
    async fn head_object(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Option<ObjectMetadata>, S3ClientError> {
        self.0.head_object(bucket, key).await
    }
    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
    ) -> Result<Option<ObjectData>, S3ClientError> {
        self.0.get_object(bucket, key).await
    }
    async fn put_object(
        &self,
        bucket: &str,
        key: &str,
        body: Vec<u8>,
        content_type: Option<&str>,
        if_match: Option<&str>,
        if_none_match: Option<&str>,
    ) -> Result<ObjectMetadata, S3ClientError> {
        self.0
            .put_object(bucket, key, body, content_type, if_match, if_none_match)
            .await
    }
    async fn delete_object(&self, bucket: &str, key: &str) -> Result<(), S3ClientError> {
        self.0.delete_object(bucket, key).await
    }
    async fn list_objects(
        &self,
        bucket: &str,
        prefix: &str,
        continuation: Option<&str>,
        max_keys: Option<i32>,
    ) -> Result<ListObjectsResult, S3ClientError> {
        self.0
            .list_objects(bucket, prefix, continuation, max_keys)
            .await
    }
    async fn list_common_prefixes(
        &self,
        bucket: &str,
        prefix: &str,
        delimiter: &str,
    ) -> Result<Vec<String>, S3ClientError> {
        self.0.list_common_prefixes(bucket, prefix, delimiter).await
    }
}

/// The default `list_common_prefixes_page` body (kept for implementors that
/// predate it) pages exactly like a native single-request listing, and a
/// backend over such a client discovers the same tenants.
#[tokio::test]
async fn default_delimited_page_matches_the_native_listing() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    mock.seed_keys(
        "test-bucket",
        [
            "root/a.json",
            "root/b/x.json",
            "root/b/y/z.json",
            "root/c.json",
            "root/d/x.json",
            "root/e.json",
            "elsewhere/f/x.json",
        ],
    );
    let default = DefaultPageClient(mock.clone());

    for (start_after, max_keys) in [
        (None, None),
        (None, Some(2)),
        (Some("root/b0"), Some(2)),
        (Some("root/c.json"), Some(1)),
        (Some("root/e.json"), None),
    ] {
        let native = mock
            .list_common_prefixes_page("test-bucket", "root/", "/", start_after, max_keys)
            .await
            .unwrap();
        let emulated = default
            .list_common_prefixes_page("test-bucket", "root/", "/", start_after, max_keys)
            .await
            .unwrap();
        let keys = |page: &DelimitedListPage| {
            (
                page.common_prefixes.clone(),
                page.items.iter().map(|i| i.key.clone()).collect::<Vec<_>>(),
                page.is_truncated,
            )
        };
        assert_eq!(
            keys(&emulated),
            keys(&native),
            "start_after={start_after:?} max_keys={max_keys:?}"
        );
    }

    let seeded = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    for id in ["tenant-a", "tenant-b"] {
        seeded.seed_keys("test-bucket", tenant_resource_keys(&format!("{id}/"), 2));
    }
    let config = S3BackendConfig {
        tenancy_mode: S3TenancyMode::PrefixPerTenant {
            bucket: "test-bucket".to_string(),
        },
        validate_buckets_on_startup: false,
        ..Default::default()
    };
    let backend =
        S3Backend::with_client(config, Arc::new(DefaultPageClient(seeded))).expect("backend");
    let discovery = backend.discover_tenants(&budget(2, None)).await.unwrap();
    assert_eq!(discovered_ids(&discovery), vec!["tenant-a"]);
    let DiscoveryCoverage::Partial { resume } = discovery.coverage else {
        panic!("expected partial");
    };
    let rest = backend.discover_tenants(&budget(2, resume)).await.unwrap();
    assert_eq!(discovered_ids(&rest), vec!["tenant-b"]);
}

/// D24: the registry read lists direct children only, so a large legacy
/// tenant named `tenants` costs it no LIST of that tenant's data, while the
/// #271 guarantees (no phantom rows, corrupt records skipped) still hold.
#[tokio::test]
async fn list_tenants_does_not_list_a_tenant_named_tenants() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    // 2,500 resources = 10,000 objects under `tenants/`.
    mock.seed_keys("test-bucket", tenant_resource_keys("tenants/", 2_500));
    mock.seed_keys("test-bucket", ["tenants/not-a-record.json"]);
    let backend = make_prefix_backend(mock.clone());
    let acme = backend.register_tenant("acme", None).await.unwrap();

    let before = mock.recorded_lists().len();
    let listed = backend.list_tenants().await.unwrap();
    assert_eq!(listed, vec![acme]);
    let lists = lists_since(&mock, before);
    assert_eq!(
        lists,
        vec![RecordedList {
            prefix: "tenants/".to_string(),
            delimiter: Some("/".to_string()),
            start_after: None,
            max_keys: Some(1000),
        }],
        "one delimited page, not a walk of the hostile tenant's 10,000 objects"
    );
}

/// The registry read pages past 1,000 direct children.
#[tokio::test]
async fn list_tenants_pages_through_more_than_1000_records() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    for i in 0..1_005 {
        backend
            .register_tenant(&format!("t{i:04}"), None)
            .await
            .unwrap();
    }
    // Nested data under the registry prefix sorts between the records.
    mock.seed_keys("test-bucket", tenant_resource_keys("tenants/", 1));

    let before = mock.recorded_lists().len();
    let listed = backend.list_tenants().await.unwrap();
    assert_eq!(listed.len(), 1_005);
    let lists = lists_since(&mock, before);
    assert_eq!(lists.len(), 2);
    assert!(lists[1].start_after.is_some());
}

// ---------------------------------------------------------------------------
// Issue #1912 — tenant-scoped existence probe
// ---------------------------------------------------------------------------

/// #1912: `tenant_has_resources` is one `MaxKeys=1` LIST under the tenant's
/// own `resources/` prefix — no GETs, no cross-tenant enumeration — and
/// answers as `count_by_tenant` did, delete tombstones included.
#[tokio::test]
async fn tenant_has_resources_is_one_max_keys_1_list_of_the_tenant_prefix() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());

    // Plenty of other tenants' data: the probe must not walk any of it.
    for other in ["other-1", "other-2", "tenant-a-x"] {
        for i in 0..3 {
            backend
                .create(
                    &tenant(other),
                    "Patient",
                    json!({"resourceType":"Patient","id":format!("p{i}")}),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
    }
    create_patient(&backend, "tenant-a", "p1").await;

    let (lists, gets) = (mock.list_count(), mock.get_count());
    let recorded = mock.recorded_lists().len();
    assert!(
        backend
            .tenant_has_resources(&tenant("tenant-a"))
            .await
            .unwrap()
    );
    assert_eq!(mock.list_count() - lists, 1, "exactly one LIST");
    assert_eq!(mock.get_count() - gets, 0, "no per-object GETs");
    assert_eq!(
        lists_since(&mock, recorded),
        vec![RecordedList {
            prefix: "tenant-a/resources/".to_string(),
            delimiter: None,
            start_after: None,
            max_keys: Some(1),
        }],
        "a MaxKeys=1 LIST under the tenant's own resources prefix"
    );

    // A delete tombstone is still purgeable data, as in `count_by_tenant`.
    backend
        .create(
            &tenant("tomb"),
            "Observation",
            json!({"resourceType":"Observation","id":"o1"}),
            FhirVersion::default(),
        )
        .await
        .unwrap();
    backend
        .delete(&tenant("tomb"), "Observation", "o1")
        .await
        .unwrap();
    assert!(backend.tenant_has_resources(&tenant("tomb")).await.unwrap());

    // Registered but empty, never seen, and purged: no data.
    backend.register_tenant("tenant-c", None).await.unwrap();
    assert!(
        !backend
            .tenant_has_resources(&tenant("tenant-c"))
            .await
            .unwrap()
    );
    assert!(
        !backend
            .tenant_has_resources(&tenant("ghost"))
            .await
            .unwrap()
    );
    backend.purge_tenant_data("tomb").await.unwrap();
    assert!(!backend.tenant_has_resources(&tenant("tomb")).await.unwrap());

    // Every answer above matches the cross-tenant aggregate's.
    let counts: HashMap<String, u64> = backend
        .count_by_tenant()
        .await
        .unwrap()
        .into_iter()
        .collect();
    for (id, expected) in [
        ("tenant-a", true),
        ("tenant-c", false),
        ("ghost", false),
        ("tomb", false),
    ] {
        assert_eq!(counts.get(id).is_some_and(|n| *n > 0), expected, "{id}");
    }
}

/// #1912 on #1672's probe: an empty but truncated page (S3 over a run of
/// delete markers on a versioned bucket) proves nothing, so the tenant probe
/// follows the token until a key appears or the listing ends — the same
/// answer `discover_tenants` gives for that tenant.
#[tokio::test]
async fn tenant_has_resources_follows_an_empty_truncated_probe() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    mock.seed_keys("test-bucket", tenant_resource_keys("t2/", 1));
    // Only history left under `gone/`: no resource objects.
    mock.seed_keys(
        "test-bucket",
        ["gone/history/system/1700000000000_Patient_p1_1.json"],
    );
    mock.empty_truncated_pages_at("t2/resources/", 3);
    mock.empty_truncated_pages_at("gone/resources/", 2);
    let backend = make_prefix_backend(mock.clone());

    let before = mock.recorded_lists().len();
    assert!(backend.tenant_has_resources(&tenant("t2")).await.unwrap());
    assert!(!backend.tenant_has_resources(&tenant("gone")).await.unwrap());
    let lists = lists_since(&mock, before);
    let probes_of = |prefix: &str| lists.iter().filter(|l| l.prefix == prefix).count();
    assert_eq!(probes_of("t2/resources/"), 4, "3 empty pages, then the key");
    assert_eq!(
        probes_of("gone/resources/"),
        3,
        "2 empty pages, then the end"
    );
    assert!(
        lists.iter().all(|l| l.max_keys == Some(1)),
        "every probe page is bounded to one key"
    );

    let discovery = backend
        .discover_tenants(&DiscoveryRequest::default())
        .await
        .unwrap();
    assert_eq!(discovered_ids(&discovery), vec!["t2"]);
}

/// #1912: bucket-per-tenant mode discovers no tenants through
/// `count_by_tenant`, so the tenant-scoped probe answers `false` there too —
/// the admin `DELETE` keeps its old answer — without touching S3.
#[tokio::test]
async fn tenant_has_resources_in_bucket_per_tenant_mode_matches_its_empty_discovery() {
    let mock = Arc::new(MockS3Client::with_buckets(&[
        "bucket-a",
        "bucket-b",
        "system-bucket",
    ]));
    let backend = make_bucket_backend(mock.clone());
    create_patient(&backend, "tenant-a", "p1").await;
    assert!(backend.count_by_tenant().await.unwrap().is_empty());

    let lists = mock.list_count();
    assert!(
        !backend
            .tenant_has_resources(&tenant("tenant-a"))
            .await
            .unwrap()
    );
    assert!(
        !backend
            .tenant_has_resources(&tenant("unmapped"))
            .await
            .unwrap()
    );
    assert_eq!(
        mock.list_count(),
        lists,
        "no LIST in bucket-per-tenant mode"
    );
}

// ── Tenancy capability declaration (issue #369) ──────────────────────────────
//
// S3 is the one backend whose tenant-placement topology is a property of the
// *instance* rather than of the backend type, so these assert the composition
// `capabilities(&self)` performs — the mode-parameterised list is covered
// separately, without a client, in `tests/backend_capability_contract.rs`.

/// `PrefixPerTenant` shares one bucket across tenants, so it declares
/// `SharedSchema` and must not claim the physical isolation it does not have.
#[test]
fn prefix_per_tenant_instance_declares_shared_schema_only() {
    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));

    assert!(backend.supports(BackendCapability::SharedSchema));
    assert!(!backend.supports(BackendCapability::DatabasePerTenant));
    assert!(!backend.supports(BackendCapability::SchemaPerTenant));

    let declared = backend.capabilities();
    assert!(declared.contains(&BackendCapability::SharedSchema));
    assert!(!declared.contains(&BackendCapability::DatabasePerTenant));
}

/// `BucketPerTenant` gives each tenant a dedicated bucket, so it declares
/// `DatabasePerTenant` — and must not *also* claim `SharedSchema` merely
/// because a `default_system_bucket` exists for cross-tenant state.
#[test]
fn bucket_per_tenant_instance_declares_database_per_tenant_only() {
    let backend = make_bucket_backend(Arc::new(MockS3Client::with_buckets(&[
        "bucket-a",
        "bucket-b",
        "system-bucket",
    ])));

    assert!(backend.supports(BackendCapability::DatabasePerTenant));
    assert!(!backend.supports(BackendCapability::SharedSchema));
    assert!(!backend.supports(BackendCapability::SchemaPerTenant));

    let declared = backend.capabilities();
    assert!(declared.contains(&BackendCapability::DatabasePerTenant));
    assert!(!declared.contains(&BackendCapability::SharedSchema));
}

/// S3 does not search: `supports_search()` is `false`, is its declared
/// `BasicSearch` (absent) in both tenancy modes, and agrees with what `search`
/// and `search_count` do for a type S3 does not list by scan. `/metadata`
/// advertises `search-type` from that answer (#514).
#[tokio::test]
async fn supports_search_is_false_and_search_refuses() {
    use crate::core::SearchProvider;
    use crate::types::SearchQuery;

    let prefix = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    let bucket = make_bucket_backend(Arc::new(MockS3Client::with_buckets(&[
        "bucket-a",
        "bucket-b",
        "system-bucket",
    ])));

    for (label, backend) in [("prefix", &prefix), ("bucket", &bucket)] {
        assert!(!backend.supports_search(), "{label}");
        assert_eq!(
            backend.supports_search(),
            backend.supports(BackendCapability::BasicSearch),
            "{label}"
        );

        let query = SearchQuery::new("Patient");
        let refused =
            |capability: &str, result: Result<(), crate::error::StorageError>| match result {
                Err(crate::error::StorageError::Backend(
                    crate::error::BackendError::UnsupportedCapability { capability: c, .. },
                )) => assert_eq!(c, capability, "{label}"),
                other => {
                    panic!("{label} {capability}: expected UnsupportedCapability, got {other:?}")
                }
            };
        refused(
            "search",
            backend
                .search(&tenant("tenant-a"), &query)
                .await
                .map(|_| ()),
        );
        refused(
            "search_count",
            backend
                .search_count(&tenant("tenant-a"), &query)
                .await
                .map(|_| ()),
        );
    }
}

/// The behavioural warrant for the two declarations above: bucket-per-tenant
/// really does resolve distinct buckets, and prefix-per-tenant really does
/// share one bucket while separating tenants by key prefix.
#[test]
fn tenant_location_matches_the_declared_tenancy_topology() {
    let bucket_backend = make_bucket_backend(Arc::new(MockS3Client::with_buckets(&[
        "bucket-a",
        "bucket-b",
        "system-bucket",
    ])));
    let a = bucket_backend
        .tenant_location(&tenant("tenant-a"))
        .expect("tenant-a location");
    let b = bucket_backend
        .tenant_location(&tenant("tenant-b"))
        .expect("tenant-b location");
    assert_ne!(
        a.bucket, b.bucket,
        "BucketPerTenant must resolve a dedicated bucket per tenant"
    );

    let prefix_backend =
        make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    let a = prefix_backend
        .tenant_location(&tenant("tenant-a"))
        .expect("tenant-a location");
    let b = prefix_backend
        .tenant_location(&tenant("tenant-b"))
        .expect("tenant-b location");
    assert_eq!(
        a.bucket, b.bucket,
        "PrefixPerTenant must share one bucket across tenants"
    );
    assert_ne!(
        a.keyspace.resources_prefix(),
        b.keyspace.resources_prefix(),
        "PrefixPerTenant must separate tenants by key prefix"
    );
}

/// Conditional create is the one conditional interaction S3 serves —
/// identifier-scoped, by scan (#1435). Update, delete and patch still refuse,
/// and what the declaration says is what the methods do (#1384).
#[tokio::test]
async fn only_conditional_create_is_declared_and_served() {
    use crate::core::{ConditionalInteraction, ConditionalStorage, PatchFormat};

    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");
    let patient = json!({"resourceType": "Patient", "active": true});

    assert!(backend.supports_conditional(ConditionalInteraction::Create));
    for interaction in [
        ConditionalInteraction::Update,
        ConditionalInteraction::Delete,
        ConditionalInteraction::Patch,
    ] {
        assert!(!backend.supports_conditional(interaction), "{interaction}");
    }

    let refused = |capability: &str, err: crate::error::StorageError| match err {
        crate::error::StorageError::Backend(
            crate::error::BackendError::UnsupportedCapability { capability: c, .. },
        ) => assert_eq!(c, capability),
        other => panic!("{capability}: expected UnsupportedCapability, got {other:?}"),
    };
    refused(
        "conditional_update",
        backend
            .conditional_update(
                &tenant,
                "Patient",
                patient,
                "active=true",
                true,
                FhirVersion::R4,
                &crate::core::EntityTagPrecondition::Absent,
            )
            .await
            .unwrap_err(),
    );
    refused(
        "conditional_delete",
        backend
            .conditional_delete(
                &tenant,
                "Patient",
                "active=true",
                &crate::core::EntityTagPrecondition::Absent,
            )
            .await
            .unwrap_err(),
    );
    refused(
        "conditional_patch",
        backend
            .conditional_patch(
                &tenant,
                "Patient",
                "active=true",
                &PatchFormat::MergePatch(json!({"active": false})),
                &crate::core::EntityTagPrecondition::Absent,
            )
            .await
            .unwrap_err(),
    );
}

fn mrn_patient(value: &str) -> Value {
    json!({
        "resourceType": "Patient",
        "identifier": [{"system": "http://example.org/mrn", "value": value}],
        "active": true
    })
}

/// The bulk-load idempotency case: the first `If-None-Exist` on an identifier
/// creates, every later one answers the resource it created, and the
/// criteria are read as token search reads them.
#[tokio::test]
async fn conditional_create_by_identifier_creates_once_and_then_matches() {
    use crate::core::{ConditionalCreateResult, ConditionalStorage};

    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");
    let criteria = "identifier=http%3A%2F%2Fexample.org%2Fmrn%7C123";

    let created = match backend
        .conditional_create(
            &tenant,
            "Patient",
            mrn_patient("123"),
            criteria,
            FhirVersion::R4,
        )
        .await
        .unwrap()
    {
        ConditionalCreateResult::Created(stored) => stored,
        other => panic!("expected Created, got {other:?}"),
    };

    for again in [criteria, "identifier=123", "identifier=999,123"] {
        match backend
            .conditional_create(
                &tenant,
                "Patient",
                mrn_patient("123"),
                again,
                FhirVersion::R4,
            )
            .await
            .unwrap()
        {
            ConditionalCreateResult::Exists(stored) => {
                assert_eq!(stored.id(), created.id(), "{again}")
            }
            other => panic!("{again}: expected Exists, got {other:?}"),
        }
    }

    // A different system, or "no system", is a different identifier.
    for elsewhere in ["identifier=http://other|123", "identifier=|123"] {
        assert!(
            matches!(
                backend
                    .conditional_create(
                        &tenant,
                        "Patient",
                        mrn_patient("123"),
                        elsewhere,
                        FhirVersion::R4,
                    )
                    .await
                    .unwrap(),
                ConditionalCreateResult::Created(_)
            ),
            "{elsewhere}"
        );
    }
}

/// Two live resources under one identifier are the 412 the client gets; a
/// deleted one no longer counts.
#[tokio::test]
async fn conditional_create_reports_multiple_matches_and_ignores_deleted_ones() {
    use crate::core::{ConditionalCreateResult, ConditionalStorage};

    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");
    let first = backend
        .create(&tenant, "Patient", mrn_patient("dup"), FhirVersion::R4)
        .await
        .unwrap();
    let second = backend
        .create(&tenant, "Patient", mrn_patient("dup"), FhirVersion::R4)
        .await
        .unwrap();
    let criteria = "identifier=dup";

    assert!(matches!(
        backend
            .conditional_create(
                &tenant,
                "Patient",
                mrn_patient("dup"),
                criteria,
                FhirVersion::R4
            )
            .await
            .unwrap(),
        ConditionalCreateResult::MultipleMatches(2)
    ));

    backend
        .delete(&tenant, "Patient", first.id())
        .await
        .unwrap();
    match backend
        .conditional_create(
            &tenant,
            "Patient",
            mrn_patient("dup"),
            criteria,
            FhirVersion::R4,
        )
        .await
        .unwrap()
    {
        ConditionalCreateResult::Exists(stored) => assert_eq!(stored.id(), second.id()),
        other => panic!("expected Exists, got {other:?}"),
    }

    backend
        .delete(&tenant, "Patient", second.id())
        .await
        .unwrap();
    assert!(matches!(
        backend
            .conditional_create(
                &tenant,
                "Patient",
                mrn_patient("dup"),
                criteria,
                FhirVersion::R4
            )
            .await
            .unwrap(),
        ConditionalCreateResult::Created(_)
    ));
}

/// `_id` criteria read the objects they name, and an `identifier` beside
/// them still has to hold.
#[tokio::test]
async fn conditional_create_by_id_reads_the_named_objects() {
    use crate::core::{ConditionalCreateResult, ConditionalStorage};

    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");
    let existing = backend
        .create(&tenant, "Patient", mrn_patient("1"), FhirVersion::R4)
        .await
        .unwrap();

    let by_id = format!("_id={}", existing.id());
    match backend
        .conditional_create(
            &tenant,
            "Patient",
            mrn_patient("1"),
            &by_id,
            FhirVersion::R4,
        )
        .await
        .unwrap()
    {
        ConditionalCreateResult::Exists(stored) => assert_eq!(stored.id(), existing.id()),
        other => panic!("expected Exists, got {other:?}"),
    }

    assert!(matches!(
        backend
            .conditional_create(
                &tenant,
                "Patient",
                mrn_patient("1"),
                "_id=absent",
                FhirVersion::R4
            )
            .await
            .unwrap(),
        ConditionalCreateResult::Created(_)
    ));
    let with_other_identifier = format!("_id={}&identifier=other", existing.id());
    assert!(matches!(
        backend
            .conditional_create(
                &tenant,
                "Patient",
                mrn_patient("1"),
                &with_other_identifier,
                FhirVersion::R4,
            )
            .await
            .unwrap(),
        ConditionalCreateResult::Created(_)
    ));
}

/// A criterion the scan cannot evaluate is refused before anything is read or
/// written, and so are criteria that only shape a response: they leave nothing
/// to match on, and the create would go ahead unconditionally (#1542).
#[tokio::test]
async fn conditional_create_refuses_criteria_a_scan_cannot_evaluate() {
    use crate::core::ConditionalStorage;

    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(Arc::clone(&mock));
    let tenant = tenant("tenant-a");
    let puts_before = mock.put_count();

    // `_format=json` alone leaves nothing to match on (#1542).
    for criteria in [
        "active=true",
        "identifier:exact=1",
        "identifier=",
        "_format=json",
    ] {
        let err = backend
            .conditional_create(
                &tenant,
                "Patient",
                mrn_patient("1"),
                criteria,
                FhirVersion::R4,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, crate::error::StorageError::Search(_)),
            "{criteria}: {err:?}"
        );
    }
    assert_eq!(
        mock.put_count(),
        puts_before,
        "a refused create writes nothing"
    );
}

/// A transaction bundle must be refused outright, and refused *before* any
/// object is written.
///
/// S3 has no atomic multi-object operation, and the compensation log cannot
/// stand in for one: the HTTP `TimeoutLayer` drops the request future, so
/// cancellation skips every error branch that would trigger a rollback, and the
/// compensation list is only populated after all writes resolve — empty at the
/// moment it would be needed. In production that left 466 of 473 entries
/// durably committed while the client was told the transaction failed (#489).
///
/// The `count` assertion is the point of the test: a refusal that still wrote
/// something would reproduce the original defect in miniature.
#[tokio::test]
async fn transaction_bundle_is_refused_without_writing_anything() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");

    assert!(
        !backend.supports_atomic_transactions(),
        "S3 must not claim atomicity it cannot provide"
    );

    let entries = vec![
        BundleEntry {
            method: BundleMethod::Post,
            url: "Patient".to_string(),
            resource: Some(json!({"resourceType": "Patient", "active": true})),
            full_url: Some("urn:uuid:11111111-1111-1111-1111-111111111111".to_string()),
            ..Default::default()
        },
        BundleEntry {
            method: BundleMethod::Post,
            url: "Observation".to_string(),
            resource: Some(json!({"resourceType": "Observation", "status": "final"})),
            full_url: Some("urn:uuid:22222222-2222-2222-2222-222222222222".to_string()),
            ..Default::default()
        },
    ];

    let err = backend
        .process_transaction(&tenant, entries, FhirVersion::default())
        .await
        .expect_err("transaction must be refused");

    match err {
        TransactionError::AtomicityUnsupported { backend_name } => {
            assert_eq!(backend_name, "s3");
        }
        other => panic!("expected AtomicityUnsupported, got {other:?}"),
    }

    for resource_type in ["Patient", "Observation"] {
        assert_eq!(
            backend.count(&tenant, Some(resource_type)).await.unwrap(),
            0,
            "{resource_type}: refusal must happen before any write"
        );
    }
}

// ===========================================================================
// HTTP 409 ConditionalRequestConflict (#2047)
//
// AWS answers a conditional write that collides with another conditional write
// in flight on the same key with a 409, not a 412. It is transient and says
// nothing about the stored state, so it must never be reported as a lost
// precondition (AlreadyExists / VersionConflict).
// ===========================================================================

#[test]
fn conditional_conflict_maps_to_unavailable_not_query_error() {
    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    match backend.map_client_error(S3ClientError::ConditionalConflict("busy".to_string())) {
        StorageError::Backend(BackendError::Unavailable { message, .. }) => {
            assert_eq!(message, crate::error::OBJECT_STORE_CONFLICT_TEXT);
            assert!(!message.contains("busy"), "message was: {message}");
        }
        other => panic!("expected Unavailable (503), got {other:?}"),
    }
}

/// Every arm of `map_client_error` whose detail is the SDK's or the
/// provider's answers its fixed sentence, as a 503, and none of the detail.
#[test]
fn map_client_error_keeps_the_client_detail_out_of_the_message() {
    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    let detail = "PutObject s3://hfs-prod-phi/default/x.json: 10.0.3.7:9000 said no";
    let cases = [
        (
            S3ClientError::BucketNotFound(detail.to_string()),
            crate::error::OBJECT_STORE_BUCKET_TEXT,
        ),
        (
            S3ClientError::ConditionalConflict(detail.to_string()),
            crate::error::OBJECT_STORE_CONFLICT_TEXT,
        ),
        (
            S3ClientError::Throttled(detail.to_string()),
            crate::error::OBJECT_STORE_THROTTLED_TEXT,
        ),
        (
            S3ClientError::Unavailable(detail.to_string()),
            crate::error::OBJECT_STORE_UNAVAILABLE_TEXT,
        ),
        (
            S3ClientError::AccessDenied(detail.to_string()),
            crate::error::OBJECT_STORE_ACCESS_TEXT,
        ),
    ];
    for (error, text) in cases {
        match backend.map_client_error(error.clone()) {
            StorageError::Backend(BackendError::Unavailable { message, .. }) => {
                assert_eq!(message, text, "for {error:?}");
            }
            other => panic!("expected Unavailable for {error:?}, got {other:?}"),
        }
    }
}

/// Refused credentials are not "could not be reached": S3 answered.
#[test]
fn access_denied_does_not_claim_the_store_is_unreachable() {
    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    let error = S3ClientError::AccessDenied("access denied: ExpiredToken".to_string());
    let text = backend.map_client_error(error).to_string();
    assert!(text.contains("refused the server's credentials"), "{text}");
    assert!(!text.contains("could not be reached"), "{text}");
    assert!(!text.contains("ExpiredToken"), "{text}");
}

/// An invalid bucket name or argument is a fault in a request the server
/// built, not in the client's: a backend fault (500), whose text, which can
/// quote the bucket or key, is logged rather than sent.
#[test]
fn invalid_input_is_a_backend_fault_not_a_validation_error() {
    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    let error = S3ClientError::InvalidInput("Bucket name hfs-prod-phi is not valid".to_string());
    let mapped = backend.map_client_error(error);
    match &mapped {
        StorageError::Backend(BackendError::Internal { message, .. }) => {
            assert!(
                message.contains("hfs-prod-phi"),
                "the log keeps the detail: {message}"
            );
        }
        other => panic!("expected an internal backend error (500), got {other:?}"),
    }
    let record = S3Backend::bulk_submit_operation_outcome(&mapped);
    let record = record.to_string();
    assert!(record.contains("\"exception\""), "{record}");
    assert!(!record.contains("hfs-prod-phi"), "{record}");
}

/// The constructor's bucket check is the process's exit message: it names the
/// bucket and keeps the client detail, so the cause survives a log level that
/// drops `warn`.
#[test]
fn a_startup_bucket_failure_names_the_bucket_and_keeps_the_detail() {
    let error = S3ClientError::Unavailable(
        "HeadBucket s3://hfs-prod-phi: connection failed: ConnectionRefused".to_string(),
    );
    match S3Backend::startup_error("hfs-prod-phi", error) {
        StorageError::Backend(BackendError::Unavailable { message, .. }) => {
            assert!(message.contains("hfs-prod-phi"), "{message}");
            assert!(message.contains("ConnectionRefused"), "{message}");
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
}

/// A per-entry failure record is served to the submitter: a backend fault
/// keeps its text in the log, a transient one keeps its fixed sentence.
#[test]
fn a_bulk_submit_entry_record_does_not_carry_backend_fault_text() {
    let fault = StorageError::Backend(BackendError::Internal {
        backend_name: "s3".to_string(),
        message: "S3 error (HTTP 500, code=InternalError): node 10.0.3.7 is unwell".to_string(),
        source: None,
    });
    let outcome = S3Backend::bulk_submit_operation_outcome(&fault);
    assert_eq!(outcome["issue"][0]["code"], "exception");
    assert_eq!(
        outcome["issue"][0]["diagnostics"],
        super::bulk_submit::ENTRY_BACKEND_FAULT_TEXT
    );

    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    let transient = backend.map_client_error(S3ClientError::Unavailable(
        "10.0.3.7:9000 refused".to_string(),
    ));
    let outcome = S3Backend::bulk_submit_operation_outcome(&transient);
    assert_eq!(outcome["issue"][0]["code"], "transient");
    let diagnostics = outcome["issue"][0]["diagnostics"].as_str().unwrap();
    assert!(
        diagnostics.contains(crate::error::OBJECT_STORE_UNAVAILABLE_TEXT),
        "{diagnostics}"
    );
    assert!(!diagnostics.contains("10.0.3.7"), "{diagnostics}");
}

/// A 409 on a resource write is a retryable 503, not a conflict: the resource
/// paths turn `PreconditionFailed` into `AlreadyExists`/`VersionConflict`, and
/// a 409 must never be reported as one (nothing is known about stored state).
#[tokio::test]
async fn a_409_on_a_resource_write_is_unavailable_not_a_conflict() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let t = tenant("tenant-a");
    create_patient(&backend, "tenant-a", "p1").await;

    // The current pointer, whichever key layout the backend writes.
    let current_keys: Vec<String> = mock
        .keys("test-bucket")
        .into_iter()
        .filter(|k| k.contains("/resources/Patient/") && k.ends_with("/p1/current.json"))
        .collect();
    assert_eq!(current_keys.len(), 1, "keys were: {current_keys:?}");
    let current_key = &current_keys[0];

    let read = backend
        .read(&t, "Patient", "p1")
        .await
        .expect("read")
        .expect("p1 exists");

    mock.conflict_puts_at(current_key, 1);
    let err = backend
        .update(
            &t,
            &read,
            json!({"resourceType":"Patient","id":"p1","active":false}),
        )
        .await
        .expect_err("a 409 must fail the update");
    assert!(
        matches!(err, StorageError::Backend(BackendError::Unavailable { .. })),
        "an update meeting a 409 must be Unavailable, not a version conflict: {err:?}"
    );

    mock.conflict_puts_at(current_key, 1);
    let err = backend
        .delete(&t, "Patient", "p1")
        .await
        .expect_err("a 409 must fail the delete");
    assert!(
        matches!(err, StorageError::Backend(BackendError::Unavailable { .. })),
        "a delete meeting a 409 must be Unavailable, not an optimistic-lock failure: {err:?}"
    );

    // Neither refused write landed.
    let after = backend
        .read(&t, "Patient", "p1")
        .await
        .expect("read")
        .expect("p1 still exists");
    assert_eq!(after.version_id(), "1");
}

// ===========================================================================
// $bulk-submit job store
//
// S3 hosts the REST worker's job state itself — leases compare-and-swapped
// against the manifest object's ETag, plus a cross-tenant index for the three
// lookups that have no tenant in hand. These exercise that layer against the
// mock client, whose conditional `put_object` enforces real precondition
// semantics.
// ===========================================================================

mod bulk_submit_worker {
    use super::*;

    mod release_contract {
        use crate as persistence;
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/bulk_submit/release_contract.rs"
        ));
    }

    // S3 settles a synchronous ingest inside the call, so the contract's
    // unleased-processing half does not apply here.
    #[allow(dead_code)]
    mod claim_contract {
        use crate as persistence;
        include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/bulk_submit/claim_contract.rs"
        ));
    }

    /// See `claim_contract::a_tenant_with_work_in_flight_waits_behind_the_others`
    /// (#2760, #2770).
    #[tokio::test]
    async fn a_tenant_with_work_in_flight_waits_behind_the_others() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        claim_contract::a_tenant_with_work_in_flight_waits_behind_the_others(
            &backend,
            &tenant("claim-fairness-busy"),
            &tenant("claim-fairness-other"),
        )
        .await;
    }

    /// See `release_contract::release_requeues_and_fences_out_a_zombie` (#1531).
    #[tokio::test]
    async fn release_requeues_and_fences_out_a_zombie() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        release_contract::release_requeues_and_fences_out_a_zombie(&backend, &tenant("tenant-a"))
            .await;
    }

    /// See `release_contract::release_after_abort_is_a_no_op` (#1531).
    #[tokio::test]
    async fn release_after_abort_is_a_no_op() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        release_contract::release_after_abort_is_a_no_op(&backend, &tenant("tenant-a")).await;
    }

    use std::time::Duration;

    use crate::core::bulk_export_worker::LeaseError;
    use crate::core::bulk_export_worker::WorkerId;
    use crate::core::bulk_submit::{ManifestStatus, SubmissionManifest};
    use crate::core::bulk_submit_worker::{
        ManifestFetchParams, SubmitClaimStrategy, SubmitFileRecord, SubmitWorkerStorage,
    };

    fn lease_duration() -> Duration {
        Duration::from_secs(60)
    }

    /// Creates a submission with one fetchable manifest — the shape the REST
    /// kickoff handler produces.
    async fn seed(backend: &S3Backend, tenant_ctx: &TenantContext) -> (SubmissionId, String) {
        let id = SubmissionId::new("client-a", uuid::Uuid::new_v4().to_string());
        backend
            .create_submission(tenant_ctx, &id, None)
            .await
            .expect("create submission");
        let manifest = backend
            .add_manifest(
                tenant_ctx,
                &id,
                Some("https://provider.example/manifest.json"),
                None,
            )
            .await
            .expect("add manifest");
        (id, manifest.manifest_id)
    }

    /// Has a worker claim and finish the one pending manifest: a submission
    /// with a `pending` / `processing` manifest is live work, which the expiry
    /// sweep never lists or purges.
    async fn finish_pending_manifest(backend: &S3Backend) {
        let lease = backend
            .claim_next_manifest(&WorkerId::new("seed-worker"), lease_duration())
            .await
            .expect("claim")
            .expect("the seeded manifest is claimable");
        backend.finish_manifest(&lease).await.expect("finish");
    }

    /// A synchronous `process_entries` call holds its manifest in `processing`
    /// with no lease until it settles the terminal status on its way out. No
    /// worker may claim it in that window (#1530). The SQL and MongoDB suites
    /// pin the same rule through `tests/bulk_submit/claim_contract.rs`; S3 needs
    /// its own test because the window closes before the call returns.
    #[tokio::test]
    async fn an_unleased_processing_manifest_is_not_claimable() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let (id, in_flight) = seed(&backend, &t).await;
        let location = backend.tenant_location(&t).expect("location");
        backend
            .mutate_manifest_state(&location, &id, &in_flight, |state| {
                state.manifest.status = ManifestStatus::Processing;
            })
            .await
            .expect("mark processing");
        let queued = backend
            .add_manifest(&t, &id, Some("https://provider.example/queued.json"), None)
            .await
            .expect("add manifest")
            .manifest_id;

        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .expect("claim")
            .expect("the pending manifest queued behind it stays claimable");
        assert_eq!(lease.manifest_id, queued);
        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("worker-2"), lease_duration())
                .await
                .expect("claim")
                .is_none(),
            "a processing manifest with no lease must not be claimable"
        );
    }

    /// [`seed`], far enough from the previous one that arrival order is
    /// unambiguous.
    async fn seed_next(backend: &S3Backend, tenant_ctx: &TenantContext) -> (SubmissionId, String) {
        tokio::time::sleep(Duration::from_millis(3)).await;
        seed(backend, tenant_ctx).await
    }

    async fn claim(
        backend: &S3Backend,
        worker: &str,
        lease: Duration,
    ) -> Option<crate::core::bulk_submit_worker::ManifestLease> {
        backend
            .claim_next_manifest(&WorkerId::new(worker), lease)
            .await
            .expect("claim")
    }

    /// Keys of the worker-index objects under `namespace`.
    fn index_keys(mock: &MockS3Client, namespace: &str) -> Vec<String> {
        let fragment = format!("_system.bulk-submit/{namespace}/");
        mock.keys("test-bucket")
            .into_iter()
            .filter(|key| key.contains(&fragment))
            .collect()
    }

    /// Workers polling at the same instant all read "nobody is busy". The one
    /// that loses the swap must take that tenant for busy rather than move on
    /// to the tenant's next manifest (#2770).
    #[tokio::test]
    async fn losing_the_claim_swap_marks_the_tenant_busy() {
        let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
        let backend = make_prefix_backend(mock.clone());
        let a = tenant("tenant-a");
        let b = tenant("tenant-b");
        let (first_id, first_manifest) = seed(&backend, &a).await;
        seed_next(&backend, &a).await;
        let (other_id, _) = seed_next(&backend, &b).await;

        let location = backend.tenant_location(&a).expect("location");
        let (mut state, _) = backend
            .load_manifest_for_cas(&location, &first_id, &first_manifest)
            .await
            .expect("load")
            .expect("manifest exists");
        state.manifest.status = ManifestStatus::Processing;
        state.worker_id = Some("worker-2".to_string());
        state.lease_expiry = Some(Utc::now() + chrono::Duration::seconds(60));
        state.fencing_token += 1;
        let key = location.keyspace.submit_manifest_key(
            &first_id.submitter,
            &first_id.submission_id,
            &first_manifest,
        );
        mock.steal_once(
            "test-bucket",
            &key,
            serde_json::to_vec(&state).expect("serialize"),
        );

        let lease = claim(&backend, "worker-1", lease_duration())
            .await
            .expect("the other tenant's manifest is claimable");
        assert_eq!(lease.submission_id, other_id);
    }

    /// A tenant is busy through any of its manifests, not only the oldest one
    /// queued, and stops being busy when the lease is given up (#2770).
    #[tokio::test]
    async fn a_lease_on_a_later_manifest_holds_its_tenant_back() {
        let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
        let backend = make_prefix_backend(mock.clone());
        let a = tenant("tenant-a");
        let b = tenant("tenant-b");
        let (older, _) = seed(&backend, &a).await;
        let (newer, _) = seed_next(&backend, &a).await;

        let first = claim(&backend, "worker-1", lease_duration())
            .await
            .expect("claimable");
        assert_eq!(first.submission_id, older);
        let second = claim(&backend, "worker-2", lease_duration())
            .await
            .expect("claimable");
        assert_eq!(second.submission_id, newer);
        assert_eq!(index_keys(&mock, "leases").len(), 2);
        assert!(
            SubmitClaimStrategy::release(&backend, first)
                .await
                .expect("release")
        );

        let (other, _) = seed_next(&backend, &b).await;
        let third = claim(&backend, "worker-1", lease_duration())
            .await
            .expect("claimable");
        assert_eq!(
            third.submission_id, other,
            "the released manifest is older, but its tenant still holds a lease"
        );

        backend.finish_manifest(&second).await.expect("finish");
        backend
            .fail_manifest(&third, "origin unreachable")
            .await
            .expect("fail");
        assert!(
            index_keys(&mock, "leases").is_empty(),
            "a settled or released lease leaves no marker"
        );
    }

    /// A lease whose marker was never written still holds its tenant back once
    /// the claim reads the leased manifest (#2770).
    #[tokio::test]
    async fn a_lease_without_a_marker_holds_its_tenant_back() {
        let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
        let backend = make_prefix_backend(mock.clone());
        let a = tenant("tenant-a");
        let b = tenant("tenant-b");
        seed(&backend, &a).await;
        seed_next(&backend, &a).await;
        let (other, _) = seed_next(&backend, &b).await;

        claim(&backend, "worker-1", lease_duration())
            .await
            .expect("claimable");
        for key in index_keys(&mock, "leases") {
            mock.delete_object("test-bucket", &key)
                .await
                .expect("delete marker");
        }
        let lease = claim(&backend, "worker-2", lease_duration())
            .await
            .expect("claimable");
        assert_eq!(lease.submission_id, other);
    }

    /// A crashed worker's lapsed lease does not hold its tenant back, and its
    /// marker goes once the manifest is claimed again (#2770).
    #[tokio::test]
    async fn a_lapsed_lease_does_not_hold_its_tenant_back() {
        let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
        let backend = make_prefix_backend(mock.clone());
        let (older, _) = seed(&backend, &tenant("tenant-a")).await;
        let (other, _) = seed_next(&backend, &tenant("tenant-b")).await;

        let lapsed = claim(&backend, "worker-1", Duration::from_millis(1))
            .await
            .expect("claimable");
        assert_eq!(lapsed.submission_id, older);
        tokio::time::sleep(Duration::from_millis(20)).await;

        let reclaimed = claim(&backend, "worker-2", lease_duration())
            .await
            .expect("claimable");
        assert_eq!(reclaimed.submission_id, older);
        let last = claim(&backend, "worker-2", lease_duration())
            .await
            .expect("claimable");
        assert_eq!(last.submission_id, other);
        assert_eq!(
            index_keys(&mock, "leases").len(),
            2,
            "one marker per live lease; the lapsed one's is gone"
        );
    }

    /// An abort settles a leased manifest without its worker, so its marker
    /// goes with the next claim, or with the purge of the submission (#2770).
    #[tokio::test]
    async fn an_aborted_lease_leaves_no_marker_behind() {
        let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
        let backend = make_prefix_backend(mock.clone());
        let t = tenant("tenant-a");

        let (swept, _) = seed(&backend, &t).await;
        claim(&backend, "worker-1", lease_duration())
            .await
            .expect("claimable");
        backend
            .abort_submission(&t, &swept, "provider cancelled")
            .await
            .expect("abort");
        let (purged, _) = seed_next(&backend, &t).await;
        claim(&backend, "worker-1", lease_duration())
            .await
            .expect("claimable");
        assert_eq!(index_keys(&mock, "leases").len(), 1);

        backend
            .abort_submission(&t, &purged, "provider cancelled")
            .await
            .expect("abort");
        let later = Utc::now() + chrono::Duration::seconds(1);
        for id in [&swept, &purged] {
            assert!(
                backend
                    .purge_submission(&t, id, later)
                    .await
                    .expect("purge")
            );
        }
        assert!(
            leftover_objects(&mock).is_empty(),
            "{:?}",
            leftover_objects(&mock)
        );
    }

    /// Queue entries written before the queue was keyed by tenant sit directly
    /// under `queue/`. They are still claimed, ordered by tenant, and removed
    /// (#2770).
    #[tokio::test]
    async fn queue_entries_without_a_tenant_segment_are_claimed_and_removed() {
        let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
        let backend = make_prefix_backend(mock.clone());
        let a = tenant("tenant-a");
        let b = tenant("tenant-b");
        let (older, _) = seed(&backend, &a).await;
        seed_next(&backend, &a).await;
        let (other, _) = seed_next(&backend, &b).await;
        let keys = index_keys(&mock, "queue");
        assert_eq!(keys.len(), 3);
        for key in keys {
            let body = mock
                .object_body("test-bucket", &key)
                .expect("queue entry body");
            let (parent, name) = key.rsplit_once('/').expect("queue key");
            let (queue, _) = parent.rsplit_once('/').expect("tenant segment");
            mock.put_object(
                "test-bucket",
                &format!("{queue}/{name}"),
                body,
                None,
                None,
                None,
            )
            .await
            .expect("re-key");
            mock.delete_object("test-bucket", &key)
                .await
                .expect("drop the tenant-keyed entry");
        }

        let mut leases = Vec::new();
        while let Some(lease) = claim(&backend, "worker-1", lease_duration()).await {
            leases.push(lease);
        }
        assert_eq!(leases.len(), 3);
        assert_eq!(leases[0].submission_id, older);
        assert_eq!(leases[1].submission_id, other);
        for lease in leases {
            backend.finish_manifest(&lease).await.expect("finish");
        }
        assert!(index_keys(&mock, "queue").is_empty());
    }

    #[tokio::test]
    async fn claim_leases_a_queued_manifest_and_excludes_other_workers() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let (id, manifest_id) = seed(&backend, &t).await;

        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .expect("claim")
            .expect("the seeded manifest is claimable");
        assert_eq!(lease.manifest_id, manifest_id);
        assert_eq!(lease.fencing_token, 1, "the first claim bumps 0 -> 1");
        assert_eq!(lease.tenant.tenant_id().as_str(), "tenant-a");

        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("worker-2"), lease_duration())
                .await
                .expect("claim")
                .is_none(),
            "a live lease must not be claimable by a second worker"
        );

        backend.heartbeat(&lease).await.expect("heartbeat");
        backend.finish_manifest(&lease).await.expect("finish");

        let manifests = backend.list_manifests(&t, &id).await.expect("manifests");
        assert_eq!(manifests[0].status, ManifestStatus::Completed);
        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
                .await
                .expect("claim")
                .is_none(),
            "a completed manifest must leave the claim queue"
        );
    }

    /// An expired lease is reclaimable, and the reclaim must invalidate the
    /// previous holder — this is the whole point of the fencing token.
    #[tokio::test]
    async fn an_expired_lease_is_reclaimed_and_fences_out_the_previous_holder() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let (_id, _manifest_id) = seed(&backend, &t).await;

        // A zero-length lease is expired the moment it is taken.
        let stale = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), Duration::from_secs(0))
            .await
            .expect("claim")
            .expect("claimable");
        let fresh = backend
            .claim_next_manifest(&WorkerId::new("worker-2"), lease_duration())
            .await
            .expect("claim")
            .expect("an expired lease is reclaimable");
        assert!(fresh.fencing_token > stale.fencing_token);

        for outcome in [
            backend
                .heartbeat(&stale)
                .await
                .err()
                .map(|e| format!("{e:?}")),
            backend
                .add_manifest_progress(&stale, 5, 0, 5)
                .await
                .err()
                .map(|e| format!("{e:?}")),
            backend
                .finish_manifest(&stale)
                .await
                .err()
                .map(|e| format!("{e:?}")),
            backend
                .get_manifest_for_worker(&stale)
                .await
                .err()
                .map(|e| format!("{e:?}")),
        ] {
            let message = outcome.expect("a fenced-out worker's write must fail");
            assert!(
                message.contains("LeaseLost"),
                "expected LeaseLost, got {message}"
            );
        }

        // The live holder is unaffected.
        backend
            .heartbeat(&fresh)
            .await
            .expect("the live lease survives");
    }

    /// #968: an abort settles the manifest's outcome, so a worker that finishes
    /// immediately afterwards must lose rather than flip `failed` to
    /// `completed`.
    /// Stands in for the lease keeper, whose heartbeat lands while a batch is
    /// being written: `batch_committed` fires after the batch's entries are
    /// stored and before `process_entries` writes the manifest counters.
    struct MidBatch<F>(F);

    #[async_trait::async_trait]
    impl<F> crate::core::bulk_submit::BatchCommitObserver for MidBatch<F>
    where
        F: Fn() -> futures::future::BoxFuture<'static, ()> + Send + Sync,
    {
        async fn batch_committed(&self, _: &crate::core::bulk_submit::BatchCommitted<'_>) {
            (self.0)().await;
        }
    }

    fn one_patient(line: u64, id: &str) -> Vec<NdjsonEntry> {
        vec![NdjsonEntry::new(
            line,
            "Patient",
            json!({"resourceType": "Patient", "id": id}),
        )]
    }

    /// #1229: `process_entries` read the manifest state before the batch and
    /// wrote that whole copy back after it, lease fields included. On S3 a
    /// 1,000-entry batch outlasts a heartbeat interval, so every renewal that
    /// landed during a batch was rolled back; two batches in, the stored expiry
    /// was in the past and the other in-process worker reclaimed a manifest
    /// whose holder was alive — once a minute for a whole import.
    #[tokio::test]
    async fn a_batch_does_not_roll_back_a_lease_renewed_while_it_ran() {
        let backend = Arc::new(make_prefix_backend(Arc::new(MockS3Client::with_buckets(
            &["test-bucket"],
        ))));
        let t = tenant("tenant-a");
        let (id, manifest_id) = seed(&backend, &t).await;

        // Expired the moment it is taken: only a renewal keeps it alive, which
        // is exactly the position a long batch puts a lease in.
        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), Duration::from_secs(0))
            .await
            .expect("claim")
            .expect("claimable");
        let renewing = crate::core::bulk_submit_worker::ManifestLease {
            lease_duration: lease_duration(),
            ..lease.clone()
        };

        let keeper = Arc::clone(&backend);
        let held = renewing.clone();
        let options =
            BulkProcessingOptions::new().with_batch_observer(Arc::new(MidBatch(move || {
                let keeper = Arc::clone(&keeper);
                let held = held.clone();
                Box::pin(async move {
                    keeper
                        .heartbeat(&held)
                        .await
                        .expect("the holder renews mid-batch");
                }) as futures::future::BoxFuture<'static, ()>
            })));
        let results = backend
            .process_entries(&t, &id, &manifest_id, one_patient(1, "p1"), &options)
            .await
            .expect("ingest");
        assert!(results[0].is_success());

        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("worker-2"), lease_duration())
                .await
                .expect("claim")
                .is_none(),
            "the batch's manifest write rolled the renewed lease back to its pre-batch expiry, \
             so a second worker reclaimed a manifest whose holder is alive (#1229)"
        );
        backend
            .heartbeat(&renewing)
            .await
            .expect("the holder still holds its lease after the batch");

        // The batch's own share of the state did land.
        let manifest = backend
            .get_manifest(&t, &id, &manifest_id)
            .await
            .expect("get manifest")
            .expect("manifest exists");
        assert_eq!(manifest.total_entries, 1);
        assert_eq!(manifest.processed_entries, 1);
        assert_eq!(manifest.status, ManifestStatus::Processing);
    }

    /// The other half of #1229: the same whole-object write could undo a
    /// reclaim. A worker fenced out mid-batch must not hand the manifest back
    /// to itself when its batch ends.
    #[tokio::test]
    async fn a_batch_that_outlives_its_lease_does_not_undo_the_reclaim() {
        let backend = Arc::new(make_prefix_backend(Arc::new(MockS3Client::with_buckets(
            &["test-bucket"],
        ))));
        let t = tenant("tenant-a");
        let (id, manifest_id) = seed(&backend, &t).await;

        let stale = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), Duration::from_secs(0))
            .await
            .expect("claim")
            .expect("claimable");

        let fresh = Arc::new(tokio::sync::Mutex::new(None));
        let claimer = Arc::clone(&backend);
        let slot = Arc::clone(&fresh);
        let options =
            BulkProcessingOptions::new().with_batch_observer(Arc::new(MidBatch(move || {
                let claimer = Arc::clone(&claimer);
                let slot = Arc::clone(&slot);
                Box::pin(async move {
                    let lease = claimer
                        .claim_next_manifest(&WorkerId::new("worker-2"), lease_duration())
                        .await
                        .expect("claim")
                        .expect("an expired lease is reclaimable");
                    *slot.lock().await = Some(lease);
                }) as futures::future::BoxFuture<'static, ()>
            })));
        backend
            .process_entries(&t, &id, &manifest_id, one_patient(1, "p1"), &options)
            .await
            .expect("ingest");

        let fresh = fresh.lock().await.clone().expect("worker-2 claimed");
        assert!(fresh.fencing_token > stale.fencing_token);
        backend
            .heartbeat(&fresh)
            .await
            .expect("the new holder keeps the manifest after the old holder's batch ends");
        let lost = backend
            .heartbeat(&stale)
            .await
            .expect_err("the fenced-out worker stays fenced out");
        assert!(format!("{lost:?}").contains("LeaseLost"), "got {lost:?}");
    }

    #[tokio::test]
    async fn an_abort_beats_a_late_worker_verdict() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let (id, _manifest_id) = seed(&backend, &t).await;

        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .expect("claim")
            .expect("claimable");
        backend
            .mark_manifest_processing(&lease)
            .await
            .expect("mark processing");

        backend
            .abort_submission(&t, &id, "user cancelled")
            .await
            .expect("abort");

        for verdict in [
            backend
                .finish_manifest(&lease)
                .await
                .err()
                .map(|e| format!("{e:?}")),
            backend
                .fail_manifest(&lease, "worker gave up")
                .await
                .err()
                .map(|e| format!("{e:?}")),
        ] {
            let message = verdict.expect("a verdict after an abort must fail");
            assert!(
                message.contains("LeaseLost"),
                "expected LeaseLost, got {message}"
            );
        }

        let manifests = backend.list_manifests(&t, &id).await.expect("manifests");
        assert_eq!(
            manifests[0].status,
            ManifestStatus::Failed,
            "the abort's verdict stands"
        );
    }

    #[tokio::test]
    async fn fetch_params_round_trip_to_the_worker_view() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let (id, manifest_id) = seed(&backend, &t).await;

        let headers = vec![("Authorization".to_string(), "Bearer x".to_string())];
        let oauth = vec!["https://provider.example/.well-known/smart".to_string()];
        let key = json!({"alg": "dir", "value": "abc"});
        let import = vec![(
            crate::core::bulk_submit::IMPORT_MODE_PARAMETER_URL.to_string(),
            "merge".to_string(),
        )];
        let metadata = vec![("https://example.org/note".to_string(), "hello".to_string())];

        backend
            .set_manifest_fetch_params(
                &t,
                &id,
                &manifest_id,
                ManifestFetchParams {
                    fhir_base_url: Some("https://provider.example/fhir"),
                    output_format: Some("application/fhir+ndjson; fhirVersion=4.0"),
                    file_request_headers: &headers,
                    oauth_metadata_urls: &oauth,
                    file_encryption_key: Some(&key),
                    import_directives: &import,
                    metadata: &metadata,
                },
            )
            .await
            .expect("set fetch params");

        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .expect("claim")
            .expect("claimable");
        let view = backend
            .get_manifest_for_worker(&lease)
            .await
            .expect("worker view");

        assert_eq!(
            view.manifest_url.as_deref(),
            Some("https://provider.example/manifest.json")
        );
        assert_eq!(
            view.fhir_base_url.as_deref(),
            Some("https://provider.example/fhir")
        );
        assert_eq!(view.file_request_headers, headers);
        assert_eq!(view.oauth_metadata_urls, oauth);
        assert_eq!(view.file_encryption_key, Some(key));
        assert_eq!(view.import_directives, import);
        assert_eq!(view.metadata, metadata);
        assert_eq!(view.fhir_version, FhirVersion::R4);
        assert_eq!(view.fetch_secrets_error, None);

        // GHSA-g93p-8hm6-4f25: the state object holds the two credentials
        // sealed, never in the clear...
        let location = backend.tenant_location(&t).expect("location");
        let stored = |backend: &S3Backend| {
            let backend = backend.clone();
            let location = location.clone();
            let (id, manifest_id) = (id.clone(), manifest_id.clone());
            async move {
                backend
                    .load_manifest_for_cas(&location, &id, &manifest_id)
                    .await
                    .expect("load state")
                    .expect("state exists")
                    .0
            }
        };
        let state = stored(&backend).await;
        assert!(state.file_request_headers.is_empty() && state.file_encryption_key.is_none());
        for sealed in [
            state.sealed_file_request_headers.as_deref(),
            state.sealed_file_encryption_key.as_deref(),
        ] {
            let sealed = sealed.expect("sealed value stored");
            assert!(crate::core::bulk_submit_secrets::is_sealed(sealed));
        }
        let object = serde_json::to_string(&state).expect("serialize state");
        assert!(!object.contains("Bearer x") && !object.contains("\"abc\""));

        // ...and loses them when the manifest settles.
        backend.finish_manifest(&lease).await.expect("finish");
        let state = stored(&backend).await;
        assert_eq!(state.manifest.status, ManifestStatus::Completed);
        assert!(
            state.sealed_file_request_headers.is_none()
                && state.sealed_file_encryption_key.is_none()
                && state.file_request_headers.is_empty()
                && state.file_encryption_key.is_none()
        );
    }

    /// GHSA-g93p-8hm6-4f25: a state object written before sealing carries the
    /// credentials in the clear. The worker still reads them, so a manifest in
    /// flight across the upgrade finishes, and they go when it settles.
    #[tokio::test]
    async fn plaintext_fetch_params_from_an_earlier_build_are_read_then_dropped() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let (id, manifest_id) = seed(&backend, &t).await;
        let location = backend.tenant_location(&t).expect("location");
        let headers = vec![("Authorization".to_string(), "Bearer old".to_string())];
        let key = json!({"alg": "dir", "value": "old"});

        let (mut state, etag) = backend
            .load_manifest_for_cas(&location, &id, &manifest_id)
            .await
            .expect("load state")
            .expect("state exists");
        state.file_request_headers = headers.clone();
        state.file_encryption_key = Some(key.clone());
        assert!(
            backend
                .save_manifest_if_unchanged(&location, &id, &state, etag.as_deref())
                .await
                .expect("save state")
        );

        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .expect("claim")
            .expect("claimable");
        let view = backend
            .get_manifest_for_worker(&lease)
            .await
            .expect("worker view");
        assert_eq!(view.fetch_secrets_error, None);
        assert_eq!(view.file_request_headers, headers);
        assert_eq!(view.file_encryption_key, Some(key));

        backend
            .fail_manifest(&lease, "gave up")
            .await
            .expect("fail");
        let state = backend
            .load_manifest_for_cas(&location, &id, &manifest_id)
            .await
            .expect("load state")
            .expect("state exists")
            .0;
        assert_eq!(state.manifest.status, ManifestStatus::Failed);
        assert!(state.file_request_headers.is_empty() && state.file_encryption_key.is_none());
    }

    /// A file the worker walked to its end is recorded on the manifest state
    /// and read back by the run that reclaims it (#1610). Recording is fenced
    /// and idempotent.
    #[tokio::test]
    async fn completed_output_files_survive_a_reclaim() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let (_id, _manifest_id) = seed(&backend, &t).await;

        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .expect("claim")
            .expect("claimable");
        for url in [
            "https://provider.example/b.ndjson",
            "https://provider.example/a.ndjson",
            "https://provider.example/a.ndjson",
        ] {
            backend
                .record_output_file_done(&lease, url)
                .await
                .expect("record a completed file");
        }
        let mut stale = lease.clone();
        stale.fencing_token += 1;
        assert!(matches!(
            backend
                .record_output_file_done(&stale, "https://provider.example/c.ndjson")
                .await,
            Err(LeaseError::LeaseLost { .. })
        ));

        let expected = vec![
            "https://provider.example/b.ndjson".to_string(),
            "https://provider.example/a.ndjson".to_string(),
        ];
        assert_eq!(
            backend
                .get_manifest_for_worker(&lease)
                .await
                .expect("worker view")
                .completed_output_files,
            expected
        );

        assert!(
            SubmitClaimStrategy::release(&backend, lease)
                .await
                .expect("release")
        );
        let reclaimed = backend
            .claim_next_manifest(&WorkerId::new("worker-2"), lease_duration())
            .await
            .expect("claim")
            .expect("released manifests are claimable");
        assert_eq!(
            backend
                .get_manifest_for_worker(&reclaimed)
                .await
                .expect("worker view")
                .completed_output_files,
            expected
        );
    }

    /// A file walked to its end clears the manifest's attempt count, so the
    /// claims spent before it stop counting toward the cap. Recording a file
    /// that was already recorded is not progress and clears nothing (#3083).
    #[tokio::test]
    async fn a_finished_file_clears_the_attempt_count() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let (_id, _manifest_id) = seed(&backend, &t).await;
        let lapsed_claim = || async {
            let lease = backend
                .claim_next_manifest(&WorkerId::new("worker-1"), Duration::from_millis(1))
                .await
                .expect("claim")
                .expect("a manifest whose lease lapsed is claimable");
            tokio::time::sleep(Duration::from_millis(20)).await;
            lease
        };

        assert_eq!(lapsed_claim().await.attempt, 1);
        let second = lapsed_claim().await;
        assert_eq!(second.attempt, 2);
        backend
            .record_output_file_done(&second, "https://provider.example/a.ndjson")
            .await
            .expect("record a completed file");

        let third = lapsed_claim().await;
        assert_eq!(third.attempt, 1);
        backend
            .record_output_file_done(&third, "https://provider.example/a.ndjson")
            .await
            .expect("recording a file twice is not an error");

        assert_eq!(lapsed_claim().await.attempt, 2);
    }

    #[tokio::test]
    async fn poll_token_resolves_only_while_the_submission_holds_it() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let (id, _manifest_id) = seed(&backend, &t).await;

        backend
            .set_submission_kickoff_meta(
                &t,
                &id,
                Some("client-subject"),
                "https://hfs.example/$bulk-submit",
                true,
            )
            .await
            .expect("kickoff meta");

        let token = backend
            .ensure_poll_token(&t, &id)
            .await
            .expect("mint token");
        assert_eq!(
            backend.ensure_poll_token(&t, &id).await.expect("re-mint"),
            token,
            "ensure_poll_token must be idempotent"
        );

        let target = backend
            .resolve_poll_token(&token)
            .await
            .expect("resolve")
            .expect("the token resolves");
        assert_eq!(target.submission_id, id);
        assert_eq!(target.tenant.tenant_id().as_str(), "tenant-a");
        assert_eq!(
            target.owner_subject.as_deref(),
            Some("client-subject"),
            "the owner must come from the submission, which the ownership check trusts"
        );

        assert!(
            backend
                .resolve_poll_token("not-a-token")
                .await
                .expect("resolve")
                .is_none()
        );

        backend.clear_poll_token(&t, &id).await.expect("clear");
        assert!(
            backend
                .resolve_poll_token(&token)
                .await
                .expect("resolve")
                .is_none(),
            "a cleared token must stop resolving, so a deleted submission 404s"
        );
    }

    /// A transaction time is minted once and then never moves — the status
    /// manifest's `transactionTime` must be stable across polls.
    #[tokio::test]
    async fn transaction_time_is_minted_once() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let (id, _manifest_id) = seed(&backend, &t).await;

        let first = backend
            .ensure_transaction_time(&t, &id)
            .await
            .expect("transaction time");
        assert_eq!(
            backend
                .ensure_transaction_time(&t, &id)
                .await
                .expect("transaction time"),
            first
        );
    }

    #[tokio::test]
    async fn submit_files_are_recorded_idempotently_and_deletable() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let (id, _manifest_id) = seed(&backend, &t).await;

        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .expect("claim")
            .expect("claimable");

        let output = SubmitFileRecord {
            manifest_url: Some("https://provider.example/manifest.json".to_string()),
            file_type: "output".to_string(),
            resource_type: Some("Patient".to_string()),
            part_index: 0,
            file_path: "tenant-a/job/output/Patient-0.ndjson".to_string(),
            line_count: 3,
            byte_count: 120,
            count_severity: None,
        };
        let error = SubmitFileRecord {
            manifest_url: Some("https://provider.example/manifest.json".to_string()),
            file_type: "error".to_string(),
            resource_type: Some("OperationOutcome".to_string()),
            part_index: 0,
            file_path: "tenant-a/job/error/OperationOutcome-0.ndjson".to_string(),
            line_count: 1,
            byte_count: 40,
            count_severity: Some(json!({"error": 1})),
        };
        backend
            .record_submit_file(&lease, &output)
            .await
            .expect("output");
        backend
            .record_submit_file(&lease, &error)
            .await
            .expect("error");
        // A retry of the same artifact must replace its row, not add one.
        backend
            .record_submit_file(&lease, &output)
            .await
            .expect("retry");

        let rows = backend
            .list_submit_files(&t, &id)
            .await
            .expect("list files");
        assert_eq!(rows.len(), 2, "record_submit_file must be idempotent");
        let error_row = rows
            .iter()
            .find(|r| r.file_type == "error")
            .expect("error row");
        assert_eq!(error_row.count_severity, Some(json!({"error": 1})));
        assert!(rows.iter().all(|r| r.fencing_token == lease.fencing_token));

        backend
            .delete_submission_artifacts(&t, &id)
            .await
            .expect("delete artifacts");
        assert!(
            backend
                .list_submit_files(&t, &id)
                .await
                .expect("list files")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn active_counts_and_expiry_scan_track_the_submission() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let other = tenant("tenant-b");
        let (id, _manifest_id) = seed(&backend, &t).await;

        assert_eq!(
            backend
                .count_active_submissions(&t)
                .await
                .expect("count active"),
            1
        );
        assert_eq!(
            backend
                .count_active_submissions(&other)
                .await
                .expect("count active"),
            0,
            "the cap is per tenant, and the index spans tenants"
        );

        backend
            .complete_submission(&t, &id)
            .await
            .expect("complete submission");
        assert_eq!(
            backend
                .count_active_submissions(&t)
                .await
                .expect("count active"),
            1,
            "a completed submission keeps its slot while its manifest is still queued"
        );
        // Closed to further manifests, but the one it has is still pending:
        // live work, however old.
        let expired = backend
            .list_expired_submissions(Utc::now(), Duration::from_secs(0), 10)
            .await
            .expect("expiry scan");
        assert!(!expired.iter().any(|e| e.id == id));
        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .expect("claim")
            .expect("the seeded manifest is claimable");
        assert_eq!(
            backend
                .count_active_submissions(&t)
                .await
                .expect("count active"),
            1,
            "and while that manifest is being processed"
        );
        let expired = backend
            .list_expired_submissions(Utc::now(), Duration::from_secs(0), 10)
            .await
            .expect("expiry scan");
        assert!(
            !expired.iter().any(|e| e.id == id),
            "a manifest being processed keeps its submission out of the sweep"
        );
        backend
            .fail_manifest(&lease, "worker gave up")
            .await
            .expect("fail manifest");
        assert_eq!(
            backend
                .count_active_submissions(&t)
                .await
                .expect("count active"),
            0,
            "a completed submission with no manifest left to run must free its slot"
        );

        let expired = backend
            .list_expired_submissions(Utc::now(), Duration::from_secs(0), 10)
            .await
            .expect("expiry scan");
        assert!(expired.iter().any(|e| e.id == id));
        let fresh = backend
            .list_expired_submissions(Utc::now(), Duration::from_secs(86_400), 10)
            .await
            .expect("expiry scan");
        assert!(!fresh.iter().any(|e| e.id == id));
    }

    #[tokio::test]
    async fn the_all_tenant_active_count_spans_tenants() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let a = tenant("tenant-a");
        let b = tenant("tenant-b");
        let (id_a, _) = seed(&backend, &a).await;
        seed(&backend, &b).await;
        seed(&backend, &b).await;

        assert_eq!(
            backend
                .count_active_submissions_all_tenants()
                .await
                .expect("count across tenants"),
            3
        );
        assert_eq!(
            backend
                .count_active_submissions(&b)
                .await
                .expect("count active"),
            2
        );

        backend
            .complete_submission(&a, &id_a)
            .await
            .expect("complete submission");
        assert_eq!(
            backend
                .count_active_submissions_all_tenants()
                .await
                .expect("count across tenants"),
            3,
            "a completed submission keeps its place while its manifest is still queued"
        );
        // Claim until the completed submission's manifest comes up; the
        // others stay claimed, which still counts.
        loop {
            let lease = backend
                .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
                .await
                .expect("claim")
                .expect("the completed submission's manifest is claimable");
            if lease.submission_id == id_a {
                backend
                    .fail_manifest(&lease, "worker gave up")
                    .await
                    .expect("fail manifest");
                break;
            }
        }
        assert_eq!(
            backend
                .count_active_submissions_all_tenants()
                .await
                .expect("count across tenants"),
            2,
            "a completed submission with no manifest left to run must free its place"
        );
    }

    /// Counts the objects that are not part of any submission, i.e. what a
    /// full purge must leave behind (nothing, for a bucket holding only
    /// submissions).
    fn leftover_objects(mock: &MockS3Client) -> Vec<String> {
        mock.keys("test-bucket")
    }

    /// #2280: 250 expired submissions are all purged by repeated batches of
    /// 100, and no object (including index entries) is left behind.
    #[tokio::test]
    async fn repeated_sweeps_purge_every_expired_submission() {
        let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
        let backend = make_prefix_backend(mock.clone());
        let t = tenant("tenant-a");
        let mut ids = Vec::new();
        for _ in 0..250 {
            let (id, _) = seed(&backend, &t).await;
            finish_pending_manifest(&backend).await;
            backend
                .complete_submission(&t, &id)
                .await
                .expect("complete");
            // Mirrors the REST handler: a poll token was minted.
            backend.ensure_poll_token(&t, &id).await.expect("token");
            ids.push(id);
        }

        let now = Utc::now() + chrono::Duration::seconds(1);
        let ttl = Duration::from_secs(0);
        let mut purged = 0;
        for _ in 0..10 {
            let batch = backend
                .list_expired_submissions(now, ttl, 100)
                .await
                .expect("expiry scan");
            if batch.is_empty() {
                break;
            }
            assert!(batch.len() <= 100);
            for expired in batch {
                if backend
                    .purge_submission(
                        &expired.tenant,
                        &expired.id,
                        now - chrono::Duration::seconds(0),
                    )
                    .await
                    .expect("purge")
                {
                    purged += 1;
                }
            }
        }
        assert_eq!(purged, 250);
        assert!(
            backend
                .list_expired_submissions(now, ttl, 100)
                .await
                .expect("expiry scan")
                .is_empty()
        );
        assert!(
            leftover_objects(&mock).is_empty(),
            "a purge must leave no object behind: {:?}",
            leftover_objects(&mock)
        );
    }

    /// A submission with a pending manifest is live work: never listed, never
    /// purged, however old its registry entry.
    #[tokio::test]
    async fn an_active_submission_is_not_swept() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let (id, _) = seed(&backend, &t).await;
        let now = Utc::now() + chrono::Duration::days(30);
        let listed = backend
            .list_expired_submissions(now, Duration::from_secs(0), 10)
            .await
            .expect("expiry scan");
        assert!(!listed.iter().any(|e| e.id == id));
        assert!(
            !backend.purge_submission(&t, &id, now).await.expect("purge"),
            "an in-progress submission is not purgeable"
        );

        // `complete` only closes the submission to further manifests: the one
        // still queued keeps it alive.
        backend
            .complete_submission(&t, &id)
            .await
            .expect("complete");
        let listed = backend
            .list_expired_submissions(now, Duration::from_secs(0), 10)
            .await
            .expect("expiry scan");
        assert!(!listed.iter().any(|e| e.id == id));
        assert!(
            !backend.purge_submission(&t, &id, now).await.expect("purge"),
            "a complete submission with a pending manifest is not purgeable"
        );
    }

    /// An abandoned in-progress submission (no pending work) is listed, and
    /// once aborted it is purgeable only after a further TTL.
    #[tokio::test]
    async fn an_abandoned_submission_is_listed_and_purged_after_abort() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let id = SubmissionId::new("client-a", uuid::Uuid::new_v4().to_string());
        backend
            .create_submission(&t, &id, None)
            .await
            .expect("create");

        let now = Utc::now() + chrono::Duration::seconds(1);
        let ttl = Duration::from_secs(0);
        let listed = backend
            .list_expired_submissions(now, ttl, 10)
            .await
            .expect("expiry scan");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].status, SubmissionStatus::InProgress);
        assert!(
            !backend.purge_submission(&t, &id, now).await.expect("purge"),
            "an in-progress submission must be aborted before it is purged"
        );

        backend
            .abort_submission(&t, &id, "abandoned")
            .await
            .expect("abort");
        // Aborting refreshed `updated_at`, so a cutoff before it does not purge.
        assert!(
            !backend
                .purge_submission(&t, &id, now - chrono::Duration::days(1))
                .await
                .expect("purge")
        );
        let later = Utc::now() + chrono::Duration::seconds(1);
        assert!(
            backend
                .purge_submission(&t, &id, later)
                .await
                .expect("purge")
        );
        // Idempotent.
        assert!(
            !backend
                .purge_submission(&t, &id, later)
                .await
                .expect("purge")
        );
    }

    /// A purge cut short after deleting the submission objects but before the
    /// registry entry is resumed by the next pass.
    #[tokio::test]
    async fn an_interrupted_purge_resumes() {
        let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
        let backend = make_prefix_backend(mock.clone());
        let t = tenant("tenant-a");
        let (id, _) = seed(&backend, &t).await;
        // Abort rather than complete: it also dequeues the pending manifest, so
        // no queue entry outlives the prefix delete below.
        backend
            .abort_submission(&t, &id, "done")
            .await
            .expect("abort");

        // Simulate the crash: the objects under the submission prefix are gone
        // but the registry entry survives.
        let location = backend.tenant_location(&t).expect("location");
        let prefix = location
            .keyspace
            .submit_prefix(&id.submitter, &id.submission_id);
        backend
            .delete_prefix(&location.bucket, &prefix)
            .await
            .expect("partial purge");

        let now = Utc::now() + chrono::Duration::seconds(1);
        let listed = backend
            .list_expired_submissions(now, Duration::from_secs(0), 10)
            .await
            .expect("expiry scan");
        assert!(listed.iter().any(|e| e.id == id), "still discoverable");
        assert!(
            backend
                .purge_submission(&t, &id, now)
                .await
                .expect("resume")
        );
        assert!(
            leftover_objects(&mock).is_empty(),
            "{:?}",
            leftover_objects(&mock)
        );
    }

    #[tokio::test]
    async fn aborted_and_replaced_manifests_leave_the_queue() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");

        let (aborted, _) = seed(&backend, &t).await;
        backend
            .abort_submission(&t, &aborted, "provider cancelled")
            .await
            .expect("abort");
        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
                .await
                .expect("claim")
                .is_none(),
            "an aborted submission's manifests must not be picked up"
        );

        let (replaced, manifest_id) = seed(&backend, &t).await;
        let superseded = backend
            .replace_manifest_by_url(&t, &replaced, "https://provider.example/manifest.json")
            .await
            .expect("replace");
        assert_eq!(superseded, vec![manifest_id]);
        assert_eq!(
            backend
                .list_manifests(&t, &replaced)
                .await
                .expect("manifests")[0]
                .status,
            ManifestStatus::Replaced
        );
        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
                .await
                .expect("claim")
                .is_none(),
            "a replaced manifest is no longer work"
        );
    }

    /// A status-only kickoff registers no fetchable manifest, so it never
    /// becomes work — the same predicate the SQL job stores encode as
    /// `WHERE manifest_url IS NOT NULL`.
    #[tokio::test]
    async fn a_manifest_without_a_url_is_never_claimed() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let id = SubmissionId::new("client-a", "status-only");
        backend
            .create_submission(&t, &id, None)
            .await
            .expect("create submission");
        backend
            .add_manifest(&t, &id, None, None)
            .await
            .expect("add manifest");

        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
                .await
                .expect("claim")
                .is_none()
        );
    }

    /// The claim queue spans tenants, since a worker has no tenant in hand.
    #[tokio::test]
    async fn the_claim_queue_reaches_every_tenant() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let a = tenant("tenant-a");
        let b = tenant("tenant-b");
        seed(&backend, &a).await;
        seed(&backend, &b).await;

        let mut claimed = Vec::new();
        for worker in ["worker-1", "worker-2"] {
            let lease = backend
                .claim_next_manifest(&WorkerId::new(worker), lease_duration())
                .await
                .expect("claim")
                .expect("both tenants' manifests are claimable");
            claimed.push(lease.tenant.tenant_id().as_str().to_string());
        }
        claimed.sort();
        assert_eq!(claimed, vec!["tenant-a", "tenant-b"]);
    }

    /// Bucket-per-tenant with no system bucket has nowhere to keep the
    /// cross-tenant index, so it must not advertise the worker and must not
    /// claim anything — rather than writing the index into some tenant's bucket.
    #[tokio::test]
    async fn a_configuration_without_cross_tenant_storage_hosts_no_worker() {
        let mut tenant_bucket_map = HashMap::new();
        tenant_bucket_map.insert("tenant-a".to_string(), "bucket-a".to_string());
        let config = S3BackendConfig {
            tenancy_mode: S3TenancyMode::BucketPerTenant {
                tenant_bucket_map,
                default_system_bucket: None,
            },
            validate_buckets_on_startup: false,
            ..Default::default()
        };
        let backend =
            S3Backend::with_client(config, Arc::new(MockS3Client::with_buckets(&["bucket-a"])))
                .expect("backend");

        assert!(!backend.supports_bulk_submit_worker());

        // Ingestion still works — it is entirely tenant-scoped.
        let t = tenant("tenant-a");
        let (id, manifest_id) = seed(&backend, &t).await;
        let results = backend
            .process_entries(
                &t,
                &id,
                &manifest_id,
                vec![NdjsonEntry::new(
                    1,
                    "Patient",
                    json!({"resourceType": "Patient", "id": "p1"}),
                )],
                &BulkProcessingOptions::new(),
            )
            .await
            .expect("ingest");
        assert!(results[0].is_success());

        // The worker surfaces simply find nothing.
        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
                .await
                .expect("claim")
                .is_none()
        );
        assert!(
            backend
                .resolve_poll_token("anything")
                .await
                .expect("resolve")
                .is_none()
        );
        assert!(
            backend
                .list_expired_submissions(Utc::now(), Duration::from_secs(0), 10)
                .await
                .expect("expiry scan")
                .is_empty()
        );
    }

    /// A leased manifest's terminal status belongs to the worker: ingesting a
    /// file must leave it `processing`, or a worker that dies on the next file
    /// would never be reclaimed.
    #[tokio::test]
    async fn ingesting_a_file_does_not_settle_a_leased_manifest() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        let t = tenant("tenant-a");
        let (id, manifest_id) = seed(&backend, &t).await;

        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .expect("claim")
            .expect("claimable");

        // A malformed payload: `process_entries` records the failure but must
        // not mark the manifest failed while the worker still holds it.
        backend
            .process_entries(
                &t,
                &id,
                &manifest_id,
                vec![NdjsonEntry::new(
                    1,
                    "Patient",
                    json!({"resourceType": "Observation", "id": "wrong"}),
                )],
                &BulkProcessingOptions::new().with_file_url("a.ndjson"),
            )
            .await
            .expect("ingest");

        assert_eq!(
            backend.list_manifests(&t, &id).await.expect("manifests")[0].status,
            ManifestStatus::Processing
        );
        // The lease survived the ingest, so the worker can still settle it.
        backend.finish_manifest(&lease).await.expect("finish");
        assert_eq!(
            backend.list_manifests(&t, &id).await.expect("manifests")[0].status,
            ManifestStatus::Completed
        );
    }

    /// A queue entry whose manifest object is gone must be swept, not retried
    /// forever.
    #[tokio::test]
    async fn a_stale_queue_entry_is_swept() {
        let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
        let backend = make_prefix_backend(mock.clone());
        let t = tenant("tenant-a");
        let (id, manifest_id) = seed(&backend, &t).await;

        let location = backend.tenant_location(&t).expect("location");
        let key =
            location
                .keyspace
                .submit_manifest_key(&id.submitter, &id.submission_id, &manifest_id);
        mock.delete_object(&location.bucket, &key)
            .await
            .expect("delete manifest object");

        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
                .await
                .expect("claim")
                .is_none()
        );
        // Seeding a fresh manifest still works, proving the queue was not left
        // wedged on the missing entry.
        let (_id2, manifest_id2) = seed(&backend, &t).await;
        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .expect("claim")
            .expect("the new manifest is claimable");
        assert_eq!(lease.manifest_id, manifest_id2);
    }

    /// The index keys are digests of client-supplied identifiers, so two
    /// submissions whose ids differ only where a lossy sanitiser would collapse
    /// them must still get distinct queue entries.
    #[test]
    fn index_object_ids_are_injective_across_part_boundaries() {
        use crate::backends::s3::keyspace::submit_index_object_id;

        assert_ne!(
            submit_index_object_id(&["a", "b/c"]),
            submit_index_object_id(&["a/b", "c"]),
        );
        assert_ne!(
            submit_index_object_id(&["ab", "c"]),
            submit_index_object_id(&["a", "bc"]),
        );
        assert_eq!(
            submit_index_object_id(&["a", "b"]),
            submit_index_object_id(&["a", "b"]),
        );
    }

    /// A manifest object written before the job store existed carries none of
    /// the lease fields; it must still deserialize (and be claimable).
    #[tokio::test]
    async fn a_pre_worker_manifest_object_still_deserializes() {
        let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
        let backend = make_prefix_backend(mock.clone());
        let t = tenant("tenant-a");
        let id = SubmissionId::new("client-a", "legacy");
        backend
            .create_submission(&t, &id, None)
            .await
            .expect("create submission");

        // The pre-#521 on-disk shape: `{"manifest": {...}}` and nothing else.
        let manifest = SubmissionManifest::new("legacy-manifest")
            .with_url("https://provider.example/manifest.json");
        let location = backend.tenant_location(&t).expect("location");
        let key = location.keyspace.submit_manifest_key(
            &id.submitter,
            &id.submission_id,
            &manifest.manifest_id,
        );
        let body = serde_json::to_vec(&json!({ "manifest": manifest })).expect("encode");
        mock.put_object(
            &location.bucket,
            &key,
            body,
            Some("application/json"),
            None,
            None,
        )
        .await
        .expect("write legacy manifest");

        let manifests = backend.list_manifests(&t, &id).await.expect("manifests");
        assert_eq!(manifests.len(), 1);
        assert_eq!(manifests[0].manifest_id, "legacy-manifest");
    }

    /// End-to-end through the shared worker: claim → fetch → ingest → artifacts.
    ///
    /// This is also the compile-level proof that `S3Backend` satisfies
    /// [`BulkSubmitJobStore`], the bound `build_bulk_submit` takes — the whole
    /// point of the issue this module closes.
    #[tokio::test]
    async fn the_shared_worker_drives_an_s3_manifest_to_completion() {
        use crate::backends::local_fs::LocalFsOutputStore;
        use crate::core::bulk_submit_input::{RemoteFile, RemoteManifest, SubmitInputFetcher};
        use crate::core::bulk_submit_worker::{BulkSubmitJobStore, DefaultSubmitWorker};
        use crate::error::StorageResult;

        struct MockFetcher {
            manifest: RemoteManifest,
            files: HashMap<String, Vec<u8>>,
        }

        #[async_trait]
        impl SubmitInputFetcher for MockFetcher {
            async fn fetch_manifest(
                &self,
                _tenant: &crate::tenant::TenantId,
                _owner: Option<&str>,
                _url: &str,
                _headers: &[(String, String)],
                _oauth: &[String],
                _key: Option<&serde_json::Value>,
            ) -> StorageResult<RemoteManifest> {
                Ok(self.manifest.clone())
            }

            async fn open_file_stream(
                &self,
                _tenant: &crate::tenant::TenantId,
                _owner: Option<&str>,
                url: &str,
                _headers: &[(String, String)],
                _requires_access_token: bool,
                _oauth: &[String],
                _key: Option<&serde_json::Value>,
            ) -> StorageResult<(Box<dyn tokio::io::AsyncBufRead + Send + Unpin>, Option<u64>)>
            {
                let data = self.files.get(url).cloned().unwrap_or_default();
                Ok((Box::new(BufReader::new(Cursor::new(data))), None))
            }
        }

        let backend = Arc::new(make_prefix_backend(Arc::new(MockS3Client::with_buckets(
            &["test-bucket"],
        ))));
        let t = tenant("tenant-a");
        let (id, _manifest_id) = seed(&backend, &t).await;

        let ndjson = concat!(
            "{\"resourceType\":\"Patient\",\"id\":\"w1\",\"gender\":\"female\"}\n",
            "not-json\n"
        );
        let mut files = HashMap::new();
        files.insert(
            "https://provider.example/patient.ndjson".to_string(),
            ndjson.as_bytes().to_vec(),
        );
        let fetcher = Arc::new(MockFetcher {
            manifest: RemoteManifest {
                requires_access_token: false,
                output: vec![RemoteFile {
                    resource_type: Some("Patient".to_string()),
                    url: "https://provider.example/patient.ndjson".to_string(),
                    count: Some(2),
                }],
                deleted: vec![],
            },
            files,
        });

        let tmp = tempfile::tempdir().expect("tempdir");
        let output = Arc::new(LocalFsOutputStore::new(
            tmp.path().to_path_buf(),
            "http://localhost:8080",
        ));
        let worker_id = WorkerId::new("e2e-worker");
        let jobs: Arc<dyn BulkSubmitJobStore> = backend.clone();
        let worker = DefaultSubmitWorker::new(jobs.clone(), fetcher, output, worker_id.clone());

        let lease = jobs
            .claim_next_manifest(&worker_id, lease_duration())
            .await
            .expect("claim")
            .expect("claimable");
        worker.run_job(lease).await.expect("run job");

        // Partial success: the good line ingested, the malformed one counted.
        assert!(
            backend
                .read(&t, "Patient", "w1")
                .await
                .expect("read")
                .is_some(),
            "the valid NDJSON line must be ingested"
        );
        let manifests = backend.list_manifests(&t, &id).await.expect("manifests");
        assert_eq!(manifests[0].status, ManifestStatus::Completed);
        assert!(manifests[0].failed_entries >= 1);

        let artifacts = backend.list_submit_files(&t, &id).await.expect("files");
        assert!(
            artifacts
                .iter()
                .any(|f| f.file_type == "output" && f.resource_type.as_deref() == Some("Patient")),
            "an output receipt must be recorded, got {artifacts:?}"
        );
        assert!(
            artifacts.iter().any(|f| f.file_type == "error"),
            "the malformed line must surface in the error artifact, got {artifacts:?}"
        );
    }

    // -----------------------------------------------------------------------
    // HTTP 409 ConditionalRequestConflict on the compare-and-swap writes (#2047)
    //
    // AWS refuses a conditional PUT that collides with another write in flight
    // on the same key with a 409. Nothing was written, so every loop below must
    // re-read and retry it exactly as it does a lost race (412).
    // -----------------------------------------------------------------------

    /// How many puts the mock has received for exactly `key` so far.
    fn puts_on(mock: &MockS3Client, key: &str) -> usize {
        mock.recorded_puts()
            .iter()
            .filter(|put| put.key == key)
            .count()
    }

    /// A seeded submission with one manifest, the mock behind it, and the S3
    /// key of that manifest's state object.
    struct Seeded {
        mock: Arc<MockS3Client>,
        backend: S3Backend,
        id: SubmissionId,
        manifest_id: String,
        manifest_key: String,
        location: crate::backends::s3::backend::TenantLocation,
    }

    async fn seeded_with_manifest_key(t: &TenantContext) -> Seeded {
        let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
        let backend = make_prefix_backend(mock.clone());
        let (id, manifest_id) = seed(&backend, t).await;
        let location = backend.tenant_location(t).expect("location");
        let manifest_key =
            location
                .keyspace
                .submit_manifest_key(&id.submitter, &id.submission_id, &manifest_id);
        Seeded {
            mock,
            backend,
            id,
            manifest_id,
            manifest_key,
            location,
        }
    }

    #[tokio::test]
    async fn mutate_manifest_state_retries_a_409_conflict() {
        let t = tenant("tenant-a");
        let Seeded {
            mock,
            backend,
            id,
            manifest_id,
            manifest_key: key,
            location,
        } = seeded_with_manifest_key(&t).await;
        let before = puts_on(&mock, &key);

        mock.conflict_puts_at(&key, 2);
        backend
            .mutate_manifest_state(&location, &id, &manifest_id, |state| {
                state.manifest.processed_entries += 1;
            })
            .await
            .expect("two 409s are retried and the third attempt lands");

        let manifest = backend
            .get_manifest(&t, &id, &manifest_id)
            .await
            .expect("get manifest")
            .expect("manifest exists");
        assert_eq!(
            manifest.processed_entries, 1,
            "the change must be applied exactly once"
        );
        let attempts: Vec<_> = mock
            .recorded_puts()
            .into_iter()
            .filter(|put| put.key == key)
            .skip(before)
            .collect();
        assert_eq!(attempts.len(), 3, "two conflicts and the write that landed");
        assert!(
            attempts.iter().all(|put| put.if_match.is_some()),
            "every attempt is a compare-and-swap: {attempts:?}"
        );
    }

    /// The #2047 scenario: a leased manifest ingesting a batch while AWS answers
    /// 409 to the status write that opens the batch and to the counter write
    /// that closes it. Before the fix the first 409 failed the whole batch.
    #[tokio::test]
    async fn process_entries_completes_through_409s_on_the_manifest_state() {
        let t = tenant("tenant-a");
        let Seeded {
            mock,
            backend,
            id,
            manifest_id,
            manifest_key: key,
            ..
        } = seeded_with_manifest_key(&t).await;

        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .expect("claim")
            .expect("claimable");
        let before = puts_on(&mock, &key);

        // The pre-batch status write meets one 409 ...
        mock.conflict_puts_at(&key, 1);
        // ... and so does the post-batch counter write, armed once the batch's
        // entries are stored.
        let arming = Arc::clone(&mock);
        let armed_key = key.clone();
        let options =
            BulkProcessingOptions::new().with_batch_observer(Arc::new(MidBatch(move || {
                arming.conflict_puts_at(&armed_key, 1);
                Box::pin(async {}) as futures::future::BoxFuture<'static, ()>
            })));

        let results = backend
            .process_entries(&t, &id, &manifest_id, one_patient(1, "p1"), &options)
            .await
            .expect("ingest must ride out the 409s");
        assert!(results[0].is_success());

        let manifest = backend
            .get_manifest(&t, &id, &manifest_id)
            .await
            .expect("get manifest")
            .expect("manifest exists");
        assert_eq!(manifest.total_entries, 1);
        assert_eq!(
            manifest.processed_entries, 1,
            "the retried counter write must not double-count"
        );
        assert_eq!(
            manifest.status,
            ManifestStatus::Processing,
            "a leased manifest's terminal status belongs to the worker"
        );
        assert_eq!(
            puts_on(&mock, &key) - before,
            4,
            "status write + its 409, counter write + its 409"
        );
        // The holder still holds the lease.
        backend.heartbeat(&lease).await.expect("lease intact");
    }

    #[tokio::test]
    async fn fenced_writes_retry_a_409_conflict() {
        let t = tenant("tenant-a");
        let Seeded {
            mock,
            backend,
            id,
            manifest_id,
            manifest_key: key,
            ..
        } = seeded_with_manifest_key(&t).await;
        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .expect("claim")
            .expect("claimable");

        mock.conflict_puts_at(&key, 1);
        backend
            .heartbeat(&lease)
            .await
            .expect("heartbeat rides out a 409");

        mock.conflict_puts_at(&key, 1);
        backend
            .add_manifest_progress(&lease, 3, 1, 4)
            .await
            .expect("progress rides out a 409");
        let manifest = backend
            .get_manifest(&t, &id, &manifest_id)
            .await
            .expect("get manifest")
            .expect("manifest exists");
        assert_eq!(manifest.processed_entries, 3);
        assert_eq!(manifest.failed_entries, 1);

        mock.conflict_puts_at(&key, 1);
        backend
            .finish_manifest(&lease)
            .await
            .expect("finish rides out a 409");
        assert_eq!(
            backend.list_manifests(&t, &id).await.expect("manifests")[0].status,
            ManifestStatus::Completed
        );
    }

    #[tokio::test]
    async fn submission_cas_retries_a_409_conflict() {
        let t = tenant("tenant-a");
        let Seeded {
            mock,
            backend,
            id,
            location,
            ..
        } = seeded_with_manifest_key(&t).await;
        let state_key = location
            .keyspace
            .submit_state_key(&id.submitter, &id.submission_id);
        let before = puts_on(&mock, &state_key);

        mock.conflict_puts_at(&state_key, 1);
        backend
            .set_submission_kickoff_meta(
                &t,
                &id,
                Some("client-subject"),
                "https://hfs.example/$bulk-submit",
                true,
            )
            .await
            .expect("kickoff meta rides out a 409");

        let attempts: Vec<_> = mock
            .recorded_puts()
            .into_iter()
            .filter(|put| put.key == state_key)
            .skip(before)
            .collect();
        assert_eq!(attempts.len(), 2, "one conflict and the write that landed");
        assert!(
            attempts.iter().all(|put| put.if_match.is_some()),
            "every attempt is a compare-and-swap: {attempts:?}"
        );
    }

    #[tokio::test]
    async fn fetch_params_retry_a_409_conflict() {
        let t = tenant("tenant-a");
        let Seeded {
            mock,
            backend,
            id,
            manifest_id,
            manifest_key: key,
            location,
        } = seeded_with_manifest_key(&t).await;

        mock.conflict_puts_at(&key, 1);
        backend
            .set_manifest_fetch_params(
                &t,
                &id,
                &manifest_id,
                ManifestFetchParams {
                    fhir_base_url: Some("https://provider.example/fhir"),
                    output_format: None,
                    file_request_headers: &[],
                    oauth_metadata_urls: &[],
                    file_encryption_key: None,
                    import_directives: &[],
                    metadata: &[],
                },
            )
            .await
            .expect("fetch params ride out a 409");

        let (state, _) = backend
            .load_manifest_for_cas(&location, &id, &manifest_id)
            .await
            .expect("load")
            .expect("manifest exists");
        assert_eq!(
            state.fhir_base_url.as_deref(),
            Some("https://provider.example/fhir")
        );
    }

    #[tokio::test]
    async fn replace_manifest_by_url_retries_a_409_conflict() {
        let t = tenant("tenant-a");
        let Seeded {
            mock,
            backend,
            id,
            manifest_id,
            manifest_key: key,
            location,
        } = seeded_with_manifest_key(&t).await;
        backend
            .set_manifest_fetch_params(
                &t,
                &id,
                &manifest_id,
                ManifestFetchParams {
                    fhir_base_url: Some("https://provider.example/fhir"),
                    output_format: None,
                    file_request_headers: &[],
                    oauth_metadata_urls: &[],
                    file_encryption_key: None,
                    import_directives: &[],
                    metadata: &[],
                },
            )
            .await
            .expect("fetch params");

        mock.conflict_puts_at(&key, 1);
        let superseded = backend
            .replace_manifest_by_url(&t, &id, "https://provider.example/manifest.json")
            .await
            .expect("replace rides out a 409");
        assert_eq!(superseded, vec![manifest_id.clone()]);

        assert_eq!(
            backend.list_manifests(&t, &id).await.expect("manifests")[0].status,
            ManifestStatus::Replaced,
            "the Replaced write must land, not be silently dropped"
        );
        let (state, _) = backend
            .load_manifest_for_cas(&location, &id, &manifest_id)
            .await
            .expect("load")
            .expect("manifest exists");
        assert_eq!(
            state.fhir_base_url.as_deref(),
            Some("https://provider.example/fhir"),
            "the retry re-reads, so it keeps what the manifest already carried"
        );
    }

    #[tokio::test]
    async fn claim_moves_past_a_409_on_its_claim_write() {
        let t = tenant("tenant-a");
        let Seeded {
            mock,
            backend,
            manifest_key: key,
            ..
        } = seeded_with_manifest_key(&t).await;

        mock.conflict_puts_at(&key, 1);
        assert!(
            backend
                .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
                .await
                .expect("a 409 on the claim write is a lost claim, not an error")
                .is_none()
        );

        let lease = backend
            .claim_next_manifest(&WorkerId::new("worker-1"), lease_duration())
            .await
            .expect("claim")
            .expect("the manifest stayed queued and is claimable on the next poll");
        assert_eq!(lease.fencing_token, 1);
    }

    /// A conflict that never clears gives up after a bounded number of attempts
    /// with the usual diagnosable error. Time is paused so the backoffs
    /// auto-advance instead of really sleeping.
    #[tokio::test(start_paused = true)]
    async fn a_persistent_409_gives_up_after_bounded_attempts() {
        let t = tenant("tenant-a");
        let Seeded {
            mock,
            backend,
            id,
            manifest_id,
            manifest_key: key,
            location,
        } = seeded_with_manifest_key(&t).await;
        let before = puts_on(&mock, &key);

        mock.conflict_puts_at(&key, usize::MAX);
        let err = backend
            .mutate_manifest_state(&location, &id, &manifest_id, |state| {
                state.manifest.processed_entries += 1;
            })
            .await
            .expect_err("a conflict that never clears must fail");
        match err {
            StorageError::Backend(BackendError::Internal { message, .. }) => {
                assert!(
                    message.contains("compare-and-swap attempts"),
                    "message was: {message}"
                );
            }
            other => panic!("expected the exhaustion error, got {other:?}"),
        }
        assert_eq!(
            puts_on(&mock, &key) - before,
            crate::backends::s3::submit_worker::CAS_ATTEMPTS,
            "the loop must be bounded"
        );
    }
}

/// PUT-first bulk create (#bsperf L3): a fresh id is created by the
/// conditional PUT alone (no per-entry GET probe or HEAD), and an id that is
/// already taken still takes the read → update path, so a replay updates and
/// a soft-deleted id still fails the way it did before.
#[tokio::test]
async fn bulk_submit_put_first_creates_and_falls_back_to_update() {
    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock.clone());
    let tenant = tenant("tenant-a");

    let submission_id = SubmissionId::new("client-a", "sub-put-first");
    backend
        .create_submission(&tenant, &submission_id, None)
        .await
        .unwrap();
    let manifest = backend
        .add_manifest(&tenant, &submission_id, None, None)
        .await
        .unwrap();
    let entries = |gender: &str| -> Vec<NdjsonEntry> {
        (1..=20)
            .map(|i| {
                NdjsonEntry::new(
                    i,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("p{i}"), "gender": gender}),
                )
            })
            .collect()
    };

    let gets_before = mock.get_count();
    let results = backend
        .process_entries(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            entries("male"),
            &BulkProcessingOptions::new(),
        )
        .await
        .unwrap();
    let gets = mock.get_count() - gets_before;
    assert!(
        results.iter().all(|r| r.is_success() && r.created),
        "{results:?}"
    );
    // Only the batch's bookkeeping reads remain; none per entry.
    assert!(
        gets < 20,
        "fresh creates must not GET per entry, saw {gets} GETs"
    );

    // Soft-delete one id: re-importing it is still the AlreadyExists
    // processing error the read → Gone → create path produced before.
    backend.delete(&tenant, "Patient", "p3").await.unwrap();

    let results = backend
        .process_entries(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            entries("female"),
            &BulkProcessingOptions::new(),
        )
        .await
        .unwrap();
    assert_eq!(results.len(), 20);
    for r in &results {
        if r.line_number == 3 {
            assert!(r.is_error(), "deleted id must still fail: {r:?}");
        } else {
            assert!(r.is_success() && !r.created, "replay must update: {r:?}");
        }
    }
    let p1 = backend
        .read(&tenant, "Patient", "p1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(p1.version_id(), "2");
    assert_eq!(p1.content()["gender"], "female");

    // Updates not allowed: an existing id is skipped, not overwritten.
    let results = backend
        .process_entries(
            &tenant,
            &submission_id,
            &manifest.manifest_id,
            entries("other"),
            &BulkProcessingOptions::new().with_allow_updates(false),
        )
        .await
        .unwrap();
    assert!(
        results
            .iter()
            .filter(|r| r.line_number != 3)
            .all(|r| r.outcome == BulkEntryOutcome::Skipped),
        "{results:?}"
    );
    let p1 = backend
        .read(&tenant, "Patient", "p1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(p1.content()["gender"], "female");
}

/// The reindex source walks a type with a key cursor (`StartAfter` the last
/// `current.json` of the previous page): same resources in the same key
/// order as the old offset walk, tombstones skipped but still occupying their
/// key, and an offset cursor persisted by an older run still resumes.
#[tokio::test]
async fn reindex_source_key_cursor_pages_in_key_order() {
    use crate::search::reindex::ReindexSource;

    let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
    let backend = make_prefix_backend(mock);
    let tenant = tenant("tenant-a");
    for i in 1..=5 {
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": format!("p{i}")}),
                FhirVersion::default_enabled(),
            )
            .await
            .unwrap();
    }
    // A second version leaves a `_history/` object inside the type prefix.
    let p2 = backend
        .read(&tenant, "Patient", "p2")
        .await
        .unwrap()
        .unwrap();
    backend
        .update(
            &tenant,
            &p2,
            json!({"resourceType": "Patient", "id": "p2", "active": true}),
        )
        .await
        .unwrap();
    // A type whose name extends "Patient" must not leak into the walk.
    backend
        .create(
            &tenant,
            "PatientX",
            json!({"resourceType": "PatientX", "id": "x1"}),
            FhirVersion::default_enabled(),
        )
        .await
        .ok();
    backend.delete(&tenant, "Patient", "p3").await.unwrap();

    // LIST-only progress total: the tombstone is a key too.
    assert_eq!(
        backend.count_resources(&tenant, "Patient").await.unwrap(),
        5
    );

    let ids = |page: &crate::search::reindex::ResourcePage| -> Vec<String> {
        page.resources.iter().map(|r| r.id().to_string()).collect()
    };
    let page1 = backend
        .fetch_resources_page(&tenant, "Patient", None, 2)
        .await
        .unwrap();
    assert_eq!(ids(&page1), ["p1", "p2"]);
    assert_eq!(page1.resources[1].version_id(), "2");
    let c1 = page1.next_cursor.clone().expect("more pages");
    assert!(c1.ends_with("/p2/current.json"), "{c1}");
    assert!(backend.may_prefetch_page(&c1));

    let page2 = backend
        .fetch_resources_page(&tenant, "Patient", Some(&c1), 2)
        .await
        .unwrap();
    assert_eq!(ids(&page2), ["p4"], "p3 is a tombstone");
    let c2 = page2.next_cursor.clone().expect("more pages");

    let page3 = backend
        .fetch_resources_page(&tenant, "Patient", Some(&c2), 2)
        .await
        .unwrap();
    assert_eq!(ids(&page3), ["p5"]);
    assert_eq!(page3.next_cursor, None);

    // A page that ends exactly on the last key has no next page.
    let exact = backend
        .fetch_resources_page(&tenant, "Patient", Some(&c1), 3)
        .await
        .unwrap();
    assert_eq!(ids(&exact), ["p4", "p5"]);
    assert_eq!(exact.next_cursor, None);

    // An offset cursor from before the upgrade resumes at the same place and
    // continues with a key cursor.
    let legacy = backend
        .fetch_resources_page(&tenant, "Patient", Some("2"), 2)
        .await
        .unwrap();
    assert_eq!(ids(&legacy), ids(&page2));
    assert_eq!(legacy.next_cursor, page2.next_cursor);
}

/// #1250: on `s3-es` the next page is fetched while the current one is sent
/// to Elasticsearch. The page read lists and GETs `current.json` objects that
/// no reindex writer touches, so every cursor (a key, or a legacy offset)
/// may run ahead, and the ahead fetch is the serial fetch: same resources,
/// same order, same cursor.
#[tokio::test]
async fn reindex_source_prefetches_every_cursor_with_the_serial_page() {
    use crate::search::reindex::{ReindexSource, ResourcePage};

    fn ids(page: &ResourcePage) -> Vec<String> {
        page.resources.iter().map(|r| r.id().to_string()).collect()
    }

    let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
    let tenant = tenant("tenant-a");
    for i in 1..=5 {
        backend
            .create(
                &tenant,
                "Patient",
                json!({"resourceType": "Patient", "id": format!("p{i}")}),
                FhirVersion::default_enabled(),
            )
            .await
            .expect("create");
    }
    assert!(backend.may_prefetch_page("2"));

    let first = backend
        .fetch_resources_page(&tenant, "Patient", None, 2)
        .await
        .expect("page 1");
    let cursor = first.next_cursor.clone().expect("three more resources");
    let serial = backend
        .fetch_resources_page(&tenant, "Patient", Some(&cursor), 2)
        .await
        .expect("serial page 2");
    let ahead = backend
        .fetch_resources_page_ahead(&tenant, "Patient", &cursor, 2, 0)
        .await
        .expect("ahead page 2")
        .expect("S3 never declines an ahead fetch");
    assert_eq!(ids(&ahead), ids(&serial));
    assert_eq!(ids(&ahead), ["p3", "p4"]);
    assert_eq!(ahead.next_cursor, serial.next_cursor);
}

// ============================================================================
// Keyspace layouts (#1502): V1 flat vs V2 sharded, resolved per tenant from a
// marker object.
// ============================================================================

mod keyspace_layouts {
    use super::*;
    use crate::backends::s3::keyspace::{KeyspaceLayout, shard_segment};
    use crate::core::PurgableStorage;
    use crate::core::history::{
        InstanceHistoryProvider, SystemHistoryProvider, TypeHistoryProvider,
    };
    use crate::search::reindex::ReindexSource;

    const BUCKET: &str = "test-bucket";

    fn backend_with_default(mock: Arc<MockS3Client>, default: KeyspaceLayout) -> S3Backend {
        let config = S3BackendConfig {
            tenancy_mode: S3TenancyMode::PrefixPerTenant {
                bucket: BUCKET.to_string(),
            },
            validate_buckets_on_startup: false,
            default_keyspace_layout: default,
            ..Default::default()
        };
        S3Backend::with_client(config, mock).expect("backend")
    }

    fn marker_key(tenant_id: &str) -> String {
        format!("{tenant_id}/history/_keyspace.json")
    }

    async fn stamp(mock: &MockS3Client, tenant_id: &str, body: &[u8]) {
        mock.put_object(
            BUCKET,
            &marker_key(tenant_id),
            body.to_vec(),
            None,
            None,
            None,
        )
        .await
        .unwrap();
    }

    fn mock() -> Arc<MockS3Client> {
        Arc::new(MockS3Client::with_buckets(&[BUCKET]))
    }

    fn v2_current_key(tenant_id: &str, resource_type: &str, id: &str) -> String {
        format!(
            "{tenant_id}/resources/{resource_type}/{}/{id}/current.json",
            shard_segment(id)
        )
    }

    fn keys_with(mock: &MockS3Client, needle: &str) -> Vec<String> {
        mock.keys(BUCKET)
            .into_iter()
            .filter(|k| k.contains(needle))
            .collect()
    }

    async fn create_one(
        backend: &S3Backend,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
    ) {
        backend
            .create(
                tenant,
                resource_type,
                json!({"resourceType": resource_type, "id": id}),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    /// A stamped marker decides the layout whatever the configured default is.
    #[tokio::test]
    async fn a_stamped_marker_wins_over_the_configured_default() {
        let mock = mock();
        stamp(&mock, "tenant-a", &KeyspaceLayout::V2.marker_body()).await;
        stamp(&mock, "tenant-b", &KeyspaceLayout::V1.marker_body()).await;
        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V1);
        let a = tenant("tenant-a");
        let b = tenant("tenant-b");

        create_one(&backend, &a, "Patient", "p1").await;
        assert!(
            mock.keys(BUCKET)
                .contains(&v2_current_key("tenant-a", "Patient", "p1"))
        );

        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V2);
        create_one(&backend, &b, "Patient", "p1").await;
        assert!(
            mock.keys(BUCKET)
                .contains(&"tenant-b/resources/Patient/p1/current.json".to_string())
        );
    }

    /// An unknown marker version is an error, never a guess, and nothing is
    /// written under either layout.
    #[tokio::test]
    async fn an_unknown_marker_version_is_refused() {
        let mock = mock();
        stamp(&mock, "tenant-a", b"{\"layout\":3}").await;
        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V1);
        let t = tenant("tenant-a");
        let puts_before = mock.put_count();

        assert!(matches!(
            backend.read(&t, "Patient", "p1").await,
            Err(StorageError::Backend(_))
        ));
        assert!(matches!(
            backend
                .create(
                    &t,
                    "Patient",
                    json!({"resourceType":"Patient","id":"p1"}),
                    FhirVersion::default(),
                )
                .await,
            Err(StorageError::Backend(_))
        ));
        assert_eq!(mock.put_count(), puts_before);
    }

    /// With the default `V1`, resolving costs one GET once per tenant: no
    /// probe, no marker write, and the answer is cached.
    #[tokio::test]
    async fn a_v1_default_reads_the_marker_once_and_never_writes_it() {
        let mock = mock();
        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V1);
        let t = tenant("tenant-a");

        assert!(backend.read(&t, "Patient", "p1").await.unwrap().is_none());
        assert_eq!(mock.list_count(), 0);
        assert_eq!(mock.put_count(), 0);
        let gets = mock.get_count();
        assert_eq!(gets, 2, "marker GET plus the resource GET");

        assert!(backend.read(&t, "Patient", "p1").await.unwrap().is_none());
        assert_eq!(
            mock.get_count(),
            gets + 1,
            "only the resource GET: layout is cached"
        );

        create_one(&backend, &t, "Patient", "p1").await;
        assert!(keys_with(&mock, "_keyspace.json").is_empty());
        assert!(
            mock.keys(BUCKET)
                .contains(&"tenant-a/resources/Patient/p1/current.json".to_string())
        );
    }

    /// A read of an empty tenant under a `V2` default probes `resources/` and
    /// `history/` with MaxKeys=1 and writes nothing.
    #[tokio::test]
    async fn an_empty_tenant_is_not_stamped_by_a_read() {
        let mock = mock();
        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V2);
        let t = tenant("tenant-a");

        assert!(backend.read(&t, "Patient", "p1").await.unwrap().is_none());
        assert_eq!(mock.put_count(), 0);
        let probes: Vec<_> = mock
            .recorded_lists()
            .into_iter()
            .map(|l| (l.prefix, l.max_keys))
            .collect();
        assert_eq!(
            probes,
            vec![
                ("tenant-a/resources/".to_string(), Some(1)),
                ("tenant-a/history/".to_string(), Some(1)),
            ]
        );
        // And a count or listing does not stamp it either.
        assert_eq!(backend.count(&t, Some("Patient")).await.unwrap(), 0);
        assert!(keys_with(&mock, "_keyspace.json").is_empty());
    }

    /// The first write to an empty tenant stamps the default with a
    /// conditional PUT; afterwards a write is exactly three PUTs and none goes
    /// to `history/system/`.
    #[tokio::test]
    async fn the_first_write_stamps_v2_and_a_v2_write_is_three_puts() {
        let mock = mock();
        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V2);
        let t = tenant("tenant-a");

        create_one(&backend, &t, "Patient", "p1").await;
        let puts = mock.recorded_puts();
        assert_eq!(puts.len(), 4, "marker + current + version + type event");
        assert_eq!(puts[0].key, marker_key("tenant-a"));
        assert_eq!(puts[0].if_none_match.as_deref(), Some("*"));
        assert_eq!(
            mock.object_body(BUCKET, &marker_key("tenant-a")).unwrap(),
            KeyspaceLayout::V2.marker_body()
        );

        let before = mock.put_count();
        create_one(&backend, &t, "Patient", "p2").await;
        assert_eq!(mock.put_count() - before, 3);
        assert!(keys_with(&mock, "/history/system/").is_empty());
        let keys = mock.keys(BUCKET);
        assert!(keys.contains(&v2_current_key("tenant-a", "Patient", "p2")));
        assert!(keys.contains(&format!(
            "tenant-a/resources/Patient/{}/p2/_history/1.json",
            shard_segment("p2")
        )));
        assert!(keys.iter().any(|k| k.starts_with(&format!(
            "tenant-a/history/type/Patient/{}/",
            shard_segment("p2")
        ))));
        assert!(backend.read(&t, "Patient", "p2").await.unwrap().is_some());
    }

    /// Losing the marker create race adopts the winner's layout, even a
    /// different one.
    #[tokio::test]
    async fn a_lost_marker_race_adopts_the_winners_layout() {
        let mock = mock();
        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V2);
        let t = tenant("tenant-a");
        mock.steal_once(
            BUCKET,
            &marker_key("tenant-a"),
            KeyspaceLayout::V1.marker_body(),
        );

        create_one(&backend, &t, "Patient", "p1").await;
        assert_eq!(
            mock.object_body(BUCKET, &marker_key("tenant-a")).unwrap(),
            KeyspaceLayout::V1.marker_body()
        );
        assert!(
            mock.keys(BUCKET)
                .contains(&"tenant-a/resources/Patient/p1/current.json".to_string())
        );
        assert!(!keys_with(&mock, "/history/system/").is_empty());
    }

    /// A tenant that predates the marker stays flat under a `V2` default, with
    /// no marker written, and its existing resources stay reachable.
    #[tokio::test]
    async fn a_legacy_tenant_without_a_marker_stays_v1_under_a_v2_default() {
        let mock = mock();
        let legacy = backend_with_default(mock.clone(), KeyspaceLayout::V1);
        let t = tenant("tenant-a");
        create_one(&legacy, &t, "Patient", "p0").await;

        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V2);
        assert!(backend.read(&t, "Patient", "p0").await.unwrap().is_some());
        create_one(&backend, &t, "Patient", "p1").await;
        let keys = mock.keys(BUCKET);
        assert!(keys.contains(&"tenant-a/resources/Patient/p1/current.json".to_string()));
        assert!(keys_with(&mock, "_keyspace.json").is_empty());
        // Another tenant in the same bucket is still new, hence V2.
        create_one(&backend, &tenant("tenant-b"), "Patient", "p1").await;
        assert!(
            mock.keys(BUCKET)
                .contains(&v2_current_key("tenant-b", "Patient", "p1"))
        );
    }

    /// Type and system history work on `V2` with no system index: the system
    /// feed is served from `history/type/` and the marker never shows in it.
    #[tokio::test]
    async fn v2_type_and_system_history() {
        let mock = mock();
        stamp(&mock, "tenant-a", &KeyspaceLayout::V2.marker_body()).await;
        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V1);
        let t = tenant("tenant-a");
        let created = create_spaced_patients(&backend, &t, 5).await;
        create_one(&backend, &t, "Observation", "o0").await;
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
        create_one(&backend, &t, "Observation", "o1").await;

        let page = backend
            .history_type(&t, "Patient", &history_page_params(3, 0))
            .await
            .unwrap();
        assert_eq!(history_ids(&page), ["p4", "p3", "p2"]);
        assert_eq!(page.page_info.total, Some(5));
        let page = backend
            .history_type(&t, "Patient", &history_page_params(3, 3))
            .await
            .unwrap();
        assert_eq!(history_ids(&page), ["p1", "p0"]);
        assert_eq!(backend.history_type_count(&t, "Patient").await.unwrap(), 5);

        let page = backend
            .history_system(&t, &history_page_params(4, 0))
            .await
            .unwrap();
        assert_eq!(history_ids(&page), ["o1", "o0", "p4", "p3"]);
        assert_eq!(page.page_info.total, Some(7));
        assert_eq!(backend.history_system_count(&t).await.unwrap(), 7);
        assert_eq!(page.items[2].timestamp, created[4].last_modified());

        let instance = backend
            .history_instance(&t, "Patient", "p1", &history_page_params(10, 0))
            .await
            .unwrap();
        assert_eq!(history_ids(&instance), ["p1"]);
    }

    /// The same system feed over a flat tenant still reads `history/system/`.
    #[tokio::test]
    async fn v1_system_history_still_reads_the_system_index() {
        let mock = mock();
        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V1);
        let t = tenant("tenant-a");
        create_spaced_patients(&backend, &t, 3).await;
        create_one(&backend, &t, "Observation", "o0").await;

        assert_eq!(backend.history_system_count(&t).await.unwrap(), 4);
        let before = mock.recorded_lists().len();
        backend
            .history_system(&t, &history_page_params(10, 0))
            .await
            .unwrap();
        assert!(
            lists_since(&mock, before)
                .iter()
                .all(|l| l.prefix == "tenant-a/history/system/")
        );
    }

    fn v2_object_keys(tenant_id: &str, resource_type: &str, n: usize) -> Vec<String> {
        (0..n)
            .map(|i| v2_current_key(tenant_id, resource_type, &format!("r{i:05}")))
            .collect()
    }

    /// A small type is one LIST, as in the flat layout; a type past the first
    /// page fans out over the 256 shards and still returns every key in
    /// listing order.
    #[tokio::test]
    async fn a_type_listing_fans_out_only_past_the_first_page() {
        let mock = mock();
        stamp(&mock, "tenant-a", &KeyspaceLayout::V2.marker_body()).await;
        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V1);
        let t = tenant("tenant-a");
        mock.seed_keys(BUCKET, v2_object_keys("tenant-a", "Condition", 3));
        mock.seed_keys(BUCKET, v2_object_keys("tenant-a", "Patient", 1100));
        let location = backend.resource_location(&t).await.unwrap();

        let before = mock.recorded_lists().len();
        let small = backend
            .list_current_keys(&location, Some("Condition"))
            .await
            .unwrap();
        assert_eq!(small.len(), 3);
        let lists = lists_since(&mock, before);
        assert_eq!(lists.len(), 1);
        assert_eq!(lists[0].prefix, "tenant-a/resources/Condition/");

        let before = mock.recorded_lists().len();
        let big = backend
            .list_current_keys(&location, Some("Patient"))
            .await
            .unwrap();
        assert_eq!(big.len(), 1100);
        let mut sorted = big.clone();
        sorted.sort();
        assert_eq!(big, sorted, "shard order concatenates to listing order");
        let lists = lists_since(&mock, before);
        assert_eq!(lists[0].prefix, "tenant-a/resources/Patient/");
        let shard_lists: HashSet<_> = lists[1..].iter().map(|l| l.prefix.clone()).collect();
        assert_eq!(shard_lists.len(), 256);
        assert!(shard_lists.contains("tenant-a/resources/Patient/00/"));
        assert!(shard_lists.contains("tenant-a/resources/Patient/ff/"));
    }

    /// `purge` of one id on `V2` removes that id's current, versions and type
    /// events and nothing of its neighbours'.
    #[tokio::test]
    async fn v2_purge_removes_one_resource_only() {
        let mock = mock();
        stamp(&mock, "tenant-a", &KeyspaceLayout::V2.marker_body()).await;
        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V1);
        let t = tenant("tenant-a");
        create_one(&backend, &t, "Patient", "p1").await;
        create_one(&backend, &t, "Patient", "p2").await;
        create_one(&backend, &t, "Observation", "o1").await;

        backend.purge(&t, "Patient", "p1").await.unwrap();
        assert!(backend.read(&t, "Patient", "p1").await.unwrap().is_none());
        assert!(backend.read(&t, "Patient", "p2").await.unwrap().is_some());
        assert_eq!(backend.history_type_count(&t, "Patient").await.unwrap(), 1);
        assert_eq!(backend.history_system_count(&t).await.unwrap(), 2);
        assert!(
            keys_with(&mock, &format!("/{}/p1/", shard_segment("p1")))
                .iter()
                .all(|k| !k.contains("/resources/"))
        );
        assert!(matches!(
            backend.purge(&t, "Patient", "p1").await,
            Err(StorageError::Resource(ResourceError::NotFound { .. }))
        ));
    }

    #[tokio::test]
    async fn v2_purge_all_removes_a_whole_type() {
        let mock = mock();
        stamp(&mock, "tenant-a", &KeyspaceLayout::V2.marker_body()).await;
        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V1);
        let t = tenant("tenant-a");
        for id in ["p1", "p2", "p3"] {
            create_one(&backend, &t, "Patient", id).await;
        }
        create_one(&backend, &t, "Observation", "o1").await;

        assert_eq!(backend.purge_all(&t, "Patient").await.unwrap(), 3);
        assert_eq!(backend.count(&t, Some("Patient")).await.unwrap(), 0);
        assert_eq!(backend.count(&t, Some("Observation")).await.unwrap(), 1);
        assert_eq!(backend.history_system_count(&t).await.unwrap(), 1);
        assert!(keys_with(&mock, "/Patient/").is_empty());
    }

    /// The marker is the tenant's keyspace identity: a tenant purge removes the
    /// data and keeps it, so the tenant is re-used under the same layout.
    #[tokio::test]
    async fn purge_tenant_data_keeps_the_marker() {
        let mock = mock();
        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V2);
        let t = tenant("tenant-a");
        create_one(&backend, &t, "Patient", "p1").await;
        create_one(&backend, &t, "Observation", "o1").await;

        assert_eq!(backend.purge_tenant_data("tenant-a").await.unwrap(), 2);
        assert_eq!(mock.keys(BUCKET), vec![marker_key("tenant-a")]);

        // A second instance that cached nothing, with a different default,
        // still resolves the stamped layout.
        let other = backend_with_default(mock.clone(), KeyspaceLayout::V1);
        create_one(&other, &t, "Patient", "p9").await;
        assert!(
            mock.keys(BUCKET)
                .contains(&v2_current_key("tenant-a", "Patient", "p9"))
        );
    }

    /// Purging a legacy flat tenant under a `V2` default pins it to `V1`, so a
    /// later write cannot silently start a V2 layout beside other instances'
    /// flat objects.
    #[tokio::test]
    async fn purging_a_legacy_tenant_under_a_v2_default_pins_v1() {
        let mock = mock();
        let legacy = backend_with_default(mock.clone(), KeyspaceLayout::V1);
        create_one(&legacy, &tenant("tenant-a"), "Patient", "p0").await;

        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V2);
        assert_eq!(backend.purge_tenant_data("tenant-a").await.unwrap(), 1);
        assert_eq!(
            mock.object_body(BUCKET, &marker_key("tenant-a")).unwrap(),
            KeyspaceLayout::V1.marker_body()
        );
        create_one(&backend, &tenant("tenant-a"), "Patient", "p1").await;
        assert!(
            mock.keys(BUCKET)
                .contains(&"tenant-a/resources/Patient/p1/current.json".to_string())
        );
    }

    /// Reindex reads a `V2` tenant through offset cursors over the sorted key
    /// list: every resource exactly once, and types discovered through the shard
    /// segment.
    #[tokio::test]
    async fn v2_reindex_walks_every_resource_once_with_cursors() {
        let mock = mock();
        stamp(&mock, "tenant-a", &KeyspaceLayout::V2.marker_body()).await;
        let backend = backend_with_default(mock.clone(), KeyspaceLayout::V1);
        let t = tenant("tenant-a");
        let ids: Vec<String> = (0..7).map(|i| format!("p{i}")).collect();
        for id in &ids {
            create_one(&backend, &t, "Patient", id).await;
        }
        create_one(&backend, &t, "Observation", "o1").await;

        assert_eq!(
            backend.list_resource_types(&t).await.unwrap(),
            ["Observation", "Patient"]
        );
        assert_eq!(backend.count_resources(&t, "Patient").await.unwrap(), 7);

        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = backend
                .fetch_resources_page(&t, "Patient", cursor.as_deref(), 3)
                .await
                .unwrap();
            seen.extend(page.resources.iter().map(|r| r.id().to_string()));
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        let mut expected = ids.clone();
        expected.sort_by_key(|id| (shard_segment(id), id.clone()));
        assert_eq!(seen, expected);
    }
}

/// #2063: the S3 read fan-outs share one backend-wide `GetObject` budget
/// (`HFS_S3_SCAN_CONCURRENCY`) instead of each fanning out on its own.
mod scan_read_limit {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// Decrements the in-flight gauge when dropped, so a GET that is aborted
    /// mid-flight still leaves it.
    struct InFlight<'a>(&'a AtomicUsize);

    impl Drop for InFlight<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// An `S3Api` that counts the `GetObject`s in flight and keeps each one
    /// open for `delay`, so overlapping GETs are observable. Everything else
    /// delegates to the mock.
    ///
    /// [`Self::stall_all_but`] makes every GET except those for one resource
    /// hang until it is dropped, so a test can hold GETs open at a chosen
    /// moment.
    struct GaugedGetClient {
        inner: Arc<MockS3Client>,
        delay: Duration,
        in_flight: AtomicUsize,
        peak: AtomicUsize,
        /// `Some(id)`: a GET for any key without `/{id}/` never completes.
        stall_all_but: std::sync::Mutex<Option<String>>,
    }

    impl GaugedGetClient {
        /// From now on, GETs for every resource but `id` block until the GET
        /// is dropped (they are never released otherwise).
        fn stall_all_but(&self, id: &str) {
            *self.stall_all_but.lock().unwrap() = Some(id.to_string());
        }

        fn is_stalled(&self, key: &str) -> bool {
            self.stall_all_but
                .lock()
                .unwrap()
                .as_deref()
                .is_some_and(|id| !key.contains(&format!("/{id}/")))
        }
    }

    #[async_trait]
    impl S3Api for GaugedGetClient {
        async fn head_bucket(&self, bucket: &str) -> Result<(), S3ClientError> {
            self.inner.head_bucket(bucket).await
        }
        async fn head_object(
            &self,
            bucket: &str,
            key: &str,
        ) -> Result<Option<ObjectMetadata>, S3ClientError> {
            self.inner.head_object(bucket, key).await
        }
        async fn get_object(
            &self,
            bucket: &str,
            key: &str,
        ) -> Result<Option<ObjectData>, S3ClientError> {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            let _leave = InFlight(&self.in_flight);
            if self.is_stalled(key) {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(self.delay).await;
            self.inner.get_object(bucket, key).await
        }
        async fn put_object(
            &self,
            bucket: &str,
            key: &str,
            body: Vec<u8>,
            content_type: Option<&str>,
            if_match: Option<&str>,
            if_none_match: Option<&str>,
        ) -> Result<ObjectMetadata, S3ClientError> {
            self.inner
                .put_object(bucket, key, body, content_type, if_match, if_none_match)
                .await
        }
        async fn delete_object(&self, bucket: &str, key: &str) -> Result<(), S3ClientError> {
            self.inner.delete_object(bucket, key).await
        }
        async fn list_objects(
            &self,
            bucket: &str,
            prefix: &str,
            continuation: Option<&str>,
            max_keys: Option<i32>,
        ) -> Result<ListObjectsResult, S3ClientError> {
            self.inner
                .list_objects(bucket, prefix, continuation, max_keys)
                .await
        }
        async fn list_objects_after(
            &self,
            bucket: &str,
            prefix: &str,
            start_after: &str,
            continuation: Option<&str>,
            max_keys: Option<i32>,
        ) -> Result<ListObjectsResult, S3ClientError> {
            self.inner
                .list_objects_after(bucket, prefix, start_after, continuation, max_keys)
                .await
        }
        async fn list_common_prefixes(
            &self,
            bucket: &str,
            prefix: &str,
            delimiter: &str,
        ) -> Result<Vec<String>, S3ClientError> {
            self.inner
                .list_common_prefixes(bucket, prefix, delimiter)
                .await
        }
        async fn list_common_prefixes_page(
            &self,
            bucket: &str,
            prefix: &str,
            delimiter: &str,
            start_after: Option<&str>,
            max_keys: Option<i32>,
        ) -> Result<DelimitedListPage, S3ClientError> {
            self.inner
                .list_common_prefixes_page(bucket, prefix, delimiter, start_after, max_keys)
                .await
        }
        async fn list_common_prefixes_page_resuming(
            &self,
            bucket: &str,
            prefix: &str,
            delimiter: &str,
            cursor: Option<crate::backends::s3::client::DelimitedListCursor<'_>>,
            max_keys: Option<i32>,
        ) -> Result<DelimitedListPage, S3ClientError> {
            self.inner
                .list_common_prefixes_page_resuming(bucket, prefix, delimiter, cursor, max_keys)
                .await
        }
        async fn presign_get(
            &self,
            bucket: &str,
            key: &str,
            ttl: Duration,
        ) -> Result<String, S3ClientError> {
            self.inner.presign_get(bucket, key, ttl).await
        }
    }

    /// A `PrefixPerTenant` backend with `scan_concurrency = limit` over a
    /// [`GaugedGetClient`] whose GETs each take 10 ms.
    fn gauged_backend(limit: usize) -> (S3Backend, Arc<GaugedGetClient>) {
        let client = Arc::new(GaugedGetClient {
            inner: Arc::new(MockS3Client::with_buckets(&["test-bucket"])),
            delay: Duration::from_millis(10),
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            stall_all_but: std::sync::Mutex::new(None),
        });
        let config = S3BackendConfig {
            tenancy_mode: S3TenancyMode::PrefixPerTenant {
                bucket: "test-bucket".to_string(),
            },
            validate_buckets_on_startup: false,
            scan_concurrency: limit,
            ..Default::default()
        };
        let backend = S3Backend::with_client(config, client.clone()).expect("backend");
        (backend, client)
    }

    /// Creates `p00`, `p01`, ... and forgets the GETs the writes made.
    async fn seed_patients(
        backend: &S3Backend,
        client: &GaugedGetClient,
        t: &TenantContext,
        n: usize,
    ) {
        for i in 0..n {
            backend
                .create(
                    t,
                    "Patient",
                    json!({"resourceType": "Patient", "id": format!("p{i:02}")}),
                    FhirVersion::default(),
                )
                .await
                .expect("create Patient");
        }
        client.peak.store(0, Ordering::SeqCst);
    }

    #[test]
    fn backend_read_limit_defaults_to_32_and_is_shared_by_clones() {
        let backend = make_prefix_backend(Arc::new(MockS3Client::with_buckets(&["test-bucket"])));
        assert_eq!(backend.scan_concurrency(), 32);
        assert_eq!(backend.scan_limit.available_permits(), 32);
        assert!(Arc::ptr_eq(
            &backend.clone().scan_limit,
            &backend.scan_limit
        ));
    }

    /// Acceptance criterion 3: the read setting does not touch the write
    /// fan-out that startup seeding and bulk writes use.
    #[test]
    fn write_concurrency_is_independent_of_scan_concurrency() {
        let (backend, _client) = gauged_backend(4);
        assert_eq!(backend.scan_concurrency(), 4);
        assert_eq!(ResourceStorage::bulk_write_concurrency(&backend), 32);
    }

    /// Acceptance criterion 2: scans and a by-id read running at once never
    /// have more GETs in flight than the limit. Without the shared budget each
    /// of the four scans and the read would fan out to 3 on its own, 15 in all.
    #[tokio::test(start_paused = true)]
    async fn concurrent_scans_share_one_read_limit() {
        let (backend, client) = gauged_backend(3);
        let t = tenant("tenant-a");
        seed_patients(&backend, &client, &t, 24).await;

        let scan = backend.resource_scan().expect("scan hook");
        let ids: Vec<String> = (0..10).map(|i| format!("p{i:02}")).collect();
        let one_scan = || {
            let scan = scan.clone();
            let t = t.clone();
            async move {
                scan.scan_resources(&t, "Patient")
                    .await
                    .expect("scan")
                    .collect::<Vec<_>>()
                    .await
            }
        };

        let (a, b, c, d, read) = tokio::join!(
            one_scan(),
            one_scan(),
            one_scan(),
            one_scan(),
            scan.read_resources(&t, "Patient", &ids),
        );
        for scanned in [a, b, c, d] {
            assert_eq!(scanned.len(), 24);
            assert!(scanned.iter().all(|r| r.is_ok()), "{scanned:?}");
        }
        assert_eq!(read.expect("read by id").len(), 10);

        let peak = client.peak.load(Ordering::SeqCst);
        assert!(
            peak <= 3,
            "peak {peak} GETs in flight exceeds the limit of 3"
        );
        assert!(peak >= 2, "peak {peak}: the test never overlapped any GETs");
        assert_eq!(client.in_flight.load(Ordering::SeqCst), 0);
        assert_eq!(backend.scan_limit.available_permits(), 3);
    }

    /// #2140: the export count and the Patient-id listing read a type's
    /// objects concurrently under the read limit, not one GET at a time.
    #[tokio::test(start_paused = true)]
    async fn export_count_and_patient_ids_overlap_gets() {
        let (backend, client) = gauged_backend(4);
        let t = tenant("tenant-a");
        seed_patients(&backend, &client, &t, 20).await;
        backend.delete(&t, "Patient", "p07").await.unwrap();
        client.peak.store(0, Ordering::SeqCst);

        let request = ExportRequest::system();
        let count = backend
            .count_export_resources(&t, &request, "Patient")
            .await
            .unwrap();
        assert_eq!(count, 19);
        let peak = client.peak.load(Ordering::SeqCst);
        assert!((2..=4).contains(&peak), "count: peak {peak} GETs in flight");

        client.peak.store(0, Ordering::SeqCst);
        let (ids, next) = backend
            .list_patient_ids(&t, &request, None, 100)
            .await
            .unwrap();
        let expected: Vec<String> = (0..20)
            .filter(|i| *i != 7)
            .map(|i| format!("p{i:02}"))
            .collect();
        assert_eq!(ids, expected, "sorted, deleted one left out");
        assert!(next.is_none());
        let peak = client.peak.load(Ordering::SeqCst);
        assert!(
            (2..=4).contains(&peak),
            "patient ids: peak {peak} GETs in flight"
        );
        assert_eq!(client.in_flight.load(Ordering::SeqCst), 0);
    }

    /// The setting really bounds a single call, and a limit of one still lets
    /// the scan finish.
    #[tokio::test(start_paused = true)]
    async fn scan_concurrency_one_serialises_and_still_completes() {
        let (backend, client) = gauged_backend(1);
        let t = tenant("tenant-a");
        seed_patients(&backend, &client, &t, 10).await;

        let scan = backend.resource_scan().expect("scan hook");
        let scanned = scan
            .scan_resources(&t, "Patient")
            .await
            .expect("scan")
            .collect::<Vec<_>>()
            .await;
        assert_eq!(scanned.len(), 10);
        assert!(scanned.iter().all(|r| r.is_ok()), "{scanned:?}");
        assert_eq!(client.peak.load(Ordering::SeqCst), 1);
    }

    /// Deadlock regression. The in-process SQL-on-FHIR runner stops polling its
    /// scan stream while it resolves a batch's references and while it waits on
    /// a full channel, and the resolve (or the compartment filter) reads by id
    /// through the same backend. If the permit were taken in the fan-out's own
    /// future, two paused scans would keep the whole budget while that nested
    /// read queued for a permit that never frees (the semaphore hands released
    /// permits to queued waiters even when nothing polls them), and this read
    /// would end in `Elapsed`. Each GET runs on its own task, so it finishes and
    /// returns its permit whatever the scan's consumer does.
    #[tokio::test(start_paused = true)]
    async fn paused_scans_do_not_hold_the_read_limit() {
        let (backend, client) = gauged_backend(2);
        let t = tenant("tenant-a");
        seed_patients(&backend, &client, &t, 10).await;

        let scan = backend.resource_scan().expect("scan hook");
        let mut first = scan.scan_resources(&t, "Patient").await.expect("scan");
        let mut second = scan.scan_resources(&t, "Patient").await.expect("scan");
        first.next().await.expect("an item").expect("scanned");
        second.next().await.expect("an item").expect("scanned");
        // Both streams are now left unpolled, as the runner leaves them.

        let ids = ["p00", "p01", "p02"].map(str::to_string);
        let read = tokio::time::timeout(
            Duration::from_secs(30),
            scan.read_resources(&t, "Patient", &ids),
        )
        .await
        .expect("a by-id read must not wait on permits that paused scans hold")
        .expect("read by id");
        assert_eq!(read.len(), 3);

        for stream in [first, second] {
            let rest = stream.collect::<Vec<_>>().await;
            assert_eq!(rest.len(), 9, "the rest of the scan still arrives");
            assert!(rest.iter().all(|r| r.is_ok()), "{rest:?}");
        }
    }

    /// A scan that is dropped half-way aborts the GETs it has in flight, and
    /// the permits come back.
    ///
    /// Every GET except the first resource's hangs forever (the gauged client's
    /// `stall_all_but`), so when the stream is dropped at least one GET is
    /// still blocked, holding a permit. Each GET runs on its own task: only
    /// the abort-on-drop guard stops that task, so without it the blocked GET
    /// and its permit would never be given back, however long we wait.
    #[tokio::test(start_paused = true)]
    async fn dropping_a_scan_returns_its_permits() {
        let (backend, client) = gauged_backend(2);
        let t = tenant("tenant-a");
        seed_patients(&backend, &client, &t, 10).await;
        client.stall_all_but("p00");

        let scan = backend.resource_scan().expect("scan hook");
        let mut stream = scan.scan_resources(&t, "Patient").await.expect("scan");
        stream.next().await.expect("an item").expect("scanned");

        // The setup holds: a stalled GET is open and owns a permit.
        assert!(
            client.in_flight.load(Ordering::SeqCst) >= 1,
            "no GET was blocked when the stream was dropped"
        );
        assert!(backend.scan_limit.available_permits() < 2);

        drop(stream);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(client.in_flight.load(Ordering::SeqCst), 0);
        assert_eq!(backend.scan_limit.available_permits(), 2);
    }

    /// The other read fan-outs (type count, the live scan behind conditional
    /// create and SearchParameter reloads, type and instance `_history`) draw
    /// on the same budget as the SQL-on-FHIR scans.
    #[tokio::test(start_paused = true)]
    async fn other_read_fan_outs_share_the_scan_limit() {
        let (backend, client) = gauged_backend(2);
        let t = tenant("tenant-a");
        seed_patients(&backend, &client, &t, 12).await;
        for i in 0..3 {
            backend
                .create_or_update(
                    &t,
                    "Patient",
                    "p00",
                    json!({
                        "resourceType": "Patient",
                        "id": "p00",
                        "name": [{"family": format!("v{i}")}],
                    }),
                    FhirVersion::default(),
                )
                .await
                .expect("update Patient");
        }
        client.peak.store(0, Ordering::SeqCst);

        let scan = backend.resource_scan().expect("scan hook");
        let type_params = HistoryParams {
            pagination: Pagination {
                count: 100,
                mode: PaginationMode::Offset(0),
            },
            ..HistoryParams::new()
        };
        let instance_params = HistoryParams::new();
        let (scanned, counted, live, type_history, instance_history) = tokio::join!(
            async {
                scan.scan_resources(&t, "Patient")
                    .await
                    .expect("scan")
                    .collect::<Vec<_>>()
                    .await
            },
            backend.count(&t, Some("Patient")),
            backend.scan_live_resources(&t, "Patient"),
            backend.history_type(&t, "Patient", &type_params),
            backend.history_instance(&t, "Patient", "p00", &instance_params),
        );

        assert_eq!(scanned.len(), 12);
        assert!(scanned.iter().all(|r| r.is_ok()), "{scanned:?}");
        assert_eq!(counted.expect("count"), 12);
        assert_eq!(live.expect("live scan").len(), 12);
        // 12 creates and 3 updates; deletes are excluded, so every index body
        // is read to find out.
        assert_eq!(type_history.expect("type history").items.len(), 15);
        // p00: the create and the three updates.
        assert_eq!(instance_history.expect("instance history").items.len(), 4);

        let peak = client.peak.load(Ordering::SeqCst);
        assert!(
            peak <= 2,
            "peak {peak} GETs in flight exceeds the limit of 2"
        );
        assert!(peak >= 2, "peak {peak}: the test never overlapped any GETs");
        assert_eq!(client.in_flight.load(Ordering::SeqCst), 0);
        assert_eq!(backend.scan_limit.available_permits(), 2);
    }
}

/// The SQL-on-FHIR terminology store on S3 (#2185). The store contract runs
/// against MinIO in `tests/minio_s3_tests.rs`; these pin what only the mock
/// can show: where the objects live, that released generations are deleted,
/// and that a lost registry swap never drops a concurrent reference.
mod sof_terminology {
    use super::*;
    use crate::core::sof_terminology::SofTerminologyStore;
    use helios_sof::sqlquery::{TerminologyKind, TerminologyRelation};

    const BUCKET: &str = "test-bucket";
    const URL: &str = "http://example.org/vs";

    fn tenant(id: &str) -> TenantContext {
        TenantContext::new(TenantId::new(id), TenantPermissions::full_access())
    }

    fn vs(codes: &[&str]) -> TerminologyRelation {
        TerminologyRelation {
            kind: TerminologyKind::ValueSet,
            rows: codes.iter().map(|c| json!({"code": c})).collect(),
        }
    }

    fn setup() -> (Arc<MockS3Client>, S3Backend) {
        let mock = Arc::new(MockS3Client::with_buckets(&[BUCKET]));
        let backend = make_prefix_backend(mock.clone());
        (mock, backend)
    }

    fn terminology_keys(mock: &MockS3Client) -> Vec<String> {
        mock.keys(BUCKET)
            .into_iter()
            .filter(|k| k.contains("sof-terminology"))
            .collect()
    }

    #[tokio::test]
    async fn objects_live_under_the_tenants_bulk_root_and_go_with_the_last_reference() {
        let (mock, backend) = setup();
        let t = tenant("acme");
        backend
            .set_library_dependencies(&t, "a", vec![(URL.into(), vs(&["1"]))])
            .await
            .unwrap();
        backend
            .set_library_dependencies(&t, "b", vec![(URL.into(), vs(&["1", "2"]))])
            .await
            .unwrap();
        let keys = terminology_keys(&mock);
        assert_eq!(
            keys.len(),
            2,
            "registry + the one current generation: {keys:?}"
        );
        assert!(
            keys.iter()
                .all(|k| k.starts_with("acme/bulk/sof-terminology/")),
            "{keys:?}"
        );

        backend
            .set_library_dependencies(&t, "a", vec![])
            .await
            .unwrap();
        backend
            .set_library_dependencies(&t, "b", vec![])
            .await
            .unwrap();
        assert!(backend.load(&t, URL).await.unwrap().is_none());
        assert_eq!(
            terminology_keys(&mock),
            vec!["acme/bulk/sof-terminology/registry.json".to_string()],
            "only the (empty) registry remains"
        );
    }

    #[tokio::test]
    async fn purge_deletes_every_terminology_object_of_the_tenant() {
        let (mock, backend) = setup();
        for id in ["acme", "other"] {
            backend
                .set_library_dependencies(&tenant(id), "a", vec![(URL.into(), vs(&["1"]))])
                .await
                .unwrap();
        }
        backend.purge_tenant_data("acme").await.unwrap();
        let keys = terminology_keys(&mock);
        assert!(keys.iter().all(|k| k.starts_with("other/")), "{keys:?}");
        assert!(backend.load(&tenant("other"), URL).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn a_conflicting_conditional_write_is_retried() {
        let (mock, backend) = setup();
        mock.conflict_puts_at("acme/bulk/sof-terminology/registry.json", 3);
        backend
            .set_library_dependencies(&tenant("acme"), "a", vec![(URL.into(), vs(&["1"]))])
            .await
            .unwrap();
        assert_eq!(
            backend.load(&tenant("acme"), URL).await.unwrap(),
            Some(vs(&["1"]))
        );
    }

    #[tokio::test]
    async fn a_lost_swap_keeps_the_winners_reference() {
        let (mock, backend) = setup();
        let t = tenant("acme");
        let registry_key = "acme/bulk/sof-terminology/registry.json";
        backend
            .set_library_dependencies(&t, "a", vec![(URL.into(), vs(&["1"]))])
            .await
            .unwrap();

        // A concurrent writer adds Library b's reference to the same relation
        // between our read of the registry and our swap.
        let mut stolen: Value =
            serde_json::from_slice(&mock.object_body(BUCKET, registry_key).unwrap()).unwrap();
        stolen["version"] = json!(stolen["version"].as_u64().unwrap() + 1);
        stolen["registry"]["entries"][0]["libraries"] = json!(["a", "b"]);
        mock.steal_once(BUCKET, registry_key, serde_json::to_vec(&stolen).unwrap());

        // Releasing a must lose the swap, re-read, and leave b's reference.
        backend
            .set_library_dependencies(&t, "a", vec![])
            .await
            .unwrap();
        assert_eq!(backend.load(&t, URL).await.unwrap(), Some(vs(&["1"])));
        let puts = mock.recorded_puts();
        assert!(
            puts.iter()
                .filter(|p| p.key == registry_key)
                .all(|p| p.if_match.is_some() || p.if_none_match.as_deref() == Some("*")),
            "every registry write is conditional"
        );
    }
}

/// No-container unit tests for S3 peek-by-slice primitives (`page_bound` and
/// `scan_range`) on both V1 and V2 keyspaces using [`MockS3Client`].
#[cfg(feature = "R4")]
mod sof_peek_slices {
    use super::*;
    use crate::backends::s3::keyspace::KeyspaceLayout;
    use crate::core::sof_runner::{PageBound, SofError, ViewFilters, ViewSlice};
    use crate::sof::in_process::ResourceScan;
    use futures::StreamExt;
    use std::time::Duration;

    fn make_backend_for_layout(mock: Arc<MockS3Client>, layout: KeyspaceLayout) -> S3Backend {
        let config = S3BackendConfig {
            tenancy_mode: S3TenancyMode::PrefixPerTenant {
                bucket: "test-bucket".to_string(),
            },
            prefix: Some("hfs".to_string()),
            validate_buckets_on_startup: false,
            default_keyspace_layout: layout,
            ..Default::default()
        };
        S3Backend::with_client(config, mock).expect("create S3 backend")
    }

    #[tokio::test]
    async fn page_bound_and_scan_range_handle_tricky_ids_deep_history_and_tombstones_v1_and_v2() {
        for layout in [KeyspaceLayout::V1, KeyspaceLayout::V2] {
            let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
            let backend = make_backend_for_layout(mock.clone(), layout);
            let tenant = tenant("peek-tenant");

            // Seed tricky IDs + a tombstone + a distractor tenant.
            let live_ids = ["A", "a", "a-b", "a.b", "a0", "p-001", "p-002"];
            for id in live_ids {
                backend
                    .create(
                        &tenant,
                        "Patient",
                        json!({"resourceType": "Patient", "id": id, "gender": "female"}),
                        FhirVersion::R4,
                    )
                    .await
                    .unwrap();
            }

            // Create deep `_history/` (20 updates on Patient/a) to verify
            // delimited listing collapses `_history/` into one resource dir.
            let mut current = backend
                .read(&tenant, "Patient", "a")
                .await
                .unwrap()
                .unwrap();
            for rev in 1..=20 {
                current = backend
                    .update(
                        &tenant,
                        &current,
                        json!({
                            "resourceType": "Patient",
                            "id": "a",
                            "gender": if rev == 20 { "male" } else { "other" },
                            "name": [{"family": format!("Rev{rev}")}]
                        }),
                    )
                    .await
                    .unwrap();
            }

            // Seed and delete two tombstones.
            for del_id in ["0-del", "a-del"] {
                backend
                    .create(
                        &tenant,
                        "Patient",
                        json!({"resourceType": "Patient", "id": del_id}),
                        FhirVersion::R4,
                    )
                    .await
                    .unwrap();
                backend.delete(&tenant, "Patient", del_id).await.unwrap();
            }

            // Distractor tenant must not leak into bounds or rows.
            let other = super::tenant("other-tenant");
            backend
                .create(
                    &other,
                    "Patient",
                    json!({"resourceType": "Patient", "id": "other-pat"}),
                    FhirVersion::R4,
                )
                .await
                .unwrap();

            assert!(backend.supports_slices());
            let total_dirs = live_ids.len() + 2; // tombstones have directories

            // Walk with tiny page sizes (1, 2, 3) and exact boundary.
            for page_size in [1, 2, 3, total_dirs] {
                let lists_before = mock.recorded_lists().len();
                let mut cursor = String::new();
                let mut seen_dirs = 0usize;
                let mut seen_ids = Vec::new();
                loop {
                    let bound = backend
                        .page_bound(&tenant, "Patient", &cursor, page_size, None)
                        .await
                        .unwrap();
                    let Some(through) = bound.through.clone() else {
                        assert_eq!(bound.count, 0);
                        assert!(!bound.has_more);
                        break;
                    };
                    if !cursor.is_empty() {
                        assert!(
                            through > cursor,
                            "{layout:?} page_size={page_size}: cursor did not advance: {cursor} -> {through}"
                        );
                    }
                    seen_dirs += bound.count;
                    let mut stream = backend
                        .scan_range(
                            &tenant,
                            "Patient",
                            Some(FhirVersion::R4),
                            &cursor,
                            &through,
                            None,
                        )
                        .await
                        .unwrap();
                    while let Some(item) = stream.next().await {
                        let res = item.unwrap();
                        seen_ids.push(res["id"].as_str().unwrap().to_string());
                        if res["id"] == "a" {
                            assert_eq!(res["gender"], "male");
                            assert_eq!(res["name"][0]["family"], "Rev20");
                        }
                    }
                    if !bound.has_more {
                        break;
                    }
                    cursor = through;
                }
                assert_eq!(seen_dirs, total_dirs, "{layout:?} page_size={page_size}");

                // Every LIST issued during page_bound + scan_range MUST be a
                // delimited listing (`delimiter == "/"`), so `_history/` keys
                // never consume LIST entries.
                let all_lists = mock.recorded_lists();
                let lists = &all_lists[lists_before..];
                assert!(!lists.is_empty());
                assert!(
                    lists.iter().all(|l| l.delimiter.as_deref() == Some("/")),
                    "{layout:?}: expected only delimited listings, got {lists:?}"
                );

                // Every live ID appears exactly once, no tombstones, no foreign tenant.
                let mut sorted_seen = seen_ids.clone();
                sorted_seen.sort();
                let mut expected: Vec<String> = live_ids.iter().map(|s| (*s).to_string()).collect();
                expected.sort();
                assert_eq!(sorted_seen, expected, "{layout:?} page_size={page_size}");
            }

            // Determinism: two scans of the full range return the exact same order.
            let full_bound = backend
                .page_bound(&tenant, "Patient", "", total_dirs, None)
                .await
                .unwrap();
            assert_eq!(full_bound.count, total_dirs);
            assert!(!full_bound.has_more);
            let through = full_bound.through.unwrap();
            let run1: Vec<Value> = backend
                .scan_range(&tenant, "Patient", None, "", &through, None)
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .map(Result::unwrap)
                .collect();
            let run2: Vec<Value> = backend
                .scan_range(&tenant, "Patient", None, "", &through, None)
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .map(Result::unwrap)
                .collect();
            assert_eq!(
                run1, run2,
                "{layout:?}: ordered buffered scan must be deterministic"
            );
        }
    }

    #[tokio::test]
    async fn page_bound_handles_empty_type_max_zero_and_expired_budget() {
        for layout in [KeyspaceLayout::V1, KeyspaceLayout::V2] {
            let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
            let backend = make_backend_for_layout(mock.clone(), layout);
            let tenant = tenant("empty-tenant");

            let empty = backend
                .page_bound(&tenant, "Patient", "", 256, None)
                .await
                .unwrap();
            assert_eq!(
                empty,
                PageBound {
                    count: 0,
                    through: None,
                    has_more: false,
                }
            );

            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({"resourceType": "Patient", "id": "p1"}),
                    FhirVersion::R4,
                )
                .await
                .unwrap();
            let zero = backend
                .page_bound(&tenant, "Patient", "", 0, None)
                .await
                .unwrap();
            assert_eq!(
                zero,
                PageBound {
                    count: 0,
                    through: None,
                    has_more: true,
                }
            );

            let err = backend
                .page_bound(&tenant, "Patient", "", 10, Some(Duration::ZERO))
                .await
                .unwrap_err();
            assert!(
                matches!(err, SofError::Timeout(_)),
                "{layout:?}: expected SofError::Timeout, got {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn s3_sof_runner_g1_flatness_standin_v1_and_v2() {
        for layout in [KeyspaceLayout::V1, KeyspaceLayout::V2] {
            let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
            let backend = make_backend_for_layout(mock.clone(), layout);
            let tenant = tenant("g1-tenant");

            for i in 0..2_048 {
                backend
                    .create(
                        &tenant,
                        "Patient",
                        json!({
                            "resourceType": "Patient",
                            "id": format!("g1-{i:05}"),
                            "gender": if i % 2 == 0 { "female" } else { "male" }
                        }),
                        FhirVersion::R4,
                    )
                    .await
                    .unwrap();
            }

            let runner = backend.sof_runner().expect("S3 SOF runner");
            assert!(runner.supports_slices());

            let bound = runner
                .peek_page_bound(&tenant, "Patient", "", 256)
                .await
                .unwrap();
            assert_eq!(bound.count, 256);
            assert!(bound.has_more);
            let through = bound.through.unwrap();

            let view = json!({
                "resourceType": "ViewDefinition",
                "resource": "Patient",
                "status": "active",
                "select": [{"column": [{"name": "id", "path": "id"}]}]
            });
            let rows: Vec<Value> = runner
                .run_view(
                    &tenant,
                    view,
                    ViewFilters {
                        limit: Some(101),
                        slice: Some(ViewSlice::Range {
                            after: String::new(),
                            through,
                        }),
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .map(Result::unwrap)
                .collect();
            assert_eq!(rows.len(), 101, "{layout:?}: page 1 must satisfy limit+1");
        }
    }

    /// F2: an empty-but-truncated delimited page (e.g. a run of delete markers
    /// on a versioned bucket) must advance via `next_continuation_token`
    /// without ever treating the page as exhaustion or combining `start_after`
    /// with `continuation_token` — across `page_bound`, `scan_range`, and V2
    /// shard discovery.
    #[tokio::test]
    async fn empty_truncated_delimited_pages_resume_with_continuation_token_v1_and_v2() {
        use crate::backends::s3::keyspace::shard_segment;

        for layout in [KeyspaceLayout::V1, KeyspaceLayout::V2] {
            let mock = Arc::new(MockS3Client::with_buckets(&["test-bucket"]));
            let backend = make_backend_for_layout(mock.clone(), layout);
            let tenant = tenant("empty-page-tenant");

            let ids = ["p-1", "p-2", "p-3", "p-4", "p-5"];
            for id in ids {
                backend
                    .create(
                        &tenant,
                        "Patient",
                        json!({"resourceType": "Patient", "id": id, "gender": "female"}),
                        FhirVersion::R4,
                    )
                    .await
                    .unwrap();
            }

            let type_prefix = "hfs/empty-page-tenant/resources/Patient/";
            // Inject empty-but-truncated pages at the type prefix (covers V1
            // resource dir listing AND V2 shard discovery), and for V2 also on
            // the first patient's shard prefix.
            mock.empty_truncated_pages_at(type_prefix, 2);
            if layout == KeyspaceLayout::V2 {
                let shard = shard_segment("p-1");
                mock.empty_truncated_pages_at(&format!("{type_prefix}{shard}/"), 2);
            }

            let cursors_before = mock.recorded_delimited_cursors().len();

            // Walk all pages with page_size = 2 via page_bound + scan_range.
            let mut cursor = String::new();
            let mut seen = Vec::new();
            let mut total_counted = 0usize;
            loop {
                let bound = backend
                    .page_bound(&tenant, "Patient", &cursor, 2, None)
                    .await
                    .unwrap();
                let Some(through) = bound.through.clone() else {
                    assert_eq!(bound.count, 0);
                    assert!(!bound.has_more);
                    break;
                };
                total_counted += bound.count;
                let mut stream = backend
                    .scan_range(&tenant, "Patient", None, &cursor, &through, None)
                    .await
                    .unwrap();
                while let Some(item) = stream.next().await {
                    let res = item.unwrap();
                    seen.push(res["id"].as_str().unwrap().to_string());
                }
                if !bound.has_more {
                    break;
                }
                cursor = through;
            }

            assert_eq!(total_counted, ids.len(), "{layout:?}");
            seen.sort();
            let expected: Vec<String> = ids.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(seen, expected, "{layout:?}");

            // Verify continuation tokens were actually exercised and never
            // combined with `start_after`.
            let cursors = mock.recorded_delimited_cursors();
            let slice_cursors = &cursors[cursors_before..];
            assert!(
                slice_cursors.iter().any(|(_, _, tok)| tok.is_some()),
                "{layout:?}: expected continuation-token resume after empty truncated pages"
            );
            assert!(
                slice_cursors
                    .iter()
                    .all(|(_, sa, tok)| !(sa.is_some() && tok.is_some())),
                "{layout:?}: start_after and continuation_token must never be sent together: {slice_cursors:?}"
            );
        }
    }
}
