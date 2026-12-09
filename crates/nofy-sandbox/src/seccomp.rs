//! Single unified classic-BPF seccomp policy builder for both single-process
//! workers and mount/PID-namespace process trees.
//!
//! Installed exclusively inside disposable child processes (`nofy-proc-daemon`
//! isolation workers / namespace children), never in the resident host or
//! resident daemon process.

#[cfg(target_os = "linux")]
mod linux {
    use libc::{sock_filter, sock_fprog};
    use std::io;

    const DENY_EPERM: u32 = 0x00050000 | libc::EPERM as u32;
    const DENY_ENOSYS: u32 = 0x00050000 | libc::ENOSYS as u32;
    const ALLOW: u32 = 0x7fff0000;

    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: u32 = 0xc000003e;
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: u32 = 0xc00000b7;
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    const AUDIT_ARCH: u32 = 0;

    /// Seccomp profile selected for an isolated workload.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum SeccompMode {
        /// Strict single-process worker: forbids `clone`/`fork`/`socket`/signals,
        /// restricts `ioctl` to `FIOCLEX`, and shields an optional cache-lease FD.
        SingleProcess { lease_fd: Option<i32> },
        /// Multi-process namespace tree: allows non-namespace `clone`, read-only
        /// `prlimit64`, TTY `ioctl`s, and optionally loopback TCP `socket()`.
        ProcessTree {
            allow_loopback_tcp: bool,
            allow_terminal_ioctl: bool,
        },
    }

    fn stmt(code: u32, k: u32) -> sock_filter {
        sock_filter {
            code: code as u16,
            jt: 0,
            jf: 0,
            k,
        }
    }

    fn jump_eq(k: u32, jt: u8, jf: u8) -> sock_filter {
        sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
            jt,
            jf,
            k,
        }
    }

    fn jump_set(k: u32, jt: u8, jf: u8) -> sock_filter {
        sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16,
            jt,
            jf,
            k,
        }
    }

    fn jump_gt(k: u32, jt: u8, jf: u8) -> sock_filter {
        sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JGT | libc::BPF_K) as u16,
            jt,
            jf,
            k,
        }
    }

    /// Syscalls denied unconditionally in BOTH single-process and process-tree modes.
    fn common_denied_syscalls() -> Vec<libc::c_long> {
        let mut denied = vec![
            libc::SYS_socketpair,
            libc::SYS_unshare,
            libc::SYS_setns,
            libc::SYS_mount,
            libc::SYS_umount2,
            libc::SYS_chroot,
            libc::SYS_pivot_root,
            libc::SYS_ptrace,
            libc::SYS_process_vm_readv,
            libc::SYS_process_vm_writev,
            libc::SYS_prctl,
            libc::SYS_seccomp,
            libc::SYS_capset,
            libc::SYS_setrlimit,
            libc::SYS_open_by_handle_at,
            libc::SYS_name_to_handle_at,
            libc::SYS_mknodat,
            libc::SYS_bpf,
            libc::SYS_perf_event_open,
            libc::SYS_add_key,
            libc::SYS_request_key,
            libc::SYS_keyctl,
            libc::SYS_shmget,
            libc::SYS_shmat,
            libc::SYS_shmdt,
            libc::SYS_shmctl,
            libc::SYS_msgget,
            libc::SYS_msgsnd,
            libc::SYS_msgrcv,
            libc::SYS_msgctl,
            libc::SYS_semget,
            libc::SYS_semctl,
            libc::SYS_semop,
            libc::SYS_semtimedop,
            libc::SYS_mq_open,
            libc::SYS_mq_unlink,
            libc::SYS_mq_timedsend,
            libc::SYS_mq_timedreceive,
            libc::SYS_mq_notify,
            libc::SYS_mq_getsetattr,
            425, // io_uring_setup
            426, // io_uring_enter
            427, // io_uring_register
            428, // open_tree
            429, // move_mount
            430, // fsopen
            431, // fsconfig
            432, // fsmount
            433, // fspick
            442, // mount_setattr
            434, // pidfd_open
            438, // pidfd_getfd
            libc::SYS_fchmod,
            libc::SYS_fchmodat,
            452, // fchmodat2
            libc::SYS_setxattr,
            libc::SYS_lsetxattr,
            libc::SYS_fsetxattr,
            libc::SYS_removexattr,
            libc::SYS_lremovexattr,
            libc::SYS_fremovexattr,
            463, // setxattrat
            466, // removexattrat
            libc::SYS_fallocate,
            libc::SYS_userfaultfd,
        ];
        #[cfg(target_arch = "x86_64")]
        denied.extend([
            libc::SYS_chown,
            libc::SYS_lchown,
            libc::SYS_mknod,
            libc::SYS_utime,
            libc::SYS_utimes,
            libc::SYS_futimesat,
        ]);
        denied
    }

    /// Build the classic BPF seccomp filter program for `mode`.
    pub fn build_filter(mode: SeccompMode) -> io::Result<Vec<sock_filter>> {
        if AUDIT_ARCH == 0 {
            return Err(io::Error::other("unsupported seccomp architecture"));
        }

        let mut filter = vec![
            stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 4),
            jump_eq(AUDIT_ARCH, 1, 0),
            stmt(libc::BPF_RET | libc::BPF_K, DENY_EPERM),
            stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0),
        ];

        #[cfg(target_arch = "x86_64")]
        filter.extend([
            jump_set(0x40000000, 0, 1),
            stmt(libc::BPF_RET | libc::BPF_K, DENY_EPERM),
        ]);

        let mut denied = common_denied_syscalls();

        match mode {
            SeccompMode::SingleProcess { lease_fd } => {
                if let Some(fd) = lease_fd {
                    #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]
                    let mut protected = vec![
                        (libc::SYS_close, 0u32),
                        (libc::SYS_dup, 0),
                        (libc::SYS_fcntl, 0),
                        (libc::SYS_flock, 0),
                        (libc::SYS_ioctl, 0),
                        (libc::SYS_dup3, 0),
                        (libc::SYS_dup3, 1),
                    ];
                    #[cfg(target_arch = "x86_64")]
                    protected.extend([(libc::SYS_dup2, 0), (libc::SYS_dup2, 1)]);
                    for (syscall, argument) in protected {
                        filter.extend([
                            jump_eq(syscall as u32, 0, 4),
                            stmt(
                                libc::BPF_LD | libc::BPF_W | libc::BPF_ABS,
                                16 + 8 * argument,
                            ),
                            jump_eq(fd as u32, 0, 1),
                            stmt(libc::BPF_RET | libc::BPF_K, DENY_EPERM),
                            stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0),
                        ]);
                    }
                    // close_range can close or set CLOEXEC on the protected descriptor.
                    filter.extend([
                        jump_eq(436, 0, 1),
                        stmt(libc::BPF_RET | libc::BPF_K, DENY_EPERM),
                    ]);
                }

                // Permit only FD-local FIOCLEX with zero high bits.
                filter.extend([
                    jump_eq(libc::SYS_ioctl as u32, 0, 7),
                    stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 28),
                    jump_eq(0, 1, 0),
                    stmt(libc::BPF_RET | libc::BPF_K, DENY_EPERM),
                    stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 24),
                    jump_eq(libc::FIOCLEX as u32, 1, 0),
                    stmt(libc::BPF_RET | libc::BPF_K, DENY_EPERM),
                    stmt(libc::BPF_RET | libc::BPF_K, ALLOW),
                ]);

                denied.extend([
                    libc::SYS_socket,
                    libc::SYS_clone,
                    435, // clone3
                    libc::SYS_setsid,
                    libc::SYS_setpgid,
                    libc::SYS_kill,
                    libc::SYS_tkill,
                    libc::SYS_tgkill,
                    libc::SYS_rt_sigqueueinfo,
                    libc::SYS_rt_tgsigqueueinfo,
                    424, // pidfd_send_signal
                    libc::SYS_setpriority,
                    libc::SYS_fchown,
                    libc::SYS_fchownat,
                    libc::SYS_utimensat,
                    libc::SYS_prlimit64,
                ]);
                #[cfg(target_arch = "x86_64")]
                denied.extend([libc::SYS_fork, libc::SYS_vfork, libc::SYS_chmod]);
            }
            SeccompMode::ProcessTree {
                allow_loopback_tcp,
                allow_terminal_ioctl,
            } => {
                // clone3 takes an opaque pointer; return ENOSYS so libc falls back to clone.
                filter.extend([
                    jump_eq(435, 0, 1),
                    stmt(libc::BPF_RET | libc::BPF_K, DENY_ENOSYS),
                ]);

                let namespace_flags = (libc::CLONE_NEWNS
                    | libc::CLONE_NEWCGROUP
                    | libc::CLONE_NEWUTS
                    | libc::CLONE_NEWIPC
                    | libc::CLONE_NEWUSER
                    | libc::CLONE_NEWPID
                    | libc::CLONE_NEWNET
                    | libc::CLONE_PARENT) as u32;
                filter.extend([
                    jump_eq(libc::SYS_clone as u32, 0, 7),
                    stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 20),
                    jump_eq(0, 1, 0),
                    stmt(libc::BPF_RET | libc::BPF_K, DENY_EPERM),
                    stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 16),
                    jump_set(namespace_flags, 0, 1),
                    stmt(libc::BPF_RET | libc::BPF_K, DENY_EPERM),
                    stmt(libc::BPF_RET | libc::BPF_K, ALLOW),
                ]);

                // Permit read-only prlimit64 queries (`new_limit == NULL`), deny mutation.
                filter.extend([
                    jump_eq(libc::SYS_prlimit64 as u32, 0, 7),
                    stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 32),
                    jump_eq(0, 1, 0),
                    stmt(libc::BPF_RET | libc::BPF_K, DENY_EPERM),
                    stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 36),
                    jump_eq(0, 1, 0),
                    stmt(libc::BPF_RET | libc::BPF_K, DENY_EPERM),
                    stmt(libc::BPF_RET | libc::BPF_K, ALLOW),
                ]);

                // Allow FIOCLEX, FIONBIO, and safe TTY ioctls (TIOCSTI/TIOCSCTTY stay denied).
                let ioctl_start = filter.len();
                filter.extend([
                    jump_eq(libc::SYS_ioctl as u32, 0, 0),
                    stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 24),
                    jump_eq(libc::FIOCLEX as u32, 0, 0),
                    jump_eq(libc::FIONBIO as u32, 0, 0),
                ]);
                if !allow_terminal_ioctl {
                    filter.extend([
                        stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 16),
                        jump_gt(2, 0, 1),
                        stmt(libc::BPF_RET | libc::BPF_K, DENY_EPERM),
                    ]);
                }
                filter.push(stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 24));
                for request in [
                    libc::TCGETS,
                    libc::TCSETS,
                    libc::TCSETSW,
                    libc::TCSETSF,
                    libc::TIOCGWINSZ,
                    libc::TIOCSWINSZ,
                    libc::TIOCGPGRP,
                    libc::TIOCSPGRP,
                    libc::TCFLSH,
                    libc::TCSBRK,
                    libc::TCGETS2,
                    libc::TCSETS2,
                    libc::TCSETSW2,
                    libc::TCSETSF2,
                ] {
                    filter.extend([
                        jump_eq(request as u32, 0, 1),
                        stmt(libc::BPF_RET | libc::BPF_K, ALLOW),
                    ]);
                }
                filter.push(stmt(libc::BPF_RET | libc::BPF_K, DENY_EPERM));
                let allow_idx = filter.len();
                filter.push(stmt(libc::BPF_RET | libc::BPF_K, ALLOW));
                let jf = u8::try_from(filter.len() - ioctl_start - 1)
                    .map_err(|_| io::Error::other("ioctl seccomp jump overflow"))?;
                let start_insn = filter
                    .get_mut(ioctl_start)
                    .ok_or_else(|| io::Error::other("ioctl seccomp start instruction missing"))?;
                start_insn.jf = jf;
                for idx in [ioctl_start + 2, ioctl_start + 3] {
                    let jt = u8::try_from(allow_idx - idx - 1)
                        .map_err(|_| io::Error::other("ioctl seccomp allow jump overflow"))?;
                    let insn = filter.get_mut(idx).ok_or_else(|| {
                        io::Error::other("ioctl seccomp allow instruction missing")
                    })?;
                    insn.jt = jt;
                }

                denied.push(libc::SYS_memfd_create);
                if allow_loopback_tcp {
                    // Only TCP-family sockets inside the private loopback-only netns.
                    filter.extend([
                        jump_eq(libc::SYS_socket as u32, 0, 8),
                        stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 16),
                        jump_eq(libc::AF_INET as u32, 1, 0),
                        jump_eq(libc::AF_INET6 as u32, 0, 4),
                        stmt(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 24),
                        stmt(
                            libc::BPF_ALU | libc::BPF_AND | libc::BPF_K,
                            !(libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK) as u32,
                        ),
                        jump_eq(libc::SOCK_STREAM as u32, 0, 1),
                        stmt(libc::BPF_RET | libc::BPF_K, ALLOW),
                        stmt(libc::BPF_RET | libc::BPF_K, DENY_EPERM),
                    ]);
                } else {
                    denied.push(libc::SYS_socket);
                }
            }
        }

        for syscall in denied {
            filter.extend([
                jump_eq(syscall as u32, 0, 1),
                stmt(libc::BPF_RET | libc::BPF_K, DENY_EPERM),
            ]);
        }
        filter.push(stmt(libc::BPF_RET | libc::BPF_K, ALLOW));

        // Verify the length fits in `sock_fprog.len` (`u16`).
        let _ = u16::try_from(filter.len())
            .map_err(|_| io::Error::other("seccomp filter exceeds BPF instruction limit"))?;
        Ok(filter)
    }

    /// Install the unified seccomp filter (plus process-tree rlimits when in
    /// `ProcessTree` mode) into the current disposable single-threaded helper.
    pub fn install(mode: SeccompMode) -> io::Result<()> {
        let mut filter = build_filter(mode)?;
        let filter_len = u16::try_from(filter.len())
            .map_err(|_| io::Error::other("seccomp filter exceeds BPF instruction limit"))?;
        let program = sock_fprog {
            len: filter_len,
            filter: filter.as_mut_ptr(),
        };
        if matches!(mode, SeccompMode::ProcessTree { .. }) {
            for (resource, value) in [
                (libc::RLIMIT_CORE, 0),
                (libc::RLIMIT_FSIZE, 8 * 1024 * 1024),
                (libc::RLIMIT_NOFILE, 128),
            ] {
                let limit = libc::rlimit {
                    rlim_cur: value,
                    rlim_max: value,
                };
                // SAFETY: `&limit` is a valid initialized `libc::rlimit` struct for
                // the duration of `setrlimit`, lowering resource limits exclusively on
                // this disposable single-threaded guest helper before `exec`.
                if unsafe { libc::setrlimit(resource, &limit) } != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
        }
        // SAFETY: Single-threaded disposable helper; passing all five ABI
        // arguments sets `PR_SET_NO_NEW_PRIVS` so unprivileged seccomp installation
        // succeeds below without modifying any pointer arguments.
        if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `filter` stays live and unmodified while the kernel copies the
        // `program.len` classic BPF instructions, `NO_NEW_PRIVS` is already set,
        // and all five ABI arguments are supplied.
        if unsafe {
            libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER as libc::c_ulong,
                &program as *const sock_fprog,
                0 as libc::c_ulong,
                0 as libc::c_ulong,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn unified_builder_produces_valid_bpf_programs_for_all_modes() {
            let single = build_filter(SeccompMode::SingleProcess { lease_fd: Some(5) }).unwrap();
            let tree_denied = build_filter(SeccompMode::ProcessTree {
                allow_loopback_tcp: false,
                allow_terminal_ioctl: false,
            })
            .unwrap();
            let tree_net_tty = build_filter(SeccompMode::ProcessTree {
                allow_loopback_tcp: true,
                allow_terminal_ioctl: true,
            })
            .unwrap();

            assert!(single.len() > 20);
            assert!(tree_denied.len() > 20);
            assert!(tree_net_tty.len() > 20);
            assert_eq!(single.last().unwrap().k, ALLOW);
            assert_eq!(tree_denied.last().unwrap().k, ALLOW);
            assert_eq!(tree_net_tty.last().unwrap().k, ALLOW);
            // Single-process protects close_range(436) when lease_fd is set.
            assert!(single.iter().any(|ins| ins.k == 436));
            // Process-tree returns ENOSYS for clone3(435).
            assert!(tree_denied.iter().any(|ins| ins.k == DENY_ENOSYS));
            assert!(tree_net_tty.iter().any(|ins| ins.k == libc::AF_INET as u32));
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux::{SeccompMode, build_filter, install};
