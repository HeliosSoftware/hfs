//! S3-backed [`ExportOutputStore`] for multi-instance bulk export.
//!
//! Output NDJSON parts are uploaded to S3-compatible object storage; download
//! URLs are pre-signed `GET` URLs (no token required) by default, or
//! HFS-served URLs when the operator forces token-based access.
//!
//! A part is buffered in a local scratch file between `open_writer` and
//! `finalize_part`, and that scratch file is nested per job
//! (`{scratch}/{tenant}/{job_id}/…`) exactly like the local-filesystem store.
//! A writer whose task is cancelled (lost lease, shutdown) never reaches the
//! `remove_file` in `finalize_part`, so the nesting is what makes the orphan
//! recoverable: [`ExportOutputStore::delete_job_outputs`] removes the whole
//! job directory, which the job-retention sweep already calls.
//!
//! Scratch left by a process that was killed is out of reach of that sweep
//! once the scratch directory changes between runs. A caller that gives the
//! store a directory with a stable path clears it at startup with
//! [`S3OutputStore::reset_scratch_dir`].

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::core::bulk_export::ExportJobId;
use crate::core::bulk_export_output::{
    DownloadUrl, ExportOutputStore, ExportPartKey, ExportPartWriter, FinalizedPart,
};
use crate::error::{BackendError, StorageError, StorageResult};
use crate::tenant::{TenantContext, tenant_path_segment};

use super::backend::S3Backend;
use super::client::{S3Api, S3ClientError};

/// Manifest access-token posture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessTokenMode {
    /// Pre-signed URLs when supported (default).
    Auto,
    /// Always HFS-served URLs requiring the kickoff Bearer token.
    AlwaysToken,
    /// Always pre-signed URLs.
    AlwaysPresigned,
}

impl AccessTokenMode {
    /// Parses the `HFS_BULK_EXPORT_REQUIRES_ACCESS_TOKEN` value.
    pub fn parse(s: &str) -> Self {
        match s {
            "true" => Self::AlwaysToken,
            "false" => Self::AlwaysPresigned,
            _ => Self::Auto,
        }
    }
}

/// An [`ExportOutputStore`] backed by S3-compatible object storage.
pub struct S3OutputStore {
    client: Arc<dyn S3Api>,
    bucket: String,
    base_url: String,
    access_token_mode: AccessTokenMode,
    file_url_ttl: Duration,
    /// Local scratch root for in-flight (pre-finalize) part files.
    scratch: ScratchRoot,
}

/// Where in-flight part files are buffered.
///
/// Scratch files hold export output, patient data included, until it is
/// uploaded. On Unix every directory the store creates under the root is
/// `0700` and every part file `0600`.
#[derive(Clone)]
enum ScratchRoot {
    /// The store's own directory under the system temp directory.
    Private(Arc<Mutex<PrivateScratch>>),
    /// A directory chosen with [`S3OutputStore::with_scratch_dir`]. It is
    /// created owner-only when missing; an existing one is left as it is.
    Fixed(PathBuf),
}

impl ScratchRoot {
    /// The current root, whether or not it exists on disk.
    fn path(&self) -> PathBuf {
        match self {
            Self::Private(state) => lock_scratch(state).path.clone(),
            Self::Fixed(path) => path.clone(),
        }
    }

    /// The root a new part is written under.
    ///
    /// A private root that is gone, or that is no longer the directory the
    /// store made (another owner, a link, or open to group or others), is
    /// replaced by a fresh private directory under a new random name; the old
    /// name is never created again.
    fn for_new_part(&self) -> std::io::Result<PathBuf> {
        match self {
            Self::Private(state) => {
                let mut state = lock_scratch(state);
                if !state.is_intact() {
                    let fresh = PrivateScratch::create()?;
                    tracing::warn!(
                        previous = %state.path.display(),
                        current = %fresh.path.display(),
                        "the export scratch directory was missing or no longer private; using a new one"
                    );
                    *state = fresh;
                }
                Ok(state.path.clone())
            }
            Self::Fixed(path) => Ok(path.clone()),
        }
    }
}

fn lock_scratch(state: &Mutex<PrivateScratch>) -> MutexGuard<'_, PrivateScratch> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A random-named scratch directory under the system temp directory,
/// owner-only on Unix and removed when dropped.
struct PrivateScratch {
    path: PathBuf,
    /// `None` while no directory could be created; `path` then names nothing.
    dir: Option<tempfile::TempDir>,
    /// The owner the directory was created with.
    #[cfg(unix)]
    owner: Option<u32>,
}

