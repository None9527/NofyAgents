//! cgroup v2 objects are pinned by descriptors and journaled before handoff.
#[cfg(not(target_os = "linux"))]
use crate::types::SandboxError;
use crate::types::{CgroupConfig, Result};

#[cfg(not(target_os = "linux"))]
pub fn preflight_check(_config: &CgroupConfig) -> Result<()> {
    Err(SandboxError::Unavailable(
        "isolation_unavailable: process-tree control requires Linux cgroup v2".into(),
    ))
}

#[cfg(target_os = "linux")]
pub fn preflight_check(config: &CgroupConfig) -> Result<()> {
    linux::preflight(config).map(|_| ())
}

#[cfg(target_os = "linux")]
pub mod linux {
    use crate::fs_util;
    use crate::types::{CgroupConfig, CgroupLimits, Result, SandboxError};
    use serde::{Deserialize, Serialize};
    use std::{
        fs::{File, OpenOptions},
        io::{Read, Write},
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::{fs::MetadataExt, process::CommandExt},
        },
        path::{Path, PathBuf},
        time::{Duration, Instant},
    };

    const MAX_JOBS: usize = 2;
    const RECORD_LIMIT: u64 = 8192;

    fn failed(message: &str) -> SandboxError {
        SandboxError::Unavailable(format!("process tree: {message}"))
    }

    fn io(error: std::io::Error) -> SandboxError {
        failed(&error.to_string())
    }

    fn name(value: &str) -> Result<std::ffi::CString> {
        if value.is_empty()
            || value.len() > 255
            || matches!(value, "." | "..")
            || value
                .bytes()
                .any(|b| !b.is_ascii_alphanumeric() && !b"-_.@\\".contains(&b))
        {
            return Err(failed("invalid managed control name"));
        }
        std::ffi::CString::new(value).map_err(|_| failed("invalid control name"))
    }

    fn open_control_raw(
        directory: &File,
        field: &str,
        write: bool,
    ) -> Result<std::io::Result<File>> {
        let field = name(field)?;
        // SAFETY: `directory` is a live owned directory descriptor and `field` is a
        // validated single-component NUL-terminated C string (neither `.` nor `..`);
        // `O_NOFOLLOW | O_CLOEXEC` prevents symlink traversal and descriptor leaks.
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                field.as_ptr(),
                (if write {
                    libc::O_WRONLY
                } else {
                    libc::O_RDONLY
                }) | libc::O_NOFOLLOW
                    | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Ok(Err(std::io::Error::last_os_error()));
        }
        // SAFETY: `fd` was just returned >= 0 by `openat` above and has no other
        // owner; transferring it to `File` ensures it closes on drop.
        Ok(Ok(unsafe { File::from_raw_fd(fd) }))
    }

    fn control(directory: &File, field: &str, write: bool) -> Result<File> {
        open_control_raw(directory, field, write)?.map_err(io)
    }

    fn control_optional(directory: &File, field: &str, write: bool) -> Result<Option<File>> {
        match open_control_raw(directory, field, write)? {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Ok(None),
            Err(error) => Err(io(error)),
        }
    }

    fn read(directory: &File, field: &str) -> Result<String> {
        let mut result = String::new();
        control(directory, field, false)?
            .take(8193)
            .read_to_string(&mut result)
            .map_err(io)?;
        if result.len() > 8192 {
            return Err(failed("control value exceeds limit"));
        }
        Ok(result)
    }

    fn write(directory: &File, field: &str, value: &str) -> Result<()> {
        control(directory, field, true)?
            .write_all(value.as_bytes())
            .map_err(io)
    }

    fn child(directory: &File, value: &str) -> Result<File> {
        let value = name(value)?;
        // SAFETY: `directory` is a live owned directory descriptor and `value` is a
        // validated single-component NUL-terminated C string; `O_DIRECTORY |
        // O_NOFOLLOW | O_CLOEXEC` opens only a direct child directory without
        // following symlinks or leaking across `exec`.
        let fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                value.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io(std::io::Error::last_os_error()));
        }
        // SAFETY: `fd` was just returned >= 0 by `openat` above and is uniquely
        // owned here; wrapping in `File` guarantees closure on drop.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn mkdir(directory: &File, value: &str) -> Result<()> {
        let value = name(value)?;
        // SAFETY: `directory` is a live owned directory descriptor and `value` is a
        // validated single-component NUL-terminated C string; non-zero return is
        // mapped to `last_os_error()`.
        if unsafe { libc::mkdirat(directory.as_raw_fd(), value.as_ptr(), 0o700) } != 0 {
            return Err(io(std::io::Error::last_os_error()));
        }
        Ok(())
    }

    fn remove(directory: &File, value: &str) -> Result<()> {
        let value = name(value)?;
        // SAFETY: `directory` is a live owned directory descriptor and `value` is a
        // validated single-component NUL-terminated C string; `AT_REMOVEDIR` removes
        // only an empty child directory without following symlinks.
        if unsafe { libc::unlinkat(directory.as_raw_fd(), value.as_ptr(), libc::AT_REMOVEDIR) } != 0
        {
            return Err(io(std::io::Error::last_os_error()));
        }
        Ok(())
    }

    fn open(path: &Path) -> Result<File> {
        let mut current = File::open("/").map_err(io)?;
        for component in path.components() {
            match component {
                std::path::Component::RootDir => {}
                std::path::Component::Normal(part) => {
                    current = child(
                        &current,
                        part.to_str()
                            .ok_or_else(|| failed("non-UTF8 cgroup path"))?,
                    )?;
                }
                _ => return Err(failed("noncanonical cgroup path")),
            }
        }
        // SAFETY: `libc::statfs` is a C ABI struct of integer/array fields for
        // which the all-zero bit pattern is valid.
        let mut filesystem: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: `current` is an open directory FD and `&mut filesystem` is a
        // valid aligned writable `libc::statfs` out-pointer for `fstatfs(2)`.
        if unsafe { libc::fstatfs(current.as_raw_fd(), &mut filesystem) } != 0 {
            return Err(io(std::io::Error::last_os_error()));
        }
        if filesystem.f_type as u64 != 0x63677270 {
            return Err(failed("root is not cgroup v2"));
        }
        // SAFETY: `geteuid` takes no pointer arguments and cannot fail per POSIX.
        let euid = unsafe { libc::geteuid() };
        if current.metadata().map_err(io)?.uid() != euid {
            return Err(failed("delegation root is not owned by the current UID"));
        }
        Ok(current)
    }

    #[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    struct Identity {
        device: u64,
        inode: u64,
    }

    impl Identity {
        fn of(file: &File) -> Result<Self> {
            let meta = file.metadata().map_err(io)?;
            Ok(Self {
                device: meta.dev(),
                inode: meta.ino(),
            })
        }

        fn verify(&self, file: &File) -> Result<()> {
            if *self != Self::of(file)? {
                return Err(failed("recorded cgroup identity changed"));
            }
            Ok(())
        }
    }

    pub struct Preflight {
        pub root: File,
        pub swap_control: bool,
    }

    /// Read-only facility check. No process moves or controller reconfiguration.
    pub fn preflight(config: &CgroupConfig) -> Result<Preflight> {
        config.validate()?;
        let root = open(&config.cgroup_root)?;
        if read(&root, "cgroup.type")?.trim() != "domain"
            || !read(&root, "cgroup.procs")?.trim().is_empty()
        {
            return Err(failed("delegation root must be an empty domain parent"));
        }
        let enabled = read(&root, "cgroup.subtree_control")?;
        for controller in ["cpu", "memory", "pids"] {
            if !enabled.split_whitespace().any(|s| s == controller) {
                return Err(failed(
                    "cpu/memory/pids must already be delegated and enabled",
                ));
            }
        }
        let current = std::fs::read_to_string("/proc/self/cgroup").map_err(io)?;
        let relative = current
            .lines()
            .find_map(|l| l.strip_prefix("0::"))
            .filter(|s| s.starts_with('/'))
            .ok_or_else(|| failed("unified process membership is unavailable"))?;
        let current = Path::new("/sys/fs/cgroup").join(relative.trim_start_matches('/'));
        let common = config
            .cgroup_root
            .ancestors()
            .find(|ancestor| current.starts_with(ancestor))
            .filter(|p| p.starts_with("/sys/fs/cgroup"))
            .ok_or_else(|| failed("no delegated common ancestor"))?;
        let common = open(common)?;
        control(&common, "cgroup.procs", true)?;
        control(&root, "cgroup.procs", true)?;
        control(&root, "cgroup.kill", true).map_err(|error| {
            failed(&format!(
                "delegation root requires writable cgroup.kill: {error}"
            ))
        })?;
        let swap_control = control_optional(&root, "memory.swap.max", true)?.is_some();
        Ok(Preflight { root, swap_control })
    }

    #[derive(Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Record {
        version: u32,
        root: PathBuf,
        root_identity: Identity,
        name: String,
        group_identity: Option<Identity>,
    }

    impl Record {
        fn validate(&self, directory: &Path) -> Result<()> {
            CgroupConfig {
                cgroup_root: self.root.clone(),
                limits: CgroupLimits::default(),
            }
            .validate()?;
            if self.version != 1
                || !self.name.starts_with("job-")
                || self.name.len() > 64
                || directory.file_name().and_then(|p| p.to_str()) != Some(self.name.as_str())
            {
                return Err(failed("invalid recovery record"));
            }
            name(&self.name)?;
            Ok(())
        }

        fn put(&self, directory: &Path, replace: bool) -> Result<()> {
            fs_util::atomic_write(
                &directory.join("record.json"),
                &serde_json::to_vec(self).map_err(fs_util::unavailable)?,
                0o600,
                replace,
            )
        }

        fn group(&self) -> Result<(File, Option<File>)> {
            let root = open(&self.root)?;
            self.root_identity.verify(&root)?;
            match child(&root, &self.name) {
                Ok(group) => {
                    if let Some(identity) = &self.group_identity {
                        identity.verify(&group)?;
                    } else {
                        return Err(failed(
                            "uncommitted group identity is unknown; explicit evidence is required",
                        ));
                    }
                    Ok((root, Some(group)))
                }
                Err(_) if !self.root.join(&self.name).try_exists().map_err(io)? => Ok((root, None)),
                Err(e) => Err(e),
            }
        }
    }

    fn empty(group: &File) -> Result<bool> {
        let events = read(group, "cgroup.events")?;
        match events.lines().find_map(|l| l.strip_prefix("populated ")) {
            Some("0") => Ok(true),
            Some("1") => Ok(false),
            _ => Err(failed("invalid cgroup population evidence")),
        }
    }

    fn stop(group: &File) -> Result<()> {
        if !empty(group)? {
            write(group, "cgroup.kill", "1")?;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !empty(group)? {
            if Instant::now() >= deadline {
                return Err(failed(
                    "killed tree has not become empty; recovery record retained",
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    fn erase_record(directory: &Path) -> Result<()> {
        for entry in std::fs::read_dir(directory).map_err(io)? {
            let entry = entry.map_err(io)?;
            if !matches!(
                entry.file_name().to_str(),
                Some("record.json" | "active.lock")
            ) || !entry.file_type().map_err(io)?.is_file()
            {
                return Err(failed("unknown file in process record; evidence retained"));
            }
        }
        for file_name in ["record.json", "active.lock"] {
            match std::fs::remove_file(directory.join(file_name)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io(e)),
            }
        }
        std::fs::remove_dir(directory).map_err(io)?;
        File::open(
            directory
                .parent()
                .ok_or_else(|| failed("missing journal parent"))?,
        )
        .and_then(|f| f.sync_all())
        .map_err(io)
    }

    struct JournalLease(File, u32);
    impl Drop for JournalLease {
        fn drop(&mut self) {
            fs_util::unlock_local(&self.0, self.1);
        }
    }

    fn try_lock(path: &Path) -> Result<Option<JournalLease>> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(io)?;
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => Ok(Some(JournalLease(file, std::process::id()))),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(io(error)),
        }
    }

    fn lock(path: &Path) -> Result<JournalLease> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(lease) = try_lock(path)? {
                return Ok(lease);
            }
            if Instant::now() >= deadline {
                return Err(failed("another live instance owns this journal"));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[derive(Clone)]
    pub struct CgroupStore {
        root: PathBuf,
    }

    impl CgroupStore {
        pub fn open(private_directory: &Path) -> Result<Self> {
            let root = fs_util::directory(private_directory)?;
            let metadata = std::fs::symlink_metadata(&root).map_err(io)?;
            // SAFETY: `geteuid` takes no pointer arguments and cannot fail per POSIX.
            let euid = unsafe { libc::geteuid() };
            if root != private_directory || metadata.uid() != euid || metadata.mode() & 0o077 != 0 {
                return Err(failed(
                    "journal requires an explicit private owner-only directory",
                ));
            }
            let store = Self { root };
            let _ = store.recover();
            Ok(store)
        }

        pub fn pending(&self) -> Result<usize> {
            self.records().map(|records| records.len())
        }

        fn records(&self) -> Result<Vec<PathBuf>> {
            let mut records = Vec::new();
            for entry in std::fs::read_dir(&self.root).map_err(io)?.take(130) {
                let entry = entry.map_err(io)?;
                if entry.file_name() == "catalog.lock" {
                    continue;
                }
                if !entry.file_type().map_err(io)?.is_dir()
                    || !entry.file_name().to_string_lossy().starts_with("job-")
                {
                    return Err(failed("unknown entry in process journal"));
                }
                records.push(entry.path());
                if records.len() > 128 {
                    return Err(failed("recovery journal exceeds entry limit"));
                }
            }
            Ok(records)
        }

        fn recover_locked(&self) -> Result<()> {
            for directory in self.records()? {
                let _active = match try_lock(&directory.join("active.lock"))? {
                    Some(l) => l,
                    None => continue,
                };
                let bytes =
                    match fs_util::read_bounded(&directory.join("record.json"), RECORD_LIMIT) {
                        Ok(bytes) => bytes,
                        Err(_) if !directory.join("record.json").try_exists().map_err(io)? => {
                            erase_record(&directory)?;
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                let record: Record = serde_json::from_slice(&bytes)
                    .map_err(|_| failed("invalid process recovery JSON"))?;
                record.validate(&directory)?;
                let (root, group) = record.group()?;
                if let Some(group) = group {
                    stop(&group)?;
                    Identity::of(&group)?.verify(&child(&root, &record.name)?)?;
                    remove(&root, &record.name)?;
                }
                erase_record(&directory)?;
            }
            Ok(())
        }

        pub fn recover(&self) -> Result<()> {
            let _transaction = lock(&self.root.join("catalog.lock"))?;
            self.recover_locked()
        }

        pub fn acquire(&self, config: &CgroupConfig) -> Result<CgroupJob> {
            let preflight = preflight(config)?;
            let _transaction = lock(&self.root.join("catalog.lock"))?;
            self.recover_locked()?;
            if self.records()?.len() >= MAX_JOBS {
                return Err(failed("two physical process trees are still owned"));
            }
            let directory = tempfile::Builder::new()
                .prefix("job-")
                .tempdir_in(&self.root)
                .map_err(io)?;
            let directory = directory.keep();
            let active = lock(&directory.join("active.lock"))?;
            let record = Record {
                version: 1,
                root: config.cgroup_root.clone(),
                root_identity: Identity::of(&preflight.root)?,
                name: directory
                    .file_name()
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| failed("invalid job identity"))?
                    .into(),
                group_identity: None,
            };
            record.put(&directory, false)?;
            let mut job = CgroupJob {
                directory,
                record,
                root: preflight.root,
                group: None,
                _active: active,
                owner: std::process::id(),
                finished: false,
            };
            if let Err(error) = mkdir(&job.root, &job.record.name) {
                erase_record(&job.directory)?;
                job.finished = true;
                return Err(error);
            }
            let setup = (|| -> Result<()> {
                let group = child(&job.root, &job.record.name)?;
                job.record.group_identity = Some(Identity::of(&group)?);
                let group = job.group.insert(group);
                job.record.put(&job.directory, true)?;
                write(group, "pids.max", &config.limits.max_processes.to_string())?;
                write(
                    group,
                    "memory.max",
                    &config.limits.max_memory_bytes.to_string(),
                )?;
                if preflight.swap_control
                    && let Some(mut swap_max) = control_optional(group, "memory.swap.max", true)?
                {
                    swap_max.write_all(b"0").map_err(io)?;
                }
                write(group, "memory.oom.group", "1")?;
                write(
                    group,
                    "cpu.max",
                    &format!("{} 100000", config.limits.cpu_percent * 1000),
                )?;
                write(group, "cgroup.max.depth", "0")?;
                write(group, "cgroup.max.descendants", "0")?;
                Ok(())
            })();
            if let Err(error) = setup {
                if let Some(group) = job.group.take() {
                    let verified = Identity::of(&group).and_then(|id| {
                        child(&job.root, &job.record.name).and_then(|c| id.verify(&c))
                    });
                    drop(group);
                    if verified.is_ok()
                        && remove(&job.root, &job.record.name).is_ok()
                        && erase_record(&job.directory).is_ok()
                    {
                        job.finished = true;
                    }
                }
                return Err(error);
            }
            Ok(job)
        }
    }

    pub struct CgroupJob {
        directory: PathBuf,
        record: Record,
        root: File,
        group: Option<File>,
        _active: JournalLease,
        owner: u32,
        finished: bool,
    }

    impl CgroupJob {
        pub fn configure(&self, command: &mut std::process::Command) -> Result<()> {
            if self.owner != std::process::id() || self.finished {
                return Err(failed("job is owned by another process or finished"));
            }
            let membership = control(
                self.group
                    .as_ref()
                    .ok_or_else(|| failed("job is not prepared"))?,
                "cgroup.procs",
                true,
            )?;
            // SAFETY: Runs between `fork` and `exec` in the child process and calls
            // only async-signal-safe `libc::write` on the live `O_CLOEXEC`
            // `cgroup.procs` descriptor with a static 1-byte buffer (`b"0"`), plus
            // non-allocating `io::Error::last_os_error()` / `from_raw_os_error()`.
            // `membership` remains owned by this closure in the parent until
            // `command` is dropped and closes on `exec` in the child.
            unsafe {
                command.pre_exec(move || {
                    loop {
                        let n = libc::write(membership.as_raw_fd(), b"0".as_ptr().cast(), 1);
                        if n == 1 {
                            return Ok(());
                        }
                        if n < 0 {
                            let error = std::io::Error::last_os_error();
                            if error.raw_os_error() == Some(libc::EINTR) {
                                continue;
                            }
                            return Err(error);
                        }
                        return Err(std::io::Error::from_raw_os_error(libc::EIO));
                    }
                });
            }
            Ok(())
        }

        pub fn request_stop(&self) -> Result<()> {
            if self.owner != std::process::id() || self.finished {
                return Err(failed("job is not owned by this process"));
            }
            write(
                self.group
                    .as_ref()
                    .ok_or_else(|| failed("job is not prepared"))?,
                "cgroup.kill",
                "1",
            )
        }

        pub fn finish_inner(&mut self) -> Result<()> {
            if self.owner != std::process::id() {
                return Err(failed("fork child does not own parent process tree"));
            }
            if self.finished {
                return Ok(());
            }
            let _transaction = lock(
                &self
                    .directory
                    .parent()
                    .ok_or_else(|| failed("missing journal parent"))?
                    .join("catalog.lock"),
            )?;
            let (root, group) = self.record.group()?;
            if let Some(group) = group {
                stop(&group)?;
                Identity::of(&group)?.verify(&child(&root, &self.record.name)?)?;
                remove(&root, &self.record.name)?;
            }
            erase_record(&self.directory)?;
            self.finished = true;
            Ok(())
        }
    }

    impl Drop for CgroupJob {
        fn drop(&mut self) {
            if self.owner != std::process::id() || self.finished {
                return;
            }
            if let Some(group) = &self.group {
                let _ = write(group, "cgroup.kill", "1");
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn control_name_rejects_traversal_and_optional_probe_handles_enoent_and_symlinks() {
            assert!(name(".").is_err());
            assert!(name("..").is_err());
            assert!(name("a/b").is_err());
            assert!(name("memory.swap.max").is_ok());

            let directory = tempfile::tempdir().unwrap();
            let dir_fd = File::open(directory.path()).unwrap();
            assert!(
                control_optional(&dir_fd, "memory.swap.max", true)
                    .unwrap()
                    .is_none()
            );
            let swap_path = directory.path().join("memory.swap.max");
            std::fs::write(&swap_path, "").unwrap();
            let mut handle = control_optional(&dir_fd, "memory.swap.max", true)
                .unwrap()
                .expect("existing control file must open");
            handle.write_all(b"0").unwrap();
            assert_eq!(std::fs::read_to_string(&swap_path).unwrap(), "0");

            let symlink_path = directory.path().join("cgroup.kill");
            std::os::unix::fs::symlink(&swap_path, &symlink_path).unwrap();
            assert!(control(&dir_fd, "cgroup.kill", true).is_err());
            assert!(control_optional(&dir_fd, "cgroup.kill", true).is_err());
        }
    }
}
