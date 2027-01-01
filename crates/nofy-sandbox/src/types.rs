//! Platform-neutral types, validation, and schemas for `nofy-sandbox`.
use crate::fs_util;
use crate::network;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
    time::Duration,
};

pub const PROCESS_SANDBOX_FACTORY: &str = "resource.process_sandbox";
pub const DIRECTORY_ENV_PREFIX: &str = "NOFY_DIRECTORY_";
/// Guest mount root for declared directory grants; shared by binders and callers.
pub const GUEST_DIRECTORIES_ROOT: &str = "/nofy/directories";
pub const MAX_BOOTSTRAP_WIRE_BYTES: usize = 65536;

#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    #[error("invalid sandbox request: {0}")]
    Invalid(String),
    #[error("sandbox conflict: {0}")]
    Conflict(String),
    #[error("sandbox resource not found: {0}")]
    NotFound(String),
    #[error("sandbox unavailable: {0}")]
    Unavailable(String),
}

pub type Result<T> = std::result::Result<T, SandboxError>;

#[allow(clippy::enum_variant_names)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectoryAccess {
    ReadOnly,
    ReadWrite,
    ReadWriteExecute,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectoryGrant {
    pub path: PathBuf,
    pub access: DirectoryAccess,
}

fn same_host_path(a: &Path, b: &Path) -> bool {
    nofy_fs::path::starts_with(a, b) && nofy_fs::path::starts_with(b, a)
}

impl DirectoryGrant {
    pub fn validate(&self, private_root: &Path) -> Result<()> {
        if !self.path.is_absolute()
            || self.path.parent().is_none()
            || self
                .path
                .to_str()
                .is_none_or(|s| s.len() > 4096 || s.chars().any(char::is_control))
            || self.path.components().any(|part| match part {
                Component::RootDir | Component::Normal(_) => false,
                Component::Prefix(_) => self.path.to_str().is_none_or(|path| {
                    nofy_fs::path::Syntax::Windows
                        .check_normalized_absolute(path, 4096)
                        .is_err()
                }),
                _ => true,
            })
            || nofy_fs::path::starts_with(&self.path, private_root)
            || nofy_fs::path::starts_with(private_root, &self.path)
            || ["/proc", "/sys", "/dev", "/run"]
                .iter()
                .any(|root| nofy_fs::path::starts_with(&self.path, Path::new(root)))
        {
            return Err(SandboxError::Invalid(
                "directory grant has an unsafe root".into(),
            ));
        }
        Ok(())
    }

    pub fn preflight(&self, private_root: &Path) -> Result<()> {
        self.validate(private_root)?;
        fs_util::check_protected_runtime_history(private_root, &self.path)?;
        let canonical = std::fs::canonicalize(&self.path)
            .map_err(|_| SandboxError::Invalid("declared directory is unavailable".into()))?;
        if !same_host_path(&canonical, &self.path) || !canonical.is_dir() {
            return Err(SandboxError::Invalid(
                "directory must be an existing canonical directory".into(),
            ));
        }
        Ok(())
    }

