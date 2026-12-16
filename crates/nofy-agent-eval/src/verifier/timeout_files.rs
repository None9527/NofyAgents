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

#[cfg(unix)]
fn digest(root: &Path, rel: &str, remaining: &mut u64) -> std::io::Result<String> {
    use rustix::fs::{Mode, OFlags, open, openat};
    use sha2::{Digest, Sha256};
    use std::{
        fs::File,
        io::{Error, Read},
        os::unix::fs::MetadataExt,
    };
    crate::spec::validate_relative_path(rel).map_err(Error::other)?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let mut dir = open(root, flags | OFlags::DIRECTORY, Mode::empty())?;
    let mut components = rel.split('/').peekable();
    while let Some(name) = components.next() {
        if components.peek().is_some() {
            dir = openat(&dir, name, flags | OFlags::DIRECTORY, Mode::empty())?;
            continue;
        }
        let file = File::from(openat(&dir, name, flags, Mode::empty())?);
        let before = file.metadata()?;
        if !before.is_file() || before.nlink() != 1 {
            return Ok("unavailable".into());
        }
        if before.len() > *remaining {
            return Ok("limit".into());
        }
        let mut hash = Sha256::new();
        let n = std::io::copy(&mut (&file).take(*remaining + 1), &mut hash)?;
        *remaining = remaining.saturating_sub(n);
        let after = file.metadata()?;
        if n != before.len()
            || n != after.len()
            || (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec())
        {
            return Ok("changed_during_read".into());
        }
        return Ok(format!("{:x}", hash.finalize()));
    }
    Err(Error::other("missing path component"))
}

#[cfg(not(unix))]
fn digest(_: &Path, _: &str, _: &mut u64) -> std::io::Result<String> {
    Ok("unavailable".into())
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
