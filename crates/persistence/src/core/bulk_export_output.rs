//! Output storage for bulk export NDJSON files.
//!
//! The [`ExportOutputStore`] trait decouples *where the exported bytes go*
//! (local filesystem, S3, …) from the job-state backend. The job-state
//! backend stores keys; the output store turns keys into bytes and URLs.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::core::bulk_export::ExportJobId;
use crate::error::{BulkExportError, StorageError, StorageResult};
use crate::tenant::TenantContext;

/// Longest resource-type name the export worker writes a part for.
const MAX_EXPORT_RESOURCE_TYPE_LEN: usize = 64;

/// Longest `resource_type` or `file_type` an output store accepts in a key.
const MAX_PART_COMPONENT_LEN: usize = 128;

/// Whether `name` has the shape of a FHIR resource-type name: ASCII letters
/// and digits only, between 1 and 64 characters.
///
/// The export worker exports only the stored types that pass, because the
/// name becomes part of an output file name, an object key and a download
/// URL.
pub fn is_exportable_resource_type(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_EXPORT_RESOURCE_TYPE_LEN
        && name.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Whether `value` can be embedded in a file name or object key as it
/// stands: ASCII letters, digits, `-` and `_`, between 1 and 128 characters.
/// No separator, no `.`, so neither a nested path nor `..` can be spelled.
fn is_safe_part_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_PART_COMPONENT_LEN
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A stable identifier for a single output part.
///
/// The `fencing_token` is embedded so a zombie worker (one that lost its
/// lease) writes to a *different* key than the live worker holding the
/// reclaimed job, preventing output corruption.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ExportPartKey {
    /// The tenant the job belongs to.
    pub tenant_id: String,
    /// The export job this part belongs to.
    pub job_id: ExportJobId,
    /// The FHIR resource type contained in the part.
    pub resource_type: String,
    /// `"output"` or `"error"`.
    pub file_type: String,
    /// The zero-based part index within `(job, file_type, resource_type)`.
    pub part_index: u32,
    /// The fencing token of the worker that produced the part.
    pub fencing_token: u64,
}

impl ExportPartKey {
    /// Creates a new output part key (`file_type = "output"`).
    pub fn output(
        tenant_id: impl Into<String>,
        job_id: ExportJobId,
        resource_type: impl Into<String>,
        part_index: u32,
        fencing_token: u64,
    ) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            job_id,
            resource_type: resource_type.into(),
            file_type: "output".to_string(),
            part_index,
            fencing_token,
        }
    }

    /// Creates a new error part key (`file_type = "error"`).
    pub fn error(
        tenant_id: impl Into<String>,
        job_id: ExportJobId,
        resource_type: impl Into<String>,
        part_index: u32,
        fencing_token: u64,
    ) -> Self {
        Self {
            tenant_id: tenant_id.into(),
            job_id,
            resource_type: resource_type.into(),
            file_type: "error".to_string(),
            part_index,
            fencing_token,
        }
    }

    /// Checks that `resource_type` and `file_type` are safe to embed in a
    /// file name or object key.
    ///
    /// Output stores call this before building any path, key or URL from the
    /// key, so a name carrying a path separator or `..` is refused instead of
    /// being joined onto the job directory.
    pub fn check_components(&self) -> StorageResult<()> {
        if !is_safe_part_component(&self.resource_type) {
            return Err(StorageError::BulkExport(
                BulkExportError::TypeNotExportable {
                    resource_type: self.resource_type.clone(),
                },
            ));
        }
        if !is_safe_part_component(&self.file_type) {
            return Err(StorageError::BulkExport(BulkExportError::InvalidRequest {
                message: format!("unusable export file type {:?}", self.file_type),
            }));
        }
        Ok(())
    }

    /// The `{resource_type}-{part_index}` segment used in download routes.
    pub fn part_segment(&self) -> String {
        format!("{}-{}", self.resource_type, self.part_index)
    }
}

/// An open writer for a single export output part.
///
/// Wraps a boxed async writer plus a line counter. Callers push NDJSON lines
/// with [`write_line`](ExportPartWriter::write_line) and then hand the writer
/// to [`ExportOutputStore::finalize_part`].
pub struct ExportPartWriter {
    /// The underlying async byte sink.
    pub writer: std::pin::Pin<Box<dyn AsyncWrite + Send>>,
    /// Number of lines written so far.
    pub line_count: u64,
    /// Number of bytes written so far.
    pub byte_count: u64,
}

impl ExportPartWriter {
    /// Creates a new part writer over the given async sink.
    pub fn new(writer: std::pin::Pin<Box<dyn AsyncWrite + Send>>) -> Self {
        Self {
            writer,
            line_count: 0,
            byte_count: 0,
        }
    }

