//! Shared physical file operations for private metadata stores. Domain
//! admission, authority identities and commit recovery remain with callers.
use crate::{durable, path, private};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Debug)]
pub enum StorageError {
    Io(io::Error),
    RelativeDirectory,
    NotDirectory,
    InvalidFile,
    ReadLimit,
    MissingParent,
    ImmutableConflict,
    CommitUncertain(io::Error),
    Contended,
}

impl From<io::Error> for StorageError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub fn directory(path: &Path) -> Result<PathBuf, StorageError> {
    if !path.is_absolute() {
        return Err(StorageError::RelativeDirectory);
    }
    if !path.exists() {
        private::create_private_dir_all(path)?;
    }
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(StorageError::NotDirectory);
    }
    Ok(std::fs::canonicalize(path)?)
}

/// Bound a caller-selected metadata read, including concurrent file growth.
/// This is not a general artifact or model-input limit.
pub fn read(path: &Path, max: u64) -> Result<Vec<u8>, StorageError> {
    let file = path::open_no_follow_nonblocking(OpenOptions::new().read(true), path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > max {
        return Err(StorageError::InvalidFile);
    }
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(StorageError::ReadLimit);
    }
    Ok(bytes)
}

/// In immutable mode, an existing file is accepted only if its exact bytes
/// match. Failure of the last directory flush is a distinct uncertain commit.
pub fn atomic(path: &Path, bytes: &[u8], mode: u32, replace: bool) -> Result<(), StorageError> {
    let parent = path.parent().ok_or(StorageError::MissingParent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    private::set_file_mode(tmp.as_file(), mode)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    if replace {
        durable::persist_file(tmp, path)?;
    } else {
        match durable::persist_new_file(tmp, path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if read(path, bytes.len() as u64)? != bytes {
                    return Err(StorageError::ImmutableConflict);
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    durable::sync_directory(parent).map_err(StorageError::CommitUncertain)
}

/// Never unlock the parent's still-live open description from a fork child.
pub fn unlock_local(file: &File, owner: u32) {
    if std::process::id() == owner {
        while let Err(e) = fs2::FileExt::unlock(file) {
            if e.kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
    }
}

pub struct OwnedFileLock {
    file: File,
    owner: u32,
}

impl OwnedFileLock {
    /// Adopt an already-acquired lock which ends with the current process.
    /// Do not use for an executor handoff/inherited lease.
    pub fn from_locked_file(file: File) -> Self {
        Self {
            file,
            owner: std::process::id(),
        }
    }
}

impl Drop for OwnedFileLock {
    fn drop(&mut self) {
        unlock_local(&self.file, self.owner);
    }
}

/// Existing catalog metadata transaction wait: at most two seconds.
pub fn catalog_lock(root: &Path) -> Result<OwnedFileLock, StorageError> {
    let file = private::open_private_lock_file(&root.join("catalog.lock"))?;
    if !file.metadata()?.is_file() {
        return Err(StorageError::InvalidFile);
    }
    let start = Instant::now();
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => {
                return Ok(OwnedFileLock::from_locked_file(file));
            }
            Err(e) if durable::lock_contended(&e) && start.elapsed() < Duration::from_secs(2) => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// Existing short cache lifecycle wait (~180ms). Do not use from an async
/// executor thread. Only the operation's original owner may unlock the file.
pub fn lease(path: &Path, exclusive: bool) -> Result<File, StorageError> {
    let file =
        path::open_no_follow_nonblocking(OpenOptions::new().read(true).write(exclusive), path)?;
    if !file.metadata()?.is_file() {
        return Err(StorageError::InvalidFile);
    }
    for attempt in 1..=10 {
        let result = if exclusive {
            fs2::FileExt::try_lock_exclusive(&file)
        } else {
            fs2::FileExt::try_lock_shared(&file)
        };
        match result {
            Ok(()) => return Ok(file),
            Err(e) if durable::lock_contended(&e) => {
                if attempt < 10 {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(StorageError::Contended)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn immutable_replay_conflict_replace_and_read_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("value");
        atomic(&file, b"same", 0o600, false).unwrap();
        atomic(&file, b"same", 0o600, false).unwrap();
        assert!(matches!(
            atomic(&file, b"else", 0o600, false),
            Err(StorageError::ImmutableConflict)
        ));
        assert_eq!(read(&file, 4).unwrap(), b"same");
        assert!(matches!(read(&file, 3), Err(StorageError::InvalidFile)));
        atomic(&file, b"updated", 0o600, true).unwrap();
        assert_eq!(read(&file, 7).unwrap(), b"updated");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn cache_lease_modes_and_catalog_release() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lease");
        atomic(&path, b"", 0o600, false).unwrap();
        let one = lease(&path, false).unwrap();
        let two = lease(&path, false).unwrap();
        assert!(matches!(lease(&path, true), Err(StorageError::Contended)));
        unlock_local(&one, std::process::id());
        unlock_local(&two, std::process::id());
        drop((one, two));
        let exclusive = lease(&path, true).unwrap();
        assert!(matches!(lease(&path, false), Err(StorageError::Contended)));
        unlock_local(&exclusive, std::process::id());
        drop(exclusive);
        lease(&path, false).unwrap();
        let guard = catalog_lock(dir.path()).unwrap();
        let other = private::open_private_lock_file(&dir.path().join("catalog.lock")).unwrap();
        assert!(durable::lock_contended(
            &fs2::FileExt::try_lock_exclusive(&other).unwrap_err()
        ));
        drop(guard);
        fs2::FileExt::try_lock_exclusive(&other).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn fifo_metadata_is_rejected_without_waiting_for_writer() {
        // A regression must fail in bounded time even if open() blocks on
        // the special file before it can inspect the descriptor's metadata.
        const CHILD_FIFO: &str = "NOFY_FS_STORAGE_TEST_FIFO";
        if let Some(path) = std::env::var_os(CHILD_FIFO) {
            let fifo = PathBuf::from(path);
            assert!(matches!(read(&fifo, 8), Err(StorageError::InvalidFile)));
            assert!(matches!(
                lease(&fifo, false),
                Err(StorageError::InvalidFile)
            ));
            // POSIX leaves a FIFO opened for both reading and writing
            // unspecified. It must be rejected even if this platform
            // refuses the open itself rather than returning a descriptor.
            assert!(lease(&fifo, true).is_err());
            assert!(matches!(
                atomic(&fifo, b"original", 0o600, false),
                Err(StorageError::InvalidFile)
            ));
            return;
        }

        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: c_path is a valid NUL-terminated path for this test.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        // Test owns this process: every exit path reaps it or first kills it.
        #[allow(clippy::disallowed_methods)]
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "storage::tests::fifo_metadata_is_rejected_without_waiting_for_writer",
            ])
            .env(CHILD_FIFO, &fifo)
            .spawn()
            .unwrap();
        let start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    assert!(status.success());
                    break;
                }
                Ok(None) => {}
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("could not check metadata regression child: {error}");
                }
            }
            if start.elapsed() >= Duration::from_secs(5) {
                let _ = child.kill();
                child.wait().unwrap();
                panic!("metadata operation blocked while opening a FIFO without a writer");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn nofollow_and_wrong_owner_do_not_read_or_release() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lease");
        atomic(&path, b"original", 0o600, false).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(read(&link, 8).is_err());
        let holder = lease(&path, true).unwrap();
        unlock_local(&holder, std::process::id().wrapping_add(1));
        assert!(matches!(lease(&path, true), Err(StorageError::Contended)));
        assert!(lease(&link, false).is_err());
    }
}
