use super::*;
use nofy_fs::storage::{self as physical, StorageError};

pub(super) fn directory(path: &Path) -> Result<PathBuf> {
    physical::directory(path).map_err(storage_error)
}

/// A retained authority must never initialize a missing directory.
pub(super) fn retained_directory(path: &Path) -> Result<PathBuf> {
    let _guard = nofy_fs::private::verify_private_dir(path).map_err(unavailable)?;
    let canonical = std::fs::canonicalize(path).map_err(unavailable)?;
    if canonical != path {
        return Err(HostError::Unavailable(
            "retained loader directory identity changed".into(),
        ));
    }
    Ok(canonical)
}

pub(super) fn read(path: &Path, max: u64) -> Result<Vec<u8>> {
    physical::read(path, max).map_err(storage_error)
}

pub(super) struct StoreLock {
    _native: physical::OwnedFileLock,
    _commit: Option<super::admission::CommitLease>,
}

pub(super) fn lock(root: &Path) -> Result<StoreLock> {
    let commit = super::admission::resource_lease(root)?;
    let native = physical::catalog_lock(root).map_err(|error| match error {
        StorageError::InvalidFile => HostError::Unavailable("invalid loader lock".into()),
        error => storage_error(error),
    })?;
    Ok(StoreLock {
        _native: native,
        _commit: commit,
    })
}

pub(super) fn atomic(path: &Path, bytes: &[u8], mode: u32, replace: bool) -> Result<()> {
    physical::atomic(path, bytes, mode, replace).map_err(storage_error)
}

pub(super) fn storage_error(error: StorageError) -> HostError {
    match error {
        StorageError::Io(error) => unavailable(error),
        StorageError::RelativeDirectory => {
            HostError::Invalid("loader path must be absolute".into())
        }
        StorageError::NotDirectory => {
            HostError::Unavailable("loader directory is not a real directory".into())
        }
        StorageError::InvalidFile => {
            HostError::Unavailable("invalid loader file type or size".into())
        }
        StorageError::ReadLimit => HostError::Unavailable("loader file exceeds limit".into()),
        StorageError::MissingParent => HostError::Invalid("loader file has no parent".into()),
        StorageError::ImmutableConflict => {
            HostError::Unavailable("immutable loader content changed".into())
        }
        StorageError::CommitUncertain(_) => {
            HostError::Control(nofy_agent_runtime::control::ControlError::CommitUncertain(
                "loader write may have committed; read the exact digest before retrying".into(),
            ))
        }
        StorageError::Contended => {
            HostError::Unavailable("loader cache is in use or undergoing maintenance".into())
        }
    }
}

pub(super) fn unavailable(error: impl std::fmt::Display) -> HostError {
    HostError::Unavailable(format!("loader storage: {error}"))
}

pub(super) fn hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

pub(super) fn digest(value: &str) -> Result<()> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return Err(HostError::Invalid(
            "expected lowercase SHA256 digest".into(),
        ));
    }
    Ok(())
}
