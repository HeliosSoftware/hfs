//! #4342: a hard stop during the search-index rebuild a bulk submit left owing
//! used to start the rebuild over from 0%. This drives the real `hfs` binary on
//! a SQLite file: it is killed (`SIGKILL` on Unix) in the middle of a rebuild
//! and again after it finished, and started over the same database each time.
//!
//! A kill does not lose what SQLite had committed but not yet synced, as a
//! power failure can. The one loss that matters, the clear of a finished
//! rebuild's marker, is put back by hand in the last step.

#![cfg(all(feature = "sqlite", feature = "R4"))]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use helios_persistence::backends::sqlite::{SqliteBackend, SqliteBackendConfig};
use helios_persistence::core::bulk_submit_worker::{
    ManifestLease, SubmitClaimStrategy, SubmitWorkerStorage,
};
use helios_persistence::core::{
    BulkProcessingOptions, BulkSubmitProvider, StreamingBulkSubmitProvider, SubmissionId, WorkerId,
};
use helios_persistence::search::ReindexCheckpoint;
use helios_persistence::tenant::{TenantContext, TenantId, TenantPermissions};

const DATA_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data");
/// Enough pages of [`BATCH_SIZE`] that the rebuild outlives the test noticing
/// its first checkpoint by a wide margin.
const PATIENTS: u64 = 6_000;
const BATCH_SIZE: &str = "2";
const TIMEOUT: Duration = Duration::from_secs(180);

const RESUMING_REBUILDS: &str = "resuming search-index rebuilds left outstanding";
const RESUMING_FROM_CHECKPOINT: &str = "search index rebuild resuming from checkpoint";
const CHECKPOINT_DISCARDED: &str = "search index rebuild checkpoint discarded";
const JOB_FINISHED: &str = "reindex job finished";
const GENERATION_STARTED: &str = "deferred reindex generation started";
const GENERATION_COMPLETED: &str = "deferred reindex generation completed";

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("http client")
}

fn free_port() -> u16 {
    loop {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        if port > 18000 {
            return port;
        }
    }
}

/// The directory that outlives every server of the test: the database and one
/// log per start. Removed at the end, or kept and named when the test failed.
struct Work(PathBuf);

