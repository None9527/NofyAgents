//! Platform-native confinement backends and fail-closed admission gate.
//!
//! Backends:
//! - Linux: `LinuxLandlock` (Landlock ABI3 + seccomp + rlimits + PDEATHSIG)
//! - macOS: `MacosSeatbeltBackend` (`/usr/bin/sandbox-exec` with parameterized SBPL)
//! - Other platforms (including Windows): `nofy_isolation::Unsupported` fail-closed.
use crate::isolation;
use crate::types::{
    DirectoryAccess, ProcessSandboxConfig, ResolvedBackend, SandboxError, SingleProcessProfile,
};
use nofy_isolation::{
    Backend, Capabilities, Capability, Command, ConfinedCommand, Confinement, Filesystem, Level,
    Limits, MANDATORY_PROTECTED, Network, Probe, Processes, Registry,
};
#[cfg(not(target_os = "linux"))]
use std::sync::Arc;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    path::{Path, PathBuf},
};

/// Address-space ceiling applied to every single-process worker (`RLIMIT_AS`).
pub const MEMORY_BYTES: u64 = 512 * 1024 * 1024;

/// Whether the current platform supports the full Linux namespace/sandbox engine.
pub fn platform_supported() -> bool {
    cfg!(target_os = "linux")
}

/// Whether Linux cgroup v2 hierarchy is mounted on this host.
pub fn cgroup_v2_mounted() -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new("/sys/fs/cgroup/cgroup.controllers").is_file()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Whether `platform` matches the runtime image platform supported by this host.
pub fn supports_runtime_image_platform(platform: &str) -> bool {
    cfg!(target_os = "linux") && platform == format!("linux-{}", std::env::consts::ARCH)
}

/// Whether this host supports Linux x86-64 ELF runtime image capture fixtures.
pub fn supports_runtime_image_host() -> bool {
    cfg!(all(target_os = "linux", target_arch = "x86_64"))
}

/// Whether this host supports exclusive loader cache maintenance leases.
pub fn supports_cache_maintenance() -> bool {
    cfg!(target_os = "linux")
}

/// Translate a single-process worker profile into the platform-neutral [`Confinement`].
pub fn confinement(profile: &SingleProcessProfile) -> Confinement {
    let mut files = Filesystem::default();
    files.read_only.push(profile.scratch.clone());
    files.read_only.extend(profile.read_only.iter().cloned());
    for root in &profile.runtime_roots {
        files.read_only.push(root.clone());
        files.executable.push(root.clone());
    }
    files
        .read_write
        .extend(profile.scratch_files.iter().cloned());
    for mount in &profile.local_paths {
        files.read_only.push(mount.path.clone());
        if mount.execute {
            files.executable.push(mount.path.clone());
        }
    }
    for grant in &profile.directories {
        match grant.access {
            DirectoryAccess::ReadOnly => files.read_only.push(grant.path.clone()),
            DirectoryAccess::ReadWrite => files.read_write.push(grant.path.clone()),
            DirectoryAccess::ReadWriteExecute => {
                files.read_write.push(grant.path.clone());
                files.executable.push(grant.path.clone());
            }
        }
    }
    Confinement {
        filesystem: Some(files),
        network: Network::Denied,
        processes: Processes::Single,
        limits: Limits {
            cpu_seconds: Some(profile.cpu_seconds),
            memory_bytes: Some(MEMORY_BYTES),
            max_processes: None,
        },
        die_with_parent: true,
        accept_partial: Default::default(),
    }
}

/// [`confinement`] with [`Filesystem::protect_mandatory`] applied for backends
/// that enforce protected subpaths inside writable roots.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn protected_confinement(profile: &SingleProcessProfile) -> Confinement {
    let mut policy = confinement(profile);
    if let Some(files) = policy.filesystem.as_mut() {
        files.protect_mandatory();
    }
    policy
}

/// Admit a [`ProcessSandboxConfig`] through `nofy_isolation::admit` fail-closed.
pub fn admit_sandbox(
    config: &ProcessSandboxConfig,
) -> std::result::Result<(), nofy_isolation::Refusal> {
    let probe = match config.resolved_backend() {
        ResolvedBackend::SingleProcess => worker_probe(),
        ResolvedBackend::Cgroup | ResolvedBackend::Namespace => tree_probe(),
    };
    let policy = match config.resolved_backend() {
        ResolvedBackend::SingleProcess => Confinement {
            filesystem: Some(Filesystem::default()),
            network: Network::Denied,
            processes: Processes::Single,
            limits: Limits {
                cpu_seconds: Some(config.cpu_seconds),
                memory_bytes: Some(MEMORY_BYTES),
                max_processes: None,
            },
            die_with_parent: true,
            accept_partial: Default::default(),
        },
        ResolvedBackend::Cgroup => {
            let limits = config.limits.clone().unwrap_or_default();
            Confinement {
                filesystem: Some(Filesystem {
                    private_mounts: true,
                    protected: vec![PathBuf::from("/.git/hooks")],
                    ..Filesystem::default()
                }),
                network: Network::Denied,
                processes: Processes::Tree,
                limits: Limits {
                    cpu_seconds: Some(config.cpu_seconds),
                    memory_bytes: Some(limits.max_memory_bytes),
                    max_processes: Some(limits.max_processes),
                },
                die_with_parent: true,
                accept_partial: Default::default(),
            }
        }
        ResolvedBackend::Namespace => Confinement {
            filesystem: Some(Filesystem {
                private_mounts: true,
                protected: vec![PathBuf::from("/.git/hooks")],
                ..Filesystem::default()
            }),
            network: if config.network_proxy.is_some() {
                Network::LoopbackOnly
            } else {
                Network::Denied
            },
            processes: Processes::Tree,
            limits: Limits {
                cpu_seconds: Some(config.cpu_seconds),
                memory_bytes: Some(config.address_space_bytes),
                max_processes: None,
            },
            die_with_parent: true,
            accept_partial: Default::default(),
        },
    };
    nofy_isolation::admit(&probe, &policy)
}

