//! WAL upkeep outside `$bulk-submit` (#2025).
//!
//! `$bulk-submit` folds the WAL back at every file boundary (#978). Every other
//! write path relied on SQLite's passive auto-checkpoint, which cannot finish
//! while readers hold older snapshots, so concurrent transaction Bundles grew
//! the WAL to 36 GB. Nothing shrank it afterwards: auto-checkpoint only runs on
//! a commit, and the file keeps its size after a reset. Every later read went
//! through it, and every start rebuilt its index (~15 s).
//!
//! Under 20 concurrent transaction Bundles the WAL grows by 200–250 MB/s, so
//! the size is checked often and cheaply (a `stat`, no pooled connection) and
//! folded back in every pause of the load. The `TRUNCATE` waits only a second
//! while the server runs: with long Bundle transactions a longer wait seldom
//! truncated (118 of 143 passes still busy at 10 s) and held writers back,
//! raising the "database is locked" 503s from 4.6 % to 7.9 % (#1636). Only the
//! shutdown checkpoint, with no load left, waits longer.
//!
//! A purge (of a tenant, a type or one resource) truncates the WAL itself, so
//! the purged rows do not stay readable in the `-wal` file. When a reader or writer holds that checkpoint
//! up, the backend records that a truncate is owed, and the maintenance pass
//! truncates whatever the WAL size until one succeeds (#3667).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::SqliteBackend;
use super::bulk_submit::{CheckpointReport, checkpoint_wal_waiting};
use crate::error::{BackendError, StorageError, StorageResult};

/// A WAL file larger than this is folded back by [`SqliteBackend::maintain_wal`].
/// It matches the `wal_autocheckpoint` of 50,000 pages (~200 MiB), so a WAL
/// the auto-checkpoint keeps up with is never touched.
pub(super) const WAL_MAINTENANCE_BYTES: u64 = 256 * 1024 * 1024;

/// How long a maintenance pass's `TRUNCATE` waits for readers and writers
/// before leaving the rest to the next pass.
const RUNNING_TRUNCATE_WAIT: Duration = Duration::from_secs(1);

/// How long the shutdown checkpoint's `TRUNCATE` waits: the server has
/// drained, so only stragglers can be in the way.
const SHUTDOWN_TRUNCATE_WAIT: Duration = Duration::from_secs(10);

/// How long the checkpoint after a purge waits for readers and writers.
const PURGE_TRUNCATE_WAIT: Duration = Duration::from_secs(5);

/// Turns `secure_delete` on for a connection and restores the previous
/// setting when dropped, on every path out. While it is on, SQLite overwrites
/// deleted content with zeros, so a row deleted through this connection cannot
/// be read back from the free space of its page or from the pages it frees.
pub(super) struct SecureDeleteGuard<'c> {
    conn: &'c rusqlite::Connection,
    restore: i64,
}

impl<'c> SecureDeleteGuard<'c> {
    pub(super) fn enable(conn: &'c rusqlite::Connection) -> rusqlite::Result<Self> {
        let restore: i64 = conn.query_row("PRAGMA secure_delete", [], |row| row.get(0))?;
        conn.query_row("PRAGMA secure_delete = ON", [], |_| Ok(()))?;
        Ok(Self { conn, restore })
    }
}

impl Drop for SecureDeleteGuard<'_> {
    fn drop(&mut self) {
        let setting = match self.restore {
            0 => "OFF",
            1 => return,
            _ => "FAST",
        };
        if let Err(error) =
            self.conn
                .query_row(&format!("PRAGMA secure_delete = {setting}"), [], |_| Ok(()))
        {
            tracing::warn!(
                %error,
                setting,
                "could not restore a sqlite connection's secure_delete setting after a purge"
            );
        }
    }
}