    /// Validate the opened object, then give that same descriptor to Landlock / bind mount.
    #[cfg(target_os = "linux")]
    pub fn open(&self, private_root: &Path) -> Result<landlock::PathFd> {
        use std::os::fd::{AsFd, AsRawFd};
        self.validate(private_root)?;
        fs_util::check_protected_runtime_history(private_root, &self.path)?;
        let descriptor = landlock::PathFd::new(&self.path).map_err(fs_util::unavailable)?;
        let actual =
            std::fs::read_link(format!("/proc/self/fd/{}", descriptor.as_fd().as_raw_fd()))
                .map_err(fs_util::unavailable)?;
        let file = std::fs::File::from(
            descriptor
                .as_fd()
                .try_clone_to_owned()
                .map_err(fs_util::unavailable)?,
        );
        if actual != self.path || !file.metadata().map_err(fs_util::unavailable)?.is_dir() {
            return Err(SandboxError::Invalid(
                "directory grant changed or is not canonical".into(),
            ));
        }
        fs_util::check_protected_runtime_history(private_root, &actual)?;
        Ok(descriptor)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalMount {
    pub path: PathBuf,
    #[serde(default)]
    pub execute: bool,
}

pub fn validate_public_local_path(path: &Path, private_root: &Path) -> Result<()> {
    nofy_fs::path::check_normalized_absolute(path, 4096).map_err(|_| {
        SandboxError::Invalid("local environment requires normalized absolute paths".into())
    })?;
    if nofy_fs::path::starts_with(path, private_root)
        || nofy_fs::path::starts_with(private_root, path)
        || path == Path::new("/tmp")
        || ["/nofy", "/proc", "/sys", "/dev", "/run"]
            .iter()
            .any(|p| nofy_fs::path::starts_with(path, Path::new(p)))
    {
        return Err(SandboxError::Invalid(
            "local dependency exposes a reserved or private root".into(),
        ));
    }
    Ok(())
}

impl LocalMount {
    pub fn validate(&self, private_root: &Path) -> Result<()> {
        validate_public_local_path(&self.path, private_root)
    }

    pub fn resolved(&self, private_root: &Path) -> Result<PathBuf> {
        self.validate(private_root)?;
        let path = std::fs::canonicalize(&self.path).map_err(|_| {
            SandboxError::Invalid("declared local dependency is unavailable".into())
        })?;
        validate_public_local_path(&path, private_root)?;
        fs_util::check_protected_runtime_history(private_root, &path)?;
        Ok(path)
    }

    pub fn preflight(&self, private_root: &Path) -> Result<PathBuf> {
        #[cfg(target_os = "linux")]
        {
            let _file = self.open(private_root)?;
        }
        self.resolved(private_root)
    }

    #[cfg(target_os = "linux")]
    pub fn open(&self, private_root: &Path) -> Result<std::fs::File> {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
        let path = self.resolved(private_root)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&path)
            .map_err(fs_util::unavailable)?;
        let actual = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .map_err(fs_util::unavailable)?;
        let meta = file.metadata().map_err(fs_util::unavailable)?;
        if actual != path || !(meta.is_dir() || meta.is_file()) {
            return Err(SandboxError::Invalid(
                "local dependency changed or is not a regular file/directory".into(),
            ));
        }
        Ok(file)
    }
}

pub fn validate_local_mounts(paths: &[LocalMount], private_root: &Path) -> Result<()> {
    if paths.is_empty() || paths.len() > 32 {
        return Err(SandboxError::Invalid(
            "local environment requires 1..32 explicit dependency paths".into(),
        ));
    }
    for (index, mount) in paths.iter().enumerate() {
        mount.validate(private_root)?;
        if paths.iter().take(index).any(|p| {
            nofy_fs::path::starts_with(&mount.path, &p.path)
                || nofy_fs::path::starts_with(&p.path, &mount.path)
        }) {
            return Err(SandboxError::Invalid(
                "local dependency paths must not overlap".into(),
            ));
        }
    }
    Ok(())
}

/// Execution backend for unified `resource.process_sandbox`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxBackend {
    #[default]
    Auto,
    Cgroup,
    Namespace,
}

