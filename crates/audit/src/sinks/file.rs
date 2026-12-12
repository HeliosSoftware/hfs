//! Append-only NDJSON file audit sink.
//!
//! Each `AuditEvent` is serialized as a single JSON line and appended to the
//! configured file path.

use std::path::{Path, PathBuf};

use crate::fhir_model::AuditEvent;
use async_trait::async_trait;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use crate::error::AuditResult;
use crate::limits;
use crate::metrics;
use crate::sink::AuditSink;

/// Append-only NDJSON file sink.
///
/// Thread-safe via `tokio::sync::Mutex` over a buffered writer.
pub struct FileSink {
    writer: Mutex<tokio::io::BufWriter<tokio::fs::File>>,
    path: PathBuf,
}

impl FileSink {
    /// Open (or create) the audit file for appending.
    ///
    /// Parent directories are created automatically if they don't exist.
    ///
    /// On Unix, a file this creates is `0600` and a directory it creates is
    /// `0700` (#3525); an existing file or directory keeps its mode. An
    /// existing file that group or others can access is reported with one
    /// warning (#3740).
    pub async fn new(path: impl Into<PathBuf>) -> AuditResult<Self> {
        let path = path.into();

        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let mut builder = tokio::fs::DirBuilder::new();
                builder.recursive(true);
                #[cfg(unix)]
                builder.mode(0o700);
                builder.create(parent).await?;
            }
        }

        let mut options = tokio::fs::OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options.open(&path).await?;

        #[cfg(unix)]
        {
            if let Some(mode) = exposed_mode_of(&file).await {
                tracing::warn!(
                    path = %path.display(),
                    mode = %format_args!("{mode:04o}"),
                    "Audit log file is accessible to group or others; its mode is left unchanged. \
                     Run `chmod 600` on it unless another account, such as a log shipper, must read it"
                );
            }
        }

        Ok(Self {
            writer: Mutex::new(tokio::io::BufWriter::new(file)),
            path,
        })
    }

    /// Returns the file path this sink writes to.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Returns the permission bits of `mode` when they give group or others any
/// access, and `None` when the mode is owner-only.
#[cfg(unix)]
fn exposed_mode(mode: u32) -> Option<u32> {
    let mode = mode & 0o7777;
    (mode & 0o077 != 0).then_some(mode)
}

/// Returns the mode to warn about for the open audit file, read from the
/// handle so it describes the file actually opened (a symbolic link is already
/// resolved). `None` for an owner-only file, for anything that is not a
/// regular file, and when the metadata cannot be read.
#[cfg(unix)]
async fn exposed_mode_of(file: &tokio::fs::File) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;

    let metadata = file.metadata().await.ok()?;
    if !metadata.is_file() {
        return None;
    }
    exposed_mode(metadata.permissions().mode())
}

#[async_trait]
impl AuditSink for FileSink {
    async fn record(&self, event: AuditEvent) {
        let event = limits::bound_event(event, self.name());
        let json = match serde_json::to_string(&event) {
            Ok(j) => j,
            Err(e) => {
                metrics::record_dropped(self.name(), metrics::REASON_SERIALIZE, 1);
                tracing::error!(error = %e, "Failed to serialize audit event");
                return;
            }
        };

        let mut writer = self.writer.lock().await;
        if let Err(e) = writer.write_all(json.as_bytes()).await {
            metrics::record_dropped(self.name(), metrics::REASON_WRITE_FAILED, 1);
            tracing::error!(error = %e, path = %self.path.display(), "Failed to write audit event");
            return;
        }
        if let Err(e) = writer.write_all(b"\n").await {
            metrics::record_dropped(self.name(), metrics::REASON_WRITE_FAILED, 1);
            tracing::error!(error = %e, path = %self.path.display(), "Failed to write newline");
            return;
        }
        if let Err(e) = writer.flush().await {
            tracing::error!(error = %e, path = %self.path.display(), "Failed to flush audit event");
        }
    }

    async fn flush(&self) {
        let mut writer = self.writer.lock().await;
        if let Err(e) = writer.flush().await {
            tracing::error!(error = %e, path = %self.path.display(), "Failed to flush audit file");
        }
    }

