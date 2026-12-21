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
/// An existing file keeps its mode. A symbolic link whose target does not
/// exist yet is followed and the target is created (#3747). A `file:` URI
/// that SQLite would create a file for (no `mode`, or `mode=rwc`) has the
/// file it names created (#3747). Nothing is created for an empty path, for
/// `:memory:`, or for a URI that is in memory, read-only (`mode=ro`,
/// `mode=rw`, `immutable`) or served by a VFS other than the Unix ones. On
/// other platforms this does nothing.
pub fn create_private_db_file(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        match db_file_target(path) {
            Some(target) if target.may_create => create_owner_only(&target.path, MAX_LINK_HOPS),
            _ => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// How many symbolic links are followed from a database path to the file to
/// create.
#[cfg(unix)]
const MAX_LINK_HOPS: u8 = 40;

/// Creates `path` with mode `0600` when it does not exist. When `path` is a
/// symbolic link to a file that does not exist, the file it points to is
/// created instead, through at most `hops` links.
#[cfg(unix)]
fn create_owner_only(path: &Path, hops: u8) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            match dangling_link_target(path) {
                Some(target) if hops > 0 => create_owner_only(&target, hops - 1),
                _ => Ok(()),
            }
        }
        Err(error) => Err(error),
    }
}

/// Returns where the symbolic link at `path` points when that file does not
/// exist. A relative target is resolved against the directory of the link.
#[cfg(unix)]
fn dangling_link_target(path: &Path) -> Option<PathBuf> {
    match std::fs::metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => return None,
    }
    let target = std::fs::read_link(path).ok()?;
    Some(match path.parent() {
        Some(parent) => parent.join(target),
        None => target,
    })
}

/// The file on disk that a SQLite database name refers to.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
struct DbFileTarget {
    path: PathBuf,
    /// Whether SQLite creates the file when it is missing.
    may_create: bool,
}

/// Maps a database name, a plain path or a `file:` URI, to the file it names,
/// with the rules SQLite applies to URI filenames. Returns `None` when the
/// name is empty, is in memory, or is a URI that SQLite rejects or that a VFS
/// other than the Unix ones serves.
#[cfg(unix)]
fn db_file_target(name: &Path) -> Option<DbFileTarget> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let bytes = name.as_os_str().as_bytes();
    if bytes.is_empty() || bytes == b":memory:" {
        return None;
    }
    let Some(uri) = bytes.strip_prefix(b"file:") else {
        return Some(DbFileTarget {
            path: name.to_path_buf(),
            may_create: true,
        });
    };

    let uri = uri.split(|byte| *byte == b'#').next().unwrap_or_default();
    let (mut path, query) = match uri.iter().position(|byte| *byte == b'?') {
        Some(at) => (&uri[..at], &uri[at + 1..]),
        None => (uri, &uri[uri.len()..]),
    };
    if let Some(rest) = path.strip_prefix(b"//") {
        let end = rest
            .iter()
            .position(|byte| *byte == b'/')
            .unwrap_or(rest.len());
        let authority = &rest[..end];
        if !authority.is_empty() && authority != b"localhost" {
            return None;
        }
        path = &rest[end..];
    }
    let path = percent_decode(path);
    if path.is_empty() || path == b":memory:" || path.contains(&0) {
        return None;
    }

    let mut may_create = true;
    for parameter in query.split(|byte| *byte == b'&') {
        let (key, value) = match parameter.iter().position(|byte| *byte == b'=') {
            Some(at) => (&parameter[..at], &parameter[at + 1..]),
            None => (parameter, &parameter[parameter.len()..]),
        };
        let value = percent_decode(value);
        match percent_decode(key).as_slice() {
            b"mode" => match value.as_slice() {
                b"rwc" => may_create = true,
                b"ro" | b"rw" => may_create = false,
                _ => return None,
            },
            b"vfs" if !value.starts_with(b"unix") => return None,
            b"immutable" => may_create = false,
            _ => {}
        }
    }
    Some(DbFileTarget {
        path: PathBuf::from(std::ffi::OsString::from_vec(path)),
        may_create,
    })
}

/// Decodes `%HH` escapes. A `%` that two hexadecimal digits do not follow is
/// kept as it is.
#[cfg(unix)]
fn percent_decode(bytes: &[u8]) -> Vec<u8> {
    fn hex(byte: &u8) -> Option<u8> {
        (*byte as char).to_digit(16).map(|digit| digit as u8)
    }

    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escape = if bytes[at] == b'%' {
            let high = bytes.get(at + 1).and_then(hex);
            high.zip(bytes.get(at + 2).and_then(hex))
        } else {
            None
        };
        match escape {
            Some((high, low)) => {
                decoded.push(high * 16 + low);
                at += 3;
            }
            None => {
                decoded.push(bytes[at]);
                at += 1;
            }
        }
    }
    decoded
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

#[cfg(unix)]
fn companion_base(path: &Path) -> PathBuf {
    let names_a_symlink = std::fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false);
    if names_a_symlink {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    }
}

