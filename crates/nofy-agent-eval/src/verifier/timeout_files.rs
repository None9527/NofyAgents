//! Diagnostic evidence taken before releasing a timed-out evaluation workspace.
//! A digest observes file contents, independent of which operation published them.
use std::{collections::BTreeMap, path::Path};

pub(crate) fn observe(root: &Path, paths: Vec<String>) -> BTreeMap<String, String> {
    let mut remaining = crate::spec::MAX_FIXTURE_TOTAL_BYTES as u64;
    paths
        .into_iter()
        .map(|path| {
            let observed = digest(root, &path, &mut remaining).unwrap_or_else(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    "missing"
                } else {
                    "unavailable"
                }
                .into()
            });
            (path, observed)
        })
        .collect()
}

fn digest(root: &Path, rel: &str, remaining: &mut u64) -> std::io::Result<String> {
    use nofy_fs::path::{FileIdentity, open_single_link_file_beneath};
    use sha2::{Digest, Sha256};
    use std::io::{Error, Read};

    crate::spec::validate_relative_path(rel).map_err(Error::other)?;
    let file = open_single_link_file_beneath(root, Path::new(rel))?;
    let before = FileIdentity::of_file(&file)?;
    if before.len() > *remaining {
        return Ok("limit".into());
    }
    let mut hash = Sha256::new();
    let n = std::io::copy(&mut (&file).take(*remaining + 1), &mut hash)?;
    *remaining = remaining.saturating_sub(n);
    let after = FileIdentity::of_file(&file)?;
    if n != before.len() || before != after {
        return Ok("changed_during_read".into());
    }
    Ok(format!("{:x}", hash.finalize()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn timeout_observes_final_bytes_and_absent_files_before_fixture_cleanup() {
        let ws = tempfile::tempdir().unwrap();
        let path = ws.path().join("metrics.py");
        std::fs::write(&path, b"before").unwrap();
        std::fs::write(ws.path().join("staged"), b"after").unwrap();
        std::fs::rename(ws.path().join("staged"), path).unwrap();
        let observed = observe(ws.path(), vec!["metrics.py".into(), "missing.py".into()]);
        drop(ws);
        use sha2::{Digest, Sha256};
        assert_eq!(
            observed["metrics.py"],
            format!("{:x}", Sha256::digest(b"after"))
        );
        assert_eq!(observed["missing.py"], "missing");
    }
}
