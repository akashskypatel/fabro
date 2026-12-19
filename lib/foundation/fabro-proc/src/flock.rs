use std::fs::File;
use std::io;

#[cfg(unix)]
use std::os::unix::io::AsRawFd;

/// Whether a fs2 lock error means the lock is simply held by someone else.
#[cfg(windows)]
pub(crate) fn windows_lock_contended(err: &io::Error) -> bool {
    err.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

/// Try to acquire an exclusive (write) lock on `file` without blocking.
///
/// Returns `Ok(true)` if the lock was acquired, `Ok(false)` if another
/// process/fd already holds the lock, and `Err` for unexpected errors.
pub fn try_flock_exclusive(file: &File) -> io::Result<bool> {
    #[cfg(unix)]
    {
        // SAFETY: flock() on a valid fd is safe; LOCK_NB makes it non-blocking.
        let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if ret == 0 {
            Ok(true)
        } else {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EWOULDBLOCK) => Ok(false),
                _ => Err(err),
            }
        }
    }
    #[cfg(windows)]
    {
        match fs2::FileExt::try_lock_exclusive(file) {
            Ok(()) => Ok(true),
            Err(err) if windows_lock_contended(&err) => Ok(false),
            Err(err) => Err(err),
        }
    }
}

/// Try to acquire a shared (read) lock on `file` without blocking.
///
/// Returns `Ok(true)` if the lock was acquired, `Ok(false)` if another
/// process/fd already holds an incompatible lock, and `Err` for unexpected
/// errors.
pub fn try_flock_shared(file: &File) -> io::Result<bool> {
    #[cfg(unix)]
    {
        // SAFETY: flock() on a valid fd is safe; LOCK_NB makes it non-blocking.
        let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) };
        if ret == 0 {
            Ok(true)
        } else {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EWOULDBLOCK) => Ok(false),
                _ => Err(err),
            }
        }
    }
    #[cfg(windows)]
    {
        match fs2::FileExt::try_lock_shared(file) {
            Ok(()) => Ok(true),
            Err(err) if windows_lock_contended(&err) => Ok(false),
            Err(err) => Err(err),
        }
    }
}

/// Release any lock held on `file`.
pub fn flock_unlock(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        // SAFETY: flock() with LOCK_UN on a valid fd is safe.
        let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        if ret == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    #[cfg(windows)]
    {
        fs2::FileExt::unlock(file)
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "tests exercise sync flock semantics on real temp files; uses std::fs::File directly"
)]
mod tests {
    use std::fs::File;

    use super::*;

    #[test]
    fn acquire_exclusive_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let file = File::create(&path).unwrap();

        let acquired = try_flock_exclusive(&file).unwrap();
        assert!(acquired);
    }

    #[test]
    fn unlock_then_reacquire() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let file = File::create(&path).unwrap();

        assert!(try_flock_exclusive(&file).unwrap());
        flock_unlock(&file).unwrap();
        assert!(try_flock_exclusive(&file).unwrap());
    }

    #[test]
    fn second_fd_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let file1 = File::create(&path).unwrap();
        let file2 = File::open(&path).unwrap();

        assert!(try_flock_exclusive(&file1).unwrap());
        assert!(!try_flock_exclusive(&file2).unwrap());
    }

    /// Regression guard for the behaviour production relies on: an exclusive fs2
    /// lock — on Windows a whole-file `LockFileEx` — makes a second handle's read
    /// of the locked bytes fail with `ERROR_LOCK_VIOLATION` (os error 33).
    ///
    /// This is why the lock holder records its pid in a sidecar beside the lock
    /// rather than inside the locked file: a stopper cannot read metadata out of
    /// the locked bytes. Unix `flock` is advisory and never blocks `read()`, so
    /// this guard is Windows-only. It is derived from the fs2 lock production
    /// actually uses, not a hand-rolled `LockFileEx` call.
    #[cfg(windows)]
    #[test]
    #[expect(
        clippy::disallowed_types,
        reason = "Reads the locked bytes with sync std::io::Read to observe the lock violation"
    )]
    fn exclusive_lock_blocks_reads_of_locked_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        std::fs::write(&path, b"HELLO WORLD").unwrap();
        let file = File::open(&path).unwrap();

        assert!(try_flock_exclusive(&file).unwrap());

        // A second handle: reading the locked bytes must fail with the
        // lock-contention error, not succeed and not some unrelated error.
        let mut second = File::open(&path).unwrap();
        use std::io::Read as _;
        let mut buf = [0u8; 1];
        let err = second
            .read(&mut buf)
            .expect_err("read inside the locked range must fail");
        assert_eq!(
            err.raw_os_error(),
            fs2::lock_contended_error().raw_os_error(),
            "the read failure must be the lock-contention error (ERROR_LOCK_VIOLATION, 33)"
        );
    }
}