impl Work {
    fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "reindex_resume_restart-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("working directory");
        Self(dir)
    }

    /// The database as the server's own storage layer sees it. It can be
    /// opened next to a running server.
    fn store(&self) -> SqliteBackend {
        SqliteBackend::with_config(
            self.0.join("fhir.db"),
            SqliteBackendConfig {
                data_dir: Some(DATA_DIR.into()),
                ..Default::default()
            },
        )
        .expect("open the database")
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("working directory kept: {}", self.0.display());
        } else {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// A running `hfs`, killed on drop.
struct Hfs {
    child: Child,
    port: u16,
    log: PathBuf,
}

impl Hfs {
    /// Starts `hfs` over the database in `work` and waits until it serves.
    async fn start(work: &Work, name: &str) -> Hfs {
        let port = free_port();
        let log = work.0.join(format!("{name}.log"));
        let output = std::fs::File::create(&log).expect("log file");
        let mut command = Command::new(env!("CARGO_BIN_EXE_hfs"));
        // Nothing in the caller's environment decides how this `hfs` runs.
        for (key, _) in std::env::vars_os() {
            if let Some(key) = key.to_str()
                && (key.starts_with("HFS_") || key.starts_with("OTEL_") || key == "RUST_LOG")
            {
                command.env_remove(key);
            }
        }
        command
            .current_dir(&work.0)
            .env("HFS_STORAGE_BACKEND", "sqlite")
            .env("HFS_DATABASE_URL", work.0.join("fhir.db"))
            .env("HFS_DATA_DIR", DATA_DIR)
            .env("HFS_SERVER_HOST", "127.0.0.1")
            .env("HFS_SERVER_PORT", port.to_string())
            .env("HFS_BASE_URL", format!("http://127.0.0.1:{port}"))
            .env("HFS_UI_ENABLED", "false")
            .env("HFS_SEED_CONFORMANCE", "false")
            .env("HFS_LOG_LEVEL", "info")
            .env("HFS_BULK_SUBMIT_ENABLED", "true")
            // By type and time, as a manifest too large to list its ids: the
            // walk that has a cursor.
            .env("HFS_BULK_SUBMIT_REINDEX_IDS_MAX", "0")
            .env("HFS_REINDEX_BATCH_SIZE", BATCH_SIZE)
            .stdin(Stdio::null())
            .stdout(output.try_clone().expect("log file"))
            .stderr(output);
        let child = command.spawn().expect("start hfs");
        let mut hfs = Hfs { child, port, log };
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Ok(response) = http().get(hfs.url("/metadata")).send().await
                && response.status().is_success()
            {
                return hfs;
            }
            if let Some(status) = hfs.child.try_wait().expect("poll hfs") {
                panic!("hfs exited ({status}) before serving:\n{}", hfs.log());
            }
            assert!(
                Instant::now() < deadline,
                "hfs did not answer /metadata within {TIMEOUT:?}:\n{}",
                hfs.log()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn lines(&self, needle: &str) -> Vec<String> {
        self.log()
            .lines()
            .filter(|line| line.contains(needle))
            .map(str::to_string)
            .collect()
    }

    /// Stops the process with no chance to clean up.
    fn kill(mut self) {
        self.child.kill().expect("kill hfs");
        self.child.wait().expect("reap hfs");
    }

    /// How many Patients a search that needs the index finds.
    async fn female_patients(&self) -> u64 {
        let bundle: serde_json::Value = http()
            .get(self.url("/Patient?gender=female&_summary=count"))
            .send()
            .await
            .expect("search")
            .json()
            .await
            .expect("a Bundle");
        bundle["total"]
            .as_u64()
            .unwrap_or_else(|| panic!("no total: {bundle}"))
    }

    /// Waits until the rebuild is over and nothing says one is owed.
    async fn wait_rebuilt(&self, store: &SqliteBackend, tenant: &TenantContext) {
        let deadline = Instant::now() + TIMEOUT;
        while self.lines(GENERATION_COMPLETED).is_empty()
            || owes_rebuild(store).await
            || checkpoint(store, tenant).await.is_some()
        {
            assert!(
                Instant::now() < deadline,
                "the rebuild did not finish within {TIMEOUT:?}:\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for Hfs {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn owes_rebuild(store: &SqliteBackend) -> bool {
    !store
        .list_manifests_awaiting_reindex(10)
        .await
        .expect("list pending rebuilds")
        .is_empty()
}

async fn checkpoint(store: &SqliteBackend, tenant: &TenantContext) -> Option<ReindexCheckpoint> {
    store
        .load_reindex_checkpoint(tenant)
        .await
        .expect("read the checkpoint")
}

/// Leaves what a server killed between publishing a manifest and rebuilding
/// its index leaves: stored Patients with no index entries, and the marker.
async fn seed(store: &SqliteBackend, tenant: &TenantContext) -> ManifestLease {
    let submission = SubmissionId::new("data-provider", "reindex-resume");
    store
        .create_submission(tenant, &submission, None)
        .await
        .expect("create submission");
    let manifest_id = store
        .add_manifest(
            tenant,
            &submission,
            Some("https://provider.example/manifest.json"),
            None,
        )
        .await
        .expect("add manifest")
        .manifest_id;
    let lease = store
        .claim_next_manifest(&WorkerId::new("seed"), Duration::from_secs(600))
        .await
        .expect("claim")
        .expect("a pending manifest");
    let lines: String = (0..PATIENTS)
        .map(|i| {
            format!("{{\"resourceType\":\"Patient\",\"id\":\"p{i}\",\"gender\":\"female\"}}\n")
        })
        .collect();
    let ingested = store
        .process_ndjson_stream(
            tenant,
            &submission,
            &manifest_id,
            "Patient",
            Box::new(tokio::io::BufReader::new(std::io::Cursor::new(
                lines.into_bytes(),
            ))),
            &BulkProcessingOptions::new()
                .with_batch_size(1_000)
                .with_file_url("https://provider.example/Patient.ndjson")
                .with_defer_indexing(true),
        )
        .await
        .expect("ingest");
    assert_eq!(ingested.counts.success, PATIENTS);
    store.finish_manifest(&lease).await.expect("finish");
    mark(store, &lease).await;
    lease
}

async fn mark(store: &SqliteBackend, lease: &ManifestLease) {
    store
        .mark_manifest_index_pending(lease, &["Patient".to_string()])
        .await
        .expect("mark the rebuild as owed");
}

/// The value of `field` in a log line written as `field=value`.
fn field(line: &str, field: &str) -> u64 {
    line.split_whitespace()
        .find_map(|word| word.strip_prefix(field)?.strip_prefix('='))
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("no {field} in: {line}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_server_resumes_its_index_rebuild_and_never_repeats_a_finished_one() {
    let work = Work::new();
    let tenant = TenantContext::new(TenantId::new("default"), TenantPermissions::full_access());
    let store = work.store();
    store.init_schema().expect("schema");
    let lease = seed(&store, &tenant).await;

    // 1. Killed in the middle of the rebuild.
    let hfs = Hfs::start(&work, "1-interrupted").await;
    let deadline = Instant::now() + TIMEOUT;
    while checkpoint(&store, &tenant)
        .await
        .is_none_or(|c| c.progress.streams.iter().all(|s| s.cursor.is_none()))
    {
        assert!(
            Instant::now() < deadline,
            "no checkpoint within {TIMEOUT:?}:\n{}",
            hfs.log()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    hfs.kill();
    let interrupted = checkpoint(&store, &tenant)
        .await
        .expect("the kill leaves the checkpoint");
    let saved: u64 = interrupted
        .progress
        .streams
        .iter()
        .map(|s| s.processed)
        .sum();
    assert!(
        (1..PATIENTS).contains(&saved),
        "the kill was meant to land mid-rebuild: {interrupted:?}"
    );
    assert!(owes_rebuild(&store).await);

    // 2. The next start continues from there and completes the index.
    let hfs = Hfs::start(&work, "2-resumed").await;
    hfs.wait_rebuilt(&store, &tenant).await;
    let resumed = hfs.lines(RESUMING_FROM_CHECKPOINT);
    assert_eq!(resumed.len(), 1, "{}", hfs.log());
    assert_eq!(field(&resumed[0], "processed"), saved, "{}", resumed[0]);
    assert!(hfs.lines(CHECKPOINT_DISCARDED).is_empty(), "{}", hfs.log());
    assert_eq!(hfs.female_patients().await, PATIENTS);
    hfs.kill();

    // 3. Killed after it finished: nothing is owed, so nothing runs.
    let hfs = Hfs::start(&work, "3-finished").await;
    // The startup scan runs beside the server; give it time to find something.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(hfs.lines(RESUMING_REBUILDS).is_empty(), "{}", hfs.log());
    assert!(hfs.lines(GENERATION_STARTED).is_empty(), "{}", hfs.log());
    assert_eq!(hfs.female_patients().await, PATIENTS);
    hfs.kill();

    // 4. The disk lost the end of the finished rebuild: the marker is back, and
    // so is the checkpoint, whose removal came after the marker's.
    mark(&store, &lease).await;
    let mut finished = interrupted;
    for stream in &mut finished.progress.streams {
        stream.cursor = None;
        stream.done = true;
        stream.processed = PATIENTS;
    }
    assert!(
        store
            .begin_reindex_checkpoint(&tenant, &finished, None)
            .await
            .expect("put the checkpoint back")
    );
    let hfs = Hfs::start(&work, "4-marker-lost").await;
    hfs.wait_rebuilt(&store, &tenant).await;
    let skipped = hfs.lines(RESUMING_FROM_CHECKPOINT);
    assert_eq!(skipped.len(), 1, "{}", hfs.log());
    assert!(skipped[0].contains("done=true"), "{}", skipped[0]);
    let job = hfs.lines(JOB_FINISHED);
    assert_eq!(job.len(), 1, "{}", hfs.log());
    assert_eq!(field(&job[0], "pages"), 0, "no page is read: {}", job[0]);
    assert!(hfs.lines(CHECKPOINT_DISCARDED).is_empty(), "{}", hfs.log());
    assert_eq!(hfs.female_patients().await, PATIENTS);
    hfs.kill();
}

/// A manifest that stored nothing leaves no receipt to find its types in. A
/// marker on it would never be cleared, and its submission never purged.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_clears_the_marker_of_a_manifest_that_stored_nothing() {
    let work = Work::new();
    let tenant = TenantContext::new(TenantId::new("default"), TenantPermissions::full_access());
    let store = work.store();
    store.init_schema().expect("schema");
    let submission = SubmissionId::new("data-provider", "stored-nothing");
    store
        .create_submission(&tenant, &submission, None)
        .await
        .expect("create submission");
    store
        .add_manifest(
            &tenant,
            &submission,
            Some("https://provider.example/manifest.json"),
            None,
        )
        .await
        .expect("add manifest");
    let lease = store
        .claim_next_manifest(&WorkerId::new("seed"), Duration::from_secs(600))
        .await
        .expect("claim")
        .expect("a pending manifest");
    store.finish_manifest(&lease).await.expect("finish");
    mark(&store, &lease).await;

    let hfs = Hfs::start(&work, "stored-nothing").await;
    let deadline = Instant::now() + Duration::from_secs(20);
    while owes_rebuild(&store).await {
        assert!(Instant::now() < deadline, "still owed:\n{}", hfs.log());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    hfs.kill();
}