/// Process creation mode for unified `resource.process_sandbox`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxProcesses {
    Single,
    #[default]
    Tree,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilesystemMode {
    ReadOnly,
    WorkspaceWrite,
    #[default]
    FullAccess,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CgroupLimits {
    pub max_processes: u32,
    pub max_memory_bytes: u64,
    pub cpu_percent: u32,
}

impl Default for CgroupLimits {
    fn default() -> Self {
        Self {
            max_processes: 32,
            max_memory_bytes: 512 * 1024 * 1024,
            cpu_percent: 100,
        }
    }
}

impl CgroupLimits {
    pub fn validate(&self) -> Result<()> {
        if !(4..=512).contains(&self.max_processes)
            || !(64 * 1024 * 1024..=8 * 1024 * 1024 * 1024).contains(&self.max_memory_bytes)
            || !(1..=800).contains(&self.cpu_percent)
        {
            return Err(SandboxError::Invalid("invalid process-tree limits".into()));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CgroupConfig {
    pub cgroup_root: PathBuf,
    #[serde(default)]
    pub limits: CgroupLimits,
}

impl CgroupConfig {
    pub fn validate(&self) -> Result<()> {
        self.limits.validate()?;
        validate_cgroup_root_syntax(&self.cgroup_root)
    }

    pub fn preflight(&self) -> Result<()> {
        self.validate()?;
        crate::cgroup::preflight_check(self)
    }
}

pub fn validate_cgroup_root_syntax(root: &Path) -> Result<()> {
    let path = root
        .to_str()
        .ok_or_else(|| SandboxError::Invalid("cgroup root must be UTF-8".into()))?;
    if path.len() > 4096
        || !path.starts_with("/sys/fs/cgroup/")
        || path
            .split('/')
            .skip(1)
            .any(|p| p.is_empty() || matches!(p, "." | "..") || p.chars().any(char::is_control))
    {
        return Err(SandboxError::Invalid(
            "an explicit canonical cgroup v2 delegation root is required".into(),
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NamespaceLimits {
    pub cpu_seconds: u64,
    pub address_space_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_proxy: Option<network::Config>,
    pub filesystem_mode: FilesystemMode,
    pub writable_directories: BTreeSet<String>,
}

impl Default for NamespaceLimits {
    fn default() -> Self {
        Self {
            cpu_seconds: 120,
            address_space_bytes: 2 * 1024 * 1024 * 1024,
            network_proxy: None,
            filesystem_mode: FilesystemMode::FullAccess,
            writable_directories: BTreeSet::from(["WORKSPACE".into()]),
        }
    }
}

impl NamespaceLimits {
    pub fn validate(&self) -> Result<()> {
        validate_writable_directories(&self.writable_directories)?;
        if let Some(proxy) = &self.network_proxy {
            proxy.validate()?;
        }
        if !(1..=600).contains(&self.cpu_seconds)
            || !(64 * 1024 * 1024..=16 * 1024 * 1024 * 1024).contains(&self.address_space_bytes)
        {
            return Err(SandboxError::Invalid(
                "invalid per-process namespace limits".into(),
            ));
        }
        Ok(())
    }
}

fn validate_writable_directories(dirs: &BTreeSet<String>) -> Result<()> {
    if dirs.len() > 8
        || dirs.iter().any(|alias| {
            alias.is_empty()
                || alias.len() > 32
                || !alias.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
                || !alias
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })
    {
        return Err(SandboxError::Invalid(
            "invalid writable directory aliases".into(),
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvedBackend {
    SingleProcess,
    Cgroup,
    Namespace,
}

/// Unified configuration for `resource.process_sandbox`, replacing both
/// `resource.process_tree_limits` and `resource.process_namespace_limits`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProcessSandboxConfig {
    pub backend: SandboxBackend,
    pub processes: SandboxProcesses,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cgroup_root: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limits: Option<CgroupLimits>,
    pub cpu_seconds: u64,
    pub address_space_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_proxy: Option<network::Config>,
    pub filesystem_mode: FilesystemMode,
    pub writable_directories: BTreeSet<String>,
}

impl Default for ProcessSandboxConfig {
    fn default() -> Self {
        Self {
            backend: SandboxBackend::Auto,
            processes: SandboxProcesses::Tree,
            cgroup_root: None,
            limits: None,
            cpu_seconds: 120,
            address_space_bytes: 2 * 1024 * 1024 * 1024,
            network_proxy: None,
            filesystem_mode: FilesystemMode::FullAccess,
            writable_directories: BTreeSet::from(["WORKSPACE".into()]),
        }
    }
}

impl ProcessSandboxConfig {
    pub fn resolved_backend(&self) -> ResolvedBackend {
        if self.processes == SandboxProcesses::Single {
            return ResolvedBackend::SingleProcess;
        }
        match self.backend {
            SandboxBackend::Cgroup => ResolvedBackend::Cgroup,
            SandboxBackend::Namespace => ResolvedBackend::Namespace,
            SandboxBackend::Auto => {
                if self.cgroup_root.is_some() {
                    ResolvedBackend::Cgroup
                } else {
                    ResolvedBackend::Namespace
                }
            }
        }
    }

    pub fn cgroup_config(&self) -> Option<CgroupConfig> {
        let root = self.cgroup_root.clone()?;
        Some(CgroupConfig {
            cgroup_root: root,
            limits: self.limits.clone().unwrap_or_default(),
        })
    }

    pub fn namespace_limits(&self) -> NamespaceLimits {
        NamespaceLimits {
            cpu_seconds: self.cpu_seconds,
            address_space_bytes: self.address_space_bytes,
            network_proxy: self.network_proxy.clone(),
            filesystem_mode: self.filesystem_mode,
            writable_directories: self.writable_directories.clone(),
        }
    }

    /// Pure structural validation (never probes host OS or filesystem).
    pub fn validate(&self) -> Result<()> {
        validate_writable_directories(&self.writable_directories)?;
        if !(1..=600).contains(&self.cpu_seconds)
            || !(64 * 1024 * 1024..=16 * 1024 * 1024 * 1024).contains(&self.address_space_bytes)
        {
            return Err(SandboxError::Invalid(
                "invalid process sandbox CPU or memory limits".into(),
            ));
        }
        if let Some(limits) = &self.limits {
            limits.validate()?;
        }
        if let Some(root) = &self.cgroup_root {
            validate_cgroup_root_syntax(root)?;
        }
        if let Some(proxy) = &self.network_proxy {
            proxy.validate()?;
        }
        match self.processes {
            SandboxProcesses::Single => {
                if self.backend == SandboxBackend::Cgroup
                    || self.cgroup_root.is_some()
                    || self.limits.is_some()
                    || self.network_proxy.is_some()
                {
                    return Err(SandboxError::Invalid(
                        "single-process sandbox does not accept cgroup or network proxy settings"
                            .into(),
                    ));
                }
            }
            SandboxProcesses::Tree => match self.backend {
                SandboxBackend::Cgroup => {
                    if self.cgroup_root.is_none() {
                        return Err(SandboxError::Invalid(
                            "cgroup backend requires an explicit canonical cgroup_root".into(),
                        ));
                    }
                    if self.network_proxy.is_some() {
                        return Err(SandboxError::Invalid(
                            "network_proxy requires the namespace backend".into(),
                        ));
                    }
                }
                SandboxBackend::Namespace => {
                    if self.cgroup_root.is_some() || self.limits.is_some() {
                        return Err(SandboxError::Invalid(
                            "namespace backend does not accept cgroup_root or cgroup limits".into(),
                        ));
                    }
                }
                SandboxBackend::Auto => {
                    if self.cgroup_root.is_none() && self.limits.is_some() {
                        return Err(SandboxError::Invalid(
                            "cgroup limits require an explicit cgroup_root".into(),
                        ));
                    }
                    if self.cgroup_root.is_some() && self.network_proxy.is_some() {
                        return Err(SandboxError::Invalid(
                            "network_proxy requires the namespace backend (omit cgroup_root)"
                                .into(),
                        ));
                    }
                }
            },
        }
        Ok(())
    }

    /// Host admission preflight: runs `nofy_isolation::admit` fail-closed on
    /// every platform, and verifies cgroup delegation when `cgroup` is active.
    pub fn preflight(&self) -> Result<()> {
        self.validate()?;
        crate::confine::admit_sandbox(self).map_err(|err| {
            SandboxError::Unavailable(format!("required process isolation is unavailable: {err}"))
        })?;
        if self.resolved_backend() == ResolvedBackend::Cgroup {
            let cgroup = self.cgroup_config().ok_or_else(|| {
                SandboxError::Invalid("cgroup backend requires cgroup_root".into())
            })?;
            cgroup.preflight()?;
        }
        Ok(())
    }

    pub fn schema() -> Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "backend": {
                    "enum": ["auto", "cgroup", "namespace"],
                    "default": "auto"
                },
                "processes": {
                    "enum": ["single", "tree"],
                    "default": "tree"
                },
                "cgroup_root": {
                    "anyOf": [
                        {"type": "string", "minLength": 1, "maxLength": 4096},
                        {"type": "null"}
                    ]
                },
                "limits": {
                    "anyOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "max_processes": {"type": "integer", "minimum": 4, "maximum": 512},
                                "max_memory_bytes": {"type": "integer", "minimum": 67108864, "maximum": 8589934592u64},
                                "cpu_percent": {"type": "integer", "minimum": 1, "maximum": 800}
                            }
                        },
                        {"type": "null"}
                    ]
                },
                "filesystem_mode": {
                    "enum": ["read_only", "workspace_write", "full_access"],
                    "default": "full_access"
                },
                "writable_directories": {
                    "type": "array",
                    "maxItems": 8,
                    "uniqueItems": true,
                    "items": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 32,
                        "pattern": "^[A-Z][A-Z0-9_]*$"
                    }
                },
                "network_proxy": {
                    "anyOf": [network::schema(), {"type": "null"}]
                },
                "cpu_seconds": {"type": "integer", "minimum": 1, "maximum": 600},
                "address_space_bytes": {"type": "integer", "minimum": 67108864, "maximum": 17179869184u64}
            }
        })
    }
}

/// Profile applied inside a single-process `--isolate-worker` child.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SingleProcessProfile {
    pub scratch: PathBuf,
    pub scratch_files: Vec<PathBuf>,
    pub read_only: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runtime_roots: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_paths: Vec<LocalMount>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub directories: Vec<DirectoryGrant>,
    pub private_root: PathBuf,
    pub parent_pid: u32,
    pub cpu_seconds: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub environment: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_lease: Option<PathBuf>,
}

/// Runtime filesystem root specification inside a mount-namespace guest.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RuntimeSpec {
    Image {
        path: PathBuf,
        executable_files: Vec<String>,
    },
    Local {
        paths: Vec<LocalMount>,
    },
}

/// Mount-namespace guest filesystem specification.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SandboxSpec {
    pub root: PathBuf,
    pub runtime: RuntimeSpec,
    pub artifact: PathBuf,
    pub private_root: PathBuf,
    pub directories: Vec<(String, DirectoryGrant)>,
}

