//! Resident `nofy-proc-daemon` server implementation.
//!
//! Architectural invariants:
//! - Runs detached from Host via `setsid()`.
//! - Listens on a `0600` Unix Domain Socket inside a `0700` directory with
//!   mandatory peer-UID validation (`SO_PEERCRED` / `getpeereid`).
//! - Binds `PR_SET_PDEATHSIG(SIGKILL)` of every child process & PTY strictly
//!   to `nofy-proc-daemon` PID (never Host PID).
//! - Holds ONLY pure in-memory session/PTY state, bounded ring output buffers,
//!   and monotonic `input_seq` dedup receipts (zero SQLite, zero disk ledger).

use crate::{
    confine, fs_util, isolation,
    protocol::{
        self, DaemonRequest, DaemonResponse, PROTOCOL_VERSION, StreamControl, read_frame,
        write_frame,
    },
    types::{
        Bootstrap, CgroupConfig, ExecOutput, InputDeliveryState, NamespaceLimits, Result,
        RingBuffer, SandboxError, SandboxSpec, SessionInputReceipt, SessionSetup, SessionSnapshot,
        SessionSummary, SingleProcessProfile, WriteAck,
    },
};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const MAX_SESSIONS: usize = 32;
const MAX_INPUT_RECEIPTS: usize = 4096;
const TERMINAL_SESSION_TTL: Duration = Duration::from_secs(3600);
const MAX_TERMINAL_SESSIONS: usize = 128;
const MIN_LEASE_TTL_MS: u64 = 1_000;
const MAX_LEASE_TTL_MS: u64 = 120_000;
const DEFAULT_LEASE_TTL_MS: u64 = 60_000;
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub cgroup_journal: Option<PathBuf>,
    pub watch_dir: Option<PathBuf>,
    pub idle_timeout_secs: u64,
    pub daemonize: bool,
}

fn resolve_lease_ttl(lease_ttl_ms: u64) -> Result<Duration> {
    if !(MIN_LEASE_TTL_MS..=MAX_LEASE_TTL_MS).contains(&lease_ttl_ms) {
        return Err(SandboxError::Invalid(format!(
            "lease_ttl_ms must be between {MIN_LEASE_TTL_MS} and {MAX_LEASE_TTL_MS} (got {lease_ttl_ms})"
        )));
    }
    Ok(Duration::from_millis(lease_ttl_ms))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

#[cfg(unix)]
#[derive(Debug)]
pub(crate) struct BoundDaemonSocket {
    listener: std::os::unix::net::UnixListener,
    path: PathBuf,
    identity: (u64, u64),
}

#[cfg(unix)]
pub(crate) fn bind_daemon_socket(
    raw_socket_path: &std::path::Path,
) -> Result<Option<BoundDaemonSocket>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

    let socket_dir = raw_socket_path
        .parent()
        .ok_or_else(|| SandboxError::Invalid("socket path must have a parent directory".into()))?;
    let socket_dir = protocol::ensure_private_socket_dir(socket_dir)?;
    let socket_file_name = raw_socket_path
        .file_name()
        .ok_or_else(|| SandboxError::Invalid("socket path must include a file name".into()))?;
    let socket_path = socket_dir.join(socket_file_name);

    // SAFETY: `geteuid` takes no pointer arguments and cannot fail per POSIX.
    let euid = unsafe { libc::geteuid() };

    // Inspect without following symlinks so a pre-planted symlink or regular
    // file can never trick the daemon into clobbering or accepting an alien target.
    match std::fs::symlink_metadata(&socket_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(SandboxError::Unavailable(
                    "refusing symlink at daemon socket path".into(),
                ));
            }
            if !meta.file_type().is_socket() {
                return Err(SandboxError::Unavailable(
                    "refusing non-socket entry at daemon socket path".into(),
                ));
            }
            if meta.uid() != euid {
                return Err(SandboxError::Unavailable(
                    "refusing daemon socket owned by another UID".into(),
                ));
            }
            match std::os::unix::net::UnixStream::connect(&socket_path) {
                Ok(stream) => {
                    protocol::verify_peer_uid(stream.as_raw_fd()).map_err(|err| {
                        SandboxError::Unavailable(format!(
                            "existing daemon socket failed peer UID verification: {err}"
                        ))
                    })?;
                    return Ok(None);
                }
                Err(_) => {
                    std::fs::remove_file(&socket_path).map_err(fs_util::unavailable)?;
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(fs_util::unavailable(err)),
    }

    // Bind synchronously before starting Tokio, under umask 0077 so the socket
    // inode is never world- or group-accessible even for a microsecond.
    // SAFETY: Single-threaded before Tokio runtime starts; umask is immediately restored.
    let previous_mask = unsafe { libc::umask(0o077) };
    let bind_result = std::os::unix::net::UnixListener::bind(&socket_path);
    // SAFETY: Restores the previous process umask immediately after bind.
    unsafe {
        libc::umask(previous_mask);
    }
    let std_listener = bind_result.map_err(fs_util::unavailable)?;

    let sock_meta = std::fs::symlink_metadata(&socket_path).map_err(fs_util::unavailable)?;
    if sock_meta.file_type().is_symlink()
        || !sock_meta.file_type().is_socket()
        || sock_meta.uid() != euid
    {
        return Err(SandboxError::Unavailable(
            "bound daemon socket failed post-bind identity verification".into(),
        ));
    }
    std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
        .map_err(fs_util::unavailable)?;
    std_listener
        .set_nonblocking(true)
        .map_err(fs_util::unavailable)?;

    let bound_identity = (sock_meta.dev(), sock_meta.ino());
    Ok(Some(BoundDaemonSocket {
        listener: std_listener,
        path: socket_path,
        identity: bound_identity,
    }))
}

#[cfg(unix)]
pub fn run_daemon(config: DaemonConfig) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    // Detach into our own session so Host signals/process-group exits never hit us.
    // Ignore EPERM if the spawner already invoked `setsid` in `pre_exec`.
    // SAFETY: `setsid` takes no pointer arguments; EPERM when already leader is benign.
    unsafe {
        let _ = libc::setsid();
    }

    let Some(BoundDaemonSocket {
        listener: std_listener,
        path: socket_path,
        identity: bound_identity,
    }) = bind_daemon_socket(&config.socket_path)?
    else {
        return Ok(());
    };

    // Double-fork before building Tokio so the resident daemon is immediately
    // reparented to PID 1 / subreaper and can never leave `Zs` zombies in the
    // Host's child table when it exits.
    if config.daemonize {
        // SAFETY: Strictly single-threaded before Tokio starts; parent calls
        // `_exit(0)` immediately so `std_listener` remains open in the grandchild
        // and the spawner synchronously reaps this intermediate child.
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(fs_util::unavailable(std::io::Error::last_os_error()));
        }
        if pid > 0 {
            // SAFETY: Async-signal-safe immediate exit of intermediate child.
            unsafe {
                libc::_exit(0);
            }
        }
    }

    // Pin our own executable descriptor so worker spawns survive atomic hot upgrades.
    let (own_exe, own_exe_file) = pin_own_executable()?;

    #[cfg(target_os = "linux")]
    let cgroup_store = config
        .cgroup_journal
        .as_deref()
        .map(crate::cgroup::linux::CgroupStore::open)
        .transpose()?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .map_err(fs_util::unavailable)?;

    runtime.block_on(async move {
        let listener =
            tokio::net::UnixListener::from_std(std_listener).map_err(fs_util::unavailable)?;
        let state = Arc::new(DaemonState {
            own_exe,
            _own_exe_file: own_exe_file,
            #[cfg(target_os = "linux")]
            cgroup_store,
            sessions: Mutex::new(BTreeMap::new()),
            session_slots: Arc::new(Semaphore::new(MAX_SESSIONS)),
            active_one_shots: AtomicUsize::new(0),
            active_conns: AtomicUsize::new(0),
            #[cfg(unix)]
            admission: Mutex::new(()),
            last_activity_ms: AtomicU64::new(now_ms()),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
        });

        let watch_state = state.clone();
        let watch_socket = socket_path.clone();
        let watch_dir = config.watch_dir.clone();
        let idle_timeout_ms = config.idle_timeout_secs.saturating_mul(1000);
        let watchdog = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(250));
            loop {
                tokio::select! {
                    _ = watch_state.stop.cancelled() => break,
                    _ = interval.tick() => {
                        let sock_ok = std::fs::symlink_metadata(&watch_socket)
                            .map(|m| (m.dev(), m.ino()) == bound_identity)
                            .unwrap_or(false);
                        let dir_ok = watch_dir
                            .as_ref()
                            .map(|d| d.exists())
                            .unwrap_or(true);
                        if !sock_ok || !dir_ok {
                            if let Err(err) = watch_state.cancel_all_sessions(true) {
                                eprintln!(
                                    "nofy-proc-daemon: watchdog failed to cancel sessions: {err}"
                                );
                            }
                            watch_state.stop.cancel();
                            break;
                        }
                        if let Err(err) = watch_state.prune_terminal_sessions() {
                            eprintln!(
                                "nofy-proc-daemon: watchdog detected poisoned session state: {err}"
                            );
                            watch_state.stop.cancel();
                            break;
                        }
                        if idle_timeout_ms > 0
                            && matches!(watch_state.try_stop_idle(0, Some(idle_timeout_ms)), Ok(true))
                        {
                            break;
                        }
                    }
                }
            }
        });

        loop {
            tokio::select! {
                biased;
                _ = state.stop.cancelled() => break,
                accepted = listener.accept() => {
                    let (stream, _) = match accepted {
                        Ok(pair) => pair,
                        Err(error) => {
                            if error.kind() == std::io::ErrorKind::Interrupted {
                                continue;
                            }
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            continue;
                        }
                    };
                    if !state.admit_connection()? {
                        break;
                    }
                    let state_conn = state.clone();
                    state.tasks.spawn(async move {
                        handle_connection(state_conn, stream).await;
                    });
                }
            }
        }

        watchdog.abort();
        state.tasks.close();
        let _ = tokio::time::timeout(Duration::from_secs(10), state.tasks.wait()).await;

        // Clean up the bound socket only if it still refers to our inode.
        if let Ok(meta) = std::fs::symlink_metadata(&socket_path)
            && (meta.dev(), meta.ino()) == bound_identity
        {
            let _ = std::fs::remove_file(&socket_path);
        }
        #[cfg(target_os = "linux")]
        if let Some(store) = &state.cgroup_store {
            let _ = store.recover();
        }
        Ok(())
    })
}

#[cfg(not(unix))]
pub fn run_daemon(_config: DaemonConfig) -> Result<()> {
    Err(SandboxError::Unavailable(
        "isolation_unavailable: nofy-proc-daemon requires Unix Domain Sockets".into(),
    ))
}