/// Folds the WAL back into the database and truncates it once a purge (of a
/// tenant, a type or one resource) has committed, so the frames that still
/// hold the purged rows do not stay readable in the `-wal` file.
///
/// Never fails the purge, which is already committed: a checkpoint that a
/// reader or writer held up, or that errored, is logged and leaves
/// `truncate_owed` set, so the next maintenance pass retries it (#3667).
pub(super) fn checkpoint_after_purge(
    conn: &rusqlite::Connection,
    tenant: &str,
    truncate_owed: &AtomicBool,
) {
    truncate_owed.store(true, Ordering::SeqCst);
    let outcome = settling_purges(truncate_owed, || {
        checkpoint_wal_waiting(conn, PURGE_TRUNCATE_WAIT)
    });
    match outcome {
        Ok(report) if report.truncate_busy => tracing::warn!(
            tenant = %tenant,
            wal_frames_left = report.truncate_frames,
            truncate_wait_ms = PURGE_TRUNCATE_WAIT.as_millis() as u64,
            "sqlite WAL not truncated after a purge: a reader or writer was in the way; \
             purged rows stay readable in the -wal file until WAL maintenance truncates it"
        ),
        Ok(_) => {}
        Err(error) => tracing::warn!(
            tenant = %tenant,
            %error,
            "sqlite WAL checkpoint after a purge failed; \
             purged rows stay readable in the -wal file until WAL maintenance truncates it"
        ),
    }
}

/// Runs a truncating checkpoint and keeps `truncate_owed` right: clear once
/// the checkpoint has truncated the WAL, unchanged when it was busy or failed.
///
/// The flag is taken before the checkpoint starts and put back when it does
/// not truncate. A purge that commits while the checkpoint runs sets the flag
/// after that, and a success here leaves it set.
pub(super) fn settling_purges(
    truncate_owed: &AtomicBool,
    checkpoint: impl FnOnce() -> rusqlite::Result<CheckpointReport>,
) -> rusqlite::Result<CheckpointReport> {
    let mut taken = TakenTruncate {
        flag: truncate_owed,
        owed: truncate_owed.swap(false, Ordering::SeqCst),
    };
    let report = checkpoint()?;
    if !report.truncate_busy {
        taken.owed = false;
    }
    Ok(report)
}

/// Puts an owed truncate back when dropped, on every path out of a checkpoint
/// that did not truncate.
struct TakenTruncate<'f> {
    flag: &'f AtomicBool,
    owed: bool,
}

impl Drop for TakenTruncate<'_> {
    fn drop(&mut self) {
        if self.owed {
            self.flag.store(true, Ordering::SeqCst);
        }
    }
}

/// What one maintenance pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalMaintenance {
    /// Size of the WAL file before the pass.
    pub wal_file_bytes: u64,
    /// Size of the WAL file after the pass (0 once truncated).
    pub wal_file_bytes_after: u64,
    /// Whether the `TRUNCATE` step gave up on a reader or writer; the next pass
    /// retries.
    pub truncate_busy: bool,
}

impl SqliteBackend {
    /// Folds the WAL back into the database and truncates the file when it has
    /// grown past [`WAL_MAINTENANCE_BYTES`] (#2025). Meant to run every few
    /// seconds: below the threshold it only reads the file size, without a
    /// pooled connection. Past it, it copies passively first, then truncates,
    /// waiting at most a second for readers and writers. A busy pass leaves the
    /// rest to the next one.
    ///
    /// While a purge still waits for its truncate, the pass runs
    /// whatever the WAL size, with the same wait, until one truncates (#3667).
    /// `None` when nothing was due, or for an in-memory database.
    pub async fn maintain_wal(&self) -> StorageResult<Option<WalMaintenance>> {
        self.maintain_wal_over(WAL_MAINTENANCE_BYTES).await
    }

    /// Folds the WAL back and truncates it whatever its size, for a clean
    /// shutdown, so a restart does not inherit it (#2025).
    pub async fn checkpoint_wal_at_shutdown(&self) -> StorageResult<Option<WalMaintenance>> {
        self.maintain_wal_over(0).await
    }

