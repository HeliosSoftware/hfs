//! Entry point for the `hts` binary.

use clap::Parser;
use helios_hts::config::{Cli, Command, HtsConfig, ImportArgs, ImportFormat, detect_format};
use helios_hts::import::{
    BundleImportBackend, ClosureRebuild, ImportResult, ImportStats, LanguageFilter,
};
use helios_hts::snomed_edition::{ArchiveEditions, is_sctid};
use helios_persistence::core::database_url::redact_database_url;
use helios_persistence::tenant::TenantContext;
use tracing::info;

#[cfg(feature = "sqlite")]
use helios_hts::backends::SqliteTerminologyBackend;
#[cfg(feature = "sqlite")]
use helios_hts::state::AppState;

#[cfg(feature = "postgres")]
use helios_hts::backends::PostgresTerminologyBackend;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli
        .command
        .unwrap_or_else(|| Command::Run(HtsConfig::parse_from(["hts"])))
    {
        Command::Run(config) => {
            helios_observability::uptime::init();
            helios_observability::telemetry::init("hts", &config.log_level);
            helios_observability::metrics::init("hts");
            // Before the backend is built: the code-system precedence ordering
            // reads it once, on first use.
            helios_hts::snomed_edition::set_default_edition(&config.snomed_default_edition)
                .map_err(anyhow::Error::msg)?;
            info!(
                port = config.port,
                host = %config.host,
                storage_backend = %config.storage_backend,
                database_url = %redact_database_url(&config.database_url, &config.storage_backend),
                snomed_default_edition = helios_hts::snomed_edition::default_edition(),
                // Eagerly resolve the HELIOS_OBS_MODE OnceLock at boot and stamp
                // it into the startup line. The same-session A/B benchmark (#297)
                // greps this to assert each arm's server actually resolved to the
                // arm it set — a server that silently ignored the env var (e.g.
                // built without the observability arm switch) is caught here
                // rather than producing a clean-looking table of ~zero deltas.
                obs_mode = ?helios_observability::mode::mode(),
                "Starting Helios Terminology Server"
            );
            run_server(config).await
        }
        Command::Import(args) => {
            let log_level = if args.verbose {
                "debug"
            } else {
                &args.log_level
            };
            helios_observability::telemetry::init("hts", log_level);
            let code = run_import(args).await?;
            std::process::exit(code);
        }
    }
}

// ── Server ────────────────────────────────────────────────────────────────────

/// Warns at startup when the listener can be reached from other hosts and no
/// `HTS_API_TOKEN` guards the writes.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
fn warn_if_exposed(listener: &tokio::net::TcpListener, config: &HtsConfig) -> std::io::Result<()> {
    if config.api_token_configured() {
        return Ok(());
    }
    helios_observability::exposure::warn_if_exposed(
        "hts",
        listener.local_addr()?.ip(),
        "read all terminology content, and change it through writes, /import and $closure",
    );
    Ok(())
}

#[cfg(feature = "sqlite")]
async fn run_server(config: HtsConfig) -> anyhow::Result<()> {
    if config.storage_backend == "postgres" {
        #[cfg(feature = "postgres")]
        return run_server_postgres(config).await;
        #[cfg(not(feature = "postgres"))]
        anyhow::bail!(
            "postgres storage backend requested but the 'postgres' feature is not enabled. \
             Rebuild with `--features postgres`."
        );
    }

    use helios_persistence::backends::sqlite::SqliteBackend;

    // Defer the FTS prebuild until after bootstrap so the index is built once
    // on the final post-import data rather than on stale data the bootstrap
    // sync is about to change.
    let backend = SqliteTerminologyBackend::new_without_fts_prebuild(&config.database_url)?
        .with_max_compose_rows(config.max_compose_rows);

    bootstrap_sync_sqlite(&backend, &config).await?;
    warn_about_unranked_content(backend.unranked_content());

    // Rebuild closures invalidated by bootstrap re-import and materialize the
    // FTS index on the final data, matching the post-import steps the CLI
    // `hts import` path performs. Runs before the server accepts requests.
    // It logs every code system it leaves without a closure for its size; that
    // does not stop the server from starting.
    let closures = backend
        .finalize_after_bootstrap()
        .map_err(|e| anyhow::anyhow!("post-bootstrap finalization failed: {e}"))?;
    if closures.rebuilt > 0 {
        info!(
            systems = closures.rebuilt,
            "Rebuilt concept closures after bootstrap"
        );
    }

    let resource_store = SqliteBackend::open(&config.database_url)
        .map_err(|e| anyhow::anyhow!("Failed to open resource store: {e}"))?;
    resource_store
        .init_schema()
        .map_err(|e| anyhow::anyhow!("Failed to initialize resource store schema: {e}"))?;

    info!("Resource store (helios-persistence) initialized alongside HTS backend");

    let state = AppState::new(backend)
        .with_resource_store(resource_store)
        .with_max_expansion_size(config.max_expansion_size)
        .with_max_expansion_size_ceiling(config.max_expansion_size_ceiling)
        .with_max_search_page_bytes(config.max_search_page_bytes);

    let app = helios_hts::server::create_app(&config, state);

    let addr = config.socket_addr();
    info!(address = %addr, "HTS listening");

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    warn_if_exposed(&listener, &config)?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let signal = helios_observability::shutdown::signal().await;
            info!(signal, "Shutdown signal received, draining connections");
        })
        .await?;
    // After the drain, so spans from the draining requests are exported too.
    helios_observability::telemetry::shutdown();
    Ok(())
}

#[cfg(not(feature = "sqlite"))]
async fn run_server(config: HtsConfig) -> anyhow::Result<()> {
    if config.storage_backend == "postgres" {
        #[cfg(feature = "postgres")]
        return run_server_postgres(config).await;
        #[cfg(not(feature = "postgres"))]
        anyhow::bail!(
            "No storage backend feature is enabled. \
             Rebuild with `--features sqlite` or `--features postgres`."
        );
    }
    anyhow::bail!(
        "No storage backend feature is enabled. \
         Rebuild with `--features sqlite` (or another backend feature)."
    )
}

#[cfg(feature = "postgres")]
async fn run_server_postgres(config: HtsConfig) -> anyhow::Result<()> {
    use helios_persistence::backends::postgres::PostgresBackend;

    let backend = PostgresTerminologyBackend::new(&config.database_url)
        .await?
        .with_max_compose_rows(config.max_compose_rows)
        .with_expansion_cache_bytes(config.expansion_cache_bytes);

    // The server is not listening yet, so no request waits on the bootstrap
    // import or its closure rebuild: run them without the statement timeout.
    let maintenance = backend.begin_maintenance();
    bootstrap_sync_postgres(&backend, &config).await?;
    warn_about_unranked_content(backend.unranked_content().await);

    // Rebuild any concept closures invalidated by bootstrap re-import, matching
    // the post-import step the CLI `hts import` path performs. Without this a
    // bootstrapped server can come up with chunked SNOMED/LOINC closure data
    // wiped during import and never rebuilt. Idempotent — only systems missing
    // closure rows are recomputed. It logs every code system it leaves without
    // a closure for its size; that does not stop the server from starting.
    let closures = backend
        .rebuild_closures()
        .await
        .map_err(|e| anyhow::anyhow!("post-bootstrap closure rebuild failed: {e}"))?;
    if closures.rebuilt > 0 {
        info!(
            systems = closures.rebuilt,
            "Rebuilt concept closures after bootstrap"
        );
    }
    drop(maintenance);

    let resource_store =
        PostgresBackend::from_named_connection_string(&config.database_url, "HTS_DATABASE_URL")
            .await
            .map_err(|e| anyhow::anyhow!("Failed to open PostgreSQL resource store: {e}"))?;
    resource_store.init_schema().await.map_err(|e| {
        anyhow::anyhow!("Failed to initialize PostgreSQL resource store schema: {e}")
    })?;

    info!("PostgreSQL resource store (helios-persistence) initialized");

    let state = helios_hts::state::AppState::new(backend)
        .with_resource_store_pg(resource_store)
        .with_max_expansion_size(config.max_expansion_size)
        .with_max_expansion_size_ceiling(config.max_expansion_size_ceiling)
        .with_max_search_page_bytes(config.max_search_page_bytes);

    let app = helios_hts::server::create_app(&config, state);

    let addr = config.socket_addr();
    info!(address = %addr, "HTS (PostgreSQL) listening");

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    warn_if_exposed(&listener, &config)?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let signal = helios_observability::shutdown::signal().await;
            info!(signal, "Shutdown signal received, draining connections");
        })
        .await?;
    // After the drain, so spans from the draining requests are exported too.
    helios_observability::telemetry::shutdown();
    Ok(())
}

// ── Bootstrap ─────────────────────────────────────────────────────────────────

/// Warn about stored content that no import has ranked. Runs after the
/// bootstrap sync, which ranks whatever the bootstrap directory re-imports. A
/// failed check is logged and does not stop the server.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
fn warn_about_unranked_content(
    unranked: Result<helios_hts::backends::UnrankedContent, helios_hts::error::HtsError>,
) {
    match unranked {
        Ok(unranked) => {
            unranked.warn_if_any();
        }
        Err(e) => tracing::warn!(error = %e, "could not check for unranked terminology content"),
    }
}

