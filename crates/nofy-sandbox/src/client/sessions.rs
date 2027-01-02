//! Interactive PTY/stdio session RPC methods on `DaemonClient`.

use super::{DaemonClient, SessionStartFailure};
#[cfg(unix)]
use crate::protocol::{self, read_frame, read_frame_sync, write_frame, write_frame_sync};
use crate::{
    fs_util,
    protocol::{DaemonRequest, DaemonResponse},
    types::{
        NamespaceLimits, Result, SandboxError, SandboxSpec, SessionInputReceipt, SessionSnapshot,
        SessionSummary, WriteAck,
    },
};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};

#[cfg(any(unix, test))]
pub(super) fn decode_input_receipts(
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

impl DaemonClient {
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
}
