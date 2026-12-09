//! Single-process isolation worker entry (runs before Tokio starts in a fresh
//! `nofy-proc-daemon --isolate-worker` child process).
use crate::fs_util;
use crate::types::{DirectoryAccess, SingleProcessProfile};
use std::path::Path;

pub const PROTOCOL: &str = "linux-single-process-v1";
pub const WORKER_ARG: &str = "--isolate-worker";
#[cfg(target_os = "linux")]
const PROFILE_FD_PREFIX: &str = "fd:";
#[cfg(target_os = "linux")]
const MAX_PROFILE_BYTES: usize = 65536;

/// Creates a read-only, sealed in-memory descriptor carrying the serialized
/// isolation profile, guaranteed to use a descriptor number >= 3 with
/// `O_CLOEXEC` set in the parent (avoiding reserved session handoff slots 198/199).
#[cfg(target_os = "linux")]
pub fn seal_profile_fd(wire: &[u8]) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::io::Write;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    if wire.len() > MAX_PROFILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "oversized isolation profile",
        ));
    }
    let name = std::ffi::CString::new("nofy-isolation-profile")
        .map_err(|_| std::io::Error::other("invalid memfd name"))?;
    // SAFETY: `name` is a valid NUL-terminated C string; memfd_create allocates
    // a fresh anonymous in-memory file descriptor owned exclusively by us.
    let raw = unsafe {
        libc::syscall(
            libc::SYS_memfd_create,
            name.as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let raw_fd =
        i32::try_from(raw).map_err(|_| std::io::Error::other("memfd descriptor out of range"))?;
    // SAFETY: `raw_fd` is a newly created descriptor >= 0 from `memfd_create`
    // and fits in `i32`; ownership transfers exclusively to `File`.
    let mut memfd = unsafe { std::fs::File::from_raw_fd(raw_fd) };
    memfd.write_all(wire)?;
    // SAFETY: `memfd` is a valid seekable regular descriptor owned by this scope.
    if unsafe { libc::lseek(memfd.as_raw_fd(), 0, libc::SEEK_SET) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    // SAFETY: `memfd` was created with `MFD_ALLOW_SEALING` and has no mappings.
    if unsafe { libc::fcntl(memfd.as_raw_fd(), libc::F_ADD_SEALS, seals) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let proc_path = format!("/proc/self/fd/{}", memfd.as_raw_fd());
    let c_path = std::ffi::CString::new(proc_path)
        .map_err(|_| std::io::Error::other("invalid proc fd path"))?;
    // SAFETY: `c_path` is a valid NUL-terminated path referencing our sealed
    // memfd; opening with O_RDONLY | O_CLOEXEC yields an independent read-only handle.
    let ro_raw = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if ro_raw < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `ro_raw` is a valid newly opened file descriptor >= 0.
    let mut current = unsafe { OwnedFd::from_raw_fd(ro_raw) };
    drop(memfd);
    while matches!(current.as_raw_fd(), 0..=2 | 198 | 199) {
        let min_fd = if current.as_raw_fd() < 3 { 3 } else { 200 };
        // SAFETY: `current` is a valid open descriptor; duplicating avoids
        // stdio (0, 1, 2) and reserved session handoff slots (198, 199)
        // while keeping CLOEXEC set in the parent.
        let high = unsafe { libc::fcntl(current.as_raw_fd(), libc::F_DUPFD_CLOEXEC, min_fd) };
        if high < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `high` is a newly duplicated valid file descriptor >= `min_fd`.
        current = unsafe { OwnedFd::from_raw_fd(high) };
    }
    Ok(current)
}

/// Attaches a serialized isolation profile to `command` via an inherited
/// read-only sealed descriptor instead of exposing it on `argv`.
#[cfg(target_os = "linux")]
pub fn attach_profile_fd(
    command: &mut std::process::Command,
    wire: &[u8],
) -> std::io::Result<std::ffi::OsString> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let fd = seal_profile_fd(wire)?;
    let raw = fd.as_raw_fd();
    // SAFETY: Runs between fork and exec in the child process; invokes only
    // async-signal-safe `fcntl` and `lseek` on the inherited descriptor.
    // `fd` stays owned by the closure until `command` is dropped in the parent.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_SET) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(std::ffi::OsString::from(format!(
        "{PROFILE_FD_PREFIX}{raw}"
    )))
}

