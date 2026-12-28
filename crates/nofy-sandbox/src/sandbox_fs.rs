//! Disposable Linux mount-namespace guest filesystem built inside the helper.
#[cfg(target_os = "linux")]
mod linux {
    use crate::fs_util;
    use crate::isolation;
    use crate::seccomp::{self, SeccompMode};
    use crate::types::{DirectoryAccess, GUEST_DIRECTORIES_ROOT, Result, RuntimeSpec, SandboxSpec};
    use std::{
        collections::BTreeSet,
        ffi::CString,
        fs::File,
        os::{
            fd::AsRawFd,
            unix::{
                ffi::OsStrExt,
                fs::{FileTypeExt, MetadataExt},
            },
        },
        path::{Path, PathBuf},
    };

    pub fn lease(spec: &SandboxSpec) -> Result<File> {
        spec.validate()?;
        fs_util::shared_lease_file(&spec.private_root.join("loader/lifecycle/lease.lock"))
    }

    pub fn apply(spec: &SandboxSpec) -> std::result::Result<(), Box<dyn std::error::Error>> {
        apply_session(spec, false, false)
    }

    pub fn apply_session(
        spec: &SandboxSpec,
        terminal: bool,
        network: bool,
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        use landlock::{
            ABI, Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset,
            RulesetAttr, RulesetCreatedAttr, RulesetStatus,
        };
        spec.validate()?;
        if std::fs::canonicalize(&spec.root)? != spec.root
            || std::fs::read_dir(&spec.root)?.next().is_some()
        {
            return Err("guest root is not canonical and empty".into());
        }
        let mut directories = Vec::new();
        for (alias, grant) in &spec.directories {
            directories.push((alias, grant, grant.open(&spec.private_root)?));
        }
        let mut local = Vec::new();
        let mut executable = Vec::new();
        let image = match &spec.runtime {
            RuntimeSpec::Image {
                path,
                executable_files,
            } => {
                executable.extend(executable_files.iter().map(|p| Path::new("/").join(p)));
                Some((path, pinned(path)?))
            }
            RuntimeSpec::Local { paths } => {
                for path in paths {
                    local.push((path, path.open(&spec.private_root)?));
                    if path.execute {
                        executable.push(path.path.clone());
                    }
                }
                None
            }
        };
        let artifact = pinned(&spec.artifact)?;
        mount(
            None,
            Path::new("/"),
            None,
            libc::MS_REC | libc::MS_PRIVATE,
            None,
        )?;
        mount(
            Some("tmpfs"),
            &spec.root,
            Some("tmpfs"),
            libc::MS_NOSUID | libc::MS_NODEV,
            Some("size=8388608,nr_inodes=4096,mode=0755"),
        )?;
        let mut entries = 0usize;
        if let Some((path, image)) = &image {
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                entries += 1;
                let name = entry.file_name();
                let name = name.to_str().ok_or("non-UTF8 image root")?;
                if entries > 4096 || matches!(name, "nofy" | "tmp" | "proc" | "sys" | "dev" | "run")
                {
                    return Err("invalid image guest layout".into());
                }
                let source = relative_file(image, name)?;
                bind(&source, &spec.root.join(name), true, false)?;
            }
        }
        std::fs::create_dir_all(
            spec.root
                .join(GUEST_DIRECTORIES_ROOT.trim_start_matches('/')),
        )?;
        bind(&artifact, &spec.root.join("nofy/artifact"), true, true)?;
        let scratch = spec.root.join("nofy/scratch");
        std::fs::create_dir(&scratch)?;
        mount(
            Some("tmpfs"),
            &scratch,
            Some("tmpfs"),
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            Some("size=67108864,nr_inodes=4096,mode=0700"),
        )?;
        std::fs::create_dir(spec.root.join("tmp"))?;
        let temp = pinned(&scratch)?;
        bind(&temp, &spec.root.join("tmp"), false, true)?;
        for (path, file) in &local {
            bind_mount(
                file,
                &spec.root.join(path.path.strip_prefix("/")?),
                true,
                !path.execute,
                true,
            )
            .map_err(|error| {
                format!(
                    "local dependency mount {} failed: {error}",
                    path.path.display()
                )
            })?;
        }
        for (alias, grant, fd) in &directories {
            use std::os::fd::AsFd;
            let source = File::from(fd.as_fd().try_clone_to_owned()?);
            let guest = Path::new(GUEST_DIRECTORIES_ROOT).join(alias);
            let read_only = matches!(grant.access, DirectoryAccess::ReadOnly);
            let noexec = !matches!(grant.access, DirectoryAccess::ReadWriteExecute);
            let target = spec.root.join(guest.strip_prefix("/")?);
            bind(&source, &target, read_only, noexec)?;
            if !read_only {
                protect_mandatory_paths(&source, &target)?;
            }
            if !noexec {
                executable.push(guest);
            }
        }
        std::fs::create_dir(spec.root.join("dev"))?;
        let null = File::open("/dev/null")?;
        let meta = null.metadata()?;
        if !meta.file_type().is_char_device()
            || libc::major(meta.rdev()) != 1
            || libc::minor(meta.rdev()) != 3
        {
            return Err("unexpected null device".into());
        }
        let null_target = spec.root.join("dev/null");
        File::create(&null_target)?;
        mount(
            Some(&fd_path(&null)),
            &null_target,
            None,
            libc::MS_BIND,
            None,
        )?;
        attributes(&null_target, false, true, false)?;
        if terminal {
            use std::os::unix::fs::OpenOptionsExt;
            let tty = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
                .open("/dev/tty")?;
            let meta = tty.metadata()?;
            if !meta.file_type().is_char_device()
                || libc::major(meta.rdev()) != 5
                || libc::minor(meta.rdev()) != 0
            {
                return Err("unexpected controlling-terminal device".into());
            }
            let target = spec.root.join("dev/tty");
            File::create(&target)?;
            mount(Some(&fd_path(&tty)), &target, None, libc::MS_BIND, None)?;
            attributes(&target, false, true, false)?;
        }
        mount(
            None,
            &spec.root,
            None,
            libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV,
            None,
        )?;
        drop((directories, image, local, artifact, temp, null));
        pivot_root(&spec.root)?;
        isolation::drop_capabilities()?;
        let abi = ABI::V3;
        let mut rules = Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(abi))?
            .create()?;
        let read = AccessFs::ReadFile | AccessFs::ReadDir;
        rules = rules.add_rule(PathBeneath::new(PathFd::new("/")?, read))?;
        for path in executable {
            rules = rules.add_rule(PathBeneath::new(PathFd::new(path)?, AccessFs::Execute))?;
        }
        let write = read
            | AccessFs::WriteFile
            | AccessFs::Truncate
            | AccessFs::MakeReg
            | AccessFs::MakeDir
            | AccessFs::RemoveFile
            | AccessFs::RemoveDir
            | AccessFs::Refer
            | AccessFs::MakeSym;
        for path in ["/nofy/scratch", "/tmp"] {
            rules = rules.add_rule(PathBeneath::new(PathFd::new(path)?, write))?;
        }
        rules = rules.add_rule(PathBeneath::new(
            PathFd::new("/dev/null")?,
            AccessFs::ReadFile | AccessFs::WriteFile,
        ))?;
        if terminal {
            rules = rules.add_rule(PathBeneath::new(
                PathFd::new("/dev/tty")?,
                AccessFs::ReadFile | AccessFs::WriteFile,
            ))?;
        }
        for (alias, grant) in &spec.directories {
            if !matches!(grant.access, DirectoryAccess::ReadOnly) {
                rules = rules.add_rule(PathBeneath::new(
                    PathFd::new(Path::new(GUEST_DIRECTORIES_ROOT).join(alias))?,
                    write,
                ))?;
            }
        }
        if rules.restrict_self()?.ruleset != RulesetStatus::FullyEnforced {
            return Err("guest Landlock was not fully enforced".into());
        }
        seccomp::install(SeccompMode::ProcessTree {
            allow_loopback_tcp: network,
            allow_terminal_ioctl: terminal,
        })?;
        Ok(())
    }

    fn cpath(path: &Path) -> std::io::Result<CString> {
        CString::new(path.as_os_str().as_bytes()).map_err(|_| std::io::Error::other("NUL path"))
    }

    fn mount(
        source: Option<&str>,
        target: &Path,
        kind: Option<&str>,
        flags: libc::c_ulong,
        data: Option<&str>,
    ) -> std::io::Result<()> {
        let source = source.map(CString::new).transpose()?;
        let target = cpath(target)?;
        let kind = kind.map(CString::new).transpose()?;
        let data = data.map(CString::new).transpose()?;
        // SAFETY: `source`, `target`, `kind`, and `data` remain alive for the
        // entire `mount(2)` call; every non-null pointer is a valid NUL-terminated
        // C string. Invoked only inside this helper's private `CLONE_NEWNS`.
        if unsafe {
            libc::mount(
                source.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                target.as_ptr(),
                kind.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
                flags,
                data.as_ref()
                    .map_or(std::ptr::null(), |s| s.as_ptr().cast()),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn fd_path(file: &File) -> String {
        format!("/proc/self/fd/{}", file.as_raw_fd())
    }

    fn pinned(path: &Path) -> std::io::Result<File> {
        use std::os::unix::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        if std::fs::read_link(fd_path(&file))? != path || !file.metadata()?.is_dir() {
            return Err(std::io::Error::other("directory source changed"));
        }
        Ok(file)
    }

    fn relative_file(root: &File, name: &str) -> std::io::Result<File> {
        use std::os::fd::FromRawFd;
        if name.is_empty() || name.contains('/') || matches!(name, "." | "..") {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid image root entry name",
            ));
        }
        let name = CString::new(name)?;
        // SAFETY: `root` is a live owned directory descriptor and `name` is a
        // validated single-component NUL-terminated C string; `O_PATH | O_NOFOLLOW`
        // opens the entry without following symlinks and `O_CLOEXEC` prevents leaks.
        let fd = unsafe {
            libc::openat(
                root.as_raw_fd(),
                name.as_ptr(),
                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `fd` was just returned >= 0 by `openat` and has no other owner.
        let file = unsafe { File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        if !meta.is_dir() && !meta.is_file() {
            return Err(std::io::Error::other("invalid image root entry"));
        }
        Ok(file)
    }

    fn bind(source: &File, target: &Path, read_only: bool, noexec: bool) -> std::io::Result<()> {
        bind_mount(source, target, read_only, noexec, false)
    }

    fn bind_mount(
        source: &File,
        target: &Path,
        read_only: bool,
        noexec: bool,
        recursive: bool,
    ) -> std::io::Result<()> {
        let directory = source.metadata()?.is_dir();
        if directory {
            std::fs::create_dir_all(target)?;
        } else {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            File::create(target)?;
        }
        let flags = libc::MS_BIND
            | if recursive && directory {
                libc::MS_REC
            } else {
                0
            };
        mount(Some(&fd_path(source)), target, None, flags, None)?;
        attributes(target, read_only, noexec, true)
    }

    fn attributes(path: &Path, read_only: bool, noexec: bool, nodev: bool) -> std::io::Result<()> {
        #[repr(C)]
        struct Attr {
            set: u64,
            clear: u64,
            propagation: u64,
            userns: u64,
        }
        let attr = Attr {
            set: 2
                | if read_only { 1 } else { 0 }
                | if nodev { 4 } else { 0 }
                | if noexec { 8 } else { 0 },
            clear: 0,
            propagation: 0,
            userns: 0,
        };
        let path = cpath(path)?;
        // SAFETY: `Attr` is `#[repr(C)]` matching Linux UAPI `struct mount_attr`
        // (`MOUNT_ATTR_SIZE_VER0 == 32`), `path` is a NUL-terminated C string, and
        // `&attr` remains valid for `size_of::<Attr>()` bytes during the syscall.
        if unsafe {
            libc::syscall(
                libc::SYS_mount_setattr,
                libc::AT_FDCWD,
                path.as_ptr(),
                0x8000u32,
                &attr as *const Attr,
                std::mem::size_of::<Attr>(),
            )
        } != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn pivot_root(new_root: &Path) -> std::io::Result<()> {
        std::env::set_current_dir(new_root)?;
        let dot = CString::new(".")?;
        // SAFETY: `dot` is a valid NUL-terminated path inside this helper's private
        // mount namespace; `pivot_root(".", ".")` stacks the old root and `umount2`
        // immediately detaches it.
        if unsafe { libc::syscall(libc::SYS_pivot_root, dot.as_ptr(), dot.as_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `dot` is a valid NUL-terminated path; detaches the stacked old root.
        if unsafe { libc::umount2(dot.as_ptr(), libc::MNT_DETACH) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        std::env::set_current_dir("/")?;
        Ok(())
    }

    fn open_nofollow_optional(dir: &File, name: &str) -> std::io::Result<Option<File>> {
        use std::os::fd::FromRawFd;
        let name = CString::new(name)?;
        // SAFETY: `dir` is a valid open directory FD and `name` is a single
        // NUL-terminated component; O_PATH | O_NOFOLLOW never follows symlinks.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            let error = std::io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) {
                return Ok(None);
            }
            return Err(error);
        }
        // SAFETY: `fd` was just returned >= 0 by `openat` and is owned solely here.
        Ok(Some(unsafe { File::from_raw_fd(fd) }))
    }

    fn protect_mandatory_paths(source: &File, target: &Path) -> std::io::Result<()> {
        let mut pinned_ancestors = BTreeSet::<PathBuf>::new();
        let mut protected_files = BTreeSet::<PathBuf>::new();
        for relative in nofy_isolation::MANDATORY_PROTECTED {
            let components: Vec<&str> = relative.split('/').collect();
            let mut current: Option<File> = None;
            let mut missing = false;
            let mut current_rel = PathBuf::new();
            for (index, component) in components.iter().enumerate() {
                let parent = current.as_ref().unwrap_or(source);
                let Some(next) = open_nofollow_optional(parent, component)? else {
                    missing = true;
                    break;
                };
                let meta = next.metadata()?;
                if meta.file_type().is_symlink() {
                    return Err(std::io::Error::other(format!(
                        "mandatory protected path {relative} cannot be a symlink"
                    )));
                }
                current_rel.push(component);
                let is_last = index + 1 == components.len();
                if !is_last {
                    let ancestor_target = target.join(&current_rel);
                    if meta.is_file() {
                        if protected_files.insert(ancestor_target.clone()) {
                            let target_meta = std::fs::symlink_metadata(&ancestor_target)?;
                            if target_meta.file_type().is_symlink()
                                || target_meta.dev() != meta.dev()
                                || target_meta.ino() != meta.ino()
                            {
                                return Err(std::io::Error::other(format!(
                                    "mandatory protected ancestor {relative} changed before mount"
                                )));
                            }
                            mount(
                                Some(&fd_path(&next)),
                                &ancestor_target,
                                None,
                                libc::MS_BIND,
                                None,
                            )?;
                            attributes(&ancestor_target, true, true, true)?;
                        }
                        missing = true;
                        break;
                    }
                    if !meta.is_dir() {
                        missing = true;
                        break;
                    }
                    if pinned_ancestors.insert(ancestor_target.clone()) {
                        let target_meta = std::fs::symlink_metadata(&ancestor_target)?;
                        if target_meta.file_type().is_symlink()
                            || target_meta.dev() != meta.dev()
                            || target_meta.ino() != meta.ino()
                        {
                            return Err(std::io::Error::other(format!(
                                "mandatory protected ancestor {relative} changed before mount"
                            )));
                        }
                        mount(
                            Some(&fd_path(&next)),
                            &ancestor_target,
                            None,
                            libc::MS_BIND,
                            None,
                        )?;
                        attributes(&ancestor_target, false, true, true)?;
                    }
                }
                current = Some(next);
            }
            if missing {
                continue;
            }
            let Some(entry) = current else {
                continue;
            };
            let meta = entry.metadata()?;
            let is_dir = meta.is_dir();
            if !is_dir && !meta.is_file() {
                return Err(std::io::Error::other(format!(
                    "unsupported mandatory protected path type: {relative}"
                )));
            }
            let mut check = target.to_path_buf();
            for component in &components {
                check.push(component);
                if std::fs::symlink_metadata(&check)?.file_type().is_symlink() {
                    return Err(std::io::Error::other(format!(
                        "mandatory protected path {relative} changed to symlink"
                    )));
                }
            }
            let target_meta = std::fs::symlink_metadata(&check)?;
            if target_meta.dev() != meta.dev() || target_meta.ino() != meta.ino() {
                return Err(std::io::Error::other(format!(
                    "mandatory protected path {relative} changed before mount"
                )));
            }
            let flags = libc::MS_BIND | if is_dir { libc::MS_REC } else { 0 };
            mount(Some(&fd_path(&entry)), &check, None, flags, None)?;
            attributes(&check, true, true, true)?;
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub use linux::{apply, apply_session, lease};