impl PrivateScratch {
    fn create() -> std::io::Result<Self> {
        let mut builder = tempfile::Builder::new();
        builder.prefix("hfs-export-scratch-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir()?;
        #[cfg(unix)]
        let owner = Some(private_dir_owner(dir.path()).ok_or_else(|| {
            std::io::Error::other(format!(
                "scratch directory {} is not owner-only",
                dir.path().display()
            ))
        })?);
        Ok(Self {
            path: dir.path().to_path_buf(),
            dir: Some(dir),
            #[cfg(unix)]
            owner,
        })
    }

    /// A placeholder for a directory that could not be created. The next
    /// part tries again, under another name.
    fn unavailable() -> Self {
        Self {
            path: std::env::temp_dir().join(format!(
                "hfs-export-scratch-{}",
                uuid::Uuid::new_v4().simple()
            )),
            dir: None,
            #[cfg(unix)]
            owner: None,
        }
    }

    /// Whether `path` is still the directory this value created.
    fn is_intact(&self) -> bool {
        if self.dir.is_none() {
            return false;
        }
        #[cfg(unix)]
        {
            self.owner.is_some() && private_dir_owner(&self.path) == self.owner
        }
        #[cfg(not(unix))]
        {
            self.path.is_dir()
        }
    }
}

/// The owner of `dir` when it is a real directory (not a link to one) closed
/// to group and others.
#[cfg(unix)]
fn private_dir_owner(dir: &Path) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(dir).ok()?;
    (metadata.is_dir() && metadata.mode() & 0o077 == 0).then(|| metadata.uid())
}

/// Creates `dir` and any missing parents owner-only (`0700`) on Unix.
/// Elsewhere it behaves as `create_dir_all`. An existing directory is left
/// untouched.
fn create_private_dir_all(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Opens an empty part file at `path` for writing.
///
/// On Unix the file is created owner-only (`0600`) and exclusively, so a link
/// at `path` is never followed; a file or link already there is removed
/// first. Elsewhere an existing file is truncated.
fn create_part_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.create_new(true).mode(0o600);
        match options.open(path) {
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                std::fs::remove_file(path)?;
                options.open(path)
            }
            result => result,
        }
    }
    #[cfg(not(unix))]
    {
        options.create(true).truncate(true).open(path)
    }
}

impl S3OutputStore {
    /// Creates a new S3 output store.
    pub fn new(
        client: Arc<dyn S3Api>,
        bucket: impl Into<String>,
        base_url: impl Into<String>,
        access_token_mode: AccessTokenMode,
        file_url_ttl: Duration,
    ) -> Self {
        // The scratch files hold export output, patient data included, until
        // it is uploaded. A fixed path under the shared temp directory could
        // be created first by another local user, who would then read the
        // files or plant links among them; a private directory (random name,
        // owner-only on Unix) cannot.
        let private_scratch = PrivateScratch::create().unwrap_or_else(|error| {
            tracing::warn!(%error, "could not create a private export scratch directory");
            PrivateScratch::unavailable()
        });
        Self {
            client,
            bucket: bucket.into(),
            base_url: base_url.into(),
            access_token_mode,
            file_url_ttl,
            scratch: ScratchRoot::Private(Arc::new(Mutex::new(private_scratch))),
        }
    }

    /// Overrides the local scratch directory used for in-flight parts.
    ///
    /// Defaults to a private directory created under the system temp
    /// directory for this store, and removed with it.
    pub fn with_scratch_dir(mut self, scratch_dir: impl Into<PathBuf>) -> Self {
        self.scratch = ScratchRoot::Fixed(scratch_dir.into());
        self
    }

    /// The local scratch directory holding this store's in-flight parts.
    ///
    /// The default private directory is replaced by a new one when it goes
    /// missing, so this is the directory in use at the time of the call.
    pub fn scratch_dir(&self) -> PathBuf {
        self.scratch.path()
    }

