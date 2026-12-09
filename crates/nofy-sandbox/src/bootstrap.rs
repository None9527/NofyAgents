//! Trusted, single-threaded namespace init for `nofy-proc-daemon`.
//! Handles `--process-tree-bootstrap` and `--process-session-bootstrap`.
//! `PR_SET_PDEATHSIG(SIGKILL)` binds exclusively to the `nofy-proc-daemon` PID.

pub const TREE_BOOTSTRAP_ARG: &str = "--process-tree-bootstrap";
pub const SESSION_BOOTSTRAP_ARG: &str = "--process-session-bootstrap";

#[cfg(target_os = "linux")]
mod linux {
    use super::{SESSION_BOOTSTRAP_ARG, TREE_BOOTSTRAP_ARG};
    use crate::{
        isolation, network, sandbox_fs,
        types::{Bootstrap, SessionSetup},
    };
    use std::ffi::OsStr;

    fn session_handoff(setup: &SessionSetup) -> std::io::Result<()> {
        let mut byte = 0u8;
        let result = loop {
            // SAFETY: `setup.gate_fd` is validated to be the inherited handoff
            // pipe descriptor (198) installed by `io::gate()`, and `&mut byte`
            // is a valid 1-byte writable stack pointer for the 1-byte read.
            let n = unsafe { libc::read(setup.gate_fd, (&mut byte as *mut u8).cast(), 1) };
            if n == 1 && byte == 1 {
                break Ok(());
            }
            if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break Err(std::io::Error::other(
                "supervisor did not commit process handoff",
            ));
        };
        // SAFETY: `setup.gate_fd` is owned solely by this post-exec helper (no
        // Rust wrapper holds it) and is closed once on every exit path so it
        // cannot leak into the child process.
        unsafe {
            libc::close(setup.gate_fd);
        }
        result
    }

