//! Bounded in-process evaluator pool for custom scripted (Rhai) model
//! protocols. Native pure-Rust codecs execute directly in-process without
//! acquiring scripted pool slots. A concurrency slot is held only during an
//! active Rhai evaluation step, never while waiting for an upstream HTTP
//! provider or Hook.
use super::*;
use nofy_agent_executors::models::{
    declarative::Protocol,
    execution::{Evaluation, Executor, StreamExecutor, Trusted},
};
use nofy_agent_runtime::{
    Error,
    model::{MODEL_EVALUATOR_FAILURE_CATEGORY, ModelFailure},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

pub const PROTOCOL: &str = "nofy.model-program-evaluate/v1";
const SLOTS: usize = 2;
const OUTER_TIMEOUT_GRACE: Duration = Duration::from_millis(500);

fn failed() -> Error {
    Error::Composition("in-process model evaluator is unavailable or failed".into())
}

fn timeout_failure(stage: &str, timeout: Duration) -> Error {
    ModelFailure {
        category: MODEL_EVALUATOR_FAILURE_CATEGORY.into(),
        message: "model evaluator exceeded its deadline".into(),
        status: None,
        retryable: false,
        retry_after_ms: None,
        code: Some("timeout".into()),
        details: json!({
            "stage": stage,
            "timeout_ms": timeout.as_millis(),
        }),
    }
    .into()
}

pub(super) struct Pool {
    work: Arc<Semaphore>,
    started: AtomicU64,
    stop: CancellationToken,
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[derive(Serialize)]
pub struct ModelStatus {
    pub protocol: &'static str,
    pub slots: usize,
    pub in_flight: usize,
    pub started: u64,
    pub worker_pids: Vec<u32>,
    pub helper_bound: bool,
    pub stopping: bool,
    pub cleanup_failed: bool,
}

impl Pool {
    pub(super) fn new(stop: CancellationToken) -> Self {
        Self {
            work: Arc::new(Semaphore::new(SLOTS)),
            started: AtomicU64::new(0),
            stop,
        }
    }

    async fn drain(&self) -> std::result::Result<(), Error> {
        let _idle = self
            .work
            .clone()
            .acquire_many_owned(SLOTS as u32)
            .await
            .map_err(|_| failed())?;
        Ok(())
    }

    async fn acquire_permit(
        &self,
        cancel: &CancellationToken,
    ) -> std::result::Result<tokio::sync::OwnedSemaphorePermit, Error> {
        if self.stop.is_cancelled() || cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err(Error::Cancelled),
            _ = cancel.cancelled() => Err(Error::Cancelled),
            permit = self.work.clone().acquire_owned() => permit.map_err(|_| failed()),
        }
    }
}

struct HostStream {
    loader: Loader,
    program: Arc<Protocol>,
    inner: Arc<dyn StreamExecutor>,
}

#[async_trait::async_trait]
impl StreamExecutor for HostStream {
    async fn push_event(
        &self,
        frame: Value,
        spent: u64,
        cap: usize,
        cancel: CancellationToken,
    ) -> std::result::Result<Evaluation, Error> {
        let eval_cancel = cancel.child_token();
        let _on_drop = eval_cancel.clone().drop_guard();
        let permit = self.loader.models.acquire_permit(&eval_cancel).await?;
        let stop = self.loader.models.stop.clone();
        let inner = self.inner.clone();
        let step_timeout = Duration::from_millis(self.program.limits.step_timeout_ms);
        let outer_timeout = step_timeout + OUTER_TIMEOUT_GRACE;
        let run_cancel = eval_cancel.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let op = inner.push_event(frame, spent, cap, run_cancel.clone());
            tokio::pin!(op);
            tokio::select! {
                biased;
                _ = stop.cancelled() => {
                    run_cancel.cancel();
                    let _ = op.await;
                    Err(Error::Cancelled)
                }
                _ = tokio::time::sleep(outer_timeout) => {
                    run_cancel.cancel();
                    let _ = op.await;
                    Err(timeout_failure("push_event", step_timeout))
                }
                result = &mut op => result,
            }
        })
        .await
        .map_err(|_| failed())?
    }

    async fn finish(
        &self,
        spent: u64,
        cap: usize,
        cancel: CancellationToken,
    ) -> std::result::Result<Evaluation, Error> {
        let eval_cancel = cancel.child_token();
        let _on_drop = eval_cancel.clone().drop_guard();
        let permit = self.loader.models.acquire_permit(&eval_cancel).await?;
        let stop = self.loader.models.stop.clone();
        let inner = self.inner.clone();
        let step_timeout = Duration::from_millis(self.program.limits.step_timeout_ms);
        let outer_timeout = step_timeout + OUTER_TIMEOUT_GRACE;
        let run_cancel = eval_cancel.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let op = inner.finish(spent, cap, run_cancel.clone());
            tokio::pin!(op);
            tokio::select! {
                biased;
                _ = stop.cancelled() => {
                    run_cancel.cancel();
                    let _ = op.await;
                    Err(Error::Cancelled)
                }
                _ = tokio::time::sleep(outer_timeout) => {
                    run_cancel.cancel();
                    let _ = op.await;
                    Err(timeout_failure("finish_stream", step_timeout))
                }
                result = &mut op => result,
            }
        })
        .await
        .map_err(|_| failed())?
    }

    async fn abort(&self) {
        self.inner.abort().await;
    }
}

