//! Minimal owner-only storage, file-lock, and protected-path helpers for `nofy-sandbox`.
use crate::types::{Result, SandboxError};
use nofy_fs::storage::{self as physical, StorageError};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::File,
    path::{Component, Path, PathBuf},
};

const RUNTIME_HISTORY_PROTOCOL: &str = "nofy.runtime-history/v1";

pub(crate) fn unavailable(error: impl std::fmt::Display) -> SandboxError {
    SandboxError::Unavailable(format!("sandbox storage: {error}"))
}

pub fn preserve_standard_runtime_aliases(
    mut authorized: Vec<PathBuf>,
    private_root: &Path,
) -> Vec<PathBuf> {
    // The namespace mount destination is the declared lexical path, unlike
    // single-process host path permissions. On merged-/usr Linux, an ELF
    // interpreter still names /lib64/ld-linux-*.so even though the host
    // /lib64 resolves into /usr. A canonical-only mount set would omit
    // that guest alias and exec returns ENOENT for an existing binary.
    // Preserve only these standard aliases whose canonical target is already
    // included in the verified runtime dependency authority.
    let canonical_authority = authorized.clone();
    let fs_root = PathBuf::from(std::path::MAIN_SEPARATOR_STR);
    for segment in ["usr", "lib", "lib64", "bin"] {
        let alias = fs_root.join(segment);
        if let Ok(canonical) = std::fs::canonicalize(&alias)
            && canonical_authority
                .iter()
                .any(|root| nofy_fs::path::starts_with(&canonical, root))
            && !nofy_fs::path::starts_with(&canonical, private_root)
            && !nofy_fs::path::starts_with(private_root, &canonical)
        {
            authorized.push(alias);
        }
    }
    authorized
}

/// Narrow positive evidence for a local runtime mount used by an optional
/// confined-workspace approval. Other explicitly declared runtime mounts
/// remain supported by normal execution, but require their ordinary policy.
pub fn standard_readonly_runtime_path(path: &Path) -> bool {
    let root = PathBuf::from(std::path::MAIN_SEPARATOR_STR);
    ["usr", "lib", "lib64", "bin"]
        .iter()
        .any(|segment| nofy_fs::path::starts_with(path, &root.join(segment)))
        || path == root.join("etc").join("ld.so.cache")
}

/// Minimal explicit environment of the current native workspace pilot.
/// This is only capability eligibility, not a limit on arbitrary runtimes.
pub fn standard_runtime_environment(env: &std::collections::BTreeMap<String, String>) -> bool {
    env.iter().all(|(key, value)| {
        matches!(
            (key.as_str(), value.as_str()),
            ("PATH", "/usr/bin:/bin") | ("LANG", "C.UTF-8") | ("PYTHONDONTWRITEBYTECODE", "1")
        )
    })
}

pub fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn hash_hex(bytes: &[u8]) -> String {
    hash(bytes)
}

pub fn directory(path: &Path) -> Result<PathBuf> {
    physical::directory(path).map_err(storage_error)
}

pub fn read_bounded(path: &Path, max: u64) -> Result<Vec<u8>> {
    physical::read(path, max).map_err(storage_error)
}

pub fn atomic_write(path: &Path, bytes: &[u8], mode: u32, replace: bool) -> Result<()> {
    physical::atomic(path, bytes, mode, replace).map_err(storage_error)
}

pub use physical::unlock_local;

pub fn shared_lease_file(path: &Path) -> Result<File> {
    physical::lease(path, false).map_err(|error| match error {
        StorageError::InvalidFile => SandboxError::Invalid("invalid cache lease file".into()),
        error => storage_error(error),
    })
}

fn storage_error(error: StorageError) -> SandboxError {
    match error {
        StorageError::Io(error) | StorageError::CommitUncertain(error) => unavailable(error),
        StorageError::RelativeDirectory => {
            SandboxError::Invalid("sandbox path must be absolute".into())
        }
        StorageError::NotDirectory => {
            SandboxError::Unavailable("sandbox directory is not a real directory".into())
        }
        StorageError::InvalidFile => {
            SandboxError::Unavailable("invalid sandbox file type or size".into())
        }
        StorageError::ReadLimit => SandboxError::Unavailable("sandbox file exceeds limit".into()),
        StorageError::MissingParent => SandboxError::Invalid("sandbox file has no parent".into()),
        StorageError::ImmutableConflict => {
            SandboxError::Unavailable("immutable sandbox content changed".into())
        }
        StorageError::Contended => {
            SandboxError::Unavailable("loader cache is in use or undergoing maintenance".into())
        }
    }
}

