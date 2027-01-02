//! `DaemonClient` and `ProcessTreeManager`: single-track IPC client for `nofy-proc-daemon`.
//!
//! Every OS command, probe, process tree, and interactive PTY/stdio session routes
//! exclusively through `DaemonClient` to `nofy-proc-daemon`. There is no Host-local
//! direct spawn fallback.

mod helper;
mod manager;
mod sessions;
#[cfg(test)]
mod tests;
mod workers;

pub use helper::HelperBinding;
pub use manager::ProcessTreeManager;
pub use workers::QuiesceGuard;

#[cfg(unix)]
use crate::protocol::{StreamControl, read_frame, read_frame_sync, write_frame, write_frame_sync};
use crate::{
    confine, fs_util,
    protocol::{self, DaemonRequest, DaemonResponse},
    types::{
        CgroupConfig, ExecOutput, Invocation, NamespaceLimits, Result, SandboxError, SandboxSpec,
        SingleProcessProfile,
    },
};
use serde_json::Value;
#[cfg(unix)]
use std::fs::OpenOptions;
#[cfg(unix)]
use std::time::Instant;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 300;
#[cfg(unix)]
const DEFAULT_LEASE_TTL_MS: u64 = 60_000;
#[cfg(unix)]
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// Reply to an idle-only shutdown observation. Requested is not a
/// confirmation of physical daemon exit; NotListening is not process proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleShutdownOutcome {
    Requested,
    Busy,
    NotListening,
}

struct ClientInner {
    socket_dir: PathBuf,
    socket_path: PathBuf,
    watch_dir: Option<PathBuf>,
    cgroup_journal: Option<PathBuf>,
    helper: HelperBinding,
    idle_timeout_secs: u64,
}

/// Client for communicating with the resident `nofy-proc-daemon`.
#[derive(Clone)]
pub struct DaemonClient(Arc<ClientInner>);

/// A start can be rejected before delivery or lose the acknowledgement
/// after the daemon has created a live session. Never equate the two.
#[derive(Debug)]
pub struct SessionStartFailure {
    pub error: SandboxError,
    pub acknowledgement_unknown: bool,
}

impl SessionStartFailure {
    pub(super) fn rejected(error: SandboxError) -> Self {
        Self {
            error,
            acknowledgement_unknown: false,
        }
    }

    #[cfg(unix)]
    pub(super) fn unknown(error: SandboxError) -> Self {
        Self {
            error,
            acknowledgement_unknown: true,
        }
    }
}

impl DaemonClient {
    /// Opens a lazy `DaemonClient` anchored to a Host `state_dir`.
    /// Does not spawn `nofy-proc-daemon` until the first IPC call (or connects
    /// to an already-running daemon if its socket is live).
    pub fn open_for_state_dir(state_dir: &Path) -> Result<Self> {
        let canonical = std::fs::canonicalize(state_dir).map_err(fs_util::unavailable)?;
        let (socket_dir, socket_path) = protocol::socket_paths_for_state_dir(&canonical)?;
        let journal_dir = fs_util::directory(&canonical.join("loader").join("process-jobs"))?;
        Ok(Self(Arc::new(ClientInner {
            socket_dir,
            socket_path,
            watch_dir: Some(canonical),
            cgroup_journal: Some(journal_dir),
            helper: HelperBinding::default(),
            idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS,
        })))
    }

    /// Opens a `DaemonClient` anchored to a standalone cgroup journal directory,
    /// storing the Unix Domain Socket outside `journal_dir` so journal entries
    /// are never polluted.
    pub fn open_for_cgroup_journal(journal_dir: &Path) -> Result<Self> {
        let journal = fs_util::directory(journal_dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let meta = std::fs::symlink_metadata(&journal).map_err(fs_util::unavailable)?;
            // SAFETY: `geteuid` takes no pointer arguments and cannot fail per POSIX.
            let euid = unsafe { libc::geteuid() };
            if journal != journal_dir || meta.uid() != euid || (meta.mode() & 0o077) != 0 {
                return Err(SandboxError::Unavailable(
                    "process tree: journal requires an explicit private owner-only directory"
                        .into(),
                ));
            }
        }
        let (socket_dir, socket_path) = protocol::socket_paths_in_temp(&journal)?;
        Ok(Self(Arc::new(ClientInner {
            socket_dir,
            socket_path,
            watch_dir: Some(journal.clone()),
            cgroup_journal: Some(journal),
            helper: HelperBinding::default(),
            idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS,
        })))
    }

