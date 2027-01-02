//! FD-pinned, streaming SHA-256 verified executable binding for `nofy-proc-daemon`.

use crate::{
    fs_util,
    types::{Result, SandboxError},
};
use nofy_fs::path::{FileIdentity, FileKind};
use sha2::{Digest, Sha256};
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

const MAX_HELPER_BYTES: u64 = 512 * 1024 * 1024;
pub(super) const HASH_CHUNK_BYTES: usize = 64 * 1024;

/// Immutable pinned binding for the `nofy-proc-daemon` executable.
/// Verified via full streaming SHA-256 and pinned by FD (`/proc/self/fd/<fd>`)
/// on Linux so atomic on-disk binary upgrades never break running hosts.
#[derive(Clone, Default)]
pub struct HelperBinding(pub(super) Arc<OnceLock<InstalledHelper>>);

pub(super) struct PinnedHelper {
    file: File,
    exec_path: PathBuf,
    verified: Option<FileStamp>,
}

pub(super) enum BindingKind {
    Pinned(Mutex<PinnedHelper>),
    Path {
        path: PathBuf,
        verified: Mutex<Option<FileStamp>>,
    },
}

pub(super) struct InstalledHelper {
    pub(super) digest: String,
    pub(super) binding: BindingKind,
    #[cfg(test)]
    pub(super) reads: std::sync::atomic::AtomicUsize,
}

#[derive(PartialEq, Eq)]
pub(super) struct FileStamp(FileIdentity);

impl FileStamp {
    fn of(identity: FileIdentity) -> Result<Self> {
        if identity.kind() != FileKind::File || identity.len() > MAX_HELPER_BYTES {
            return Err(helper_changed());
        }
        Ok(Self(identity))
    }

    fn of_file(file: &File) -> Result<Self> {
        Self::of(FileIdentity::of_file(file).map_err(|_| helper_changed())?)
    }

    fn of_path(path: &Path) -> Result<Self> {
        Self::of(FileIdentity::of_path(path).map_err(|_| helper_changed())?)
    }
}

fn helper_changed() -> SandboxError {
    SandboxError::Unavailable("loader helper binary changed or is unavailable".into())
}

fn hash_file(file: &mut File) -> Result<(String, FileStamp)> {
    let before = FileStamp::of_file(file)?;
    file.seek(SeekFrom::Start(0))
        .map_err(|_| helper_changed())?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; HASH_CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        let count = file.read(&mut chunk).map_err(|_| helper_changed())?;
        if count == 0 {
            break;
        }
        total = total.saturating_add(count as u64);
        if total > MAX_HELPER_BYTES {
            return Err(helper_changed());
        }
        let slice = chunk.get(..count).ok_or_else(helper_changed)?;
        hasher.update(slice);
    }
    if before != FileStamp::of_file(file)? {
        return Err(helper_changed());
    }
    Ok((format!("{:x}", hasher.finalize()), before))
}

pub(super) fn open_and_hash(path: &Path) -> Result<(File, String, FileStamp)> {
    let mut options = OpenOptions::new();
    options.read(true);
    let mut file = nofy_fs::path::open_no_follow(&options, path).map_err(|_| helper_changed())?;
    let (digest, stamp) = hash_file(&mut file)?;
    if stamp != FileStamp::of_path(path)? {
        return Err(helper_changed());
    }
    Ok((file, digest, stamp))
}

impl HelperBinding {
    pub fn install(&self, path: &Path) -> Result<()> {
        let path = std::fs::canonicalize(path).map_err(fs_util::unavailable)?;
        let (file, digest, stamp) = open_and_hash(&path)?;
        let binding = match nofy_fs::path::pinned_executable_path(&file) {
            Some(exec_path) => BindingKind::Pinned(Mutex::new(PinnedHelper {
                file,
                exec_path,
                verified: Some(stamp),
            })),
            None => BindingKind::Path {
                path,
                verified: Mutex::new(Some(stamp)),
            },
        };
        self.0
            .set(InstalledHelper {
                digest,
                binding,
                #[cfg(test)]
                reads: std::sync::atomic::AtomicUsize::new(1),
            })
            .map_err(|_| SandboxError::Invalid("loader helper is already bound".into()))
    }

    pub fn bound(&self) -> bool {
        self.0.get().is_some()
    }

    /// Content identity of the actual pinned helper, not a path-only check.
    pub fn digest(&self) -> Option<&str> {
        self.0.get().map(|helper| helper.digest.as_str())
    }

    pub fn path(&self) -> Result<PathBuf> {
        let installed = self.0.get().ok_or_else(|| {
            SandboxError::Invalid("isolated process helper is not installed".into())
        })?;
        match &installed.binding {
            BindingKind::Pinned(pinned) => {
                let mut pinned = pinned.lock().map_err(|_| helper_changed())?;
                let current = FileStamp::of_file(&pinned.file)?;
                if pinned.verified.as_ref() == Some(&current) {
                    return Ok(pinned.exec_path.clone());
                }
                pinned.verified = None;
                #[cfg(test)]
                installed.reads.fetch_add(1, Ordering::SeqCst);
                let (digest, stamp) = hash_file(&mut pinned.file)?;
                if digest != installed.digest {
                    return Err(helper_changed());
                }
                pinned.verified = Some(stamp);
                Ok(pinned.exec_path.clone())
            }
            BindingKind::Path { path, verified } => {
                let current = FileStamp::of_path(path)?;
                let mut verified = verified.lock().map_err(|_| helper_changed())?;
                if verified.as_ref() == Some(&current) {
                    return Ok(path.clone());
                }
                *verified = None;
                #[cfg(test)]
                installed.reads.fetch_add(1, Ordering::SeqCst);
                let (_, digest, stamp) = open_and_hash(path)?;
                if digest != installed.digest {
                    return Err(helper_changed());
                }
                *verified = Some(stamp);
                Ok(path.clone())
            }
        }
    }
}
