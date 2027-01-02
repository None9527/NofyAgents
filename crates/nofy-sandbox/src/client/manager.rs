//! `ProcessTreeManager`: detached-owner supervision facade backed by `DaemonClient`.

#[cfg(unix)]
use super::{DEFAULT_LEASE_TTL_MS, HEARTBEAT_INTERVAL};
use super::{
    DaemonClient,
    workers::{QuiesceGuard, Workers, tree_unavailable},
};
use crate::types::{
    CgroupConfig, ExecOutput, Invocation, NamespaceLimits, Result, SandboxError, SandboxSpec,
};
#[cfg(unix)]
use crate::{
    protocol::{DaemonRequest, DaemonResponse, StreamControl, read_frame, write_frame},
    types::Bootstrap,
};
#[cfg(unix)]
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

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

    async fn recover_pending_for(&self, operation: &'static str) -> Result<()> {
        let daemon = self.daemon.clone();
        let has_entries = self
            .journal_dir
            .as_deref()
            .is_none_or(has_pending_journal_entries);
        if has_entries || daemon.session_list_if_running_sync()?.is_some() {
            tokio::task::spawn_blocking(move || {
                daemon.cgroup_recover_sync()?;
                if daemon.cgroup_pending_sync()? != 0 {
                    return Err(tree_unavailable(format!(
                        "durable physical owners remain; {operation} is not complete"
                    )));
                }
                Ok(())
            })
            .await
            .map_err(tree_unavailable)??;
        }
        Ok(())
    }

    pub async fn quiesce(&self) -> Result<QuiesceGuard> {
        let guard = self.workers.quiesce().await?;
        self.recover_pending_for("quiesce").await?;
        Ok(guard)
    }

    pub async fn drain(&self) -> Result<()> {
        self.workers.drain().await?;
        self.recover_pending_for("drain").await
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
        self.workers
            .spawn(&admission_cancel, async move {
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
            })
            .await?;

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

#[cfg(unix)]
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