/// Capabilities reported by Linux single-process Landlock ABI3 + seccomp.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn linux_landlock_probe(abi: Option<u64>) -> Probe {
    const NAME: &str = "linux-landlock";
    let mut probe = Probe::new(NAME, "linux", Capabilities::new());
    match abi {
        Some(version) if version >= 3 => {
            let enforced = [
                Capability::Filesystem,
                Capability::ExecuteAllowlist,
                Capability::NetworkDeny,
                Capability::ProcessSpawnDeny,
                Capability::DieWithParent,
                Capability::CpuLimit,
                Capability::MemoryLimit,
            ];
            probe.capabilities = enforced
                .into_iter()
                .fold(Capabilities::new(), |c, cap| c.with(cap, Level::Enforced));
            probe
                .note(
                    Capability::ProtectedPaths,
                    "Landlock cannot express an exception inside a granted root",
                )
                .note(
                    Capability::PrivateMounts,
                    "single-process confinement has no mount namespace",
                )
                .note(
                    Capability::NetworkLoopbackOnly,
                    "the network is denied outright, not narrowed",
                )
                .note(
                    Capability::TreeKill,
                    "one process, no descendants to collect",
                )
                .note(
                    Capability::ProcessCountLimit,
                    "starting a process is refused instead of counted",
                )
        }
        Some(version) => probe.note(
            Capability::Filesystem,
            &format!("Landlock ABI 3 is required, this kernel offers {version}"),
        ),
        None => probe.note(
            Capability::Filesystem,
            "Landlock is missing or switched off on this kernel",
        ),
    }
}

/// Capabilities reported by Linux namespace + mount + cgroup process-tree confinement.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn linux_tree_probe(abi: Option<u64>, cgroup_v2: bool) -> Probe {
    const NAME: &str = "linux-namespace-tree";
    let mut probe = Probe::new(NAME, "linux", Capabilities::new());
    match abi {
        Some(version) if version >= 3 => {
            let mut caps = [
                Capability::Filesystem,
                Capability::ProtectedPaths,
                Capability::ExecuteAllowlist,
                Capability::PrivateMounts,
                Capability::NetworkDeny,
                Capability::NetworkLoopbackOnly,
                Capability::TreeKill,
                Capability::DieWithParent,
                Capability::CpuLimit,
                Capability::MemoryLimit,
            ]
            .into_iter()
            .fold(Capabilities::new(), |c, cap| c.with(cap, Level::Enforced));
            if cgroup_v2 {
                caps = caps.with(Capability::ProcessCountLimit, Level::Enforced);
            } else {
                probe = probe.note(
                    Capability::ProcessCountLimit,
                    "cgroup v2 hierarchy is not mounted on this host",
                );
            }
            probe.capabilities = caps;
            probe.note(
                Capability::ProcessSpawnDeny,
                "process-tree confinement permits descendants inside the private PID namespace",
            )
        }
        Some(version) => probe.note(
            Capability::Filesystem,
            &format!("Landlock ABI 3 is required, this kernel offers {version}"),
        ),
        None => probe.note(
            Capability::Filesystem,
            "Landlock is missing or switched off on this kernel",
        ),
    }
}

/// Platform-native isolation backends registered for this host.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn platform_registry() -> Registry {
    #[cfg_attr(target_os = "linux", allow(unused_mut))]
    let mut registry = Registry::new();
    #[cfg(target_os = "macos")]
    {
        let _ = registry.register(Arc::new(seatbelt::MacosSeatbeltBackend::new()));
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = registry.register(Arc::new(nofy_isolation::Unsupported::new(
            nofy_isolation::current_platform(),
        )));
    }
    registry
}

/// Measured worker isolation probe for the current host.
pub fn worker_probe() -> Probe {
    #[cfg(target_os = "linux")]
    {
        linux_landlock_probe(isolation::landlock_abi())
    }
    #[cfg(not(target_os = "linux"))]
    {
        platform_registry()
            .select(None)
            .map(|backend| backend.probe())
            .unwrap_or_else(|_| {
                nofy_isolation::Unsupported::new(nofy_isolation::current_platform()).probe()
            })
    }
}

/// Measured process-tree isolation probe for the current host.
pub fn tree_probe() -> Probe {
    #[cfg(target_os = "linux")]
    {
        linux_tree_probe(isolation::landlock_abi(), cgroup_v2_mounted())
    }
    #[cfg(not(target_os = "linux"))]
    {
        worker_probe()
    }
}

