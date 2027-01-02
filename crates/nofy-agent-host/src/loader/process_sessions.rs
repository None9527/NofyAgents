//! Host-side durable session receipt ledger backed exclusively by
//! `nofy_sandbox::DaemonClient` (`nofy-proc-daemon`).
//!
//! Responsibilities:
//! - Host owns the ONLY persistent session & input receipt files on disk
//!   (`<state_dir>/loader/process-sessions/<session_id>.json`).
//! - `nofy-proc-daemon` owns the OS processes, PTYs, bounded ring buffers, and
//!   monotonic `input_seq` dedup in pure memory.
//! - On Host restart, `open_with_daemon()` reconciles persisted non-terminal
//!   records against the running `nofy-proc-daemon`: sessions with
//!   `survive_host_restart: true` that are still live in the daemon remain
//!   `"running"` and resumable without ever being marked `"abandoned"`.

use super::*;
use crate::loader::process_tree::map_sandbox_err;
pub use nofy_sandbox::{
    FilesystemMode, InputDeliveryState, NamespaceLimits as Limits, RingBuffer as Bytes,
    SessionInputReceipt, SessionSnapshot, SessionSummary, network,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

const DEFAULT_MAX_TERMINAL_RECORDS: usize = 128;
const DEFAULT_TERMINAL_TTL: Duration = Duration::from_secs(3600);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_OWNERS: u32 = 8;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

pub(in crate::loader) struct Launch {
    pub program: PathBuf,
    pub arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub cwd: PathBuf,
    pub sandbox: Option<nofy_sandbox::SandboxSpec>,
    pub timeout: Duration,
    pub output_limit: usize,
    pub terminal: bool,
    pub rows: u16,
    pub columns: u16,
    pub survive_host_restart: bool,
    /// Optional scratch directory kept on disk for `survive_host_restart: true`
    /// sessions and cleaned up once the session reaches a terminal state.
    pub kept_scratch: Option<PathBuf>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub digest: String,
    pub state: String,
    pub bytes: usize,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    pub session_id: String,
    pub owner: String,
    pub resource: String,
    pub start_id: String,
    pub revision: u64,
    pub state: String,
    pub terminal: bool,
    #[serde(default)]
    pub survive_host_restart: bool,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub stdout: Bytes,
    pub stderr: Bytes,
    pub inputs: BTreeMap<String, Receipt>,
    #[serde(default)]
    pub command_seqs: BTreeMap<String, u64>,
    #[serde(default)]
    pub next_input_seq: u64,
    #[serde(default = "default_output_limit")]
    pub output_limit: usize,
    pub launch_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_scratch: Option<PathBuf>,
}

fn default_output_limit() -> usize {
    1048576
}

impl Record {
    fn is_terminal(&self) -> bool {
        matches!(
            self.state.as_str(),
            "exited" | "closed" | "timed_out" | "failed" | "abandoned"
        )
    }

    fn unresolved_input_sequences(&self) -> Vec<u64> {
        self.inputs
            .iter()
            .filter(|(_, receipt)| receipt.state != "committed")
            .filter_map(|(command_id, _)| self.command_seqs.get(command_id).copied())
            .collect()
    }

    /// Exact sequence and digest evidence is required. An accepted watermark
    /// never proves delivery, including after reconnect to a legacy daemon.
    fn reconcile_input_receipts(
        &mut self,
        receipts: &BTreeMap<u64, SessionInputReceipt>,
        missing_is_uncertain: bool,
    ) -> bool {
        let terminal = self.is_terminal();
        let mut changed = false;
        for (command_id, receipt) in &mut self.inputs {
            if receipt.state == "committed" {
                continue;
            }
            let exact = self
                .command_seqs
                .get(command_id)
                .and_then(|seq| receipts.get(seq))
                .filter(|observed| observed.digest == receipt.digest);
            let next = match exact.map(|observed| observed.state) {
                Some(InputDeliveryState::Committed) => "committed",
                Some(InputDeliveryState::Prepared) if !terminal && receipt.state == "prepared" => {
                    "prepared"
                }
                Some(_) => "uncertain",
                None if missing_is_uncertain || terminal => "uncertain",
                None => continue,
            };
            if receipt.state != next {
                receipt.state = next.into();
                changed = true;
            }
        }
        if changed {
            self.revision = self.revision.saturating_add(1);
        }
        changed
    }

    pub fn view(&self, stdout: u64, stderr: u64, limit: usize) -> Value {
        let out = self.stdout.slice(stdout, limit);
        let err = self.stderr.slice(stderr, limit);
        json!({
            "session_id": self.session_id,
            "owner": self.owner,
            "resource": self.resource,
            "start_id": self.start_id,
            "revision": self.revision,
            "state": self.state,
            "terminal": self.terminal,
            "survive_host_restart": self.survive_host_restart,
            "exit_code": self.exit_code,
            "error": self.error,
            "eof": self.is_terminal(),
            "inputs": self.inputs,
            "stdout": out.to_json(),
            "stderr": err.to_json(),
        })
    }

    fn merge_stream(buf: &mut Bytes, view: &nofy_sandbox::StreamView, limit: usize) {
        let cur_end = buf.end_cursor();
        if view.cursor > cur_end {
            buf.offset = view.cursor;
            buf.data = view.data.clone();
            if buf.data.len() > limit {
                let dropped = buf.data.len() - limit;
                buf.data.drain(..dropped);
                buf.offset = buf.offset.saturating_add(dropped as u64);
            }
        } else if view.cursor == cur_end {
            if !view.data.is_empty() {
                buf.append(&view.data, limit);
            }
        } else {
            let skip = (cur_end - view.cursor) as usize;
            if let Some(tail) = view.data.get(skip..)
                && !tail.is_empty()
            {
                buf.append(tail, limit);
            }
        }
    }

    fn apply_snapshot(&mut self, snap: &SessionSnapshot) -> bool {
        // Concurrent long polls can receive an older nonterminal snapshot
        // after a terminal receipt. A terminal process cannot resume.
        if self.is_terminal() && !snap.eof {
            return false;
        }
        let before_rev = self.revision;
        let before_state = self.state.clone();
        let before_out = self.stdout.end_cursor();
        let before_err = self.stderr.end_cursor();

        Self::merge_stream(&mut self.stdout, &snap.stdout, self.output_limit);
        Self::merge_stream(&mut self.stderr, &snap.stderr, self.output_limit);
        self.state = snap.state.clone();
        self.exit_code = snap.exit_code;
        self.error = snap.error.clone();
        self.next_input_seq = self.next_input_seq.max(snap.last_input_seq);
        if self.is_terminal() && self.finished_at_ms.is_none() {
            self.finished_at_ms = Some(now_ms());
            for receipt in self.inputs.values_mut().filter(|r| r.state == "prepared") {
                receipt.state = "uncertain".into();
            }
            if let Some(scratch) = self.kept_scratch.take() {
                let _ = std::fs::remove_dir_all(scratch);
            }
        }
        let changed = self.state != before_state
            || self.stdout.end_cursor() != before_out
            || self.stderr.end_cursor() != before_err
            || snap.revision > before_rev;
        if changed {
            self.revision = self.revision.max(snap.revision) + 1;
        }
        changed
    }
}

struct Live {
    record: Mutex<Record>,
    hold: Mutex<Option<Box<dyn std::any::Any + Send>>>,
    slot_permit: Mutex<Option<tokio::sync::OwnedSemaphorePermit>>,
    persist_lock: tokio::sync::Mutex<()>,
    input_order: tokio::sync::Mutex<()>,
    persisted_revision: AtomicU64,
    persist_scheduled: AtomicBool,
    removed: AtomicBool,
}

impl Live {
    fn release_active_resources(&self) {
        if let Ok(mut guard) = self.hold.lock() {
            guard.take();
        }
        if let Ok(mut guard) = self.slot_permit.lock() {
            guard.take();
        }
    }
}

struct State {
    root: PathBuf,
    daemon: Option<nofy_sandbox::DaemonClient>,
    entries: Mutex<BTreeMap<String, Arc<Live>>>,
    gate: Mutex<()>,
    stop: CancellationToken,
    quiescing: AtomicBool,
    tasks: TaskTracker,
    slots: Arc<tokio::sync::Semaphore>,
    max_terminal_records: usize,
    terminal_ttl: Duration,
}

/// Exclusive maintenance hold over the process-session manager.
pub struct QuiesceGuard {
    _permits: tokio::sync::OwnedSemaphorePermit,
    state: Arc<State>,
}

impl Drop for QuiesceGuard {
    fn drop(&mut self) {
        self.state.quiescing.store(false, Ordering::Release);
    }
}

struct QuiesceFlagReset(Arc<State>);
impl Drop for QuiesceFlagReset {
    fn drop(&mut self) {
        self.0.quiescing.store(false, Ordering::Release);
    }
}

#[derive(Clone)]
pub struct Manager(Arc<State>);

fn unavailable(e: impl std::fmt::Display) -> HostError {
    HostError::Unavailable(format!("process session: {e}"))
}

fn conflict() -> HostError {
    HostError::Control(nofy_agent_runtime::control::ControlError::CommandConflict)
}

fn is_expired(finished_at_ms: Option<u64>, now: u64, ttl: Duration) -> bool {
    let ttl_ms = ttl.as_millis().min(u128::from(u64::MAX)) as u64;
    if ttl_ms == 0 {
        return true;
    }
    finished_at_ms.is_some_and(|finished| now.saturating_sub(finished) >= ttl_ms)
}

fn remove_record_file(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => eprintln!(
            "process session cleanup failed for {}: {error}",
            path.display()
        ),
    }
}