impl Loader {
    pub fn model_status(&self) -> ModelStatus {
        ModelStatus {
            protocol: PROTOCOL,
            slots: SLOTS,
            in_flight: SLOTS - self.models.work.available_permits(),
            started: self.models.started.load(Ordering::SeqCst),
            worker_pids: Vec::new(),
            helper_bound: self.helper_ready(),
            stopping: self.models.stop.is_cancelled(),
            cleanup_failed: false,
        }
    }

    pub(crate) async fn drain_model_workers(&self) -> Result<()> {
        // Quiescing waits for all in-flight blocking evaluations without
        // cancelling `self.models.stop`, keeping the evaluator reusable after
        // migration or rollback. Host shutdown cancels the parent token.
        self.models.drain().await.map_err(HostError::Runtime)
    }
}

#[async_trait::async_trait]
impl Executor for Loader {
    async fn evaluate(
        &self,
        program: Arc<Protocol>,
        input: Value,
        spent: u64,
        cap: usize,
        cancel: CancellationToken,
    ) -> std::result::Result<Evaluation, Error> {
        let eval_cancel = cancel.child_token();
        let _on_drop = eval_cancel.clone().drop_guard();
        let permit = self.models.acquire_permit(&eval_cancel).await?;
        let pool = self.models.clone();
        let stop = self.models.stop.clone();
        let step_timeout = Duration::from_millis(program.limits.step_timeout_ms);
        let outer_timeout = step_timeout + OUTER_TIMEOUT_GRACE;
        let run_cancel = eval_cancel.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if stop.is_cancelled() || run_cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            pool.started.fetch_add(1, Ordering::SeqCst);
            let op = Trusted.evaluate(program, input, spent, cap, run_cancel.clone());
            tokio::pin!(op);
            tokio::select! {
                biased;
                _ = stop.cancelled() => {
                    run_cancel.cancel();
                    let _ = op.await;
                    Err(Error::Cancelled)
                }
                _ = tokio::time::sleep(outer_timeout) => {
                    run_cancel.cancel();
                    let _ = op.await;
                    Err(timeout_failure("evaluate", step_timeout))
                }
                result = &mut op => result,
            }
        })
        .await
        .map_err(|_| failed())?
    }

    async fn begin_stream(
        &self,
        program: Arc<Protocol>,
        state: Value,
        cap: usize,
        cancel: CancellationToken,
    ) -> std::result::Result<Box<dyn StreamExecutor>, Error> {
        let eval_cancel = cancel.child_token();
        let _on_drop = eval_cancel.clone().drop_guard();
        let permit = self.models.acquire_permit(&eval_cancel).await?;
        let pool = self.models.clone();
        let stop = self.models.stop.clone();
        let stream_program = program.clone();
        let step_timeout = Duration::from_millis(program.limits.step_timeout_ms);
        let outer_timeout = step_timeout + OUTER_TIMEOUT_GRACE;
        let run_cancel = eval_cancel.clone();
        let inner = tokio::spawn(async move {
            let _permit = permit;
            if stop.is_cancelled() || run_cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            pool.started.fetch_add(1, Ordering::SeqCst);
            let op = Trusted.begin_stream(program, state, cap, run_cancel.clone());
            tokio::pin!(op);
            tokio::select! {
                biased;
                _ = stop.cancelled() => {
                    run_cancel.cancel();
                    if let Ok(stream) = op.await {
                        stream.abort().await;
                    }
                    Err(Error::Cancelled)
                }
                _ = tokio::time::sleep(outer_timeout) => {
                    run_cancel.cancel();
                    if let Ok(stream) = op.await {
                        stream.abort().await;
                    }
                    Err(timeout_failure("begin_stream", step_timeout))
                }
                result = &mut op => result,
            }
        })
        .await
        .map_err(|_| failed())??;
        Ok(Box::new(HostStream {
            loader: self.clone(),
            program: stream_program,
            inner: Arc::from(inner),
        }))
    }
}