/// If `bootstrap_dir` is non-empty and points at an existing directory,
/// synchronize its contents into the connected database: every recognized file
/// is hashed (SHA-256) and imported only when its hash is absent from, or
/// differs from, the `bootstrap_imports` ledger. Unchanged files are skipped
/// without re-parsing. Otherwise log and no-op.
///
/// Unlike the previous first-run-only behavior, this runs on every startup, so
/// files added to the directory after the first boot — and updated terminology
/// releases that replace an existing file — are picked up automatically. The
/// underlying import is idempotent (upsert keyed on canonical `(url, version)`),
/// so re-importing a changed file refreshes it in place.
///
/// Triggered by `HTS_BOOTSTRAP_DIR`; the Docker image sets this to
/// `/app/terminology-data` so first `docker run` yields a populated server.
#[cfg(feature = "sqlite")]
async fn bootstrap_sync_sqlite(
    backend: &SqliteTerminologyBackend,
    config: &HtsConfig,
) -> anyhow::Result<()> {
    let Some(dir) = resolve_bootstrap_dir(&config.bootstrap_dir) else {
        return Ok(());
    };
    let tracker = BootstrapTracker::Sqlite(backend);
    bootstrap_sync(&tracker, backend, &dir, config).await
}

#[cfg(feature = "postgres")]
async fn bootstrap_sync_postgres(
    backend: &PostgresTerminologyBackend,
    config: &HtsConfig,
) -> anyhow::Result<()> {
    let Some(dir) = resolve_bootstrap_dir(&config.bootstrap_dir) else {
        return Ok(());
    };
    let tracker = BootstrapTracker::Postgres(backend);
    bootstrap_sync(&tracker, backend, &dir, config).await
}

/// Backend-agnostic bootstrap sync: import the directory, gating each file on
/// its content hash via `tracker`.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
async fn bootstrap_sync(
    tracker: &BootstrapTracker<'_>,
    backend: &dyn BundleImportBackend,
    dir: &std::path::Path,
    config: &HtsConfig,
) -> anyhow::Result<()> {
    let batch_size = config.bootstrap_batch_size;
    let languages = LanguageFilter::parse(&config.import_languages);
    let editions = ArchiveEditions::parse(&config.snomed_archive_editions)
        .map_err(|e| anyhow::anyhow!("HTS_SNOMED_ARCHIVE_EDITIONS: {e}"))?;
    let missing = editions.missing_from(dir);
    if !missing.is_empty() {
        tracing::warn!(
            files = ?missing,
            "HTS_SNOMED_ARCHIVE_EDITIONS names files that the bootstrap directory does not hold"
        );
    }
    info!(
        bootstrap_dir = %dir.display(),
        batch_size,
        import_languages = %languages.canonical_spec(),
        "bootstrap: syncing terminology directory"
    );
    let ctx = TenantContext::system();
    let (stats, imported, skipped) = import_directory_files(
        backend,
        &ctx,
        dir,
        batch_size,
        false,
        &languages,
        &editions,
        Some(tracker),
    )
    .await
    .map_err(|e| anyhow::anyhow!("bootstrap import failed: {e}"))?;
    info!(
        imported_files = imported,
        skipped_files = skipped,
        code_systems = stats.code_systems,
        value_sets = stats.value_sets,
        concept_maps = stats.concept_maps,
        concepts = stats.concepts,
        "bootstrap sync complete"
    );
    // Mirrors what print_import_summary already does for the CLI path (see
    // below): a bootstrap file that partially fails still reports overall
    // success above, so surface the non-fatal errors here too instead of
    // discarding them — that silence is exactly how issue #802 went
    // unnoticed (14,567 "no separator" errors, zero concepts, clean logs).
    if !stats.errors.is_empty() {
        tracing::warn!(
            error_count = stats.errors.len(),
            "bootstrap sync completed with non-fatal errors"
        );
        for e in stats.errors.iter().take(10) {
            tracing::warn!(error = %e, "bootstrap import error");
        }
    }
    match tracker.refusal_totals().await {
        Ok(totals) => {
            let held: Vec<(String, i64)> = totals
                .into_iter()
                .filter(|(path, _)| dir.join(path).exists())
                .collect();
            let resources: u64 = held.iter().map(|(_, n)| (*n).max(0) as u64).sum();
            helios_observability::bootstrap_metrics::set_bootstrap_refusals(
                held.len() as u64,
                resources,
            );
            if !held.is_empty() {
                let files: Vec<&str> = held.iter().map(|(path, _)| path.as_str()).collect();
                tracing::warn!(
                    refused_files = held.len(),
                    refused_resources = resources,
                    files = ?files,
                    "bootstrap files have resources left out because REST resources hold \
                     their canonical or id; they are imported at the first startup after \
                     those REST resources are deleted"
                );
            }
        }
        Err(e) => tracing::warn!(
            error = %e,
            "could not read the bootstrap refusal ledger"
        ),
    }
    Ok(())
}

/// Adds the code systems this import left without a closure for its size to
/// its errors, which are printed with the summary and make the exit code 2.
/// One that was refused before this import and not written by it is no error.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
fn report_closures(closures: &ClosureRebuild, stats: &mut ImportStats) {
    stats.errors.extend(closures.refusal());
    info!(systems = closures.rebuilt, "Concept closures ready");
}

/// Parse `HTS_BOOTSTRAP_DIR`: empty string → no bootstrap, non-existent path
/// → warn + no bootstrap, otherwise return the resolved path.
fn resolve_bootstrap_dir(bootstrap_dir: &str) -> Option<std::path::PathBuf> {
    if bootstrap_dir.is_empty() {
        return None;
    }
    let dir = std::path::PathBuf::from(bootstrap_dir);
    if !dir.is_dir() {
        tracing::warn!(
            bootstrap_dir,
            "HTS_BOOTSTRAP_DIR is set but does not point at an existing directory; skipping"
        );
        return None;
    }
    Some(dir)
}

/// Ledger over the `bootstrap_imports` table, used by [`import_directory_files`]
/// to skip files that have already been imported with identical content.
///
/// Backend-specific because the SQLite pool is blocking (run on a
/// `spawn_blocking` worker) while the PostgreSQL pool is async.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
enum BootstrapTracker<'a> {
    #[cfg(feature = "sqlite")]
    Sqlite(&'a SqliteTerminologyBackend),
    #[cfg(feature = "postgres")]
    Postgres(&'a PostgresTerminologyBackend),
}

/// A previously-recorded bootstrap ledger row.
///
/// `mtime_unix` is `None` for rows written by an older HTS that predates the
/// column, forcing a content-hash comparison on first boot after upgrade.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
struct LedgerRecord {
    content_hash: String,
    size_bytes: i64,
    mtime_unix: Option<i64>,
    applied: AppliedOptions,
}

/// The import options that shaped what a bootstrap file stored. They are
/// recorded beside the content hash, so an unchanged file is imported again
/// when one of them changes.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AppliedOptions {
    /// `HTS_IMPORT_LANGUAGES` in canonical form. Empty = no filtering (a
    /// format without languages, or the allow-all default).
    languages: String,
    /// For a SNOMED CT archive, its entry in `HTS_SNOMED_ARCHIVE_EDITIONS`, or
    /// [`detected_edition_marker`] when it has none. Empty for other formats,
    /// and in rows of an HTS that did not record the detection.
    snomed_edition: String,
}

/// Recorded as `AppliedOptions.snomed_edition` when the edition was detected.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
fn detected_edition_marker() -> String {
    format!(
        "detected:{}",
        helios_hts::snomed_edition::DETECTION_REVISION
    )
}