    /// Empties `dir` and leaves it as an empty directory, owner-only on Unix,
    /// ready for [`Self::with_scratch_dir`].
    ///
    /// Everything already in `dir` is deleted: it is the scratch an earlier
    /// process left behind when it was killed, which no job can reach any
    /// more. `dir` must therefore belong to one running process at a time.
    /// A symbolic link at `dir` is removed, not followed.
    pub fn reset_scratch_dir(dir: &Path) -> std::io::Result<()> {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(dir)
        }
        #[cfg(not(unix))]
        {
            std::fs::create_dir(dir)
        }
    }

    /// The S3 object key for a finalized part.
    fn object_key(key: &ExportPartKey) -> String {
        format!(
            "{}/{}-{}-{}-{}.ndjson",
            Self::job_prefix(&key.tenant_id, &key.job_id).trim_end_matches('/'),
            key.file_type,
            key.resource_type,
            key.part_index,
            key.fencing_token
        )
    }

    /// The S3 key prefix covering every export of a tenant: one component per
    /// tenant id, so a hierarchical id never sits inside another's sweep.
    fn tenant_prefix(tenant_id: &str) -> String {
        format!("{}/exports/", tenant_path_segment(tenant_id))
    }

    /// The S3 key prefix covering all parts of a job.
    fn job_prefix(tenant_id: &str, job_id: &ExportJobId) -> String {
        format!("{}{}/", Self::tenant_prefix(tenant_id), job_id)
    }

    /// The local scratch directory holding every in-flight part of a job.
    ///
    /// Nested (rather than encoded into a flat file name) so that
    /// [`ExportOutputStore::delete_job_outputs`] can remove a whole job's
    /// leftovers in one call, including parts whose writer was cancelled
    /// before `finalize_part` could clean up.
    fn job_scratch_dir(&self, tenant_id: &str, job_id: &ExportJobId) -> PathBuf {
        self.scratch
            .path()
            .join(Self::job_scratch_subdir(tenant_id, job_id))
    }

    /// A job's scratch directory, relative to the scratch root.
    fn job_scratch_subdir(tenant_id: &str, job_id: &ExportJobId) -> PathBuf {
        Path::new(&tenant_path_segment(tenant_id)).join(job_id.as_str())
    }

    /// The scratch file name of an in-flight part.
    fn scratch_file_name(key: &ExportPartKey) -> String {
        format!(
            "{}-{}-{}-{}.tmp",
            key.file_type, key.resource_type, key.part_index, key.fencing_token
        )
    }

    /// The local scratch path for an in-flight part.
    fn scratch_path(&self, key: &ExportPartKey) -> PathBuf {
        self.job_scratch_dir(&key.tenant_id, &key.job_id)
            .join(Self::scratch_file_name(key))
    }
}

fn s3_err(message: String) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "s3-output".to_string(),
        message,
        source: None,
    })
}

/// Classifies an S3 client failure the way the S3 backend does, so a throttled
/// or unreachable object store is `Unavailable` instead of `Internal`.
///
/// The operation and the object key or prefix go to the log; the returned
/// error carries neither.
fn client_err(operation: &'static str, key: &str, error: S3ClientError) -> StorageError {
    tracing::warn!(operation, key, "S3 export output request failed");
    S3Backend::map_s3_client_error(error)
}

#[async_trait]
impl ExportOutputStore for S3OutputStore {
    async fn open_writer(&self, key: &ExportPartKey) -> StorageResult<ExportPartWriter> {
        key.check_components()?;
        let scratch = self.scratch.clone();
        let job_subdir = Self::job_scratch_subdir(&key.tenant_id, &key.job_id);
        let file_name = Self::scratch_file_name(key);
        let file = tokio::task::spawn_blocking(move || -> Result<std::fs::File, String> {
            let root = scratch
                .for_new_part()
                .map_err(|e| format!("create scratch root: {e}"))?;
            let dir = root.join(job_subdir);
            create_private_dir_all(&dir)
                .map_err(|e| format!("create scratch dir {}: {e}", dir.display()))?;
            let path = dir.join(file_name);
            create_part_file(&path)
                .map_err(|e| format!("create scratch file {}: {e}", path.display()))
        })
        .await
        .map_err(|e| s3_err(format!("create scratch file: {e}")))?
        .map_err(s3_err)?;
        let boxed: std::pin::Pin<Box<dyn AsyncWrite + Send>> =
            Box::pin(tokio::fs::File::from_std(file));
        Ok(ExportPartWriter::new(boxed))
    }

    async fn finalize_part(
        &self,
        key: &ExportPartKey,
        mut writer: ExportPartWriter,
    ) -> StorageResult<FinalizedPart> {
        use tokio::io::AsyncWriteExt;
        key.check_components()?;
        writer
            .writer
            .flush()
            .await
            .map_err(|e| s3_err(format!("flush scratch file: {e}")))?;
        writer
            .writer
            .shutdown()
            .await
            .map_err(|e| s3_err(format!("close scratch file: {e}")))?;
        let line_count = writer.line_count;
        let byte_count = writer.byte_count;
        drop(writer);

        let path = self.scratch_path(key);
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|e| s3_err(format!("read scratch file {}: {e}", path.display())))?;
        let object_key = Self::object_key(key);
        self.client
            .put_object(
                &self.bucket,
                &object_key,
                bytes,
                Some("application/fhir+ndjson"),
                None,
                None,
            )
            .await
            .map_err(|e| client_err("upload", &object_key, e))?;
        // Best-effort cleanup of the scratch file.
        let _ = tokio::fs::remove_file(&path).await;

