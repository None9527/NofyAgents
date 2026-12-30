//! Cache eviction is separate from persistent artifact/reference management.
use super::*;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs::File};
pub(in crate::loader) mod inventory;
mod journal;
#[cfg(test)]
mod tests;
pub use journal::{CacheCommand, CacheReceipt, CacheState};

#[derive(Clone)]
pub struct CacheLifecycle {
    root: PathBuf,
    caches: BTreeMap<CacheKind, PathBuf>,
    #[cfg(test)]
    pub(super) test_exit: Option<&'static str>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheKind {
    Artifact,
    Image,
    Scratch,
}
impl CacheKind {
    fn key(self) -> &'static str {
        match self {
            Self::Artifact => "artifact",
            Self::Image => "image",
            Self::Scratch => "scratch",
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheEntry {
    pub kind: CacheKind,
    pub name: String,
    pub files: u64,
    pub bytes: u64,
    pub fingerprint: String,
    pub device: u64,
    pub inode: u64,
}
impl CacheEntry {
    fn key(&self) -> String {
        format!("{}:{}", self.kind.key(), self.name)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CachePlan {
    pub after: String,
    pub limit: usize,
    pub fingerprint: String,
    pub entries: Vec<CacheEntry>,
    pub next: Option<String>,
}
#[derive(Serialize)]
pub struct CacheView {
    pub revision: u64,
    pub pending: Option<CacheReceipt>,
    pub plan: CachePlan,
}
pub(super) struct CacheUse {
    // Struct fields drop in declaration order: scratch cleanup precedes unlock.
    pub scratch: tempfile::TempDir,
    pub _lease: File,
}
fn invalid(message: &str) -> HostError {
    HostError::Invalid(message.into())
}
fn component(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 128
        || value == "."
        || value == ".."
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(invalid("invalid cache entry name"));
    }
    Ok(())
}
pub(super) fn shared_file(path: &Path) -> Result<File> {
    lease(path, false)
}
pub(super) fn maintenance_file(path: &Path) -> Result<File> {
    lease(path, true)
}
fn lease(path: &Path, exclusive: bool) -> Result<File> {
    nofy_fs::storage::lease(path, exclusive).map_err(|error| match error {
        nofy_fs::storage::StorageError::InvalidFile => invalid("invalid cache lease file"),
        error => storage::storage_error(error),
    })
}
impl CacheLifecycle {
    pub(super) fn open(loader_root: &Path) -> Result<Self> {
        let root = storage::directory(&loader_root.join("lifecycle"))?;
        storage::directory(&root.join("trash"))?;
        storage::atomic(
            &root.join("protocol.json"),
            b"\"nofy.loader-cache/v1\"",
            0o600,
            false,
        )?;
        storage::atomic(&root.join("lease.lock"), b"", 0o600, false)?;
        Ok(Self {
            root,
            caches: BTreeMap::from([
                (
                    CacheKind::Artifact,
                    storage::directory(&loader_root.join("artifacts/trees"))?,
                ),
                (
                    CacheKind::Image,
                    storage::directory(&loader_root.join("images/trees"))?,
                ),
                (
                    CacheKind::Scratch,
                    storage::directory(&loader_root.join("scratch"))?,
                ),
            ]),
            #[cfg(test)]
            test_exit: None,
        })
    }
    pub(super) fn lease_path(&self) -> PathBuf {
        self.root.join("lease.lock")
    }
    pub(super) fn shared(&self) -> Result<File> {
        let file = shared_file(&self.lease_path())?;
        super::unload::ensure_no_pending(&self.root)?;
        Ok(file)
    }
    fn exclusive(&self) -> Result<File> {
        let file = self.maintenance_lease()?;
        super::unload::ensure_no_pending(&self.root)?;
        Ok(file)
    }
    pub(in crate::loader) fn maintenance_lease(&self) -> Result<File> {
        if !nofy_sandbox::supports_cache_maintenance() {
            return Err(invalid("cache maintenance requires Linux"));
        }
        lease(&self.lease_path(), true)
    }
    pub(in crate::loader) fn has_pending(&self) -> Result<bool> {
        Ok(self
            .read()?
            .receipts
            .values()
            .any(|r| matches!(r.state, CacheState::Pending)))
    }
    pub fn inspect(&self, after: &str, limit: usize) -> Result<CacheView> {
        let _lease = self.exclusive()?;
        let data = self.read()?;
        Ok(CacheView {
            revision: data.revision,
            pending: data
                .receipts
                .values()
                .find(|r| matches!(r.state, CacheState::Pending))
                .cloned(),
            plan: self.plan(after, limit)?,
        })
    }
    fn source(&self, entry: &CacheEntry) -> Result<PathBuf> {
        component(&entry.name)?;
        let cache = self
            .caches
            .get(&entry.kind)
            .ok_or_else(|| invalid("unregistered cache kind"))?;
        Ok(cache.join(&entry.name))
    }
}