#[cfg(target_os = "linux")]
pub fn read_profile_fd<T: serde::de::DeserializeOwned>(
    arg: &std::ffi::OsStr,
) -> std::result::Result<T, Box<dyn std::error::Error>> {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    use std::os::unix::fs::FileTypeExt;
    let spec = arg.to_str().ok_or("invalid profile encoding")?;
    let raw = spec
        .strip_prefix(PROFILE_FD_PREFIX)
        .ok_or("isolation profile must be passed via read-only descriptor")?;
    let fd: i32 = raw
        .parse()
        .map_err(|_| "invalid profile descriptor number")?;
    if fd < 3 {
        return Err("invalid profile descriptor number".into());
    }
    // SAFETY: Querying file status flags on a validated descriptor number >= 3
    // before taking ownership verifies it is open and read-only.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if (flags & libc::O_ACCMODE) != libc::O_RDONLY {
        // SAFETY: `fd` was just verified open above; close before rejecting.
        unsafe {
            libc::close(fd);
        }
        return Err("isolation profile descriptor must be read-only".into());
    }
    // SAFETY: `fd` is an open inherited read-only descriptor >= 3; wrapping in
    // `File` transfers exclusive ownership so it closes on drop before `apply()`.
    let file = unsafe { std::fs::File::from_raw_fd(fd) };
    let file_type = file.metadata()?.file_type();
    if !file_type.is_file() && !file_type.is_fifo() {
        return Err("invalid isolation profile descriptor type".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_PROFILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_PROFILE_BYTES {
        bytes.fill(0);
        return Err("oversized isolation profile".into());
    }
    let parsed = serde_json::from_slice::<T>(&bytes);
    bytes.fill(0);
    Ok(parsed?)
}

#[cfg(target_os = "linux")]
fn read_profile_arg(
    arg: &std::ffi::OsStr,
) -> std::result::Result<SingleProcessProfile, Box<dyn std::error::Error>> {
    read_profile_fd(arg)
}

#[cfg(not(target_os = "linux"))]
fn read_profile_arg(
    _arg: &std::ffi::OsStr,
) -> std::result::Result<SingleProcessProfile, Box<dyn std::error::Error>> {
    Err("Linux confinement required".into())
}

/// Entry point for `nofy-proc-daemon --isolate-worker <fd:N> <program> [args...]`.
pub fn worker_entry() -> Option<i32> {
    let mut args = std::env::args_os();
    args.next();
    if args.next().as_deref() != Some(std::ffi::OsStr::new(WORKER_ARG)) {
        return None;
    }
    let failure_code = nofy_isolation::RUNNER_FAILURE_EXIT_CODE;
    let result = (|| -> std::result::Result<(), Box<dyn std::error::Error>> {
        let profile_arg = args.next().ok_or("missing isolation profile")?;
        let profile = read_profile_arg(&profile_arg)?;
        let program = args.next().ok_or("missing program")?;
        let arguments = args.collect::<Vec<_>>();
        let pin_scratch_cwd = program == "--probe";
        let _lease = apply(&profile, pin_scratch_cwd)?;
        if program == "--probe" {
            println!(
                "{{\"protocol\":\"nofy.isolation/v1\",\"filesystem\":\"landlock-abi3\",\"network\":\"denied\",\"processes\":\"denied\",\"enforced\":true}}"
            );
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            let error = std::process::Command::new(&program)
                .args(arguments)
                .env_clear()
                .envs(profile.environment)
                .exec();
            let hint = if error.kind() == std::io::ErrorKind::PermissionDenied {
                "; the program, its ELF interpreter and its shared libraries must each be under a path declared with execute=true"
            } else {
                ""
            };
            Err(format!(
                "cannot execute {}: {error}{hint}",
                program.to_string_lossy()
            )
            .into())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (program, arguments);
            Err("process isolation unsupported on this platform".into())
        }
    })();
    if let Err(error) = result {
        eprintln!("{}: {error}", nofy_isolation::RUNNER_FAILURE_MARKER);
        Some(failure_code)
    } else {
        Some(0)
    }
}

/// The Landlock ABI version this kernel offers, or `None` when missing/disabled.
#[cfg(target_os = "linux")]
pub fn landlock_abi() -> Option<u64> {
    // SAFETY: this version query passes no pointer and creates no ruleset.
    let version = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<u8>(),
            0usize,
            1u32,
        )
    };
    (version >= 0).then_some(version as u64)
}

