use std::{fs::File, io, path::Path};

/// Open one regular, single-link file below a trusted directory path. Each
/// component below the root must be relative and is opened without following
/// links. Refuse on platforms without an implemented descriptor-relative walk.
pub fn open_single_link_file_beneath(root: &Path, relative: &Path) -> io::Result<File> {
    open(root, relative)
}

#[cfg(unix)]
fn open(root: &Path, relative: &Path) -> io::Result<File> {
    use rustix::fs::{FileType, Mode, OFlags, fstat, open, openat};
    use std::path::Component;

    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let mut dir = open(root, flags | OFlags::DIRECTORY, Mode::empty())?;
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "non-relative path component",
            ));
        };
        if components.peek().is_some() {
            dir = openat(&dir, name, flags | OFlags::DIRECTORY, Mode::empty())?;
            continue;
        }
        let file = File::from(openat(&dir, name, flags, Mode::empty())?);
        let stat = fstat(&file)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || stat.st_nlink != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected a regular single-link file",
            ));
        }
        return Ok(file);
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "missing path component",
    ))
}

#[cfg(not(unix))]
fn open(_: &Path, _: &Path) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "descriptor-relative file observation is unavailable",
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn refuses_symlink_components_hardlinks_and_parent_traversal() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("file"), "outside").unwrap();
        fs::create_dir(root.path().join("inside")).unwrap();
        fs::write(root.path().join("inside/file"), "inside").unwrap();
        assert!(open_single_link_file_beneath(root.path(), Path::new("inside/file")).is_ok());
        symlink(outside.path(), root.path().join("dir-alias")).unwrap();
        symlink(outside.path().join("file"), root.path().join("file-alias")).unwrap();
        fs::hard_link(
            root.path().join("inside/file"),
            root.path().join("hardlink"),
        )
        .unwrap();
        for relative in [
            "dir-alias/file",
            "file-alias",
            "hardlink",
            "inside/../hardlink",
        ] {
            assert!(
                open_single_link_file_beneath(root.path(), Path::new(relative)).is_err(),
                "{relative}"
            );
        }
    }
}
