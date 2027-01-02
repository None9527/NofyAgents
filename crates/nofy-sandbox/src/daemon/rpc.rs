//! Unix socket RPC dispatch, isolation probe, and bounded stream I/O helpers.

use super::DaemonState;
#[cfg(unix)]
use super::{
    ConnGuard, DEFAULT_LEASE_TTL_MS, FIRST_FRAME_TIMEOUT, cgroup_tree, oneshot, session,
    session_runtime,
};
#[cfg(unix)]
use crate::protocol::{
    self, DaemonRequest, DaemonResponse, PROTOCOL_VERSION, StreamControl, read_frame, write_frame,
};
use crate::{
    confine, fs_util,
    types::{Result, SandboxError, SingleProcessProfile},
};
#[cfg(unix)]
use std::time::Duration;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

#[cfg(unix)]
pub(super) async fn handle_connection(state: Arc<DaemonState>, stream: tokio::net::UnixStream) {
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
            oneshot::handle_single_process(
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
            oneshot::handle_process_tree(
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
            let response = cgroup_tree::handle_cgroup_pending(&state).await;
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::CgroupRecover => {
            let response = cgroup_tree::handle_cgroup_recover(&state).await;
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
            let response = match session_runtime::handle_session_start(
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
            let response = match session::handle_session_attach(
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
                match session::handle_session_write(&state, &session_id, input_seq, bytes, eof)
                    .await
                {
                    Ok(ack) => DaemonResponse::WriteAck(ack),
                    Err(err) => DaemonResponse::from_error(err),
                };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::SessionInputReceipts {
            session_id,
            input_seqs,
        } => {
            let response =
                match session::handle_session_input_receipts(&state, &session_id, &input_seqs) {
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
            let response =
                match session::handle_session_resize(&state, &session_id, rows, columns).await {
                    Ok(()) => DaemonResponse::Ok,
                    Err(err) => DaemonResponse::from_error(err),
                };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::SessionClose { session_id } => {
            let response = match session::handle_session_close(&state, &session_id).await {
                Ok(snapshot) => DaemonResponse::Session(snapshot),
                Err(err) => DaemonResponse::from_error(err),
            };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::SessionRemove { session_id } => {
            let response = match session::handle_session_remove(&state, &session_id) {
                Ok(()) => DaemonResponse::Ok,
                Err(err) => DaemonResponse::from_error(err),
            };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::SessionList => {
            let response = match session::handle_session_list(&state) {
                Ok(sessions) => DaemonResponse::Sessions { sessions },
                Err(err) => DaemonResponse::from_error(err),
            };
            let _ = write_frame(&mut writer, &response).await;
        }
        DaemonRequest::CleanupEphemeral => {
            let response = match session::handle_cleanup_ephemeral(&state).await {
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

#[cfg(unix)]
pub(super) enum ClientWatch {
    Cancelled,
    Disconnected,
    LeaseExpired,
}

#[cfg(unix)]
pub(super) async fn watch_client_stream(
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

pub(super) async fn read_strict(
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

pub(super) async fn read_bounded(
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

pub(super) fn exit_status_parts(status: std::process::ExitStatus) -> (Option<i32>, Option<i32>) {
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
