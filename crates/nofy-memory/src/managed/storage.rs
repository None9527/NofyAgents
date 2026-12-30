//! Platform-neutral private storage and advisory lease helpers for managed memory.

use super::{ManagedMemoryError, Result};
use nofy_fs::storage::{self as physical, StorageError};
use std::{
    fs::File,
    path::{Path, PathBuf},
};

pub(crate) fn directory(path: &Path) -> Result<PathBuf> {
    physical::directory(path).map_err(storage_error)
}

pub(crate) fn read(path: &Path, max: u64) -> Result<Vec<u8>> {
    physical::read(path, max).map_err(storage_error)
}

pub(crate) fn lock(root: &Path) -> Result<physical::OwnedFileLock> {
    physical::catalog_lock(root).map_err(|error| match error {
        StorageError::InvalidFile => {
            ManagedMemoryError::Unavailable("invalid memory control lock".into())
        }
        error => storage_error(error),
    })
}

pub(crate) fn shared_file(path: &Path) -> Result<File> {
    lease(path, false)
}

pub(crate) fn maintenance_file(path: &Path) -> Result<File> {
    lease(path, true)
}

fn lease(path: &Path, exclusive: bool) -> Result<File> {
    physical::lease(path, exclusive).map_err(|error| match error {
        StorageError::InvalidFile => {
            ManagedMemoryError::Invalid("invalid memory lease file".into())
        }
        error => storage_error(error),
    })
}

pub(crate) fn atomic(path: &Path, bytes: &[u8], mode: u32, replace: bool) -> Result<()> {
    physical::atomic(path, bytes, mode, replace).map_err(storage_error)
}

fn storage_error(error: StorageError) -> ManagedMemoryError {
    match error {
        StorageError::Io(error) => unavailable(error),
        StorageError::RelativeDirectory => {
            ManagedMemoryError::Invalid("memory storage path must be absolute".into())
        }
        StorageError::NotDirectory => ManagedMemoryError::Unavailable(
            "memory storage directory is not a real directory".into(),
        ),
        StorageError::InvalidFile => {
            ManagedMemoryError::Unavailable("invalid memory metadata file type or size".into())
        }
        StorageError::ReadLimit => {
            ManagedMemoryError::Unavailable("memory metadata file exceeds limit".into())
        }
        StorageError::MissingParent => {
            ManagedMemoryError::Invalid("memory metadata file has no parent".into())
        }
        StorageError::ImmutableConflict => {
            ManagedMemoryError::Unavailable("immutable memory metadata content changed".into())
        }
        StorageError::CommitUncertain(_) => ManagedMemoryError::CommitUncertain(
            "memory write may have committed; read the exact state before retrying".into(),
        ),
        StorageError::Contended => ManagedMemoryError::Unavailable(
            "memory storage is in use or undergoing maintenance".into(),
        ),
    }
}

pub(crate) fn unavailable(error: impl std::fmt::Display) -> ManagedMemoryError {
    ManagedMemoryError::Unavailable(format!("memory storage: {error}"))
}

pub(crate) fn hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}