    pub(super) async fn maintain_wal_over(
        &self,
        threshold: u64,
    ) -> StorageResult<Option<WalMaintenance>> {
        let Some(wal_path) = self.wal_path().map(std::path::Path::to_path_buf) else {
            return Ok(None);
        };
        let before = file_bytes(&wal_path);
        let truncate_owed = self.purge_truncate_owed().clone();
        if !truncate_owed.load(Ordering::SeqCst) && (before == 0 || before < threshold) {
            return Ok(None);
        }
        let wait = if threshold == 0 {
            SHUTDOWN_TRUNCATE_WAIT
        } else {
            RUNNING_TRUNCATE_WAIT
        };
        let report = self
            .run_blocking_to_completion(move |conn| {
                settling_purges(&truncate_owed, || checkpoint_wal_waiting(conn, wait)).map_err(
                    |e| {
                        StorageError::Backend(BackendError::Internal {
                            backend_name: "sqlite".to_string(),
                            message: format!("WAL checkpoint: {e}"),
                            source: None,
                        })
                    },
                )
            })
            .await?;
        let after = file_bytes(&wal_path);
        tracing::info!(
            wal_file_bytes = before,
            wal_file_bytes_after = after,
            wal_frames = report.wal_frames,
            passive_checkpointed = report.passive_checkpointed,
            truncate_busy = report.truncate_busy,
            truncate_wait_ms = wait.as_millis() as u64,
            duration_ms = report.duration.as_millis() as u64,
            "sqlite WAL folded back into the database"
        );
        Ok(Some(WalMaintenance {
            wal_file_bytes: before,
            wal_file_bytes_after: after,
            truncate_busy: report.truncate_busy,
        }))
    }
}