// Host paths and sandbox guest names are different namespaces. Preserve
// valid Unix filenames containing a literal backslash, while refusing
// ambiguous or device-prefixed Windows host paths.
fn host_absolute(path: &Path) -> bool {
    match nofy_fs::path::Syntax::HOST {
        nofy_fs::path::Syntax::Posix => {
            path.is_absolute()
                && path
                    .to_str()
                    .is_some_and(|s| s.len() <= 4096 && !s.chars().any(char::is_control))
                && path
                    .components()
                    .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        }
        nofy_fs::path::Syntax::Windows => {
            nofy_fs::path::check_normalized_absolute(path, 4096).is_ok()
        }
    }
}

impl SandboxSpec {
    pub fn validate(&self) -> Result<()> {
        if !self.private_root.is_absolute()
            || !self
                .root
                .starts_with(self.private_root.join("loader/scratch"))
            || self.root == self.private_root.join("loader/scratch")
            || !self
                .artifact
                .starts_with(self.private_root.join("loader/artifacts/trees"))
            || self.artifact == self.private_root.join("loader/artifacts/trees")
            || self.directories.len() > 8
        {
            return Err(SandboxError::Invalid(
                "invalid private guest root boundary".into(),
            ));
        }
        let mut sources = vec![&self.root, &self.artifact, &self.private_root];
        match &self.runtime {
            RuntimeSpec::Image {
                path,
                executable_files,
            } => {
                if !path.starts_with(self.private_root.join("loader/images/trees"))
                    || *path == self.private_root.join("loader/images/trees")
                    || executable_files.is_empty()
                    || executable_files.len() > 256
                    || executable_files.iter().map(String::len).sum::<usize>() > 32768
                {
                    return Err(SandboxError::Invalid(
                        "invalid private guest image boundary".into(),
                    ));
                }
                sources.push(path);
                for file in executable_files {
                    fs_util::validate_entry_path(file)?;
                }
            }
            RuntimeSpec::Local { paths } => validate_local_mounts(paths, &self.private_root)?,
        }
        for path in sources {
            if !host_absolute(path) {
                return Err(SandboxError::Invalid("noncanonical guest source".into()));
            }
        }
        let mut seen = BTreeSet::new();
        for (alias, _) in &self.directories {
            if alias.is_empty()
                || alias.len() > 32
                || !alias.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
                || !alias
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                || !seen.insert(alias)
            {
                return Err(SandboxError::Invalid(
                    "invalid guest directory alias".into(),
                ));
            }
        }
        Ok(())
    }