    /// Opens a `DaemonClient` pointing to an explicit socket path.
    pub fn open_for_socket(
        socket_path: PathBuf,
        watch_dir: Option<PathBuf>,
        cgroup_journal: Option<PathBuf>,
    ) -> Result<Self> {
        let parent = socket_path
            .parent()
            .ok_or_else(|| SandboxError::Invalid("socket path requires a parent dir".into()))?;
        let socket_dir = protocol::ensure_private_socket_dir(parent)?;
        let file_name = socket_path
            .file_name()
            .ok_or_else(|| SandboxError::Invalid("socket path requires a file name".into()))?;
        Ok(Self(Arc::new(ClientInner {
            socket_path: socket_dir.join(file_name),
            socket_dir,
            watch_dir,
            cgroup_journal,
            helper: HelperBinding::default(),
            idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS,
        })))
    }

    pub fn socket_path(&self) -> &Path {
        &self.0.socket_path
    }

    pub fn socket_dir(&self) -> &Path {
        &self.0.socket_dir
    }

    pub fn install_helper(&self, path: &Path) -> Result<()> {
        self.0.helper.install(path)
    }

    pub fn helper_ready(&self) -> bool {
        self.0.helper.bound()
    }

    pub fn helper_digest(&self) -> Option<&str> {
        self.0.helper.digest()
    }

    #[cfg(unix)]
    fn resolve_helper_path(&self) -> Result<PathBuf> {
        if self.0.helper.bound() {
            return self.0.helper.path();
        }
        let located = protocol::locate_daemon_binary()?;
        let _ = self.0.helper.install(&located);
        if self.0.helper.bound() {
            self.0.helper.path()
        } else {
            Ok(located)
        }
    }

    #[cfg(unix)]
    fn verify_bound_helper(&self) -> Result<()> {
        if self.0.helper.bound() {
            let _ = self.0.helper.path()?;
        }
        Ok(())
    }