        Ok(FinalizedPart {
            key: key.clone(),
            resource_type: key.resource_type.clone(),
            line_count,
            size_bytes: byte_count,
        })
    }

    async fn download_url(&self, key: &ExportPartKey, ttl: Duration) -> StorageResult<DownloadUrl> {
        key.check_components()?;
        match self.access_token_mode {
            AccessTokenMode::AlwaysToken => Ok(DownloadUrl {
                url: format!(
                    "{}/export-file/{}/{}-{}",
                    self.base_url.trim_end_matches('/'),
                    key.job_id,
                    key.resource_type,
                    key.part_index
                ),
                requires_access_token: true,
            }),
            AccessTokenMode::Auto | AccessTokenMode::AlwaysPresigned => {
                let object_key = Self::object_key(key);
                let effective_ttl = if ttl.is_zero() {
                    self.file_url_ttl
                } else {
                    ttl
                };
                let url = self
                    .client
                    .presign_get(&self.bucket, &object_key, effective_ttl)
                    .await
                    .map_err(|e| client_err("presign", &object_key, e))?;
                Ok(DownloadUrl {
                    url,
                    requires_access_token: false,
                })
            }
        }
    }

    async fn open_reader(
        &self,
        key: &ExportPartKey,
    ) -> StorageResult<std::pin::Pin<Box<dyn AsyncRead + Send>>> {
        key.check_components()?;
        let object_key = Self::object_key(key);
        let data = self
            .client
            .get_object(&self.bucket, &object_key)
            .await
            .map_err(|e| client_err("get", &object_key, e))?
            .ok_or_else(|| {
                tracing::warn!(key = %object_key, "export object not found");
                s3_err("export object not found".to_string())
            })?;
        Ok(Box::pin(std::io::Cursor::new(data.bytes)))
    }

    async fn delete_job_outputs(
        &self,
        tenant: &TenantContext,
        job_id: &ExportJobId,
    ) -> StorageResult<()> {
        let prefix = Self::job_prefix(tenant.tenant_id().as_str(), job_id);
        let mut continuation: Option<String> = None;
        loop {
            let page = self
                .client
                .list_objects(&self.bucket, &prefix, continuation.as_deref(), Some(1000))
                .await
                .map_err(|e| client_err("list", &prefix, e))?;
            for item in &page.items {
                self.client
                    .delete_object(&self.bucket, &item.key)
                    .await
                    .map_err(|e| client_err("delete", &item.key, e))?;
            }
            match page.next_continuation_token {
                Some(token) => continuation = Some(token),
                None => break,
            }
        }
        // Also drop any local scratch left behind by a part whose writer was
        // cancelled before `finalize_part` removed it.
        delete_dir_idempotent(&self.job_scratch_dir(tenant.tenant_id().as_str(), job_id)).await
    }

    async fn delete_tenant_outputs(&self, tenant_id: &str) -> StorageResult<()> {
        if tenant_id.is_empty() || tenant_id == ".." || tenant_id == "." {
            return Err(s3_err(format!(
                "refusing tenant output prefix {tenant_id:?}"
            )));
        }
        let prefix = Self::tenant_prefix(tenant_id);
        let mut continuation: Option<String> = None;
        loop {
            let page = self
                .client
                .list_objects(&self.bucket, &prefix, continuation.as_deref(), Some(1000))
                .await
                .map_err(|e| client_err("list", &prefix, e))?;
            for item in &page.items {
                self.client
                    .delete_object(&self.bucket, &item.key)
                    .await
                    .map_err(|e| client_err("delete", &item.key, e))?;
            }
            match page.next_continuation_token {
                Some(token) => continuation = Some(token),
                None => break,
            }
        }
        delete_dir_idempotent(&self.scratch.path().join(tenant_path_segment(tenant_id))).await
    }
}

/// Removes a directory if it exists; a missing directory is `Ok`.
async fn delete_dir_idempotent(dir: &Path) -> StorageResult<()> {
    match tokio::fs::remove_dir_all(dir).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(s3_err(format!("remove scratch dir {}: {e}", dir.display()))),
    }
}

