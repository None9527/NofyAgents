//! Bounded in-process evaluator for pure Rhai tools, context policies, and session policies.
//! Network, tool governance, and Hook orchestration stay outside.
use super::*;
use nofy_agent_executors::code::{Executor, Request};
use nofy_tool::runtime::ToolError;
use serde::Serialize;
use serde_json::Value;
#[cfg(feature = "rhai-extensions")]
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub const PROTOCOL: &str = "nofy.code-program-evaluate/v1";
#[cfg(feature = "rhai-extensions")]
const SLOTS: usize = 2;

#[derive(Serialize)]
pub struct CodeStatus {
    pub protocol: &'static str,
    pub slots: usize,
    pub in_flight: usize,
    pub started: u64,
    pub helper_bound: bool,
    pub stopping: bool,
}

#[cfg(feature = "rhai-extensions")]
fn failed() -> ToolError {
    ToolError::custom("script_task", "in-process script evaluator failed")
}
#[cfg(feature = "rhai-extensions")]
fn stopped() -> ToolError {
    ToolError::custom(
        "cancelled",
        "script method cancelled or host is shutting down",
    )
}
#[cfg(feature = "rhai-extensions")]
fn timed_out() -> ToolError {
    ToolError::custom("timeout", "script method timed out")
}

impl Loader {
    pub fn code_status(&self) -> CodeStatus {
        #[cfg(feature = "rhai-extensions")]
        {
            CodeStatus {
                protocol: PROTOCOL,
                slots: SLOTS,
                in_flight: SLOTS - self.code_work.available_permits(),
                started: self.code_started.load(std::sync::atomic::Ordering::Relaxed),
                helper_bound: self.helper_ready(),
                stopping: self.acquisition_stop.is_cancelled(),
            }
        }
        #[cfg(not(feature = "rhai-extensions"))]
        {
            CodeStatus {
                protocol: PROTOCOL,
                slots: 0,
                in_flight: 0,
                started: 0,
                helper_bound: self.helper_ready(),
                stopping: self.acquisition_stop.is_cancelled(),
            }
        }
    }

    pub(crate) async fn drain_code_workers(&self) -> Result<()> {
        #[cfg(feature = "rhai-extensions")]
        {
            let _idle = self
                .code_work
                .clone()
                .acquire_many_owned(SLOTS as u32)
                .await
                .map_err(storage::unavailable)?;
        }
        Ok(())
    }
}

#[cfg(feature = "rhai-extensions")]
#[async_trait::async_trait]
impl Executor for Loader {
    async fn evaluate(
        &self,
        mut request: Request,
        cancel: CancellationToken,
    ) -> std::result::Result<Value, ToolError> {
        request.validate()?;
        if cancel.is_cancelled() || self.acquisition_stop.is_cancelled() {
            return Err(stopped());
        }
        let eval_cancel = cancel.child_token();
        let _on_drop = eval_cancel.clone().drop_guard();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(request.timeout_ms);
        let permit = tokio::select! {
            biased;
            _ = eval_cancel.cancelled() => return Err(stopped()),
            _ = self.acquisition_stop.cancelled() => return Err(stopped()),
            _ = tokio::time::sleep_until(deadline) => return Err(timed_out()),
            permit = self.code_work.clone().acquire_owned() => permit.map_err(|_| failed())?,
        };
        let loader = self.clone();
        // Neither a dropped caller nor a timeout releases the permit before the
        // blocking Rhai evaluation exits.
        tokio::spawn(async move {
            let _permit = permit;
            if eval_cancel.is_cancelled() || loader.acquisition_stop.is_cancelled() {
                return Err(stopped());
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(timed_out());
            }
            request.timeout_ms = u64::try_from(remaining.as_millis())
                .unwrap_or(u64::MAX)
                .clamp(1, request.timeout_ms);
            loader
                .code_started
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let worker_cancel = eval_cancel.clone();
            let mut task = tokio::task::spawn_blocking(move || request.run(worker_cancel));
            tokio::select! {
                biased;
                _ = eval_cancel.cancelled() => {
                    let _ = task.await;
                    Err(stopped())
                }
                _ = loader.acquisition_stop.cancelled() => {
                    eval_cancel.cancel();
                    let _ = task.await;
                    Err(stopped())
                }
                _ = tokio::time::sleep_until(deadline) => {
                    eval_cancel.cancel();
                    let _ = task.await;
                    Err(timed_out())
                }
                result = &mut task => {
                    result.map_err(|_| failed())?
                }
            }
        })
        .await
        .map_err(|_| failed())?
    }
}

#[cfg(not(feature = "rhai-extensions"))]
#[async_trait::async_trait]
impl Executor for Loader {
    async fn evaluate(
        &self,
        _request: Request,
        _cancel: CancellationToken,
    ) -> std::result::Result<Value, ToolError> {
        Err(ToolError::custom(
            "script_unavailable",
            "script execution requires enabling the rhai-extensions feature",
        ))
    }
}
