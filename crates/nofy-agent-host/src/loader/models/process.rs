use super::*;
use nofy_agent_executors::models::worker::{self as abi, Operation, Reply, Request};
use std::{collections::BTreeSet, io, process::Stdio, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn start_failed(stage: &str, source: Option<io::Error>) -> Error {
    let mut details = json!({"stage": stage});
    if let Some(error) = source {
        record_io_error(&mut details, &error);
    }
    EvaluatorFailure::Startup.failure(details).into()
}

fn record_io_error(details: &mut Value, error: &io::Error) {
    details["io_kind"] = json!(format!("{:?}", error.kind()));
    if let Some(errno) = error.raw_os_error() {
        details["os_error"] = json!(errno);
    }
}

pub(super) struct Worker {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
    cache: BTreeSet<String>,
    sequence: u64,
    retired: bool,
    pid: u32,
}
impl Worker {
    pub(super) async fn start(
        loader: &Loader,
        cancel: &CancellationToken,
    ) -> std::result::Result<Self, Error> {
        let prepared = loader.clone();
        let helper = tokio::task::spawn_blocking(move || {
            let metadata = std::fs::symlink_metadata(&prepared.prompt_root)
                .map_err(|error| start_failed("prepare_scratch", Some(error)))?;
            if !metadata.is_dir()
                || std::fs::canonicalize(&prepared.prompt_root)
                    .map_err(|error| start_failed("prepare_scratch", Some(error)))?
                    != prepared.prompt_root
            {
                return Err(start_failed("validate_scratch", None));
            }
            prepared
                .helper()
                .map_err(|_| start_failed("verify_helper", None))
        })
        .await
        .map_err(|_| start_failed("prepare_worker", None))??;
        if loader.models.stop.is_cancelled() || cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let profile = isolation::Profile {
            scratch: loader.prompt_root.clone(),
            scratch_files: vec![],
            read_only: vec![],
            runtime_roots: vec![],
            local_paths: vec![],
            directories: vec![],
            private_root: loader.private_root.clone(),
            parent_pid: std::process::id(),
            cpu_seconds: 601,
            environment: Default::default(),
            cache_lease: None,
        };
        let confined = confine::worker_command(
            helper,
            &profile,
            "--evaluate-model",
            vec![],
            Default::default(),
            None,
        )
        .map_err(|error| {
            let mut details = json!({"stage": "prepare_confinement"});
            if let nofy_isolation::Error::Refused(refusal) = error {
                details["reason"] = json!(nofy_isolation::ERROR_CODE);
                details["backend"] = json!(refusal.backend);
                details["missing_capabilities"] = json!(
                    refusal
                        .shortfalls
                        .iter()
                        .map(|shortfall| shortfall.capability.name())
                        .collect::<Vec<_>>()
                );
            }
            Error::from(EvaluatorFailure::Startup.failure(details))
        })?;
        // Owner: the returned worker handle holds `child` (kill_on_drop); a
        // failed handoff below kills and waits for it before returning.
        #[allow(clippy::disallowed_methods)]
        let mut child = confine::tokio_command(confined)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| start_failed("spawn", Some(error)))?;
        let parts = (child.id(), child.stdin.take(), child.stdout.take());
        let (Some(pid), Some(stdin), Some(stdout)) = parts else {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err(start_failed("open_pipes", None));
        };
        Ok(Self {
            child,
            stdin,
            stdout,
            cache: BTreeSet::new(),
            sequence: 0,
            retired: false,
            pid,
        })
    }
    pub(super) fn pid(&self) -> u32 {
        self.pid
    }
    pub(super) fn expired(&mut self) -> std::result::Result<bool, Error> {
        if self.retired || self.child.try_wait().map_err(|_| failed())?.is_some() {
            return Ok(true);
        }
        cpu_seconds(self.pid)
            .map(|seconds| seconds >= 540)
            .map_err(|_| failed())
    }
    pub(super) async fn retire(&mut self) -> std::result::Result<(), Error> {
        self.retired = true;
        let _ = self.child.start_kill();
        self.child.wait().await.map(|_| ()).map_err(|_| failed())
    }
    pub(super) async fn observe_exit(&mut self, failure: &mut ModelFailure) {
        // A pipe can close just before wait() observes the exit. Take the
        // status before retire() can send its own signal.
        let Ok(Ok(status)) =
            tokio::time::timeout(Duration::from_millis(100), self.child.wait()).await
        else {
            return;
        };
        if let Some(code) = status.code() {
            failure.details["exit_code"] = json!(code);
        }
        if let Some(signal) = nofy_tty_utils::exit_signal(&status) {
            failure.details["signal"] = json!(signal);
        }
        if status.code() == Some(STARTUP_EXIT_CODE) {
            failure.details["stage"] = json!("initialize_confinement");
            *failure = EvaluatorFailure::Startup.failure(std::mem::take(&mut failure.details));
        } else if !status.success() {
            *failure = EvaluatorFailure::AbnormalExit.failure(std::mem::take(&mut failure.details));
        }
    }
    fn ipc_failed(&self, stage: &str, source: Option<io::Error>) -> Error {
        let mut details = json!({"stage": stage, "worker_pid": self.pid});
        if let Some(error) = source {
            record_io_error(&mut details, &error);
        }
        EvaluatorFailure::Ipc.failure(details).into()
    }
    async fn exchange(&mut self, operation: Operation) -> std::result::Result<Reply, Error> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or_else(|| self.ipc_failed("sequence", None))?;
        let bytes = abi::encode(&Request {
            protocol: abi::PROTOCOL.into(),
            sequence: self.sequence,
            operation,
        })?;
        self.stdin
            .write_u32_le(bytes.len() as u32)
            .await
            .map_err(|error| self.ipc_failed("write_request_header", Some(error)))?;
        self.stdin
            .write_all(&bytes)
            .await
            .map_err(|error| self.ipc_failed("write_request_body", Some(error)))?;
        self.stdin
            .flush()
            .await
            .map_err(|error| self.ipc_failed("flush_request", Some(error)))?;
        let size = self
            .stdout
            .read_u32_le()
            .await
            .map_err(|error| self.ipc_failed("read_reply_header", Some(error)))?
            as usize;
        if size == 0 || size > abi::MAX_FRAME {
            return Err(self.ipc_failed("validate_reply_length", None));
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| self.ipc_failed("allocate_reply", None))?;
        bytes.resize(size, 0);
        self.stdout
            .read_exact(&mut bytes)
            .await
            .map_err(|error| self.ipc_failed("read_reply_body", Some(error)))?;
        let reply: Reply =
            serde_json::from_slice(&bytes).map_err(|_| self.ipc_failed("decode_reply", None))?;
        if reply.protocol != abi::PROTOCOL
            || reply.sequence != self.sequence
            || reply.cache.len() > abi::CACHE_ENTRIES
            || reply.cache.iter().any(|id| !abi::valid_id(id))
        {
            return Err(self.ipc_failed("validate_reply", None));
        }
        let cache = reply.cache.iter().cloned().collect::<BTreeSet<_>>();
        if cache.len() != reply.cache.len() {
            return Err(self.ipc_failed("validate_cache", None));
        }
        self.cache = cache;
        Ok(reply)
    }
    async fn ensure_prepared(
        &mut self,
        program: &Arc<Protocol>,
    ) -> std::result::Result<std::result::Result<String, abi::Failure>, Error> {
        let id = nofy_agent_runtime::system::content_digest(&**program)?;
        if !self.cache.contains(&id) {
            let reply = self
                .exchange(Operation::Prepare {
                    id: id.clone(),
                    definition: (**program).clone(),
                })
                .await?;
            match reply.result {
                Ok(None) if self.cache.contains(&id) => {}
                Err(error) => return Ok(Err(error)),
                _ => return Err(self.ipc_failed("validate_prepare", None)),
            }
        }
        Ok(Ok(id))
    }
    pub(super) async fn evaluate(
        &mut self,
        program: Arc<Protocol>,
        input: Value,
        spent: u64,
        cap: usize,
    ) -> std::result::Result<std::result::Result<Evaluation, abi::Failure>, Error> {
        let id = match self.ensure_prepared(&program).await? {
            Ok(id) => id,
            Err(error) => return Ok(Err(error)),
        };
        let reply = self
            .exchange(Operation::Evaluate {
                id: id.clone(),
                input,
                spent,
                cap,
            })
            .await?;
        if !self.cache.contains(&id) {
            return Err(self.ipc_failed("validate_cache", None));
        }
        match reply.result {
            Ok(Some(reply))
                if reply.spent >= spent && reply.spent <= program.limits.max_operations =>
            {
                Ok(Ok(reply))
            }
            Err(error) => Ok(Err(error)),
            _ => Err(self.ipc_failed("validate_evaluation", None)),
        }
    }
    pub(super) async fn begin_stream(
        &mut self,
        program: Arc<Protocol>,
        stream_id: u64,
        state: Value,
        cap: usize,
    ) -> std::result::Result<std::result::Result<(), abi::Failure>, Error> {
        let id = match self.ensure_prepared(&program).await? {
            Ok(id) => id,
            Err(error) => return Ok(Err(error)),
        };
        let reply = self
            .exchange(Operation::BeginStream {
                id: id.clone(),
                stream_id,
                state,
                cap,
            })
            .await?;
        if !self.cache.contains(&id) {
            return Err(self.ipc_failed("validate_cache", None));
        }
        match reply.result {
            Ok(None) => Ok(Ok(())),
            Err(error) => Ok(Err(error)),
            _ => Err(self.ipc_failed("validate_begin_stream", None)),
        }
    }
    pub(super) async fn push_event(
        &mut self,
        program: Arc<Protocol>,
        stream_id: u64,
        frame: Value,
        spent: u64,
        cap: usize,
    ) -> std::result::Result<std::result::Result<Evaluation, abi::Failure>, Error> {
        let id = match self.ensure_prepared(&program).await? {
            Ok(id) => id,
            Err(error) => return Ok(Err(error)),
        };
        let reply = self
            .exchange(Operation::PushEvent {
                id: id.clone(),
                stream_id,
                frame,
                spent,
                cap,
            })
            .await?;
        if !self.cache.contains(&id) {
            return Err(self.ipc_failed("validate_cache", None));
        }
        match reply.result {
            Ok(Some(reply))
                if reply.spent >= spent && reply.spent <= program.limits.max_operations =>
            {
                Ok(Ok(reply))
            }
            Err(error) => Ok(Err(error)),
            _ => Err(self.ipc_failed("validate_push_event", None)),
        }
    }
    pub(super) async fn finish_stream(
        &mut self,
        program: Arc<Protocol>,
        stream_id: u64,
        spent: u64,
        cap: usize,
    ) -> std::result::Result<std::result::Result<Evaluation, abi::Failure>, Error> {
        let id = match self.ensure_prepared(&program).await? {
            Ok(id) => id,
            Err(error) => return Ok(Err(error)),
        };
        let reply = self
            .exchange(Operation::FinishStream {
                id: id.clone(),
                stream_id,
                spent,
                cap,
            })
            .await?;
        if !self.cache.contains(&id) {
            return Err(self.ipc_failed("validate_cache", None));
        }
        match reply.result {
            Ok(Some(reply))
                if reply.spent >= spent && reply.spent <= program.limits.max_operations =>
            {
                Ok(Ok(reply))
            }
            Err(error) => Ok(Err(error)),
            _ => Err(self.ipc_failed("validate_finish_stream", None)),
        }
    }
    pub(super) async fn abort_stream(&mut self, stream_id: u64) -> std::result::Result<(), Error> {
        let reply = self.exchange(Operation::AbortStream { stream_id }).await?;
        match reply.result {
            Ok(None) => Ok(()),
            _ => Err(self.ipc_failed("validate_abort_stream", None)),
        }
    }
}
#[cfg(target_os = "linux")]
fn cpu_seconds(pid: u32) -> std::io::Result<u64> {
    let pid = libc::pid_t::try_from(pid)
        .ok()
        .filter(|&pid| pid > 0)
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid worker pid")
        })?;
    let mut clock = 0;
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `pid` is a validated positive `pid_t` belonging to the owned
    // un-reaped `Child` under the slot mutex, and `&mut clock` / `&mut time`
    // are valid aligned writable out-pointers for the duration of both calls.
    // `clock_getcpuclockid` returns an errno directly; `clock_gettime` sets
    // `errno` on `-1`.
    unsafe {
        let result = libc::clock_getcpuclockid(pid, &mut clock);
        if result != 0 {
            return Err(std::io::Error::from_raw_os_error(result));
        }
        if libc::clock_gettime(clock, &mut time) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    u64::try_from(time.tv_sec).map_err(std::io::Error::other)
}
#[cfg(not(target_os = "linux"))]
fn cpu_seconds(_: u32) -> std::io::Result<u64> {
    Err(std::io::Error::other("Linux model confinement required"))
}
