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

#[cfg(unix)]
mod cgroup_tree;
#[cfg(unix)]
mod oneshot;
#[cfg(unix)]
mod rpc;
mod session;
#[cfg(unix)]
mod session_runtime;
#[cfg(test)]
mod tests;

use crate::types::{Result, SandboxError};
#[cfg(unix)]
use crate::{fs_util, protocol};
use session::LiveSession;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Semaphore;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const MAX_SESSIONS: usize = 32;
const MAX_INPUT_RECEIPTS: usize = 4096;
const TERMINAL_SESSION_TTL: Duration = Duration::from_secs(3600);
const MAX_TERMINAL_SESSIONS: usize = 128;
const MIN_LEASE_TTL_MS: u64 = 1_000;
const MAX_LEASE_TTL_MS: u64 = 120_000;
#[cfg(unix)]
const DEFAULT_LEASE_TTL_MS: u64 = 60_000;
#[cfg(unix)]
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
                        rpc::handle_connection(state_conn, stream).await;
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

#[cfg(unix)]
struct ConnGuard(Arc<DaemonState>);
#[cfg(unix)]
impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.touch();
        self.0.active_conns.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(unix)]
struct OneShotGuard(Arc<DaemonState>);
#[cfg(unix)]
impl Drop for OneShotGuard {
    fn drop(&mut self) {
        self.0.touch();
        self.0.active_one_shots.fetch_sub(1, Ordering::AcqRel);
    }
}
