//! Linux cgroup v2 process-tree execution, cleanup retry loop, and journal RPCs.

use super::DaemonState;
#[cfg(target_os = "linux")]
use super::{
    resolve_lease_ttl,
    rpc::{ClientWatch, exit_status_parts, read_strict, watch_client_stream},
};
use crate::protocol::DaemonResponse;
#[cfg(target_os = "linux")]
use crate::{
    fs_util, isolation,
    protocol::write_frame,
    types::{Bootstrap, CgroupConfig, ExecOutput, Result, SandboxError, SandboxSpec},
};
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::{collections::BTreeMap, path::PathBuf, sync::atomic::Ordering, time::Duration};
#[cfg(target_os = "linux")]
use tokio_util::sync::CancellationToken;

#[cfg(target_os = "linux")]
pub(super) async fn handle_cgroup_pending(state: &Arc<DaemonState>) -> DaemonResponse {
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
pub(super) async fn handle_cgroup_pending(_state: &Arc<DaemonState>) -> DaemonResponse {
    DaemonResponse::Count { count: 0 }
}

#[cfg(target_os = "linux")]
pub(super) async fn handle_cgroup_recover(state: &Arc<DaemonState>) -> DaemonResponse {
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
pub(super) async fn handle_cgroup_recover(_state: &Arc<DaemonState>) -> DaemonResponse {
    DaemonResponse::Ok
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_cgroup_tree(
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
pub(super) async fn reap_child(child: &mut tokio::process::Child, stop: &CancellationToken) {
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
