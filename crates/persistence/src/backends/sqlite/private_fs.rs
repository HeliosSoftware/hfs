//! Owner-only creation of SQLite database files and their directories (#3526).

use std::path::Path;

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
