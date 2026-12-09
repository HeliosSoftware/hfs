//! How [`S3OutputStore`] reports a failing S3 client: classified like the S3
//! backend, with the object key and the provider text kept out of the error.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use super::{AccessTokenMode, S3OutputStore};
use crate::backends::s3::client::{
    ListObjectItem, ListObjectsResult, ObjectData, ObjectMetadata, S3Api, S3ClientError,
};
use crate::core::bulk_export::ExportJobId;
use crate::core::bulk_export_output::{ExportOutputStore, ExportPartKey};
use crate::error::{
    BackendError, OBJECT_STORE_ACCESS_TEXT, OBJECT_STORE_BUCKET_TEXT, OBJECT_STORE_CONFLICT_TEXT,
    OBJECT_STORE_THROTTLED_TEXT, OBJECT_STORE_UNAVAILABLE_TEXT, StorageError,
};
use crate::tenant::{TenantContext, TenantId, TenantPermissions};

const BUCKET: &str = "hfs-prod-phi";
const PROVIDER_TEXT: &str = "DispatchFailure connecting to 10.0.3.7:9000";
const TENANT: &str = "acme";

/// An `S3Api` whose one named operation fails with a fixed error. A listing
/// that is allowed to succeed returns a single object under the prefix, so a
/// failing delete is reached.
struct FailingS3 {
    operation: &'static str,
    error: S3ClientError,
}

impl FailingS3 {
    fn outcome<T>(&self, operation: &str, value: T) -> Result<T, S3ClientError> {
        if self.operation == operation {
            Err(self.error.clone())
        } else {
            Ok(value)
        }
    }
}

fn metadata() -> ObjectMetadata {
    ObjectMetadata {
        etag: None,
        last_modified: None,
        size: 0,
    }
}

#[async_trait]
impl S3Api for FailingS3 {
    async fn head_bucket(&self, _bucket: &str) -> Result<(), S3ClientError> {
        Ok(())
    }

    async fn head_object(
        &self,
        _bucket: &str,
        _key: &str,
    ) -> Result<Option<ObjectMetadata>, S3ClientError> {
        Ok(None)
    }

    async fn get_object(
        &self,
        _bucket: &str,
        _key: &str,
    ) -> Result<Option<ObjectData>, S3ClientError> {
        self.outcome("get", None)
    }

    async fn put_object(
        &self,
        _bucket: &str,
        _key: &str,
        _body: Vec<u8>,
        _content_type: Option<&str>,
        _if_match: Option<&str>,
        _if_none_match: Option<&str>,
    ) -> Result<ObjectMetadata, S3ClientError> {
        self.outcome("put", metadata())
    }

    async fn delete_object(&self, _bucket: &str, _key: &str) -> Result<(), S3ClientError> {
        self.outcome("delete", ())
    }

    async fn list_objects(
        &self,
        _bucket: &str,
        prefix: &str,
        _continuation: Option<&str>,
        _max_keys: Option<i32>,
    ) -> Result<ListObjectsResult, S3ClientError> {
        self.outcome(
            "list",
            ListObjectsResult {
                items: vec![ListObjectItem {
                    key: format!("{prefix}output-Patient-0-1.ndjson"),
                    etag: None,
                    last_modified: None,
                    size: 0,
                }],
                next_continuation_token: None,
            },
        )
    }

    async fn list_common_prefixes(
        &self,
        _bucket: &str,
        _prefix: &str,
        _delimiter: &str,
    ) -> Result<Vec<String>, S3ClientError> {
        Ok(Vec::new())
    }

    async fn presign_get(
        &self,
        _bucket: &str,
        _key: &str,
        _ttl: Duration,
    ) -> Result<String, S3ClientError> {
        self.outcome("presign", "https://example.invalid/part".to_string())
    }
}

fn failing_store(
    scratch: &std::path::Path,
    operation: &'static str,
    error: S3ClientError,
) -> S3OutputStore {
    S3OutputStore::new(
        Arc::new(FailingS3 { operation, error }) as Arc<dyn S3Api>,
        BUCKET,
        "http://localhost:8080",
        AccessTokenMode::Auto,
        Duration::from_secs(60),
    )
    .with_scratch_dir(scratch)
}

fn unreachable_error() -> S3ClientError {
    S3ClientError::Unavailable(PROVIDER_TEXT.to_string())
}

fn part_key(job: &ExportJobId) -> ExportPartKey {
    ExportPartKey::output(TENANT, job.clone(), "Patient", 0, 1)
}