/// `true` when the backend holds the SNOMED CT archive under the version this
/// build detects for it. `false`, after a warning, means that the archive is to
/// be imported again.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
async fn stored_as_detected(
    backend: &dyn BundleImportBackend,
    ctx: &TenantContext,
    archive: &std::path::Path,
    languages: &LanguageFilter,
) -> bool {
    use helios_hts::import::snomed_rf2::detect_snomed_version;
    use helios_hts::snomed_edition::SNOMED_URL;

    let check = async {
        let version = detect_snomed_version(archive, languages).await?;
        let stored = backend
            .code_system_version_has_concepts(ctx, SNOMED_URL, &version)
            .await?;
        Ok::<_, helios_hts::error::HtsError>((version, stored))
    };
    match check.await {
        Ok((_, true)) => true,
        Ok((version, false)) => {
            tracing::warn!(
                archive = %archive.display(),
                %version,
                "the version detected for this SNOMED CT archive is not stored; importing the \
                 archive again. If an earlier HTS stored it under another version, delete that \
                 CodeSystem"
            );
            false
        }
        Err(e) => {
            tracing::warn!(
                archive = %archive.display(),
                error = %e,
                "could not check the edition of a SNOMED CT archive; importing it again"
            );
            false
        }
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
impl BootstrapTracker<'_> {
    /// The full ledger row previously recorded for `path` (file name), if any.
    async fn imported_record(&self, path: &str) -> anyhow::Result<Option<LedgerRecord>> {
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(backend) => {
                use rusqlite::OptionalExtension;
                let pool = backend.pool().clone();
                let key = path.to_string();
                let rec =
                    tokio::task::spawn_blocking(move || -> anyhow::Result<Option<LedgerRecord>> {
                        let conn = pool.get()?;
                        let r = conn
                            .query_row(
                                "SELECT content_hash, size_bytes, mtime_unix, languages, \
                                        snomed_edition \
                                 FROM bootstrap_imports WHERE path = ?1",
                                [&key],
                                |r| {
                                    Ok(LedgerRecord {
                                        content_hash: r.get(0)?,
                                        size_bytes: r.get(1)?,
                                        mtime_unix: r.get(2)?,
                                        applied: AppliedOptions {
                                            languages: r.get(3)?,
                                            snomed_edition: r.get(4)?,
                                        },
                                    })
                                },
                            )
                            .optional()?;
                        Ok(r)
                    })
                    .await??;
                Ok(rec)
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(backend) => {
                let client = backend.pool().get().await?;
                let row = client
                    .query_opt(
                        "SELECT content_hash, size_bytes, mtime_unix, languages, \
                                snomed_edition \
                         FROM bootstrap_imports WHERE path = $1",
                        &[&path],
                    )
                    .await?;
                Ok(row.map(|r| LedgerRecord {
                    content_hash: r.get(0),
                    size_bytes: r.get(1),
                    mtime_unix: r.get(2),
                    applied: AppliedOptions {
                        languages: r.get(3),
                        snomed_edition: r.get(4),
                    },
                }))
            }
        }
    }

    /// Record (insert or update) the content hash, size, mtime and applied
    /// import options for `path`.
    async fn record(
        &self,
        path: &str,
        hash: &str,
        size: i64,
        mtime_unix: Option<i64>,
        applied: &AppliedOptions,
    ) -> anyhow::Result<()> {
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(backend) => {
                let pool = backend.pool().clone();
                let (key, hash, applied) = (path.to_string(), hash.to_string(), applied.clone());
                tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                    let conn = pool.get()?;
                    conn.execute(
                        "INSERT INTO bootstrap_imports \
                             (path, content_hash, size_bytes, mtime_unix, languages, \
                              snomed_edition) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                         ON CONFLICT(path) DO UPDATE SET \
                             content_hash = excluded.content_hash, \
                             size_bytes   = excluded.size_bytes, \
                             mtime_unix   = excluded.mtime_unix, \
                             languages    = excluded.languages, \
                             snomed_edition = excluded.snomed_edition, \
                             imported_at  = datetime('now')",
                        rusqlite::params![
                            key,
                            hash,
                            size,
                            mtime_unix,
                            applied.languages,
                            applied.snomed_edition
                        ],
                    )?;
                    Ok(())
                })
                .await??;
                Ok(())
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(backend) => {
                let client = backend.pool().get().await?;
                client
                    .execute(
                        "INSERT INTO bootstrap_imports \
                             (path, content_hash, size_bytes, mtime_unix, languages, \
                              snomed_edition) \
                         VALUES ($1, $2, $3, $4, $5, $6) \
                         ON CONFLICT (path) DO UPDATE SET \
                             content_hash = EXCLUDED.content_hash, \
                             size_bytes   = EXCLUDED.size_bytes, \
                             mtime_unix   = EXCLUDED.mtime_unix, \
                             languages    = EXCLUDED.languages, \
                             snomed_edition = EXCLUDED.snomed_edition, \
                             imported_at  = now()",
                        &[
                            &path,
                            &hash,
                            &size,
                            &mtime_unix,
                            &applied.languages,
                            &applied.snomed_edition,
                        ],
                    )
                    .await?;
                Ok(())
            }
        }
    }

    /// The resources the last import of `path` left out because a REST
    /// resource held their canonical or id.
    async fn refusals(
        &self,
        path: &str,
    ) -> anyhow::Result<Vec<helios_hts::import::RefusedResource>> {
        use helios_hts::import::RefusedResource;
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(backend) => {
                let pool = backend.pool().clone();
                let key = path.to_string();
                let refused =
                    tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<RefusedResource>> {
                        let conn = pool.get()?;
                        let mut statement = conn.prepare(
                            "SELECT resource_type, source_id, url, version \
                             FROM bootstrap_refusals WHERE path = ?1 \
                             ORDER BY resource_type, source_id, url, version",
                        )?;
                        let refused = statement
                            .query_map([&key], |r| {
                                let version: String = r.get(3)?;
                                Ok(RefusedResource {
                                    resource_type: r.get(0)?,
                                    id: r.get(1)?,
                                    url: r.get(2)?,
                                    version: (!version.is_empty()).then_some(version),
                                })
                            })?
                            .collect::<Result<Vec<_>, _>>()?;
                        Ok(refused)
                    })
                    .await??;
                Ok(refused)
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(backend) => {
                let client = backend.pool().get().await?;
                let rows = client
                    .query(
                        "SELECT resource_type, source_id, url, version \
                         FROM bootstrap_refusals WHERE path = $1 \
                         ORDER BY resource_type, source_id, url, version",
                        &[&path],
                    )
                    .await?;
                Ok(rows
                    .into_iter()
                    .map(|r| {
                        let version: String = r.get(3);
                        RefusedResource {
                            resource_type: r.get(0),
                            id: r.get(1),
                            url: r.get(2),
                            version: (!version.is_empty()).then_some(version),
                        }
                    })
                    .collect())
            }
        }
    }

    /// Replace the resources recorded as left out of `path` with `refused`.
    async fn set_refusals(
        &self,
        path: &str,
        refused: &[helios_hts::import::RefusedResource],
    ) -> anyhow::Result<()> {
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(backend) => {
                let pool = backend.pool().clone();
                let key = path.to_string();
                let refused = refused.to_vec();
                tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                    let mut conn = pool.get()?;
                    let tx = conn.transaction()?;
                    tx.execute("DELETE FROM bootstrap_refusals WHERE path = ?1", [&key])?;
                    for resource in &refused {
                        tx.execute(
                            "INSERT OR IGNORE INTO bootstrap_refusals \
                                 (path, resource_type, source_id, url, version) \
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                            rusqlite::params![
                                key,
                                resource.resource_type,
                                resource.id,
                                resource.url,
                                resource.version.as_deref().unwrap_or(""),
                            ],
                        )?;
                    }
                    tx.commit()?;
                    Ok(())
                })
                .await??;
                Ok(())
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(backend) => {
                let mut client = backend.pool().get().await?;
                let tx = client.transaction().await?;
                tx.execute("DELETE FROM bootstrap_refusals WHERE path = $1", &[&path])
                    .await?;
                if !refused.is_empty() {
                    let types: Vec<&str> =
                        refused.iter().map(|r| r.resource_type.as_str()).collect();
                    let ids: Vec<&str> = refused.iter().map(|r| r.id.as_str()).collect();
                    let urls: Vec<&str> = refused.iter().map(|r| r.url.as_str()).collect();
                    let versions: Vec<&str> = refused
                        .iter()
                        .map(|r| r.version.as_deref().unwrap_or(""))
                        .collect();
                    tx.execute(
                        "INSERT INTO bootstrap_refusals \
                             (path, resource_type, source_id, url, version) \
                         SELECT $1::text, r.resource_type, r.source_id, r.url, r.version \
                         FROM unnest($2::text[], $3::text[], $4::text[], $5::text[]) \
                             AS r(resource_type, source_id, url, version) \
                         ON CONFLICT DO NOTHING",
                        &[&path, &types, &ids, &urls, &versions],
                    )
                    .await?;
                }
                tx.commit().await?;
                Ok(())
            }
        }
    }

    /// Whether every resource in `refused` is still held by a REST resource.
    async fn refusals_stand(
        &self,
        refused: &[helios_hts::import::RefusedResource],
    ) -> anyhow::Result<bool> {
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(backend) => {
                let backend = (*backend).clone();
                let refused = refused.to_vec();
                let stand = tokio::task::spawn_blocking(move || -> anyhow::Result<bool> {
                    backend
                        .import_refusals_stand(&refused)
                        .map_err(|e| anyhow::anyhow!("{e}"))
                })
                .await??;
                Ok(stand)
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(backend) => backend
                .import_refusals_stand(refused)
                .await
                .map_err(|e| anyhow::anyhow!("{e}")),
        }
    }

    /// Every bootstrap file with resources recorded as left out, with how many.
    async fn refusal_totals(&self) -> anyhow::Result<Vec<(String, i64)>> {
        const SQL: &str =
            "SELECT path, COUNT(*) FROM bootstrap_refusals GROUP BY path ORDER BY path";
        match self {
            #[cfg(feature = "sqlite")]
            Self::Sqlite(backend) => {
                let pool = backend.pool().clone();
                let totals =
                    tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<(String, i64)>> {
                        let conn = pool.get()?;
                        let mut statement = conn.prepare(SQL)?;
                        let totals = statement
                            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                            .collect::<Result<Vec<_>, _>>()?;
                        Ok(totals)
                    })
                    .await??;
                Ok(totals)
            }
            #[cfg(feature = "postgres")]
            Self::Postgres(backend) => {
                let client = backend.pool().get().await?;
                let rows = client.query(SQL, &[]).await?;
                Ok(rows.into_iter().map(|r| (r.get(0), r.get(1))).collect())
            }
        }
    }
}

/// How many resources of an unchanged bootstrap file are still left out
/// because a REST resource holds their canonical or id; `Some(0)` when none
/// were left out. `None` when one of them is free again, or when that cannot
/// be established: the file is then imported again.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
async fn standing_refusals(tracker: &BootstrapTracker<'_>, fname: &str) -> Option<usize> {
    let refused = match tracker.refusals(fname).await {
        Ok(refused) => refused,
        Err(e) => {
            tracing::warn!(
                file = fname,
                error = %e,
                "bootstrap refusal ledger lookup failed; importing the file again"
            );
            return None;
        }
    };
    if refused.is_empty() {
        return Some(0);
    }
    match tracker.refusals_stand(&refused).await {
        Ok(true) => Some(refused.len()),
        Ok(false) => None,
        Err(e) => {
            tracing::warn!(
                file = fname,
                error = %e,
                "could not check the resources left out of a bootstrap file; \
                 importing the file again"
            );
            None
        }
    }
}

/// Count the resources a skipped bootstrap file still has left out.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
fn count_standing_refusals(stats: &mut ImportStats, fname: &str, standing: usize) {
    if standing == 0 {
        return;
    }
    tracing::warn!(
        file = fname,
        refused = standing,
        "bootstrap file is unchanged and REST resources still hold the canonical or id \
         of resources it carries; skipping it"
    );
    stats.conflicts = stats
        .conflicts
        .saturating_add(u32::try_from(standing).unwrap_or(u32::MAX));
}

/// Cheaply stat a regular file for its `(size, mtime as unix nanoseconds)`
/// without reading its contents. Returns `None` for anything that is not a
/// regular file (e.g. an RxNorm RRF directory) or when the metadata/mtime is
/// unavailable, in which case callers fall back to the full content-hash
/// comparison.
///
/// Nanosecond precision (not seconds) is used so that a same-size content
/// rewrite is reliably detected on filesystems with sub-second mtime
/// granularity (ext4, tmpfs, APFS, NTFS) — a seconds-resolution mtime could
/// collide for two writes in the same wall-clock second.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
fn cheap_file_stat(path: &std::path::Path) -> Option<(i64, i64)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos() as i64;
    Some((meta.len() as i64, mtime))
}