#[cfg(test)]
#[path = "output_store_error_tests.rs"]
mod error_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::s3::client::{
        ListObjectItem, ListObjectsResult, ObjectData, ObjectMetadata, S3ClientError,
    };
    use crate::core::bulk_submit::SubmissionId;
    use crate::core::bulk_submit_input::submission_output_job_id;
    use crate::core::bulk_submit_output::submit_artifact_key;
    use crate::tenant::{TenantId, TenantPermissions};
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use tokio::io::AsyncReadExt;

    const BUCKET: &str = "test-bucket";

    /// A minimal in-process `S3Api` — enough object storage to exercise the
    /// output store's upload, read and prefix-delete paths without an AWS
    /// account, following the convention of the mock in `s3/tests.rs`.
    #[derive(Default)]
    struct MockS3 {
        objects: Mutex<BTreeMap<String, Vec<u8>>>,
    }

    impl MockS3 {
        fn keys(&self) -> Vec<String> {
            self.objects.lock().unwrap().keys().cloned().collect()
        }
    }

    fn metadata(size: usize) -> ObjectMetadata {
        ObjectMetadata {
            etag: Some("etag-1".to_string()),
            last_modified: None,
            size: size as i64,
        }
    }

    #[async_trait]
    impl S3Api for MockS3 {
        async fn head_bucket(&self, _bucket: &str) -> Result<(), S3ClientError> {
            Ok(())
        }

        async fn head_object(
            &self,
            _bucket: &str,
            key: &str,
        ) -> Result<Option<ObjectMetadata>, S3ClientError> {
            Ok(self
                .objects
                .lock()
                .unwrap()
                .get(key)
                .map(|body| metadata(body.len())))
        }

        async fn get_object(
            &self,
            _bucket: &str,
            key: &str,
        ) -> Result<Option<ObjectData>, S3ClientError> {
            Ok(self
                .objects
                .lock()
                .unwrap()
                .get(key)
                .map(|body| ObjectData {
                    bytes: body.clone(),
                    metadata: metadata(body.len()),
                }))
        }

        async fn put_object(
            &self,
            _bucket: &str,
            key: &str,
            body: Vec<u8>,
            _content_type: Option<&str>,
            _if_match: Option<&str>,
            _if_none_match: Option<&str>,
        ) -> Result<ObjectMetadata, S3ClientError> {
            let size = body.len();
            self.objects.lock().unwrap().insert(key.to_string(), body);
            Ok(metadata(size))
        }

        async fn delete_object(&self, _bucket: &str, key: &str) -> Result<(), S3ClientError> {
            self.objects.lock().unwrap().remove(key);
            Ok(())
        }

        async fn list_objects(
            &self,
            _bucket: &str,
            prefix: &str,
            _continuation: Option<&str>,
            _max_keys: Option<i32>,
        ) -> Result<ListObjectsResult, S3ClientError> {
            let items = self
                .objects
                .lock()
                .unwrap()
                .iter()
                .filter(|(key, _)| key.starts_with(prefix))
                .map(|(key, body)| ListObjectItem {
                    key: key.clone(),
                    etag: None,
                    last_modified: None,
                    size: body.len() as i64,
                })
                .collect();
            Ok(ListObjectsResult {
                items,
                next_continuation_token: None,
            })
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
            key: &str,
            _ttl: Duration,
        ) -> Result<String, S3ClientError> {
            Ok(format!(
                "https://example.invalid/{key}?X-Amz-Signature=mock"
            ))
        }
    }

    /// A store whose scratch directory is a private temp dir, plus the mock it
    /// uploads to.
    fn test_store(scratch: &std::path::Path) -> (S3OutputStore, Arc<MockS3>) {
        let client = Arc::new(MockS3::default());
        let store = S3OutputStore::new(
            client.clone() as Arc<dyn S3Api>,
            BUCKET,
            "http://localhost:8080",
            AccessTokenMode::Auto,
            Duration::from_secs(60),
        )
        .with_scratch_dir(scratch);
        (store, client)
    }

    fn tenant(id: &str) -> TenantContext {
        TenantContext::new(TenantId::new(id), TenantPermissions::full_access())
    }

    #[tokio::test]
    async fn a_resource_type_that_is_not_one_component_is_refused() {
        let scratch = tempfile::tempdir().unwrap();
        let (store, _client) = test_store(&scratch.path().join("scratch"));
        for bad in ["a/b", "..", "../../escape", "/abs", "Patient.tmp", ""] {
            let key = ExportPartKey::output("t1", ExportJobId::new(), bad, 0, 1);
            assert!(store.open_writer(&key).await.is_err(), "{bad:?}");
            assert!(store.open_reader(&key).await.is_err(), "{bad:?}");
            assert!(
                store
                    .download_url(&key, Duration::from_secs(60))
                    .await
                    .is_err(),
                "{bad:?}"
            );
        }
        assert!(!scratch.path().join("scratch").exists());
    }

    #[tokio::test]
    async fn scratch_files_are_nested_under_tenant_and_job() {
        let scratch = tempfile::tempdir().unwrap();
        let (store, _client) = test_store(scratch.path());
        let job = ExportJobId::new();
        let key = ExportPartKey::output("t1", job.clone(), "Patient", 0, 1);

        let expected_dir = scratch.path().join("t1").join(job.as_str());
        assert_eq!(store.job_scratch_dir("t1", &job), expected_dir);
        assert_eq!(
            store.scratch_path(&key),
            expected_dir.join("output-Patient-0-1.tmp")
        );
    }

    #[tokio::test]
    async fn purging_a_tenant_leaves_a_hierarchical_siblings_objects() {
        let scratch = tempfile::tempdir().unwrap();
        let (store, client) = test_store(scratch.path());
        let mut keys = Vec::new();
        for tenant in ["t1", "t1/exports"] {
            let key = ExportPartKey::output(tenant, ExportJobId::new(), "Patient", 0, 1);
            let mut writer = store.open_writer(&key).await.unwrap();
            writer.write_line("{}").await.unwrap();
            store.finalize_part(&key, writer).await.unwrap();
            keys.push(key);
        }
        let child_key = S3OutputStore::object_key(&keys[1]);
        assert!(
            child_key.starts_with("t1%2Fexports/exports/"),
            "{child_key}"
        );

        store.delete_tenant_outputs("t1").await.unwrap();
        assert_eq!(client.keys(), vec![child_key.clone()]);
        assert!(!scratch.path().join("t1").exists());

        store.delete_tenant_outputs("t1/exports").await.unwrap();
        assert!(client.keys().is_empty());
    }

    /// The default scratch directory is private to the store: not a fixed
    /// path another local user could create first, owner-only on Unix, and
    /// removed with the store.
    #[tokio::test]
    async fn the_default_scratch_directory_is_private_to_the_store() {
        let new_store = || {
            S3OutputStore::new(
                Arc::new(MockS3::default()) as Arc<dyn S3Api>,
                BUCKET,
                "http://localhost:8080",
                AccessTokenMode::Auto,
                Duration::from_secs(60),
            )
        };
        let store = new_store();
        let other = new_store();
        let dir = store.scratch.path();
        assert_ne!(dir, std::env::temp_dir().join("hfs-export-scratch"));
        assert_ne!(dir, other.scratch.path());
        assert!(dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "scratch dir mode {mode:o}");
        }

        let key = ExportPartKey::output("t1", ExportJobId::new(), "Patient", 0, 1);
        let mut writer = store.open_writer(&key).await.unwrap();
        writer.write_line("{}").await.unwrap();
        store.finalize_part(&key, writer).await.unwrap();

        drop(store);
        assert!(
            !dir.exists(),
            "the private scratch directory outlived its store"
        );
    }

    fn default_store() -> (S3OutputStore, Arc<MockS3>) {
        let client = Arc::new(MockS3::default());
        let store = S3OutputStore::new(
            client.clone() as Arc<dyn S3Api>,
            BUCKET,
            "http://localhost:8080",
            AccessTokenMode::Auto,
            Duration::from_secs(60),
        );
        (store, client)
    }

    #[cfg(unix)]
    fn mode_of(path: &std::path::Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        let metadata = std::fs::symlink_metadata(path).unwrap();
        metadata.permissions().mode() & 0o777
    }

    /// A default scratch root removed while the store is running is replaced
    /// by a fresh private directory under another name, and the part is still
    /// written and uploaded.
    #[tokio::test]
    async fn a_removed_default_scratch_root_is_replaced_by_a_fresh_private_one() {
        let (store, client) = default_store();
        let original = store.scratch.path();
        std::fs::remove_dir_all(&original).unwrap();

        let job = ExportJobId::new();
        let key = ExportPartKey::output("t1", job.clone(), "Patient", 0, 1);
        let mut writer = store.open_writer(&key).await.unwrap();

        let current = store.scratch.path();
        assert_ne!(current, original);
        assert!(!original.exists(), "the old scratch name was recreated");
        let part = store.scratch_path(&key);
        assert!(part.starts_with(&current));
        assert!(part.is_file());
        #[cfg(unix)]
        {
            assert_eq!(mode_of(&current), 0o700);
            assert_eq!(mode_of(&current.join("t1")), 0o700);
            assert_eq!(mode_of(&store.job_scratch_dir("t1", &job)), 0o700);
            assert_eq!(mode_of(&part), 0o600);
        }

        writer.write_line("{}").await.unwrap();
        store.finalize_part(&key, writer).await.unwrap();
        assert_eq!(client.keys().len(), 1);

        drop(store);
        assert!(!current.exists());
    }

    /// A directory that reappears at the default root's name but is open to
    /// other users is not the store's own: nothing is written under it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_default_scratch_root_that_is_no_longer_private_is_abandoned() {
        use std::os::unix::fs::PermissionsExt;

        let (store, _client) = default_store();
        let original = store.scratch.path();
        std::fs::remove_dir_all(&original).unwrap();
        std::fs::create_dir(&original).unwrap();
        std::fs::set_permissions(&original, std::fs::Permissions::from_mode(0o755)).unwrap();

        let key = ExportPartKey::output("t1", ExportJobId::new(), "Patient", 0, 1);
        let writer = store.open_writer(&key).await.unwrap();
        drop(writer);

        let current = store.scratch.path();
        assert_ne!(current, original);
        assert_eq!(mode_of(&current), 0o700);
        assert!(store.scratch_path(&key).starts_with(&current));
        assert!(!original.join("t1").exists());
    }

    /// A link standing in for the default root is not followed.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_at_the_default_scratch_root_is_not_followed() {
        let (store, _client) = default_store();
        let original = store.scratch.path();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::remove_dir_all(&original).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), &original).unwrap();

        let key = ExportPartKey::output("t1", ExportJobId::new(), "Patient", 0, 1);
        let writer = store.open_writer(&key).await.unwrap();
        drop(writer);

        assert_ne!(store.scratch.path(), original);
        assert!(
            std::fs::read_dir(elsewhere.path())
                .unwrap()
                .next()
                .is_none()
        );
        let _ = std::fs::remove_file(&original);
    }

    /// Directories and part files created under a scratch directory set with
    /// `with_scratch_dir` are owner-only, the missing root included.
    #[cfg(unix)]
    #[tokio::test]
    async fn scratch_directories_and_parts_are_owner_only() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("scratch");
        let (store, _client) = test_store(&root);
        let job = ExportJobId::new();
        let key = ExportPartKey::output("t1", job.clone(), "Patient", 0, 1);

        let writer = store.open_writer(&key).await.unwrap();
        drop(writer);

        assert_eq!(mode_of(&root), 0o700);
        assert_eq!(mode_of(&root.join("t1")), 0o700);
        assert_eq!(mode_of(&store.job_scratch_dir("t1", &job)), 0o700);
        assert_eq!(mode_of(&store.scratch_path(&key)), 0o600);
    }

    /// A link planted at a part's path is replaced, not written through.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_at_the_part_path_is_not_followed() {
        let scratch = tempfile::tempdir().unwrap();
        let (store, client) = test_store(scratch.path());
        let job = ExportJobId::new();
        let key = ExportPartKey::output("t1", job.clone(), "Patient", 0, 1);

        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim");
        std::fs::write(&victim, "untouched").unwrap();
        std::fs::create_dir_all(store.job_scratch_dir("t1", &job)).unwrap();
        let part = store.scratch_path(&key);
        std::os::unix::fs::symlink(&victim, &part).unwrap();

        let mut writer = store.open_writer(&key).await.unwrap();
        writer.write_line("{}").await.unwrap();

        assert!(std::fs::symlink_metadata(&part).unwrap().is_file());
        assert_eq!(mode_of(&part), 0o600);
        store.finalize_part(&key, writer).await.unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");
        assert_eq!(client.keys().len(), 1);
    }

    /// Reopening a part whose earlier writer was abandoned starts it empty.
    #[tokio::test]
    async fn reopening_a_part_discards_the_stale_scratch_file() {
        let scratch = tempfile::tempdir().unwrap();
        let (store, _client) = test_store(scratch.path());
        let key = ExportPartKey::output("t1", ExportJobId::new(), "Patient", 0, 1);

        let mut stale = store.open_writer(&key).await.unwrap();
        stale.write_line(r#"{"id":"stale"}"#).await.unwrap();
        tokio::io::AsyncWriteExt::shutdown(&mut stale.writer)
            .await
            .unwrap();
        drop(stale);

        let mut writer = store.open_writer(&key).await.unwrap();
        writer.write_line(r#"{"id":"fresh"}"#).await.unwrap();
        store.finalize_part(&key, writer).await.unwrap();

        let mut reader = store.open_reader(&key).await.unwrap();
        let mut content = String::new();
        reader.read_to_string(&mut content).await.unwrap();
        assert_eq!(content, "{\"id\":\"fresh\"}\n");
    }

    #[tokio::test]
    async fn orphan_scratch_is_reclaimed_by_delete_job_outputs() {
        let scratch = tempfile::tempdir().unwrap();
        let (store, client) = test_store(scratch.path());
        let job = ExportJobId::new();
        let key = ExportPartKey::output("t1", job.clone(), "Patient", 0, 1);

        // A writer that is never finalized — the shape a cancelled worker
        // future leaves behind.
        let writer = store.open_writer(&key).await.unwrap();
        drop(writer);
        assert!(store.scratch_path(&key).exists());
        assert!(client.keys().is_empty());

        let tenant = tenant("t1");
        store.delete_job_outputs(&tenant, &job).await.unwrap();
        assert!(!store.scratch_path(&key).exists());
        assert!(!store.job_scratch_dir("t1", &job).exists());

        // Idempotent: a second sweep, and a job that never wrote anything,
        // both succeed.
        store.delete_job_outputs(&tenant, &job).await.unwrap();
        store
            .delete_job_outputs(&tenant, &ExportJobId::new())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn happy_path_uploads_the_object_and_leaves_no_scratch() {
        let scratch = tempfile::tempdir().unwrap();
        let (store, client) = test_store(scratch.path());
        let job = ExportJobId::new();
        let key = ExportPartKey::output("t1", job.clone(), "Patient", 0, 1);
        let lines = [
            r#"{"resourceType":"Patient","id":"1"}"#,
            r#"{"resourceType":"Patient","id":"2","name":[{"family":"Muñoz"}]}"#,
        ];
        let expected: String = lines.iter().map(|line| format!("{line}\n")).collect();

        let mut writer = store.open_writer(&key).await.unwrap();
        for line in lines {
            writer.write_line(line).await.unwrap();
        }
        let finalized = store.finalize_part(&key, writer).await.unwrap();
        assert_eq!(finalized.line_count, 2);
        assert_eq!(finalized.size_bytes, expected.len() as u64);

        let object_key = format!("t1/exports/{job}/output-Patient-0-1.ndjson");
        assert_eq!(client.keys(), vec![object_key]);
        let mut reader = store.open_reader(&key).await.unwrap();
        let mut content = String::new();
        reader.read_to_string(&mut content).await.unwrap();
        assert_eq!(content, expected);

        // Finalization removes its own scratch file, leaving only the (empty)
        // job directory for the retention sweep.
        assert!(!store.scratch_path(&key).exists());

        let tenant = tenant("t1");
        store.delete_job_outputs(&tenant, &job).await.unwrap();
        assert!(client.keys().is_empty());
        assert!(!store.job_scratch_dir("t1", &job).exists());
        store.delete_job_outputs(&tenant, &job).await.unwrap();
    }

    #[tokio::test]
    async fn bulk_submit_artifact_keys_round_trip_and_are_swept() {
        let scratch = tempfile::tempdir().unwrap();
        let (store, client) = test_store(scratch.path());
        let tenant = tenant("t1");
        let submission = SubmissionId::new("submitter-a", "submission-a");
        let job = submission_output_job_id(&submission);
        let finalized_key = submit_artifact_key(
            &tenant,
            &submission,
            "manifest-a",
            "output",
            Some("Patient"),
            0,
            1,
        );
        let orphan_key = submit_artifact_key(
            &tenant,
            &submission,
            "manifest-a",
            "error",
            Some("Patient"),
            0,
            1,
        );

        // Submit's keys carry the submission-level job id, so they nest under
        // the same directory the submission cleanup deletes.
        assert!(
            store
                .scratch_path(&finalized_key)
                .starts_with(store.job_scratch_dir("t1", &job))
        );

        let mut writer = store.open_writer(&finalized_key).await.unwrap();
        writer
            .write_line(r#"{"resourceType":"Patient"}"#)
            .await
            .unwrap();
        store.finalize_part(&finalized_key, writer).await.unwrap();
        drop(store.open_writer(&orphan_key).await.unwrap());

        let mut reader = store.open_reader(&finalized_key).await.unwrap();
        let mut content = String::new();
        reader.read_to_string(&mut content).await.unwrap();
        assert_eq!(content, "{\"resourceType\":\"Patient\"}\n");
        assert_eq!(client.keys().len(), 1);
        assert!(store.scratch_path(&orphan_key).exists());

        store.delete_job_outputs(&tenant, &job).await.unwrap();
        assert!(client.keys().is_empty());
        assert!(!store.scratch_path(&orphan_key).exists());
        assert!(!store.job_scratch_dir("t1", &job).exists());
    }

    /// A part left in a stable scratch directory by a run that was killed is
    /// gone once the next run resets that directory, and the store then works
    /// in it.
    #[tokio::test]
    async fn resetting_the_scratch_directory_removes_an_earlier_runs_parts() {
        let root = tempfile::tempdir().unwrap();
        let scratch = root.path().join("exports").join("export-s3-scratch");
        let key = ExportPartKey::output("t1", ExportJobId::new(), "Patient", 0, 1);

        S3OutputStore::reset_scratch_dir(&scratch).unwrap();
        let (killed, _client) = test_store(&scratch);
        assert_eq!(killed.scratch_dir(), scratch.as_path());
        drop(killed.open_writer(&key).await.unwrap());
        let orphan = killed.scratch_path(&key);
        drop(killed);
        assert!(orphan.exists(), "a custom scratch directory is not removed");

        S3OutputStore::reset_scratch_dir(&scratch).unwrap();
        assert!(!orphan.exists());
        assert!(scratch.is_dir());
        assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&scratch).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "scratch dir mode {mode:o}");
        }

        let (store, client) = test_store(&scratch);
        let mut writer = store.open_writer(&key).await.unwrap();
        writer.write_line("{}").await.unwrap();
        store.finalize_part(&key, writer).await.unwrap();
        assert_eq!(client.keys().len(), 1);
    }

    /// A reset removes a symbolic link planted at the scratch path instead of
    /// emptying the directory it points to.
    #[cfg(unix)]
    #[test]
    fn resetting_the_scratch_directory_does_not_follow_a_symlink() {
        let root = tempfile::tempdir().unwrap();
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("keep.txt"), b"keep").unwrap();
        let scratch = root.path().join("export-s3-scratch");
        std::os::unix::fs::symlink(&elsewhere, &scratch).unwrap();

        S3OutputStore::reset_scratch_dir(&scratch).unwrap();
        assert!(elsewhere.join("keep.txt").exists());
        assert!(
            !std::fs::symlink_metadata(&scratch)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
    }
}
