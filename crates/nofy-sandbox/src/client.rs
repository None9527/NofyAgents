//! `DaemonClient` and `ProcessTreeManager`: single-track IPC client for `nofy-proc-daemon`.
//!
//! Every OS command, probe, process tree, and interactive PTY/stdio session routes
//! exclusively through `DaemonClient` to `nofy-proc-daemon`. There is no Host-local
//! direct spawn fallback.

use crate::{
    confine, fs_util,
    protocol::{
        self, DaemonRequest, DaemonResponse, StreamControl, read_frame, read_frame_sync,
        write_frame, write_frame_sync,
    },
    types::{
        Bootstrap, CgroupConfig, ExecOutput, Invocation, NamespaceLimits, Result, SandboxError,
        SandboxSpec, SessionInputReceipt, SessionSnapshot, SessionSummary, SingleProcessProfile,
        WriteAck,
    },
};
use nofy_fs::path::{FileIdentity, FileKind};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, oneshot};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

fn decode_input_receipts(
    receipts: Vec<(u64, SessionInputReceipt)>,
) -> Result<BTreeMap<u64, SessionInputReceipt>> {
    let count = receipts.len();
    let map: BTreeMap<_, _> = receipts.into_iter().collect();
    if map.len() != count || map.contains_key(&0) {
        return Err(SandboxError::Unavailable(
            "invalid duplicate or zero input receipt sequence".into(),
        ));
    }
    Ok(map)
}

#[cfg(test)]
#[test]
fn duplicate_exact_receipt_wire_entries_are_rejected() {
    use crate::types::InputDeliveryState;
    let pending = SessionInputReceipt {
        digest: "one".into(),
        state: InputDeliveryState::Prepared,
    };
    let committed = SessionInputReceipt {
        digest: "other".into(),
        state: InputDeliveryState::Committed,
    };
    assert!(decode_input_receipts(vec![(7, pending.clone()), (7, committed)]).is_err());
    assert!(decode_input_receipts(vec![(0, pending.clone())]).is_err());
    assert_eq!(
        decode_input_receipts(vec![(7, pending.clone())])
            .unwrap()
            .get(&7),
        Some(&pending)
    );
}

const MAX_HELPER_BYTES: u64 = 512 * 1024 * 1024;
const HASH_CHUNK_BYTES: usize = 64 * 1024;
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 300;
const DEFAULT_LEASE_TTL_MS: u64 = 60_000;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const MAX_TREE_OWNERS: u32 = 2;

/// Reply to an idle-only shutdown observation. Requested is not a
/// confirmation of physical daemon exit; NotListening is not process proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleShutdownOutcome {
    Requested,
    Busy,
    NotListening,
}

/// Immutable pinned binding for the `nofy-proc-daemon` executable.
/// Verified via full streaming SHA-256 and pinned by FD (`/proc/self/fd/<fd>`)
/// on Linux so atomic on-disk binary upgrades never break running hosts.
#[derive(Clone, Default)]
pub struct HelperBinding(Arc<OnceLock<InstalledHelper>>);

struct PinnedHelper {
    file: File,
    exec_path: PathBuf,
    verified: Option<FileStamp>,
}

enum BindingKind {
    Pinned(Mutex<PinnedHelper>),
    Path {
        path: PathBuf,
        verified: Mutex<Option<FileStamp>>,
    },
}

struct InstalledHelper {
    digest: String,
    binding: BindingKind,
    #[cfg(test)]
    reads: std::sync::atomic::AtomicUsize,
}

#[derive(PartialEq, Eq)]
struct FileStamp(FileIdentity);

impl FileStamp {
    fn of(identity: FileIdentity) -> Result<Self> {
        if identity.kind() != FileKind::File || identity.len() > MAX_HELPER_BYTES {
            return Err(helper_changed());
        }
        Ok(Self(identity))
    }

    fn of_file(file: &File) -> Result<Self> {
        Self::of(FileIdentity::of_file(file).map_err(|_| helper_changed())?)
    }

    fn of_path(path: &Path) -> Result<Self> {
        Self::of(FileIdentity::of_path(path).map_err(|_| helper_changed())?)
    }
}

fn helper_changed() -> SandboxError {
    SandboxError::Unavailable("loader helper binary changed or is unavailable".into())
}

fn hash_file(file: &mut File) -> Result<(String, FileStamp)> {
    let before = FileStamp::of_file(file)?;
    file.seek(SeekFrom::Start(0))
        .map_err(|_| helper_changed())?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0u8; HASH_CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        let count = file.read(&mut chunk).map_err(|_| helper_changed())?;
        if count == 0 {
            break;
        }
        total = total.saturating_add(count as u64);
        if total > MAX_HELPER_BYTES {
            return Err(helper_changed());
        }
        let slice = chunk.get(..count).ok_or_else(helper_changed)?;
        hasher.update(slice);
    }
    if before != FileStamp::of_file(file)? {
        return Err(helper_changed());
    }
    Ok((format!("{:x}", hasher.finalize()), before))
}

fn open_and_hash(path: &Path) -> Result<(File, String, FileStamp)> {
    let mut options = OpenOptions::new();
    options.read(true);
    let mut file = nofy_fs::path::open_no_follow(&options, path).map_err(|_| helper_changed())?;
    let (digest, stamp) = hash_file(&mut file)?;
    if stamp != FileStamp::of_path(path)? {
        return Err(helper_changed());
    }
    Ok((file, digest, stamp))
}

