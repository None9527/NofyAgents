//! Which source files are executable is content, not host metadata.
//!
//! `File::executable` is part of the source digest, so two machines that collect
//! the same directory must agree on it. A host file mode cannot promise that:
//! Unix has an executable bit, Windows has none, and the same checkout would
//! digest differently on each. Executable files are declared explicitly in
//! `source-executables.json`, a JSON array of package-relative paths that is an
//! ordinary package file (listed in `source-files.json` and hashed like any
//! other file). Without that declaration, no file is executable and host file
//! modes are never consulted.

use crate::*;
use cap_std::fs::Dir;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

/// The package file that declares the executable files of a source.
pub const EXECUTABLE_DECLARATION: &str = "source-executables.json";

/// The one place that knows how to reflect declared executable flags onto disk.
#[cfg(unix)]
mod host {
    use std::os::unix::fs::PermissionsExt;
    pub const RECORDS: bool = true;
    pub fn set(file: &std::fs::File, executable: bool) -> std::io::Result<()> {
        let mode = if executable { 0o755 } else { 0o644 };
        file.set_permissions(std::fs::Permissions::from_mode(mode))
    }
}
#[cfg(not(unix))]
mod host {
    pub const RECORDS: bool = false;
    pub fn set(_: &std::fs::File, _: bool) -> std::io::Result<()> {
        Ok(())
    }
}

/// Whether this host keeps a POSIX executable bit when materializing files to disk.
pub const fn host_records_executable_bit() -> bool {
    host::RECORDS
}

/// How the executable flags of a collected source were decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutableOrigin {
    /// `source-executables.json` decided explicitly; host file modes are never read.
    Declared,
    /// No `source-executables.json` was present, so no file is executable.
    Undeclared,
}
impl ExecutableOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Declared => "declared",
            Self::Undeclared => "undeclared",
        }
    }
}

/// Write the file's mode from its flag where the host has one (`0755`/`0644`).
pub(crate) fn record_executable(file: &std::fs::File, executable: bool) -> Result<()> {
    Ok(host::set(file, executable)?)
}

fn flagged(files: &BTreeMap<String, File>) -> BTreeSet<String> {
    files
        .iter()
        .filter(|(_, file)| file.executable)
        .map(|(path, _)| path.clone())
        .collect()
}

fn declared(files: &BTreeMap<String, File>) -> Result<Option<BTreeSet<String>>> {
    let Some(file) = files.get(EXECUTABLE_DECLARATION) else {
        return Ok(None);
    };
    let listed: Vec<String> = serde_json::from_str(&file.utf8()?).map_err(|_| {
        Error::new(
            "local_input",
            format!("{EXECUTABLE_DECLARATION} must be a JSON array of file paths"),
        )
    })?;
    let mut paths = BTreeSet::new();
    for path in listed {
        safe_path(&path)?;
        if path == EXECUTABLE_DECLARATION {
            return Err(Error::new(
                "local_input",
                format!("{EXECUTABLE_DECLARATION} cannot declare itself executable"),
            ));
        }
        if !files.contains_key(&path) {
            return Err(Error::new(
                "local_input",
                format!("{EXECUTABLE_DECLARATION} names a file the source does not list: {path}"),
            ));
        }
        if !paths.insert(path.clone()) {
            return Err(Error::new(
                "local_input",
                format!("{EXECUTABLE_DECLARATION} names {path} twice"),
            ));
        }
    }
    Ok(Some(paths))
}

/// Collection step: only files declared in `source-executables.json` are
/// executable; undeclared sources mark every file non-executable on every host.
pub(crate) fn apply_declaration(files: &mut BTreeMap<String, File>) -> Result<()> {
    let paths = declared(files)?.unwrap_or_default();
    for (path, file) in files.iter_mut() {
        file.executable = paths.contains(path);
    }
    Ok(())
}

