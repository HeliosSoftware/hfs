//! Owner-only creation of SQLite database files and their directories (#3526),
//! and the startup warning for existing database files that other accounts
//! can access (#3746).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Creates the database file at `path` owner-only (`0600`) on Unix when it
/// does not exist yet, so that SQLite opens a file that already has that mode
/// and gives the same mode to its `-wal` and `-shm` files.
///
/// An existing file keeps its mode. Nothing is created for an empty path,
/// for `:memory:`, or for a `file:` URI. On other platforms this does
/// nothing.
pub fn create_private_db_file(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let name = path.to_string_lossy();
        if name.is_empty() || name == ":memory:" || name.starts_with("file:") {
            return Ok(());
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// A database file that group or others can read or write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WideDbFile {
    /// The database file, or its `-wal` or `-shm` file.
    pub path: PathBuf,
    /// The permission bits of the file.
    pub mode: u32,
}

impl std::fmt::Display for WideDbFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({:04o})", self.path.display(), self.mode)
    }
}

/// Returns the database file at `path` and its `-wal` and `-shm` files that
/// exist and are readable or writable by group or others on Unix.
///
/// Nothing is returned for an empty path, for `:memory:`, or for a `file:`
/// URI. On other platforms the result is always empty. No mode is changed.
pub fn wide_db_files(path: &Path) -> Vec<WideDbFile> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let name = path.to_string_lossy();
        if name.is_empty() || name == ":memory:" || name.starts_with("file:") {
            return Vec::new();
        }
        ["", "-wal", "-shm"]
            .into_iter()
            .filter_map(|suffix| {
                let mut file = path.as_os_str().to_owned();
                file.push(suffix);
                let file = PathBuf::from(file);
                let metadata = std::fs::metadata(&file).ok()?;
                if !metadata.is_file() {
                    return None;
                }
                let mode = metadata.permissions().mode() & 0o777;
                (mode & 0o077 != 0).then_some(WideDbFile { path: file, mode })
            })
            .collect()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Vec::new()
    }
}

/// Database paths already warned about in this process.
static WARNED_DB_PATHS: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// Returns `true` the first time it is called for `path` in this process.
fn first_warning_for(path: &Path) -> bool {
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    WARNED_DB_PATHS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key)
}

/// Logs one warning when the database file at `path`, or its `-wal` or
/// `-shm` file, is readable or writable by group or others (#3746).
///
/// The mode is left as it is: another account may read the file on purpose.
/// A path is warned about once per process, however many times it is opened.
pub fn warn_wide_db_files(path: &Path) {
    let wide = wide_db_files(path);
    if wide.is_empty() || !first_warning_for(path) {
        return;
    }
    let files = wide
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    tracing::warn!(
        "SQLite database files are readable or writable by group or others: {files}. \
         Run `chmod 600` on them, or keep the mode if another account reads them on \
         purpose; the server does not change it"
    );
}