/// [`worker_probe`] formatted in discovery JSON shape.
pub fn worker_isolation_report() -> serde_json::Value {
    let probe = worker_probe();
    let levels: serde_json::Map<String, serde_json::Value> = probe
        .capabilities
        .iter()
        .map(|(capability, level)| (capability.name().to_owned(), level.name().into()))
        .collect();
    let notes: serde_json::Map<String, serde_json::Value> = probe
        .notes
        .iter()
        .map(|(capability, note)| (capability.name().to_owned(), note.clone().into()))
        .collect();
    serde_json::json!({
        "backend": probe.backend,
        "platform": probe.platform,
        "capabilities": levels,
        "notes": notes,
    })
}

/// Linux single-process confinement backend.
#[cfg(target_os = "linux")]
pub struct LinuxLandlock {
    helper: PathBuf,
    profile: SingleProcessProfile,
    abi: Option<u64>,
}

#[cfg(target_os = "linux")]
impl LinuxLandlock {
    pub fn new(helper: PathBuf, profile: &SingleProcessProfile) -> Self {
        Self {
            helper,
            profile: profile.clone(),
            abi: isolation::landlock_abi(),
        }
    }
}

#[cfg(target_os = "linux")]
impl Backend for LinuxLandlock {
    fn name(&self) -> &'static str {
        "linux-landlock"
    }

    fn platform(&self) -> &'static str {
        "linux"
    }

    fn probe(&self) -> Probe {
        linux_landlock_probe(self.abi)
    }

    fn confine(
        &self,
        command: Command,
        _: &Confinement,
    ) -> std::result::Result<ConfinedCommand, nofy_isolation::Error> {
        let wire = serde_json::to_string(&self.profile)
            .map_err(|error| nofy_isolation::Error::Failed(error.to_string()))?;
        let mut args = vec![
            OsString::from(isolation::WORKER_ARG),
            OsString::from(wire),
            command.program.into_os_string(),
        ];
        args.extend(command.args);
        Ok(ConfinedCommand {
            backend: "linux-landlock".into(),
            program: self.helper.clone(),
            args,
            env: command.env,
            cwd: command.cwd,
        })
    }
}

/// Build a confined worker command through `nofy_isolation::launch_plan`.
pub fn worker_command(
    helper: PathBuf,
    profile: &SingleProcessProfile,
    program: impl Into<PathBuf>,
    args: Vec<OsString>,
    env: BTreeMap<OsString, OsString>,
    cwd: Option<PathBuf>,
) -> std::result::Result<ConfinedCommand, nofy_isolation::Error> {
    let command = Command {
        program: program.into(),
        args,
        env,
        cwd,
    };
    #[cfg(target_os = "linux")]
    {
        let policy = confinement(profile);
        let backend = LinuxLandlock::new(helper, profile);
        nofy_isolation::launch_plan(&backend, command, &policy)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = helper;
        let policy = protected_confinement(profile);
        let registry = platform_registry();
        match registry.select(None) {
            Ok(backend) => nofy_isolation::launch_plan(backend.as_ref(), command, &policy),
            Err(_) => {
                let backend = nofy_isolation::Unsupported::new(nofy_isolation::current_platform());
                nofy_isolation::launch_plan(&backend, command, &policy)
            }
        }
    }
}

pub fn tokio_command(confined: ConfinedCommand) -> tokio::process::Command {
    tokio::process::Command::from(std_command(confined))
}

pub fn std_command(
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))] mut confined: ConfinedCommand,
) -> std::process::Command {
    let mut command = std::process::Command::new(confined.program);
    #[cfg(target_os = "linux")]
    if confined.args.first().and_then(|s| s.to_str()) == Some(isolation::WORKER_ARG)
        && confined.args.len() >= 3
        && let Some(wire_arg) = confined.args.get_mut(1)
    {
        let mut wire = wire_arg.as_encoded_bytes().to_vec();
        match isolation::attach_profile_fd(&mut command, &wire) {
            Ok(token) => {
                *wire_arg = token;
            }
            Err(error) => {
                let code = error.raw_os_error().unwrap_or(libc::EIO);
                *wire_arg = OsString::from("fd:invalid");
                use std::os::unix::process::CommandExt;
                // SAFETY: Returns a constant OS error between fork and exec without
                // allocating, ensuring fail-closed refusal if profile FD setup fails.
                unsafe {
                    command.pre_exec(move || Err(std::io::Error::from_raw_os_error(code)));
                }
            }
        }
        wire.fill(0);
    }
    command.args(confined.args).env_clear().envs(confined.env);
    if let Some(cwd) = confined.cwd {
        command.current_dir(cwd);
    }
    command
}

pub fn unavailable(what: &str, error: nofy_isolation::Error) -> SandboxError {
    SandboxError::Unavailable(format!("{what}: {error}"))
}

