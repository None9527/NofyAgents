//! One-shot confined process and namespace process-tree execution handlers.

#[cfg(target_os = "linux")]
use super::cgroup_tree::{handle_cgroup_tree, reap_child};
#[cfg(unix)]
use super::{
    DaemonState, OneShotGuard, resolve_lease_ttl,
    rpc::{ClientWatch, exit_status_parts, read_bounded, read_strict, watch_client_stream},
};
#[cfg(target_os = "linux")]
use crate::isolation;
#[cfg(target_os = "linux")]
use crate::types::{Bootstrap, SessionSetup};
#[cfg(unix)]
use crate::{
    confine, fs_util,
    protocol::{DaemonResponse, write_frame},
    types::{
        CgroupConfig, ExecOutput, NamespaceLimits, SandboxError, SandboxSpec, SingleProcessProfile,
    },
};
#[cfg(unix)]
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
#[cfg(target_os = "linux")]
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_single_process(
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
pub(super) async fn handle_process_tree(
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
pub(super) async fn handle_process_tree(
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
pub(super) fn inject_proxy_env(environment: &mut BTreeMap<String, String>) {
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