/// A source that carries the declaration must agree with it: the flags are what
/// the digest hashes and the declaration is what a directory is read back by, so
/// a disagreement would make the same source digest differently after a round
/// trip through a directory.
pub(crate) fn check_declaration(files: &BTreeMap<String, File>) -> Result<()> {
    let Some(paths) = declared(files)? else {
        return Ok(());
    };
    let flags = flagged(files);
    if flags != paths {
        let differing: Vec<_> = flags.symmetric_difference(&paths).cloned().collect();
        return Err(Error::new(
            "local_input",
            format!(
                "{EXECUTABLE_DECLARATION} disagrees with the executable flags of: {}",
                differing.join(", ")
            ),
        ));
    }
    Ok(())
}

/// A directory the declaration sits in but the manifest does not list would be
/// ignored by the allowlist, and the host's modes would then decide silently.
pub(crate) fn reject_unlisted_declaration(dir: &Dir) -> Result<()> {
    match dir.symlink_metadata(EXECUTABLE_DECLARATION) {
        Ok(_) => Err(Error::new(
            "local_input",
            format!("{EXECUTABLE_DECLARATION} exists but the source manifest does not list it"),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Writing a directory without `source-executables.json` would lose any
/// executable flag on reload, because collection never reads host file modes.
pub(crate) fn ensure_recordable(source: &Source) -> Result<()> {
    if source.files.contains_key(EXECUTABLE_DECLARATION) {
        return Ok(());
    }
    let flags: Vec<_> = flagged(&source.files).into_iter().collect();
    if flags.is_empty() {
        return Ok(());
    }
    Err(Error::new(
        "local_input",
        format!(
            "executable files require an explicit {EXECUTABLE_DECLARATION} declaration: {}; list {EXECUTABLE_DECLARATION} in source-files.json so directory round-trips remain host-independent",
            flags.join(", ")
        ),
    ))
}

impl Source {
    /// The paths of the files marked executable, in order.
    pub fn executable_files(&self) -> Vec<String> {
        flagged(&self.files).into_iter().collect()
    }

    /// Whether the source carries an explicit `source-executables.json` declaration.
    pub fn executable_origin(&self) -> ExecutableOrigin {
        if self.files.contains_key(EXECUTABLE_DECLARATION) {
            ExecutableOrigin::Declared
        } else {
            ExecutableOrigin::Undeclared
        }
    }

    /// Make exactly `paths` the executable files: set the flags, and write the
    /// declaration (and list it in the manifest) so a directory or another
    /// platform reads the same answer back. Replaces any earlier declaration and
    /// never consults a host file mode.
    pub fn declare_executables<S: AsRef<str>>(&mut self, paths: &[S]) -> Result<()> {
        let mut chosen = BTreeSet::new();
        for path in paths {
            let path = path.as_ref();
            safe_path(path)?;
            if path == EXECUTABLE_DECLARATION {
                return Err(Error::new(
                    "local_input",
                    format!("{EXECUTABLE_DECLARATION} cannot declare itself executable"),
                ));
            }
            if !self.files.contains_key(path) {
                return Err(Error::new(
                    "local_input",
                    format!("cannot declare a file the source does not hold executable: {path}"),
                ));
            }
            chosen.insert(path.to_owned());
        }
        for (path, file) in self.files.iter_mut() {
            file.executable = chosen.contains(path);
        }
        self.put_json(EXECUTABLE_DECLARATION, &json!(chosen))?;
        self.refresh_manifest()?;
        if self.files.contains_key("module-files.json") {
            let names: Vec<_> = self.files.keys().cloned().collect();
            self.put_json("module-files.json", &json!(names))?;
        }
        Ok(())
    }

    /// Keep an existing declaration equal to the flags after the files changed.
    /// A source with no declaration is left exactly as it is.
    pub(crate) fn sync_executable_declaration(&mut self) -> Result<()> {
        if !self.files.contains_key(EXECUTABLE_DECLARATION) {
            return Ok(());
        }
        let mut flags = flagged(&self.files);
        flags.remove(EXECUTABLE_DECLARATION);
        self.put_json(EXECUTABLE_DECLARATION, &json!(flags))
    }
}
