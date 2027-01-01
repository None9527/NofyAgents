//! Length-prefixed JSON IPC protocol and peer-UID security helpers for `nofy-proc-daemon`.
use crate::{
    fs_util,
    types::{
        CgroupConfig, ExecOutput, NamespaceLimits, Result, SandboxError, SandboxSpec,
        SessionInputReceipt, SessionSnapshot, SessionSummary, SingleProcessProfile, WriteAck,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const PROTOCOL_VERSION: &str = "nofy-proc-daemon-v1";
/// Maximum wire frame size (32 MiB accommodates 8 MiB base64-encoded stdin/stdout/stderr).
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
pub const DAEMON_BINARY_NAME: &str = "nofy-proc-daemon";

/// Compact base64 serde helper for raw byte vectors on the wire.
pub mod base64_bytes {
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        serializer.serialize_str(&encoded)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        base64::engine::general_purpose::STANDARD
            .decode(encoded.as_bytes())
            .map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping,
    Probe {
        scratch_parent: PathBuf,
        private_root: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_lease: Option<PathBuf>,
    },
    RunSingleProcess {
        profile: SingleProcessProfile,
        program: PathBuf,
        arguments: Vec<String>,
        cwd: PathBuf,
        #[serde(with = "base64_bytes")]
        input: Vec<u8>,
        timeout_ms: u64,
        stdout_limit: usize,
        stderr_limit: usize,
        lease_ttl_ms: u64,
    },
    RunProcessTree {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cgroup: Option<CgroupConfig>,
        program: PathBuf,
        arguments: Vec<String>,
        environment: BTreeMap<String, String>,
        cwd: PathBuf,
        #[serde(with = "base64_bytes")]
        input: Vec<u8>,
        timeout_ms: u64,
        output_limit: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sandbox: Option<SandboxSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        namespace_limits: Option<NamespaceLimits>,
        lease_ttl_ms: u64,
    },
    CgroupPreflight {
        config: CgroupConfig,
    },
    CgroupPending,
    CgroupRecover,
    SessionStart {
        session_id: String,
        program: PathBuf,
        arguments: Vec<String>,
        environment: BTreeMap<String, String>,
        cwd: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sandbox: Option<SandboxSpec>,
        limits: NamespaceLimits,
        timeout_ms: u64,
        output_limit: usize,
        terminal: bool,
        rows: u16,
        columns: u16,
        survive_host_restart: bool,
    },
    SessionAttach {
        session_id: String,
        stdout_after: u64,
        stderr_after: u64,
        limit: usize,
        wait_ms: u64,
    },
    SessionWrite {
        session_id: String,
        input_seq: u64,
        #[serde(with = "base64_bytes")]
        bytes: Vec<u8>,
        eof: bool,
    },
    /// Read-only exact receipt query. Never submits or replays input.
    SessionInputReceipts {
        session_id: String,
        input_seqs: Vec<u64>,
    },
    SessionResize {
        session_id: String,
        rows: u16,
        columns: u16,
    },
    SessionClose {
        session_id: String,
    },
    SessionRemove {
        session_id: String,
    },
    SessionList,
    CleanupEphemeral,
    ShutdownIdle,
    Shutdown {
        force: bool,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "control", rename_all = "snake_case")]
pub enum StreamControl {
    Cancel,
    Heartbeat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonErrorKind {
    Invalid,
    Conflict,
    NotFound,
    Unavailable,
}

impl From<&SandboxError> for DaemonErrorKind {
    fn from(value: &SandboxError) -> Self {
        match value {
            SandboxError::Invalid(_) => Self::Invalid,
            SandboxError::Conflict(_) => Self::Conflict,
            SandboxError::NotFound(_) => Self::NotFound,
            SandboxError::Unavailable(_) => Self::Unavailable,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DaemonResponse {
    Ok,
    Pong {
        pid: u32,
        protocol: String,
    },
    Probe {
        result: Value,
        pid: u32,
    },
    Exec {
        exit_code: Option<i32>,
        signal: Option<i32>,
        #[serde(with = "base64_bytes")]
        stdout: Vec<u8>,
        #[serde(with = "base64_bytes")]
        stderr: Vec<u8>,
        #[serde(default)]
        stderr_truncated: bool,
    },
    /// Sent during `RunProcessTree` if physical cgroup cleanup failed on the
    /// first attempt; daemon keeps retrying until `CleanupDone` is sent.
    CleanupFailed {
        message: String,
    },
    CleanupDone,
    IdleShutdown {
        requested: bool,
    },
    Count {
        count: usize,
    },
    Session(SessionSnapshot),
    Sessions {
        sessions: Vec<SessionSummary>,
    },
    WriteAck(WriteAck),
    SessionInputReceipts {
        // A JSON object would stringify numeric keys. Internally tagged
        // serde enums do not reliably recover numeric map keys, so keep the
        // exact receipt sequence an explicit JSON integer.
        receipts: Vec<(u64, SessionInputReceipt)>,
    },
    Error {
        error_kind: DaemonErrorKind,
        message: String,
    },
}

impl DaemonResponse {
    pub fn from_error(err: SandboxError) -> Self {
        let error_kind = DaemonErrorKind::from(&err);
        let message = match err {
            SandboxError::Invalid(m)
            | SandboxError::Conflict(m)
            | SandboxError::NotFound(m)
            | SandboxError::Unavailable(m) => m,
        };
        Self::Error {
            error_kind,
            message,
        }
    }

    pub fn from_exec(output: ExecOutput) -> Self {
        Self::Exec {
            exit_code: output.exit_code,
            signal: output.signal,
            stdout: output.stdout,
            stderr: output.stderr,
            stderr_truncated: output.stderr_truncated,
        }
    }

    pub fn into_error(error_kind: DaemonErrorKind, message: String) -> SandboxError {
        match error_kind {
            DaemonErrorKind::Invalid => SandboxError::Invalid(message),
            DaemonErrorKind::Conflict => SandboxError::Conflict(message),
            DaemonErrorKind::NotFound => SandboxError::NotFound(message),
            DaemonErrorKind::Unavailable => SandboxError::Unavailable(message),
        }
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> std::io::Result<()> {
    let payload = serde_json::to_vec(value)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "IPC frame exceeds maximum size",
        ));
    }
    let len = (payload.len() as u32).to_be_bytes();
    writer.write_all(&len).await?;
    writer.write_all(&payload).await?;
    writer.flush().await
}

pub async fn read_frame<R: AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
) -> std::io::Result<T> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid IPC frame length: {len}"),
        ));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    serde_json::from_slice(&payload)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

pub fn write_frame_sync<W: Write, T: Serialize>(writer: &mut W, value: &T) -> std::io::Result<()> {
    let payload = serde_json::to_vec(value)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "IPC frame exceeds maximum size",
        ));
    }
    let len = (payload.len() as u32).to_be_bytes();
    writer.write_all(&len)?;
    writer.write_all(&payload)?;
    writer.flush()
}