/// Validates a normalized relative artifact/image entry path (matches
/// `nofy_agent_runtime::artifact::entry_path` without depending on runtime).
pub fn validate_entry_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.len() > 256
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path
            .split('/')
            .any(|seg| seg.is_empty() || matches!(seg, "." | ".."))
    {
        return Err(SandboxError::Invalid(format!(
            "invalid relative entry path: {path}"
        )));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeAuthority {
    protocol: String,
    authority: String,
    #[allow(dead_code)]
    identity: String,
    #[allow(dead_code)]
    origin: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProtectedRoots {
    protocol: String,
    authority: String,
    roots: BTreeSet<PathBuf>,
}

fn is_valid_abs(path: &Path) -> bool {
    path.is_absolute()
        && path
            .to_str()
            .is_some_and(|s| s.len() <= 4096 && !s.chars().any(char::is_control))
        && path.components().all(|c| {
            matches!(
                c,
                Component::RootDir | Component::Prefix(_) | Component::Normal(_)
            )
        })
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    nofy_fs::path::starts_with(a, b) || nofy_fs::path::starts_with(b, a)
}

/// Verifies that `path` does not overlap any external runtime-history protected
/// root registered under `private_root/loader/runtime-history`.
pub fn check_protected_runtime_history(private_root: &Path, path: &Path) -> Result<()> {
    let root = private_root.join("loader/runtime-history");
    let authority_file = root.join("authority.json");
    let protected_file = root.join("protected-roots.json");
    let auth_exists = authority_file.try_exists().map_err(unavailable)?;
    if !auth_exists {
        if protected_file.try_exists().map_err(unavailable)? {
            return Err(SandboxError::Unavailable(
                "runtime history ownership unavailable; restore its original control metadata"
                    .into(),
            ));
        }
        return Ok(());
    }
    let owner: RuntimeAuthority = serde_json::from_slice(&read_bounded(&authority_file, 32768)?)
        .map_err(|_| {
            SandboxError::Unavailable(
                "runtime history ownership unavailable; restore its original control metadata"
                    .into(),
            )
        })?;
    let data: ProtectedRoots =
        serde_json::from_slice(&read_bounded(&protected_file, 4 * 1024 * 1024)?).map_err(|_| {
            SandboxError::Unavailable(
                "runtime history ownership unavailable; restore its original control metadata"
                    .into(),
            )
        })?;
    let expected_bucket = hash_hex(owner.authority.as_bytes());
    if owner.protocol != RUNTIME_HISTORY_PROTOCOL
        || data.protocol != RUNTIME_HISTORY_PROTOCOL
        || data.authority != owner.authority
        || data.roots.iter().any(|p| {
            !is_valid_abs(p)
                || p.file_name().and_then(|s| s.to_str()) != Some(expected_bucket.as_str())
                || p.parent()
                    .and_then(Path::file_name)
                    .and_then(|s| s.to_str())
                    != Some(".nofy-runtime-history")
        })
    {
        return Err(SandboxError::Unavailable(
            "runtime history ownership unavailable; restore its original control metadata".into(),
        ));
    }
    if data.roots.iter().any(|r| paths_overlap(path, r)) {
        return Err(SandboxError::Invalid(
            "path grant exposes external private runtime history".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod runtime_alias_tests {
    use super::*;

    #[test]
    fn namespace_runtime_keeps_authorized_loader_aliases_without_expanding_roots() {
        let private = tempfile::tempdir().unwrap();
        assert!(preserve_standard_runtime_aliases(Vec::new(), private.path()).is_empty());
        let root = PathBuf::from(std::path::MAIN_SEPARATOR_STR);
        // Every platform tests no new authority. When the standard runtime
        // roots exist, also test their real lexical mount aliases.
        if let Ok(allowed) = std::fs::canonicalize(root.join("usr")) {
            let paths = preserve_standard_runtime_aliases(vec![allowed.clone()], private.path());
            for segment in ["lib", "lib64", "bin"] {
                let alias = root.join(segment);
                if let Ok(target) = std::fs::canonicalize(&alias)
                    && nofy_fs::path::starts_with(&target, &allowed)
                {
                    assert!(
                        paths.contains(&alias),
                        "missing lexical runtime alias {alias:?}"
                    );
                }
            }
            assert_eq!(
                preserve_standard_runtime_aliases(vec![allowed.clone()], &allowed),
                vec![allowed]
            );
        }
    }
}
