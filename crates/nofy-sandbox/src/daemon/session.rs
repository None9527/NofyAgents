//! In-memory interactive session state, monotonic input receipts, and session RPCs.

use super::{DaemonState, MAX_INPUT_RECEIPTS};
use crate::{
    fs_util,
    types::{
        InputDeliveryState, Result, RingBuffer, SandboxError, SessionInputReceipt, SessionSnapshot,
        SessionSummary, WriteAck,
    },
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub(super) struct SessionData {
    pub(super) session_id: String,
    pub(super) launch_digest: String,
    pub(super) terminal: bool,
    pub(super) survive_host_restart: bool,
    pub(super) revision: u64,
    pub(super) state: String,
    pub(super) exit_code: Option<i32>,
    pub(super) error: Option<String>,
    pub(super) stdout: RingBuffer,
    pub(super) stderr: RingBuffer,
    pub(super) last_input_seq: u64,
    pub(super) input_receipts: BTreeMap<u64, SessionInputReceipt>,
    pub(super) finished_at_ms: Option<u64>,
}

impl SessionData {
    pub(super) fn is_terminal(&self) -> bool {
        !matches!(self.state.as_str(), "starting" | "running")
    }

    pub(super) fn input_ack(&self, input_seq: u64, digest: &str) -> Result<Option<WriteAck>> {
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

    pub(super) fn finish_input(&mut self, input_seq: u64, committed: bool) -> Result<()> {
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

    #[cfg(target_os = "linux")]
    pub(super) fn mark_pending_inputs_uncertain(&mut self) {
        for receipt in self.input_receipts.values_mut() {
            if receipt.state == InputDeliveryState::Prepared {
                receipt.state = InputDeliveryState::Uncertain;
            }
        }
    }

    pub(super) fn snapshot(
        &self,
        stdout_after: u64,
        stderr_after: u64,
        limit: usize,
    ) -> SessionSnapshot {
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

    pub(super) fn summary(&self) -> SessionSummary {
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

pub(super) enum SessionCmd {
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

pub(super) struct LiveSession {
    pub(super) survive_host_restart: bool,
    pub(super) state: Mutex<SessionData>,
    pub(super) commands: mpsc::Sender<SessionCmd>,
    /// Serializes admission and queue publication, not wait-for-delivery.
    pub(super) input_order: tokio::sync::Mutex<()>,
    pub(super) changed: Arc<Notify>,
    pub(super) stop: CancellationToken,
}

impl LiveSession {
    pub(super) fn lock_state(&self) -> Result<std::sync::MutexGuard<'_, SessionData>> {
        self.state
            .lock()
            .map_err(|_| SandboxError::Unavailable("daemon session state mutex poisoned".into()))
    }
}

pub(super) fn find_session(state: &Arc<DaemonState>, session_id: &str) -> Result<Arc<LiveSession>> {
    let guard = state.lock_sessions()?;
    guard
        .get(session_id)
        .cloned()
        .ok_or_else(|| SandboxError::NotFound(format!("process session not found: {session_id}")))
}

pub(super) fn handle_session_list(state: &DaemonState) -> Result<Vec<SessionSummary>> {
    let guard = state.lock_sessions()?;
    guard
        .values()
        .map(|entry| Ok(entry.lock_state()?.summary()))
        .collect()
}

pub(super) async fn handle_session_attach(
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

pub(super) fn handle_session_input_receipts(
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

pub(super) async fn handle_session_write(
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

pub(super) async fn handle_session_resize(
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

pub(super) async fn handle_session_close(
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

pub(super) fn handle_session_remove(state: &Arc<DaemonState>, session_id: &str) -> Result<()> {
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

pub(super) async fn handle_cleanup_ephemeral(state: &Arc<DaemonState>) -> Result<()> {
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