impl Manager {
    pub fn open(root: &Path) -> Result<Self> {
        Self::open_inner(
            root,
            None,
            DEFAULT_MAX_TERMINAL_RECORDS,
            DEFAULT_TERMINAL_TTL,
        )
    }

    pub(super) fn open_with_daemon(
        root: &Path,
        daemon: nofy_sandbox::DaemonClient,
    ) -> Result<Self> {
        Self::open_inner(
            root,
            Some(daemon),
            DEFAULT_MAX_TERMINAL_RECORDS,
            DEFAULT_TERMINAL_TTL,
        )
    }

    pub fn open_with_retention(
        root: &Path,
        max_terminal_records: usize,
        terminal_ttl: Duration,
    ) -> Result<Self> {
        Self::open_inner(root, None, max_terminal_records, terminal_ttl)
    }

    fn open_inner(
        root: &Path,
        daemon: Option<nofy_sandbox::DaemonClient>,
        max_terminal_records: usize,
        terminal_ttl: Duration,
    ) -> Result<Self> {
        let root = storage::directory(root)?;
        let now = now_ms();

        // Query an already-running daemon (without spawning one) so any
        // `survive_host_restart: true` PTYs stay alive across Host restarts,
        // and immediately reap any residual `survive_host_restart: false`
        // sessions left behind by an ungraceful Host crash.
        let (daemon_was_running, live_in_daemon): (bool, BTreeMap<String, SessionSummary>) =
            match &daemon {
                Some(client) => {
                    let sessions = client
                        .session_list_if_running_sync()
                        .map_err(map_sandbox_err)?;
                    let running = sessions.is_some();
                    let sessions = sessions.unwrap_or_default();
                    if sessions.iter().any(|s| !s.survive_host_restart) {
                        client
                            .cleanup_ephemeral_if_running_sync()
                            .map_err(map_sandbox_err)?;
                    }
                    (
                        running,
                        sessions
                            .into_iter()
                            .filter(|s| s.survive_host_restart)
                            .map(|s| (s.session_id.clone(), s))
                            .collect(),
                    )
                }
                None => (false, BTreeMap::new()),
            };

        let slots = Arc::new(tokio::sync::Semaphore::new(MAX_OWNERS as usize));
        let mut entries = BTreeMap::new();
        let mut terminal_ids: Vec<(u64, String)> = Vec::new();

        for entry in std::fs::read_dir(&root).map_err(unavailable)? {
            let path = entry.map_err(unavailable)?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let mut record: Record =
                serde_json::from_slice(&storage::read(&path, 96 * 1024 * 1024)?)
                    .map_err(unavailable)?;
            if path.file_stem().and_then(|s| s.to_str()) != Some(&record.session_id) {
                return Err(unavailable("record identity changed"));
            }

            let mut slot_permit = None;
            // An earlier Host version could have called a lost start ACK
            // "failed" although the matching daemon session was still live.
            if !record.is_terminal()
                || live_in_daemon
                    .get(&record.session_id)
                    .is_some_and(|entry| !entry.eof)
            {
                if record.survive_host_restart
                    && let Some(summary) = live_in_daemon.get(&record.session_id)
                {
                    // Surviving session is STILL owned by `nofy-proc-daemon`!
                    // Reconcile state and keep it resumable instead of abandoning.
                    record.state = summary.state.clone();
                    record.exit_code = summary.exit_code;
                    record.error = summary.error.clone();
                    record.next_input_seq = record.next_input_seq.max(summary.last_input_seq);
                    let unresolved = record.unresolved_input_sequences();
                    let exact_receipts = if unresolved.is_empty() {
                        BTreeMap::new()
                    } else {
                        daemon
                            .as_ref()
                            .and_then(|client| {
                                client
                                    .session_input_receipts_if_running_sync(
                                        &record.session_id,
                                        unresolved,
                                    )
                                    .ok()
                            })
                            .unwrap_or_default()
                    };
                    record.reconcile_input_receipts(&exact_receipts, true);
                    record.revision = record.revision.max(summary.revision) + 1;
                    if record.is_terminal() {
                        record.finished_at_ms = Some(now);
                        if let Some(scratch) = record.kept_scratch.take() {
                            let _ = std::fs::remove_dir_all(scratch);
                        }
                    } else {
                        record.finished_at_ms = None;
                        slot_permit = Some(slots.clone().try_acquire_owned().map_err(unavailable)?);
                    }
                    storage::atomic(
                        &path,
                        &serde_json::to_vec(&record).map_err(unavailable)?,
                        0o600,
                        true,
                    )?;
                } else if daemon_was_running
                    && matches!(record.state.as_str(), "starting" | "start_unconfirmed")
                {
                    // An absent inventory entry can race a start request already
                    // accepted by the same daemon; keep its identity and lease.
                    record.state = "start_unconfirmed".into();
                    record.error = Some("Session start acknowledgement is unconfirmed; poll the original session ID, do not start a second process".into());
                    record.revision = record.revision.saturating_add(1);
                    record.reconcile_input_receipts(&BTreeMap::new(), true);
                    slot_permit = Some(slots.clone().try_acquire_owned().map_err(unavailable)?);
                    storage::atomic(
                        &path,
                        &serde_json::to_vec(&record).map_err(unavailable)?,
                        0o600,
                        true,
                    )?;
                } else {
                    record.state = "abandoned".into();
                    record.revision += 1;
                    record.finished_at_ms = Some(now);
                    record.error = Some(
                        "Host restarted; OS process is not resumable; pending input delivery is uncertain"
                            .into(),
                    );
                    for receipt in record.inputs.values_mut().filter(|r| r.state == "prepared") {
                        receipt.state = "uncertain".into();
                    }
                    if let Some(scratch) = record.kept_scratch.take() {
                        let _ = std::fs::remove_dir_all(scratch);
                    }
                    storage::atomic(
                        &path,
                        &serde_json::to_vec(&record).map_err(unavailable)?,
                        0o600,
                        true,
                    )?;
                }
            } else {
                if is_expired(record.finished_at_ms, now, terminal_ttl) {
                    if let Some(scratch) = record.kept_scratch.take() {
                        let _ = std::fs::remove_dir_all(scratch);
                    }
                    remove_record_file(&path);
                    continue;
                }
                if record.finished_at_ms.is_none() {
                    record.finished_at_ms = Some(now);
                }
            }

            let is_term = record.is_terminal();
            let finished = record.finished_at_ms.unwrap_or(now);
            let persisted_revision = record.revision;
            let session_id = record.session_id.clone();
            entries.insert(
                session_id.clone(),
                Arc::new(Live {
                    record: Mutex::new(record),
                    hold: Mutex::new(None),
                    slot_permit: Mutex::new(slot_permit),
                    persist_lock: tokio::sync::Mutex::new(()),
                    input_order: tokio::sync::Mutex::new(()),
                    persisted_revision: AtomicU64::new(persisted_revision),
                    persist_scheduled: AtomicBool::new(false),
                    removed: AtomicBool::new(false),
                }),
            );
            if is_term {
                terminal_ids.push((finished, session_id));
            }
        }

        if terminal_ids.len() > max_terminal_records {
            terminal_ids.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let excess = terminal_ids.len() - max_terminal_records;
            for (_, session_id) in terminal_ids.into_iter().take(excess) {
                entries.remove(&session_id);
                remove_record_file(&root.join(format!("{session_id}.json")));
            }
        }

        Ok(Self(Arc::new(State {
            root,
            daemon,
            entries: Mutex::new(entries),
            gate: Mutex::new(()),
            stop: CancellationToken::new(),
            quiescing: AtomicBool::new(false),
            tasks: TaskTracker::new(),
            slots,
            max_terminal_records,
            terminal_ttl,
        })))
    }

