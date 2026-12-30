//! Owner-private files for credentials and local endpoint records.

#[cfg(windows)]
mod win32;

#[cfg(windows)]
pub use win32::{
    create_private_dir, create_private_file, create_private_tree, is_private, is_private_child, is_private_dir,
    is_private_tree, make_private, protect_private_tree, read, write_atomic,
};

#[cfg(unix)]
pub use unix::{is_private, make_private, write_atomic};

#[cfg(unix)]
mod unix {
    #![expect(
        clippy::disallowed_methods,
        reason = "Private file creation needs synchronous filesystem operations."
    )]

    use std::fs::{self, OpenOptions, Permissions};
    use std::io;
    #[expect(clippy::disallowed_types, reason = "Synchronous private file writer.")]
    use std::io::Write as _;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::path::Path;

    use rand::Rng as _;

    /// Checks whether the file has mode 0600.
    pub fn is_private(path: &Path) -> io::Result<bool> {
        let metadata = fs::symlink_metadata(path)?;
        Ok(metadata.is_file() && metadata.permissions().mode() & 0o7777 == 0o600)
    }

    /// Restricts an existing file to mode 0600. Use `write_atomic` for new secrets.
    pub fn make_private(path: &Path) -> io::Result<()> {
        fs::set_permissions(path, Permissions::from_mode(0o600))
    }

    /// Writes and syncs a new private file, then atomically replaces the destination.
    /// The destination's parent directory must already exist.
    pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
        if path.file_name().is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a file path",
            ));
        }
        let temp_path = path.with_file_name(format!(
            ".fabro-private-{:016x}",
            rand::rng().random::<u64>()
        ));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp_path)?;
        let result = (|| {
            file.set_permissions(Permissions::from_mode(0o600))?;
            file.write_all(bytes)?;
            file.sync_all()?;
            fs::rename(&temp_path, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::disallowed_methods,
        reason = "These fixtures inspect files written by the synchronous private file API."
    )]

    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    use super::{is_private, make_private, write_atomic};

    fn broaden_permissions(path: &Path) {
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        #[cfg(windows)]
        {
            let output = std::process::Command::new("icacls")
                .arg(path)
                .args(["/grant", "*S-1-1-0:(R)"])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn private_directory_rejects_reuse_and_detects_broadened_access() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("credential directory");
        super::create_private_dir(&dir).unwrap();
        assert!(super::is_private_dir(&dir).unwrap());
        assert!(super::create_private_dir(&dir).is_err());
        broaden_permissions(&dir);
        assert!(!super::is_private_dir(&dir).unwrap());
        assert!(super::create_private_dir(&dir).is_err());
    }

    #[test]
    fn replaces_a_broad_file_with_a_private_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("private file.json");
        write_atomic(&path, b"first fixture").unwrap();
        assert!(is_private(&path).unwrap());

        broaden_permissions(&path);
        assert!(!is_private(&path).unwrap());
        #[cfg(windows)]
        assert_eq!(
            super::read(&path).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        write_atomic(&path, b"second fixture").unwrap();
        assert!(is_private(&path).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"second fixture");
        #[cfg(windows)]
        assert_eq!(super::read(&path).unwrap(), b"second fixture");

        broaden_permissions(&path);
        assert!(!is_private(&path).unwrap());
        make_private(&path).unwrap();
        assert!(is_private(&path).unwrap());
    }

    #[test]
    fn failed_replacement_does_not_overwrite_destination_or_leave_a_temp_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("directory");
        fs::create_dir(&path).unwrap();

        assert!(write_atomic(&path, b"fixture").is_err());
        assert!(path.is_dir());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }
}