    /// Writes one NDJSON line (a trailing newline is appended).
    pub async fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.write_all(b"\n").await?;
        self.line_count += 1;
        self.byte_count += line.len() as u64 + 1;
        Ok(())
    }

    /// Flushes the underlying writer.
    pub async fn flush(&mut self) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;
        self.writer.flush().await
    }
}

impl std::fmt::Debug for ExportPartWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportPartWriter")
            .field("line_count", &self.line_count)
            .field("byte_count", &self.byte_count)
            .finish()
    }
}

/// A finalized, immutable output part as it will appear in the manifest.
#[derive(Debug, Clone)]
pub struct FinalizedPart {
    /// The part's stable key.
    pub key: ExportPartKey,
    /// The resource type contained in the part.
    pub resource_type: String,
    /// Number of resources (lines) in the part.
    pub line_count: u64,
    /// Total byte size of the part.
    pub size_bytes: u64,
}

/// A download URL plus the access posture the manifest should advertise.
#[derive(Debug, Clone)]
pub struct DownloadUrl {
    /// The URL the client should fetch.
    pub url: String,
    /// `true` if the URL requires the kickoff Bearer token (HFS-served);
    /// `false` if it is pre-signed and the client must NOT send a token.
    pub requires_access_token: bool,
}

/// Pluggable backend for bulk export output files.
///
/// Implementations decide where NDJSON output physically lives (local FS, S3,
/// …) and how download URLs are minted. The job-state backend is unaware of
/// this — it stores keys; the output store turns keys into bytes and URLs.
#[async_trait]
pub trait ExportOutputStore: Send + Sync {
    /// Opens an async writer for a new (or re-finalized) output part.
    async fn open_writer(&self, key: &ExportPartKey) -> StorageResult<ExportPartWriter>;

    /// Marks a part as finalized and immutable.
    ///
    /// The writer is flushed and closed first; the part only becomes readable
    /// if that succeeds. The local filesystem store then renames `.tmp` →
    /// final; the S3 store uploads the buffered scratch file as a single
    /// `PutObject` and deletes the scratch copy. No implementation keeps an
    /// upload open across calls, so there is nothing to abort if the caller is
    /// cancelled before reaching this point — only local scratch to reclaim
    /// (see [`ExportOutputStore::delete_job_outputs`]).
    async fn finalize_part(
        &self,
        key: &ExportPartKey,
        writer: ExportPartWriter,
    ) -> StorageResult<FinalizedPart>;

    /// Produces a download URL for a finalized part.
    async fn download_url(&self, key: &ExportPartKey, ttl: Duration) -> StorageResult<DownloadUrl>;

    /// Opens an async reader over a finalized part (HFS-served download path).
    async fn open_reader(
        &self,
        key: &ExportPartKey,
    ) -> StorageResult<std::pin::Pin<Box<dyn AsyncRead + Send>>>;

    /// Deletes all output parts for a job. Idempotent — a missing job is `Ok`.
    async fn delete_job_outputs(
        &self,
        tenant: &TenantContext,
        job_id: &ExportJobId,
    ) -> StorageResult<()>;

    /// Deletes every output part of every job of a tenant (tenant purge,
    /// #2279). Idempotent — a tenant with no outputs is `Ok`.
    ///
    /// Per-job deletion cannot do this once the job rows are gone, so the
    /// expiry sweeps would never reach the files again. The default does
    /// nothing, for stores that hold no files.
    async fn delete_tenant_outputs(&self, _tenant_id: &str) -> StorageResult<()> {
        Ok(())
    }
}