    pub fn apply_filesystem_mode(
        &mut self,
        mode: FilesystemMode,
        writable_directories: &BTreeSet<String>,
    ) {
        for (alias, grant) in &mut self.directories {
            let readonly = mode == FilesystemMode::ReadOnly
                || (mode == FilesystemMode::WorkspaceWrite
                    && !writable_directories.contains(alias));
            if readonly {
                grant.access = DirectoryAccess::ReadOnly;
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSetup {
    pub gate_fd: i32,
    pub terminal: bool,
    pub limits: NamespaceLimits,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_fd: Option<i32>,
}

impl SessionSetup {
    pub fn validate(&self) -> Result<()> {
        if self.gate_fd != 198
            || self.network_fd != self.limits.network_proxy.as_ref().map(|_| network::FD)
        {
            return Err(SandboxError::Invalid("invalid handoff descriptor".into()));
        }
        self.limits.validate()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bootstrap {
    pub parent_pid: u32,
    pub program: PathBuf,
    pub arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<SandboxSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionSetup>,
}

impl Bootstrap {
    pub fn encode(&self) -> Result<String> {
        self.validate()?;
        let wire = serde_json::to_string(self).map_err(fs_util::unavailable)?;
        if wire.len() > MAX_BOOTSTRAP_WIRE_BYTES {
            return Err(SandboxError::Invalid(
                "process-tree bootstrap exceeds 64KiB".into(),
            ));
        }
        Ok(wire)
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(sandbox) = &self.sandbox {
            sandbox.validate()?;
        }
        if let Some(session) = &self.session {
            session.validate()?;
        }
        // Guest image paths are POSIX even when this declaration is assembled
        // on another OS. Local programs and unsandboxed commands name host paths.
        let host_path_ok = host_absolute;
        let host_cwd_ok = |p: &Path| {
            host_path_ok(p)
                || (p.is_absolute()
                    && p.parent().is_none()
                    && host_path_ok(&p.join("nofy-root-check")))
        };
        let guest_path_ok = |p: &Path| {
            p.to_str().is_some_and(|s| {
                s.starts_with('/')
                    && s.len() <= 4096
                    && !s.chars().any(char::is_control)
                    && !s.split('/').any(|part| part == "..")
            })
        };
        let program_ok = match &self.sandbox {
            Some(SandboxSpec {
                runtime: RuntimeSpec::Image { .. },
                ..
            }) => guest_path_ok(&self.program),
            _ => host_path_ok(&self.program),
        };
        let cwd_ok = if self.sandbox.is_some() {
            guest_path_ok(&self.cwd)
        } else {
            host_cwd_ok(&self.cwd)
        };
        if self.parent_pid == 0
            || !program_ok
            || !cwd_ok
            || self.arguments.len() > 128
            || self
                .arguments
                .iter()
                .any(|s| s.len() > 4096 || s.contains('\0'))
            || self.arguments.iter().map(String::len).sum::<usize>() > 65536
            || self.environment.len() > 32
            || self
                .environment
                .iter()
                .any(|(k, v)| k.is_empty() || k.contains(['=', '\0']) || v.contains('\0'))
            || self
                .environment
                .iter()
                .map(|(k, v)| k.len() + v.len())
                .sum::<usize>()
                > 32768
        {
            return Err(SandboxError::Invalid("invalid supervised command".into()));
        }
        Ok(())
    }
}

/// Trusted launch input for a supervised one-shot process tree.
#[derive(Clone, Debug)]
pub struct Invocation {
    pub program: PathBuf,
    pub arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub cwd: PathBuf,
    pub input: Vec<u8>,
    pub timeout: Duration,
    /// Separate strict bound for each of stdout and stderr.
    pub output_limit: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExecOutput {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    #[serde(default)]
    pub stderr_truncated: bool,
}

impl ExecOutput {
    pub fn success(&self) -> bool {
        self.exit_code == Some(0) && self.signal.is_none()
    }
}

/// Bounded in-memory byte ring buffer with monotonic cursor tracking.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RingBuffer {
    pub offset: u64,
    pub data: Vec<u8>,
}

impl RingBuffer {
    pub fn append(&mut self, bytes: &[u8], limit: usize) {
        self.data.extend_from_slice(bytes);
        if self.data.len() > limit {
            let dropped = self.data.len() - limit;
            self.data.drain(..dropped);
            self.offset = self.offset.saturating_add(dropped as u64);
        }
    }

    pub fn end_cursor(&self) -> u64 {
        self.offset.saturating_add(self.data.len() as u64)
    }

    pub fn slice(&self, after_cursor: u64, limit: usize) -> StreamView {
        let end = self.end_cursor();
        let start = after_cursor.max(self.offset).min(end);
        let rel = (start - self.offset) as usize;
        let stop = rel.saturating_add(limit).min(self.data.len());
        let bytes = self.data.get(rel..stop).unwrap_or_default().to_vec();
        let next_cursor = start.saturating_add(bytes.len() as u64);
        StreamView {
            cursor: start,
            next_cursor,
            dropped_before: self.offset,
            data: bytes,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StreamView {
    pub cursor: u64,
    pub next_cursor: u64,
    pub dropped_before: u64,
    pub data: Vec<u8>,
}

impl StreamView {
    pub fn to_json(&self) -> Value {
        use base64::Engine;
        json!({
            "cursor": self.cursor,
            "next_cursor": self.next_cursor,
            "dropped_before": self.dropped_before,
            "data_base64": base64::engine::general_purpose::STANDARD.encode(&self.data),
            "text": String::from_utf8_lossy(&self.data),
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub session_id: String,
    pub revision: u64,
    pub state: String,
    pub terminal: bool,
    pub survive_host_restart: bool,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub eof: bool,
    pub last_input_seq: u64,
    pub stdout: StreamView,
    pub stderr: StreamView,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub revision: u64,
    pub state: String,
    pub terminal: bool,
    pub survive_host_restart: bool,
    pub eof: bool,
    pub stdout_cursor: u64,
    pub stderr_cursor: u64,
    pub last_input_seq: u64,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
}

/// Receipt for exact accepted input identity; only Committed proves write_all
/// and flush returned success. None/pending is never implied by a high-water mark.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputDeliveryState {
    Prepared,
    Committed,
    Uncertain,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInputReceipt {
    pub digest: String,
    pub state: InputDeliveryState,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WriteAck {
    pub session_id: String,
    pub input_seq: u64,
    pub deduplicated: bool,
    pub revision: u64,
    /// Missing on a legacy daemon, whose admission watermark is not proof.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_digest: Option<String>,
}

/// Redacts sensitive environment variable values from process diagnostic output.
pub fn redact_secrets(stderr: &[u8], truncated: bool, env: &BTreeMap<String, String>) -> String {
    let mut secrets: Vec<&String> = env
        .iter()
        .filter(|(key, value)| {
            !value.is_empty() && {
                let upper = key.to_ascii_uppercase();
                [
                    "API",
                    "AUTH",
                    "BEARER",
                    "COOKIE",
                    "CREDENTIAL",
                    "KEY",
                    "PASSWORD",
                    "PRIVATE",
                    "SECRET",
                    "TOKEN",
                ]
                .iter()
                .any(|word| upper.contains(word))
            }
        })
        .map(|(_, value)| value)
        .collect();
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let mut redacted = Vec::with_capacity(stderr.len());
    let mut remaining = stderr;
    while let Some((&first, rest)) = remaining.split_first() {
        if let Some(secret) = secrets.iter().find(|secret| {
            remaining.starts_with(secret.as_bytes())
                || (truncated && secret.as_bytes().starts_with(remaining))
        }) {
            redacted.extend_from_slice(b"[redacted]");
            let advance = secret.len().min(remaining.len());
            remaining = remaining.get(advance..).unwrap_or_default();
        } else {
            redacted.push(first);
            remaining = rest;
        }
    }
    String::from_utf8_lossy(&redacted).into_owned()
}

#[cfg(target_os = "linux")]
#[test]
fn opened_dependency_is_pinned_and_aliases_cannot_expose_private_state() {
    use super::LocalMount as Mount;
    use std::os::unix::fs::{MetadataExt, symlink};
    let private = tempfile::tempdir().unwrap();
    let public = tempfile::tempdir().unwrap();
    let path = public.path().join("dependency");
    let alias = public.path().join("alias");
    std::fs::write(&path, b"user module").unwrap();
    let mount = Mount {
        path: alias.clone(),
        execute: false,
    };
    symlink(&path, &alias).unwrap();
    let pinned = mount.open(private.path()).unwrap();
    let inode = pinned.metadata().unwrap().ino();
    std::fs::remove_file(&alias).unwrap();
    symlink(private.path(), &alias).unwrap();
    assert!(mount.open(private.path()).is_err());
    assert_eq!(pinned.metadata().unwrap().ino(), inode);
    let pipe = public.path().join("pipe");
    let name = std::ffi::CString::new(pipe.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    assert!(
        Mount {
            path: pipe,
            execute: false
        }
        .open(private.path())
        .is_err()
    );
}

#[cfg(test)]
mod bootstrap_path_tests {
    use super::*;

    #[test]
    fn bootstrap_checks_host_sources_and_guest_names_in_their_own_grammar() {
        let temp = tempfile::tempdir().unwrap();
        let private_root = temp.path().canonicalize().unwrap();
        let sandbox = SandboxSpec {
            root: private_root.join("loader").join("scratch").join("job"),
            artifact: private_root
                .join("loader")
                .join("artifacts")
                .join("trees")
                .join("artifact"),
            private_root: private_root.clone(),
            runtime: RuntimeSpec::Image {
                path: private_root
                    .join("loader")
                    .join("images")
                    .join("trees")
                    .join("image"),
                executable_files: vec!["bin/tool".into()],
            },
            directories: vec![],
        };
        let mut profile = Bootstrap {
            parent_pid: 1,
            program: "/bin/tool".into(),
            arguments: vec![],
            environment: BTreeMap::new(),
            cwd: "/nofy/scratch".into(),
            sandbox: Some(sandbox),
            session: None,
        };
        profile.validate().unwrap();
        let valid = profile.clone();
        profile.program = "relative/program".into();
        assert!(profile.validate().is_err());
        profile = valid.clone();
        profile.cwd = "/nofy/../outside".into();
        assert!(profile.validate().is_err());
        profile = valid.clone();
        profile.sandbox.as_mut().unwrap().root = private_root.join("other");
        assert!(profile.validate().is_err());

        profile = valid;
        profile.sandbox = None;
        profile.program = private_root.join("tool");
        profile.cwd = private_root.clone();
        profile.validate().unwrap();
        profile.program = PathBuf::from("relative/tool");
        assert!(profile.validate().is_err());
    }
}