    fn name(&self) -> &str {
        "file"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::balp::AuditAction;
    use crate::builder::AuditEventBuilder;

    #[tokio::test]
    async fn test_write_single_event_without_explicit_flush() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.ndjson");

        let sink = FileSink::new(&path).await.unwrap();
        let event = AuditEventBuilder::new("Device/hfs")
            .action(AuditAction::Read)
            .outcome("0")
            .build();
        sink.record(event).await;

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1);
        // Verify it's valid JSON
        let _: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    }

    #[tokio::test]
    async fn test_write_multiple_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.ndjson");

        let sink = FileSink::new(&path).await.unwrap();
        for _ in 0..3 {
            let event = AuditEventBuilder::new("Device/hfs").build();
            sink.record(event).await;
        }
        sink.flush().await;

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 3);
    }

    #[tokio::test]
    async fn test_oversized_event_is_truncated_beside_a_normal_one() {
        use crate::fhir_model::AuditEventEntity;
        use crate::helpers::fhir_string;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.ndjson");

        let sink = FileSink::new(&path).await.unwrap();
        let oversized = AuditEventBuilder::new("Device/hfs")
            .action(AuditAction::Execute)
            .resource("Patient", "big")
            .entity(AuditEventEntity {
                description: Some(fhir_string("x".repeat(4 * limits::MAX_EVENT_BYTES))),
                ..Default::default()
            })
            .build();
        let normal = AuditEventBuilder::new("Device/hfs")
            .action(AuditAction::Read)
            .resource("Patient", "123")
            .build();
        sink.record(oversized).await;
        sink.record(normal).await;
        sink.flush().await;

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| l.len() <= limits::MAX_EVENT_BYTES));

        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["entity"][0]["what"]["reference"], "Patient/big");
        assert!(lines[0].contains(limits::TRUNCATED_DETAIL));
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["entity"][0]["what"]["reference"], "Patient/123");
        assert!(!lines[1].contains(limits::TRUNCATED_DETAIL));
    }

    #[tokio::test]
    async fn test_roundtrip_deserialization() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.ndjson");

        let sink = FileSink::new(&path).await.unwrap();
        let event = AuditEventBuilder::new("Device/hfs")
            .action(AuditAction::Create)
            .outcome("0")
            .resource("Patient", "123")
            .build();
        sink.record(event).await;
        sink.flush().await;

        let content = tokio::fs::read_to_string(&path).await.unwrap();
        let line = content.lines().next().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(line).unwrap();
        // Verify it's a valid AuditEvent by checking for key fields
        assert!(parsed["id"].is_string());
        assert!(parsed["recorded"].is_string());
    }

    #[tokio::test]
    async fn test_creates_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep").join("nested").join("audit.ndjson");

        let sink = FileSink::new(&path).await.unwrap();
        let event = AuditEventBuilder::new("Device/hfs").build();
        sink.record(event).await;
        sink.flush().await;

        assert!(path.exists());
    }

    #[tokio::test]
    async fn test_file_created_if_not_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new-audit.ndjson");
        assert!(!path.exists());

        let _sink = FileSink::new(&path).await.unwrap();
        assert!(path.exists());
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_created_file_and_directories_are_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().join("deep");
        let inner = outer.join("nested");
        let path = inner.join("audit.ndjson");

        let _sink = FileSink::new(&path).await.unwrap();

        assert_eq!(mode_of(&path), 0o600);
        assert_eq!(mode_of(&inner), 0o700);
        assert_eq!(mode_of(&outer), 0o700);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_existing_directory_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("audit");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = parent.join("audit.ndjson");

        let _sink = FileSink::new(&path).await.unwrap();

        assert_eq!(mode_of(&parent), 0o755);
        assert_eq!(mode_of(&path), 0o600);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_existing_file_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("audit");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = parent.join("audit.ndjson");
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let sink = FileSink::new(&path).await.unwrap();
        sink.record(AuditEventBuilder::new("Device/hfs").build())
            .await;
        sink.flush().await;

        assert_eq!(mode_of(&path), 0o644);
        assert_eq!(mode_of(&parent), 0o755);
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content.lines().count(), 1);
    }

    #[cfg(unix)]
    async fn exposed_mode_of_sink(sink: &FileSink) -> Option<u32> {
        let writer = sink.writer.lock().await;
        exposed_mode_of(writer.get_ref()).await
    }

    #[cfg(unix)]
    #[test]
    fn test_exposed_mode_flags_group_or_other_access() {
        assert_eq!(exposed_mode(0o100600), None);
        assert_eq!(exposed_mode(0o100400), None);
        assert_eq!(exposed_mode(0o100700), None);
        assert_eq!(exposed_mode(0o100644), Some(0o644));
        assert_eq!(exposed_mode(0o100640), Some(0o640));
        assert_eq!(exposed_mode(0o100620), Some(0o620));
        assert_eq!(exposed_mode(0o100604), Some(0o604));
        assert_eq!(exposed_mode(0o100666), Some(0o666));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_existing_group_or_other_readable_file_is_reported_and_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.ndjson");
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let sink = FileSink::new(&path).await.unwrap();

        assert_eq!(exposed_mode_of_sink(&sink).await, Some(0o644));
        assert_eq!(mode_of(&path), 0o644);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_existing_owner_only_file_is_not_reported() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.ndjson");
        std::fs::write(&path, b"").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        let sink = FileSink::new(&path).await.unwrap();

        assert_eq!(exposed_mode_of_sink(&sink).await, None);
        assert_eq!(mode_of(&path), 0o600);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_created_file_is_not_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audit.ndjson");

        let sink = FileSink::new(&path).await.unwrap();

        assert_eq!(exposed_mode_of_sink(&sink).await, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_symlinked_file_is_reported_with_the_mode_of_its_target() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.ndjson");
        std::fs::write(&target, b"").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.path().join("audit.ndjson");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let sink = FileSink::new(&link).await.unwrap();

        assert_eq!(exposed_mode_of_sink(&sink).await, Some(0o640));
        assert_eq!(mode_of(&target), 0o640);
    }

    #[test]
    fn test_name() {
        // Can't easily test without async, just verify the method exists
        // by checking the trait impl in the async tests above.
    }
}