    fn daemon(&self) -> Result<&nofy_sandbox::DaemonClient> {
        self.0
            .daemon
            .as_ref()
            .ok_or_else(|| unavailable("nofy-proc-daemon client is not attached"))
    }

    #[cfg(test)]
    fn record_count(&self) -> usize {
        self.0.entries.lock().map(|e| e.len()).unwrap_or(0)
    }

    async fn persist_async(&self, live: &Arc<Live>) -> Result<()> {
        let _guard = live.persist_lock.lock().await;
        if live.removed.load(Ordering::Acquire) {
            return Ok(());
        }
        let (path, bytes, revision) = {
            let record = live.record.lock().map_err(unavailable)?;
            let path = self.0.root.join(format!("{}.json", record.session_id));
            let bytes = serde_json::to_vec(&*record).map_err(unavailable)?;
            (path, bytes, record.revision)
        };
        tokio::task::spawn_blocking(move || storage::atomic(&path, &bytes, 0o600, true))
            .await
            .map_err(unavailable)??;
        live.persisted_revision
            .fetch_max(revision, Ordering::Release);
        Ok(())
    }

    fn schedule_persist(&self, live: &Arc<Live>) {
        if live.removed.load(Ordering::Acquire) {
            return;
        }
        if live
            .persist_scheduled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            live.persist_scheduled.store(false, Ordering::Release);
            return;
        }
        let manager = self.clone();
        let live = live.clone();
        let Ok(_gate) = self.0.gate.lock() else {
            live.persist_scheduled.store(false, Ordering::Release);
            return;
        };
        if self.0.stop.is_cancelled() {
            live.persist_scheduled.store(false, Ordering::Release);
            return;
        }
        self.0.tasks.spawn(async move {
            let _ = manager.persist_async(&live).await;
            live.persist_scheduled.store(false, Ordering::Release);
        });
    }

    async fn remove_terminal_record(&self, session_id: &str, live: &Arc<Live>) {
        let _guard = live.persist_lock.lock().await;
        live.removed.store(true, Ordering::Release);
        live.release_active_resources();
        if let Ok(mut entries) = self.0.entries.lock()
            && entries
                .get(session_id)
                .is_some_and(|current| Arc::ptr_eq(current, live))
        {
            entries.remove(session_id);
        }
        let path = self.0.root.join(format!("{session_id}.json"));
        let _ = tokio::task::spawn_blocking(move || remove_record_file(&path)).await;
    }

    async fn prune_terminal_async(&self) {
        let now = now_ms();
        let mut to_remove: Vec<(String, Arc<Live>)> = Vec::new();
        let mut retained_terminal: Vec<(u64, String, Arc<Live>)> = Vec::new();
        {
            let Ok(entries) = self.0.entries.lock() else {
                return;
            };
            for (id, live) in entries.iter() {
                if live.removed.load(Ordering::Acquire) {
                    continue;
                }
                let Ok(record) = live.record.lock() else {
                    continue;
                };
                if !record.is_terminal() {
                    continue;
                }
                let finished = record.finished_at_ms.unwrap_or(0);
                if is_expired(record.finished_at_ms, now, self.0.terminal_ttl) {
                    to_remove.push((id.clone(), live.clone()));
                } else {
                    retained_terminal.push((finished, id.clone(), live.clone()));
                }
            }
        }
        if retained_terminal.len() > self.0.max_terminal_records {
            retained_terminal.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let excess = retained_terminal.len() - self.0.max_terminal_records;
            for (_, id, live) in retained_terminal.into_iter().take(excess) {
                to_remove.push((id, live));
            }
        }
        for (id, live) in to_remove {
            self.remove_terminal_record(&id, &live).await;
        }
    }

    fn entry(&self, id: &str, owner: &str, resource: &str) -> Result<Arc<Live>> {
        let live = self
            .0
            .entries
            .lock()
            .map_err(unavailable)?
            .get(id)
            .cloned()
            .ok_or(HostError::NotFound)?;
        {
            let r = live.record.lock().map_err(unavailable)?;
            if r.owner != owner || r.resource != resource {
                return Err(HostError::Forbidden);
            }
        }
        Ok(live)
    }

    pub(in crate::loader) async fn start<H: Send + 'static>(
        &self,
        owner: &str,
        resource: &str,
        start_id: &str,
        launch: Launch,
        limits: Limits,
        hold: H,
    ) -> Result<Value> {
        limits.validate().map_err(map_sandbox_err)?;
        if owner.is_empty()
            || owner.len() > 512
            || resource.is_empty()
            || resource.len() > 1024
            || start_id.is_empty()
            || start_id.len() > 128
            || start_id.chars().any(char::is_control)
            || !(Duration::from_millis(1)..=Duration::from_secs(86400)).contains(&launch.timeout)
            || !(1..=8 * 1024 * 1024).contains(&launch.output_limit)
            || launch.rows == 0
            || launch.columns == 0
            || launch.rows > 1000
            || launch.columns > 1000
        {
            return Err(HostError::Invalid("invalid process session start".into()));
        }

        // Fail-closed platform admission via `nofy_isolation::admit`.
        let sandbox_policy = nofy_sandbox::ProcessSandboxConfig {
            backend: nofy_sandbox::SandboxBackend::Namespace,
            processes: nofy_sandbox::SandboxProcesses::Tree,
            cgroup_root: None,
            limits: None,
            cpu_seconds: limits.cpu_seconds,
            address_space_bytes: limits.address_space_bytes,
            network_proxy: limits.network_proxy.clone(),
            filesystem_mode: limits.filesystem_mode,
            writable_directories: limits.writable_directories.clone(),
        };
        nofy_sandbox::admit_sandbox(&sandbox_policy).map_err(|err| {
            HostError::Unavailable(format!("required process isolation is unavailable: {err}"))
        })?;

        let digest = storage::hash(
            &serde_json::to_vec(&(
                resource,
                &launch.program,
                &launch.arguments,
                &launch.environment,
                &launch.cwd,
                &limits,
                launch.timeout.as_millis(),
                launch.output_limit,
                launch.terminal,
                launch.rows,
                launch.columns,
                launch.survive_host_restart,
            ))
            .map_err(unavailable)?,
        );
        let session_id =
            storage::hash(&serde_json::to_vec(&(owner, resource, start_id)).map_err(unavailable)?);

        self.prune_terminal_async().await;

        let existing_hit = {
            let _gate = self.0.gate.lock().map_err(unavailable)?;
            if self.0.stop.is_cancelled() {
                return Err(unavailable("manager is stopping"));
            }
            if self.0.quiescing.load(Ordering::Acquire) {
                return Err(unavailable("manager is quiescing for maintenance"));
            }
            let existing = self
                .0
                .entries
                .lock()
                .map_err(unavailable)?
                .get(&session_id)
                .cloned();
            if let Some(existing) = existing {
                let record = existing.record.lock().map_err(unavailable)?;
                if record.launch_digest != digest {
                    return Err(conflict());
                }
                None
            } else {
                let permit = self
                    .0
                    .slots
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| unavailable("eight execution owners are active"))?;
                let live = Arc::new(Live {
                    record: Mutex::new(Record {
                        session_id: session_id.clone(),
                        owner: owner.into(),
                        resource: resource.into(),
                        start_id: start_id.into(),
                        revision: 0,
                        state: "starting".into(),
                        terminal: launch.terminal,
                        survive_host_restart: launch.survive_host_restart,
                        exit_code: None,
                        error: None,
                        stdout: Bytes::default(),
                        stderr: Bytes::default(),
                        inputs: BTreeMap::new(),
                        command_seqs: BTreeMap::new(),
                        next_input_seq: 0,
                        output_limit: launch.output_limit,
                        launch_digest: digest,
                        finished_at_ms: None,
                        kept_scratch: launch.kept_scratch.clone(),
                    }),
                    hold: Mutex::new(Some(Box::new(hold))),
                    slot_permit: Mutex::new(Some(permit)),
                    persist_lock: tokio::sync::Mutex::new(()),
                    input_order: tokio::sync::Mutex::new(()),
                    persisted_revision: AtomicU64::new(0),
                    persist_scheduled: AtomicBool::new(false),
                    removed: AtomicBool::new(false),
                });
                self.0
                    .entries
                    .lock()
                    .map_err(unavailable)?
                    .insert(session_id.clone(), live.clone());
                Some(live)
            }
        };
        let Some(live) = existing_hit else {
            return self
                .poll(&session_id, owner, resource, 0, 0, 65536, 0)
                .await;
        };

        // Persist "starting" receipt before handing off to `nofy-proc-daemon`.
        if let Err(err) = self.persist_async(&live).await {
            self.mark_failed(&live, &err.to_string()).await;
            return Err(err);
        }

        let daemon = match self.daemon() {
            Ok(d) => d.clone(),
            Err(err) => {
                self.mark_failed(&live, &err.to_string()).await;
                return Err(err);
            }
        };

        let snapshot = match daemon
            .session_start_observed(
                session_id.clone(),
                launch.program,
                launch.arguments,
                launch.environment,
                launch.cwd,
                launch.sandbox,
                limits,
                launch.timeout,
                launch.output_limit,
                launch.terminal,
                launch.rows,
                launch.columns,
                launch.survive_host_restart,
            )
            .await
        {
            Ok(snap) => snap,
            Err(failure) if failure.acknowledgement_unknown => {
                {
                    let mut rec = live.record.lock().map_err(unavailable)?;
                    if matches!(rec.state.as_str(), "starting" | "start_unconfirmed") {
                        rec.state = "start_unconfirmed".into();
                        rec.error = Some(format!(
                            "Session start acknowledgement is unconfirmed; poll this session ID, do not start a second process ({})",
                            failure.error
                        ));
                        rec.revision = rec.revision.saturating_add(1);
                    }
                }
                self.persist_async(&live).await?;
                // Ask the authoritative daemon; NotFound immediately after
                // sending may race its acceptance. Keep unknown if no proof.
                let _ = self.sync_live(&live, 0).await;
                // A query may have observed a terminal state just before a
                // storage failure. Never report a new view until it is durable.
                self.persist_async(&live).await?;
                let rec = live.record.lock().map_err(unavailable)?;
                if rec.is_terminal() {
                    live.release_active_resources();
                }
                return Ok(rec.view(0, 0, 65536));
            }
            Err(failure) => {
                let err = map_sandbox_err(failure.error);
                self.mark_failed(&live, &err.to_string()).await;
                return Err(err);
            }
        };

        let view = {
            let mut rec = live.record.lock().map_err(unavailable)?;
            rec.apply_snapshot(&snapshot);
            if rec.is_terminal() {
                live.release_active_resources();
            }
            rec.view(0, 0, 65536)
        };
        self.persist_async(&live).await?;
        Ok(view)
    }

    async fn mark_failed(&self, live: &Arc<Live>, message: &str) {
        if let Ok(mut rec) = live.record.lock() {
            // Do not erase an authoritative running/terminal observation from
            // a concurrent poll, even when start later reports rejection.
            if !matches!(rec.state.as_str(), "starting" | "start_unconfirmed") {
                return;
            }
            rec.state = "failed".into();
            rec.finished_at_ms = Some(now_ms());
            rec.error = Some(message.to_string());
            rec.revision += 1;
            if let Some(scratch) = rec.kept_scratch.take() {
                let _ = std::fs::remove_dir_all(scratch);
            }
        }
        live.release_active_resources();
        let _ = self.persist_async(live).await;
    }

    async fn refresh_input_receipts(
        &self,
        live: &Arc<Live>,
        missing_is_uncertain: bool,
    ) -> Result<bool> {
        let (session_id, unresolved) = {
            let record = live.record.lock().map_err(unavailable)?;
            (
                record.session_id.clone(),
                record.unresolved_input_sequences(),
            )
        };
        if unresolved.is_empty() {
            return Ok(false);
        }
        let receipts = match self.daemon() {
            Ok(daemon) => daemon
                .session_input_receipts(&session_id, unresolved)
                .await
                .unwrap_or_default(),
            Err(_) => BTreeMap::new(),
        };
        let mut record = live.record.lock().map_err(unavailable)?;
        Ok(record.reconcile_input_receipts(&receipts, missing_is_uncertain))
    }

    async fn sync_live(&self, live: &Arc<Live>, wait_ms: u64) -> Result<()> {
        let (session_id, is_term, stdout_end, stderr_end, limit) = {
            let rec = live.record.lock().map_err(unavailable)?;
            (
                rec.session_id.clone(),
                rec.is_terminal(),
                rec.stdout.end_cursor(),
                rec.stderr.end_cursor(),
                rec.output_limit,
            )
        };
        if is_term {
            return Ok(());
        }
        let daemon = self.daemon()?;
        match daemon
            .session_attach(
                &session_id,
                stdout_end,
                stderr_end,
                limit.max(65536),
                wait_ms,
            )
            .await
        {
            Ok(snap) => {
                let (changed, now_terminal) = {
                    let mut rec = live.record.lock().map_err(unavailable)?;
                    let changed = rec.apply_snapshot(&snap);
                    (changed, rec.is_terminal())
                };
                if now_terminal {
                    self.refresh_input_receipts(live, true).await?;
                    // Preserve authoritative daemon terminal evidence until
                    // Host persistence succeeds.
                    self.persist_async(live).await?;
                    live.release_active_resources();
                    let _ = daemon.session_remove(&session_id).await;
                    self.prune_terminal_async().await;
                } else if changed {
                    self.schedule_persist(live);
                }
                Ok(())
            }
            Err(nofy_sandbox::SandboxError::NotFound(_)) => {
                {
                    let mut rec = live.record.lock().map_err(unavailable)?;
                    if matches!(rec.state.as_str(), "starting" | "start_unconfirmed") {
                        // The earlier start request may still be handled by
                        // the daemon. Absence now is not a terminal receipt.
                        return Ok(());
                    }
                    if !rec.is_terminal() {
                        rec.state = "abandoned".into();
                        rec.reconcile_input_receipts(&BTreeMap::new(), true);
                        rec.finished_at_ms = Some(now_ms());
                        rec.error = Some(
                            "process daemon no longer owns session; pending input delivery is uncertain"
                                .into(),
                        );
                        rec.revision += 1;
                        if let Some(scratch) = rec.kept_scratch.take() {
                            let _ = std::fs::remove_dir_all(scratch);
                        }
                    }
                }
                self.persist_async(live).await?;
                live.release_active_resources();
                Ok(())
            }
            Err(err) => Err(map_sandbox_err(err)),
        }
    }

    pub async fn poll(
        &self,
        id: &str,
        owner: &str,
        resource: &str,
        stdout: u64,
        stderr: u64,
        limit: usize,
        wait_ms: u64,
    ) -> Result<Value> {
        if !(1..=1024 * 1024).contains(&limit) {
            return Err(HostError::Invalid(
                "poll byte limit must be 1..1048576".into(),
            ));
        }
        let live = self.entry(id, owner, resource)?;
        self.sync_live(&live, wait_ms.min(30_000)).await?;
        let (view, dirty) = {
            let record = live.record.lock().map_err(unavailable)?;
            if stdout > record.stdout.end_cursor() || stderr > record.stderr.end_cursor() {
                return Err(HostError::Invalid(
                    "output cursor is ahead of stream".into(),
                ));
            }
            let dirty = record.revision > live.persisted_revision.load(Ordering::Acquire);
            (record.view(stdout, stderr, limit), dirty)
        };
        if dirty {
            self.schedule_persist(&live);
        }
        Ok(view)
    }

    pub async fn write(
        &self,
        id: &str,
        owner: &str,
        resource: &str,
        command_id: &str,
        bytes: Vec<u8>,
        eof: bool,
    ) -> Result<Value> {
        if command_id.is_empty()
            || command_id.len() > 128
            || command_id.chars().any(char::is_control)
            || bytes.len() > 1024 * 1024
        {
            return Err(HostError::Invalid("invalid process input command".into()));
        }
        let live = self.entry(id, owner, resource)?;
        self.sync_live(&live, 0).await?;

        let digest = storage::hash(&serde_json::to_vec(&(&bytes, eof)).map_err(unavailable)?);
        // A duplicate query may observe a pending write without blocking the
        // session writer. Only an exact distinct input takes the ordering gate.
        let existing = {
            let record = live.record.lock().map_err(unavailable)?;
            record.inputs.contains_key(command_id)
        };
        if existing {
            return self.inspect_input(&live, id, command_id, &digest).await;
        }
        let _order = live.input_order.lock().await;
        let existing = {
            let record = live.record.lock().map_err(unavailable)?;
            record.inputs.contains_key(command_id)
        };
        if existing {
            return self.inspect_input(&live, id, command_id, &digest).await;
        }
        let input_seq = {
            let mut record = live.record.lock().map_err(unavailable)?;
            if record.is_terminal() {
                return Err(unavailable("process has ended; input was not sent"));
            }
            if matches!(record.state.as_str(), "starting" | "start_unconfirmed") {
                return Err(unavailable(
                    "session start is not confirmed; poll original session before writing",
                ));
            }
            if record.inputs.len() >= 4096 {
                return Err(unavailable(
                    "input receipt capacity reached; start a new session",
                ));
            }
            record.next_input_seq = record
                .next_input_seq
                .checked_add(1)
                .ok_or_else(|| unavailable("input sequence exhausted"))?;
            let seq = record.next_input_seq;
            record.command_seqs.insert(command_id.into(), seq);
            record.inputs.insert(
                command_id.into(),
                Receipt {
                    digest: digest.clone(),
                    state: "prepared".into(),
                    bytes: bytes.len(),
                },
            );
            record.revision += 1;
            seq
        };

        // Durable before delivery; ambiguous outcomes never cause a second write.
        self.persist_async(&live).await?;
        let write_result = match self.daemon() {
            Ok(daemon) => daemon
                .session_write(id, input_seq, bytes, eof)
                .await
                .map_err(map_sandbox_err),
            Err(err) => Err(err),
        };
        if write_result.is_ok() {
            let mut record = live.record.lock().map_err(unavailable)?;
            if let Some(receipt) = record.inputs.get_mut(command_id) {
                receipt.state = "committed".into();
            }
            record.revision += 1;
        } else {
            // An ACK may be lost after the daemon's actual writer committed.
            self.refresh_input_receipts(&live, true).await?;
            let mut record = live.record.lock().map_err(unavailable)?;
            if let Some(receipt) = record.inputs.get_mut(command_id)
                && receipt.state != "committed"
            {
                receipt.state = "uncertain".into();
                record.revision += 1;
            }
        }
        self.persist_async(&live).await?;
        let record = live.record.lock().map_err(unavailable)?;
        let receipt = record
            .inputs
            .get(command_id)
            .ok_or_else(|| unavailable("missing input delivery receipt"))?;
        // This is a durable observation, not a synthetic success or a repeat.
        // Keep uncertain deliveries queryable by the original command ID.
        let mut view = json!({
            "session_id": id, "command_id": command_id, "receipt": receipt,
            "revision": record.revision,
        });
        if receipt.state != "committed" {
            view.as_object_mut()
                .ok_or_else(|| unavailable("invalid input delivery response projection"))?
                .insert("delivery_error".into(), json!({
                    "code":"input_delivery_unconfirmed",
                    "message":"Input delivery is unconfirmed; inspect the original command ID, do not resend",
                }));
        }
        Ok(view)
    }

    async fn inspect_input(
        &self,
        live: &Arc<Live>,
        id: &str,
        command_id: &str,
        digest: &str,
    ) -> Result<Value> {
        let needs_query = {
            let record = live.record.lock().map_err(unavailable)?;
            let receipt = record
                .inputs
                .get(command_id)
                .ok_or_else(|| unavailable("missing input receipt"))?;
            if receipt.digest != digest {
                return Err(conflict());
            }
            receipt.state != "committed"
        };
        if needs_query && self.refresh_input_receipts(live, false).await? {
            self.persist_async(live).await?;
        }
        let record = live.record.lock().map_err(unavailable)?;
        Ok(json!({
            "session_id":id, "command_id":command_id,
            "receipt":record.inputs.get(command_id), "revision":record.revision,
        }))
    }

    pub async fn resize(
        &self,
        id: &str,
        owner: &str,
        resource: &str,
        rows: u16,
        columns: u16,
    ) -> Result<Value> {
        if rows == 0 || columns == 0 || rows > 1000 || columns > 1000 {
            return Err(HostError::Invalid("invalid terminal size".into()));
        }
        let live = self.entry(id, owner, resource)?;
        self.daemon()?
            .session_resize(id, rows, columns)
            .await
            .map_err(map_sandbox_err)?;
        self.sync_live(&live, 0).await?;
        self.poll(id, owner, resource, 0, 0, 65536, 0).await
    }

    pub async fn close(&self, id: &str, owner: &str, resource: &str) -> Result<Value> {
        let live = self.entry(id, owner, resource)?;
        let already_terminal = {
            let rec = live.record.lock().map_err(unavailable)?;
            rec.is_terminal()
        };
        if !already_terminal {
            let daemon = self.daemon()?;
            match daemon.session_close(id).await {
                Ok(snap) => {
                    let mut rec = live.record.lock().map_err(unavailable)?;
                    rec.apply_snapshot(&snap);
                    if !rec.is_terminal() {
                        rec.state = "closed".into();
                        rec.finished_at_ms = Some(now_ms());
                        rec.revision += 1;
                    }
                    if let Some(scratch) = rec.kept_scratch.take() {
                        let _ = std::fs::remove_dir_all(scratch);
                    }
                }
                Err(nofy_sandbox::SandboxError::NotFound(_)) => {
                    let mut rec = live.record.lock().map_err(unavailable)?;
                    if matches!(rec.state.as_str(), "starting" | "start_unconfirmed") {
                        return Err(unavailable(
                            "session start acknowledgement remains unconfirmed; cannot certify its closure",
                        ));
                    }
                    rec.state = "abandoned".into();
                    rec.error = Some("The daemon no longer owns this session; prior input delivery is unconfirmed".into());
                    rec.reconcile_input_receipts(&BTreeMap::new(), true);
                    rec.finished_at_ms = Some(now_ms());
                    rec.revision += 1;
                    if let Some(scratch) = rec.kept_scratch.take() {
                        let _ = std::fs::remove_dir_all(scratch);
                    }
                }
                Err(err) => return Err(map_sandbox_err(err)),
            }
            self.refresh_input_receipts(&live, true).await?;
            self.persist_async(&live).await?;
            live.release_active_resources();
            let _ = daemon.session_remove(id).await;
            self.prune_terminal_async().await;
        }
        let record = live.record.lock().map_err(unavailable)?;
        Ok(record.view(0, 0, 65536))
    }

    pub async fn quiesce(&self) -> Result<QuiesceGuard> {
        // Refresh any active sessions so recently exited ones release their slots.
        let active: Vec<Arc<Live>> = {
            let entries = self.0.entries.lock().map_err(unavailable)?;
            entries.values().cloned().collect()
        };
        for live in active {
            let _ = self.sync_live(&live, 0).await;
        }
        {
            let _gate = self.0.gate.lock().map_err(unavailable)?;
            if self.0.stop.is_cancelled() {
                return Err(unavailable("manager is stopping"));
            }
            if self.0.quiescing.swap(true, Ordering::AcqRel) {
                return Err(unavailable("manager is already quiescing"));
            }
        }
        let reset = QuiesceFlagReset(self.0.clone());
        let permits = tokio::time::timeout(
            DRAIN_TIMEOUT,
            self.0.slots.clone().acquire_many_owned(MAX_OWNERS),
        )
        .await
        .map_err(|_| unavailable("process sessions have not quiesced within timeout"))?
        .map_err(|_| unavailable("manager is stopping"))?;
        if self.0.stop.is_cancelled() {
            return Err(unavailable("manager is stopping"));
        }
        std::mem::forget(reset);
        Ok(QuiesceGuard {
            _permits: permits,
            state: self.0.clone(),
        })
    }

    pub fn shutdown(&self) {
        let _gate = self.0.gate.lock().ok();
        self.0.stop.cancel();
        self.0.tasks.close();
    }

    pub async fn drain(&self) -> Result<()> {
        {
            let _gate = self.0.gate.lock().map_err(unavailable)?;
            self.0.stop.cancel();
            self.0.tasks.close();
        }
        // Close non-surviving sessions inside `nofy-proc-daemon` while leaving
        // `survive_host_restart: true` PTYs completely untouched!
        if let Some(daemon) = &self.0.daemon {
            daemon.cleanup_ephemeral().await.map_err(map_sandbox_err)?;
        }
        let entries: Vec<Arc<Live>> = {
            let guard = self.0.entries.lock().map_err(unavailable)?;
            guard.values().cloned().collect()
        };
        let mut unconfirmed_start = false;
        for live in entries {
            let is_ephemeral_active = {
                let mut rec = live.record.lock().map_err(unavailable)?;
                if !rec.is_terminal() && !rec.survive_host_restart {
                    if matches!(rec.state.as_str(), "starting" | "start_unconfirmed") {
                        // A pending launch could register after the cleanup
                        // query. Leave the durable identity and do not certify.
                        unconfirmed_start = true;
                        false
                    } else {
                        rec.state = "closed".into();
                        rec.reconcile_input_receipts(&BTreeMap::new(), true);
                        rec.finished_at_ms = Some(now_ms());
                        rec.revision += 1;
                        true
                    }
                } else {
                    false
                }
            };
            if is_ephemeral_active {
                self.persist_async(&live).await?;
                live.release_active_resources();
            }
        }
        tokio::time::timeout(DRAIN_TIMEOUT, self.0.tasks.wait())
            .await
            .map_err(|_| unavailable("process sessions have not drained within timeout"))?;
        if unconfirmed_start {
            return Err(unavailable(
                "process session start acknowledgement remains unconfirmed; records retained",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_record(
        id: &str,
        resource: &str,
        state: &str,
        finished_at_ms: Option<u64>,
    ) -> Record {
        Record {
            session_id: id.into(),
            owner: "test-owner".into(),
            resource: resource.into(),
            start_id: id.into(),
            revision: 1,
            state: state.into(),
            terminal: false,
            survive_host_restart: false,
            exit_code: Some(0),
            error: None,
            stdout: Bytes::default(),
            stderr: Bytes::default(),
            inputs: BTreeMap::new(),
            command_seqs: BTreeMap::new(),
            next_input_seq: 0,
            output_limit: default_output_limit(),
            launch_digest: "digest".into(),
            finished_at_ms,
            kept_scratch: None,
        }
    }

    fn json_count(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
            .count()
    }

    #[test]
    fn recovery_does_not_confuse_watermark_with_exact_delivery() {
        let mut record = synthetic_record("s", "r", "running", None);
        record.next_input_seq = 99;
        for seq in 1..=4 {
            let key = format!("cmd{seq}");
            record.command_seqs.insert(key.clone(), seq);
            record.inputs.insert(
                key,
                Receipt {
                    digest: format!("digest-{seq}"),
                    state: "prepared".into(),
                    bytes: 1,
                },
            );
        }
        let observed = BTreeMap::from([
            (
                1,
                SessionInputReceipt {
                    digest: "digest-1".into(),
                    state: InputDeliveryState::Committed,
                },
            ),
            (
                2,
                SessionInputReceipt {
                    digest: "wrong-digest".into(),
                    state: InputDeliveryState::Committed,
                },
            ),
            (
                3,
                SessionInputReceipt {
                    digest: "digest-3".into(),
                    state: InputDeliveryState::Prepared,
                },
            ),
        ]);
        assert!(record.reconcile_input_receipts(&observed, true));
        assert_eq!(record.inputs["cmd1"].state, "committed");
        assert_eq!(record.inputs["cmd2"].state, "uncertain");
        assert_eq!(record.inputs["cmd3"].state, "prepared");
        assert_eq!(record.inputs["cmd4"].state, "uncertain");
        record.state = "closed".into();
        assert!(record.reconcile_input_receipts(&observed, true));
        assert_eq!(record.inputs["cmd3"].state, "uncertain");
        assert_eq!(record.inputs["cmd1"].state, "committed");
    }

    // This exercises the actual Unix socket protocol against an in-process
    // daemon stub through `Manager::start()`, which enforces fail-closed
    // namespace tree admission before talking to the daemon. Platforms without
    // namespace isolation (such as macOS seatbelt) skip cleanly unless
    // `NOFY_REQUIRE_SANDBOX=1` is set.
    #[cfg(unix)]
    #[tokio::test]
    async fn lost_start_ack_keeps_identity_and_reconciles_without_a_second_start() {
        let profile = nofy_sandbox::ProcessSandboxConfig {
            backend: nofy_sandbox::SandboxBackend::Namespace,
            processes: nofy_sandbox::SandboxProcesses::Tree,
            ..Default::default()
        };
        if let Err(err) = nofy_sandbox::admit_sandbox(&profile) {
            assert_ne!(
                std::env::var("NOFY_REQUIRE_SANDBOX").as_deref(),
                Ok("1"),
                "{err}"
            );
            nofy_test_support::capability::skip(
                "process session namespace isolation",
                &err.to_string(),
            );
            return;
        }
        use nofy_sandbox::protocol::{
            DaemonErrorKind, DaemonRequest, DaemonResponse, read_frame, write_frame,
        };
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let daemon = nofy_sandbox::DaemonClient::open_for_state_dir(dir.path()).unwrap();
        daemon
            .install_helper(&nofy_sandbox::locate_daemon_binary().unwrap())
            .unwrap();
        let manager = Manager::open_inner(
            &dir.path().join("sessions"),
            Some(daemon.clone()),
            128,
            Duration::from_secs(60),
        )
        .unwrap();
        let socket = tokio::net::UnixListener::bind(daemon.socket_path()).unwrap();
        std::fs::set_permissions(daemon.socket_path(), std::fs::Permissions::from_mode(0o600))
            .unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = socket.accept().await.unwrap();
            let start: DaemonRequest = read_frame(&mut stream).await.unwrap();
            let DaemonRequest::SessionStart { session_id, .. } = start else {
                panic!("expected a session start")
            };
            // Simulate an accepted start RPC lost before ACK. A concurrent
            // query may observe NotFound before registration becomes visible.
            drop(stream);
            let (mut stream, _) = socket.accept().await.unwrap();
            let query: DaemonRequest = read_frame(&mut stream).await.unwrap();
            assert!(
                matches!(query, DaemonRequest::SessionAttach { session_id: id, .. } if id == session_id)
            );
            write_frame(
                &mut stream,
                &DaemonResponse::Error {
                    error_kind: DaemonErrorKind::NotFound,
                    message: "not registered yet".into(),
                },
            )
            .await
            .unwrap();
            drop(stream);
            let (mut stream, _) = socket.accept().await.unwrap();
            let query: DaemonRequest = read_frame(&mut stream).await.unwrap();
            assert!(
                matches!(query, DaemonRequest::SessionAttach { session_id: id, .. } if id == session_id)
            );
            write_frame(
                &mut stream,
                &DaemonResponse::Session(SessionSnapshot {
                    session_id,
                    revision: 2,
                    state: "running".into(),
                    terminal: false,
                    survive_host_restart: true,
                    exit_code: None,
                    error: None,
                    eof: false,
                    last_input_seq: 0,
                    stdout: Bytes::default().slice(0, 1),
                    stderr: Bytes::default().slice(0, 1),
                }),
            )
            .await
            .unwrap();
        });
        let launch = || Launch {
            // The fake daemon never launches this executable.
            program: std::env::current_exe().unwrap(),
            arguments: vec![],
            environment: BTreeMap::new(),
            cwd: dir.path().to_path_buf(),
            sandbox: None,
            timeout: Duration::from_secs(30),
            output_limit: 4096,
            terminal: false,
            rows: 24,
            columns: 80,
            survive_host_restart: true,
            kept_scratch: None,
        };
        let first = manager
            .start("owner", "resource", "same", launch(), Limits::default(), ())
            .await
            .unwrap();
        assert_eq!(first["state"], "start_unconfirmed");
        assert_eq!(first["eof"], false);
        assert_eq!(manager.0.slots.available_permits(), MAX_OWNERS as usize - 1);
        let second = manager
            .start("owner", "resource", "same", launch(), Limits::default(), ())
            .await
            .unwrap();
        assert_eq!(first["session_id"], second["session_id"]);
        assert_eq!(second["state"], "running");
        assert_eq!(second["eof"], false);
        assert_eq!(manager.0.slots.available_permits(), MAX_OWNERS as usize - 1);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn bounded_retention_evicts_expired_and_excess_terminal_records() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("sessions");
        let manager = Manager::open_with_retention(&root, 3, Duration::from_secs(60)).unwrap();
        let now = now_ms();

        let records = [
            synthetic_record("expired", "terminal-res", "closed", Some(now - 120_000)),
            synthetic_record("t1", "terminal-res", "closed", Some(now - 5_000)),
            synthetic_record("t2", "terminal-res", "closed", Some(now - 4_000)),
            synthetic_record("t3", "terminal-res", "closed", Some(now - 3_000)),
            synthetic_record("t4", "terminal-res", "closed", Some(now - 2_000)),
            synthetic_record("t5", "terminal-res", "closed", Some(now - 1_000)),
        ];
        for record in records {
            let id = record.session_id.clone();
            let live = Arc::new(Live {
                record: Mutex::new(record),
                hold: Mutex::new(None),
                slot_permit: Mutex::new(None),
                persist_lock: tokio::sync::Mutex::new(()),
                input_order: tokio::sync::Mutex::new(()),
                persisted_revision: AtomicU64::new(0),
                persist_scheduled: AtomicBool::new(false),
                removed: AtomicBool::new(false),
            });
            manager.persist_async(&live).await.unwrap();
            manager.0.entries.lock().unwrap().insert(id, live);
        }
        assert_eq!(manager.record_count(), 6);
        assert_eq!(json_count(&root), 6);

        manager.prune_terminal_async().await;
        assert_eq!(manager.record_count(), 3);
        assert_eq!(json_count(&root), 3);
        for kept in ["t3", "t4", "t5"] {
            assert!(
                manager
                    .poll(kept, "test-owner", "terminal-res", 0, 0, 64, 0)
                    .await
                    .is_ok()
            );
        }
        for evicted in ["expired", "t1", "t2"] {
            assert!(matches!(
                manager
                    .poll(evicted, "test-owner", "terminal-res", 0, 0, 64, 0)
                    .await,
                Err(HostError::NotFound)
            ));
        }

        let reopened = Manager::open_with_retention(&root, 2, Duration::from_secs(60)).unwrap();
        assert_eq!(reopened.record_count(), 2);
        assert_eq!(json_count(&root), 2);
        assert!(
            reopened
                .poll("t4", "test-owner", "terminal-res", 0, 0, 64, 0)
                .await
                .is_ok()
        );
        assert!(
            reopened
                .poll("t5", "test-owner", "terminal-res", 0, 0, 64, 0)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn quiesce_is_reusable_and_does_not_stop_manager() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Manager::open(&dir.path().join("sessions")).unwrap();

        let first = manager.quiesce().await.unwrap();
        assert!(!manager.0.stop.is_cancelled());
        assert!(manager.quiesce().await.is_err());
        drop(first);

        let second = manager.quiesce().await.unwrap();
        assert!(!manager.0.stop.is_cancelled());
        drop(second);
    }
}
