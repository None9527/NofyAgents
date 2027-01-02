//! Linux interactive PTY/stdio session bootstrap, driver loop, and output pumps.

use super::DaemonState;
#[cfg(target_os = "linux")]
use super::{
    now_ms,
    oneshot::inject_proxy_env,
    session::{LiveSession, SessionCmd, SessionData},
};
use crate::types::{NamespaceLimits, Result, SandboxError, SandboxSpec, SessionSnapshot};
#[cfg(target_os = "linux")]
use crate::{
    fs_util, isolation,
    types::{Bootstrap, RingBuffer, SessionSetup},
};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};
#[cfg(target_os = "linux")]
use std::{sync::Mutex, time::Duration};
#[cfg(target_os = "linux")]
use tokio::sync::{Notify, mpsc, oneshot};
#[cfg(target_os = "linux")]
use tokio_util::sync::CancellationToken;

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_session_start(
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
pub(super) async fn handle_session_start(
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