/// Size of a file, 0 when it does not exist.
fn file_bytes(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        BulkExportStorage, ExportRequest, PurgableStorage, ResourceStorage, StartExportInput,
    };
    use crate::tenant::{TenantContext, TenantId, TenantPermissions};
    use helios_fhir::FhirVersion;
    use serde_json::json;

    fn file_contains(path: &std::path::Path, needle: &str) -> bool {
        let bytes = std::fs::read(path).unwrap_or_default();
        bytes
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
    }

    /// [`file_contains`] without regard to ASCII case. FTS5 stores its terms
    /// lower-cased, so a search for the text as written misses them.
    fn file_contains_ignoring_case(path: &std::path::Path, needle: &str) -> bool {
        let bytes = std::fs::read(path).unwrap_or_default().to_ascii_lowercase();
        let needle = needle.to_ascii_lowercase();
        bytes
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
    }

    async fn create_patient(backend: &SqliteBackend, tenant: &TenantContext, family: &str) {
        create_named(backend, tenant, "Patient", "p1", family).await;
    }

    async fn create_named(
        backend: &SqliteBackend,
        tenant: &TenantContext,
        resource_type: &str,
        id: &str,
        family: &str,
    ) {
        backend
            .create(
                tenant,
                resource_type,
                json!({
                    "resourceType": resource_type,
                    "id": id,
                    "name": [{ "family": family }]
                }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
    }

    fn export_input(request_url: &str) -> StartExportInput {
        StartExportInput {
            request: ExportRequest::system(),
            transaction_time: chrono::Utc::now(),
            request_url: request_url.to_string(),
            owner_subject: None,
            fhir_version: FhirVersion::default(),
        }
    }

    async fn backend_with_writes(dir: &std::path::Path) -> SqliteBackend {
        let backend = SqliteBackend::open(dir.join("wal.db")).unwrap();
        backend.init_schema().unwrap();
        let tenant = TenantContext::new(TenantId::new("t"), TenantPermissions::full_access());
        for i in 0..50 {
            backend
                .create(
                    &tenant,
                    "Patient",
                    json!({ "resourceType": "Patient", "id": format!("p{i}") }),
                    FhirVersion::default(),
                )
                .await
                .unwrap();
        }
        backend
    }

    #[tokio::test]
    async fn a_wal_past_the_threshold_is_folded_back_and_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with_writes(dir.path()).await;
        let wal = dir.path().join("wal.db-wal");
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);

        let done = backend.maintain_wal_over(1).await.unwrap().expect("due");
        assert!(done.wal_file_bytes > 0);
        assert!(!done.truncate_busy);
        assert_eq!(done.wal_file_bytes_after, 0);
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);

        // Nothing left to do: the next pass is a no-op.
        assert_eq!(backend.maintain_wal_over(1).await.unwrap(), None);
    }

    /// A reader holding a WAL snapshot makes the pass give up after its wait,
    /// without hanging; the next pass, once the reader is done, truncates.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reader_in_the_wal_defers_truncation_to_the_next_pass() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with_writes(dir.path()).await;
        let reader = rusqlite::Connection::open(dir.path().join("wal.db")).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM resources", [], |row| row.get(0))
            .unwrap();
        // A write after the reader's snapshot, so the WAL holds frames it
        // still needs.
        let tenant = TenantContext::new(TenantId::new("t"), TenantPermissions::full_access());
        backend
            .create(
                &tenant,
                "Patient",
                json!({ "resourceType": "Patient", "id": "late" }),
                FhirVersion::default(),
            )
            .await
            .unwrap();

        let started = std::time::Instant::now();
        let busy = backend.maintain_wal_over(1).await.unwrap().expect("due");
        assert!(busy.truncate_busy);
        assert!(busy.wal_file_bytes_after > 0);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );

        reader.execute_batch("COMMIT").unwrap();
        let done = backend.maintain_wal_over(1).await.unwrap().expect("due");
        assert!(!done.truncate_busy);
        assert_eq!(done.wal_file_bytes_after, 0);
    }

    #[tokio::test]
    async fn a_small_wal_is_left_to_the_auto_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with_writes(dir.path()).await;
        assert_eq!(backend.maintain_wal().await.unwrap(), None);
        assert!(
            std::fs::metadata(dir.path().join("wal.db-wal"))
                .unwrap()
                .len()
                > 0
        );
    }

    #[tokio::test]
    async fn shutdown_truncates_whatever_the_size() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with_writes(dir.path()).await;
        let done = backend
            .checkpoint_wal_at_shutdown()
            .await
            .unwrap()
            .expect("due");
        assert_eq!(done.wal_file_bytes_after, 0);
    }

    #[tokio::test]
    async fn every_file_connection_caps_the_wal_it_keeps_after_a_reset() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with_writes(dir.path()).await;
        let conn = backend.get_connection().unwrap();
        let limit: i64 = conn
            .query_row("PRAGMA journal_size_limit", [], |row| row.get(0))
            .unwrap();
        assert_eq!(limit, 268_435_456);
    }

    #[tokio::test]
    async fn an_export_purge_leaves_the_request_in_neither_the_wal_nor_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("bulk_export.db");
        let wal = dir.path().join("bulk_export.db-wal");
        let backend = SqliteBackend::open(&db).unwrap();
        backend.init_schema().unwrap();
        let gone = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        let kept = TenantContext::new(TenantId::new("other"), TenantPermissions::full_access());
        let kept_job = backend
            .start_export(
                &kept,
                export_input("http://localhost/$export?_typeFilter=Patient%3Ffamily%3DKeptOther77"),
            )
            .await
            .unwrap();
        backend
            .start_export(
                &gone,
                export_input(
                    "http://localhost/$export?_typeFilter=Patient%3Ffamily%3DSecretAcme42",
                ),
            )
            .await
            .unwrap();
        assert!(
            file_contains(&wal, "SecretAcme42") || file_contains(&db, "SecretAcme42"),
            "the request must be on disk before the purge for the test to mean anything"
        );

        assert_eq!(backend.purge_tenant_exports("acme").await.unwrap(), 1);

        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
        assert!(!file_contains(&wal, "SecretAcme42"));
        assert!(!file_contains(&db, "SecretAcme42"));
        assert!(file_contains(&db, "KeptOther77"));
        assert!(backend.get_export_status(&kept, &kept_job).await.is_ok());
    }

    #[tokio::test]
    async fn a_tenant_purge_leaves_the_resources_in_neither_the_wal_nor_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("hfs.db");
        let wal = dir.path().join("hfs.db-wal");
        let backend = SqliteBackend::open(&db).unwrap();
        backend.init_schema().unwrap();
        let gone = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        let kept = TenantContext::new(TenantId::new("other"), TenantPermissions::full_access());
        for (tenant, family) in [(&gone, "SecretAcme42"), (&kept, "KeptOther77")] {
            create_patient(&backend, tenant, family).await;
        }
        assert!(file_contains(&wal, "SecretAcme42") || file_contains(&db, "SecretAcme42"));
        // The lower-cased form is the FTS5 term (#3666).
        assert!(
            file_contains(&wal, "secretacme42") || file_contains(&db, "secretacme42"),
            "the full-text term must be on disk before the purge for the test to mean anything"
        );

        assert_eq!(backend.purge_tenant_data("acme").await.unwrap(), 1);

        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
        assert!(!file_contains_ignoring_case(&wal, "SecretAcme42"));
        assert!(!file_contains_ignoring_case(&db, "SecretAcme42"));
        assert!(file_contains(&db, "KeptOther77"));
        assert!(file_contains(&db, "keptother77"));
    }

    /// An instance purge erases to the same standard as a tenant purge (#3821).
    #[tokio::test]
    async fn an_instance_purge_leaves_the_resource_in_neither_the_wal_nor_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("hfs.db");
        let wal = dir.path().join("hfs.db-wal");
        let backend = SqliteBackend::open(&db).unwrap();
        backend.init_schema().unwrap();
        let tenant = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        create_named(&backend, &tenant, "Patient", "gone", "SecretAcme42").await;
        create_named(&backend, &tenant, "Patient", "kept", "KeptOther77").await;
        assert!(
            file_contains_ignoring_case(&wal, "SecretAcme42")
                || file_contains_ignoring_case(&db, "SecretAcme42"),
            "the resource must be on disk before the purge for the test to mean anything"
        );

        backend.purge(&tenant, "Patient", "gone").await.unwrap();

        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
        assert!(!file_contains_ignoring_case(&wal, "SecretAcme42"));
        assert!(!file_contains_ignoring_case(&db, "SecretAcme42"));
        assert_fts_secure_delete_is_off(&backend);
        assert!(file_contains(&db, "KeptOther77"));
        assert!(
            backend
                .read(&tenant, "Patient", "gone")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            backend
                .read(&tenant, "Patient", "kept")
                .await
                .unwrap()
                .is_some()
        );
    }

    /// A type-level purge erases to the same standard as a tenant purge
    /// (#3821), and leaves the tenant's other types alone.
    #[tokio::test]
    async fn a_type_purge_leaves_the_resources_in_neither_the_wal_nor_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("hfs.db");
        let wal = dir.path().join("hfs.db-wal");
        let backend = SqliteBackend::open(&db).unwrap();
        backend.init_schema().unwrap();
        let tenant = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        create_named(&backend, &tenant, "Patient", "gone", "SecretAcme42").await;
        create_named(&backend, &tenant, "Practitioner", "kept", "KeptOther77").await;
        assert!(
            file_contains_ignoring_case(&wal, "SecretAcme42")
                || file_contains_ignoring_case(&db, "SecretAcme42"),
            "the resource must be on disk before the purge for the test to mean anything"
        );

        assert_eq!(backend.purge_all(&tenant, "Patient").await.unwrap(), 1);

        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
        assert!(!file_contains_ignoring_case(&wal, "SecretAcme42"));
        assert!(!file_contains_ignoring_case(&db, "SecretAcme42"));
        assert_fts_secure_delete_is_off(&backend);
        assert!(file_contains(&db, "KeptOther77"));
        assert!(
            backend
                .read(&tenant, "Practitioner", "kept")
                .await
                .unwrap()
                .is_some()
        );
    }

    /// The purge turned the FTS5 `secure-delete` option back off in every
    /// full-text table.
    fn assert_fts_secure_delete_is_off(backend: &SqliteBackend) {
        let conn = backend.get_connection().unwrap();
        for table in ["resource_fts", "search_index_fts"] {
            let secure_delete: i64 = conn
                .query_row(
                    &format!("SELECT v FROM {table}_config WHERE k = 'secure-delete'"),
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(secure_delete, 0, "{table}");
        }
    }

    /// The FTS5 `secure-delete` option is on only inside the purge's
    /// transaction, and the other tenant's full-text entries survive it.
    #[tokio::test]
    async fn a_tenant_purge_leaves_fts_secure_delete_off_and_the_other_tenant_searchable() {
        let dir = tempfile::tempdir().unwrap();
        let backend = SqliteBackend::open(dir.path().join("hfs.db")).unwrap();
        backend.init_schema().unwrap();
        let gone = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        let kept = TenantContext::new(TenantId::new("other"), TenantPermissions::full_access());
        for (tenant, family) in [(&gone, "SecretAcme42"), (&kept, "KeptOther77")] {
            create_patient(&backend, tenant, family).await;
        }
        let matches = |conn: &rusqlite::Connection, table: &str, term: &str| -> bool {
            conn.query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE {table} MATCH '{term}'"),
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
                > 0
        };
        {
            // One string entry per tenant, so `search_index_fts` holds both
            // terms whatever the search parameters in force index.
            let conn = backend.get_connection().unwrap();
            for (tenant, family) in [("acme", "SecretAcme42"), ("other", "KeptOther77")] {
                conn.execute(
                    "INSERT INTO search_index
                         (tenant_id, resource_type, resource_id, param_name, value_string)
                     VALUES (?1, 'Patient', 'p1', 'family', ?2)",
                    rusqlite::params![tenant, family],
                )
                .unwrap();
            }
            for table in ["resource_fts", "search_index_fts"] {
                for term in ["secretacme42", "keptother77"] {
                    assert!(
                        matches(&conn, table, term),
                        "{table} {term} before the purge"
                    );
                }
            }
        }

        assert_eq!(backend.purge_tenant_data("acme").await.unwrap(), 1);

        for file in ["hfs.db", "hfs.db-wal"] {
            assert!(
                !file_contains_ignoring_case(&dir.path().join(file), "SecretAcme42"),
                "{file}"
            );
        }

        let conn = backend.get_connection().unwrap();
        for table in ["resource_fts", "search_index_fts"] {
            let secure_delete: i64 = conn
                .query_row(
                    &format!("SELECT v FROM {table}_config WHERE k = 'secure-delete'"),
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(secure_delete, 0, "{table}");
            for (term, found) in [("secretacme42", false), ("keptother77", true)] {
                assert_eq!(matches(&conn, table, term), found, "{table} {term}");
            }
        }
    }

    /// A database created without FTS5 has neither full-text table; the purge
    /// skips them.
    #[tokio::test]
    async fn a_tenant_purge_works_without_the_fts_tables() {
        let dir = tempfile::tempdir().unwrap();
        let backend = SqliteBackend::open(dir.path().join("hfs.db")).unwrap();
        backend.init_schema().unwrap();
        let gone = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        create_patient(&backend, &gone, "SecretAcme42").await;
        {
            let conn = backend.get_connection().unwrap();
            conn.execute_batch(
                "DROP TRIGGER IF EXISTS search_index_fts_insert;
                 DROP TRIGGER IF EXISTS search_index_fts_delete;
                 DROP TRIGGER IF EXISTS search_index_fts_update;
                 DROP TABLE search_index_fts;
                 DROP TABLE resource_fts;",
            )
            .unwrap();
        }

        assert_eq!(backend.purge_tenant_data("acme").await.unwrap(), 1);
    }

    /// A reader holding a WAL snapshot keeps the purge from truncating; the
    /// purge still succeeds and records that the truncate is owed. The next
    /// maintenance pass after the reader is done truncates the log, far below
    /// the size threshold (#3667).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reader_in_the_wal_does_not_fail_the_purge() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("bulk_export.db");
        let wal = dir.path().join("bulk_export.db-wal");
        let backend = SqliteBackend::open(&db).unwrap();
        backend.init_schema().unwrap();
        let gone = TenantContext::new(TenantId::new("acme"), TenantPermissions::full_access());
        backend
            .start_export(
                &gone,
                export_input(
                    "http://localhost/$export?_typeFilter=Patient%3Ffamily%3DSecretAcme42",
                ),
            )
            .await
            .unwrap();
        let reader = rusqlite::Connection::open(&db).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM bulk_export_jobs", [], |row| {
                row.get(0)
            })
            .unwrap();

        assert_eq!(backend.purge_tenant_exports("acme").await.unwrap(), 1);
        let left = std::fs::metadata(&wal).unwrap().len();
        assert!(left > 0);
        assert!(left < WAL_MAINTENANCE_BYTES);
        assert!(backend.purge_truncate_owed().load(Ordering::SeqCst));

        // Still held up: the pass runs, gives up, and the truncate stays owed.
        let busy = backend.maintain_wal().await.unwrap().expect("owed");
        assert!(busy.truncate_busy);
        assert!(busy.wal_file_bytes_after > 0);
        assert!(backend.purge_truncate_owed().load(Ordering::SeqCst));

        reader.execute_batch("COMMIT").unwrap();
        drop(reader);
        let done = backend.maintain_wal().await.unwrap().expect("owed");
        assert!(!done.truncate_busy);
        assert_eq!(done.wal_file_bytes_after, 0);
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
        assert!(!backend.purge_truncate_owed().load(Ordering::SeqCst));
        assert!(!file_contains(&db, "SecretAcme42"));

        assert_eq!(backend.maintain_wal().await.unwrap(), None);
    }

    /// With no truncate owed, a pass leaves a small WAL alone, also after a
    /// purge whose own checkpoint truncated.
    #[tokio::test]
    async fn a_pass_with_no_truncate_owed_leaves_a_small_wal_alone() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with_writes(dir.path()).await;
        let wal = dir.path().join("wal.db-wal");
        assert_eq!(backend.purge_tenant_data("t").await.unwrap(), 50);
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), 0);
        assert!(!backend.purge_truncate_owed().load(Ordering::SeqCst));

        let tenant = TenantContext::new(TenantId::new("u"), TenantPermissions::full_access());
        backend
            .create(
                &tenant,
                "Patient",
                json!({ "resourceType": "Patient", "id": "after" }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        let small = std::fs::metadata(&wal).unwrap().len();
        assert!(small > 0);

        assert_eq!(backend.maintain_wal().await.unwrap(), None);
        assert_eq!(std::fs::metadata(&wal).unwrap().len(), small);
    }

    /// Any truncating checkpoint settles an owed truncate; one that is held
    /// up, or fails, leaves it owed.
    #[tokio::test]
    async fn only_a_checkpoint_that_truncated_clears_an_owed_truncate() {
        let dir = tempfile::tempdir().unwrap();
        let backend = backend_with_writes(dir.path()).await;
        let owed = backend.purge_truncate_owed().clone();
        let reader = rusqlite::Connection::open(dir.path().join("wal.db")).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM resources", [], |row| row.get(0))
            .unwrap();
        let tenant = TenantContext::new(TenantId::new("t"), TenantPermissions::full_access());
        backend
            .create(
                &tenant,
                "Patient",
                json!({ "resourceType": "Patient", "id": "late" }),
                FhirVersion::default(),
            )
            .await
            .unwrap();
        let conn = backend.get_connection().unwrap();

        owed.store(true, Ordering::SeqCst);
        let busy = settling_purges(&owed, || {
            checkpoint_wal_waiting(&conn, Duration::from_millis(50))
        })
        .unwrap();
        assert!(busy.truncate_busy);
        assert!(owed.load(Ordering::SeqCst));

        let failed = settling_purges(&owed, || Err(rusqlite::Error::QueryReturnedNoRows));
        assert!(failed.is_err());
        assert!(owed.load(Ordering::SeqCst));

        reader.execute_batch("COMMIT").unwrap();
        drop(reader);
        drop(conn);
        let done = backend
            .checkpoint_wal_at_shutdown()
            .await
            .unwrap()
            .expect("due");
        assert_eq!(done.wal_file_bytes_after, 0);
        assert!(!owed.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_purge_restores_the_connections_secure_delete_setting() {
        let dir = tempfile::tempdir().unwrap();
        let backend = SqliteBackend::open(dir.path().join("wal.db")).unwrap();
        backend.init_schema().unwrap();
        let conn = backend.get_connection().unwrap();
        let before: i64 = conn
            .query_row("PRAGMA secure_delete", [], |row| row.get(0))
            .unwrap();
        {
            let _guard = SecureDeleteGuard::enable(&conn).unwrap();
            let during: i64 = conn
                .query_row("PRAGMA secure_delete", [], |row| row.get(0))
                .unwrap();
            assert_eq!(during, 1);
        }
        let after: i64 = conn
            .query_row("PRAGMA secure_delete", [], |row| row.get(0))
            .unwrap();
        assert_eq!(after, before);
    }

    #[tokio::test]
    async fn an_in_memory_database_has_no_wal_to_maintain() {
        let backend = SqliteBackend::in_memory().unwrap();
        backend.init_schema().unwrap();
        assert_eq!(backend.checkpoint_wal_at_shutdown().await.unwrap(), None);
    }
}