/// Deletes a tenant's output files from every store (tenant purge, #2279).
///
/// Every purge path calls this *before* `purge_tenant_data`. The other way
/// round, a failure here leaves files that nothing can reach any more: once the
/// purge drops the job rows, the expiry sweeps cannot find the files. Called
/// first, a failure here fails the request before any row is touched, and a
/// retried purge runs both again. Every store is attempted; the first error is
/// returned.
pub async fn delete_tenant_outputs_everywhere<'a>(
    stores: impl IntoIterator<Item = &'a Arc<dyn ExportOutputStore>>,
    tenant_id: &str,
) -> StorageResult<()> {
    let mut first_error = None;
    for store in stores {
        if let Err(e) = store.delete_tenant_outputs(tenant_id).await {
            first_error.get_or_insert(e);
        }
    }
    first_error.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};

    struct ShortWriter {
        bytes: Arc<Mutex<Vec<u8>>>,
        fail_after: Option<usize>,
    }

    impl AsyncWrite for ShortWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            input: &[u8],
        ) -> Poll<io::Result<usize>> {
            let mut bytes = self.bytes.lock().unwrap();
            let remaining = self
                .fail_after
                .map(|limit| limit.saturating_sub(bytes.len()))
                .unwrap_or(usize::MAX);
            if remaining == 0 {
                return Poll::Ready(Err(io::Error::other("injected write failure")));
            }
            let accepted = input.len().min(2).min(remaining);
            bytes.extend_from_slice(&input[..accepted]);
            Poll::Ready(Ok(accepted))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn test_short_writes_complete_lines_and_count_bytes() {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut writer = ExportPartWriter::new(Box::pin(ShortWriter {
            bytes: bytes.clone(),
            fail_after: None,
        }));
        assert_eq!(writer.line_count, 0);
        assert_eq!(writer.byte_count, 0);
        writer.write_line(r#"{"id":"é"}"#).await.unwrap();
        assert_eq!(writer.line_count, 1);
        assert_eq!(writer.byte_count, "{\"id\":\"é\"}\n".len() as u64);
        writer.write_line(r#"{"id":"2"}"#).await.unwrap();
        let expected = "{\"id\":\"é\"}\n{\"id\":\"2\"}\n";
        assert_eq!(writer.line_count, 2);
        assert_eq!(writer.byte_count, expected.len() as u64);
        assert_eq!(*bytes.lock().unwrap(), expected.as_bytes());
    }

    async fn assert_failed_line_preserves_counts(accepted_payload_bytes: usize) {
        let first = r#"{"id":"1"}"#;
        let failed = r#"{"id":"2"}"#;
        let prefix = format!("{first}\n");
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let mut writer = ExportPartWriter::new(Box::pin(ShortWriter {
            bytes: bytes.clone(),
            fail_after: Some(prefix.len() + accepted_payload_bytes),
        }));
        writer.write_line(first).await.unwrap();
        let error = writer.write_line(failed).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(error.to_string(), "injected write failure");
        assert_eq!(writer.line_count, 1);
        assert_eq!(writer.byte_count, prefix.len() as u64);
        let mut expected = prefix.into_bytes();
        expected.extend_from_slice(&failed.as_bytes()[..accepted_payload_bytes]);
        assert_eq!(*bytes.lock().unwrap(), expected);
    }

    #[tokio::test]
    async fn test_payload_failure_preserves_counts() {
        assert_failed_line_preserves_counts(3).await;
    }

    #[tokio::test]
    async fn test_newline_failure_preserves_counts() {
        assert_failed_line_preserves_counts(r#"{"id":"2"}"#.len()).await;
    }

    #[test]
    fn exportable_resource_types_are_letters_and_digits() {
        for ok in ["Patient", "Observation", "OperationOutcome", "Custom2"] {
            assert!(is_exportable_resource_type(ok), "{ok:?}");
        }
        let too_long = "A".repeat(65);
        for bad in [
            "",
            "a/b",
            "..",
            "/Patient",
            "Patient-1",
            "Patient.json",
            "Pati ent",
            "Pati\u{e9}nt",
            too_long.as_str(),
        ] {
            assert!(!is_exportable_resource_type(bad), "{bad:?}");
        }
    }

    #[test]
    fn check_components_accepts_export_and_submit_keys() {
        ExportPartKey::output("t1", ExportJobId::new(), "Patient", 0, 1)
            .check_components()
            .unwrap();
        ExportPartKey::error("t1", ExportJobId::new(), "OperationOutcome", 0, 1)
            .check_components()
            .unwrap();
        let locator = format!("submit-v1-{}", "0f".repeat(32));
        let mut key = ExportPartKey::output("a/b", ExportJobId::new(), locator, 3, 9);
        key.file_type = "deleted".to_string();
        key.check_components().unwrap();
    }

    #[test]
    fn check_components_refuses_path_syntax() {
        for bad in ["", "a/b", "..", ".", "/abs", "a\\b", "C:x", "a.b", "a b"] {
            let key = ExportPartKey::output("t1", ExportJobId::new(), bad, 0, 1);
            assert!(
                matches!(
                    key.check_components(),
                    Err(StorageError::BulkExport(
                        BulkExportError::TypeNotExportable { .. }
                    ))
                ),
                "{bad:?}"
            );
            let mut key = ExportPartKey::output("t1", ExportJobId::new(), "Patient", 0, 1);
            key.file_type = bad.to_string();
            assert!(key.check_components().is_err(), "{bad:?}");
        }
    }
}