    #[cfg(unix)]
    pub(super) fn verify_socket_path(&self) -> std::io::Result<()> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let meta = std::fs::symlink_metadata(&self.0.socket_path)?;
        if meta.file_type().is_symlink() || !meta.file_type().is_socket() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "daemon socket path must be a direct Unix socket",
            ));
        }
        // SAFETY: `geteuid` takes no pointer arguments and cannot fail per POSIX.
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "daemon socket owned by another UID",
            ));
        }
        Ok(())
    }

    #[cfg(unix)]
    pub(super) fn try_connect_existing_sync(
        &self,
    ) -> std::io::Result<std::os::unix::net::UnixStream> {
        use std::os::fd::AsRawFd;
        self.verify_socket_path()?;
        let stream = std::os::unix::net::UnixStream::connect(&self.0.socket_path)?;
        protocol::verify_peer_uid(stream.as_raw_fd())?;
        Ok(stream)
    }

    #[cfg(unix)]
    fn connect_or_spawn_sync(&self) -> Result<std::os::unix::net::UnixStream> {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        use std::os::unix::process::CommandExt;
        use std::process::Stdio;

        self.verify_bound_helper()?;
        if let Ok(stream) = self.try_connect_existing_sync() {
            return Ok(stream);
        }

        let _dir = protocol::ensure_private_socket_dir(&self.0.socket_dir)?;
        let lock_path = self.0.socket_dir.join("daemon.lock");
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&lock_path)
            .map_err(fs_util::unavailable)?;
        let lock_meta = lock_file.metadata().map_err(fs_util::unavailable)?;
        // SAFETY: `geteuid` takes no pointer arguments and cannot fail per POSIX.
        let euid = unsafe { libc::geteuid() };
        if !lock_meta.is_file() || lock_meta.uid() != euid {
            return Err(SandboxError::Unavailable(
                "daemon.lock must be a regular file owned by current UID".into(),
            ));
        }
        let _ = std::fs::set_permissions(&lock_path, std::fs::Permissions::from_mode(0o600));
        fs2::FileExt::lock_exclusive(&lock_file).map_err(fs_util::unavailable)?;

        // Re-check after acquiring lock in case a sibling just spawned the daemon.
        if let Ok(stream) = self.try_connect_existing_sync() {
            let _ = fs2::FileExt::unlock(&lock_file);
            return Ok(stream);
        }

        let helper_path = match self.resolve_helper_path() {
            Ok(path) => path,
            Err(err) => {
                let _ = fs2::FileExt::unlock(&lock_file);
                return Err(err);
            }
        };

        let mut command = std::process::Command::new(&helper_path);
        command
            .arg("--daemon")
            .arg("--daemonize")
            .arg("--socket")
            .arg(&self.0.socket_path)
            .arg("--idle-timeout-secs")
            .arg(self.0.idle_timeout_secs.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(watch_dir) = &self.0.watch_dir {
            command.arg("--watch-dir").arg(watch_dir);
        }
        if let Some(journal) = &self.0.cgroup_journal {
            command.arg("--cgroup-journal").arg(journal);
        }
        // SAFETY: Runs between `fork` and `exec` in the freshly spawned intermediate
        // launcher; `setsid()` is async-signal-safe and starts a detached session
        // before `--daemonize` performs the second fork to reparent to PID 1.
        unsafe {
            command.pre_exec(|| {
                let _ = libc::setsid();
                Ok(())
            });
        }

        // Owner: intermediate launcher process; synchronously waited and reaped below
        // after it double-forks the detached resident `nofy-proc-daemon`.
        #[allow(clippy::disallowed_methods)]
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(err) => {
                let _ = fs2::FileExt::unlock(&lock_file);
                return Err(SandboxError::Unavailable(format!(
                    "failed to spawn nofy-proc-daemon ({}): {err}",
                    helper_path.display()
                )));
            }
        };

        // Wait for the intermediate double-fork launcher to exit and reap it so
        // the Host process NEVER retains a `Zs` zombie child.
        let deadline = Instant::now() + Duration::from_secs(5);
        let launcher_exit = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        break Err(SandboxError::Unavailable(
                            "timed out waiting for nofy-proc-daemon launcher to daemonize".into(),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(fs_util::unavailable(err));
                }
            }
        };

        let result = match launcher_exit {
            Err(err) => Err(err),
            Ok(status) if !status.success() => Err(SandboxError::Unavailable(format!(
                "nofy-proc-daemon failed to start (status {status})"
            ))),
            Ok(_) => loop {
                if let Ok(stream) = self.try_connect_existing_sync() {
                    break Ok(stream);
                }
                if Instant::now() >= deadline {
                    break Err(SandboxError::Unavailable(
                        "timed out waiting for nofy-proc-daemon socket".into(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            },
        };
        let _ = fs2::FileExt::unlock(&lock_file);
        result
    }

    #[cfg(unix)]
    pub(super) async fn connect_or_spawn(&self) -> Result<tokio::net::UnixStream> {
        use std::os::fd::AsRawFd;
        self.verify_bound_helper()?;
        if self.verify_socket_path().is_ok()
            && let Ok(stream) = tokio::net::UnixStream::connect(&self.0.socket_path).await
            && protocol::verify_peer_uid(stream.as_raw_fd()).is_ok()
        {
            return Ok(stream);
        }
        let client = self.clone();
        let std_stream = tokio::task::spawn_blocking(move || client.connect_or_spawn_sync())
            .await
            .map_err(fs_util::unavailable)??;
        std_stream
            .set_nonblocking(true)
            .map_err(fs_util::unavailable)?;
        tokio::net::UnixStream::from_std(std_stream).map_err(fs_util::unavailable)
    }

    #[cfg(unix)]
    fn rpc_sync(&self, request: &DaemonRequest) -> Result<DaemonResponse> {
        let mut stream = self.connect_or_spawn_sync()?;
        write_frame_sync(&mut stream, request).map_err(fs_util::unavailable)?;
        let response: DaemonResponse =
            read_frame_sync(&mut stream).map_err(fs_util::unavailable)?;
        if let DaemonResponse::Error {
            error_kind,
            message,
        } = response
        {
            return Err(DaemonResponse::into_error(error_kind, message));
        }
        Ok(response)
    }

    #[cfg(not(unix))]
    fn rpc_sync(&self, _request: &DaemonRequest) -> Result<DaemonResponse> {
        Err(SandboxError::Unavailable(
            "isolation_unavailable: nofy-proc-daemon requires Unix Domain Sockets".into(),
        ))
    }

    #[cfg(unix)]
    pub(super) async fn rpc(&self, request: &DaemonRequest) -> Result<DaemonResponse> {
        let mut stream = self.connect_or_spawn().await?;
        write_frame(&mut stream, request)
            .await
            .map_err(fs_util::unavailable)?;
        let response: DaemonResponse = read_frame(&mut stream)
            .await
            .map_err(fs_util::unavailable)?;
        if let DaemonResponse::Error {
            error_kind,
            message,
        } = response
        {
            return Err(DaemonResponse::into_error(error_kind, message));
        }
        Ok(response)
    }

    #[cfg(not(unix))]
    pub(super) async fn rpc(&self, _request: &DaemonRequest) -> Result<DaemonResponse> {
        Err(SandboxError::Unavailable(
            "isolation_unavailable: nofy-proc-daemon requires Unix Domain Sockets".into(),
        ))
    }

    pub async fn ping(&self) -> Result<(u32, String)> {
        match self.rpc(&DaemonRequest::Ping).await? {
            DaemonResponse::Pong { pid, protocol } => Ok((pid, protocol)),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected daemon response: {other:?}"
            ))),
        }
    }

    /// Executes a real confined `--isolate-worker --probe` inside `nofy-proc-daemon`
    /// (synchronous IPC safe to call from any thread or Tokio flavor).
    pub fn probe_sync(
        &self,
        scratch_parent: &Path,
        private_root: &Path,
        cache_lease: Option<PathBuf>,
    ) -> Result<Value> {
        let probe_policy = confine::confinement(&SingleProcessProfile {
            scratch: scratch_parent.to_path_buf(),
            scratch_files: vec![],
            read_only: vec![],
            runtime_roots: vec![],
            local_paths: vec![],
            directories: vec![],
            private_root: private_root.to_path_buf(),
            parent_pid: 1,
            cpu_seconds: 2,
            environment: BTreeMap::new(),
            cache_lease: cache_lease.clone(),
        });
        nofy_isolation::admit(&confine::worker_probe(), &probe_policy).map_err(|err| {
            SandboxError::Unavailable(format!("required process isolation is unavailable: {err}"))
        })?;
        match self.rpc_sync(&DaemonRequest::Probe {
            scratch_parent: scratch_parent.to_path_buf(),
            private_root: private_root.to_path_buf(),
            cache_lease,
        })? {
            DaemonResponse::Probe { result, .. } => Ok(result),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected daemon probe response: {other:?}"
            ))),
        }
    }

    pub fn cgroup_preflight_sync(&self, config: &CgroupConfig) -> Result<()> {
        match self.rpc_sync(&DaemonRequest::CgroupPreflight {
            config: config.clone(),
        })? {
            DaemonResponse::Ok => Ok(()),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected daemon response: {other:?}"
            ))),
        }
    }

    pub fn cgroup_pending_sync(&self) -> Result<usize> {
        match self.rpc_sync(&DaemonRequest::CgroupPending)? {
            DaemonResponse::Count { count } => Ok(count),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected daemon response: {other:?}"
            ))),
        }
    }

    pub fn cgroup_recover_sync(&self) -> Result<()> {
        match self.rpc_sync(&DaemonRequest::CgroupRecover)? {
            DaemonResponse::Ok => Ok(()),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected daemon response: {other:?}"
            ))),
        }
    }

    #[cfg(unix)]
    async fn run_oneshot_exec(
        &self,
        req: &DaemonRequest,
        cancel: CancellationToken,
        response_label: &str,
    ) -> Result<ExecOutput> {
        let mut stream = self.connect_or_spawn().await?;
        write_frame(&mut stream, req)
            .await
            .map_err(fs_util::unavailable)?;
        let (mut reader, mut writer) = stream.into_split();

        let heartbeat = async {
            let mut ticker = tokio::time::interval(HEARTBEAT_INTERVAL);
            ticker.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        let _ = write_frame(&mut writer, &StreamControl::Cancel).await;
                        break;
                    }
                    _ = ticker.tick() => {
                        if write_frame(&mut writer, &StreamControl::Heartbeat).await.is_err() {
                            break;
                        }
                    }
                }
            }
        };

        let response = tokio::select! {
            res = read_frame::<_, DaemonResponse>(&mut reader) => res,
            _ = async {
                heartbeat.await;
                std::future::pending::<()>().await
            } => Err(std::io::Error::other("daemon heartbeat terminated unexpectedly")),
        }
        .map_err(fs_util::unavailable)?;

        match response {
            DaemonResponse::Exec {
                exit_code,
                signal,
                stdout,
                stderr,
                stderr_truncated,
            } => Ok(ExecOutput {
                exit_code,
                signal,
                stdout,
                stderr,
                stderr_truncated,
            }),
            DaemonResponse::Error {
                error_kind,
                message,
            } => Err(DaemonResponse::into_error(error_kind, message)),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected {response_label} daemon response: {other:?}"
            ))),
        }
    }

    /// Executes a confined single-process command via `nofy-proc-daemon`.
    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    pub async fn run_single_process(
        &self,
        profile: SingleProcessProfile,
        program: PathBuf,
        arguments: Vec<String>,
        cwd: PathBuf,
        input: Vec<u8>,
        timeout: Duration,
        stdout_limit: usize,
        stderr_limit: usize,
        cancel: CancellationToken,
    ) -> Result<ExecOutput> {
        let req = DaemonRequest::RunSingleProcess {
            profile,
            program,
            arguments,
            cwd,
            input,
            timeout_ms: timeout.as_millis().clamp(1, 600_000) as u64,
            stdout_limit,
            stderr_limit,
            lease_ttl_ms: DEFAULT_LEASE_TTL_MS,
        };
        self.run_oneshot_exec(&req, cancel, "single-process").await
    }

    #[cfg(not(unix))]
    #[allow(clippy::too_many_arguments)]
    pub async fn run_single_process(
        &self,
        _profile: SingleProcessProfile,
        _program: PathBuf,
        _arguments: Vec<String>,
        _cwd: PathBuf,
        _input: Vec<u8>,
        _timeout: Duration,
        _stdout_limit: usize,
        _stderr_limit: usize,
        _cancel: CancellationToken,
    ) -> Result<ExecOutput> {
        Err(SandboxError::Unavailable(
            "isolation_unavailable: single-process confinement requires Linux".into(),
        ))
    }

    /// Executes a one-shot namespace process tree via `nofy-proc-daemon`.
    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    pub async fn run_namespace_one_shot(
        &self,
        invocation: Invocation,
        sandbox: SandboxSpec,
        limits: NamespaceLimits,
        cancel: CancellationToken,
    ) -> Result<ExecOutput> {
        limits.validate()?;
        if !(Duration::from_millis(1)..=Duration::from_secs(600)).contains(&invocation.timeout)
            || invocation.input.len() > 8 * 1024 * 1024
            || !(1..=8 * 1024 * 1024).contains(&invocation.output_limit)
        {
            return Err(SandboxError::Invalid(
                "invalid supervised IO or launch bounds".into(),
            ));
        }
        let req = DaemonRequest::RunProcessTree {
            cgroup: None,
            program: invocation.program,
            arguments: invocation.arguments,
            environment: invocation.environment,
            cwd: invocation.cwd,
            input: invocation.input,
            timeout_ms: invocation.timeout.as_millis().clamp(1, 600_000) as u64,
            output_limit: invocation.output_limit,
            sandbox: Some(sandbox),
            namespace_limits: Some(limits),
            lease_ttl_ms: DEFAULT_LEASE_TTL_MS,
        };
        self.run_oneshot_exec(&req, cancel, "namespace one-shot")
            .await
    }

    #[cfg(not(unix))]
    pub async fn run_namespace_one_shot(
        &self,
        _invocation: Invocation,
        _sandbox: SandboxSpec,
        _limits: NamespaceLimits,
        _cancel: CancellationToken,
    ) -> Result<ExecOutput> {
        Err(SandboxError::Unavailable(
            "isolation_unavailable: namespace process execution requires Linux".into(),
        ))
    }

    /// Ask an existing daemon to stop only if it can atomically prove
    /// no other admitted connections, one-shots, live sessions or journal
    /// entries. Never spawns a daemon and never falls back to cancellation.
    #[cfg(unix)]
    pub async fn shutdown_idle_if_running(&self) -> Result<IdleShutdownOutcome> {
        use std::io::ErrorKind;
        use std::os::fd::AsRawFd;
        match self.verify_socket_path() {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Ok(IdleShutdownOutcome::NotListening);
            }
            Err(error) => return Err(fs_util::unavailable(error)),
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut stream = match tokio::net::UnixStream::connect(&self.0.socket_path).await {
                Ok(stream) => stream,
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::NotFound | ErrorKind::ConnectionRefused
                    ) =>
                {
                    return Ok(IdleShutdownOutcome::NotListening);
                }
                Err(error) => return Err(fs_util::unavailable(error)),
            };
            protocol::verify_peer_uid(stream.as_raw_fd()).map_err(fs_util::unavailable)?;
            write_frame(&mut stream, &DaemonRequest::ShutdownIdle)
                .await
                .map_err(fs_util::unavailable)?;
            match read_frame(&mut stream)
                .await
                .map_err(fs_util::unavailable)?
            {
                DaemonResponse::IdleShutdown { requested: true } => {
                    Ok(IdleShutdownOutcome::Requested)
                }
                DaemonResponse::IdleShutdown { requested: false } => Ok(IdleShutdownOutcome::Busy),
                DaemonResponse::Error {
                    error_kind,
                    message,
                } => Err(DaemonResponse::into_error(error_kind, message)),
                _ => Err(SandboxError::Unavailable(
                    "unexpected idle shutdown response".into(),
                )),
            }
        })
        .await
        .map_err(|_| SandboxError::Unavailable("idle shutdown observation timed out".into()))?
    }

    #[cfg(not(unix))]
    pub async fn shutdown_idle_if_running(&self) -> Result<IdleShutdownOutcome> {
        Err(SandboxError::Unavailable(
            "isolation_unavailable: idle shutdown requires Unix Domain Sockets".into(),
        ))
    }

    /// Requests the daemon to shut down (when `force == false`, stays alive if
    /// any `survive_host_restart: true` sessions are still running).
    pub async fn shutdown_daemon(&self, force: bool) -> Result<()> {
        #[cfg(unix)]
        if self.try_connect_existing_sync().is_err() {
            return Ok(());
        }
        match self.rpc(&DaemonRequest::Shutdown { force }).await? {
            DaemonResponse::Ok => Ok(()),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected shutdown response: {other:?}"
            ))),
        }
    }
}