/// Compute a `(SHA-256 hex, size in bytes)` signature for a bootstrap entry.
///
/// For a regular file, this is the SHA-256 of its contents. For a directory
/// (e.g. an RxNorm RRF folder), hashing every byte on every startup would
/// dominate boot time, so the signature is derived from the sorted
/// `(name, size)` of its immediate children instead — a new release dropped in
/// (which changes file sizes) still re-triggers import, while an unchanged
/// folder is cheaply recognized.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
fn compute_signature(path: &std::path::Path) -> std::io::Result<(String, i64)> {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    let size: u64 = if path.is_dir() {
        let mut entries: Vec<(String, u64)> = std::fs::read_dir(path)?
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let len = e.metadata().ok()?.len();
                Some((name, len))
            })
            .collect();
        entries.sort();
        let mut total: u64 = 0;
        for (name, len) in &entries {
            hasher.update(name.as_bytes());
            hasher.update(b":");
            hasher.update(len.to_le_bytes());
            hasher.update(b"\n");
            total += len;
        }
        total
    } else {
        let mut file = std::fs::File::open(path)?;
        std::io::copy(&mut file, &mut hasher)?
    };
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok((hex, size as i64))
}

// ── Import ────────────────────────────────────────────────────────────────────

/// Returns the process exit code:
/// - `0` — success, all resources imported
/// - `1` — fatal error (propagated as `Err` by `?`)
/// - `2` — success with non-fatal errors (some records skipped)
///
/// `args.path` may be a file (imports one format, optionally overridden by
/// `--format`) or a directory (iterates entries, auto-detecting each file's
/// format; `--format` is rejected in this mode).
#[cfg(any(feature = "sqlite", feature = "postgres"))]
async fn run_import(args: ImportArgs) -> anyhow::Result<i32> {
    if !args.path.exists() {
        anyhow::bail!("Path does not exist: '{}'", args.path.display());
    }

    let is_dir = args.path.is_dir();

    // RxNorm's importer takes a directory containing RXNCONSO.RRF and
    // friends, so treat such a directory as a single-format import. Every
    // other directory means "iterate and auto-detect per file."
    let rxnorm_dir =
        is_dir && (args.format == Some(ImportFormat::Rxnorm) || contains_rxnorm_rrf(&args.path));

    if is_dir && !rxnorm_dir && args.format.is_some() {
        anyhow::bail!(
            "--format is not compatible with a directory path; each file's \
             format is auto-detected. Point --format at a single file, or \
             remove --format to iterate the directory."
        );
    }

    if args.dry_run {
        eprintln!("[hts-import] dry-run mode — parsing only, no changes will be written");
    }
    if args.verbose {
        eprintln!("[hts-import] verbose mode enabled — debug output active");
    }

    info!(
        path = %args.path.display(),
        is_dir,
        database_url = %redact_database_url(&args.database_url, &args.storage_backend),
        storage_backend = %args.storage_backend,
        dry_run = args.dry_run,
        verbose = args.verbose,
        "Starting bulk import"
    );

    let started = std::time::Instant::now();
    let ctx = TenantContext::system();

    let (stats, label) = if args.storage_backend == "postgres" {
        #[cfg(feature = "postgres")]
        {
            let backend = PostgresTerminologyBackend::new(&args.database_url).await?;
            // No request waits on a CLI import: no statement timeout.
            let _maintenance = backend.begin_maintenance();
            let mut result = run_import_for_path(&backend, &ctx, &args, rxnorm_dir).await?;

            // Pre-build concept closures now so server startup only needs to
            // observe them present (idempotent migration sees no work). Without
            // this the first ?fhir_vs=isa request would block on a SNOMED
            // closure build, blowing past the 60 s health-check timeout.
            if !args.dry_run {
                info!("Building concept closures (this may take ~30–60 s for SNOMED CT)…");
                let closures = backend
                    .rebuild_closures()
                    .await
                    .map_err(|e| anyhow::anyhow!("failed to build concept closures: {e}"))?;
                report_closures(&closures, &mut result.0);
            }

            result
        }
        #[cfg(not(feature = "postgres"))]
        anyhow::bail!(
            "postgres storage backend requested but the 'postgres' feature is not enabled. \
             Rebuild with `--features postgres`."
        );
    } else {
        #[cfg(feature = "sqlite")]
        {
            // Dry-run uses an in-memory database so the pool opens without
            // requiring the target DB file or its parent directory.
            let database_url = if args.dry_run {
                ":memory:".to_string()
            } else {
                args.database_url.clone()
            };
            let backend = SqliteTerminologyBackend::new(&database_url)?;
            let mut result = run_import_for_path(&backend, &ctx, &args, rxnorm_dir).await?;

            // Finalize the database now — build concept closures AND the
            // concepts FTS index — so the on-disk DB ships fully serve-ready.
            // Server startup then finds everything already built (tracked in
            // concepts_fts_built + closure rows present) and its
            // finalize_after_bootstrap is a near-instant no-op, instead of
            // re-tokenising the whole corpus inside the health-check window
            // (issue #295). Previously only closures were pre-built here, which
            // left the full FTS rebuild to block server startup on every boot.
            // Runs on a blocking thread (heavy synchronous SQLite work).
            if !args.dry_run {
                info!(
                    "Building concept closures + FTS index (this may take 1–2 minutes for SNOMED CT)…"
                );
                let finalized =
                    tokio::task::spawn_blocking(move || backend.finalize_after_bootstrap())
                        .await
                        .map_err(|e| anyhow::anyhow!("task join error: {e}"))?;
                let closures = finalized
                    .map_err(|e| anyhow::anyhow!("failed to finalize terminology database: {e}"))?;
                report_closures(&closures, &mut result.0);
            }

            result
        }
        #[cfg(not(feature = "sqlite"))]
        anyhow::bail!(
            "sqlite storage backend requested but the 'sqlite' feature is not enabled. \
             Rebuild with `--features sqlite`."
        );
    };

    let result = ImportResult::new(stats, label.clone(), started.elapsed());
    print_import_summary(&result, args.dry_run, &label);

    if !result.stats.errors.is_empty() {
        return Ok(2);
    }
    Ok(0)
}

/// Returns `true` if `path` is a directory containing an `RXNCONSO.RRF`
/// file (case-insensitive) — the hallmark of an extracted RxNorm RRF
/// distribution. Used to keep the RxNorm importer reachable when the user
/// points `hts import` at a flat RRF directory.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
fn contains_rxnorm_rrf(path: &std::path::Path) -> bool {
    let Ok(entries) = std::fs::read_dir(path) else {
        return false;
    };
    entries.filter_map(|e| e.ok()).any(|e| {
        e.file_name()
            .to_str()
            .map(|n| n.eq_ignore_ascii_case("RXNCONSO.RRF"))
            .unwrap_or(false)
    })
}

/// Dispatch either a single-file or directory import against an open backend.
/// Returns `(aggregated-stats, label-for-summary)`.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
async fn run_import_for_path(
    backend: &dyn BundleImportBackend,
    ctx: &TenantContext,
    args: &ImportArgs,
    rxnorm_dir: bool,
) -> Result<(ImportStats, String), helios_hts::error::HtsError> {
    use helios_hts::error::HtsError;

    let languages = LanguageFilter::parse(&args.languages);

    if args.path.is_dir() && !rxnorm_dir {
        if args.base.is_some() {
            return Err(HtsError::InvalidRequest(
                "--base applies to a single snomed-rf2 archive, not to a directory".into(),
            ));
        }
        let editions = ArchiveEditions::parse(args.edition.as_deref().unwrap_or_default())
            .map_err(|e| {
                HtsError::InvalidRequest(format!("--edition for a directory of archives: {e}"))
            })?;
        let missing = editions.missing_from(&args.path);
        if !missing.is_empty() {
            return Err(HtsError::InvalidRequest(format!(
                "--edition names files that '{}' does not hold: {}",
                args.path.display(),
                missing.join(", ")
            )));
        }
        return import_directory(backend, ctx, args, &languages, &editions).await;
    }

    let format = match args.format {
        Some(f) => f,
        None => detect_format(&args.path).ok_or_else(|| {
            HtsError::InvalidRequest(format!(
                "Cannot auto-detect format from '{}'. \
                 Use --format to specify one of: hl7-npm, snomed-rf2, loinc, \
                 icd10-cm, icd9-cm, rxnorm, ucum, nci-thesaurus, mesh, dicom, \
                 hl7-v2-tables, nucc, ndc, fhir-bundle. Note: .zip files may \
                 require --format if auto-detection is ambiguous.",
                args.path.display()
            ))
        })?,
    };

    if args.edition.is_some() && format != ImportFormat::SnomedRf2 {
        return Err(HtsError::InvalidRequest(format!(
            "--edition applies only to snomed-rf2 imports, not {format}"
        )));
    }
    if args.base.is_some() && format != ImportFormat::SnomedRf2 {
        return Err(HtsError::InvalidRequest(format!(
            "--base applies only to snomed-rf2 imports, not {format}"
        )));
    }

    let stats = dispatch_import(
        format,
        backend,
        ctx,
        &args.path,
        args.batch_size,
        args.dry_run,
        &languages,
        args.edition.as_deref(),
        args.base.as_deref(),
    )
    .await?;
    Ok((stats, format.to_string()))
}