impl HelperBinding {
    pub fn install(&self, path: &Path) -> Result<()> {
        let path = std::fs::canonicalize(path).map_err(fs_util::unavailable)?;
        let (file, digest, stamp) = open_and_hash(&path)?;
        let binding = match nofy_fs::path::pinned_executable_path(&file) {
            Some(exec_path) => BindingKind::Pinned(Mutex::new(PinnedHelper {
                file,
                exec_path,
                verified: Some(stamp),
            })),
            None => BindingKind::Path {
                path,
                verified: Mutex::new(Some(stamp)),
            },
        };
        self.0
            .set(InstalledHelper {
                digest,
                binding,
                #[cfg(test)]
                reads: std::sync::atomic::AtomicUsize::new(1),
            })
            .map_err(|_| SandboxError::Invalid("loader helper is already bound".into()))
    }

    pub fn bound(&self) -> bool {
        self.0.get().is_some()
    }

    /// Content identity of the actual pinned helper, not a path-only check.
    pub fn digest(&self) -> Option<&str> {
        self.0.get().map(|helper| helper.digest.as_str())
    }

    pub fn path(&self) -> Result<PathBuf> {
        let installed = self.0.get().ok_or_else(|| {
            SandboxError::Invalid("isolated process helper is not installed".into())
        })?;
        match &installed.binding {
            BindingKind::Pinned(pinned) => {
                let mut pinned = pinned.lock().map_err(|_| helper_changed())?;
                let current = FileStamp::of_file(&pinned.file)?;
                if pinned.verified.as_ref() == Some(&current) {
                    return Ok(pinned.exec_path.clone());
                }
                pinned.verified = None;
                #[cfg(test)]
                installed.reads.fetch_add(1, Ordering::SeqCst);
                let (digest, stamp) = hash_file(&mut pinned.file)?;
                if digest != installed.digest {
                    return Err(helper_changed());
                }
                pinned.verified = Some(stamp);
                Ok(pinned.exec_path.clone())
            }
            BindingKind::Path { path, verified } => {
                let current = FileStamp::of_path(path)?;
                let mut verified = verified.lock().map_err(|_| helper_changed())?;
                if verified.as_ref() == Some(&current) {
                    return Ok(path.clone());
                }
                *verified = None;
                #[cfg(test)]
                installed.reads.fetch_add(1, Ordering::SeqCst);
                let (_, digest, stamp) = open_and_hash(path)?;
                if digest != installed.digest {
                    return Err(helper_changed());
                }
                *verified = Some(stamp);
                Ok(path.clone())
            }
        }
    }
}

/// Exclusive maintenance hold over one-shot process-tree supervision.
pub struct QuiesceGuard {
    _permits: OwnedSemaphorePermit,
    state: Arc<WorkerState>,
}

impl Drop for QuiesceGuard {
    fn drop(&mut self) {
        self.state.quiescing.store(false, Ordering::Release);
    }
}

struct QuiesceFlagReset(Arc<WorkerState>);
impl Drop for QuiesceFlagReset {
    fn drop(&mut self) {
        self.0.quiescing.store(false, Ordering::Release);
    }
}

struct WorkerState {
    gate: Mutex<()>,
    stop: CancellationToken,
    quiescing: AtomicBool,
    maintenance: Notify,
    tasks: TaskTracker,
    slots: Arc<Semaphore>,
}

#[derive(Clone)]
struct Workers(Arc<WorkerState>);

impl Default for Workers {
    fn default() -> Self {
        Self(Arc::new(WorkerState {
            gate: Mutex::new(()),
            stop: CancellationToken::new(),
            quiescing: AtomicBool::new(false),
            maintenance: Notify::new(),
            tasks: TaskTracker::new(),
            slots: Arc::new(Semaphore::new(MAX_TREE_OWNERS as usize)),
        }))
    }
}

fn tree_unavailable(message: impl std::fmt::Display) -> SandboxError {
    SandboxError::Unavailable(format!("process-tree supervision: {message}"))
}

impl Workers {
    fn stopped(&self) -> bool {
        self.0.stop.is_cancelled()
    }

    fn check_admission(&self, cancel: &CancellationToken) -> Result<()> {
        if self.stopped() {
            return Err(tree_unavailable("manager is shutting down"));
        }
        if self.0.quiescing.load(Ordering::Acquire) {
            return Err(tree_unavailable("manager is quiescing for maintenance"));
        }
        if cancel.is_cancelled() {
            return Err(tree_unavailable("cancelled before acquisition"));
        }
        Ok(())
    }