#[cfg(not(target_os = "linux"))]
pub fn landlock_abi() -> Option<u64> {
    None
}

#[cfg(not(target_os = "linux"))]
fn apply(
    _profile: &SingleProcessProfile,
    _pin_scratch_cwd: bool,
) -> std::result::Result<Option<std::fs::File>, Box<dyn std::error::Error>> {
    Err("Linux confinement required".into())
}

#[cfg(target_os = "linux")]
fn apply(
    profile: &SingleProcessProfile,
    pin_scratch_cwd: bool,
) -> std::result::Result<Option<std::fs::File>, Box<dyn std::error::Error>> {
    use landlock::{
        ABI, Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
        RulesetCreatedAttr, RulesetStatus,
    };
    if profile.parent_pid == 0
        || !profile.scratch.is_absolute()
        || profile.scratch == Path::new("/")
        || profile.read_only.len() + profile.runtime_roots.len() + profile.local_paths.len() > 40
        || profile.scratch_files.len() > 16
        || profile.directories.len() > 8
        || !(1..=601).contains(&profile.cpu_seconds)
        || profile.environment.len() > 32
        || profile
            .environment
            .iter()
            .map(|(k, v)| k.len() + v.len())
            .sum::<usize>()
            > 32768
    {
        return Err("invalid confinement profile".into());
    }
    let scratch = std::fs::canonicalize(&profile.scratch)?;
    if !scratch.starts_with(&profile.private_root) || scratch == profile.private_root {
        return Err("invalid scratch boundary".into());
    }
    if pin_scratch_cwd {
        std::env::set_current_dir(&scratch)?;
    }
    // SAFETY: This is a single-threaded post-exec helper; `getppid` cannot
    // fail, and `prctl(PR_SET_PDEATHSIG, SIGKILL, 0, 0, 0)` passes all five
    // ABI arguments. Parent identity is checked on both sides to close the
    // parent-exit race.
    unsafe {
        if libc::getppid() as u32 != profile.parent_pid
            || libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGKILL as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            ) != 0
            || libc::getppid() as u32 != profile.parent_pid
        {
            return Err("module parent no longer owns helper".into());
        }
    }
    let lease = if let Some(path) = &profile.cache_lease {
        if *path != profile.private_root.join("loader/lifecycle/lease.lock") {
            return Err("invalid cache lease boundary".into());
        }
        Some(fs_util::shared_lease_file(path)?)
    } else {
        None
    };
    let abi = ABI::V3;
    let all = AccessFs::from_all(abi);
    let read_no_exec = AccessFs::ReadFile | AccessFs::ReadDir;
    let read_exec = read_no_exec | AccessFs::Execute;
    let mut rules = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(all)?
        .create()?;
    // W^X: scratch holds writable scratch_files, so it must never grant Execute.
    rules = rules.add_rule(PathBeneath::new(PathFd::new(&scratch)?, read_no_exec))?;
    for path in &profile.scratch_files {
        let path = std::fs::canonicalize(path)?;
        if !path.starts_with(&scratch) || !path.is_file() {
            return Err("invalid scratch file grant".into());
        }
        rules = rules.add_rule(PathBeneath::new(
            PathFd::new(&path)?,
            AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::Truncate,
        ))?;
    }
    for path in &profile.read_only {
        let path = std::fs::canonicalize(path)?;
        fs_util::check_protected_runtime_history(&profile.private_root, &path)?;
        if !path.is_absolute() || profile.private_root.starts_with(&path) {
            return Err("read grant exposes private kernel state".into());
        }
        let rights: landlock::BitFlags<AccessFs> = if path.is_file() {
            AccessFs::ReadFile.into()
        } else {
            read_no_exec
        };
        rules = rules.add_rule(PathBeneath::new(PathFd::new(&path)?, rights))?;
    }
    for path in &profile.runtime_roots {
        let path = std::fs::canonicalize(path)?;
        fs_util::check_protected_runtime_history(&profile.private_root, &path)?;
        if !path.is_absolute() || profile.private_root.starts_with(&path) {
            return Err("runtime root grant exposes private kernel state".into());
        }
        let rights = if path.is_file() {
            AccessFs::ReadFile | AccessFs::Execute
        } else {
            read_exec
        };
        rules = rules.add_rule(PathBeneath::new(PathFd::new(&path)?, rights))?;
    }
    for mount in &profile.local_paths {
        let file = mount.open(&profile.private_root)?;
        let read = AccessFs::ReadFile | AccessFs::ReadDir;
        let rights = if file.metadata()?.is_dir() {
            read
        } else {
            read & AccessFs::ReadFile
        };
        let rights = if mount.execute {
            rights | AccessFs::Execute
        } else {
            rights
        };
        rules = rules.add_rule(PathBeneath::new(file, rights))?;
    }
    for directory in &profile.directories {
        let descriptor = directory.open(&profile.private_root)?;
        let read = AccessFs::ReadFile | AccessFs::ReadDir;
        let rights = match directory.access {
            DirectoryAccess::ReadWriteExecute => {
                return Err("executable directories require tree confinement".into());
            }
            DirectoryAccess::ReadOnly => read,
            DirectoryAccess::ReadWrite => {
                read | AccessFs::WriteFile
                    | AccessFs::Truncate
                    | AccessFs::MakeReg
                    | AccessFs::MakeDir
                    | AccessFs::RemoveFile
                    | AccessFs::RemoveDir
                    | AccessFs::Refer
            }
        };
        rules = rules.add_rule(PathBeneath::new(descriptor, rights))?;
    }
    let status = rules.restrict_self()?;
    if status.ruleset != RulesetStatus::FullyEnforced {
        return Err("filesystem isolation not fully enforced".into());
    }
    drop_capabilities()?;
    let limits = [
        (libc::RLIMIT_CORE, 0),
        (libc::RLIMIT_MSGQUEUE, 0),
        (libc::RLIMIT_AS, crate::confine::MEMORY_BYTES),
        (libc::RLIMIT_FSIZE, 8 * 1024 * 1024),
        (libc::RLIMIT_NOFILE, 64),
        (libc::RLIMIT_CPU, profile.cpu_seconds),
    ];
    for (resource, value) in limits {
        let limit = libc::rlimit {
            rlim_cur: value as libc::rlim_t,
            rlim_max: value as libc::rlim_t,
        };
        // SAFETY: a valid rlimit is applied only to the disposable helper.
        if unsafe { libc::setrlimit(resource, &limit) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    use std::os::fd::AsRawFd;
    let descriptor = lease.as_ref().map(AsRawFd::as_raw_fd);
    if let Some(fd) = descriptor {
        if !(3..64).contains(&fd) {
            return Err("invalid cache lease descriptor".into());
        }
        // SAFETY: single-threaded disposable helper, exact live descriptor.
        // It is protected by seccomp below before untrusted code can run.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
    }
    crate::seccomp::install(crate::seccomp::SeccompMode::SingleProcess {
        lease_fd: descriptor,
    })?;
    Ok(lease)
}

#[cfg(target_os = "linux")]
pub(crate) fn drop_capabilities() -> std::io::Result<()> {
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let header = Header {
        version: 0x20080522,
        pid: 0,
    };
    let data = [Data::default(); 2];
    // SECBIT_NOROOT/NO_SETUID_FIXUP/NO_CAP_AMBIENT_RAISE, each locked.
    const SECUREBITS: libc::c_ulong =
        (1 << 0) | (1 << 1) | (1 << 2) | (1 << 3) | (1 << 6) | (1 << 7);
    // SAFETY: Linux capability v3 structures match linux/capability.h. The
    // helper is disposable; no ambient or root-exec capability may survive.
    unsafe {
        if libc::geteuid() == 0 && libc::prctl(libc::PR_SET_SECUREBITS, SECUREBITS, 0, 0, 0) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::prctl(
            libc::PR_CAP_AMBIENT,
            libc::PR_CAP_AMBIENT_CLEAR_ALL,
            0,
            0,
            0,
        ) != 0
            || libc::syscall(libc::SYS_capset, &header as *const Header, data.as_ptr()) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::fd::{AsRawFd, IntoRawFd};
    use std::path::PathBuf;

    fn sample_profile() -> SingleProcessProfile {
        SingleProcessProfile {
            scratch: PathBuf::from("/tmp/nofy-test/scratch"),
            scratch_files: vec![],
            read_only: vec![],
            runtime_roots: vec![],
            local_paths: vec![],
            directories: vec![],
            private_root: PathBuf::from("/tmp/nofy-test"),
            parent_pid: std::process::id(),
            cpu_seconds: 5,
            environment: [("SECRET_KEY".into(), "secret-value".into())].into(),
            cache_lease: None,
        }
    }

    #[test]
    fn seal_profile_fd_returns_readonly_sealed_cloexec_descriptor() {
        let wire = serde_json::to_vec(&sample_profile()).unwrap();
        let fd = seal_profile_fd(&wire).unwrap();
        let raw = fd.as_raw_fd();
        assert!(raw >= 3);
        // SAFETY: Querying FD flags on live descriptor `raw`.
        let fd_flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        assert!(fd_flags >= 0 && (fd_flags & libc::FD_CLOEXEC) != 0);
        // SAFETY: Querying status flags on live descriptor `raw`.
        let status_flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
        assert_eq!(status_flags & libc::O_ACCMODE, libc::O_RDONLY);
        // SAFETY: Probing that writing to read-only sealed memfd fails.
        let written = unsafe { libc::write(raw, b"x".as_ptr().cast(), 1) };
        assert_eq!(written, -1);
        let oversized = vec![b'a'; MAX_PROFILE_BYTES + 1];
        assert!(seal_profile_fd(&oversized).is_err());
    }

    #[test]
    fn read_profile_arg_rejects_inline_json_and_bad_fds() {
        let profile = sample_profile();
        let wire = serde_json::to_string(&profile).unwrap();
        assert!(read_profile_arg(OsStr::new(&wire)).is_err());
        for bad in ["", "fd:", "fd:-1", "fd:0", "fd:1", "fd:2", "fd:abc"] {
            assert!(read_profile_arg(OsStr::new(bad)).is_err(), "{bad}");
        }
        let ro = seal_profile_fd(wire.as_bytes()).unwrap();
        let raw = ro.into_raw_fd();
        let parsed = read_profile_arg(OsStr::new(&format!("fd:{raw}"))).unwrap();
        assert_eq!(parsed.parent_pid, profile.parent_pid);
        assert_eq!(parsed.environment, profile.environment);
    }

    #[test]
    fn directory_grant_and_local_mount_pin_descriptors_and_reject_symlinks() {
        use crate::types::{DirectoryGrant, LocalMount};
        use std::os::{
            fd::AsFd,
            unix::fs::{MetadataExt, symlink},
        };
        let private = tempfile::tempdir().unwrap();
        let public = tempfile::tempdir().unwrap();
        let root = public.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let grant = DirectoryGrant {
            path: root.clone(),
            access: DirectoryAccess::ReadWrite,
        };
        let descriptor = grant.open(private.path()).unwrap();
        let file = std::fs::File::from(descriptor.as_fd().try_clone_to_owned().unwrap());
        let inode = file.metadata().unwrap().ino();
        std::fs::remove_dir(&root).unwrap();
        symlink(private.path(), &root).unwrap();
        assert!(grant.open(private.path()).is_err());
        assert_eq!(file.metadata().unwrap().ino(), inode);

        let dep = public.path().join("dep");
        let alias = public.path().join("alias");
        std::fs::write(&dep, b"v1").unwrap();
        symlink(&dep, &alias).unwrap();
        let mount = LocalMount {
            path: alias.clone(),
            execute: false,
        };
        let pinned = mount.open(private.path()).unwrap();
        let dep_ino = pinned.metadata().unwrap().ino();
        std::fs::remove_file(&alias).unwrap();
        symlink(private.path(), &alias).unwrap();
        assert!(mount.open(private.path()).is_err());
        assert_eq!(pinned.metadata().unwrap().ino(), dep_ino);
    }
}
