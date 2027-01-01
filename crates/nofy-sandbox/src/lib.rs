//! Layer 1 OS sandbox confinement, unified BPF seccomp, and resident `nofy-proc-daemon`.
//!
//! Strict dependency closure: `{nofy-sandbox, nofy-isolation, nofy-fs, nofy-tty-utils}`.
//! Zero `nofy-agent-*`, zero SQLite, zero HTTP framework dependencies.

pub mod bootstrap;
pub mod cgroup;
pub mod client;
pub mod confine;
pub mod daemon;
pub mod fs_util;
pub mod io;
pub mod isolation;
pub mod network;
pub mod protocol;
pub mod sandbox_fs;
pub mod seccomp;
pub mod types;

pub use client::{
    DaemonClient, HelperBinding, IdleShutdownOutcome, ProcessTreeManager, QuiesceGuard,
    SessionStartFailure,
};
pub use confine::{
    admit_sandbox, cgroup_v2_mounted, platform_supported, supports_cache_maintenance,
    supports_runtime_image_host, supports_runtime_image_platform, tree_probe,
    worker_isolation_report, worker_probe,
};
pub use isolation::landlock_abi;
pub use protocol::locate_daemon_binary;
pub use types::{
    Bootstrap, CgroupConfig, CgroupLimits, DIRECTORY_ENV_PREFIX, DirectoryAccess, DirectoryGrant,
    ExecOutput, FilesystemMode, GUEST_DIRECTORIES_ROOT, InputDeliveryState, Invocation, LocalMount,
    NamespaceLimits, PROCESS_SANDBOX_FACTORY, ProcessSandboxConfig, ResolvedBackend, Result,
    RingBuffer, RuntimeSpec, SandboxBackend, SandboxError, SandboxProcesses, SandboxSpec,
    SessionInputReceipt, SessionSetup, SessionSnapshot, SessionSummary, SingleProcessProfile,
    StreamView, WriteAck, redact_secrets, validate_cgroup_root_syntax, validate_local_mounts,
    validate_public_local_path,
};
