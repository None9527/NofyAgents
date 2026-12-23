//! Durable private case workspace preparation. Caller holds the case authority
//! lease across materialization, admission, execution and verification.
use super::PreparedWorkspace;
use crate::{EvalError, Result, spec::WorkspaceFixture};
use nofy_agent_runtime::system::content_digest;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    path::Path,
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    version: u32,
    fixture: String,
    workspace: String,
    readonly: BTreeMap<String, String>,
    readonly_non_pycache: BTreeMap<String, String>,
}

fn unavailable(e: impl std::fmt::Display) -> EvalError {
    EvalError::Unavailable(format!("durable workspace: {e}"))
}
fn valid_name(name: &str) -> bool {
    name.starts_with("workspace-")
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl PreparedWorkspace {
    /// Atomically publish a pointer to an already flushed fixture directory.
    /// An unpublished staging directory cannot have admitted work. A published
    /// receipt is never replaced or reconstructed from the modified workspace.
    pub fn materialize_durable(fixture: &WorkspaceFixture, authority: &Path) -> Result<Self> {
        Self::open_durable(fixture, authority, true)
    }

    /// A published case manifest requires the exact existing workspace. Missing
    /// receipt or directory is loss of evidence, never permission to reseed.
    pub fn reopen_durable(fixture: &WorkspaceFixture, authority: &Path) -> Result<Self> {
        Self::open_durable(fixture, authority, false)
    }

    fn open_durable(fixture: &WorkspaceFixture, authority: &Path, create: bool) -> Result<Self> {
        fixture.validate()?;
        let _guard = if create {
            nofy_fs::private::ensure_private_dir(authority)
        } else {
            nofy_fs::private::verify_private_dir(authority)
        }
        .map_err(unavailable)?;
        let authority = fs::canonicalize(authority).map_err(unavailable)?;
        let digest = content_digest(fixture)?;
        let receipt_path = authority.join("workspace-receipt.json");
        match fs::symlink_metadata(&receipt_path) {
            Ok(meta) => {
                if !meta.is_file() || meta.file_type().is_symlink() {
                    return Err(EvalError::Invalid(
                        "workspace receipt must be a regular file".into(),
                    ));
                }
                let file =
                    nofy_fs::path::open_no_follow(fs::OpenOptions::new().read(true), &receipt_path)
                        .map_err(unavailable)?;
                nofy_fs::private::verify_private_open_file(&file, &receipt_path)
                    .map_err(unavailable)?;
                let mut bytes = Vec::new();
                file.take(2 * 1024 * 1024 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(unavailable)?;
                if bytes.len() > 2 * 1024 * 1024 {
                    return Err(EvalError::Invalid("workspace receipt exceeds bound".into()));
                }
                let receipt: Receipt = serde_json::from_slice(&bytes).map_err(unavailable)?;
                if receipt.version != 1
                    || receipt.fixture != digest
                    || !valid_name(&receipt.workspace)
                    || receipt
                        .readonly
                        .keys()
                        .ne(receipt.readonly_non_pycache.keys())
                    || receipt.readonly.len()
                        != fixture
                            .readonly_paths
                            .iter()
                            .collect::<std::collections::BTreeSet<_>>()
                            .len()
                    || fixture
                        .readonly_paths
                        .iter()
                        .any(|path| !receipt.readonly.contains_key(path))
                    || receipt
                        .readonly
                        .values()
                        .chain(receipt.readonly_non_pycache.values())
                        .any(|digest| {
                            digest != super::MISSING_SENTINEL
                                && (digest.len() != 64
                                    || !digest
                                        .bytes()
                                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
                        })
                {
                    return Err(EvalError::Conflict(
                        "workspace receipt identity mismatch".into(),
                    ));
                }
                let root = authority.join(&receipt.workspace);
                // Never recreate a missing, changed, or redirected admitted root.
                let meta = fs::symlink_metadata(&root).map_err(|e| {
                    EvalError::Conflict(format!(
                        "retained workspace root missing or unreadable: {e}"
                    ))
                })?;
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    return Err(EvalError::Invalid(
                        "workspace root missing or not a directory".into(),
                    ));
                }
                let _root_guard = nofy_fs::private::verify_private_dir(&root).map_err(|e| {
                    EvalError::Conflict(format!("retained workspace root is not private: {e}"))
                })?;
                let canonical = fs::canonicalize(&root).map_err(unavailable)?;
                if canonical != root || !canonical.is_dir() {
                    return Err(EvalError::Invalid("workspace root redirected".into()));
                }
                return Ok(Self {
                    _temp: None,
                    durable_identity: Some(content_digest(&receipt)?),
                    root,
                    readonly_digests: receipt.readonly,
                    readonly_non_pycache_digests: receipt.readonly_non_pycache,
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(EvalError::Conflict(
                    "published workspace receipt missing".into(),
                ));
            }
            Err(e) => return Err(unavailable(e)),
        }
        let workspace = format!("workspace-{}", uuid::Uuid::new_v4().simple());
        let root = authority.join(&workspace);
        if root.exists() {
            return Err(EvalError::Conflict(
                "workspace staging identity exists".into(),
            ));
        }
        let _root_guard = nofy_fs::private::ensure_private_dir(&root).map_err(unavailable)?;
        let canonical = fs::canonicalize(&root).map_err(unavailable)?;
        if canonical != root {
            return Err(EvalError::Invalid("workspace staging redirected".into()));
        }
        let mut prepared = Self::materialize_at(fixture, root.clone(), None)?;
        sync_tree(&root)?;
        let receipt = Receipt {
            version: 1,
            fixture: digest,
            workspace,
            readonly: prepared.readonly_digests.clone(),
            readonly_non_pycache: prepared.readonly_non_pycache_digests.clone(),
        };
        nofy_fs::durable::sync_directory(&authority).map_err(unavailable)?;
        let mut file = tempfile::NamedTempFile::new_in(&authority).map_err(unavailable)?;
        serde_json::to_writer(&mut file, &receipt).map_err(unavailable)?;
        file.flush().map_err(unavailable)?;
        file.as_file().sync_all().map_err(unavailable)?;
        nofy_fs::durable::persist_new_file(file, &receipt_path).map_err(unavailable)?;
        nofy_fs::durable::sync_directory(&authority).map_err(unavailable)?;
        prepared.durable_identity = Some(content_digest(&receipt)?);
        Ok(prepared)
    }
}

fn sync_tree(root: &Path) -> Result<()> {
    let mut pending = vec![root.to_path_buf()];
    let mut dirs = Vec::new();
    while let Some(dir) = pending.pop() {
        dirs.push(dir.clone());
        for entry in fs::read_dir(dir).map_err(unavailable)? {
            let entry = entry.map_err(unavailable)?;
            let kind = entry.file_type().map_err(unavailable)?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                nofy_fs::durable::sync_file(&entry.path()).map_err(unavailable)?;
            } else {
                return Err(EvalError::Invalid("non-regular fixture object".into()));
            }
        }
    }
    for dir in dirs.into_iter().rev() {
        nofy_fs::durable::sync_directory(&dir).map_err(unavailable)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn retained_workspace_reopens_without_resetting_candidate_or_readonly_evidence() {
        let base = tempfile::tempdir().unwrap();
        let authority = base.path().join("authority");
        let fixture = WorkspaceFixture {
            files: BTreeMap::from([
                ("source.py".into(), "original".into()),
                ("tests.py".into(), "verify".into()),
            ]),
            archive_tar_gz_base64: None,
            readonly_paths: vec!["tests.py".into()],
        };
        let first = PreparedWorkspace::materialize_durable(&fixture, &authority).unwrap();
        let identity = first.durable_identity().unwrap().to_owned();
        let root = first.root().to_owned();
        fs::write(root.join("source.py"), "candidate").unwrap();
        fs::write(root.join("tests.py"), "tampered").unwrap();
        drop(first);
        let resumed = PreparedWorkspace::reopen_durable(&fixture, &authority).unwrap();
        assert_eq!(resumed.durable_identity(), Some(identity.as_str()));
        assert_eq!(resumed.root(), root);
        assert_eq!(
            fs::read_to_string(root.join("source.py")).unwrap(),
            "candidate"
        );
        assert_eq!(
            resumed.verify_readonly_integrity().unwrap(),
            vec!["tests.py".to_owned()]
        );
        let mut changed = fixture.clone();
        changed.files.insert("source.py".into(), "different".into());
        assert!(PreparedWorkspace::materialize_durable(&changed, &authority).is_err());
        fs::rename(&root, authority.join("lost-workspace")).unwrap();
        assert!(PreparedWorkspace::reopen_durable(&fixture, &authority).is_err());
        assert!(!root.exists(), "admitted workspace must not be reseeded");
    }

    #[test]
    fn interrupted_staging_is_not_admitted_and_missing_receipt_cannot_reseed() {
        let base = tempfile::tempdir().unwrap();
        let authority = base.path().join("authority");
        let orphan = authority.join("workspace-orphan");
        nofy_fs::private::ensure_private_dir(&authority).unwrap();
        nofy_fs::private::ensure_private_dir(&orphan).unwrap();
        fs::write(orphan.join("source.py"), "partial").unwrap();
        let fixture = WorkspaceFixture {
            files: BTreeMap::from([("source.py".into(), "original".into())]),
            archive_tar_gz_base64: None,
            readonly_paths: Vec::new(),
        };
        assert!(PreparedWorkspace::reopen_durable(&fixture, &authority).is_err());
        let first = PreparedWorkspace::materialize_durable(&fixture, &authority).unwrap();
        assert_ne!(first.root(), orphan);
        assert_eq!(
            fs::read_to_string(first.root().join("source.py")).unwrap(),
            "original"
        );
        assert_eq!(
            fs::read_to_string(orphan.join("source.py")).unwrap(),
            "partial"
        );
        fs::rename(
            authority.join("workspace-receipt.json"),
            authority.join("lost-receipt.json"),
        )
        .unwrap();
        assert!(PreparedWorkspace::reopen_durable(&fixture, &authority).is_err());
    }
}