    /// Capacity is a recyclable physical owner slot, not a command failure.
    /// A queued caller holds no owner task and cannot cross a maintenance fence.
    async fn spawn(
        &self,
        cancel: &CancellationToken,
        future: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<()> {
        let maintenance = self.0.maintenance.notified();
        tokio::pin!(maintenance);
        maintenance.as_mut().enable();
        {
            let _gate = self.0.gate.lock().map_err(tree_unavailable)?;
            self.check_admission(cancel)?;
        }
        let slot = tokio::select! {
            biased;
            _ = self.0.stop.cancelled() => return Err(tree_unavailable("manager is shutting down")),
            _ = cancel.cancelled() => return Err(tree_unavailable("cancelled before acquisition")),
            _ = &mut maintenance => return Err(tree_unavailable("manager is quiescing for maintenance")),
            permit = self.0.slots.clone().acquire_owned() =>
                permit.map_err(|_| tree_unavailable("manager is shutting down"))?,
        };
        let _gate = self.0.gate.lock().map_err(tree_unavailable)?;
        self.check_admission(cancel)?;
        self.0.tasks.spawn(async move {
            let _slot = slot;
            future.await;
        });
        Ok(())
    }

    fn stop(&self) -> Result<()> {
        let gate = self.0.gate.lock().map_err(tree_unavailable);
        self.0.stop.cancel();
        self.0.tasks.close();
        drop(gate?);
        Ok(())
    }

    async fn drain(&self) -> Result<()> {
        self.stop()?;
        tokio::time::timeout(Duration::from_secs(15), self.0.tasks.wait())
            .await
            .map_err(|_| {
                tree_unavailable("physical owners have not drained; records and resources retained")
            })
    }

    async fn quiesce(&self) -> Result<QuiesceGuard> {
        {
            let _gate = self.0.gate.lock().map_err(tree_unavailable)?;
            if self.stopped() {
                return Err(tree_unavailable("manager is shutting down"));
            }
            if self.0.quiescing.swap(true, Ordering::AcqRel) {
                return Err(tree_unavailable("manager is already quiescing"));
            }
            // Reject already-queued admissions before maintenance acquires
            // all permits: their held scratch/cache leases must be released.
            self.0.maintenance.notify_waiters();
        }
        let reset = QuiesceFlagReset(self.0.clone());
        let permits = tokio::time::timeout(
            Duration::from_secs(15),
            self.0.slots.clone().acquire_many_owned(MAX_TREE_OWNERS),
        )
        .await
        .map_err(|_| {
            tree_unavailable("physical owners have not quiesced; records and resources retained")
        })?
        .map_err(|_| tree_unavailable("manager is shutting down"))?;
        if self.stopped() {
            return Err(tree_unavailable("manager is shutting down"));
        }
        std::mem::forget(reset);
        Ok(QuiesceGuard {
            _permits: permits,
            state: self.0.clone(),
        })
    }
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
    fn rejected(error: SandboxError) -> Self {
        Self {
            error,
            acknowledgement_unknown: false,
        }
    }
    #[cfg(unix)]
    fn unknown(error: SandboxError) -> Self {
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

    fn verify_bound_helper(&self) -> Result<()> {
        if self.0.helper.bound() {
            let _ = self.0.helper.path()?;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn verify_socket_path(&self) -> std::io::Result<()> {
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
    fn try_connect_existing_sync(&self) -> std::io::Result<std::os::unix::net::UnixStream> {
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
    async fn connect_or_spawn(&self) -> Result<tokio::net::UnixStream> {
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
    async fn rpc(&self, request: &DaemonRequest) -> Result<DaemonResponse> {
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
    async fn rpc(&self, _request: &DaemonRequest) -> Result<DaemonResponse> {
        Err(SandboxError::Unavailable(
            "isolation_unavailable: nofy-proc-daemon requires Unix Domain Sockets".into(),
        ))
    }

    /// Queries an already-running daemon without spawning a new one.
    /// Returns `Ok(None)` if no daemon is currently listening on the socket.
    #[cfg(unix)]
    pub fn session_list_if_running_sync(&self) -> Result<Option<Vec<SessionSummary>>> {
        let mut stream = match self.try_connect_existing_sync() {
            Ok(s) => s,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(fs_util::unavailable(err)),
        };
        write_frame_sync(&mut stream, &DaemonRequest::SessionList).map_err(fs_util::unavailable)?;
        match read_frame_sync(&mut stream).map_err(fs_util::unavailable)? {
            DaemonResponse::Sessions { sessions } => Ok(Some(sessions)),
            DaemonResponse::Error {
                error_kind,
                message,
            } => Err(DaemonResponse::into_error(error_kind, message)),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected daemon response: {other:?}"
            ))),
        }
    }

    #[cfg(not(unix))]
    pub fn session_list_if_running_sync(&self) -> Result<Option<Vec<SessionSummary>>> {
        Ok(None)
    }

    /// Synchronously terminates any non-surviving (`survive_host_restart == false`)
    /// sessions on an already-running daemon without spawning a new daemon.
    /// Returns `Ok(true)` if an active daemon was contacted and cleaned up.
    #[cfg(unix)]
    pub fn cleanup_ephemeral_if_running_sync(&self) -> Result<bool> {
        let mut stream = match self.try_connect_existing_sync() {
            Ok(s) => s,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(false);
            }
            Err(err) => return Err(fs_util::unavailable(err)),
        };
        write_frame_sync(&mut stream, &DaemonRequest::CleanupEphemeral)
            .map_err(fs_util::unavailable)?;
        match read_frame_sync(&mut stream).map_err(fs_util::unavailable)? {
            DaemonResponse::Ok => Ok(true),
            DaemonResponse::Error {
                error_kind,
                message,
            } => Err(DaemonResponse::into_error(error_kind, message)),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected cleanup_ephemeral response: {other:?}"
            ))),
        }
    }

    #[cfg(not(unix))]
    pub fn cleanup_ephemeral_if_running_sync(&self) -> Result<bool> {
        Ok(false)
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
        let mut stream = self.connect_or_spawn().await?;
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
        write_frame(&mut stream, &req)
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
                "unexpected single-process daemon response: {other:?}"
            ))),
        }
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
        let mut stream = self.connect_or_spawn().await?;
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
        write_frame(&mut stream, &req)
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
                "unexpected namespace one-shot daemon response: {other:?}"
            ))),
        }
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

    /// Starts a long-lived interactive PTY or stdio session inside `nofy-proc-daemon`.
    #[allow(clippy::too_many_arguments)]
    pub async fn session_start(
        &self,
        session_id: String,
        program: PathBuf,
        arguments: Vec<String>,
        environment: BTreeMap<String, String>,
        cwd: PathBuf,
        sandbox: Option<SandboxSpec>,
        limits: NamespaceLimits,
        timeout: Duration,
        output_limit: usize,
        terminal: bool,
        rows: u16,
        columns: u16,
        survive_host_restart: bool,
    ) -> Result<SessionSnapshot> {
        self.session_start_observed(
            session_id,
            program,
            arguments,
            environment,
            cwd,
            sandbox,
            limits,
            timeout,
            output_limit,
            terminal,
            rows,
            columns,
            survive_host_restart,
        )
        .await
        .map_err(|failure| failure.error)
    }

    /// Starts a session while observing whether its acknowledgement was lost.
    #[allow(clippy::too_many_arguments)]
    pub async fn session_start_observed(
        &self,
        session_id: String,
        program: PathBuf,
        arguments: Vec<String>,
        environment: BTreeMap<String, String>,
        cwd: PathBuf,
        sandbox: Option<SandboxSpec>,
        limits: NamespaceLimits,
        timeout: Duration,
        output_limit: usize,
        terminal: bool,
        rows: u16,
        columns: u16,
        survive_host_restart: bool,
    ) -> std::result::Result<SessionSnapshot, SessionStartFailure> {
        let expected_session = session_id.clone();
        let req = DaemonRequest::SessionStart {
            session_id,
            program,
            arguments,
            environment,
            cwd,
            sandbox,
            limits,
            timeout_ms: timeout.as_millis().clamp(1, 86_400_000) as u64,
            output_limit,
            terminal,
            rows,
            columns,
            survive_host_restart,
        };
        #[cfg(unix)]
        {
            let mut stream = self
                .connect_or_spawn()
                .await
                .map_err(SessionStartFailure::rejected)?;
            // Even a write/flush error may mean the daemon received the frame.
            write_frame(&mut stream, &req)
                .await
                .map_err(|err| SessionStartFailure::unknown(fs_util::unavailable(err)))?;
            let response: DaemonResponse = read_frame(&mut stream)
                .await
                .map_err(|err| SessionStartFailure::unknown(fs_util::unavailable(err)))?;
            match response {
                DaemonResponse::Session(snapshot) if snapshot.session_id == expected_session => {
                    Ok(snapshot)
                }
                DaemonResponse::Error {
                    error_kind,
                    message,
                } => Err(SessionStartFailure::rejected(DaemonResponse::into_error(
                    error_kind, message,
                ))),
                _ => Err(SessionStartFailure::unknown(SandboxError::Unavailable(
                    "unexpected session_start acknowledgement; exact session must be queried"
                        .into(),
                ))),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (req, expected_session);
            Err(SessionStartFailure::rejected(SandboxError::Unavailable(
                "isolation_unavailable: nofy-proc-daemon requires Unix Domain Sockets".into(),
            )))
        }
    }

    /// Attaches to an existing session and reads buffered output after the given cursors.
    pub async fn session_attach(
        &self,
        session_id: &str,
        stdout_after: u64,
        stderr_after: u64,
        limit: usize,
        wait_ms: u64,
    ) -> Result<SessionSnapshot> {
        let req = DaemonRequest::SessionAttach {
            session_id: session_id.into(),
            stdout_after,
            stderr_after,
            limit,
            wait_ms,
        };
        match self.rpc(&req).await? {
            DaemonResponse::Session(snapshot) => Ok(snapshot),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected session_attach response: {other:?}"
            ))),
        }
    }

    /// Writes input bytes with monotonic `input_seq` deduplication.
    pub async fn session_write(
        &self,
        session_id: &str,
        input_seq: u64,
        bytes: Vec<u8>,
        eof: bool,
    ) -> Result<WriteAck> {
        let digest =
            fs_util::hash(&serde_json::to_vec(&(&bytes, eof)).map_err(fs_util::unavailable)?);
        let req = DaemonRequest::SessionWrite {
            session_id: session_id.into(),
            input_seq,
            bytes,
            eof,
        };
        match self.rpc(&req).await? {
            DaemonResponse::WriteAck(ack)
                if ack.session_id == session_id
                    && ack.input_seq == input_seq
                    && ack.confirmed_digest.as_deref() == Some(digest.as_str()) =>
            {
                Ok(ack)
            }
            DaemonResponse::WriteAck(_) => Err(SandboxError::Unavailable(
                "input acknowledgement lacked exact committed delivery proof; do not resend".into(),
            )),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected session_write response: {other:?}"
            ))),
        }
    }

    pub async fn session_resize(&self, session_id: &str, rows: u16, columns: u16) -> Result<()> {
        let req = DaemonRequest::SessionResize {
            session_id: session_id.into(),
            rows,
            columns,
        };
        match self.rpc(&req).await? {
            DaemonResponse::Ok => Ok(()),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected session_resize response: {other:?}"
            ))),
        }
    }

    pub async fn session_close(&self, session_id: &str) -> Result<SessionSnapshot> {
        let req = DaemonRequest::SessionClose {
            session_id: session_id.into(),
        };
        match self.rpc(&req).await? {
            DaemonResponse::Session(snapshot) => Ok(snapshot),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected session_close response: {other:?}"
            ))),
        }
    }

    pub async fn session_remove(&self, session_id: &str) -> Result<()> {
        let req = DaemonRequest::SessionRemove {
            session_id: session_id.into(),
        };
        match self.rpc(&req).await? {
            DaemonResponse::Ok => Ok(()),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected session_remove response: {other:?}"
            ))),
        }
    }

    pub async fn session_input_receipts(
        &self,
        session_id: &str,
        input_seqs: Vec<u64>,
    ) -> Result<BTreeMap<u64, SessionInputReceipt>> {
        let req = DaemonRequest::SessionInputReceipts {
            session_id: session_id.into(),
            input_seqs,
        };
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            self.verify_socket_path().map_err(fs_util::unavailable)?;
            let mut stream = tokio::net::UnixStream::connect(self.socket_path())
                .await
                .map_err(fs_util::unavailable)?;
            protocol::verify_peer_uid(stream.as_raw_fd()).map_err(fs_util::unavailable)?;
            // A read-only reconciliation query must not start a replacement daemon.
            write_frame(&mut stream, &req)
                .await
                .map_err(fs_util::unavailable)?;
            match read_frame(&mut stream)
                .await
                .map_err(fs_util::unavailable)?
            {
                DaemonResponse::SessionInputReceipts { receipts } => {
                    decode_input_receipts(receipts)
                }
                DaemonResponse::Error {
                    error_kind,
                    message,
                } => Err(DaemonResponse::into_error(error_kind, message)),
                _ => Err(SandboxError::Unavailable(
                    "exact input receipt query unavailable".into(),
                )),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = req;
            Err(SandboxError::Unavailable(
                "exact input receipt query unavailable on this platform".into(),
            ))
        }
    }

    /// Startup recovery asks only for unresolved sequences of this session.
    /// Legacy daemon cannot provide the new proof; the caller keeps uncertainty.
    #[cfg(unix)]
    pub fn session_input_receipts_if_running_sync(
        &self,
        session_id: &str,
        input_seqs: Vec<u64>,
    ) -> Result<BTreeMap<u64, SessionInputReceipt>> {
        let mut stream = self
            .try_connect_existing_sync()
            .map_err(fs_util::unavailable)?;
        let req = DaemonRequest::SessionInputReceipts {
            session_id: session_id.into(),
            input_seqs,
        };
        write_frame_sync(&mut stream, &req).map_err(fs_util::unavailable)?;
        match read_frame_sync(&mut stream).map_err(fs_util::unavailable)? {
            DaemonResponse::SessionInputReceipts { receipts } => decode_input_receipts(receipts),
            DaemonResponse::Error {
                error_kind,
                message,
            } => Err(DaemonResponse::into_error(error_kind, message)),
            _ => Err(SandboxError::Unavailable(
                "exact input receipt query unavailable".into(),
            )),
        }
    }

    #[cfg(not(unix))]
    pub fn session_input_receipts_if_running_sync(
        &self,
        _session_id: &str,
        _input_seqs: Vec<u64>,
    ) -> Result<BTreeMap<u64, SessionInputReceipt>> {
        Err(SandboxError::Unavailable(
            "exact input receipt query unavailable on this platform".into(),
        ))
    }

    pub async fn session_list(&self) -> Result<Vec<SessionSummary>> {
        match self.rpc(&DaemonRequest::SessionList).await? {
            DaemonResponse::Sessions { sessions } => Ok(sessions),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected session_list response: {other:?}"
            ))),
        }
    }

    /// Terminates all non-surviving (`survive_host_restart == false`) sessions on
    /// the daemon while leaving `survive_host_restart: true` PTYs running untouched.
    #[cfg(unix)]
    pub async fn cleanup_ephemeral(&self) -> Result<()> {
        match self.try_connect_existing_sync() {
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(());
            }
            Err(err) => return Err(fs_util::unavailable(err)),
        }
        match self.rpc(&DaemonRequest::CleanupEphemeral).await? {
            DaemonResponse::Ok => Ok(()),
            other => Err(SandboxError::Unavailable(format!(
                "unexpected cleanup_ephemeral response: {other:?}"
            ))),
        }
    }

    /// This backend cannot admit any daemon sessions on non-Unix platforms.
    /// Lifecycle cleanup therefore has nothing to terminate; actual operations
    /// still reject unsupported isolation through the normal RPC boundary.
    #[cfg(not(unix))]
    pub async fn cleanup_ephemeral(&self) -> Result<()> {
        Ok(())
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

/// Process-tree supervision facade backed exclusively by `DaemonClient`.
/// Preserves detached ownership of `hold: H` until `nofy-proc-daemon` confirms
/// physical cgroup teardown and journal erasure.
#[derive(Clone)]
pub struct ProcessTreeManager {
    daemon: DaemonClient,
    workers: Workers,
    journal_dir: Option<PathBuf>,
}

impl ProcessTreeManager {
    pub fn from_daemon(daemon: DaemonClient, journal_dir: Option<PathBuf>) -> Self {
        Self {
            daemon,
            workers: Workers::default(),
            journal_dir,
        }
    }

    /// Opens a standalone process-tree manager backed by `nofy-proc-daemon`.
    pub fn open(private_directory: &Path) -> Result<Self> {
        let daemon = DaemonClient::open_for_cgroup_journal(private_directory)?;
        let manager = Self {
            daemon,
            workers: Workers::default(),
            journal_dir: Some(private_directory.to_path_buf()),
        };
        if has_pending_journal_entries(private_directory) {
            let _ = manager.recover();
        }
        Ok(manager)
    }

    pub fn daemon(&self) -> &DaemonClient {
        &self.daemon
    }

    pub fn pending(&self) -> Result<usize> {
        #[cfg(unix)]
        if self.daemon.try_connect_existing_sync().is_err()
            && self
                .journal_dir
                .as_deref()
                .is_some_and(|dir| !has_pending_journal_entries(dir))
        {
            return Ok(0);
        }
        self.daemon.cgroup_pending_sync()
    }

    pub fn recover(&self) -> Result<()> {
        #[cfg(unix)]
        if self.daemon.try_connect_existing_sync().is_err()
            && self
                .journal_dir
                .as_deref()
                .is_some_and(|dir| !has_pending_journal_entries(dir))
        {
            return Ok(());
        }
        self.daemon.cgroup_recover_sync()
    }

    pub fn shutdown(&self) {
        if let Err(err) = self.workers.stop() {
            eprintln!("nofy-sandbox: {err}");
        }
    }

    pub fn active(&self) -> usize {
        self.workers.0.tasks.len()
    }

    pub async fn quiesce(&self) -> Result<QuiesceGuard> {
        let guard = self.workers.quiesce().await?;
        let daemon = self.daemon.clone();
        let has_entries = self
            .journal_dir
            .as_deref()
            .is_none_or(has_pending_journal_entries);
        if has_entries || daemon.session_list_if_running_sync()?.is_some() {
            tokio::task::spawn_blocking(move || {
                daemon.cgroup_recover_sync()?;
                if daemon.cgroup_pending_sync()? != 0 {
                    return Err(tree_unavailable(
                        "durable physical owners remain; quiesce is not complete",
                    ));
                }
                Ok(())
            })
            .await
            .map_err(tree_unavailable)??;
        }
        Ok(guard)
    }

    pub async fn drain(&self) -> Result<()> {
        self.workers.drain().await?;
        let daemon = self.daemon.clone();
        let has_entries = self
            .journal_dir
            .as_deref()
            .is_none_or(has_pending_journal_entries);
        if has_entries || daemon.session_list_if_running_sync()?.is_some() {
            tokio::task::spawn_blocking(move || {
                daemon.cgroup_recover_sync()?;
                if daemon.cgroup_pending_sync()? != 0 {
                    return Err(tree_unavailable(
                        "durable physical owners remain; drain is not complete",
                    ));
                }
                Ok(())
            })
            .await
            .map_err(tree_unavailable)??;
        }
        Ok(())
    }

    pub async fn supervise<H: Send + 'static>(
        &self,
        config: CgroupConfig,
        helper: PathBuf,
        invocation: Invocation,
        cancel: CancellationToken,
        hold: H,
    ) -> Result<ExecOutput> {
        self.supervise_inner(config, helper, invocation, cancel, hold, None)
            .await
    }

    pub async fn supervise_confined<H: Send + 'static>(
        &self,
        config: CgroupConfig,
        helper: PathBuf,
        invocation: Invocation,
        cancel: CancellationToken,
        hold: H,
        sandbox: SandboxSpec,
    ) -> Result<ExecOutput> {
        self.supervise_inner(config, helper, invocation, cancel, hold, Some(sandbox))
            .await
    }

    /// Runs a one-shot namespace process tree through `nofy-proc-daemon` inside
    /// a detached owner task so `hold` stays alive until physical teardown completes.
    pub async fn supervise_namespace<H: Send + 'static>(
        &self,
        invocation: Invocation,
        sandbox: SandboxSpec,
        limits: NamespaceLimits,
        cancel: CancellationToken,
        hold: H,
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
        let (tx, rx) = oneshot::channel();
        let dropped = CancellationToken::new();
        let _drop = dropped.clone().drop_guard();
        let daemon = self.daemon.clone();
        let stop_token = self.workers.0.stop.clone();

        let admission_cancel = cancel.clone();
        self.workers
            .spawn(&admission_cancel, async move {
                let _hold = hold;
                let combined_cancel = CancellationToken::new();
                let combined_watch = combined_cancel.clone();
                let monitor = tokio::spawn(async move {
                    tokio::select! {
                        biased;
                        _ = dropped.cancelled() => combined_watch.cancel(),
                        _ = cancel.cancelled() => combined_watch.cancel(),
                        _ = stop_token.cancelled() => combined_watch.cancel(),
                    }
                });
                let result = daemon
                    .run_namespace_one_shot(invocation, sandbox, limits, combined_cancel)
                    .await;
                monitor.abort();
                let _ = tx.send(result);
            })
            .await?;

        rx.await.map_err(|_| {
            tree_unavailable("namespace supervision owner stopped without a receipt")
        })?
    }

    #[cfg(unix)]
    async fn supervise_inner<H: Send + 'static>(
        &self,
        config: CgroupConfig,
        helper: PathBuf,
        invocation: Invocation,
        cancel: CancellationToken,
        hold: H,
        sandbox: Option<SandboxSpec>,
    ) -> Result<ExecOutput> {
        config.validate()?;
        if !helper.is_absolute()
            || !(Duration::from_millis(1)..=Duration::from_secs(600)).contains(&invocation.timeout)
            || invocation.input.len() > 8 * 1024 * 1024
            || !(1..=8 * 1024 * 1024).contains(&invocation.output_limit)
        {
            return Err(SandboxError::Invalid(
                "invalid supervised IO or launch bounds".into(),
            ));
        }
        if !self.daemon.helper_ready() {
            let _ = self.daemon.install_helper(&helper);
        }

        // Validate Bootstrap structure eagerly before spawning a worker slot.
        let check_profile = Bootstrap {
            parent_pid: std::process::id(),
            program: invocation.program.clone(),
            arguments: invocation.arguments.clone(),
            environment: invocation.environment.clone(),
            cwd: invocation.cwd.clone(),
            sandbox: sandbox.clone(),
            session: None,
        };
        let _ = check_profile.encode()?;

        let (sender, receiver) = oneshot::channel();
        let dropped = CancellationToken::new();
        let _drop = dropped.clone().drop_guard();
        let manager = self.clone();

        let admission_cancel = cancel.clone();
        self.workers.spawn(&admission_cancel, async move {
            let _hold = hold;
            let mut sender = Some(sender);

            if dropped.is_cancelled() || cancel.is_cancelled() || manager.workers.stopped() {
                respond_once(
                    &mut sender,
                    Err(tree_unavailable("cancelled before acquisition")),
                );
                return;
            }

            let mut stream = match manager.daemon.connect_or_spawn().await {
                Ok(s) => s,
                Err(err) => {
                    respond_once(&mut sender, Err(err));
                    return;
                }
            };

            let req = DaemonRequest::RunProcessTree {
                cgroup: Some(config),
                program: invocation.program,
                arguments: invocation.arguments,
                environment: invocation.environment,
                cwd: invocation.cwd,
                input: invocation.input,
                timeout_ms: invocation.timeout.as_millis().clamp(1, 600_000) as u64,
                output_limit: invocation.output_limit,
                sandbox,
                namespace_limits: None,
                lease_ttl_ms: DEFAULT_LEASE_TTL_MS,
            };
            if let Err(err) = write_frame(&mut stream, &req).await {
                respond_once(&mut sender, Err(tree_unavailable(err)));
                return;
            }

            let (mut reader, mut writer) = stream.into_split();
            let stop_token = manager.workers.0.stop.clone();
            let cancel_sent = Arc::new(AtomicBool::new(false));
            let cancel_sent_writer = cancel_sent.clone();
            let writer_done = CancellationToken::new();
            let writer_done_child = writer_done.clone();

            let control_task = tokio::spawn(async move {
                let mut ticker = tokio::time::interval(HEARTBEAT_INTERVAL);
                ticker.tick().await;
                loop {
                    tokio::select! {
                        biased;
                        _ = writer_done_child.cancelled() => break,
                        _ = dropped.cancelled() => {
                            if !cancel_sent_writer.swap(true, Ordering::AcqRel) {
                                let _ = write_frame(&mut writer, &StreamControl::Cancel).await;
                            }
                            break;
                        }
                        _ = cancel.cancelled() => {
                            if !cancel_sent_writer.swap(true, Ordering::AcqRel) {
                                let _ = write_frame(&mut writer, &StreamControl::Cancel).await;
                            }
                            break;
                        }
                        _ = stop_token.cancelled() => {
                            if !cancel_sent_writer.swap(true, Ordering::AcqRel) {
                                let _ = write_frame(&mut writer, &StreamControl::Cancel).await;
                            }
                            break;
                        }
                        _ = ticker.tick() => {
                            if write_frame(&mut writer, &StreamControl::Heartbeat).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });

            loop {
                match read_frame::<_, DaemonResponse>(&mut reader).await {
                    Ok(DaemonResponse::Exec {
                        exit_code,
                        signal,
                        stdout,
                        stderr,
                        stderr_truncated,
                    }) => {
                        respond_once(
                            &mut sender,
                            Ok(ExecOutput {
                                exit_code,
                                signal,
                                stdout,
                                stderr,
                                stderr_truncated,
                            }),
                        );
                        break;
                    }
                    Ok(DaemonResponse::CleanupFailed { message }) => {
                        // Notify caller immediately while continuing to hold `_hold`
                        // until daemon finishes retrying physical cleanup.
                        respond_once(&mut sender, Err(SandboxError::Unavailable(message)));
                    }
                    Ok(DaemonResponse::CleanupDone) => {
                        break;
                    }
                    Ok(DaemonResponse::Error {
                        error_kind,
                        message,
                    }) => {
                        respond_once(
                            &mut sender,
                            Err(DaemonResponse::into_error(error_kind, message)),
                        );
                        break;
                    }
                    Ok(other) => {
                        respond_once(
                            &mut sender,
                            Err(tree_unavailable(format!(
                                "unexpected daemon response: {other:?}"
                            ))),
                        );
                        break;
                    }
                    Err(err) => {
                        respond_once(&mut sender, Err(tree_unavailable(err)));
                        break;
                    }
                }
            }

            writer_done.cancel();
            let _ = control_task.await;
        }).await?;

        receiver
            .await
            .map_err(|_| tree_unavailable("supervision owner stopped without a receipt"))?
    }

    #[cfg(not(unix))]
    async fn supervise_inner<H: Send + 'static>(
        &self,
        _config: CgroupConfig,
        _helper: PathBuf,
        _invocation: Invocation,
        _cancel: CancellationToken,
        _hold: H,
        _sandbox: Option<SandboxSpec>,
    ) -> Result<ExecOutput> {
        Err(SandboxError::Unavailable(
            "isolation_unavailable: process-tree supervision requires Linux".into(),
        ))
    }
}

fn respond_once(
    sender: &mut Option<oneshot::Sender<Result<ExecOutput>>>,
    value: Result<ExecOutput>,
) {
    if let Some(tx) = sender.take() {
        let _ = tx.send(value);
    }
}

fn has_pending_journal_entries(journal_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(journal_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        if entry.file_name() != "catalog.lock" {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod owner_queue_tests {
    use super::*;

    #[tokio::test]
    async fn physical_capacity_waits_and_recycles_without_extra_owner() {
        let workers = Workers::default();
        let cancel = CancellationToken::new();
        let release = CancellationToken::new();
        for _ in 0..MAX_TREE_OWNERS {
            let release = release.clone();
            workers
                .spawn(&cancel, async move { release.cancelled().await })
                .await
                .unwrap();
        }
        assert_eq!(workers.0.tasks.len(), MAX_TREE_OWNERS as usize);
        let (sent, received) = oneshot::channel();
        let queued = workers.spawn(&cancel, async move {
            sent.send(()).unwrap();
        });
        tokio::pin!(queued);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut queued)
                .await
                .is_err()
        );
        assert_eq!(workers.0.tasks.len(), MAX_TREE_OWNERS as usize);
        release.cancel();
        tokio::time::timeout(Duration::from_secs(2), &mut queued)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), received)
            .await
            .unwrap()
            .unwrap();
        workers.drain().await.unwrap();
    }

    #[tokio::test]
    async fn cancel_and_shutdown_prevent_queued_dispatch() {
        for shutdown in [false, true] {
            let workers = Workers::default();
            let cancel = CancellationToken::new();
            let held = workers
                .0
                .slots
                .clone()
                .acquire_many_owned(MAX_TREE_OWNERS)
                .await
                .unwrap();
            let observed = Arc::new(AtomicBool::new(false));
            let witness = observed.clone();
            let queued = workers.spawn(&cancel, async move {
                witness.store(true, Ordering::Release);
            });
            tokio::pin!(queued);
            assert!(
                tokio::time::timeout(Duration::from_millis(20), &mut queued)
                    .await
                    .is_err()
            );
            if shutdown {
                workers.stop().unwrap();
            } else {
                cancel.cancel();
            }
            assert!(
                tokio::time::timeout(Duration::from_secs(2), &mut queued)
                    .await
                    .unwrap()
                    .is_err()
            );
            drop(held);
            workers.drain().await.unwrap();
            assert!(!observed.load(Ordering::Acquire));
        }
    }

    #[tokio::test]
    async fn maintenance_rejects_queued_admission_before_holding_all_permits() {
        let workers = Workers::default();
        let cancel = CancellationToken::new();
        let held = workers
            .0
            .slots
            .clone()
            .acquire_many_owned(MAX_TREE_OWNERS)
            .await
            .unwrap();
        let observed = Arc::new(AtomicBool::new(false));
        let witness = observed.clone();
        let queued = workers.spawn(&cancel, async move {
            witness.store(true, Ordering::Release);
        });
        tokio::pin!(queued);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut queued)
                .await
                .is_err()
        );
        let maintenance = workers.quiesce();
        tokio::pin!(maintenance);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut maintenance)
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(2), &mut queued)
                .await
                .unwrap()
                .is_err()
        );
        drop(held);
        let guard = tokio::time::timeout(Duration::from_secs(2), &mut maintenance)
            .await
            .unwrap()
            .unwrap();
        assert!(workers.spawn(&cancel, async {}).await.is_err());
        drop(guard);
        workers.spawn(&cancel, async {}).await.unwrap();
        workers.drain().await.unwrap();
        assert!(!observed.load(Ordering::Acquire));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn streaming_hash_matches_whole_buffer_hash_across_multiple_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chunked-helper");
        let payload: Vec<u8> = (0..(HASH_CHUNK_BYTES * 3 + 1234))
            .map(|i| (i % 251) as u8)
            .collect();
        std::fs::write(&path, &payload).unwrap();
        let (_, digest, _) = open_and_hash(&path).unwrap();
        assert_eq!(digest, fs_util::hash(&payload));
    }

    #[test]
    fn pinned_helper_survives_atomic_replacement_and_symlink_swap_but_rejects_inode_tamper() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("helper");
        std::fs::write(&path, b"original-helper").unwrap();
        let helper = HelperBinding::default();
        helper.install(&path).unwrap();
        let resolved = helper.path().unwrap();
        assert_eq!(helper.path().unwrap(), resolved);
        let reads = || helper.0.get().unwrap().reads.load(Ordering::SeqCst);
        assert_eq!(reads(), 1);

        std::fs::write(&path, b"replaced-helper").unwrap();
        assert!(helper.path().is_err());
        assert_eq!(reads(), 2);

        std::fs::write(&path, b"original-helper").unwrap();
        assert!(helper.path().is_ok());
        assert_eq!(reads(), 3);

        let upgrade = dir.path().join("helper-v2");
        std::fs::write(&upgrade, b"upgraded-v2-binary").unwrap();
        std::fs::rename(&upgrade, &path).unwrap();
        if matches!(helper.0.get().unwrap().binding, BindingKind::Pinned(_)) {
            let pinned_path = helper.path().unwrap();
            assert_eq!(std::fs::read(&pinned_path).unwrap(), b"original-helper");
            let after_upgrade_reads = reads();
            assert_eq!(helper.path().unwrap(), pinned_path);
            assert_eq!(reads(), after_upgrade_reads);

            std::fs::remove_file(&path).unwrap();
            std::os::unix::fs::symlink(dir.path().join("outside"), &path).unwrap();
            let still_pinned = helper.path().unwrap();
            assert_eq!(std::fs::read(&still_pinned).unwrap(), b"original-helper");
        } else {
            assert!(helper.path().is_err());
        }
    }

    #[test]
    fn path_fallback_rechecks_overwrites_replacements_and_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("helper");
        std::fs::write(&path, b"original-helper").unwrap();
        let canonical = std::fs::canonicalize(&path).unwrap();
        let (_, digest, stamp) = open_and_hash(&canonical).unwrap();
        let helper = HelperBinding::default();
        helper
            .0
            .set(InstalledHelper {
                digest,
                binding: BindingKind::Path {
                    path: canonical.clone(),
                    verified: Mutex::new(Some(stamp)),
                },
                reads: std::sync::atomic::AtomicUsize::new(1),
            })
            .ok()
            .unwrap();
        let reads = || helper.0.get().unwrap().reads.load(Ordering::SeqCst);
        assert_eq!(helper.path().unwrap(), canonical);
        assert_eq!(reads(), 1);
        std::fs::write(&path, b"replaced-helper").unwrap();
        assert!(helper.path().is_err());
        assert_eq!(reads(), 2);
        std::fs::write(&path, b"original-helper").unwrap();
        assert!(helper.path().is_ok());
        assert_eq!(reads(), 3);
        let replacement = dir.path().join("new");
        std::fs::write(&replacement, b"original-helper").unwrap();
        std::fs::rename(replacement, &path).unwrap();
        assert!(helper.path().is_ok());
        assert_eq!(reads(), 4);
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(dir.path().join("outside"), &path).unwrap();
        assert!(helper.path().is_err());
    }

    #[test]
    fn workers_stop_reports_poisoned_gate_and_still_cancels() {
        let workers = Workers::default();
        let state = workers.0.clone();
        let _ = std::thread::spawn(move || {
            let _guard = state.gate.lock().unwrap();
            panic!("intentional gate poison");
        })
        .join();
        let err = workers.stop().unwrap_err();
        assert!(matches!(err, SandboxError::Unavailable(_)));
        assert!(workers.stopped());
        assert!(workers.0.tasks.is_closed());
    }
}
