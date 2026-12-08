//! Local-filesystem [`ExportOutputStore`] for single-instance bulk export.
//!
//! Writes NDJSON output parts under `{root}/{tenant}/{job_id}/` and serves
//! download URLs through HFS itself. Whether those URLs need the kickoff access
//! token is set at construction (`true` when auth is enabled, `false` when it is
//! not) rather than assumed, so the manifest's `requiresAccessToken` matches
//! what the file endpoint actually enforces (#1269).
//!
//! On Unix, directories the store creates are `0700` and files `0600` (the
//! output holds patient data); an existing root directory is left as the
//! operator made it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite, BufWriter};

use crate::core::bulk_export::ExportJobId;
use crate::core::bulk_export_output::{
    DownloadUrl, ExportOutputStore, ExportPartKey, ExportPartWriter, FinalizedPart,
};
use crate::error::{BackendError, StorageError, StorageResult};
use crate::tenant::{TenantContext, tenant_path_segment};

const WRITE_BUFFER_CAPACITY: usize = 64 * 1024;

/// An [`ExportOutputStore`] backed by the local filesystem.
#[derive(Debug, Clone)]
pub struct LocalFsOutputStore {
    /// Root directory under which all export output lives.
    root: PathBuf,
    /// Base URL used to construct HFS-served download URLs.
    base_url: String,
    /// Whether the HFS-served download URLs require the kickoff access token —
    /// advertised to clients as the manifest's `requiresAccessToken` (#1269).
    requires_access_token: bool,
}

impl LocalFsOutputStore {
    /// Creates a new local-filesystem output store.
    ///
    /// `root` is the directory under which `{tenant}/{job_id}/...` is created;
    /// `base_url` is the HFS base URL used for download links. The download URLs
    /// require an access token by default; call
    /// [`with_access_token_required`](Self::with_access_token_required) to set it
    /// from the deployment's auth state.
    pub fn new(root: impl Into<PathBuf>, base_url: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            base_url: base_url.into(),
            requires_access_token: true,
        }
    }

    /// Sets whether the served download URLs require the kickoff access token.
    /// Pass the deployment's auth-enabled state: with auth off the file endpoint
    /// serves without a token, so the manifest must not claim one is needed.
    pub fn with_access_token_required(mut self, required: bool) -> Self {
        self.requires_access_token = required;
        self
    }

    /// The directory holding every job of a tenant: one component under the
    /// root per tenant id, so a hierarchical id never nests under another's.
    fn tenant_dir(&self, tenant_id: &str) -> PathBuf {
        self.root.join(tenant_path_segment(tenant_id))
    }

    /// The directory holding all parts for a single job.
    fn job_dir(&self, tenant_id: &str, job_id: &ExportJobId) -> PathBuf {
        self.tenant_dir(tenant_id).join(job_id.as_str())
    }

    /// The final file path for a part.
    fn part_path(&self, key: &ExportPartKey) -> PathBuf {
        self.job_dir(&key.tenant_id, &key.job_id).join(format!(
            "{}-{}-{}-{}.ndjson",
            key.file_type, key.resource_type, key.part_index, key.fencing_token
        ))
    }

    /// The temp file path for an in-flight part.
    fn tmp_path(&self, key: &ExportPartKey) -> PathBuf {
        let mut p = self.part_path(key);
        p.set_extension("ndjson.tmp");
        p
    }
}

fn io_err(message: String) -> StorageError {
    StorageError::Backend(BackendError::Internal {
        backend_name: "local-fs".to_string(),
        message,
        source: None,
    })
}

/// Creates `dir` and any missing parents owner-only (`0700`) on Unix.
/// Elsewhere it behaves as `create_dir_all`. An existing directory is left
/// untouched.
async fn create_private_dir_all(dir: &Path) -> std::io::Result<()> {
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(dir).await
}

/// Opens `path` for writing, truncating it if it exists and creating it
/// owner-only (`0600`) on Unix if it does not.
async fn create_private_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path).await
}