pub fn read_frame_sync<R: Read, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
) -> std::io::Result<T> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid IPC frame length: {len}"),
        ));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    serde_json::from_slice(&payload)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
}

/// Verifies that the Unix Domain Socket peer runs with the exact same effective
/// UID as this process (Linux `SO_PEERCRED` / macOS `getpeereid`).
#[cfg(unix)]
pub fn verify_peer_uid(fd: std::os::fd::RawFd) -> std::io::Result<u32> {
    // SAFETY: `geteuid` takes no pointer arguments and cannot fail per POSIX.
    let expected = unsafe { libc::geteuid() };
    let peer_uid = peer_uid_of(fd)?;
    if peer_uid != expected {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("peer UID {peer_uid} does not match expected UID {expected}"),
        ));
    }
    Ok(peer_uid)
}

#[cfg(target_os = "linux")]
fn peer_uid_of(fd: std::os::fd::RawFd) -> std::io::Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `fd` is an open `AF_UNIX` stream socket and `&mut cred` / `&mut len`
    // are valid aligned writable buffers matching `SO_PEERCRED`'s ABI.
    if unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    if len as usize != std::mem::size_of::<libc::ucred>() {
        return Err(std::io::Error::other("unexpected SO_PEERCRED payload size"));
    }
    Ok(cred.uid)
}

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
fn peer_uid_of(fd: std::os::fd::RawFd) -> std::io::Result<u32> {
    let mut euid: libc::uid_t = u32::MAX;
    let mut egid: libc::gid_t = u32::MAX;
    // SAFETY: `fd` is an open `AF_UNIX` stream socket and `&mut euid` / `&mut egid`
    // are valid aligned writable pointers for `getpeereid(3)`.
    if unsafe { libc::getpeereid(fd, &mut euid, &mut egid) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(euid)
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
))]
fn peer_uid_of(_fd: std::os::fd::RawFd) -> std::io::Result<u32> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "peer UID verification is unsupported on this Unix platform",
    ))
}