/// Creates `dir` and any missing parents owner-only (`0700`) on Unix.
/// Elsewhere it behaves as `create_dir_all`. An existing directory is left
/// untouched.
pub fn create_private_dir_all(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode_of(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_new_database_file_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.db");
        create_private_db_file(&path).unwrap();
        assert_eq!(mode_of(&path), 0o600);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    }

    #[test]
    fn an_existing_database_file_keeps_its_mode_and_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing.db");
        std::fs::write(&path, b"content").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        create_private_db_file(&path).unwrap();
        assert_eq!(mode_of(&path), 0o644);
        assert_eq!(std::fs::read(&path).unwrap(), b"content");
    }

    fn companion(path: &Path, suffix: &str) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    }

    fn write_with_mode(path: &Path, mode: u32) {
        std::fs::write(path, b"content").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn an_existing_wide_database_is_reported_and_keeps_its_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.db");
        let wal = companion(&path, "-wal");
        let shm = companion(&path, "-shm");
        write_with_mode(&path, 0o644);
        write_with_mode(&wal, 0o660);
        write_with_mode(&shm, 0o600);

        create_private_db_file(&path).unwrap();
        assert_eq!(
            wide_db_files(&path),
            vec![
                WideDbFile {
                    path: path.clone(),
                    mode: 0o644
                },
                WideDbFile {
                    path: wal.clone(),
                    mode: 0o660
                },
            ]
        );
        warn_wide_db_files(&path);

        assert_eq!(mode_of(&path), 0o644);
        assert_eq!(mode_of(&wal), 0o660);
        assert_eq!(mode_of(&shm), 0o600);
    }

    #[test]
    fn a_wide_companion_of_an_owner_only_database_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("companion.db");
        let shm = companion(&path, "-shm");
        write_with_mode(&path, 0o600);
        write_with_mode(&shm, 0o604);

        assert_eq!(
            wide_db_files(&path),
            vec![WideDbFile {
                path: shm,
                mode: 0o604
            }]
        );
    }

    #[test]
    fn an_owner_only_or_new_database_is_not_reported() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("private.db");
        write_with_mode(&existing, 0o600);
        write_with_mode(&companion(&existing, "-wal"), 0o600);
        create_private_db_file(&existing).unwrap();
        assert!(wide_db_files(&existing).is_empty());

        let created = dir.path().join("created.db");
        create_private_db_file(&created).unwrap();
        assert!(wide_db_files(&created).is_empty());

        assert!(wide_db_files(&dir.path().join("missing.db")).is_empty());
    }

    #[test]
    fn memory_empty_and_uri_paths_are_not_reported() {
        for name in ["", ":memory:", "file:private_fs_probe?mode=memory"] {
            assert!(wide_db_files(Path::new(name)).is_empty(), "{name}");
        }
    }

    #[test]
    fn a_wide_file_is_displayed_with_its_octal_mode() {
        let file = WideDbFile {
            path: PathBuf::from("/data/hfs.db"),
            mode: 0o644,
        };
        assert_eq!(file.to_string(), "/data/hfs.db (0644)");
    }

    #[test]
    fn a_path_is_warned_about_once_per_process() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("once.db");
        write_with_mode(&path, 0o644);
        let other = dir.path().join("other.db");
        write_with_mode(&other, 0o644);

        assert!(first_warning_for(&path));
        assert!(!first_warning_for(&path));
        assert!(!first_warning_for(&dir.path().join(".").join("once.db")));
        assert!(first_warning_for(&other));
    }

    #[tracing_test::traced_test]
    #[test]
    fn a_wide_database_is_warned_about_once_and_an_owner_only_one_never() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("warn_private.db");
        write_with_mode(&private, 0o600);
        warn_wide_db_files(&private);
        assert!(!logs_contain("chmod 600"));

        let wide = dir.path().join("warn_wide.db");
        write_with_mode(&wide, 0o644);
        warn_wide_db_files(&wide);
        warn_wide_db_files(&wide);
        assert!(logs_contain("warn_wide.db (0644)"));
        logs_assert(|lines: &[&str]| match lines.len() {
            1 => Ok(()),
            n => Err(format!("expected one warning, got {n}")),
        });
        assert_eq!(mode_of(&wide), 0o644);
    }

    #[test]
    fn memory_empty_and_uri_paths_create_nothing() {
        let uri = "file:private_fs_probe?mode=memory&cache=shared";
        create_private_db_file(Path::new("")).unwrap();
        for name in [":memory:", uri] {
            create_private_db_file(Path::new(name)).unwrap();
            assert!(!Path::new(name).exists(), "{name} must not be created");
        }
    }

    #[test]
    fn a_new_directory_tree_is_owner_only_and_an_existing_one_is_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("existing");
        std::fs::create_dir(&existing).unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755)).unwrap();

        let nested = existing.join("a").join("b");
        create_private_dir_all(&nested).unwrap();
        assert_eq!(mode_of(&existing), 0o755);
        assert_eq!(mode_of(&existing.join("a")), 0o700);
        assert_eq!(mode_of(&nested), 0o700);

        create_private_dir_all(&existing).unwrap();
        assert_eq!(mode_of(&existing), 0o755);
    }
}