#[async_trait]
impl ExportOutputStore for LocalFsOutputStore {
    async fn open_writer(&self, key: &ExportPartKey) -> StorageResult<ExportPartWriter> {
        key.check_components()?;
        let dir = self.job_dir(&key.tenant_id, &key.job_id);
        create_private_dir_all(&dir)
            .await
            .map_err(|e| io_err(format!("create_dir_all {}: {e}", dir.display())))?;
        let tmp = self.tmp_path(key);
        let file = create_private_file(&tmp)
            .await
            .map_err(|e| io_err(format!("create {}: {e}", tmp.display())))?;
        let boxed: std::pin::Pin<Box<dyn AsyncWrite + Send>> =
            Box::pin(BufWriter::with_capacity(WRITE_BUFFER_CAPACITY, file));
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
            .map_err(|e| io_err(format!("flush: {e}")))?;
        writer
            .writer
            .shutdown()
            .await
            .map_err(|e| io_err(format!("shutdown: {e}")))?;
        let line_count = writer.line_count;
        let byte_count = writer.byte_count;
        drop(writer);

        let tmp = self.tmp_path(key);
        let final_path = self.part_path(key);
        tokio::fs::rename(&tmp, &final_path).await.map_err(|e| {
            io_err(format!(
                "rename {} -> {}: {e}",
                tmp.display(),
                final_path.display()
            ))
        })?;

        Ok(FinalizedPart {
            key: key.clone(),
            resource_type: key.resource_type.clone(),
            line_count,
            size_bytes: byte_count,
        })
    }

    async fn download_url(
        &self,
        key: &ExportPartKey,
        _ttl: Duration,
    ) -> StorageResult<DownloadUrl> {
        key.check_components()?;
        // HFS-served URL — the download handler resolves {job_id}/{part}.
        let base = self.base_url.trim_end_matches('/');
        Ok(DownloadUrl {
            url: format!(
                "{}/export-file/{}/{}-{}",
                base, key.job_id, key.resource_type, key.part_index
            ),
            requires_access_token: self.requires_access_token,
        })
    }

    async fn open_reader(
        &self,
        key: &ExportPartKey,
    ) -> StorageResult<std::pin::Pin<Box<dyn AsyncRead + Send>>> {
        key.check_components()?;
        let path = self.part_path(key);
        let file = tokio::fs::File::open(&path)
            .await
            .map_err(|e| io_err(format!("open {}: {e}", path.display())))?;
        Ok(Box::pin(file))
    }

    async fn delete_job_outputs(
        &self,
        tenant: &TenantContext,
        job_id: &ExportJobId,
    ) -> StorageResult<()> {
        let dir = self.job_dir(tenant.tenant_id().as_str(), job_id);
        delete_dir_idempotent(&dir).await
    }

    async fn delete_tenant_outputs(&self, tenant_id: &str) -> StorageResult<()> {
        // `root.join("")` is the root itself and `..` escapes it. The segment
        // is one plain component for every other id; this check keeps it so.
        let segment = tenant_path_segment(tenant_id);
        if tenant_id.is_empty()
            || tenant_id == "."
            || tenant_id == ".."
            || !is_single_component(&segment)
        {
            return Err(io_err(format!("refusing tenant output path {tenant_id:?}")));
        }
        delete_dir_idempotent(&self.tenant_dir(tenant_id)).await
    }
}

/// How many times a job-directory removal is attempted when a concurrent
/// writer keeps it non-empty. A running export worker adds at most one part
/// between the cancel and its next batch gate, so a handful of short retries
/// outlasts it.
const REMOVE_DIR_ATTEMPTS: usize = 20;
const REMOVE_DIR_RETRY_DELAY: Duration = Duration::from_millis(50);

/// `true` if `name` is exactly one normal path component (not empty, `.`,
/// `..`, and without separators).
fn is_single_component(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(std::path::Component::Normal(_)), None)
    )
}

/// Removes a directory if it exists; a missing directory is `Ok`.
async fn delete_dir_idempotent(dir: &Path) -> StorageResult<()> {
    remove_dir_all_retrying(dir, REMOVE_DIR_ATTEMPTS, |d| {
        tokio::fs::remove_dir_all(d.to_path_buf())
    })
    .await
}