#[cfg(unix)]
fn pin_own_executable() -> Result<(PathBuf, Option<std::fs::File>)> {
    #[cfg(target_os = "linux")]
    {
        // Opening the kernel link pins the running image even if its installation
        // was replaced before daemon startup. Reading the link only gives a name.
        let file = std::fs::File::open("/proc/self/exe").map_err(|error| {
            SandboxError::Unavailable(format!(
                "cannot open running daemon at /proc/self/exe: {error}"
            ))
        })?;
        let path = nofy_fs::path::pinned_executable_path(&file).ok_or_else(|| {
            SandboxError::Unavailable(
                "cannot address the running daemon through /proc/self/fd".into(),
            )
        })?;
        Ok((path, Some(file)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok((std::env::current_exe().map_err(fs_util::unavailable)?, None))
    }
}

struct DaemonState {
    own_exe: PathBuf,
    _own_exe_file: Option<std::fs::File>,
    #[cfg(target_os = "linux")]
    cgroup_store: Option<crate::cgroup::linux::CgroupStore>,
    sessions: Mutex<BTreeMap<String, Arc<LiveSession>>>,
    session_slots: Arc<Semaphore>,
    active_one_shots: AtomicUsize,
    active_conns: AtomicUsize,
    // Serialize listener admission with the idle-only stop decision.
    #[cfg(unix)]
    admission: Mutex<()>,
    last_activity_ms: AtomicU64,
    stop: CancellationToken,
    tasks: TaskTracker,
}

impl DaemonState {
    #[cfg(unix)]
    fn admit_connection(&self) -> Result<bool> {
        let _admission = self.admission.lock().map_err(|_| {
            SandboxError::Unavailable("daemon connection admission poisoned".into())
        })?;
        if self.stop.is_cancelled() {
            return Ok(false);
        }
        // Count accepted sockets before spawning their async handler. An
        // idle-stop command cannot race an accepted but unpolled request.
        self.active_conns.fetch_add(1, Ordering::AcqRel);
        self.touch();
        Ok(true)
    }

    #[cfg(unix)]
    fn try_stop_idle(&self, own_connections: usize, min_idle_ms: Option<u64>) -> Result<bool> {
        let _admission = self.admission.lock().map_err(|_| {
            SandboxError::Unavailable("daemon connection admission poisoned".into())
        })?;
        if self.stop.is_cancelled()
            || self.active_conns.load(Ordering::Acquire) != own_connections
            || self.active_one_shots.load(Ordering::Acquire) != 0
            || self.has_non_terminal_sessions()?
            || min_idle_ms.is_some_and(|ms| {
                now_ms().saturating_sub(self.last_activity_ms.load(Ordering::Acquire)) < ms
            })
        {
            return Ok(false);
        }
        // A journal entry is evidence of owned or unresolved process work.
        // An idle-only request must not trigger a recovery sweep.
        #[cfg(target_os = "linux")]
        if let Some(store) = &self.cgroup_store
            && store.pending()? != 0
        {
            return Ok(false);
        }
        self.stop.cancel();
        Ok(true)
    }

    fn touch(&self) {
        self.last_activity_ms.store(now_ms(), Ordering::Release);
    }

    fn lock_sessions(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, BTreeMap<String, Arc<LiveSession>>>> {
        self.sessions
            .lock()
            .map_err(|_| SandboxError::Unavailable("daemon session registry mutex poisoned".into()))
    }

    fn has_non_terminal_sessions(&self) -> Result<bool> {
        let guard = self.lock_sessions()?;
        for session in guard.values() {
            let rec = session.lock_state()?;
            if !rec.is_terminal() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn cancel_all_sessions(&self, include_surviving: bool) -> Result<()> {
        let targets: Vec<Arc<LiveSession>> = {
            let guard = self.lock_sessions()?;
            guard
                .values()
                .filter(|s| include_surviving || !s.survive_host_restart)
                .cloned()
                .collect()
        };
        for session in targets {
            session.stop.cancel();
        }
        Ok(())
    }

    fn prune_terminal_sessions(&self) -> Result<()> {
        let now = now_ms();
        let ttl_ms = TERMINAL_SESSION_TTL.as_millis() as u64;
        let mut guard = self.lock_sessions()?;
        let mut terminal_ids: Vec<(u64, String)> = Vec::new();
        for (id, entry) in guard.iter() {
            let rec = entry.lock_state()?;
            if rec.is_terminal() {
                terminal_ids.push((rec.finished_at_ms.unwrap_or(0), id.clone()));
            }
        }
        terminal_ids.sort();
        let mut remaining = terminal_ids.len();
        for (finished, id) in terminal_ids {
            let expired = finished > 0 && now.saturating_sub(finished) >= ttl_ms;
            if expired || remaining > MAX_TERMINAL_SESSIONS {
                guard.remove(&id);
                remaining = remaining.saturating_sub(1);
            }
        }
        Ok(())
    }
}

struct SessionData {
    session_id: String,
    launch_digest: String,
    terminal: bool,
    survive_host_restart: bool,
    revision: u64,
    state: String,
    exit_code: Option<i32>,
    error: Option<String>,
    stdout: RingBuffer,
    stderr: RingBuffer,
    last_input_seq: u64,
    input_receipts: BTreeMap<u64, SessionInputReceipt>,
    finished_at_ms: Option<u64>,
}

impl SessionData {
    fn is_terminal(&self) -> bool {
        !matches!(self.state.as_str(), "starting" | "running")
    }

    fn input_ack(&self, input_seq: u64, digest: &str) -> Result<Option<WriteAck>> {
        let Some(receipt) = self.input_receipts.get(&input_seq) else {
            return Ok(None);
        };
        if receipt.digest != digest {
            return Err(SandboxError::Conflict(
                "input_seq reused with different payload".into(),
            ));
        }
        if receipt.state != InputDeliveryState::Committed {
            return Err(SandboxError::Unavailable(format!(
                "input delivery is {:?}; inspect the exact receipt, do not resend",
                receipt.state
            )));
        }
        Ok(Some(WriteAck {
            session_id: self.session_id.clone(),
            input_seq,
            deduplicated: true,
            revision: self.revision,
            confirmed_digest: Some(receipt.digest.clone()),
        }))
    }

    fn finish_input(&mut self, input_seq: u64, committed: bool) -> Result<()> {
        let receipt = self.input_receipts.get_mut(&input_seq).ok_or_else(|| {
            SandboxError::Unavailable("missing admitted input receipt; delivery unconfirmed".into())
        })?;
        // A confirmed write must not be downgraded by an acknowledgement loss.
        if receipt.state != InputDeliveryState::Committed {
            receipt.state = if committed {
                InputDeliveryState::Committed
            } else {
                InputDeliveryState::Uncertain
            };
            self.revision += 1;
        }
        Ok(())
    }

    fn mark_pending_inputs_uncertain(&mut self) {
        for receipt in self.input_receipts.values_mut() {
            if receipt.state == InputDeliveryState::Prepared {
                receipt.state = InputDeliveryState::Uncertain;
            }
        }
    }

    fn snapshot(&self, stdout_after: u64, stderr_after: u64, limit: usize) -> SessionSnapshot {
        let limit = limit.clamp(1, 1024 * 1024);
        SessionSnapshot {
            session_id: self.session_id.clone(),
            revision: self.revision,
            state: self.state.clone(),
            terminal: self.terminal,
            survive_host_restart: self.survive_host_restart,
            exit_code: self.exit_code,
            error: self.error.clone(),
            eof: self.is_terminal(),
            last_input_seq: self.last_input_seq,
            stdout: self.stdout.slice(stdout_after, limit),
            stderr: self.stderr.slice(stderr_after, limit),
        }
    }

    fn summary(&self) -> SessionSummary {
        SessionSummary {
            session_id: self.session_id.clone(),
            revision: self.revision,
            state: self.state.clone(),
            terminal: self.terminal,
            survive_host_restart: self.survive_host_restart,
            eof: self.is_terminal(),
            stdout_cursor: self.stdout.end_cursor(),
            stderr_cursor: self.stderr.end_cursor(),
            last_input_seq: self.last_input_seq,
            exit_code: self.exit_code,
            error: self.error.clone(),
        }
    }
}

enum SessionCmd {
    Write {
        input_seq: u64,
        bytes: Vec<u8>,
        eof: bool,
        reply: oneshot::Sender<Result<()>>,
    },
    Resize {
        rows: u16,
        columns: u16,
        reply: oneshot::Sender<Result<()>>,
    },
}

struct LiveSession {
    survive_host_restart: bool,
    state: Mutex<SessionData>,
    commands: mpsc::Sender<SessionCmd>,
    /// Serializes admission and queue publication, not wait-for-delivery.
    input_order: tokio::sync::Mutex<()>,
    changed: Arc<Notify>,
    stop: CancellationToken,
}

impl LiveSession {
    fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, SessionData>> {
        self.state
            .lock()
            .map_err(|_| SandboxError::Unavailable("daemon session state mutex poisoned".into()))
    }
}

#[cfg(unix)]
async fn handle_connection(state: Arc<DaemonState>, stream: tokio::net::UnixStream) {
    use std::os::fd::AsRawFd;

    // Connection admission has already been counted by the accept loop.
    let _conn_guard = ConnGuard(state.clone());
    // Mandatory peer UID validation before reading a single byte.
    if protocol::verify_peer_uid(stream.as_raw_fd()).is_err() {
        return;
    }

    let (mut reader, mut writer) = stream.into_split();
    let request: DaemonRequest = tokio::select! {
        biased;
        _ = state.stop.cancelled() => return,
        res = tokio::time::timeout(FIRST_FRAME_TIMEOUT, read_frame(&mut reader)) => match res {
            Ok(Ok(req)) => req,
            _ => return,
        },
    };
    state.touch();

    match request {
        DaemonRequest::Ping => {
            let _ = write_frame(
                &mut writer,
                &DaemonResponse::Pong {
                    pid: std::process::id(),
                    protocol: PROTOCOL_VERSION.into(),
                },
            )
            .await;
        }
        DaemonRequest::Probe {
            scratch_parent,
            private_root,
            cache_lease,
        } => {
            let response =
                match handle_probe(&state, scratch_parent, private_root, cache_lease).await {
                    Ok(result) => DaemonResponse::Probe {
                        result,
                        pid: std::process::id(),
                    },
                    Err(err) => DaemonResponse::from_error(err),
                };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::RunSingleProcess {
            profile,
            program,
            arguments,
            cwd,
            input,
            timeout_ms,
            stdout_limit,
            stderr_limit,
            lease_ttl_ms,
        } => {
            handle_single_process(
                &state,
                &mut reader,
                &mut writer,
                profile,
                program,
                arguments,
                cwd,
                input,
                timeout_ms,
                stdout_limit,
                stderr_limit,
                lease_ttl_ms,
            )
            .await;
        }
        DaemonRequest::RunProcessTree {
            cgroup,
            program,
            arguments,
            environment,
            cwd,
            input,
            timeout_ms,
            output_limit,
            sandbox,
            namespace_limits,
            lease_ttl_ms,
        } => {
            handle_process_tree(
                &state,
                &mut reader,
                &mut writer,
                cgroup,
                program,
                arguments,
                environment,
                cwd,
                input,
                timeout_ms,
                output_limit,
                sandbox,
                namespace_limits,
                lease_ttl_ms,
            )
            .await;
        }
        DaemonRequest::CgroupPreflight { config } => {
            let response = match tokio::task::spawn_blocking(move || config.preflight()).await {
                Ok(Ok(())) => DaemonResponse::Ok,
                Ok(Err(err)) => DaemonResponse::from_error(err),
                Err(err) => DaemonResponse::from_error(fs_util::unavailable(err)),
            };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::CgroupPending => {
            let response = handle_cgroup_pending(&state).await;
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::CgroupRecover => {
            let response = handle_cgroup_recover(&state).await;
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::SessionStart {
            session_id,
            program,
            arguments,
            environment,
            cwd,
            sandbox,
            limits,
            timeout_ms,
            output_limit,
            terminal,
            rows,
            columns,
            survive_host_restart,
        } => {
            let response = match handle_session_start(
                &state,
                session_id,
                program,
                arguments,
                environment,
                cwd,
                sandbox,
                limits,
                timeout_ms,
                output_limit,
                terminal,
                rows,
                columns,
                survive_host_restart,
            )
            .await
            {
                Ok(snapshot) => DaemonResponse::Session(snapshot),
                Err(err) => DaemonResponse::from_error(err),
            };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::SessionAttach {
            session_id,
            stdout_after,
            stderr_after,
            limit,
            wait_ms,
        } => {
            let response = match handle_session_attach(
                &state,
                &session_id,
                stdout_after,
                stderr_after,
                limit,
                wait_ms,
            )
            .await
            {
                Ok(snapshot) => DaemonResponse::Session(snapshot),
                Err(err) => DaemonResponse::from_error(err),
            };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::SessionWrite {
            session_id,
            input_seq,
            bytes,
            eof,
        } => {
            let response =
                match handle_session_write(&state, &session_id, input_seq, bytes, eof).await {
                    Ok(ack) => DaemonResponse::WriteAck(ack),
                    Err(err) => DaemonResponse::from_error(err),
                };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::SessionInputReceipts {
            session_id,
            input_seqs,
        } => {
            let response = match handle_session_input_receipts(&state, &session_id, &input_seqs) {
                Ok(receipts) => DaemonResponse::SessionInputReceipts {
                    receipts: receipts.into_iter().collect(),
                },
                Err(err) => DaemonResponse::from_error(err),
            };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::SessionResize {
            session_id,
            rows,
            columns,
        } => {
            let response = match handle_session_resize(&state, &session_id, rows, columns).await {
                Ok(()) => DaemonResponse::Ok,
                Err(err) => DaemonResponse::from_error(err),
            };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::SessionClose { session_id } => {
            let response = match handle_session_close(&state, &session_id).await {
                Ok(snapshot) => DaemonResponse::Session(snapshot),
                Err(err) => DaemonResponse::from_error(err),
            };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::SessionRemove { session_id } => {
            let response = match handle_session_remove(&state, &session_id) {
                Ok(()) => DaemonResponse::Ok,
                Err(err) => DaemonResponse::from_error(err),
            };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::SessionList => {
            let response = match handle_session_list(&state) {
                Ok(sessions) => DaemonResponse::Sessions { sessions },
                Err(err) => DaemonResponse::from_error(err),
            };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::CleanupEphemeral => {
            let response = match handle_cleanup_ephemeral(&state).await {
                Ok(()) => DaemonResponse::Ok,
                Err(err) => DaemonResponse::from_error(err),
            };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::ShutdownIdle => {
            let response = match state.try_stop_idle(1, None) {
                Ok(requested) => DaemonResponse::IdleShutdown { requested },
                Err(err) => DaemonResponse::from_error(err),
            };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::Shutdown { force } => {
            let cancel_res = state.cancel_all_sessions(force);
            let has_active_res = if force {
                Ok(false)
            } else {
                state.has_non_terminal_sessions()
            };
            let (response, should_stop) = match (cancel_res, has_active_res) {
                (Ok(()), Ok(has_active)) => (DaemonResponse::Ok, force || !has_active),
                (Err(err), _) | (_, Err(err)) => (DaemonResponse::from_error(err), true),
            };
            let _ = write_frame(&mut writer, &response).await;
            if should_stop {
                state.stop.cancel();
            }
        }
    }
    state.touch();
}

struct ConnGuard(Arc<DaemonState>);
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.touch();
        self.0.active_conns.fetch_sub(1, Ordering::AcqRel);
    }
}

struct OneShotGuard(Arc<DaemonState>);
impl Drop for OneShotGuard {
    fn drop(&mut self) {
        self.0.touch();
        self.0.active_one_shots.fetch_sub(1, Ordering::AcqRel);
    }
}

async fn handle_probe(
    state: &Arc<DaemonState>,
    scratch_parent: PathBuf,
    private_root: PathBuf,
    cache_lease: Option<PathBuf>,
) -> Result<serde_json::Value> {
    let own_exe = state.own_exe.clone();
    tokio::task::spawn_blocking(move || {
        let scratch = tempfile::tempdir_in(&scratch_parent).map_err(fs_util::unavailable)?;
        let profile = SingleProcessProfile {
            scratch: scratch.path().to_path_buf(),
            scratch_files: vec![],
            read_only: vec![],
            runtime_roots: vec![],
            local_paths: vec![],
            directories: vec![],
            private_root,
            parent_pid: std::process::id(),
            cpu_seconds: 2,
            environment: BTreeMap::new(),
            cache_lease,
        };
        let confined =
            confine::worker_command(own_exe, &profile, "--probe", vec![], BTreeMap::new(), None)
                .map_err(|error| {
                    confine::unavailable("required process isolation is unavailable", error)
                })?;
        let output = confine::std_command(confined)
            .output()
            .map_err(fs_util::unavailable)?;
        if !output.status.success() {
            return Err(SandboxError::Unavailable(
                "required process isolation is unavailable; no business code was started".into(),
            ));
        }
        serde_json::from_slice(&output.stdout).map_err(fs_util::unavailable)
    })
    .await
    .map_err(fs_util::unavailable)?
}

#[cfg(target_os = "linux")]
async fn handle_cgroup_pending(state: &Arc<DaemonState>) -> DaemonResponse {
    let Some(store) = state.cgroup_store.clone() else {
        return DaemonResponse::Count { count: 0 };
    };
    match tokio::task::spawn_blocking(move || store.pending()).await {
        Ok(Ok(count)) => DaemonResponse::Count { count },
        Ok(Err(err)) => DaemonResponse::from_error(err),
        Err(err) => DaemonResponse::from_error(fs_util::unavailable(err)),
    }
}

#[cfg(not(target_os = "linux"))]
async fn handle_cgroup_pending(_state: &Arc<DaemonState>) -> DaemonResponse {
    DaemonResponse::Count { count: 0 }
}

#[cfg(target_os = "linux")]
async fn handle_cgroup_recover(state: &Arc<DaemonState>) -> DaemonResponse {
    let Some(store) = state.cgroup_store.clone() else {
        return DaemonResponse::Ok;
    };
    match tokio::task::spawn_blocking(move || store.recover()).await {
        Ok(Ok(())) => DaemonResponse::Ok,
        Ok(Err(err)) => DaemonResponse::from_error(err),
        Err(err) => DaemonResponse::from_error(fs_util::unavailable(err)),
    }
}

#[cfg(not(target_os = "linux"))]
async fn handle_cgroup_recover(_state: &Arc<DaemonState>) -> DaemonResponse {
    DaemonResponse::Ok
}

#[cfg(unix)]
enum ClientWatch {
    Cancelled,
    Disconnected,
    LeaseExpired,
}

#[cfg(unix)]
async fn watch_client_stream(
    reader: &mut tokio::net::unix::OwnedReadHalf,
    lease_ttl: Duration,
) -> ClientWatch {
    let effective_ttl = if lease_ttl.is_zero() {
        Duration::from_millis(DEFAULT_LEASE_TTL_MS)
    } else {
        lease_ttl
    };
    loop {
        let next = match tokio::time::timeout(effective_ttl, read_frame::<_, StreamControl>(reader))
            .await
        {
            Ok(res) => res,
            Err(_) => return ClientWatch::LeaseExpired,
        };
        match next {
            Ok(StreamControl::Cancel) => return ClientWatch::Cancelled,
            Ok(StreamControl::Heartbeat) => continue,
            Err(_) => return ClientWatch::Disconnected,
        }
    }
}

async fn read_strict(
    mut stream: impl tokio::io::AsyncRead + Unpin,
    limit: usize,
) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            return Ok(bytes);
        }
        if bytes.len().saturating_add(count) > limit {
            return Err(std::io::Error::other(
                "supervised output exceeds declared limit",
            ));
        }
        let slice = buffer
            .get(..count)
            .ok_or_else(|| std::io::Error::other("supervised output read exceeded buffer"))?;
        bytes.extend_from_slice(slice);
    }
}

async fn read_bounded(
    mut stream: impl tokio::io::AsyncRead + Unpin,
    limit: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    let mut truncated = false;
    let mut buffer = [0u8; 8192];
    loop {
        let count = stream.read(&mut buffer).await?;
        if count == 0 {
            return Ok((bytes, truncated));
        }
        let room = limit.saturating_sub(bytes.len());
        if room > 0 {
            let slice = buffer
                .get(..count.min(room))
                .ok_or_else(|| std::io::Error::other("supervised output read exceeded buffer"))?;
            bytes.extend_from_slice(slice);
        }
        if count > room {
            truncated = true;
        }
    }
}

fn exit_status_parts(status: std::process::ExitStatus) -> (Option<i32>, Option<i32>) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        (status.code(), status.signal())
    }
    #[cfg(not(unix))]
    {
        (status.code(), None)
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
async fn handle_single_process(
    state: &Arc<DaemonState>,
    reader: &mut tokio::net::unix::OwnedReadHalf,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    mut profile: SingleProcessProfile,
    program: PathBuf,
    arguments: Vec<String>,
    cwd: PathBuf,
    input: Vec<u8>,
    timeout_ms: u64,
    stdout_limit: usize,
    stderr_limit: usize,
    lease_ttl_ms: u64,
) {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    state.active_one_shots.fetch_add(1, Ordering::AcqRel);
    let _guard = OneShotGuard(state.clone());

    let lease_ttl = match resolve_lease_ttl(lease_ttl_ms) {
        Ok(ttl) => ttl,
        Err(err) => {
            let _ = write_frame(writer, &DaemonResponse::from_error(err)).await;
            return;
        }
    };
    if !(1..=600_000).contains(&timeout_ms)
        || input.len() > 8 * 1024 * 1024
        || !(1..=8 * 1024 * 1024).contains(&stdout_limit)
        || !(1..=8 * 1024 * 1024).contains(&stderr_limit)
    {
        let _ = write_frame(
            writer,
            &DaemonResponse::from_error(SandboxError::Invalid(
                "invalid single-process execution bounds".into(),
            )),
        )
        .await;
        return;
    }

    // Bind child PR_SET_PDEATHSIG strictly to `nofy-proc-daemon` PID.
    profile.parent_pid = std::process::id();

    let confined = match confine::worker_command(
        state.own_exe.clone(),
        &profile,
        program,
        arguments.into_iter().map(Into::into).collect(),
        BTreeMap::new(),
        Some(cwd),
    ) {
        Ok(c) => c,
        Err(err) => {
            let _ = write_frame(
                writer,
                &DaemonResponse::from_error(confine::unavailable(
                    "required process isolation is unavailable",
                    err,
                )),
            )
            .await;
            return;
        }
    };

    let mut command = confine::tokio_command(confined);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    // Owner: this daemon task (`kill_on_drop(true)` + explicit kill/wait below).
    #[allow(clippy::disallowed_methods)]
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(err) => {
            let _ = write_frame(
                writer,
                &DaemonResponse::from_error(fs_util::unavailable(err)),
            )
            .await;
            return;
        }
    };

    let (Some(mut stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.start_kill();
        let _ = child.wait().await;
        let _ = write_frame(
            writer,
            &DaemonResponse::from_error(SandboxError::Unavailable(
                "missing confined process pipes".into(),
            )),
        )
        .await;
        return;
    };

    let timeout = Duration::from_millis(timeout_ms);

    let io_work = async {
        let write_stdin = async {
            if let Err(error) = stdin.write_all(&input).await
                && error.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(error);
            }
            drop(stdin);
            Ok(())
        };
        let (status, out_bytes, (err_bytes, err_trunc), ()) = tokio::try_join!(
            child.wait(),
            read_strict(stdout, stdout_limit),
            read_bounded(stderr, stderr_limit),
            write_stdin,
        )?;
        let (exit_code, signal) = exit_status_parts(status);
        Ok::<_, std::io::Error>(ExecOutput {
            exit_code,
            signal,
            stdout: out_bytes,
            stderr: err_bytes,
            stderr_truncated: err_trunc,
        })
    };

    let outcome = tokio::select! {
        biased;
        _ = state.stop.cancelled() => Err(SandboxError::Unavailable("daemon shutting down".into())),
        watch = watch_client_stream(reader, lease_ttl) => match watch {
            ClientWatch::Cancelled => Err(SandboxError::Unavailable("cancelled".into())),
            ClientWatch::Disconnected => Err(SandboxError::Unavailable("client disconnected".into())),
            ClientWatch::LeaseExpired => Err(SandboxError::Unavailable("lease expired".into())),
        },
        _ = tokio::time::sleep(timeout) => {
            Err(SandboxError::Unavailable("process tool timed out".into()))
        }
        res = io_work => res.map_err(|err| SandboxError::Unavailable(err.to_string())),
    };

    let _ = child.start_kill();
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;

    let response = match outcome {
        Ok(exec) => DaemonResponse::from_exec(exec),
        Err(err) => DaemonResponse::from_error(err),
    };
    let _ = write_frame(writer, &response).await;
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
async fn handle_process_tree(
    state: &Arc<DaemonState>,
    reader: &mut tokio::net::unix::OwnedReadHalf,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    cgroup: Option<CgroupConfig>,
    program: PathBuf,
    arguments: Vec<String>,
    environment: BTreeMap<String, String>,
    cwd: PathBuf,
    input: Vec<u8>,
    timeout_ms: u64,
    output_limit: usize,
    sandbox: Option<SandboxSpec>,
    namespace_limits: Option<NamespaceLimits>,
    lease_ttl_ms: u64,
) {
    state.active_one_shots.fetch_add(1, Ordering::AcqRel);
    let _guard = OneShotGuard(state.clone());

    if let Err(err) = resolve_lease_ttl(lease_ttl_ms) {
        let _ = write_frame(writer, &DaemonResponse::from_error(err)).await;
        return;
    }
    if !(1..=600_000).contains(&timeout_ms)
        || input.len() > 8 * 1024 * 1024
        || !(1..=8 * 1024 * 1024).contains(&output_limit)
    {
        let _ = write_frame(
            writer,
            &DaemonResponse::from_error(SandboxError::Invalid(
                "invalid supervised IO or launch bounds".into(),
            )),
        )
        .await;
        return;
    }

    if let Some(cgroup_cfg) = cgroup {
        handle_cgroup_tree(
            state,
            reader,
            writer,
            cgroup_cfg,
            program,
            arguments,
            environment,
            cwd,
            input,
            timeout_ms,
            output_limit,
            sandbox,
            lease_ttl_ms,
        )
        .await;
    } else {
        handle_namespace_one_shot(
            state,
            reader,
            writer,
            program,
            arguments,
            environment,
            cwd,
            input,
            timeout_ms,
            output_limit,
            sandbox,
            namespace_limits.unwrap_or_default(),
            lease_ttl_ms,
        )
        .await;
    }
}

#[cfg(all(unix, not(target_os = "linux")))]
#[allow(clippy::too_many_arguments)]
async fn handle_process_tree(
    _state: &Arc<DaemonState>,
    _reader: &mut tokio::net::unix::OwnedReadHalf,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    _cgroup: Option<CgroupConfig>,
    _program: PathBuf,
    _arguments: Vec<String>,
    _environment: BTreeMap<String, String>,
    _cwd: PathBuf,
    _input: Vec<u8>,
    _timeout_ms: u64,
    _output_limit: usize,
    _sandbox: Option<SandboxSpec>,
    _namespace_limits: Option<NamespaceLimits>,
    _lease_ttl_ms: u64,
) {
    let _ = write_frame(
        writer,
        &DaemonResponse::from_error(SandboxError::Unavailable(
            "isolation_unavailable: process-tree execution requires Linux namespaces".into(),
        )),
    )
    .await;
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
async fn handle_cgroup_tree(
    state: &Arc<DaemonState>,
    reader: &mut tokio::net::unix::OwnedReadHalf,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    cgroup_cfg: CgroupConfig,
    program: PathBuf,
    arguments: Vec<String>,
    environment: BTreeMap<String, String>,
    cwd: PathBuf,
    input: Vec<u8>,
    timeout_ms: u64,
    output_limit: usize,
    sandbox: Option<SandboxSpec>,
    lease_ttl_ms: u64,
) {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    const MAX_CLEANUP_ATTEMPTS: usize = 12;
    const INITIAL_CLEANUP_BACKOFF: Duration = Duration::from_millis(200);
    const MAX_CLEANUP_BACKOFF: Duration = Duration::from_secs(2);

    if let Err(err) = cgroup_cfg.validate() {
        let _ = write_frame(writer, &DaemonResponse::from_error(err)).await;
        return;
    }

    let profile = Bootstrap {
        parent_pid: std::process::id(),
        program,
        arguments,
        environment,
        cwd,
        sandbox,
        session: None,
    };
    let wire = match profile.encode() {
        Ok(w) => w,
        Err(err) => {
            let _ = write_frame(writer, &DaemonResponse::from_error(err)).await;
            return;
        }
    };

    let Some(store) = state.cgroup_store.clone() else {
        let _ = write_frame(
            writer,
            &DaemonResponse::from_error(SandboxError::Unavailable(
                "process-tree supervision: cgroup journal is not configured on daemon".into(),
            )),
        )
        .await;
        return;
    };

    let lease_ttl = match resolve_lease_ttl(lease_ttl_ms) {
        Ok(ttl) => ttl,
        Err(err) => {
            let _ = write_frame(writer, &DaemonResponse::from_error(err)).await;
            return;
        }
    };
    let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);

    // Monitor client control / disconnect concurrently with blocking acquisition
    // so cancellation during locked catalog acquisition waits for acquire to return.
    let cancel_signal = CancellationToken::new();
    let disconnected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_watch = cancel_signal.clone();
    let disconnected_watch = disconnected.clone();
    let stop_watch = state.stop.clone();

    // Acquire cgroup job on blocking pool while watching UDS control stream.
    let mut acquire_task = tokio::task::spawn_blocking(move || store.acquire(&cgroup_cfg));
    let mut reader_opt = Some(reader);
    let job_res = loop {
        if let Some(rdr) = reader_opt.as_mut() {
            tokio::select! {
                biased;
                res = &mut acquire_task => break res,
                _ = stop_watch.cancelled() => {
                    cancel_watch.cancel();
                    reader_opt = None;
                }
                watch = watch_client_stream(rdr, lease_ttl) => {
                    if matches!(watch, ClientWatch::Disconnected) {
                        disconnected_watch.store(true, Ordering::Release);
                    }
                    cancel_watch.cancel();
                    reader_opt = None;
                }
            }
        } else {
            break acquire_task.await;
        }
    };

    let job = match job_res {
        Ok(Ok(job)) => job,
        Ok(Err(err)) => {
            let _ = write_frame(writer, &DaemonResponse::from_error(err)).await;
            return;
        }
        Err(err) => {
            let _ = write_frame(
                writer,
                &DaemonResponse::from_error(fs_util::unavailable(err)),
            )
            .await;
            return;
        }
    };

    let run_result = if cancel_signal.is_cancelled() || state.stop.is_cancelled() {
        Err(SandboxError::Unavailable(
            "process-tree supervision: cancelled before launch".into(),
        ))
    } else if tokio::time::Instant::now() >= deadline {
        Err(SandboxError::Unavailable(
            "process-tree supervision: timed out before launch".into(),
        ))
    } else {
        let mut command = tokio::process::Command::new(&state.own_exe);
        let bootstrap_arg =
            match isolation::attach_profile_fd(command.as_std_mut(), wire.as_bytes()) {
                Ok(arg) => arg,
                Err(err) => {
                    let _ = finish_cgroup_job(
                        state,
                        writer,
                        job,
                        Err(fs_util::unavailable(err)),
                        false,
                    )
                    .await;
                    return;
                }
            };
        command
            .arg(crate::bootstrap::TREE_BOOTSTRAP_ARG)
            .arg(bootstrap_arg)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Err(err) = job.configure(command.as_std_mut()) {
            let _ = finish_cgroup_job(state, writer, job, Err(err), false).await;
            return;
        }
        // Owner: this daemon task (`kill_on_drop` + `job.request_stop` + wait below).
        #[allow(clippy::disallowed_methods)]
        match command.spawn() {
            Ok(mut child) => {
                let pipes = (child.stdin.take(), child.stdout.take(), child.stderr.take());
                let res = if let (Some(mut stdin), Some(stdout), Some(stderr)) = pipes {
                    let io_work = async {
                        let input_fut = async {
                            if let Err(error) = stdin.write_all(&input).await
                                && error.kind() != std::io::ErrorKind::BrokenPipe
                            {
                                return Err(error);
                            }
                            drop(stdin);
                            Ok(())
                        };
                        let (status, stdout_bytes, stderr_bytes, ()) = tokio::try_join!(
                            child.wait(),
                            read_strict(stdout, output_limit),
                            read_strict(stderr, output_limit),
                            input_fut
                        )?;
                        let (exit_code, signal) = exit_status_parts(status);
                        Ok::<_, std::io::Error>(ExecOutput {
                            exit_code,
                            signal,
                            stdout: stdout_bytes,
                            stderr: stderr_bytes,
                            stderr_truncated: false,
                        })
                    };
                    if let Some(rdr) = reader_opt.as_mut() {
                        tokio::select! {
                            biased;
                            _ = state.stop.cancelled() => Err(SandboxError::Unavailable(
                                "process-tree supervision: cancelled".into(),
                            )),
                            watch = watch_client_stream(rdr, lease_ttl) => match watch {
                                ClientWatch::Cancelled => Err(SandboxError::Unavailable(
                                    "process-tree supervision: cancelled".into(),
                                )),
                                ClientWatch::Disconnected => {
                                    disconnected.store(true, Ordering::Release);
                                    Err(SandboxError::Unavailable(
                                        "process-tree supervision: client disconnected".into(),
                                    ))
                                }
                                ClientWatch::LeaseExpired => Err(SandboxError::Unavailable(
                                    "process-tree supervision: lease expired".into(),
                                )),
                            },
                            _ = tokio::time::sleep_until(deadline) => Err(SandboxError::Unavailable(
                                "process-tree supervision: timed out".into(),
                            )),
                            res = io_work => res.map_err(|e| SandboxError::Unavailable(
                                format!("process-tree supervision: {e}")
                            )),
                        }
                    } else {
                        Err(SandboxError::Unavailable(
                            "process-tree supervision: cancelled".into(),
                        ))
                    }
                } else {
                    Err(SandboxError::Unavailable(
                        "process-tree supervision: missing supervised process pipe".into(),
                    ))
                };
                let _ = job.request_stop();
                let _ = child.start_kill();
                reap_child(&mut child, &state.stop).await;
                res
            }
            Err(err) => Err(SandboxError::Unavailable(format!(
                "process-tree supervision: {err}"
            ))),
        }
    };

    // On abrupt client crash (EOF without Cancel), kill the cgroup & reap the
    // child so `populated 0` is reached immediately, while leaving the durable
    // recovery journal intact for the next explicit `CgroupRecover` / `open()`.
    if disconnected.load(Ordering::Acquire) {
        let _ = job.request_stop();
        drop(job);
        return;
    }

    let _ = finish_cgroup_job(
        state,
        writer,
        job,
        run_result,
        MAX_CLEANUP_ATTEMPTS > 0 && INITIAL_CLEANUP_BACKOFF <= MAX_CLEANUP_BACKOFF,
    )
    .await;
}

#[cfg(target_os = "linux")]
async fn finish_cgroup_job(
    state: &Arc<DaemonState>,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    mut job: crate::cgroup::linux::CgroupJob,
    run_result: Result<ExecOutput>,
    allow_retries: bool,
) {
    const MAX_CLEANUP_ATTEMPTS: usize = 12;
    const INITIAL_CLEANUP_BACKOFF: Duration = Duration::from_millis(200);
    const MAX_CLEANUP_BACKOFF: Duration = Duration::from_secs(2);

    let mut run_result = Some(run_result);

    let max_attempts = if allow_retries {
        MAX_CLEANUP_ATTEMPTS
    } else {
        1
    };
    let mut backoff = INITIAL_CLEANUP_BACKOFF;
    let mut notified_failure = false;

    for attempt in 1..=max_attempts {
        let cleanup = tokio::task::spawn_blocking(move || {
            let res = job.finish_inner();
            (job, res)
        })
        .await;
        let (returned, cleanup_res) = match cleanup {
            Ok(v) => v,
            Err(err) => {
                if !notified_failure {
                    let _ = write_frame(
                        writer,
                        &DaemonResponse::from_error(SandboxError::Unavailable(format!(
                            "process-tree supervision: cleanup owner lost: {err}; resources retained"
                        ))),
                    )
                    .await;
                }
                return;
            }
        };
        job = returned;
        match cleanup_res {
            Ok(()) => {
                if notified_failure {
                    let _ = write_frame(writer, &DaemonResponse::CleanupDone).await;
                } else if let Some(outcome) = run_result.take() {
                    let resp = match outcome {
                        Ok(exec) => DaemonResponse::from_exec(exec),
                        Err(err) => DaemonResponse::from_error(err),
                    };
                    let _ = write_frame(writer, &resp).await;
                }
                return;
            }
            Err(err) => {
                let message = format!(
                    "process-tree supervision: cleanup incomplete: {err}; resources retained"
                );
                if !notified_failure {
                    let _ = write_frame(writer, &DaemonResponse::CleanupFailed { message }).await;
                    notified_failure = true;
                    run_result.take();
                }
                if attempt == max_attempts || state.stop.is_cancelled() {
                    let _ = write_frame(writer, &DaemonResponse::CleanupDone).await;
                    return;
                }
                tokio::select! {
                    biased;
                    _ = state.stop.cancelled() => {
                        let _ = write_frame(writer, &DaemonResponse::CleanupDone).await;
                        return;
                    }
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(MAX_CLEANUP_BACKOFF);
            }
        }
    }
}

#[cfg(target_os = "linux")]
async fn reap_child(child: &mut tokio::process::Child, stop: &CancellationToken) {
    let mut backoff = Duration::from_millis(50);
    for attempt in 1..=10 {
        let wait_result = tokio::select! {
            biased;
            _ = stop.cancelled() => {
                let _ = tokio::time::timeout(Duration::from_millis(250), child.wait()).await;
                return;
            }
            res = tokio::time::timeout(Duration::from_secs(5), child.wait()) => res,
        };
        match wait_result {
            Ok(Ok(_)) => return,
            Ok(Err(_)) if attempt == 10 => return,
            Ok(Err(_)) => {}
            Err(_) => return,
        }
        tokio::select! {
            biased;
            _ = stop.cancelled() => return,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(Duration::from_secs(1));
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
async fn handle_namespace_one_shot(
    state: &Arc<DaemonState>,
    reader: &mut tokio::net::unix::OwnedReadHalf,
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    program: PathBuf,
    arguments: Vec<String>,
    mut environment: BTreeMap<String, String>,
    cwd: PathBuf,
    input: Vec<u8>,
    timeout_ms: u64,
    output_limit: usize,
    mut sandbox: Option<SandboxSpec>,
    limits: NamespaceLimits,
    lease_ttl_ms: u64,
) {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    if let Err(err) = limits.validate() {
        let _ = write_frame(writer, &DaemonResponse::from_error(err)).await;
        return;
    }

    if let Some(spec) = &mut sandbox {
        spec.apply_filesystem_mode(limits.filesystem_mode, &limits.writable_directories);
    }

    let network_fd = limits.network_proxy.as_ref().map(|_| crate::network::FD);
    if network_fd.is_some() {
        inject_proxy_env(&mut environment);
    }

    let profile = Bootstrap {
        parent_pid: std::process::id(),
        program,
        arguments,
        environment,
        cwd,
        sandbox,
        session: Some(SessionSetup {
            gate_fd: crate::io::GATE_FD,
            terminal: false,
            limits: limits.clone(),
            network_fd,
        }),
    };
    let wire = match profile.encode() {
        Ok(w) => w,
        Err(err) => {
            let _ = write_frame(writer, &DaemonResponse::from_error(err)).await;
            return;
        }
    };

    let mut command = tokio::process::Command::new(&state.own_exe);
    let bootstrap_arg = match isolation::attach_profile_fd(command.as_std_mut(), wire.as_bytes()) {
        Ok(a) => a,
        Err(err) => {
            let _ = write_frame(
                writer,
                &DaemonResponse::from_error(fs_util::unavailable(err)),
            )
            .await;
            return;
        }
    };
    command
        .arg(crate::bootstrap::SESSION_BOOTSTRAP_ARG)
        .arg(bootstrap_arg)
        .env_clear()
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let gate = match crate::io::gate(&mut command) {
        Ok(g) => g,
        Err(err) => {
            let _ = write_frame(
                writer,
                &DaemonResponse::from_error(fs_util::unavailable(err)),
            )
            .await;
            return;
        }
    };
    let broker = match limits
        .network_proxy
        .clone()
        .map(|cfg| crate::network::Broker::prepare(&mut command, cfg))
        .transpose()
    {
        Ok(b) => b,
        Err(err) => {
            let _ = write_frame(writer, &DaemonResponse::from_error(err)).await;
            return;
        }
    };

    // Owner: this daemon task (`kill_on_drop(true)` + explicit kill/wait below).
    #[allow(clippy::disallowed_methods)]
    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(err) => {
            let _ = write_frame(
                writer,
                &DaemonResponse::from_error(fs_util::unavailable(err)),
            )
            .await;
            return;
        }
    };
    drop(command);

    let broker_stop = CancellationToken::new();
    let broker_failed = CancellationToken::new();
    let broker_task = broker.map(|b| {
        let stop = broker_stop.clone();
        let failed = broker_failed.clone();
        tokio::spawn(async move {
            if b.run(stop).await.is_err() {
                failed.cancel();
            }
        })
    });

    if let Err(err) = crate::io::commit(&gate) {
        let _ = child.start_kill();
        let _ = child.wait().await;
        broker_stop.cancel();
        if let Some(t) = broker_task {
            let _ = t.await;
        }
        let _ = write_frame(
            writer,
            &DaemonResponse::from_error(fs_util::unavailable(err)),
        )
        .await;
        return;
    }
    drop(gate);

    let (Some(mut stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        let _ = child.start_kill();
        let _ = child.wait().await;
        broker_stop.cancel();
        if let Some(t) = broker_task {
            let _ = t.await;
        }
        let _ = write_frame(
            writer,
            &DaemonResponse::from_error(SandboxError::Unavailable(
                "missing namespace process pipes".into(),
            )),
        )
        .await;
        return;
    };

    let lease_ttl = match resolve_lease_ttl(lease_ttl_ms) {
        Ok(ttl) => ttl,
        Err(err) => {
            let _ = write_frame(writer, &DaemonResponse::from_error(err)).await;
            return;
        }
    };
    let timeout = Duration::from_millis(timeout_ms);

    let io_work = async {
        let input_fut = async {
            if let Err(error) = stdin.write_all(&input).await
                && error.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(error);
            }
            drop(stdin);
            Ok(())
        };
        let (status, stdout_bytes, stderr_bytes, ()) = tokio::try_join!(
            child.wait(),
            read_strict(stdout, output_limit),
            read_strict(stderr, output_limit),
            input_fut
        )?;
        let (exit_code, signal) = exit_status_parts(status);
        Ok::<_, std::io::Error>(ExecOutput {
            exit_code,
            signal,
            stdout: stdout_bytes,
            stderr: stderr_bytes,
            stderr_truncated: false,
        })
    };

    let outcome = tokio::select! {
        biased;
        _ = state.stop.cancelled() => Err(SandboxError::Unavailable("daemon shutting down".into())),
        _ = broker_failed.cancelled() => Err(SandboxError::Unavailable("network proxy broker failed".into())),
        watch = watch_client_stream(reader, lease_ttl) => match watch {
            ClientWatch::Cancelled => Err(SandboxError::Unavailable("cancelled".into())),
            ClientWatch::Disconnected => Err(SandboxError::Unavailable("client disconnected".into())),
            ClientWatch::LeaseExpired => Err(SandboxError::Unavailable("lease expired".into())),
        },
        _ = tokio::time::sleep(timeout) => {
            Err(SandboxError::Unavailable("declared process timeout reached".into()))
        }
        res = io_work => res.map_err(|err| SandboxError::Unavailable(err.to_string())),
    };

    let _ = child.start_kill();
    reap_child(&mut child, &state.stop).await;
    broker_stop.cancel();
    if let Some(task) = broker_task {
        let _ = task.await;
    }

    let response = match outcome {
        Ok(exec) => DaemonResponse::from_exec(exec),
        Err(err) => DaemonResponse::from_error(err),
    };
    let _ = write_frame(writer, &response).await;
}

#[cfg(target_os = "linux")]
fn inject_proxy_env(environment: &mut BTreeMap<String, String>) {
    let proxy_url = format!("http://127.0.0.1:{}", crate::network::PORT);
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        environment.insert(key.into(), proxy_url.clone());
    }
    for key in ["NO_PROXY", "no_proxy"] {
        environment.insert(key.into(), String::new());
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
async fn handle_session_start(
    state: &Arc<DaemonState>,
    session_id: String,
    program: PathBuf,
    arguments: Vec<String>,
    mut environment: BTreeMap<String, String>,
    cwd: PathBuf,
    mut sandbox: Option<SandboxSpec>,
    limits: NamespaceLimits,
    timeout_ms: u64,
    output_limit: usize,
    terminal: bool,
    rows: u16,
    columns: u16,
    survive_host_restart: bool,
) -> Result<SessionSnapshot> {
    limits.validate()?;
    if session_id.is_empty()
        || session_id.len() > 128
        || session_id.chars().any(char::is_control)
        || !(1..=86_400_000).contains(&timeout_ms)
        || !(1..=8 * 1024 * 1024).contains(&output_limit)
        || rows == 0
        || columns == 0
        || rows > 1000
        || columns > 1000
    {
        return Err(SandboxError::Invalid(
            "invalid process session start".into(),
        ));
    }

    if let Some(spec) = &mut sandbox {
        spec.apply_filesystem_mode(limits.filesystem_mode, &limits.writable_directories);
    }
    let network_fd = limits.network_proxy.as_ref().map(|_| crate::network::FD);
    if network_fd.is_some() {
        inject_proxy_env(&mut environment);
    }

    let profile = Bootstrap {
        parent_pid: std::process::id(),
        program,
        arguments,
        environment,
        cwd,
        sandbox,
        session: Some(SessionSetup {
            gate_fd: crate::io::GATE_FD,
            terminal,
            limits: limits.clone(),
            network_fd,
        }),
    };
    let wire = profile.encode()?;
    let launch_digest = fs_util::hash(
        &serde_json::to_vec(&(
            &profile.program,
            &profile.arguments,
            &profile.environment,
            &profile.cwd,
            &profile.sandbox,
            &profile.session,
            timeout_ms,
            output_limit,
            rows,
            columns,
            survive_host_restart,
        ))
        .map_err(fs_util::unavailable)?,
    );

    state.prune_terminal_sessions()?;

    // Idempotent check for already-registered session_id.
    let existing = {
        let guard = state.lock_sessions()?;
        guard.get(&session_id).cloned()
    };
    if let Some(entry) = existing {
        let data = entry.lock_state()?;
        if data.launch_digest != launch_digest {
            return Err(SandboxError::Conflict(
                "session_id already exists with different parameters".into(),
            ));
        }
        return Ok(data.snapshot(0, 0, 65536));
    }

    let permit = state
        .session_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| SandboxError::Unavailable("session capacity reached".into()))?;

    let (cmd_tx, cmd_rx) = mpsc::channel(32);
    let live = Arc::new(LiveSession {
        survive_host_restart,
        state: Mutex::new(SessionData {
            session_id: session_id.clone(),
            launch_digest: launch_digest.clone(),
            terminal,
            survive_host_restart,
            revision: 0,
            state: "starting".into(),
            exit_code: None,
            error: None,
            stdout: RingBuffer::default(),
            stderr: RingBuffer::default(),
            last_input_seq: 0,
            input_receipts: BTreeMap::new(),
            finished_at_ms: None,
        }),
        commands: cmd_tx,
        input_order: tokio::sync::Mutex::new(()),
        changed: Arc::new(Notify::new()),
        stop: CancellationToken::new(),
    });

    {
        let mut guard = state.lock_sessions()?;
        if let Some(existing) = guard.get(&session_id) {
            let data = existing.lock_state()?;
            if data.launch_digest != launch_digest {
                return Err(SandboxError::Conflict(
                    "session_id already exists with different parameters".into(),
                ));
            }
            return Ok(data.snapshot(0, 0, 65536));
        }
        guard.insert(session_id.clone(), live.clone());
    }

    let (ready_tx, ready_rx) = oneshot::channel();
    let daemon_state = state.clone();
    let live_task = live.clone();
    state.tasks.spawn(async move {
        let _permit = permit;
        run_session_task(
            daemon_state,
            live_task,
            wire,
            limits,
            Duration::from_millis(timeout_ms),
            output_limit,
            terminal,
            rows,
            columns,
            cmd_rx,
            ready_tx,
        )
        .await;
    });

    ready_rx.await.map_err(fs_util::unavailable)??;
    let data = live.lock_state()?;
    Ok(data.snapshot(0, 0, 65536))
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments)]
async fn handle_session_start(
    _state: &Arc<DaemonState>,
    _session_id: String,
    _program: PathBuf,
    _arguments: Vec<String>,
    _environment: BTreeMap<String, String>,
    _cwd: PathBuf,
    _sandbox: Option<SandboxSpec>,
    _limits: NamespaceLimits,
    _timeout_ms: u64,
    _output_limit: usize,
    _terminal: bool,
    _rows: u16,
    _columns: u16,
    _survive_host_restart: bool,
) -> Result<SessionSnapshot> {
    Err(SandboxError::Unavailable(
        "isolation_unavailable: interactive process sessions require Linux namespaces".into(),
    ))
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
async fn run_session_task(
    daemon: Arc<DaemonState>,
    live: Arc<LiveSession>,
    wire: String,
    limits: NamespaceLimits,
    timeout: Duration,
    output_limit: usize,
    terminal_mode: bool,
    rows: u16,
    columns: u16,
    mut inbox: mpsc::Receiver<SessionCmd>,
    ready: oneshot::Sender<Result<()>>,
) {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    let mut ready = Some(ready);
    let mut network_owner = None;

    let result = async {
        let mut command = tokio::process::Command::new(&daemon.own_exe);
        let bootstrap_arg = isolation::attach_profile_fd(command.as_std_mut(), wire.as_bytes())
            .map_err(fs_util::unavailable)?;
        command
            .arg(crate::bootstrap::SESSION_BOOTSTRAP_ARG)
            .arg(bootstrap_arg)
            .env_clear()
            .current_dir("/")
            .kill_on_drop(true);

        let mut terminal = if terminal_mode {
            Some(crate::io::Terminal::open(rows, columns).map_err(fs_util::unavailable)?)
        } else {
            None
        };
        if let Some(term) = &terminal {
            term.configure(&mut command).map_err(fs_util::unavailable)?;
        } else {
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        }

        let gate = crate::io::gate(&mut command).map_err(fs_util::unavailable)?;
        let broker = limits
            .network_proxy
            .clone()
            .map(|cfg| crate::network::Broker::prepare(&mut command, cfg))
            .transpose()?;

        // Owner: this daemon session task (`kill_on_drop(true)` + kill/wait below).
        #[allow(clippy::disallowed_methods)]
        let mut child = command.spawn().map_err(fs_util::unavailable)?;
        drop(command);

        if let Some(broker) = broker {
            let stop = CancellationToken::new();
            let signal = stop.clone();
            let session_stop = live.stop.clone();
            let task = tokio::spawn(async move {
                let res = broker.run(signal).await;
                if res.is_err() {
                    session_stop.cancel();
                }
                res
            });
            network_owner = Some((stop, task));
        }

        let streams = (|| -> Result<(
            crate::io::Reader,
            Option<crate::io::Reader>,
            crate::io::Writer,
        )> {
            if let Some(term) = &mut terminal {
                term.release_slave().map_err(fs_util::unavailable)?;
                let (r, w) = term.streams().map_err(fs_util::unavailable)?;
                Ok((r, None, w))
            } else {
                let stdout = child
                    .stdout
                    .take()
                    .ok_or_else(|| SandboxError::Unavailable("missing stdout".into()))?;
                let stderr = child
                    .stderr
                    .take()
                    .ok_or_else(|| SandboxError::Unavailable("missing stderr".into()))?;
                let stdin = child
                    .stdin
                    .take()
                    .ok_or_else(|| SandboxError::Unavailable("missing stdin".into()))?;
                Ok((Box::new(stdout), Some(Box::new(stderr)), Box::new(stdin)))
            }
        })();

        let (stdout, stderr, writer) = match streams {
            Ok(s) => s,
            Err(err) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                return Err(err);
            }
        };

        if let Err(err) = live.lock_state().map(|mut data| {
            data.state = "running".into();
            data.revision += 1;
        }) {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err(err);
        }
        let handoff = crate::io::commit(&gate).map_err(fs_util::unavailable);
        drop(gate);
        if let Err(err) = handoff {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err(err);
        }

        if let Some(tx) = ready.take() {
            let _ = tx.send(Ok(()));
        }

        let out_pump = tokio::spawn(pump_session(stdout, live.clone(), false, output_limit));
        let err_pump =
            stderr.map(|r| tokio::spawn(pump_session(r, live.clone(), true, output_limit)));

        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        let mut writer = Some(writer);

        let (final_state, exit_code, final_error) = loop {
            tokio::select! {
                biased;
                _ = daemon.stop.cancelled() => break ("closed", None, None),
                _ = live.stop.cancelled() => break ("closed", None, None),
                _ = &mut deadline => {
                    break (
                        "timed_out",
                        None,
                        Some("declared process timeout reached".to_string()),
                    )
                }
                status = child.wait() => match status {
                    Ok(status) => break ("exited", status.code(), None),
                    Err(err) => break ("failed", None, Some(err.to_string())),
                },
                cmd = inbox.recv() => match cmd {
                    None => break ("closed", None, None),
                    Some(SessionCmd::Resize { rows, columns, reply }) => {
                        let res = terminal
                            .as_ref()
                            .ok_or_else(|| SandboxError::Invalid("session is not a PTY".into()))
                            .and_then(|t| t.resize(rows, columns).map_err(fs_util::unavailable));
                        let _ = reply.send(res);
                    }
                    Some(SessionCmd::Write { input_seq, mut bytes, eof, reply }) => {
                        if eof && terminal_mode {
                            bytes.push(4);
                        }
                        let delivery = async {
                            let Some(stream) = &mut writer else {
                                return Err(std::io::Error::new(
                                    std::io::ErrorKind::BrokenPipe,
                                    "stdin already closed",
                                ));
                            };
                            stream.write_all(&bytes).await?;
                            stream.flush().await?;
                            Ok(())
                        };
                        let delivered = tokio::select! {
                            biased;
                            _ = daemon.stop.cancelled() => Err(SandboxError::Unavailable(
                                "daemon stopped during input; delivery uncertain".into(),
                            )),
                            _ = live.stop.cancelled() => Err(SandboxError::Unavailable(
                                "session stopped during input; delivery uncertain".into(),
                            )),
                            _ = &mut deadline => Err(SandboxError::Unavailable(
                                "input timed out; delivery uncertain".into(),
                            )),
                            r = delivery => r.map_err(fs_util::unavailable),
                        };
                        if eof {
                            writer.take();
                        }
                        // Publish exact delivery evidence at the actual writer,
                        // before the RPC acknowledgement can be lost.
                        let committed = delivered.is_ok();
                        let delivered = match live.lock_state().and_then(|mut data| data.finish_input(input_seq, committed)) {
                            Ok(()) => delivered,
                            Err(err) => Err(err),
                        };
                        live.changed.notify_waiters();
                        let failed = delivered.is_err();
                        let _ = reply.send(delivered);
                        if failed {
                            break (
                                "failed",
                                None,
                                Some("input delivery failed".into()),
                            );
                        }
                    }
                }
            }
        };

        if final_state != "exited" {
            let _ = child.start_kill();
        }
        let _ = child.wait().await;
        drop(writer);
        drop(terminal);

        let out_res = out_pump
            .await
            .map_err(fs_util::unavailable)
            .and_then(|r| r.map_err(fs_util::unavailable));
        let err_res = if let Some(pump) = err_pump {
            pump.await
                .map_err(fs_util::unavailable)
                .and_then(|r| r.map_err(fs_util::unavailable))
        } else {
            Ok(())
        };

        {
            let mut data = live.lock_state()?;
            data.state = final_state.into();
            data.mark_pending_inputs_uncertain();
            data.exit_code = exit_code;
            data.finished_at_ms = Some(now_ms());
            data.error = final_error.or_else(|| {
                out_res
                    .err()
                    .or_else(|| err_res.err())
                    .map(|e| e.to_string())
            });
            data.revision += 1;
        }
        Ok::<(), SandboxError>(())
    }
    .await;

    if let Some((stop, task)) = network_owner {
        stop.cancel();
        let _ = task.await;
    }

    if let Err(err) = result {
        match live.lock_state() {
            Ok(mut data) => {
                data.state = "failed".into();
                data.mark_pending_inputs_uncertain();
                data.finished_at_ms = Some(now_ms());
                data.error = Some(err.to_string());
                data.revision += 1;
            }
            Err(lock_err) => {
                eprintln!("nofy-proc-daemon: failed to record session failure ({err}): {lock_err}");
            }
        }
        if let Some(tx) = ready.take() {
            let _ = tx.send(Err(err));
        }
    }
    live.changed.notify_waiters();
    if let Err(err) = daemon.prune_terminal_sessions() {
        eprintln!("nofy-proc-daemon: failed to prune terminal sessions: {err}");
    }
}

#[cfg(target_os = "linux")]
async fn pump_session(
    mut reader: crate::io::Reader,
    live: Arc<LiveSession>,
    is_stderr: bool,
    limit: usize,
) -> std::io::Result<()> {
    use tokio::io::AsyncReadExt;
    let mut buffer = [0u8; 8192];
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            return Ok(());
        }
        {
            let slice = buffer
                .get(..count)
                .ok_or_else(|| std::io::Error::other("session output read exceeded buffer"))?;
            let mut data = live.lock_state().map_err(std::io::Error::other)?;
            if is_stderr {
                data.stderr.append(slice, limit);
            } else {
                data.stdout.append(slice, limit);
            }
            data.revision += 1;
        }
        live.changed.notify_waiters();
    }
}

fn find_session(state: &Arc<DaemonState>, session_id: &str) -> Result<Arc<LiveSession>> {
    let guard = state.lock_sessions()?;
    guard
        .get(session_id)
        .cloned()
        .ok_or_else(|| SandboxError::NotFound(format!("process session not found: {session_id}")))
}

fn handle_session_list(state: &DaemonState) -> Result<Vec<SessionSummary>> {
    let guard = state.lock_sessions()?;
    guard
        .values()
        .map(|entry| Ok(entry.lock_state()?.summary()))
        .collect()
}

async fn handle_session_attach(
    state: &Arc<DaemonState>,
    session_id: &str,
    stdout_after: u64,
    stderr_after: u64,
    limit: usize,
    wait_ms: u64,
) -> Result<SessionSnapshot> {
    let live = find_session(state, session_id)?;
    let wait_ms = wait_ms.min(30_000);
    if wait_ms > 0 {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
        loop {
            let notified = live.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let data = live.lock_state()?;
                let has_new = data.stdout.end_cursor() > stdout_after
                    || data.stderr.end_cursor() > stderr_after;
                if has_new || data.is_terminal() {
                    return Ok(data.snapshot(stdout_after, stderr_after, limit));
                }
            }
            tokio::select! {
                biased;
                _ = state.stop.cancelled() => break,
                _ = notified => {}
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
    }
    let data = live.lock_state()?;
    Ok(data.snapshot(stdout_after, stderr_after, limit))
}

fn handle_session_input_receipts(
    state: &Arc<DaemonState>,
    session_id: &str,
    input_seqs: &[u64],
) -> Result<BTreeMap<u64, SessionInputReceipt>> {
    if input_seqs.len() > MAX_INPUT_RECEIPTS || input_seqs.contains(&0) {
        return Err(SandboxError::Invalid("invalid input receipt query".into()));
    }
    let live = find_session(state, session_id)?;
    let data = live.lock_state()?;
    Ok(input_seqs
        .iter()
        .filter_map(|seq| {
            data.input_receipts
                .get(seq)
                .map(|receipt| (*seq, receipt.clone()))
        })
        .collect())
}

async fn handle_session_write(
    state: &Arc<DaemonState>,
    session_id: &str,
    input_seq: u64,
    bytes: Vec<u8>,
    eof: bool,
) -> Result<WriteAck> {
    if input_seq == 0 || bytes.len() > 1024 * 1024 {
        return Err(SandboxError::Invalid(
            "invalid process input command".into(),
        ));
    }
    let live = find_session(state, session_id)?;
    let digest = fs_util::hash(&serde_json::to_vec(&(&bytes, eof)).map_err(fs_util::unavailable)?);

    // A duplicate query is not blocked behind another queued input.
    if let Some(ack) = live.lock_state()?.input_ack(input_seq, &digest)? {
        return Ok(ack);
    }
    let order = live.input_order.lock().await;
    {
        let mut data = live.lock_state()?;
        if let Some(ack) = data.input_ack(input_seq, &digest)? {
            return Ok(ack);
        }
        if input_seq <= data.last_input_seq {
            return Err(SandboxError::Conflict(
                "input_seq must be strictly monotonic".into(),
            ));
        }
        if data.is_terminal() {
            return Err(SandboxError::Unavailable(
                "process has ended; input was not sent".into(),
            ));
        }
        if data.input_receipts.len() >= MAX_INPUT_RECEIPTS {
            return Err(SandboxError::Unavailable(
                "input receipt capacity reached; start a new session".into(),
            ));
        }
        data.last_input_seq = input_seq;
        data.input_receipts.insert(
            input_seq,
            SessionInputReceipt {
                digest: digest.clone(),
                state: InputDeliveryState::Prepared,
            },
        );
        data.revision += 1;
    }

    let (reply_tx, reply_rx) = oneshot::channel();
    let queued = live
        .commands
        .send(SessionCmd::Write {
            input_seq,
            bytes,
            eof,
            reply: reply_tx,
        })
        .await;
    drop(order);
    if let Err(err) = queued {
        live.lock_state()?.finish_input(input_seq, false)?;
        return Err(fs_util::unavailable(err));
    }
    let result = reply_rx
        .await
        .map_err(fs_util::unavailable)
        .and_then(|result| result);
    if let Err(err) = result {
        // A lost ACK is not allowed to undo a committed writer receipt.
        live.lock_state()?.finish_input(input_seq, false)?;
        return Err(err);
    }
    let data = live.lock_state()?;
    // A normal ACK is issued only from the actual writer's committed receipt.
    let mut ack = data.input_ack(input_seq, &digest)?.ok_or_else(|| {
        SandboxError::Unavailable("writer completed without input receipt".into())
    })?;
    ack.deduplicated = false;
    Ok(ack)
}

async fn handle_session_resize(
    state: &Arc<DaemonState>,
    session_id: &str,
    rows: u16,
    columns: u16,
) -> Result<()> {
    if rows == 0 || columns == 0 || rows > 1000 || columns > 1000 {
        return Err(SandboxError::Invalid("invalid terminal dimensions".into()));
    }
    let live = find_session(state, session_id)?;
    let (reply_tx, reply_rx) = oneshot::channel();
    live.commands
        .send(SessionCmd::Resize {
            rows,
            columns,
            reply: reply_tx,
        })
        .await
        .map_err(fs_util::unavailable)?;
    reply_rx.await.map_err(fs_util::unavailable)?
}

async fn handle_session_close(
    state: &Arc<DaemonState>,
    session_id: &str,
) -> Result<SessionSnapshot> {
    let live = find_session(state, session_id)?;
    live.stop.cancel();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let notified = live.changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        {
            let data = live.lock_state()?;
            if data.is_terminal() {
                return Ok(data.snapshot(0, 0, 65536));
            }
        }
        tokio::select! {
            biased;
            _ = notified => {}
            _ = tokio::time::sleep_until(deadline) => break,
        }
    }
    let data = live.lock_state()?;
    Ok(data.snapshot(0, 0, 65536))
}

fn handle_session_remove(state: &Arc<DaemonState>, session_id: &str) -> Result<()> {
    let mut guard = state.lock_sessions()?;
    if let Some(entry) = guard.get(session_id) {
        let is_terminal = entry.lock_state()?.is_terminal();
        if !is_terminal {
            return Err(SandboxError::Conflict(
                "cannot remove an active process session; close it first".into(),
            ));
        }
        guard.remove(session_id);
    }
    Ok(())
}

async fn handle_cleanup_ephemeral(state: &Arc<DaemonState>) -> Result<()> {
    let targets: Vec<Arc<LiveSession>> = {
        let guard = state.lock_sessions()?;
        guard
            .values()
            .filter(|s| !s.survive_host_restart)
            .cloned()
            .collect()
    };
    for session in &targets {
        session.stop.cancel();
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut first_error: Option<SandboxError> = None;
    for session in &targets {
        loop {
            let notified = session.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match session.lock_state() {
                Ok(data) => {
                    if data.is_terminal() {
                        break;
                    }
                }
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                    break;
                }
            }
            tokio::select! {
                biased;
                _ = notified => {}
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
    }
    let mut guard = state.lock_sessions()?;
    guard.retain(|_, entry| entry.survive_host_restart);
    if let Some(err) = first_error {
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn worker_executable_keeps_the_running_inode_after_unlink() {
        use std::{fs, os::unix::fs::MetadataExt};

        const WITNESS: &str = "NOFY_TEST_WORKER_INODE_WITNESS";
        if let Some(witness) = std::env::var_os(WITNESS) {
            let (worker, _keep_alive) = pin_own_executable().unwrap();
            let meta = fs::metadata(worker).unwrap();
            fs::write(witness, format!("{}:{}", meta.dev(), meta.ino())).unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("daemon");
        fs::copy(std::env::current_exe().unwrap(), &installed).unwrap();
        let image = fs::File::open(&installed).unwrap();
        let pinned = nofy_fs::path::pinned_executable_path(&image).unwrap();
        let original = image.metadata().unwrap();
        fs::remove_file(installed).unwrap();

        let witness = dir.path().join("worker-inode");
        let result = std::process::Command::new(pinned)
            .args([
                "--exact",
                "daemon::tests::worker_executable_keeps_the_running_inode_after_unlink",
                "--nocapture",
            ])
            .env(WITNESS, &witness)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(
            fs::read_to_string(witness).unwrap(),
            format!("{}:{}", original.dev(), original.ino())
        );
    }

    #[test]
    fn resolve_lease_ttl_rejects_zero_and_out_of_range() {
        assert!(resolve_lease_ttl(0).is_err());
        assert!(resolve_lease_ttl(999).is_err());
        assert!(resolve_lease_ttl(120_001).is_err());
        assert_eq!(
            resolve_lease_ttl(1_000).unwrap(),
            Duration::from_millis(1_000)
        );
        assert_eq!(
            resolve_lease_ttl(60_000).unwrap(),
            Duration::from_millis(60_000)
        );
        assert_eq!(
            resolve_lease_ttl(120_000).unwrap(),
            Duration::from_millis(120_000)
        );
    }

    #[cfg(unix)]
    #[test]
    fn bind_daemon_socket_rejects_symlinks_and_non_socket_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let sock_dir = dir.path().join("sock");
        std::fs::create_dir(&sock_dir).unwrap();
        std::fs::set_permissions(&sock_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        // 1. Dangling symlink at socket path must fail closed.
        let dangling = sock_dir.join("dangling.sock");
        std::os::unix::fs::symlink(dir.path().join("nonexistent"), &dangling).unwrap();
        let err = bind_daemon_socket(&dangling).unwrap_err();
        assert!(
            err.to_string().contains("symlink"),
            "expected symlink refusal, got: {err}"
        );

        // 2. Symlink to a real file must fail closed without touching target.
        let target = dir.path().join("protected.txt");
        std::fs::write(&target, b"keep-me").unwrap();
        let sym_file = sock_dir.join("sym.sock");
        std::os::unix::fs::symlink(&target, &sym_file).unwrap();
        let err = bind_daemon_socket(&sym_file).unwrap_err();
        assert!(
            err.to_string().contains("symlink"),
            "expected symlink refusal, got: {err}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"keep-me");

        // 3. Regular file at socket path must fail closed without clobbering it.
        let regular = sock_dir.join("regular.sock");
        std::fs::write(&regular, b"do-not-delete").unwrap();
        let err = bind_daemon_socket(&regular).unwrap_err();
        assert!(
            err.to_string().contains("non-socket"),
            "expected non-socket refusal, got: {err}"
        );
        assert_eq!(std::fs::read(&regular).unwrap(), b"do-not-delete");

        // 4. Clean bind succeeds with 0600 permissions, and second bind sees verified live listener.
        let fresh = sock_dir.join("fresh.sock");
        let BoundDaemonSocket {
            listener,
            path: bound_path,
            ..
        } = bind_daemon_socket(&fresh)
            .unwrap()
            .expect("fresh socket bound");
        let meta = std::fs::symlink_metadata(&bound_path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert!(bind_daemon_socket(&fresh).unwrap().is_none());
        drop(listener);
    }

    #[cfg(unix)]
    #[test]
    fn idle_stop_fences_accepted_but_unpolled_connections() {
        let state = Arc::new(DaemonState {
            own_exe: PathBuf::from("/bin/true"),
            _own_exe_file: None,
            #[cfg(target_os = "linux")]
            cgroup_store: None,
            sessions: Mutex::new(BTreeMap::new()),
            session_slots: Arc::new(Semaphore::new(MAX_SESSIONS)),
            active_one_shots: AtomicUsize::new(0),
            active_conns: AtomicUsize::new(0),
            admission: Mutex::new(()),
            last_activity_ms: AtomicU64::new(now_ms()),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
        });
        assert!(state.admit_connection().unwrap());
        let own = ConnGuard(state.clone());
        assert!(state.admit_connection().unwrap());
        let other = ConnGuard(state.clone());
        assert!(!state.try_stop_idle(1, None).unwrap());
        assert!(!state.stop.is_cancelled());
        drop(other);
        assert!(state.try_stop_idle(1, None).unwrap());
        assert!(!state.admit_connection().unwrap());
        drop(own);
        assert_eq!(state.active_conns.load(Ordering::Acquire), 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn idle_stop_preserves_unresolved_process_journal() {
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("journal");
        let _private = nofy_fs::private::ensure_private_dir(&journal).unwrap();
        let root = journal.canonicalize().unwrap();
        let store = crate::cgroup::linux::CgroupStore::open(&root).unwrap();
        // A private test fixture representing an unresolved entry. No real
        // cgroup or process is created; idle observation must not recover it.
        let unresolved = root.join("job-test-pending");
        std::fs::create_dir(&unresolved).unwrap();
        let state = DaemonState {
            own_exe: PathBuf::from("/bin/true"),
            _own_exe_file: None,
            cgroup_store: Some(store),
            sessions: Mutex::new(BTreeMap::new()),
            session_slots: Arc::new(Semaphore::new(MAX_SESSIONS)),
            active_one_shots: AtomicUsize::new(0),
            active_conns: AtomicUsize::new(0),
            admission: Mutex::new(()),
            last_activity_ms: AtomicU64::new(now_ms()),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
        };
        assert!(!state.try_stop_idle(0, None).unwrap());
        assert!(!state.stop.is_cancelled());
        assert!(unresolved.is_dir());
    }

    #[tokio::test]
    async fn pending_or_failed_input_duplicate_is_not_a_successful_ack() {
        let state = Arc::new(DaemonState {
            own_exe: PathBuf::from("/bin/true"),
            _own_exe_file: None,
            #[cfg(target_os = "linux")]
            cgroup_store: None,
            sessions: Mutex::new(BTreeMap::new()),
            session_slots: Arc::new(Semaphore::new(MAX_SESSIONS)),
            active_one_shots: AtomicUsize::new(0),
            active_conns: AtomicUsize::new(0),
            #[cfg(unix)]
            admission: Mutex::new(()),
            last_activity_ms: AtomicU64::new(now_ms()),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
        });
        let (cmd_tx, mut cmd_rx) = mpsc::channel(1);
        let live = Arc::new(LiveSession {
            survive_host_restart: true,
            state: Mutex::new(SessionData {
                session_id: "pending".into(),
                launch_digest: "d".into(),
                terminal: false,
                survive_host_restart: true,
                revision: 0,
                state: "running".into(),
                exit_code: None,
                error: None,
                stdout: RingBuffer::default(),
                stderr: RingBuffer::default(),
                last_input_seq: 0,
                input_receipts: BTreeMap::new(),
                finished_at_ms: None,
            }),
            commands: cmd_tx,
            input_order: tokio::sync::Mutex::new(()),
            changed: Arc::new(Notify::new()),
            stop: CancellationToken::new(),
        });
        state
            .sessions
            .lock()
            .unwrap()
            .insert("pending".into(), live);
        let owner = state.clone();
        let task = tokio::spawn(async move {
            handle_session_write(&owner, "pending", 1, b"data".to_vec(), false).await
        });
        let command = cmd_rx.recv().await.unwrap();
        let SessionCmd::Write { reply, .. } = command else {
            panic!("expected write")
        };
        // The real writer has not processed the input yet. Do not manufacture a
        // successful ACK from its sequence reservation.
        let pending = handle_session_write(&state, "pending", 1, b"data".to_vec(), false).await;
        assert!(
            pending.is_err(),
            "pending input was falsely acknowledged: {pending:?}"
        );
        reply
            .send(Err(SandboxError::Unavailable(
                "injected input delivery failure".into(),
            )))
            .unwrap();
        assert!(task.await.unwrap().is_err());
        let failed = handle_session_write(&state, "pending", 1, b"data".to_vec(), false).await;
        assert!(
            failed.is_err(),
            "failed input was falsely acknowledged: {failed:?}"
        );
        assert!(cmd_rx.try_recv().is_err(), "duplicate was sent twice");
    }

    #[test]
    fn poisoned_session_mutexes_return_unavailable_errors() {
        let state = Arc::new(DaemonState {
            own_exe: PathBuf::from("/bin/true"),
            _own_exe_file: None,
            #[cfg(target_os = "linux")]
            cgroup_store: None,
            sessions: Mutex::new(BTreeMap::new()),
            session_slots: Arc::new(Semaphore::new(MAX_SESSIONS)),
            active_one_shots: AtomicUsize::new(0),
            active_conns: AtomicUsize::new(0),
            #[cfg(unix)]
            admission: Mutex::new(()),
            last_activity_ms: AtomicU64::new(now_ms()),
            stop: CancellationToken::new(),
            tasks: TaskTracker::new(),
        });

        let (cmd_tx, _cmd_rx) = mpsc::channel(1);
        let live = Arc::new(LiveSession {
            survive_host_restart: false,
            state: Mutex::new(SessionData {
                session_id: "s1".into(),
                launch_digest: "d1".into(),
                terminal: false,
                survive_host_restart: false,
                revision: 0,
                state: "running".into(),
                exit_code: None,
                error: None,
                stdout: RingBuffer::default(),
                stderr: RingBuffer::default(),
                last_input_seq: 0,
                input_receipts: BTreeMap::new(),
                finished_at_ms: None,
            }),
            commands: cmd_tx,
            input_order: tokio::sync::Mutex::new(()),
            changed: Arc::new(Notify::new()),
            stop: CancellationToken::new(),
        });
        state
            .sessions
            .lock()
            .unwrap()
            .insert("s1".into(), live.clone());

        let live_poison = live.clone();
        let _ = std::thread::spawn(move || {
            let _guard = live_poison.state.lock().unwrap();
            panic!("intentional session state poison");
        })
        .join();

        assert!(matches!(
            state.has_non_terminal_sessions(),
            Err(SandboxError::Unavailable(_))
        ));
        assert!(matches!(
            state.prune_terminal_sessions(),
            Err(SandboxError::Unavailable(_))
        ));
        assert!(matches!(
            handle_session_list(&state),
            Err(SandboxError::Unavailable(_))
        ));
        assert!(matches!(
            handle_session_remove(&state, "s1"),
            Err(SandboxError::Unavailable(_))
        ));

        let state_poison = state.clone();
        let _ = std::thread::spawn(move || {
            let _guard = state_poison.sessions.lock().unwrap();
            panic!("intentional registry poison");
        })
        .join();

        assert!(matches!(
            state.cancel_all_sessions(true),
            Err(SandboxError::Unavailable(_))
        ));
        assert!(matches!(
            find_session(&state, "s1"),
            Err(SandboxError::Unavailable(_))
        ));
    }
}