/// macOS Seatbelt backend: pure SBPL compiler (tested on every OS) plus the
/// `/usr/bin/sandbox-exec` applier and honest capability probe.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub mod seatbelt {
    use super::*;

    pub const BACKEND_NAME: &str = "macos-seatbelt";
    pub const SANDBOX_EXEC_PATH: &str = "/usr/bin/sandbox-exec";
    /// XNU `fcntl` command `F_MAKECOMPRESSED` (can mutate via read-only fd).
    pub const F_MAKECOMPRESSED: u32 = 80;
    /// XNU `fcntl` command `F_TRANSFEREXTENTS` (can mutate via read-only fd).
    pub const F_TRANSFEREXTENTS: u32 = 110;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct SeatbeltPlan {
        pub profile: String,
        pub params: BTreeMap<String, String>,
        #[cfg_attr(not(test), allow(dead_code))]
        pub loopback_proxy_port: Option<u16>,
    }

    impl SeatbeltPlan {
        pub fn sandbox_exec_args(&self, command: &Command) -> Vec<OsString> {
            let mut args = Vec::with_capacity(3 + self.params.len() * 2 + 1 + command.args.len());
            args.push(OsString::from("-p"));
            args.push(OsString::from(&self.profile));
            for (key, value) in &self.params {
                args.push(OsString::from("-D"));
                args.push(OsString::from(format!("{key}={value}")));
            }
            args.push(OsString::from("--"));
            args.push(command.program.clone().into_os_string());
            args.extend(command.args.iter().cloned());
            args
        }
    }

    fn validate_posix_path(
        path: &Path,
        role: &str,
    ) -> std::result::Result<String, nofy_isolation::Error> {
        let text = path.to_str().ok_or_else(|| {
            nofy_isolation::Error::Failed(format!("seatbelt {role} path is not valid UTF-8"))
        })?;
        nofy_fs::path::Syntax::Posix
            .check_normalized_absolute(text, 4096)
            .map_err(|err| {
                nofy_isolation::Error::Failed(format!(
                    "seatbelt {role} path `{text}` is invalid: {err}"
                ))
            })?;
        Ok(text.to_owned())
    }

    pub fn validate_root_not_symlink(
        path: &Path,
    ) -> std::result::Result<PathBuf, nofy_isolation::Error> {
        let meta = std::fs::symlink_metadata(path).map_err(|err| {
            nofy_isolation::Error::Failed(format!(
                "seatbelt root `{}` is unavailable: {err}",
                path.display()
            ))
        })?;
        if meta.file_type().is_symlink() {
            return Err(nofy_isolation::Error::Failed(format!(
                "seatbelt root `{}` must not be a symbolic link",
                path.display()
            )));
        }
        std::fs::canonicalize(path).map_err(|err| {
            nofy_isolation::Error::Failed(format!(
                "seatbelt root `{}` cannot be canonicalized: {err}",
                path.display()
            ))
        })
    }

    struct ParamTable {
        by_path: BTreeMap<String, String>,
        params: BTreeMap<String, String>,
        next_id: usize,
    }

    impl ParamTable {
        fn new() -> Self {
            Self {
                by_path: BTreeMap::new(),
                params: BTreeMap::new(),
                next_id: 0,
            }
        }

        fn intern(&mut self, path: String) -> String {
            if let Some(existing) = self.by_path.get(&path) {
                return existing.clone();
            }
            let key = format!("ROOT_{}", self.next_id);
            self.next_id += 1;
            self.params.insert(key.clone(), path.clone());
            self.by_path.insert(path, key.clone());
            key
        }
    }

    fn join_posix_subpath(root: &str, relative: &str) -> String {
        format!("{root}/{relative}")
    }

    fn collect_protected_ancestors(root: &str, protected: &str, out: &mut BTreeSet<String>) {
        out.insert(root.to_owned());
        let Some(tail) = protected.strip_prefix(root) else {
            return;
        };
        let Some(relative) = tail.strip_prefix('/') else {
            return;
        };
        let parts: Vec<&str> = relative.split('/').collect();
        let Some((_, ancestors)) = parts.split_last() else {
            return;
        };
        let mut prefix = root.to_owned();
        for component in ancestors {
            prefix.push('/');
            prefix.push_str(component);
            out.insert(prefix.clone());
        }
    }

    #[cfg(test)]
    pub fn compile_seatbelt_profile(
        policy: &Confinement,
    ) -> std::result::Result<SeatbeltPlan, nofy_isolation::Error> {
        compile_seatbelt_profile_with_proxy(policy, None)
    }

    pub fn compile_seatbelt_profile_with_proxy(
        policy: &Confinement,
        loopback_proxy_port: Option<u16>,
    ) -> std::result::Result<SeatbeltPlan, nofy_isolation::Error> {
        if loopback_proxy_port == Some(0) {
            return Err(nofy_isolation::Error::Failed(
                "seatbelt loopback proxy port must be non-zero".into(),
            ));
        }

        let mut table = ParamTable::new();
        let mut lines = vec![
            "(version 1)".to_owned(),
            "(deny default)".to_owned(),
            ";; Minimal baseline required for macOS process startup and libc/dyld".to_owned(),
            "(allow process-info* (target same-sandbox))".to_owned(),
            "(allow signal (target same-sandbox))".to_owned(),
            "(allow sysctl-read)".to_owned(),
            "(allow file-read-metadata (literal \"/\"))".to_owned(),
            "(allow file-read* file-write-data (literal \"/dev/null\"))".to_owned(),
            "(allow file-read* (literal \"/dev/urandom\") (literal \"/dev/random\"))".to_owned(),
            "(allow file-read* (literal \"/dev/dtracehelper\"))".to_owned(),
            "(allow mach-lookup (global-name \"com.apple.system.logger\") (global-name \"com.apple.system.notification_center\"))".to_owned(),
        ];

        match &policy.filesystem {
            None => {
                lines.push("(allow file-read* file-write* process-exec)".to_owned());
            }
            Some(files) => {
                if files.private_mounts {
                    return Err(nofy_isolation::Error::Failed(
                        "macOS Seatbelt does not support private_mounts".into(),
                    ));
                }

                let mut read_only = BTreeSet::new();
                for path in &files.read_only {
                    read_only.insert(validate_posix_path(path, "read_only")?);
                }
                let mut read_write = BTreeSet::new();
                for path in &files.read_write {
                    read_write.insert(validate_posix_path(path, "read_write")?);
                }
                let mut executable = BTreeSet::new();
                for path in &files.executable {
                    executable.insert(validate_posix_path(path, "executable")?);
                }

                let mut protected = BTreeSet::new();
                for path in &files.protected {
                    protected.insert(validate_posix_path(path, "protected")?);
                }
                for root in &read_write {
                    for rel in MANDATORY_PROTECTED {
                        protected.insert(join_posix_subpath(root, rel));
                    }
                }

                let mut protected_ancestors = BTreeSet::new();
                for root in &read_write {
                    for item in &protected {
                        collect_protected_ancestors(root, item, &mut protected_ancestors);
                    }
                }

                lines.push(";; Parameterized read-only roots".to_owned());
                for path in &read_only {
                    let key = table.intern(path.clone());
                    lines.push(format!("(allow file-read* (subpath (param \"{key}\")))"));
                    if executable.is_empty() {
                        lines.push(format!("(allow process-exec (subpath (param \"{key}\")))"));
                    }
                }

                lines.push(";; Parameterized read-write roots".to_owned());
                for path in &read_write {
                    let key = table.intern(path.clone());
                    lines.push(format!(
                        "(allow file-read* file-write* (subpath (param \"{key}\")))"
                    ));
                    if executable.is_empty() {
                        lines.push(format!("(allow process-exec (subpath (param \"{key}\")))"));
                    }
                }

                if !executable.is_empty() {
                    lines.push(";; Parameterized executable allowlist".to_owned());
                    for path in &executable {
                        let key = table.intern(path.clone());
                        lines.push(format!(
                            "(allow file-read* process-exec (subpath (param \"{key}\")))"
                        ));
                    }
                }

                if !protected.is_empty() {
                    lines.push(";; Mandatory and declared protected subpaths".to_owned());
                    for path in &protected {
                        let key = table.intern(path.clone());
                        lines.push(format!("(deny file-write* (subpath (param \"{key}\")))"));
                        lines.push(format!(
                            "(deny file-write-unlink (subpath (param \"{key}\")))"
                        ));
                    }
                }

                if !protected_ancestors.is_empty() {
                    lines.push(
                        ";; Pin ancestor directories against rename/unlink escape".to_owned(),
                    );
                    for ancestor in &protected_ancestors {
                        let key = table.intern(ancestor.clone());
                        lines.push(format!(
                            "(deny file-write-unlink (require-all (vnode-type DIRECTORY) (literal (param \"{key}\"))))"
                        ));
                    }
                }
            }
        }

        lines.push(format!(
            "(deny system-fcntl (fcntl-command {F_MAKECOMPRESSED} {F_TRANSFEREXTENTS}))"
        ));

        match policy.processes {
            Processes::Single => lines.push("(deny process-fork)".to_owned()),
            Processes::Tree | Processes::Unrestricted => {
                lines.push("(allow process-fork)".to_owned())
            }
        }

        match policy.network {
            Network::Denied => {
                lines.push("(deny network*)".to_owned());
            }
            Network::LoopbackOnly => {
                lines.push("(deny network*)".to_owned());
                if let Some(port) = loopback_proxy_port {
                    lines.push(format!(
                        "(allow network-outbound (remote ip \"localhost:{port}\"))"
                    ));
                } else {
                    lines.push("(allow network-outbound (remote ip \"localhost:*\"))".to_owned());
                    lines.push("(allow network-inbound (local ip \"localhost:*\"))".to_owned());
                    lines.push("(allow network-bind (local ip \"localhost:*\"))".to_owned());
                }
            }
            Network::Unrestricted => {
                lines.push("(allow network*)".to_owned());
            }
        }

        Ok(SeatbeltPlan {
            profile: lines.join("\n"),
            params: table.params,
            loopback_proxy_port,
        })
    }

    pub fn macos_seatbelt_probe(status: std::result::Result<(), &str>) -> Probe {
        let mut probe = Probe::new(BACKEND_NAME, "macos", Capabilities::new());
        match status {
            Ok(()) => {
                for enforced in [
                    Capability::Filesystem,
                    Capability::ProtectedPaths,
                    Capability::ExecuteAllowlist,
                    Capability::NetworkDeny,
                    Capability::NetworkLoopbackOnly,
                    Capability::ProcessSpawnDeny,
                ] {
                    probe.capabilities = probe.capabilities.with(enforced, Level::Enforced);
                }
                probe.capabilities = probe
                    .capabilities
                    .with(Capability::DieWithParent, Level::Partial)
                    .with(Capability::TreeKill, Level::Partial);
                probe
                    .note(
                        Capability::PrivateMounts,
                        "macOS Seatbelt operates on the host filesystem view and has no private mount namespace",
                    )
                    .note(
                        Capability::DieWithParent,
                        "macOS has no PR_SET_PDEATHSIG; parent death relies on supervisor watchdog or pipe EOF",
                    )
                    .note(
                        Capability::TreeKill,
                        "macOS process-group killpg cannot reach descendants that detach via setsid",
                    )
                    .note(
                        Capability::CpuLimit,
                        "sandbox-exec does not enforce CPU time limits without an rlimit wrapper",
                    )
                    .note(
                        Capability::MemoryLimit,
                        "sandbox-exec does not enforce memory limits",
                    )
                    .note(
                        Capability::ProcessCountLimit,
                        "sandbox-exec does not enforce process count limits",
                    )
            }
            Err(reason) => {
                for cap in [
                    Capability::Filesystem,
                    Capability::ProtectedPaths,
                    Capability::ExecuteAllowlist,
                    Capability::NetworkDeny,
                    Capability::NetworkLoopbackOnly,
                    Capability::ProcessSpawnDeny,
                ] {
                    probe = probe.note(cap, reason);
                }
                probe
                    .note(
                        Capability::PrivateMounts,
                        "macOS Seatbelt has no private mount namespace",
                    )
                    .note(Capability::DieWithParent, reason)
                    .note(Capability::TreeKill, reason)
                    .note(
                        Capability::CpuLimit,
                        "sandbox-exec does not enforce CPU time limits",
                    )
                    .note(
                        Capability::MemoryLimit,
                        "sandbox-exec does not enforce memory limits",
                    )
                    .note(
                        Capability::ProcessCountLimit,
                        "sandbox-exec does not enforce process count limits",
                    )
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn probe_live_sandbox_exec() -> std::result::Result<(), String> {
        let meta = std::fs::symlink_metadata(SANDBOX_EXEC_PATH)
            .map_err(|err| format!("{SANDBOX_EXEC_PATH} is unavailable: {err}"))?;
        if !meta.is_file() {
            return Err(format!("{SANDBOX_EXEC_PATH} is not a regular executable"));
        }
        let output = std::process::Command::new(SANDBOX_EXEC_PATH)
            .args(["-p", "(version 1)(allow default)", "--", "/usr/bin/true"])
            .output()
            .map_err(|err| format!("failed to execute {SANDBOX_EXEC_PATH}: {err}"))?;
        if !output.status.success() {
            return Err(format!(
                "{SANDBOX_EXEC_PATH} probe failed with status {:?}",
                output.status.code()
            ));
        }
        Ok(())
    }

    pub struct MacosSeatbeltBackend {
        probe_status: std::result::Result<(), String>,
        loopback_proxy_port: Option<u16>,
    }

    impl MacosSeatbeltBackend {
        pub fn new() -> Self {
            #[cfg(target_os = "macos")]
            let probe_status = probe_live_sandbox_exec();
            #[cfg(not(target_os = "macos"))]
            let probe_status =
                Err("macOS Seatbelt (/usr/bin/sandbox-exec) is only available on macOS".into());
            Self {
                probe_status,
                loopback_proxy_port: None,
            }
        }

        #[cfg(test)]
        pub fn with_probe_status(probe_status: std::result::Result<(), String>) -> Self {
            Self {
                probe_status,
                loopback_proxy_port: None,
            }
        }

        #[cfg(test)]
        pub fn with_loopback_proxy_port(mut self, port: u16) -> Self {
            self.loopback_proxy_port = Some(port);
            self
        }
    }

    impl Default for MacosSeatbeltBackend {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Backend for MacosSeatbeltBackend {
        fn name(&self) -> &'static str {
            BACKEND_NAME
        }

        fn platform(&self) -> &'static str {
            "macos"
        }

        fn probe(&self) -> Probe {
            macos_seatbelt_probe(
                self.probe_status
                    .as_ref()
                    .map(|_| ())
                    .map_err(String::as_str),
            )
        }

        fn confine(
            &self,
            command: Command,
            policy: &Confinement,
        ) -> std::result::Result<ConfinedCommand, nofy_isolation::Error> {
            nofy_isolation::admit(&self.probe(), policy)?;
            if command.program.as_os_str().is_empty() {
                return Err(nofy_isolation::Error::Failed(
                    "seatbelt target command program is empty".into(),
                ));
            }
            #[cfg(target_os = "macos")]
            let effective_policy = {
                let mut cloned = policy.clone();
                if let Some(files) = cloned.filesystem.as_mut() {
                    for list in [
                        &mut files.read_only,
                        &mut files.read_write,
                        &mut files.executable,
                    ] {
                        for root in list.iter_mut() {
                            if root.exists() {
                                *root = validate_root_not_symlink(root)?;
                            }
                        }
                    }
                }
                cloned
            };
            #[cfg(not(target_os = "macos"))]
            let effective_policy = policy.clone();

            let plan =
                compile_seatbelt_profile_with_proxy(&effective_policy, self.loopback_proxy_port)?;
            let args = plan.sandbox_exec_args(&command);
            Ok(ConfinedCommand {
                backend: BACKEND_NAME.into(),
                program: PathBuf::from(SANDBOX_EXEC_PATH),
                args,
                env: command.env,
                cwd: command.cwd,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DirectoryGrant, LocalMount};
    use nofy_isolation::{Unsupported, admit, launch_plan};

    fn profile() -> SingleProcessProfile {
        SingleProcessProfile {
            scratch: "/private/loader/scratch/job".into(),
            scratch_files: vec!["/private/loader/scratch/job/out".into()],
            read_only: vec!["/usr/share/dict".into()],
            runtime_roots: vec![],
            local_paths: vec![],
            directories: vec![],
            private_root: "/private".into(),
            parent_pid: 7,
            cpu_seconds: 5,
            environment: Default::default(),
            cache_lease: None,
        }
    }

    #[test]
    fn a_worker_is_confined_to_its_scratch_with_no_network_and_no_children() {
        let policy = confinement(&profile());
        let files = policy.filesystem.as_ref().expect("filesystem is confined");
        assert_eq!(
            files.read_only,
            vec![
                PathBuf::from("/private/loader/scratch/job"),
                PathBuf::from("/usr/share/dict")
            ]
        );
        assert_eq!(
            files.read_write,
            vec![PathBuf::from("/private/loader/scratch/job/out")]
        );
        assert!(files.executable.is_empty() && files.protected.is_empty());
        assert_eq!(policy.network, Network::Denied);
        assert_eq!(policy.processes, Processes::Single);
        assert_eq!(policy.limits.cpu_seconds, Some(5));
        assert_eq!(policy.limits.memory_bytes, Some(MEMORY_BYTES));
        assert!(policy.die_with_parent && policy.accept_partial.is_empty());
    }

    #[test]
    fn directory_grants_and_executable_mounts_keep_their_meaning() {
        let mut profile = profile();
        profile.directories = vec![
            DirectoryGrant {
                path: "/data/in".into(),
                access: DirectoryAccess::ReadOnly,
            },
            DirectoryGrant {
                path: "/data/out".into(),
                access: DirectoryAccess::ReadWrite,
            },
        ];
        profile.local_paths = vec![
            LocalMount {
                path: "/opt/env".into(),
                execute: true,
            },
            LocalMount {
                path: "/opt/data".into(),
                execute: false,
            },
        ];
        let files = confinement(&profile).filesystem.unwrap();
        assert!(files.read_only.contains(&PathBuf::from("/data/in")));
        assert!(files.read_write.contains(&PathBuf::from("/data/out")));
        assert!(files.read_only.contains(&PathBuf::from("/opt/env")));
        assert!(files.read_only.contains(&PathBuf::from("/opt/data")));
        assert_eq!(files.executable, vec![PathBuf::from("/opt/env")]);
    }

    #[test]
    fn a_kernel_with_landlock_abi_three_or_later_admits_a_worker() {
        for version in [3, 4, 7] {
            let probe = linux_landlock_probe(Some(version));
            admit(&probe, &confinement(&profile()))
                .unwrap_or_else(|refusal| panic!("ABI {version}: {refusal}"));
        }
    }

    #[test]
    fn without_landlock_abi_three_the_worker_is_refused_and_says_why() {
        for (abi, reason) in [
            (Some(2), "this kernel offers 2"),
            (None, "missing or switched off"),
        ] {
            let refusal = admit(&linux_landlock_probe(abi), &confinement(&profile()))
                .expect_err("must refuse");
            let text = refusal.to_string();
            assert!(text.contains("isolation_unavailable"), "{text}");
            assert!(text.contains("filesystem"), "{text}");
            assert!(text.contains(reason), "{text}");
        }
    }

    #[test]
    fn a_platform_without_a_backend_refuses_a_worker_by_name() {
        let command = Command {
            program: "--probe".into(),
            args: vec![],
            env: Default::default(),
            cwd: None,
        };
        let refusal = launch_plan(
            &Unsupported::new("windows"),
            command,
            &confinement(&profile()),
        )
        .expect_err("no backend");
        let text = refusal.to_string();
        assert!(text.contains("isolation_unavailable"), "{text}");
        assert!(text.contains("unsupported"), "{text}");
        assert!(text.contains("network_deny"), "{text}");
    }

    #[test]
    fn discovery_reports_a_level_for_every_capability_and_a_reason_for_each_gap() {
        let report = worker_isolation_report();
        let levels = report["capabilities"].as_object().expect("levels");
        assert_eq!(levels.len(), Capability::ALL.len());
        for capability in Capability::ALL {
            let level = levels[capability.name()].as_str().expect("a level name");
            assert!(
                ["unavailable", "partial", "enforced"].contains(&level),
                "{level}"
            );
            if level != "enforced" {
                assert!(
                    report["notes"].get(capability.name()).is_some()
                        || report["backend"] == "unsupported",
                    "{} is {level} without a reason",
                    capability.name()
                );
            }
        }
        assert_eq!(report["platform"], nofy_isolation::current_platform());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn std_command_passes_profile_via_fd_and_scrubs_argv() {
        let mut profile = profile();
        profile
            .environment
            .insert("API_SECRET_TOKEN".into(), "super-sensitive-value".into());
        let backend = LinuxLandlock {
            helper: "/bin/nofy-proc-daemon".into(),
            profile: profile.clone(),
            abi: Some(3),
        };
        let confined = launch_plan(
            &backend,
            Command {
                program: "--probe".into(),
                args: vec![],
                env: Default::default(),
                cwd: None,
            },
            &confinement(&profile),
        )
        .expect("admitted");
        let command = std_command(confined);
        let args: Vec<_> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args.len(), 3);
        assert_eq!(args[0], isolation::WORKER_ARG);
        assert!(args[1].starts_with("fd:"), "{args:?}");
        let fd: i32 = args[1].strip_prefix("fd:").unwrap().parse().unwrap();
        assert!(fd >= 3);
        assert_eq!(args[2], "--probe");
        let joined = args.join(" ");
        assert!(!joined.contains("API_SECRET_TOKEN"));
        assert!(!joined.contains("super-sensitive-value"));
    }

    #[test]
    fn seatbelt_golden_profile_parameterizes_roots_blocks_escapes_and_fcntl() {
        let files = Filesystem {
            read_only: vec!["/usr/share/dict".into()],
            read_write: vec!["/work/project".into()],
            executable: vec!["/opt/tools/bin".into()],
            private_mounts: false,
            protected: vec!["/work/project/secrets/key.pem".into()],
        };
        let policy = Confinement {
            filesystem: Some(files),
            network: Network::Denied,
            processes: Processes::Single,
            limits: Limits::default(),
            die_with_parent: true,
            accept_partial: BTreeSet::from([Capability::DieWithParent]),
        };

        let plan = seatbelt::compile_seatbelt_profile(&policy).expect("compile seatbelt");
        assert!(plan.profile.starts_with("(version 1)\n(deny default)\n"));
        assert!(
            plan.profile
                .contains("(deny system-fcntl (fcntl-command 80 110))")
        );
        assert!(plan.profile.contains("(deny process-fork)"));
        assert!(plan.profile.contains("(deny network*)"));
        assert!(!plan.profile.contains("(allow network"));

        for raw in [
            "/usr/share/dict",
            "/work/project",
            "/opt/tools/bin",
            "/work/project/.git/hooks",
            "/work/project/.git/config",
            "/work/project/secrets/key.pem",
        ] {
            assert!(!plan.profile.contains(raw));
            assert!(plan.params.values().any(|v| v == raw));
        }

        let rw_key = plan
            .params
            .iter()
            .find_map(|(k, v)| (v == "/work/project").then_some(k.as_str()))
            .expect("rw root param");
        let hooks_key = plan
            .params
            .iter()
            .find_map(|(k, v)| (v == "/work/project/.git/hooks").then_some(k.as_str()))
            .expect("hooks param");
        let allow_rw = format!("(allow file-read* file-write* (subpath (param \"{rw_key}\")))");
        let deny_hooks = format!("(deny file-write* (subpath (param \"{hooks_key}\")))");
        assert!(plan.profile.find(&deny_hooks).unwrap() > plan.profile.find(&allow_rw).unwrap());
    }

    #[test]
    fn seatbelt_prevents_sbpl_injection_and_enforces_fail_closed_gate() {
        let hostile_root = "/work/evil\") (allow default) (\"dir";
        let policy = Confinement {
            filesystem: Some(Filesystem {
                read_write: vec![hostile_root.into()],
                ..Filesystem::default()
            }),
            network: Network::Denied,
            ..Confinement::default()
        };
        let plan = seatbelt::compile_seatbelt_profile(&policy).expect("parameterized cleanly");
        assert!(!plan.profile.contains("(allow default)"));
        assert!(!plan.profile.contains(hostile_root));

        let backend = seatbelt::MacosSeatbeltBackend::with_probe_status(Ok(()))
            .with_loopback_proxy_port(18080);
        let loopback = Confinement {
            filesystem: Some(Filesystem {
                read_only: vec!["/work".into()],
                ..Filesystem::default()
            }),
            network: Network::LoopbackOnly,
            processes: Processes::Tree,
            limits: Limits::default(),
            die_with_parent: true,
            accept_partial: BTreeSet::from([Capability::DieWithParent, Capability::TreeKill]),
        };
        let cmd = Command {
            program: "/opt/tools/bin/runner".into(),
            args: vec!["--check".into()],
            env: BTreeMap::new(),
            cwd: Some("/work".into()),
        };
        let confined = launch_plan(&backend, cmd.clone(), &loopback).expect("admitted");
        assert_eq!(confined.backend, seatbelt::BACKEND_NAME);

        let mut strict = loopback;
        strict.accept_partial.clear();
        assert!(matches!(
            launch_plan(&backend, cmd, &strict),
            Err(nofy_isolation::Error::Refused(_))
        ));
    }
}