/// Iterate a directory, auto-detect each file's format, dispatch import for
/// each, and aggregate stats. Files whose format can't be auto-detected and
/// hidden files (dotfiles) are skipped with a warning.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
async fn import_directory(
    backend: &dyn BundleImportBackend,
    ctx: &TenantContext,
    args: &ImportArgs,
    languages: &LanguageFilter,
    editions: &ArchiveEditions,
) -> Result<(ImportStats, String), helios_hts::error::HtsError> {
    let (stats, imported_count, skipped_count) = import_directory_files(
        backend,
        ctx,
        &args.path,
        args.batch_size,
        args.dry_run,
        languages,
        editions,
        None,
    )
    .await?;
    let label = format!("directory ({imported_count} imported, {skipped_count} skipped)");
    Ok((stats, label))
}

/// Shared directory-iteration loop used by both `hts import <dir>` and the
/// `HTS_BOOTSTRAP_DIR` sync path. Returns (aggregated stats, imported file
/// count, skipped file count).
///
/// When `tracker` is `Some`, each file's SHA-256 content signature is compared
/// against the `bootstrap_imports` ledger: files whose signature is unchanged
/// are skipped (counted as skipped), and successfully imported files have their
/// signature recorded. When `tracker` is `None` (CLI `hts import <dir>`), every
/// recognized file is imported unconditionally.
///
/// A file that left resources out because REST resources hold their canonical
/// or id is recorded together with those resources. While it is unchanged it
/// is skipped as long as every one of them is still held, with the resources
/// counted in `conflicts`, and imported again once one of them is free.
///
/// `editions` names the SNOMED CT edition of the archives it lists; the others
/// are detected.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
#[allow(clippy::too_many_arguments)]
async fn import_directory_files(
    backend: &dyn BundleImportBackend,
    ctx: &TenantContext,
    dir: &std::path::Path,
    batch_size: usize,
    dry_run: bool,
    languages: &LanguageFilter,
    editions: &ArchiveEditions,
    tracker: Option<&BootstrapTracker<'_>>,
) -> Result<(ImportStats, usize, usize), helios_hts::error::HtsError> {
    use helios_hts::error::HtsError;

    let mut entries: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| {
            HtsError::InvalidRequest(format!("Cannot read directory '{}': {e}", dir.display()))
        })?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let hidden = p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'));
            !hidden
        })
        .collect();
    entries.sort();

    let mut stats = ImportStats::default();
    let mut imported_count = 0usize;
    let mut skipped_count = 0usize;
    let total = entries.len();

    for (idx, entry) in entries.iter().enumerate() {
        let fname = entry
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("<non-utf8>");
        let is_dir = entry.is_dir();
        let suffix = if is_dir { "/" } else { "" };

        // Resolve the import format for this entry, skipping entries we don't
        // recognize (non-rxnorm directories, undetectable file formats).
        let format = if is_dir {
            if contains_rxnorm_rrf(entry) {
                ImportFormat::Rxnorm
            } else {
                eprintln!(
                    "[skip] {}/{total} {fname}/: nested directory ignored",
                    idx + 1
                );
                skipped_count += 1;
                continue;
            }
        } else {
            match detect_format(entry) {
                Some(f) => f,
                None => {
                    eprintln!(
                        "[skip] {}/{total} {fname}: format not auto-detected",
                        idx + 1
                    );
                    skipped_count += 1;
                    continue;
                }
            }
        };

        let edition = editions.get(fname);
        if edition.is_some() && format != ImportFormat::SnomedRf2 {
            tracing::warn!(
                file = fname,
                %format,
                "a SNOMED CT edition is given for a file that is not a SNOMED CT archive; ignoring it"
            );
        }

        // Bootstrap-sync gating: skip files already imported with identical
        // content; otherwise remember the signature to record after a
        // successful import. A hashing or ledger-lookup error is non-fatal —
        // we log it and fall through to import the file unconditionally.
        //
        // Skip decision, cheapest-first:
        //   1. stat the file (no read) — if size + mtime + applied import
        //      options all match the ledger, the file is unchanged → skip without
        //      ever reading it. This is what keeps restarts fast for multi-GB
        //      SNOMED/LOINC archives.
        //   2. only when the cheap stat disagrees (or the ledger predates the
        //      mtime column) fall back to a full content hash, so a file whose
        //      mtime was merely touched is still recognized as unchanged.
        let mut pending_signature: Option<(String, i64, Option<i64>, AppliedOptions)> = None;
        if let Some(tracker) = tracker {
            // The options applied to this file, stored separately from the
            // content hash so the cheap fast-path can detect a changed option
            // without re-hashing.
            let lang_sensitive = matches!(format, ImportFormat::SnomedRf2 | ImportFormat::Loinc);
            let applied = AppliedOptions {
                languages: if lang_sensitive && !languages.allows_all() {
                    languages.canonical_spec()
                } else {
                    String::new()
                },
                snomed_edition: match edition {
                    _ if format != ImportFormat::SnomedRf2 => String::new(),
                    Some(edition) => edition.to_owned(),
                    None => detected_edition_marker(),
                },
            };
            // Directories (RxNorm RRF) return None and fall through to the
            // metadata-based compute_signature, which is already cheap for them.
            let stat = cheap_file_stat(entry);

            match tracker.imported_record(fname).await {
                Ok(Some(mut rec)) => {
                    // An archive whose edition was detected by other rules is
                    // checked once against what this build detects.
                    let recheck = edition.is_none()
                        && rec.applied.snomed_edition != applied.snomed_edition
                        && !is_sctid(&rec.applied.snomed_edition);
                    let confirmed =
                        recheck && stored_as_detected(backend, ctx, entry, languages).await;
                    if confirmed {
                        rec.applied.snomed_edition = applied.snomed_edition.clone();
                    }
                    let fast_match = matches!((stat, rec.mtime_unix), (Some((sz, mt)), Some(rmt))
                        if sz == rec.size_bytes && mt == rmt)
                        && rec.applied == applied;
                    if fast_match {
                        if let Some(standing) = standing_refusals(tracker, fname).await {
                            count_standing_refusals(&mut stats, fname, standing);
                            if confirmed
                                && !dry_run
                                && let Err(e) = tracker
                                    .record(
                                        fname,
                                        &rec.content_hash,
                                        rec.size_bytes,
                                        rec.mtime_unix,
                                        &applied,
                                    )
                                    .await
                            {
                                tracing::warn!(
                                    file = fname,
                                    error = %e,
                                    "failed to record the checked SNOMED CT edition; the next \
                                     startup checks it again"
                                );
                            }
                            eprintln!(
                                "[skip] {}/{total} {fname}{suffix}: unchanged since last bootstrap (size+mtime)",
                                idx + 1
                            );
                            skipped_count += 1;
                            continue;
                        }
                        // A resource left out last time is free again: the
                        // unchanged file is imported under its recorded
                        // signature.
                        pending_signature =
                            Some((rec.content_hash, rec.size_bytes, rec.mtime_unix, applied));
                    } else {
                        // Stat disagreed (or legacy row without mtime): hash to
                        // see whether the contents actually changed.
                        match compute_signature(entry) {
                            Ok((hash, size)) => {
                                let mtime = stat.map(|(_, m)| m);
                                if hash == rec.content_hash
                                    && rec.applied == applied
                                    && let Some(standing) = standing_refusals(tracker, fname).await
                                {
                                    count_standing_refusals(&mut stats, fname, standing);
                                    // Content identical — only the mtime was
                                    // touched. Refresh the ledger so the next
                                    // boot fast-paths, then skip.
                                    if !dry_run
                                        && let Err(e) = tracker
                                            .record(fname, &hash, size, mtime, &applied)
                                            .await
                                    {
                                        tracing::warn!(
                                            file = fname,
                                            error = %e,
                                            "failed to refresh bootstrap ledger mtime"
                                        );
                                    }
                                    eprintln!(
                                        "[skip] {}/{total} {fname}{suffix}: unchanged since last bootstrap (content hash)",
                                        idx + 1
                                    );
                                    skipped_count += 1;
                                    continue;
                                }
                                pending_signature = Some((hash, size, mtime, applied));
                            }
                            Err(e) => tracing::warn!(
                                file = fname,
                                error = %e,
                                "could not hash bootstrap file; importing unconditionally"
                            ),
                        }
                    }
                }
                Ok(None) => match compute_signature(entry) {
                    Ok((hash, size)) => {
                        let mtime = stat.map(|(_, m)| m);
                        pending_signature = Some((hash, size, mtime, applied));
                    }
                    Err(e) => tracing::warn!(
                        file = fname,
                        error = %e,
                        "could not hash bootstrap file; importing unconditionally"
                    ),
                },
                Err(e) => tracing::warn!(
                    file = fname,
                    error = %e,
                    "bootstrap ledger lookup failed; importing unconditionally"
                ),
            }
        }

        eprintln!(
            "[import] file {}/{total} ({format}): {fname}{suffix}",
            idx + 1
        );
        match dispatch_import(
            format, backend, ctx, entry, batch_size, dry_run, languages, edition, None,
        )
        .await
        {
            Ok(file_stats) => {
                let conflicts = file_stats.conflicts;
                let refused = file_stats.refused.clone();
                stats.merge(file_stats);
                imported_count += 1;
                if conflicts > 0 {
                    tracing::error!(
                        file = fname,
                        conflicts,
                        "import left resources out because another owner holds their \
                         canonical or id; a bootstrap file is imported again at the first \
                         startup after one of them is free"
                    );
                }
                // The file is recorded together with the resources it left
                // out. Without that list it stays unrecorded, so the next
                // startup imports it again.
                if let (Some(tracker), Some((hash, size, mtime, applied))) =
                    (tracker, pending_signature.as_ref())
                    && !dry_run
                    && (conflicts == 0 || !refused.is_empty())
                {
                    if let Err(e) = tracker.set_refusals(fname, &refused).await {
                        tracing::warn!(
                            file = fname,
                            error = %e,
                            "failed to record the resources left out of a bootstrap file; \
                             file will be re-imported next startup"
                        );
                    } else if let Err(e) = tracker.record(fname, hash, *size, *mtime, applied).await
                    {
                        tracing::warn!(
                            file = fname,
                            error = %e,
                            "failed to record bootstrap import; file will be re-imported next startup"
                        );
                    }
                }
            }
            Err(e) => {
                // In directory-iteration mode we deliberately keep going so
                // one broken file doesn't prevent the rest of the bundle
                // from loading. The failure is still reported via
                // ImportStats.errors, which drives exit code 2.
                let msg = format!("[{format}] '{fname}{suffix}' failed: {e}");
                eprintln!("[error] {msg}");
                stats.errors.push(msg);
                skipped_count += 1;
            }
        }
    }

    Ok((stats, imported_count, skipped_count))
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
#[allow(clippy::too_many_arguments)]
async fn dispatch_import(
    format: ImportFormat,
    backend: &dyn BundleImportBackend,
    ctx: &TenantContext,
    path: &std::path::Path,
    batch_size: usize,
    dry_run: bool,
    languages: &LanguageFilter,
    snomed_edition: Option<&str>,
    snomed_base: Option<&std::path::Path>,
) -> Result<ImportStats, helios_hts::error::HtsError> {
    use helios_hts::import::{
        dicom::import_dicom,
        hl7_v2_tables::import_hl7_v2_tables,
        icd9_cm::import_icd9_cm,
        icd10_cm::import_icd10_cm,
        loinc_csv::import_loinc_csv,
        mesh::import_mesh,
        nci_thesaurus::import_nci_thesaurus,
        ndc::import_ndc,
        nucc::import_nucc,
        rxnorm_rrf::import_rxnorm_rrf,
        snomed_rf2::{SnomedImportOptions, import_snomed_rf2_with_options},
        tgz::import_tgz,
        ucum::import_ucum,
    };

    match format {
        ImportFormat::Hl7Npm => import_tgz(backend, ctx, path, batch_size, dry_run).await,
        ImportFormat::SnomedRf2 => {
            let options = SnomedImportOptions {
                edition: snomed_edition.map(str::to_owned),
                base: snomed_base.map(std::path::Path::to_path_buf),
            };
            import_snomed_rf2_with_options(
                backend, ctx, path, batch_size, dry_run, languages, &options,
            )
            .await
        }
        ImportFormat::Loinc => {
            import_loinc_csv(backend, ctx, path, batch_size, dry_run, languages).await
        }
        ImportFormat::Icd10Cm => import_icd10_cm(backend, ctx, path, batch_size, dry_run).await,
        ImportFormat::Icd9Cm => import_icd9_cm(backend, ctx, path, batch_size, dry_run).await,
        ImportFormat::Rxnorm => import_rxnorm_rrf(backend, ctx, path, batch_size, dry_run).await,
        ImportFormat::Ucum => import_ucum(backend, ctx, path, batch_size, dry_run).await,
        ImportFormat::NciThesaurus => {
            import_nci_thesaurus(backend, ctx, path, batch_size, dry_run).await
        }
        ImportFormat::Mesh => import_mesh(backend, ctx, path, batch_size, dry_run).await,
        ImportFormat::Dicom => import_dicom(backend, ctx, path, batch_size, dry_run).await,
        ImportFormat::Hl7V2Tables => {
            import_hl7_v2_tables(backend, ctx, path, batch_size, dry_run).await
        }
        ImportFormat::Nucc => import_nucc(backend, ctx, path, batch_size, dry_run).await,
        ImportFormat::Ndc => import_ndc(backend, ctx, path, batch_size, dry_run).await,
        ImportFormat::FhirBundle => import_fhir_bundle_file(backend, ctx, path, dry_run).await,
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
async fn import_fhir_bundle_file(
    backend: &dyn BundleImportBackend,
    ctx: &TenantContext,
    path: &std::path::Path,
    dry_run: bool,
) -> Result<helios_hts::import::ImportStats, helios_hts::error::HtsError> {
    use helios_hts::error::HtsError;

    let data = tokio::fs::read(path)
        .await
        .map_err(|e| HtsError::InvalidRequest(format!("Cannot read '{}': {e}", path.display())))?;

    if dry_run {
        let parsed = helios_hts::import::bundle_parser::parse_bundle(&data)?;
        let concepts: usize = parsed.code_systems.iter().map(|cs| cs.concepts.len()).sum();
        let stats = helios_hts::import::ImportStats {
            code_systems: parsed.code_systems.len() as u32,
            value_sets: parsed.value_sets.len() as u32,
            concept_maps: parsed.concept_maps.len() as u32,
            concepts: concepts as u32,
            ..Default::default()
        };
        return Ok(stats);
    }

    backend.import_bundle(ctx, &data).await
}

#[cfg(not(any(feature = "sqlite", feature = "postgres")))]
async fn run_import(_args: ImportArgs) -> anyhow::Result<i32> {
    anyhow::bail!(
        "No storage backend feature is enabled. \
         Rebuild with `--features sqlite` or `--features postgres`."
    )
}

// ── Shared helpers ────────────────────────────────────────────────────────────

#[cfg(any(feature = "sqlite", feature = "postgres"))]
fn print_import_summary(result: &helios_hts::import::ImportResult, dry_run: bool, format: &str) {
    let dry_label = if dry_run { " (dry-run)" } else { "" };
    println!(
        "Import complete{dry_label} [{format}] in {:.1}s: \
         {} CodeSystems, {} ValueSets, {} ConceptMaps, {} concepts",
        result.duration.as_secs_f64(),
        result.stats.code_systems,
        result.stats.value_sets,
        result.stats.concept_maps,
        result.stats.concepts,
    );
    if !result.stats.errors.is_empty() {
        eprintln!(
            "Non-fatal errors ({}); first few shown below:",
            result.stats.errors.len()
        );
        for e in result.stats.errors.iter().take(10) {
            eprintln!("  - {e}");
        }
    }
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;

    #[test]
    fn only_a_closure_refused_by_this_import_is_an_error() {
        let mut stats = ImportStats::default();
        let mut closures = ClosureRebuild {
            rebuilt: 1,
            still_refused: vec!["http://x/before|1".into()],
            ..Default::default()
        };
        report_closures(&closures, &mut stats);
        assert!(stats.errors.is_empty(), "{:?}", stats.errors);

        closures.refused.push("http://x/now|1".into());
        report_closures(&closures, &mut stats);
        assert_eq!(stats.errors.len(), 1);
        assert!(
            stats.errors[0].contains("http://x/now|1"),
            "{:?}",
            stats.errors
        );
        assert!(!stats.errors[0].contains("before"), "{:?}", stats.errors);
    }

    /// Write a minimal FHIR Bundle wrapping a single CodeSystem to `dir/name`.
    fn write_bundle(dir: &std::path::Path, name: &str, cs_url: &str, version: &str) {
        let bundle = serde_json::json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [{
                "resource": {
                    "resourceType": "CodeSystem",
                    "url": cs_url,
                    "version": version,
                    "status": "active",
                    "content": "complete",
                    "concept": [{ "code": "A", "display": "Alpha" }]
                }
            }]
        });
        let path = dir.join(name);
        std::fs::write(&path, serde_json::to_vec(&bundle).unwrap()).unwrap();

        // Stamp a deterministic mtime keyed on (name, version) so the bootstrap
        // size+mtime fast-path reliably sees a content change as a change,
        // independent of the host filesystem's mtime granularity (some
        // platforms, e.g. the CI/WSL temp dirs, resolve mtime to whole
        // seconds, which would otherwise collide for two same-size rewrites in
        // the same wall-clock second). A real terminology release replaces the
        // file and so always lands a fresh mtime — this mirrors that.
        let key: u64 = name.bytes().chain(version.bytes()).map(u64::from).sum();
        let mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + key);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }

    #[test]
    fn compute_signature_is_deterministic_and_content_sensitive() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.json");

        std::fs::write(&file, b"hello").unwrap();
        let (h1, s1) = compute_signature(&file).unwrap();
        let (h2, s2) = compute_signature(&file).unwrap();
        assert_eq!(h1, h2, "same content hashes identically");
        assert_eq!(s1, 5);
        assert_eq!(s2, 5);

        std::fs::write(&file, b"hello world").unwrap();
        let (h3, s3) = compute_signature(&file).unwrap();
        assert_ne!(h1, h3, "changed content yields a different hash");
        assert_eq!(s3, 11);
    }

    /// The bootstrap sync must import a file the first time, skip it while
    /// unchanged, re-import it when its content changes (e.g. a version bump),
    /// and pick up newly added files — without re-importing the unchanged ones.
    #[tokio::test]
    async fn bootstrap_sync_imports_new_and_changed_files_only() {
        let db = tempfile::NamedTempFile::new().unwrap();
        let backend = SqliteTerminologyBackend::new(db.path().to_str().unwrap()).unwrap();
        let ctx = TenantContext::system();
        let tracker = BootstrapTracker::Sqlite(&backend);
        let boot = tempfile::tempdir().unwrap();
        write_bundle(boot.path(), "cs.json", "http://example.org/cs", "1.0.0");

        // First run: imports the file.
        let (stats, imported, skipped) = import_directory_files(
            &backend,
            &ctx,
            boot.path(),
            500,
            false,
            &LanguageFilter::default(),
            &ArchiveEditions::default(),
            Some(&tracker),
        )
        .await
        .unwrap();
        assert_eq!((imported, skipped), (1, 0));
        assert_eq!(stats.code_systems, 1);

        // Second run, file unchanged: skipped, nothing imported.
        let (stats, imported, skipped) = import_directory_files(
            &backend,
            &ctx,
            boot.path(),
            500,
            false,
            &LanguageFilter::default(),
            &ArchiveEditions::default(),
            Some(&tracker),
        )
        .await
        .unwrap();
        assert_eq!((imported, skipped), (0, 1));
        assert_eq!(stats.code_systems, 0);

        // Bump the version: content changes, so the file is re-imported.
        write_bundle(boot.path(), "cs.json", "http://example.org/cs", "2.0.0");
        let (_stats, imported, skipped) = import_directory_files(
            &backend,
            &ctx,
            boot.path(),
            500,
            false,
            &LanguageFilter::default(),
            &ArchiveEditions::default(),
            Some(&tracker),
        )
        .await
        .unwrap();
        assert_eq!((imported, skipped), (1, 0));

        // Add a brand-new file: only it is imported; cs.json stays skipped.
        write_bundle(boot.path(), "cs2.json", "http://example.org/cs2", "1.0.0");
        let (_stats, imported, skipped) = import_directory_files(
            &backend,
            &ctx,
            boot.path(),
            500,
            false,
            &LanguageFilter::default(),
            &ArchiveEditions::default(),
            Some(&tracker),
        )
        .await
        .unwrap();
        assert_eq!((imported, skipped), (1, 1));
    }

    /// A file whose resource was refused because a REST row owns its canonical
    /// is recorded with that refusal: the next sync skips it while the REST row
    /// stands, and once the row is gone the import lands.
    #[tokio::test]
    async fn bootstrap_sync_retries_a_file_whose_resource_was_refused() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

        let db = tempfile::NamedTempFile::new().unwrap();
        let path = db.path().to_str().unwrap();
        let store = helios_persistence::backends::sqlite::SqliteBackend::open(db.path()).unwrap();
        store.init_schema().unwrap();
        let backend = SqliteTerminologyBackend::new(path).unwrap();
        let state = helios_hts::state::AppState::new(backend.clone()).with_resource_store(store);
        let router = helios_hts::server::create_app(&HtsConfig::default(), state);
        let ctx = TenantContext::system();
        let tracker = BootstrapTracker::Sqlite(&backend);

        let rest = serde_json::json!({
            "resourceType": "CodeSystem",
            "id": "cs-rest",
            "url": "http://example.org/cs",
            "version": "1.0.0",
            "status": "active",
            "content": "complete",
            "concept": [{ "code": "R", "display": "Rest" }]
        });
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/CodeSystem/cs-rest")
                    .header("content-type", "application/fhir+json")
                    .body(Body::from(rest.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());

        let boot = tempfile::tempdir().unwrap();
        write_bundle(boot.path(), "cs.json", "http://example.org/cs", "1.0.0");

        for expected in [(1, 0), (0, 1)] {
            let (stats, imported, skipped) = import_directory_files(
                &backend,
                &ctx,
                boot.path(),
                500,
                false,
                &LanguageFilter::default(),
                &ArchiveEditions::default(),
                Some(&tracker),
            )
            .await
            .unwrap();
            assert_eq!(
                (imported, skipped),
                expected,
                "a file with a standing refusal is imported once"
            );
            assert_eq!(
                (stats.conflicts, stats.code_systems),
                (1, 0),
                "{:?}",
                stats.errors
            );
        }

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/CodeSystem/cs-rest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());

        let (stats, imported, skipped) = import_directory_files(
            &backend,
            &ctx,
            boot.path(),
            500,
            false,
            &LanguageFilter::default(),
            &ArchiveEditions::default(),
            Some(&tracker),
        )
        .await
        .unwrap();
        assert_eq!((imported, skipped), (1, 0));
        assert_eq!(
            (stats.conflicts, stats.code_systems),
            (0, 1),
            "{:?}",
            stats.errors
        );

        let (_stats, imported, skipped) = import_directory_files(
            &backend,
            &ctx,
            boot.path(),
            500,
            false,
            &LanguageFilter::default(),
            &ArchiveEditions::default(),
            Some(&tracker),
        )
        .await
        .unwrap();
        assert_eq!(
            (imported, skipped),
            (0, 1),
            "recorded once it imported cleanly"
        );
    }

    /// A file with one refused resource does not import its other resources
    /// again while the refusal stands, and the refusal is in the ledger for
    /// the startup report. Once the REST row is gone the whole file is
    /// imported once more and the refusal is cleared.
    #[tokio::test]
    async fn bootstrap_sync_skips_a_file_while_its_refusal_stands() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

        let db = tempfile::NamedTempFile::new().unwrap();
        let path = db.path().to_str().unwrap();
        let store = helios_persistence::backends::sqlite::SqliteBackend::open(db.path()).unwrap();
        store.init_schema().unwrap();
        let backend = SqliteTerminologyBackend::new(path).unwrap();
        let state = helios_hts::state::AppState::new(backend.clone()).with_resource_store(store);
        let router = helios_hts::server::create_app(&HtsConfig::default(), state);
        let ctx = TenantContext::system();
        let tracker = BootstrapTracker::Sqlite(&backend);

        let rest = serde_json::json!({
            "resourceType": "CodeSystem",
            "id": "cs-rest",
            "url": "http://example.org/held",
            "version": "1.0.0",
            "status": "active",
            "content": "complete",
            "concept": [{ "code": "R", "display": "Rest" }]
        });
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/CodeSystem/cs-rest")
                    .header("content-type", "application/fhir+json")
                    .body(Body::from(rest.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());

        let code_system = |id: &str, url: &str| {
            serde_json::json!({
                "resource": {
                    "resourceType": "CodeSystem",
                    "id": id,
                    "url": url,
                    "version": "1.0.0",
                    "status": "active",
                    "content": "complete",
                    "concept": [{ "code": "A", "display": "Alpha" }]
                }
            })
        };
        let bundle = serde_json::json!({
            "resourceType": "Bundle",
            "type": "collection",
            "entry": [
                code_system("held", "http://example.org/held"),
                code_system("free", "http://example.org/free"),
            ]
        });
        let boot = tempfile::tempdir().unwrap();
        std::fs::write(
            boot.path().join("two.json"),
            serde_json::to_vec(&bundle).unwrap(),
        )
        .unwrap();
        let languages = LanguageFilter::default();
        let editions = ArchiveEditions::default();
        let sync = || {
            import_directory_files(
                &backend,
                &ctx,
                boot.path(),
                500,
                false,
                &languages,
                &editions,
                Some(&tracker),
            )
        };

        let (stats, imported, skipped) = sync().await.unwrap();
        assert_eq!((imported, skipped), (1, 0));
        assert_eq!(
            (stats.conflicts, stats.code_systems),
            (1, 1),
            "{:?}",
            stats.errors
        );
        assert_eq!(
            tracker.refusal_totals().await.unwrap(),
            vec![("two.json".to_string(), 1)]
        );
        let refused = tracker.refusals("two.json").await.unwrap();
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].resource_type, "CodeSystem");
        assert_eq!(refused[0].url, "http://example.org/held");
        assert_eq!(refused[0].version.as_deref(), Some("1.0.0"));

        for _ in 0..2 {
            let (stats, imported, skipped) = sync().await.unwrap();
            assert_eq!(
                (imported, skipped),
                (0, 1),
                "the file is not imported again while the REST row stands"
            );
            assert_eq!(
                (stats.conflicts, stats.code_systems),
                (1, 0),
                "the standing refusal is still counted"
            );
        }

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/CodeSystem/cs-rest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());

        let (stats, imported, skipped) = sync().await.unwrap();
        assert_eq!(
            (imported, skipped),
            (1, 0),
            "the file is imported again once the refused resource is free"
        );
        assert_eq!(
            (stats.conflicts, stats.code_systems),
            (0, 2),
            "{:?}",
            stats.errors
        );
        assert!(tracker.refusal_totals().await.unwrap().is_empty());

        let (stats, imported, skipped) = sync().await.unwrap();
        assert_eq!((imported, skipped), (0, 1));
        assert_eq!(stats.conflicts, 0);
    }

    /// Native importers write through the same ownership check, so a REST row
    /// that holds a native terminology's canonical is recorded as a refusal the
    /// same way as for a bundle.
    #[tokio::test]
    async fn bootstrap_sync_retries_a_native_file_whose_code_system_was_refused() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

        let db = tempfile::NamedTempFile::new().unwrap();
        let path = db.path().to_str().unwrap();
        let store = helios_persistence::backends::sqlite::SqliteBackend::open(db.path()).unwrap();
        store.init_schema().unwrap();
        let backend = SqliteTerminologyBackend::new(path).unwrap();
        let state = helios_hts::state::AppState::new(backend.clone()).with_resource_store(store);
        let router = helios_hts::server::create_app(&HtsConfig::default(), state);
        let ctx = TenantContext::system();
        let tracker = BootstrapTracker::Sqlite(&backend);

        let rest = serde_json::json!({
            "resourceType": "CodeSystem",
            "id": "nucc-rest",
            "url": "http://nucc.org/provider-taxonomy",
            "version": "current",
            "status": "active",
            "content": "complete",
            "concept": [{ "code": "R", "display": "Rest" }]
        });
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/CodeSystem/nucc-rest")
                    .header("content-type", "application/fhir+json")
                    .body(Body::from(rest.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());

        let boot = tempfile::tempdir().unwrap();
        std::fs::write(
            boot.path().join("nucc_taxonomy_1.csv"),
            "Code,Grouping,Classification,Specialization,Definition,Effective Date,\
             Deactivation Date,Last Modified Date,Notes,Display Name\n\
             101Y00000X,Behavioral Health,Counselor,,A counselor.,20020101,,,, Counselor\n",
        )
        .unwrap();
        let languages = LanguageFilter::default();
        let editions = ArchiveEditions::default();
        let sync = || {
            import_directory_files(
                &backend,
                &ctx,
                boot.path(),
                500,
                false,
                &languages,
                &editions,
                Some(&tracker),
            )
        };

        for expected in [(1, 0), (0, 1)] {
            let (stats, imported, skipped) = sync().await.unwrap();
            assert_eq!(
                (imported, skipped),
                expected,
                "a file with a standing refusal is imported once"
            );
            assert_eq!(
                (stats.conflicts, stats.code_systems),
                (1, 0),
                "{:?}",
                stats.errors
            );
        }

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/CodeSystem/nucc-rest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(response.status().is_success(), "{}", response.status());

        let (stats, imported, skipped) = sync().await.unwrap();
        assert_eq!((imported, skipped), (1, 0));
        assert_eq!(
            (stats.conflicts, stats.code_systems),
            (0, 1),
            "{:?}",
            stats.errors
        );
        let (_stats, imported, skipped) = sync().await.unwrap();
        assert_eq!(
            (imported, skipped),
            (0, 1),
            "recorded once it imported cleanly"
        );
    }

    /// A package that carries a copy of a canonical another package owns is
    /// refused for that resource by the authority check. Importing the same
    /// file again cannot change that, so the file is still recorded.
    #[tokio::test]
    async fn bootstrap_sync_records_a_file_refused_by_the_authority_check() {
        fn write_package(dir: &std::path::Path, name: &str, canonical: &str, code: &str) {
            let file = std::fs::File::create(dir.join(name)).unwrap();
            let gz = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            let mut tar = tar::Builder::new(gz);
            let entries = [
                (
                    "package/package.json",
                    serde_json::json!({"name": name, "version": "1.0.0", "canonical": canonical}),
                ),
                (
                    "package/CodeSystem-owned.json",
                    serde_json::json!({
                        "resourceType": "CodeSystem",
                        "id": "owned",
                        "url": "http://owner.example/fhir/CodeSystem/owned",
                        "version": "1.0.0",
                        "status": "active",
                        "content": "complete",
                        "concept": [{ "code": code, "display": code }]
                    }),
                ),
            ];
            for (path, json) in entries {
                let bytes = serde_json::to_vec(&json).unwrap();
                let mut header = tar::Header::new_gnu();
                header.set_size(bytes.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                tar.append_data(&mut header, path, bytes.as_slice())
                    .unwrap();
            }
            tar.into_inner().unwrap().finish().unwrap();
        }

        let db = tempfile::NamedTempFile::new().unwrap();
        let backend = SqliteTerminologyBackend::new(db.path().to_str().unwrap()).unwrap();
        let ctx = TenantContext::system();
        let tracker = BootstrapTracker::Sqlite(&backend);

        // Files are imported in name order: the owner first, then the copy.
        let boot = tempfile::tempdir().unwrap();
        write_package(
            boot.path(),
            "a-owner.tgz",
            "http://owner.example/fhir",
            "ORIGINAL",
        );
        write_package(
            boot.path(),
            "b-copy.tgz",
            "http://other.example/fhir",
            "COPY",
        );
        let languages = LanguageFilter::default();
        let editions = ArchiveEditions::default();
        let sync = || {
            import_directory_files(
                &backend,
                &ctx,
                boot.path(),
                500,
                false,
                &languages,
                &editions,
                Some(&tracker),
            )
        };

        let (stats, imported, skipped) = sync().await.unwrap();
        assert_eq!((imported, skipped), (2, 0));
        assert_eq!(stats.errors.len(), 1, "{:?}", stats.errors);
        assert!(
            stats.errors[0].contains("authoritative source"),
            "{:?}",
            stats.errors
        );
        assert_eq!(stats.conflicts, 0);

        let (_stats, imported, skipped) = sync().await.unwrap();
        assert_eq!((imported, skipped), (0, 2), "both files are recorded");
    }

    const SNOMED_CORE: &str = "900000000000207008";

    /// A one-concept SNOMED CT archive of the International Edition.
    fn write_snomed_archive(path: &std::path::Path) {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (kind, row) in [
            (
                "Concept",
                format!("123456001\t20250101\t1\t{SNOMED_CORE}\tx"),
            ),
            (
                "Description",
                format!("1\t20250101\t1\t{SNOMED_CORE}\t123456001\ten\t900000000000013009\tFoo\tx"),
            ),
            ("Relationship", String::new()),
        ] {
            zip.start_file(
                format!("sct2_{kind}_Snapshot_INT_20250101.txt"),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(format!("header\n{row}\n").as_bytes())
                .unwrap();
        }
        zip.finish().unwrap();
    }

    /// An unchanged archive whose edition an earlier HTS detected is checked
    /// once: it is imported again only when the version detected now is not
    /// stored (#4071).
    #[tokio::test]
    async fn bootstrap_sync_checks_an_edition_detected_by_an_earlier_hts() {
        let db = tempfile::NamedTempFile::new().unwrap();
        let backend = SqliteTerminologyBackend::new(db.path().to_str().unwrap()).unwrap();
        let ctx = TenantContext::system();
        let tracker = BootstrapTracker::Sqlite(&backend);
        let boot = tempfile::tempdir().unwrap();
        write_snomed_archive(&boot.path().join("edition.zip"));
        let core = format!("http://snomed.info/sct/{SNOMED_CORE}/version/20250101");
        let wrong = "http://snomed.info/sct/11000274103/version/20250101";

        for (step, sql, expected) in [
            ("first import", "", (1, 0)),
            ("same rules", "", (0, 1)),
            (
                "earlier rules, same edition",
                "UPDATE bootstrap_imports SET snomed_edition = '' WHERE path = 'edition.zip'",
                (0, 1),
            ),
            (
                "earlier rules, other edition",
                "UPDATE bootstrap_imports SET snomed_edition = 'detected:0' \
                  WHERE path = 'edition.zip'; \
                 UPDATE code_systems \
                    SET version = 'http://snomed.info/sct/11000274103/version/20250101' \
                  WHERE url = 'http://snomed.info/sct';",
                (1, 0),
            ),
            ("checked", "", (0, 1)),
        ] {
            backend.pool().get().unwrap().execute_batch(sql).unwrap();
            let (stats, imported, skipped) = import_directory_files(
                &backend,
                &ctx,
                boot.path(),
                500,
                false,
                &LanguageFilter::default(),
                &ArchiveEditions::default(),
                Some(&tracker),
            )
            .await
            .unwrap();
            assert!(stats.errors.is_empty(), "{step}: {:?}", stats.errors);
            assert_eq!((imported, skipped), expected, "{step}");
            let recorded = tracker.imported_record("edition.zip").await.unwrap();
            assert_eq!(
                recorded.unwrap().applied.snomed_edition,
                detected_edition_marker(),
                "{step}"
            );
        }

        for version in [core.as_str(), wrong] {
            assert!(
                backend
                    .code_system_version_has_concepts(&ctx, "http://snomed.info/sct", version)
                    .await
                    .unwrap(),
                "{version}"
            );
        }
    }

    /// Giving, changing or removing the SNOMED CT edition of an unchanged
    /// archive imports it again; otherwise the ledger skips it.
    #[tokio::test]
    async fn bootstrap_sync_imports_an_archive_again_when_its_edition_changes() {
        const CORE: &str = SNOMED_CORE;

        let db = tempfile::NamedTempFile::new().unwrap();
        let backend = SqliteTerminologyBackend::new(db.path().to_str().unwrap()).unwrap();
        let ctx = TenantContext::system();
        let tracker = BootstrapTracker::Sqlite(&backend);
        let boot = tempfile::tempdir().unwrap();
        write_bundle(boot.path(), "cs.json", "http://example.org/cs", "1.0.0");
        write_snomed_archive(&boot.path().join("edition.zip"));

        let stored = || {
            let conn = backend.pool().get().unwrap();
            let mut statement = conn
                .prepare(
                    "SELECT version FROM code_systems \
                     WHERE url = 'http://snomed.info/sct' ORDER BY version",
                )
                .unwrap();
            statement
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let version = |module: &str| format!("http://snomed.info/sct/{module}/version/20250101");
        const DE: &str = "11000274103";
        const ES: &str = "449081005";

        for (given, expected, versions) in [
            ("", (2, 0), vec![version(CORE)]),
            ("", (0, 2), vec![version(CORE)]),
            // The bundle beside the archive stays skipped.
            (
                "edition.zip=11000274103",
                (1, 1),
                vec![version(DE), version(CORE)],
            ),
            (
                "edition.zip=11000274103",
                (0, 2),
                vec![version(DE), version(CORE)],
            ),
            (
                "edition.zip=449081005",
                (1, 1),
                vec![version(DE), version(ES), version(CORE)],
            ),
            ("", (1, 1), vec![version(DE), version(ES), version(CORE)]),
        ] {
            let (stats, imported, skipped) = import_directory_files(
                &backend,
                &ctx,
                boot.path(),
                500,
                false,
                &LanguageFilter::default(),
                &ArchiveEditions::parse(given).unwrap(),
                Some(&tracker),
            )
            .await
            .unwrap();
            assert!(stats.errors.is_empty(), "{:?}", stats.errors);
            assert_eq!((imported, skipped), expected, "'{given}'");
            assert_eq!(stored(), versions, "'{given}'");
        }
    }

    /// Without a tracker (the `hts import <dir>` CLI path) every recognized file
    /// is imported unconditionally on each invocation.
    #[tokio::test]
    async fn import_without_tracker_always_imports() {
        let db = tempfile::NamedTempFile::new().unwrap();
        let backend = SqliteTerminologyBackend::new(db.path().to_str().unwrap()).unwrap();
        let ctx = TenantContext::system();
        let boot = tempfile::tempdir().unwrap();
        write_bundle(boot.path(), "cs.json", "http://example.org/cs", "1.0.0");

        for _ in 0..2 {
            let (_stats, imported, skipped) = import_directory_files(
                &backend,
                &ctx,
                boot.path(),
                500,
                false,
                &LanguageFilter::default(),
                &ArchiveEditions::default(),
                None,
            )
            .await
            .unwrap();
            assert_eq!((imported, skipped), (1, 0));
        }
    }
}