/// Ensures `dir` exists as a private `0700` owner-only directory and returns its
/// canonical path.
pub fn ensure_private_socket_dir(dir: &Path) -> Result<PathBuf> {
    let canonical = fs_util::directory(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(&canonical).map_err(fs_util::unavailable)?;
        // SAFETY: `geteuid` takes no pointer arguments and cannot fail per POSIX.
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid || (meta.mode() & 0o077) != 0 {
            return Err(SandboxError::Unavailable(
                "daemon socket directory must be owned by current UID with 0700 permissions".into(),
            ));
        }
    }
    Ok(canonical)
}

/// Computes a safe `(socket_dir, socket_path)` pair for a given `state_dir`.
/// Prefers `<state_dir>/loader/proc-daemon/d.sock` when within Unix `sun_path`
/// limits (<= 96 bytes), falling back to a deterministic `0700` per-UID temp dir.
pub fn socket_paths_for_state_dir(state_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    let preferred_dir = state_dir.join("loader").join("proc-daemon");
    let preferred_sock = preferred_dir.join("d.sock");
    if preferred_sock.as_os_str().len() <= 96 {
        let dir = ensure_private_socket_dir(&preferred_dir)?;
        let sock = dir.join("d.sock");
        if sock.as_os_str().len() <= 96 {
            return Ok((dir, sock));
        }
    }
    socket_paths_in_temp(state_dir)
}

/// Computes a deterministic `(socket_dir, socket_path)` under `std::env::temp_dir()`
/// keyed by the current UID and `anchor` path (never polluting `anchor`).
pub fn socket_paths_in_temp(anchor: &Path) -> Result<(PathBuf, PathBuf)> {
    let canonical = std::fs::canonicalize(anchor).unwrap_or_else(|_| anchor.to_path_buf());
    let digest = fs_util::hash(canonical.to_string_lossy().as_bytes());
    let short = &digest[..16];
    #[cfg(unix)]
    let uid = {
        // SAFETY: `geteuid` takes no pointer arguments and cannot fail per POSIX.
        unsafe { libc::geteuid() }
    };
    #[cfg(not(unix))]
    let uid = 0u32;
    let dir = std::env::temp_dir().join(format!("nofy-pd-{uid}-{short}"));
    let dir = ensure_private_socket_dir(&dir)?;
    let sock = dir.join("d.sock");
    Ok((dir, sock))
}