/// Removes `dir` and everything under it with `remove`. A missing directory
/// is `Ok`. A part finalized into the directory while it is being walked
/// makes the final `rmdir` fail with `DirectoryNotEmpty` (or, on Windows, a
/// part still open fails with a sharing violation); that is retried up
/// to `attempts` times, pausing [`REMOVE_DIR_RETRY_DELAY`] between attempts.
/// Any other failure is returned at once.
async fn remove_dir_all_retrying<F, Fut>(
    dir: &Path,
    attempts: usize,
    mut remove: F,
) -> StorageResult<()>
where
    F: FnMut(&Path) -> Fut,
    Fut: std::future::Future<Output = std::io::Result<()>>,
{
    let mut attempt = 0;
    loop {
        attempt += 1;
        match remove(dir).await {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if is_transient_remove_error(&e) && attempt < attempts => {
                tokio::time::sleep(REMOVE_DIR_RETRY_DELAY).await;
            }
            Err(e) => return Err(io_err(format!("remove_dir_all {}: {e}", dir.display()))),
        }
    }
}

/// Whether a failed removal is the writer race and worth retrying: the final
/// `rmdir` found a part landed after the walk (`DirectoryNotEmpty`), or, on
/// Windows, a part the writer still holds open could not be deleted
/// (`ERROR_SHARING_VIOLATION`, os error 32, which std leaves uncategorized).
fn is_transient_remove_error(e: &std::io::Error) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    e.kind() == std::io::ErrorKind::DirectoryNotEmpty
        || (cfg!(windows) && e.raw_os_error() == Some(ERROR_SHARING_VIOLATION))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tenant::{TenantId, TenantPermissions};
    use std::io;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn a_resource_type_that_is_not_one_component_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let store = LocalFsOutputStore::new(tmp.path().join("exports"), "http://localhost:8080");
        for bad in [
            "a/b",
            "..",
            "../../escape",
            "/abs",
            "a\\b",
            "C:evil",
            "Patient.tmp",
            "",
            "</script><img src=x onerror=window.__xss=1>",
        ] {
            let key = ExportPartKey::output("t1", ExportJobId::new(), bad, 0, 1);
            let refused = |result: StorageResult<()>| {
                assert!(
                    matches!(
                        result,
                        Err(StorageError::BulkExport(
                            crate::error::BulkExportError::TypeNotExportable { .. }
                        ))
                    ),
                    "{bad:?}"
                );
            };
            refused(store.open_writer(&key).await.map(|_| ()));
            refused(store.open_reader(&key).await.map(|_| ()));
            refused(
                store
                    .download_url(&key, Duration::from_secs(60))
                    .await
                    .map(|_| ()),
            );
            let sink: Pin<Box<dyn AsyncWrite + Send>> = Box::pin(tokio::io::sink());
            refused(
                store
                    .finalize_part(&key, ExportPartWriter::new(sink))
                    .await
                    .map(|_| ()),
            );
        }
        assert!(!tmp.path().join("exports").exists());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_file_type_that_is_not_one_component_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let store = LocalFsOutputStore::new(tmp.path().join("exports"), "http://localhost:8080");
        let mut key = ExportPartKey::output("t1", ExportJobId::new(), "Patient", 0, 1);
        key.file_type = "../output".to_string();
        assert!(store.open_writer(&key).await.is_err());
        assert!(!tmp.path().join("exports").exists());
    }

    #[tokio::test]
    async fn delete_tenant_outputs_removes_only_that_tenant() {
        let tmp = tempfile::tempdir().unwrap();
        let store = LocalFsOutputStore::new(tmp.path(), "http://localhost:8080");
        for tenant in ["t1", "t2"] {
            let key = ExportPartKey::output(tenant, ExportJobId::new(), "Patient", 0, 1);
            let mut w = store.open_writer(&key).await.unwrap();
            w.write_line("{}").await.unwrap();
            store.finalize_part(&key, w).await.unwrap();
        }
        store.delete_tenant_outputs("t1").await.unwrap();
        store.delete_tenant_outputs("t1").await.unwrap(); // idempotent
        assert!(!tmp.path().join("t1").exists());
        assert!(tmp.path().join("t2").exists());
        for bad in ["", "..", "."] {
            assert!(store.delete_tenant_outputs(bad).await.is_err(), "{bad:?}");
        }
        assert!(tmp.path().exists());
    }

    #[tokio::test]
    async fn a_hierarchical_tenant_does_not_nest_under_its_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let store = LocalFsOutputStore::new(tmp.path(), "http://localhost:8080");
        let mut keys = Vec::new();
        for tenant in ["acme", "acme/research"] {
            let key = ExportPartKey::output(tenant, ExportJobId::new(), "Patient", 0, 1);
            let mut w = store.open_writer(&key).await.unwrap();
            w.write_line("{}").await.unwrap();
            store.finalize_part(&key, w).await.unwrap();
            keys.push(key);
        }
        assert!(!tmp.path().join("acme").join("research").exists());

        store.delete_tenant_outputs("acme").await.unwrap();
        assert!(!tmp.path().join("acme").exists());
        assert!(
            store.open_reader(&keys[1]).await.is_ok(),
            "the child tenant keeps its part"
        );

        store.delete_tenant_outputs("acme/research").await.unwrap();
        assert!(store.open_reader(&keys[1]).await.is_err());
        assert!(tmp.path().exists());
    }

    fn test_key(job: &ExportJobId) -> ExportPartKey {
        ExportPartKey::output("t1", job.clone(), "Patient", 0, 1)
    }

    async fn assert_round_trip(lines: &[String]) {
        let tmp = tempfile::tempdir().unwrap();
        let store = LocalFsOutputStore::new(tmp.path(), "http://localhost:8080");
        let job = ExportJobId::new();
        let key = test_key(&job);
        let expected: Vec<u8> = lines
            .iter()
            .flat_map(|line| line.bytes().chain(std::iter::once(b'\n')))
            .collect();

        let mut writer = store.open_writer(&key).await.unwrap();
        assert!(store.tmp_path(&key).exists());
        assert!(!store.part_path(&key).exists());
        assert!(store.open_reader(&key).await.is_err());
        for line in lines {
            writer.write_line(line).await.unwrap();
        }
        assert_eq!(writer.line_count, lines.len() as u64);
        assert_eq!(writer.byte_count, expected.len() as u64);
        assert!(!store.part_path(&key).exists());
        let finalized = store.finalize_part(&key, writer).await.unwrap();
        assert_eq!(finalized.key, key);
        assert_eq!(finalized.resource_type, "Patient");
        assert_eq!(finalized.line_count, lines.len() as u64);
        assert_eq!(finalized.size_bytes, expected.len() as u64);
        assert!(!store.tmp_path(&key).exists());
        assert!(store.part_path(&key).exists());

        let url = store
            .download_url(&key, Duration::from_secs(60))
            .await
            .unwrap();
        assert!(url.requires_access_token);
        assert!(url.url.contains("/export-file/"));
        assert!(url.url.contains("Patient-0"));

        let mut reader = store.open_reader(&key).await.unwrap();
        let mut content = Vec::new();
        reader.read_to_end(&mut content).await.unwrap();
        assert_eq!(content, expected);
        drop(reader);

        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        store.delete_job_outputs(&tenant, &job).await.unwrap();
        // Idempotent: deleting again is fine.
        store.delete_job_outputs(&tenant, &job).await.unwrap();
        assert!(store.open_reader(&key).await.is_err());
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// A part, in flight and published, is owner-only, and so is every
    /// directory the store creates for it, the missing root included.
    #[cfg(unix)]
    #[tokio::test]
    async fn written_parts_and_created_directories_are_owner_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("export");
        let store = LocalFsOutputStore::new(&root, "http://localhost:8080");
        let job = ExportJobId::new();
        let key = test_key(&job);

        let mut writer = store.open_writer(&key).await.unwrap();
        assert_eq!(mode_of(&store.tmp_path(&key)), 0o600);
        writer.write_line("{}").await.unwrap();
        store.finalize_part(&key, writer).await.unwrap();

        assert_eq!(mode_of(&store.part_path(&key)), 0o600);
        assert_eq!(mode_of(&store.job_dir("t1", &job)), 0o700);
        assert_eq!(mode_of(&store.tenant_dir("t1")), 0o700);
        assert_eq!(mode_of(&root), 0o700);
    }

    /// A root the operator created keeps its mode; what the store adds under
    /// it is still owner-only.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_existing_root_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("export");
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o750)).unwrap();
        let store = LocalFsOutputStore::new(&root, "http://localhost:8080");
        let job = ExportJobId::new();
        let key = test_key(&job);

        let writer = store.open_writer(&key).await.unwrap();
        store.finalize_part(&key, writer).await.unwrap();

        assert_eq!(mode_of(&root), 0o750);
        assert_eq!(mode_of(&store.tenant_dir("t1")), 0o700);
        assert_eq!(mode_of(&store.job_dir("t1", &job)), 0o700);
        assert_eq!(mode_of(&store.part_path(&key)), 0o600);
    }

    #[tokio::test]
    async fn download_url_reflects_the_configured_token_requirement() {
        let job = ExportJobId::new();
        let key = test_key(&job);

        // Default (auth enabled): the served URL needs the kickoff token.
        let store = LocalFsOutputStore::new("/unused", "http://localhost:8080");
        let url = store
            .download_url(&key, Duration::from_secs(60))
            .await
            .unwrap();
        assert!(url.requires_access_token);

        // Auth disabled: the file endpoint serves without a token, so the
        // manifest must not claim one is required (#1269).
        let store = LocalFsOutputStore::new("/unused", "http://localhost:8080")
            .with_access_token_required(false);
        let url = store
            .download_url(&key, Duration::from_secs(60))
            .await
            .unwrap();
        assert!(!url.requires_access_token);
    }

    #[tokio::test]
    async fn test_write_finalize_read_delete() {
        assert_round_trip(&[
            r#"{"resourceType":"Patient","id":"1"}"#.to_string(),
            r#"{"resourceType":"Patient","id":"2","name":[{"family":"Muñoz"}]}"#.to_string(),
        ])
        .await;
    }

    #[tokio::test]
    async fn test_empty_output() {
        assert_round_trip(&[]).await;
    }

    #[tokio::test]
    async fn test_small_records_cross_buffer_capacity() {
        let line = r#"{"resourceType":"Patient","id":"1"}"#.to_string();
        let count = WRITE_BUFFER_CAPACITY / (line.len() + 1) + 2;
        let lines = vec![line; count];
        assert_round_trip(&lines).await;
    }

    #[tokio::test]
    async fn test_oversized_record_and_buffered_tail() {
        let large = format!(
            r#"{{"resourceType":"Patient","id":"large","name":[{{"text":"{}"}}]}}"#,
            "x".repeat(WRITE_BUFFER_CAPACITY + 1)
        );
        assert_round_trip(&[
            large,
            r#"{"resourceType":"Patient","id":"tail"}"#.to_string(),
        ])
        .await;
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Failure {
        None,
        Write,
        Flush,
        Shutdown,
    }

    #[derive(Default)]
    struct WriterState {
        events: Vec<&'static str>,
        bytes: Vec<u8>,
        paths_at_drop: Option<(bool, bool)>,
    }

    struct FinalizationWriter {
        failure: Failure,
        state: Arc<Mutex<WriterState>>,
        tmp_path: PathBuf,
        final_path: PathBuf,
    }

    impl AsyncWrite for FinalizationWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            let mut state = self.state.lock().unwrap();
            state.events.push("write");
            if self.failure == Failure::Write {
                return Poll::Ready(Err(io::Error::other("injected write failure")));
            }
            state.bytes.extend_from_slice(bytes);
            Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.state.lock().unwrap().events.push("flush");
            Poll::Ready(if self.failure == Failure::Flush {
                Err(io::Error::other("injected flush failure"))
            } else {
                Ok(())
            })
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.state.lock().unwrap().events.push("shutdown");
            Poll::Ready(if self.failure == Failure::Shutdown {
                Err(io::Error::other("injected shutdown failure"))
            } else {
                Ok(())
            })
        }
    }

    impl Drop for FinalizationWriter {
        fn drop(&mut self) {
            let mut state = self.state.lock().unwrap();
            state.events.push("drop");
            state.paths_at_drop = Some((self.tmp_path.exists(), self.final_path.exists()));
        }
    }

    async fn assert_finalization_failure(
        failure: Failure,
        expected_message: &str,
        expected_events: &[&str],
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let store = LocalFsOutputStore::new(tmp.path(), "http://localhost:8080");
        let job = ExportJobId::new();
        let key = test_key(&job);
        let state = Arc::new(Mutex::new(WriterState::default()));
        let mut writer = store.open_writer(&key).await.unwrap();
        writer.writer = Box::pin(BufWriter::with_capacity(
            WRITE_BUFFER_CAPACITY,
            FinalizationWriter {
                failure,
                state: state.clone(),
                tmp_path: store.tmp_path(&key),
                final_path: store.part_path(&key),
            },
        ));
        let line = r#"{"resourceType":"Patient","id":"1"}"#;
        writer.write_line(line).await.unwrap();
        assert_eq!(writer.line_count, 1);
        assert_eq!(writer.byte_count, line.len() as u64 + 1);
        assert!(state.lock().unwrap().events.is_empty());
        assert!(state.lock().unwrap().bytes.is_empty());

        let error = store.finalize_part(&key, writer).await.unwrap_err();
        match error {
            StorageError::Backend(BackendError::Internal {
                backend_name,
                message,
                ..
            }) => {
                assert_eq!(backend_name, "local-fs");
                assert_eq!(message, expected_message);
            }
            other => panic!("unexpected finalization error: {other:?}"),
        }
        {
            let state = state.lock().unwrap();
            assert_eq!(state.events, expected_events);
            assert_eq!(state.paths_at_drop, Some((true, false)));
            if failure == Failure::Write {
                assert!(state.bytes.is_empty());
            } else {
                assert_eq!(state.bytes, format!("{line}\n").as_bytes());
            }
        }
        assert!(store.tmp_path(&key).exists());
        assert!(!store.part_path(&key).exists());
        assert!(store.open_reader(&key).await.is_err());

        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        store.delete_job_outputs(&tenant, &job).await.unwrap();
        assert!(!store.tmp_path(&key).exists());
        store.delete_job_outputs(&tenant, &job).await.unwrap();
    }

    #[tokio::test]
    async fn test_buffered_drain_failure_prevents_publication() {
        assert_finalization_failure(
            Failure::Write,
            "flush: injected write failure",
            &["write", "drop"],
        )
        .await;
    }

    #[tokio::test]
    async fn test_inner_flush_failure_prevents_publication() {
        assert_finalization_failure(
            Failure::Flush,
            "flush: injected flush failure",
            &["write", "flush", "drop"],
        )
        .await;
    }

    #[tokio::test]
    async fn test_shutdown_failure_prevents_publication() {
        assert_finalization_failure(
            Failure::Shutdown,
            "shutdown: injected shutdown failure",
            &["write", "flush", "shutdown", "drop"],
        )
        .await;
    }

    #[tokio::test]
    async fn test_writer_is_closed_before_publication() {
        let tmp = tempfile::tempdir().unwrap();
        let store = LocalFsOutputStore::new(tmp.path(), "http://localhost:8080");
        let key = test_key(&ExportJobId::new());
        let state = Arc::new(Mutex::new(WriterState::default()));
        let mut writer = store.open_writer(&key).await.unwrap();
        writer.writer = Box::pin(FinalizationWriter {
            failure: Failure::None,
            state: state.clone(),
            tmp_path: store.tmp_path(&key),
            final_path: store.part_path(&key),
        });

        let finalized = store.finalize_part(&key, writer).await.unwrap();
        assert_eq!(finalized.line_count, 0);
        assert_eq!(finalized.size_bytes, 0);
        let state = state.lock().unwrap();
        assert_eq!(state.events, ["flush", "shutdown", "drop"]);
        assert_eq!(state.paths_at_drop, Some((true, false)));
        assert!(!store.tmp_path(&key).exists());
        assert!(store.part_path(&key).exists());
    }

    fn not_empty() -> io::Error {
        io::Error::new(io::ErrorKind::DirectoryNotEmpty, "Directory not empty")
    }

    /// The cancel race: a worker finalizes a part while the handler walks the
    /// job directory, so the first removal reports `DirectoryNotEmpty`. The
    /// next attempt finds the directory quiet and removes it.
    #[tokio::test]
    async fn remove_dir_retries_when_a_concurrent_writer_keeps_it_non_empty() {
        let calls = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&calls);
        let result = remove_dir_all_retrying(Path::new("/job"), 5, move |_| {
            let seen = Arc::clone(&seen);
            async move {
                let mut n = seen.lock().unwrap();
                *n += 1;
                if *n < 3 { Err(not_empty()) } else { Ok(()) }
            }
        })
        .await;
        assert!(
            result.is_ok(),
            "the removal should succeed once the directory is quiet"
        );
        assert_eq!(*calls.lock().unwrap(), 3);
    }

    /// The retries are bounded: a directory that never empties is reported
    /// after exactly `attempts` removals, naming the directory.
    #[tokio::test]
    async fn remove_dir_gives_up_after_the_attempt_budget() {
        let calls = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&calls);
        let err = remove_dir_all_retrying(Path::new("/busy"), 4, move |_| {
            let seen = Arc::clone(&seen);
            async move {
                *seen.lock().unwrap() += 1;
                Err(not_empty())
            }
        })
        .await
        .expect_err("a directory that never empties is an error");
        assert_eq!(*calls.lock().unwrap(), 4);
        assert!(err.to_string().contains("/busy"), "{err}");
        assert!(err.to_string().contains("Directory not empty"), "{err}");
    }

    /// Only the race is retried. A missing directory is success on the first
    /// call and any other failure is returned without a second attempt.
    #[tokio::test]
    async fn remove_dir_does_not_retry_other_outcomes() {
        let calls = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&calls);
        let missing = remove_dir_all_retrying(Path::new("/gone"), 5, move |_| {
            let seen = Arc::clone(&seen);
            async move {
                *seen.lock().unwrap() += 1;
                Err(io::Error::new(io::ErrorKind::NotFound, "gone"))
            }
        })
        .await;
        assert!(missing.is_ok());
        assert_eq!(*calls.lock().unwrap(), 1);

        let calls = Arc::new(Mutex::new(0usize));
        let seen = Arc::clone(&calls);
        let denied = remove_dir_all_retrying(Path::new("/denied"), 5, move |_| {
            let seen = Arc::clone(&seen);
            async move {
                *seen.lock().unwrap() += 1;
                Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
            }
        })
        .await;
        assert!(denied.is_err());
        assert_eq!(*calls.lock().unwrap(), 1);
    }

    /// End to end on a real directory: files keep landing in the job
    /// directory while it is being removed, as a worker's parts do, and every
    /// removal still returns `Ok`.
    #[tokio::test]
    async fn delete_job_outputs_survives_parts_landing_during_the_sweep() {
        let tmp = tempfile::tempdir().unwrap();
        let store = LocalFsOutputStore::new(tmp.path(), "http://localhost:8080");
        let tenant = TenantContext::new(TenantId::new("t1"), TenantPermissions::full_access());
        let job = ExportJobId::from_string("racing");
        let dir = store.job_dir(tenant.tenant_id().as_str(), &job);

        let writer_dir = dir.clone();
        let writer = tokio::task::spawn_blocking(move || {
            for i in 0..200 {
                // Windows refuses to recreate a directory that is still
                // pending deletion (ERROR_ALREADY_EXISTS); the writer only
                // needs to keep landing files where it can.
                let _ = std::fs::create_dir_all(&writer_dir);
                let _ = std::fs::write(
                    writer_dir.join(format!("output-Patient-{i}-1.ndjson")),
                    b"{}\n",
                );
            }
        });
        for _ in 0..50 {
            store.delete_job_outputs(&tenant, &job).await.unwrap();
        }
        writer.await.unwrap();
        store.delete_job_outputs(&tenant, &job).await.unwrap();
        assert!(!dir.exists(), "the last sweep leaves no directory behind");
    }
}