/// Returns the database file at `path` and its `-wal` and `-shm` files that
/// exist and are readable or writable by group or others on Unix.
///
/// A `file:` URI is checked at the file it names. Nothing is returned for an
/// empty path, for `:memory:`, or for a URI that names no file on disk. On
/// other platforms the result is always empty. No mode is changed.
pub fn wide_db_files(path: &Path) -> Vec<WideDbFile> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let Some(target) = db_file_target(path) else {
            return Vec::new();
        };
        let base = companion_base(&target.path);
        ["", "-wal", "-shm"]
            .into_iter()
            .filter_map(|suffix| {
                let mut file = base.as_os_str().to_owned();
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
    #[cfg(unix)]
    let file = db_file_target(path).map_or_else(|| path.to_path_buf(), |target| target.path);
    #[cfg(not(unix))]
    let file = path.to_path_buf();
    if wide.is_empty() || !first_warning_for(&file) {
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
    fn a_wide_companion_of_a_database_named_by_a_link_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("links")).unwrap();
        std::fs::create_dir(dir.path().join("data")).unwrap();
        let link = dir.path().join("links").join("hfs.db");
        let target = dir.path().join("data").join("real.db");
        std::os::unix::fs::symlink("../data/real.db", &link).unwrap();
        write_with_mode(&target, 0o600);
        write_with_mode(&companion(&target, "-shm"), 0o604);

        let resolved = std::fs::canonicalize(&link).unwrap();
        assert_eq!(
            wide_db_files(&link),
            vec![WideDbFile {
                path: companion(&resolved, "-shm"),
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

    /// Opens `name` with SQLite in WAL mode and writes to it, so that the
    /// `-wal` and `-shm` files exist while the connection is held.
    fn open_in_wal_mode(name: &str) -> rusqlite::Connection {
        let connection = rusqlite::Connection::open(name).unwrap();
        connection
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE probe (id INTEGER);")
            .unwrap();
        connection
    }

    fn assert_sqlite_files_are_owner_only(database: &Path) {
        for suffix in ["", "-wal", "-shm"] {
            let file = companion(database, suffix);
            assert_eq!(mode_of(&file), 0o600, "{}", file.display());
        }
    }

    #[test]
    fn a_dangling_link_gets_an_owner_only_database_and_wal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("links")).unwrap();
        std::fs::create_dir(dir.path().join("data")).unwrap();
        let link = dir.path().join("links").join("hfs.db");
        let target = dir.path().join("data").join("real.db");
        std::os::unix::fs::symlink("../data/real.db", &link).unwrap();

        create_private_db_file(&link).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(mode_of(&target), 0o600);

        let _connection = open_in_wal_mode(link.to_str().unwrap());
        assert_sqlite_files_are_owner_only(&target);
    }

    #[test]
    fn a_chain_of_dangling_links_is_followed_to_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.db");
        let second = dir.path().join("second.db");
        let target = dir.path().join("real.db");
        std::os::unix::fs::symlink("second.db", &first).unwrap();
        std::os::unix::fs::symlink(&target, &second).unwrap();

        create_private_db_file(&first).unwrap();
        assert_eq!(mode_of(&target), 0o600);
    }

    #[test]
    fn a_link_to_an_existing_database_keeps_the_mode_of_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("real.db");
        write_with_mode(&target, 0o644);
        let link = dir.path().join("link.db");
        std::os::unix::fs::symlink("real.db", &link).unwrap();

        create_private_db_file(&link).unwrap();
        assert_eq!(mode_of(&target), 0o644);
        assert_eq!(std::fs::read(&target).unwrap(), b"content");
    }

    #[test]
    fn a_link_that_points_at_itself_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("loop.db");
        std::os::unix::fs::symlink("loop.db", &link).unwrap();

        create_private_db_file(&link).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    }

    #[test]
    fn a_file_uri_gets_an_owner_only_database_and_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("uri.db");
        let uri = format!("file:{}", path.display());

        create_private_db_file(Path::new(&uri)).unwrap();
        assert_eq!(mode_of(&path), 0o600);

        let _connection = open_in_wal_mode(&uri);
        assert_sqlite_files_are_owner_only(&path);
    }

    #[test]
    fn a_file_uri_is_resolved_as_sqlite_resolves_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().display().to_string();
        for (uri, file) in [
            (format!("file://{root}/slashes.db"), "slashes.db"),
            (format!("file://localhost{root}/host.db"), "host.db"),
            (
                format!("file:{root}/rwc.db?mode=rwc&cache=private"),
                "rwc.db",
            ),
            (format!("file:{root}/a%20b.db#fragment"), "a b.db"),
            (format!("file:{root}/unix.db?vfs=unix-none"), "unix.db"),
        ] {
            create_private_db_file(Path::new(&uri)).unwrap();
            assert_eq!(mode_of(&dir.path().join(file)), 0o600, "{uri}");
        }
    }

    #[test]
    fn a_file_uri_that_sqlite_would_not_create_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().display().to_string();
        for uri in [
            format!("file:{root}/ro.db?mode=ro"),
            format!("file:{root}/rw.db?mode=rw"),
            format!("file:{root}/memory.db?mode=memory"),
            format!("file:{root}/immutable.db?immutable=1"),
            format!("file:{root}/memdb.db?vfs=memdb"),
            format!("file:{root}/unknown.db?mode=other"),
            format!("file://example.org{root}/host.db"),
        ] {
            create_private_db_file(Path::new(&uri)).unwrap();
        }
        for name in ["file:", "file::memory:", "file:?mode=memory"] {
            create_private_db_file(Path::new(name)).unwrap();
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn an_existing_wide_database_named_by_a_file_uri_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide_uri.db");
        let wal = companion(&path, "-wal");
        write_with_mode(&path, 0o640);
        write_with_mode(&wal, 0o600);
        let uri = format!("file:{}?mode=ro", path.display());

        create_private_db_file(Path::new(&uri)).unwrap();
        assert_eq!(
            wide_db_files(Path::new(&uri)),
            vec![WideDbFile {
                path: path.clone(),
                mode: 0o640
            }]
        );
        assert_eq!(mode_of(&path), 0o640);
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
