//! Platform-neutral private storage and advisory lease helpers for managed memory.

use super::{ManagedMemoryError, Result};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

pub(crate) fn directory(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        return Err(ManagedMemoryError::Invalid(
            "memory storage path must be absolute".into(),
        ));
    }
    if !path.exists() {
        nofy_fs::private::create_private_dir_all(path).map_err(unavailable)?;
    }
    let meta = std::fs::symlink_metadata(path).map_err(unavailable)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(ManagedMemoryError::Unavailable(
            "memory storage directory is not a real directory".into(),
        ));
    }
    std::fs::canonicalize(path).map_err(unavailable)
}

pub(crate) fn read(path: &Path, max: u64) -> Result<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true);
    let file = nofy_fs::path::open_no_follow(&options, path).map_err(unavailable)?;
    let meta = file.metadata().map_err(unavailable)?;
    if !meta.is_file() || meta.len() > max {
        return Err(ManagedMemoryError::Unavailable(
            "invalid memory metadata file type or size".into(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(unavailable)?;
    if bytes.len() as u64 > max {
        return Err(ManagedMemoryError::Unavailable(
            "memory metadata file exceeds limit".into(),
        ));
    }
    Ok(bytes)
}

pub(crate) struct StoreLock {
    _native: File,
    owner: u32,
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        unlock_local(&self._native, self.owner);
    }
}

/// A metadata transaction ends in its creating process. Closing an inherited
/// descriptor is not permission for a fork child to unlock the live parent.
pub(crate) fn unlock_local(file: &File, owner: u32) {
    if std::process::id() != owner {
        return;
    }
    loop {
        match fs2::FileExt::unlock(file) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            _ => break,
        }
    }
}

pub(crate) fn lock(root: &Path) -> Result<StoreLock> {
    let path = root.join("catalog.lock");
    let file = nofy_fs::private::open_private_lock_file(&path).map_err(unavailable)?;
    if !file.metadata().map_err(unavailable)?.is_file() {
        return Err(ManagedMemoryError::Unavailable(
            "invalid memory control lock".into(),
        ));
    }
    let start = std::time::Instant::now();
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => {
                return Ok(StoreLock {
                    _native: file,
                    owner: std::process::id(),
                });
            }
            Err(e)
                if nofy_fs::durable::lock_contended(&e)
                    && start.elapsed() < std::time::Duration::from_secs(2) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(5))
            }
            Err(e) => return Err(unavailable(e)),
        }
    }
}

pub(crate) fn shared_file(path: &Path) -> Result<File> {
    lease(path, false)
}

pub(crate) fn maintenance_file(path: &Path) -> Result<File> {
    lease(path, true)
}

fn lease(path: &Path, exclusive: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(exclusive);
    let file = nofy_fs::path::open_no_follow(&options, path).map_err(unavailable)?;
    if !file.metadata().map_err(unavailable)?.is_file() {
        return Err(ManagedMemoryError::Invalid(
            "invalid memory lease file".into(),
        ));
    }
    const ATTEMPTS: u32 = 10;
    const PAUSE: std::time::Duration = std::time::Duration::from_millis(20);
    for attempt in 1..=ATTEMPTS {
        let result = if exclusive {
            fs2::FileExt::try_lock_exclusive(&file)
        } else {
            fs2::FileExt::try_lock_shared(&file)
        };
        match result {
            Ok(()) => return Ok(file),
            Err(e) if nofy_fs::durable::lock_contended(&e) => {
                if attempt < ATTEMPTS {
                    std::thread::sleep(PAUSE);
                }
            }
            Err(e) => return Err(unavailable(e)),
        }
    }
    Err(ManagedMemoryError::Unavailable(
        "memory storage is in use or undergoing maintenance".into(),
    ))
}

pub(crate) fn atomic(path: &Path, bytes: &[u8], mode: u32, replace: bool) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| ManagedMemoryError::Invalid("memory metadata file has no parent".into()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(unavailable)?;
    nofy_fs::private::set_file_mode(tmp.as_file(), mode).map_err(unavailable)?;
    tmp.write_all(bytes).map_err(unavailable)?;
    tmp.as_file().sync_all().map_err(unavailable)?;
    if replace {
        nofy_fs::durable::persist_file(tmp, path).map_err(unavailable)?;
    } else {
        match nofy_fs::durable::persist_new_file(tmp, path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if read(path, bytes.len() as u64)? != bytes {
                    return Err(ManagedMemoryError::Unavailable(
                        "immutable memory metadata content changed".into(),
                    ));
                }
            }
            Err(e) => return Err(unavailable(e)),
        }
    }
    nofy_fs::durable::sync_directory(parent).map_err(|_| {
        ManagedMemoryError::CommitUncertain(
            "memory write may have committed; read the exact state before retrying".into(),
        )
    })?;
    Ok(())
}

pub(crate) fn unavailable(error: impl std::fmt::Display) -> ManagedMemoryError {
    ManagedMemoryError::Unavailable(format!("memory storage: {error}"))
}

pub(crate) fn hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}