/// Asserts `Unavailable` from the `s3` backend carrying exactly `text`, and
/// nothing that names the object, the bucket or the provider.
fn assert_unavailable(error: StorageError, text: &str, job: &ExportJobId) {
    let rendered = error.to_string();
    match error {
        StorageError::Backend(BackendError::Unavailable {
            backend_name,
            message,
        }) => {
            assert_eq!(backend_name, "s3");
            assert_eq!(message, text);
        }
        other => panic!("expected Unavailable, got {other:?}"),
    }
    for leaked in [
        PROVIDER_TEXT,
        "10.0.3.7",
        BUCKET,
        job.as_str(),
        "/exports/",
        "ndjson",
    ] {
        assert!(!rendered.contains(leaked), "{rendered:?} has {leaked:?}");
    }
}

#[tokio::test]
async fn a_failed_upload_is_unavailable_without_key_or_provider_text() {
    let scratch = tempfile::tempdir().unwrap();
    let store = failing_store(scratch.path(), "put", unreachable_error());
    let job = ExportJobId::new();
    let key = part_key(&job);
    let mut writer = store.open_writer(&key).await.unwrap();
    writer.write_line("{}").await.unwrap();

    let error = store.finalize_part(&key, writer).await.unwrap_err();
    assert_unavailable(error, OBJECT_STORE_UNAVAILABLE_TEXT, &job);
}

#[tokio::test]
async fn a_failed_presign_is_unavailable_without_key_or_provider_text() {
    let scratch = tempfile::tempdir().unwrap();
    let store = failing_store(scratch.path(), "presign", unreachable_error());
    let job = ExportJobId::new();

    let error = store
        .download_url(&part_key(&job), Duration::from_secs(30))
        .await
        .unwrap_err();
    assert_unavailable(error, OBJECT_STORE_UNAVAILABLE_TEXT, &job);
}

#[tokio::test]
async fn a_failed_read_is_unavailable_without_key_or_provider_text() {
    let scratch = tempfile::tempdir().unwrap();
    let store = failing_store(scratch.path(), "get", unreachable_error());
    let job = ExportJobId::new();

    let error = store
        .open_reader(&part_key(&job))
        .await
        .err()
        .expect("the read fails");
    assert_unavailable(error, OBJECT_STORE_UNAVAILABLE_TEXT, &job);
}

#[tokio::test]
async fn a_failed_job_delete_is_unavailable_without_key_or_provider_text() {
    let tenant = TenantContext::new(TenantId::new(TENANT), TenantPermissions::full_access());
    for operation in ["list", "delete"] {
        let scratch = tempfile::tempdir().unwrap();
        let store = failing_store(scratch.path(), operation, unreachable_error());
        let job = ExportJobId::new();

        let error = store.delete_job_outputs(&tenant, &job).await.unwrap_err();
        assert_unavailable(error, OBJECT_STORE_UNAVAILABLE_TEXT, &job);
    }
}

#[tokio::test]
async fn a_failed_tenant_delete_is_unavailable_without_key_or_provider_text() {
    for operation in ["list", "delete"] {
        let scratch = tempfile::tempdir().unwrap();
        let store = failing_store(scratch.path(), operation, unreachable_error());

        let error = store.delete_tenant_outputs(TENANT).await.unwrap_err();
        assert_unavailable(error, OBJECT_STORE_UNAVAILABLE_TEXT, &ExportJobId::new());
    }
}

#[tokio::test]
async fn each_transient_client_error_keeps_its_own_fixed_sentence() {
    let cases = [
        (
            S3ClientError::Throttled(PROVIDER_TEXT.to_string()),
            OBJECT_STORE_THROTTLED_TEXT,
        ),
        (
            S3ClientError::ConditionalConflict(PROVIDER_TEXT.to_string()),
            OBJECT_STORE_CONFLICT_TEXT,
        ),
        (
            S3ClientError::AccessDenied(PROVIDER_TEXT.to_string()),
            OBJECT_STORE_ACCESS_TEXT,
        ),
        (
            S3ClientError::BucketNotFound(PROVIDER_TEXT.to_string()),
            OBJECT_STORE_BUCKET_TEXT,
        ),
    ];
    for (client_error, text) in cases {
        let scratch = tempfile::tempdir().unwrap();
        let store = failing_store(scratch.path(), "get", client_error);
        let job = ExportJobId::new();

        let error = store
            .open_reader(&part_key(&job))
            .await
            .err()
            .expect("the read fails");
        assert_unavailable(error, text, &job);
    }
}

#[tokio::test]
async fn a_missing_export_object_is_reported_without_its_key() {
    let scratch = tempfile::tempdir().unwrap();
    let store = failing_store(scratch.path(), "none", unreachable_error());
    let job = ExportJobId::new();

    let error = store
        .open_reader(&part_key(&job))
        .await
        .err()
        .expect("the object is absent");
    let rendered = error.to_string();
    assert!(
        matches!(error, StorageError::Backend(BackendError::Internal { .. })),
        "{error:?}"
    );
    assert!(!rendered.contains(job.as_str()), "{rendered}");
    assert!(!rendered.contains("ndjson"), "{rendered}");
}