/// Locates the sibling `nofy-proc-daemon` executable for production and test runs.
pub fn locate_daemon_binary() -> Result<PathBuf> {
    if let Ok(explicit) = std::env::var("NOFY_PROC_DAEMON")
        && !explicit.trim().is_empty()
    {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return std::fs::canonicalize(&path).map_err(fs_util::unavailable);
        }
        return Err(SandboxError::Unavailable(format!(
            "NOFY_PROC_DAEMON path does not exist: {}",
            path.display()
        )));
    }
    let exe_name = format!("{DAEMON_BINARY_NAME}{}", std::env::consts::EXE_SUFFIX);
    if let Ok(current) = std::env::current_exe()
        && let Some(dir) = current.parent()
    {
        let sibling = dir.join(&exe_name);
        if sibling.is_file() {
            return std::fs::canonicalize(&sibling).map_err(fs_util::unavailable);
        }
        // Integration test binaries live in `target/<profile>/deps/`;
        // `nofy-proc-daemon` lives one level up in `target/<profile>/`.
        if dir.file_name().and_then(|s| s.to_str()) == Some("deps")
            && let Some(parent) = dir.parent()
        {
            let target_bin = parent.join(&exe_name);
            if target_bin.is_file() {
                return std::fs::canonicalize(&target_bin).map_err(fs_util::unavailable);
            }
        }
    }
    Err(SandboxError::Unavailable(format!(
        "cannot locate sibling `{exe_name}` binary; build `nofy-sandbox` or set NOFY_PROC_DAEMON"
    )))
}

#[cfg(test)]
#[test]
fn exact_input_receipts_round_trip_preserves_numeric_sequences() {
    use crate::types::InputDeliveryState;
    let receipts = vec![
        (
            2,
            SessionInputReceipt {
                digest: "committed-digest".into(),
                state: InputDeliveryState::Committed,
            },
        ),
        (
            42,
            SessionInputReceipt {
                digest: "prepared-digest".into(),
                state: InputDeliveryState::Prepared,
            },
        ),
    ];
    let response = DaemonResponse::SessionInputReceipts {
        receipts: receipts.clone(),
    };
    let wire = serde_json::to_vec(&response).unwrap();
    let decoded: DaemonResponse = serde_json::from_slice(&wire).unwrap();
    let DaemonResponse::SessionInputReceipts {
        receipts: recovered,
    } = decoded
    else {
        panic!("wrong receipt response")
    };
    assert_eq!(recovered, receipts);
    let legacy: DaemonResponse = serde_json::from_value(serde_json::json!({
        "kind":"write_ack","session_id":"old","input_seq":2,"deduplicated":true,"revision":1
    }))
    .unwrap();
    let DaemonResponse::WriteAck(legacy) = legacy else {
        panic!("wrong legacy receipt")
    };
    assert!(
        legacy.confirmed_digest.is_none(),
        "legacy ACK is not committed proof"
    );
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn verify_peer_uid_accepts_same_uid_unix_pair() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let uid = verify_peer_uid(a.as_raw_fd()).unwrap();
        // SAFETY: `geteuid` takes no pointer arguments and cannot fail per POSIX.
        assert_eq!(uid, unsafe { libc::geteuid() });
        drop(b);
    }

    #[test]
    fn frame_round_trip_handles_binary_payloads() {
        let (mut tx, mut rx) = std::os::unix::net::UnixStream::pair().unwrap();
        let request = DaemonRequest::SessionWrite {
            session_id: "sess-1".into(),
            input_seq: 42,
            bytes: vec![0, 1, 2, 255, b'\n'],
            eof: false,
        };
        write_frame_sync(&mut tx, &request).unwrap();
        let decoded: DaemonRequest = read_frame_sync(&mut rx).unwrap();
        match decoded {
            DaemonRequest::SessionWrite {
                session_id,
                input_seq,
                bytes,
                eof,
            } => {
                assert_eq!(session_id, "sess-1");
                assert_eq!(input_seq, 42);
                assert_eq!(bytes, vec![0, 1, 2, 255, b'\n']);
                assert!(!eof);
            }
            other => panic!("unexpected frame: {other:?}"),
        }
    }
}