    fn session_apply(setup: &SessionSetup) -> std::io::Result<()> {
        if setup.network_fd.is_some() {
            // SAFETY: Defensively ensures the broker descriptor (`network::FD`,
            // 199) cannot survive into untrusted business code; no Rust owner
            // wraps raw FD 199 in this freshly forked child (EBADF if already
            // closed by PID 1 in `spawn_proxy` is harmless).
            unsafe {
                libc::close(network::FD);
            }
        }
        if setup.terminal {
            // SAFETY: This freshly forked child is not a process group leader;
            // `setsid` takes no pointers and detaches it into a new session.
            if unsafe { libc::setsid() } < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: FD 0 was connected to the PTY slave by `Terminal::configure`;
            // `TIOCSCTTY` takes an integer flag (`0` = do not steal) and sets
            // the controlling terminal for this new session leader.
            if unsafe { libc::ioctl(0, libc::TIOCSCTTY, 0) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        for (resource, value) in [
            (libc::RLIMIT_CPU, setup.limits.cpu_seconds),
            (libc::RLIMIT_AS, setup.limits.address_space_bytes),
        ] {
            let limit = libc::rlimit {
                rlim_cur: value,
                rlim_max: value,
            };
            // SAFETY: `&limit` is a valid initialized `libc::rlimit` struct for
            // the duration of `setrlimit`, restricting only this disposable
            // single-threaded guest child prior to `exec`.
            if unsafe { libc::setrlimit(resource, &limit) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Call before starting any threads, alongside the single-process worker entry.
    /// Failure is terminal: never dispatch a command without the namespaces.
    pub fn worker_entry() -> Option<i32> {
        let mut args = std::env::args_os();
        args.next();
        let mode = args.next()?;
        let is_session = if mode.as_os_str() == OsStr::new(TREE_BOOTSTRAP_ARG) {
            false
        } else if mode.as_os_str() == OsStr::new(SESSION_BOOTSTRAP_ARG) {
            true
        } else {
            return None;
        };
        let result = (|| -> std::result::Result<i32, Box<dyn std::error::Error>> {
            let wire_arg = args.next().ok_or("missing process-tree bootstrap")?;
            if args.next().is_some() {
                return Err("invalid process-tree bootstrap arguments".into());
            }
            let profile: Bootstrap = isolation::read_profile_fd(&wire_arg)?;
            profile.validate()?;
            if is_session && profile.session.is_none() {
                return Err("session bootstrap requires session handoff configuration".into());
            }
            if !is_session && profile.session.is_some() {
                return Err("tree bootstrap forbids session handoff configuration".into());
            }
            enter(profile)
        })();
        Some(match result {
            Ok(code) => code,
            Err(error) => {
                eprintln!(
                    "{}: process-tree bootstrap failed: {error}",
                    nofy_isolation::RUNNER_FAILURE_MARKER
                );
                nofy_isolation::RUNNER_FAILURE_EXIT_CODE
            }
        })
    }

    fn parent_death(parent: u32) -> std::io::Result<()> {
        // SAFETY: Runs in a fresh single-threaded post-exec helper; `getppid`
        // cannot fail, and `prctl(PR_SET_PDEATHSIG, SIGKILL, 0, 0, 0)` binds
        // exclusively to the `nofy-proc-daemon` parent PID (never Host).
        unsafe {
            if libc::getppid() as u32 != parent
                || libc::prctl(
                    libc::PR_SET_PDEATHSIG,
                    libc::SIGKILL as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                ) != 0
                || libc::getppid() as u32 != parent
            {
                return Err(std::io::Error::other(
                    "supervisor parent no longer owns helper",
                ));
            }
        }
        Ok(())
    }

    fn code(status: i32) -> i32 {
        if libc::WIFEXITED(status) {
            libc::WEXITSTATUS(status)
        } else if libc::WIFSIGNALED(status) {
            128 + libc::WTERMSIG(status)
        } else {
            nofy_isolation::RUNNER_FAILURE_EXIT_CODE
        }
    }

    fn wait(pid: libc::pid_t) -> std::io::Result<i32> {
        loop {
            let mut status = 0;
            // SAFETY: `pid` is a child owned by this helper and `&mut status` is a
            // valid aligned writable `c_int` out-pointer for the duration of `waitpid`.
            let result = unsafe { libc::waitpid(pid, &mut status, 0) };
            if result == pid {
                return Ok(code(status));
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    fn enter(profile: Bootstrap) -> std::result::Result<i32, Box<dyn std::error::Error>> {
        parent_death(profile.parent_pid)?;
        if let Some(session) = &profile.session {
            session_handoff(session)?;
        }
        let _lease = profile
            .sandbox
            .as_ref()
            .map(sandbox_fs::lease)
            .transpose()?;
        // SAFETY: Single-threaded disposable helper; restoring `SIG_DFL` ensures
        // children are waitable via `waitpid` even if parent ignored `SIGCHLD`.
        if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: `getuid` and `getgid` take no pointer arguments and always succeed.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        // SAFETY: Single-threaded disposable helper; passes all five ABI arguments
        // to disable privilege escalation before creating namespaces.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: Single-threaded helper (`CLONE_NEWUSER` requires no sibling threads).
        if unsafe { libc::unshare(libc::CLONE_NEWUSER) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        std::fs::write("/proc/self/setgroups", "deny")?;
        std::fs::write("/proc/self/uid_map", format!("0 {uid} 1"))?;
        std::fs::write("/proc/self/gid_map", format!("0 {gid} 1"))?;
        parent_death(profile.parent_pid)?;
        if profile.sandbox.is_some() {
            // SAFETY: Single-threaded helper inside its private user namespace with
            // uid/gid mapped; unsharing mount, net, and IPC namespaces.
            if unsafe { libc::unshare(libc::CLONE_NEWNS | libc::CLONE_NEWNET | libc::CLONE_NEWIPC) }
                != 0
            {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        if profile
            .session
            .as_ref()
            .is_some_and(|s| s.network_fd.is_some())
        {
            network::loopback()?;
        }
        // SAFETY: Marks the future PID 1 helper non-dumpable against guest ptrace.
        if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: Single-threaded helper; `CLONE_NEWPID` places the next `fork()`
        // child into a fresh PID namespace as PID 1.
        if unsafe { libc::unshare(libc::CLONE_NEWPID) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut life = [-1; 2];
        // SAFETY: `life` is a valid writable `[c_int; 2]` buffer as required by
        // `pipe2(2)`; `O_CLOEXEC` prevents either pipe end from leaking across exec.
        if unsafe { libc::pipe2(life.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: No Tokio runtime or background threads have been started in this
        // disposable helper (`worker_entry` runs before runtime init).
        let init = unsafe { libc::fork() };
        if init < 0 {
            let error = std::io::Error::last_os_error();
            // SAFETY: Both pipe descriptors were created by `pipe2` above and have
            // no other owner because `fork` failed.
            unsafe {
                libc::close(life[0]);
                libc::close(life[1]);
            }
            return Err(error.into());
        }
        if init == 0 {
            // SAFETY: `life[1]` is the write end inherited by this forked child.
            unsafe {
                libc::close(life[1]);
            }
            let result = init_main(&profile, life[0]);
            let code = match result {
                Ok(code) => code,
                Err(error) => {
                    eprintln!(
                        "{}: process-tree init failed: {error}",
                        nofy_isolation::RUNNER_FAILURE_MARKER
                    );
                    nofy_isolation::RUNNER_FAILURE_EXIT_CODE
                }
            };
            // SAFETY: Terminates the forked PID 1 child immediately without running
            // outer-helper destructors or flushing shared stdio buffers twice.
            unsafe {
                libc::_exit(code);
            }
        }
        // SAFETY: `life[0]` is the unused read end in the outer helper.
        unsafe {
            libc::close(life[0]);
        }
        let result = wait(init);
        // SAFETY: `life[1]` is uniquely owned by the outer helper and closed once
        // after `init` has been reaped.
        unsafe {
            libc::close(life[1]);
        }
        result.map_err(Into::into)
    }

    fn init_main(profile: &Bootstrap, lifeline: i32) -> std::io::Result<i32> {
        // SAFETY: `getpid` takes no pointers and verifies PID 1 in private PID ns.
        if unsafe { libc::getpid() } != 1 {
            return Err(std::io::Error::other("PID namespace init is not owned"));
        }
        // SAFETY: Single-threaded PID 1 helper; passes all five ABI arguments so
        // outer-helper death terminates this PID 1 (and all namespace descendants).
        if unsafe {
            libc::prctl(
                libc::PR_SET_PDEATHSIG,
                libc::SIGKILL as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            )
        } != 0
        {
            return Err(std::io::Error::other("PID namespace init is not owned"));
        }
        let mut event = libc::pollfd {
            fd: lifeline,
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: `&mut event` is a valid initialized 1-element `pollfd` array
            // for the live `lifeline` read FD; non-blocking poll detects outer exit.
            let result = unsafe { libc::poll(&mut event, 1, 0) };
            if result >= 0 {
                if result != 0 {
                    return Err(std::io::Error::other("outer helper already exited"));
                }
                break;
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        if let Some(config) = profile
            .session
            .as_ref()
            .and_then(|s| s.limits.network_proxy.as_ref())
        {
            network::spawn_proxy(config, lifeline)?;
        }
        // SAFETY: PID 1 remains strictly single-threaded (`spawn_proxy` forked a
        // separate process, not a thread).
        let child = unsafe { libc::fork() };
        if child < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if child == 0 {
            use std::os::unix::process::CommandExt;
            // SAFETY: `lifeline` is the open pipe read end inherited from PID 1.
            unsafe {
                libc::close(lifeline);
            }
            if let Some(session) = &profile.session
                && let Err(error) = session_apply(session)
            {
                eprintln!(
                    "{}: process session setup failed: {error}",
                    nofy_isolation::RUNNER_FAILURE_MARKER
                );
                // SAFETY: Aborts the forked child immediately on session setup failure.
                unsafe {
                    libc::_exit(nofy_isolation::RUNNER_FAILURE_EXIT_CODE);
                }
            }
            if let Some(sandbox) = &profile.sandbox {
                let terminal = profile.session.as_ref().is_some_and(|s| s.terminal);
                let network = profile
                    .session
                    .as_ref()
                    .is_some_and(|s| s.network_fd.is_some());
                let confinement = if profile.session.is_some() {
                    sandbox_fs::apply_session(sandbox, terminal, network)
                } else {
                    sandbox_fs::apply(sandbox)
                };
                if let Err(error) = confinement {
                    eprintln!(
                        "{}: required tree confinement failed: {error}",
                        nofy_isolation::RUNNER_FAILURE_MARKER
                    );
                    // SAFETY: Aborts the forked child immediately on confinement failure.
                    unsafe {
                        libc::_exit(nofy_isolation::RUNNER_FAILURE_EXIT_CODE);
                    }
                }
            }
            let error = std::process::Command::new(&profile.program)
                .args(&profile.arguments)
                .env_clear()
                .envs(&profile.environment)
                .current_dir(&profile.cwd)
                .exec();
            eprintln!("supervised command exec failed: {error}");
            // SAFETY: `exec()` only returns on error; `_exit(127)` terminates child.
            unsafe {
                libc::_exit(127);
            }
        }
        let result = loop {
            let mut status = 0;
            // SAFETY: `&mut status` is a valid aligned writable `c_int`; PID 1
            // reaps children and reparented orphans in its PID namespace.
            let reaped = unsafe { libc::waitpid(-1, &mut status, 0) };
            if reaped == child {
                break code(status);
            }
            if reaped >= 0 {
                continue;
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        };
        // SAFETY: Entry verified `getpid() == 1` inside a private `CLONE_NEWPID`
        // namespace, so `kill(-1, SIGKILL)` targets only remaining descendants.
        if unsafe { libc::kill(-1, libc::SIGKILL) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
        loop {
            // SAFETY: Passing `NULL` for `wstatus` is permitted by POSIX `waitpid(2)`.
            let result = unsafe { libc::waitpid(-1, std::ptr::null_mut(), 0) };
            if result >= 0 {
                continue;
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ECHILD) {
                break;
            }
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        Ok(result)
    }
}

#[cfg(target_os = "linux")]
pub use linux::worker_entry;

#[cfg(not(target_os = "linux"))]
pub fn worker_entry() -> Option<i32> {
    let mut args = std::env::args_os();
    args.next();
    let mode = args.next()?;
    if mode == TREE_BOOTSTRAP_ARG || mode == SESSION_BOOTSTRAP_ARG {
        eprintln!(
            "{}: isolation_unavailable: process-tree bootstrap requires Linux namespaces",
            nofy_isolation::RUNNER_FAILURE_MARKER
        );
        return Some(nofy_isolation::RUNNER_FAILURE_EXIT_CODE);
    }
    None
}
