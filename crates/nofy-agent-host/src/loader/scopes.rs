//! Bounded in-process scope program evaluator for tool views and call admissions.
use super::*;
#[cfg(feature = "rhai-extensions")]
use nofy_agent_modules::scope_program::{Executor, Operation, Program, Reply};
#[cfg(feature = "rhai-extensions")]
use nofy_agent_runtime::{Error, RunContext};
use serde::Serialize;
#[cfg(feature = "rhai-extensions")]
use std::time::Duration;

pub const PROTOCOL: &str = "nofy.scope-program-evaluate/v1";
#[cfg(feature = "rhai-extensions")]
const SLOTS: usize = 2;
#[cfg(feature = "rhai-extensions")]
const OUTER_TIMEOUT_GRACE: Duration = Duration::from_millis(500);

#[derive(Serialize)]
pub struct ScopeStatus {
    pub protocol: &'static str,
    pub slots: usize,
    pub in_flight: usize,
    pub started: u64,
    pub helper_bound: bool,
    pub stopping: bool,
}

impl Loader {
    pub fn scope_status(&self) -> ScopeStatus {
        #[cfg(feature = "rhai-extensions")]
        {
            ScopeStatus {
                protocol: PROTOCOL,
                slots: SLOTS,
                in_flight: SLOTS - self.scope_work.available_permits(),
                started: self
                    .scope_started
                    .load(std::sync::atomic::Ordering::Relaxed),
                helper_bound: self.helper_ready(),
                stopping: self.acquisition_stop.is_cancelled(),
            }
        }
        #[cfg(not(feature = "rhai-extensions"))]
        {
            ScopeStatus {
                protocol: PROTOCOL,
                slots: 0,
                in_flight: 0,
                started: 0,
                helper_bound: self.helper_ready(),
                stopping: self.acquisition_stop.is_cancelled(),
            }
        }
    }

    pub(crate) async fn drain_scope_workers(&self) -> Result<()> {
        #[cfg(feature = "rhai-extensions")]
        {
            let _idle = self
                .scope_work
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
    fn identity(&self) -> &str {
        PROTOCOL
    }

    fn available(&self) -> bool {
        !self.acquisition_stop.is_cancelled()
    }

    async fn evaluate(
        &self,
        program: &Program,
        rules: &[String],
        operation: Operation,
        context: &RunContext,
    ) -> std::result::Result<Reply, Error> {
        program.validate()?;
        program.validate_request(rules, &operation, context)?;
        if self.acquisition_stop.is_cancelled() || context.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let permit = tokio::select! {
            biased;
            _ = self.acquisition_stop.cancelled() => return Err(Error::Cancelled),
            _ = context.cancel.cancelled() => return Err(Error::Cancelled),
            permit = self.scope_work.clone().acquire_owned() => {
                permit.map_err(|_| Error::Composition("scope evaluator unavailable".into()))?
            }
        };
        let loader = self.clone();
        let program = program.clone();
        let rules = rules.to_vec();
        let caller_cancel = context.cancel.clone();
        let mut eval_context = context.clone();
        let eval_cancel = context.cancel.child_token();
        eval_context.cancel = eval_cancel.clone();
        let timeout = Duration::from_millis(program.limits().timeout_ms) + OUTER_TIMEOUT_GRACE;
        // Actual blocking evaluation owns the concurrency permit until exit so
        // dropping a caller cannot oversubscribe the evaluator pool.
        tokio::spawn(async move {
            let _permit = permit;
            if loader.acquisition_stop.is_cancelled() || eval_cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            loader
                .scope_started
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut task = tokio::task::spawn_blocking(move || {
                program.evaluate(&rules, operation, &eval_context)
            });
            tokio::select! {
                biased;
                _ = loader.acquisition_stop.cancelled() => {
                    eval_cancel.cancel();
                    let _ = task.await;
                    Err(Error::Cancelled)
                }
                _ = caller_cancel.cancelled() => {
                    eval_cancel.cancel();
                    let _ = task.await;
                    Err(Error::Cancelled)
                }
                _ = tokio::time::sleep(timeout) => {
                    eval_cancel.cancel();
                    let _ = task.await;
                    Err(Error::Composition("scope program timed out".into()))
                }
                result = &mut task => {
                    result.map_err(|_| {
                        Error::Composition("scope program evaluator task failed".into())
                    })?
                }
            }
        })
        .await
        .map_err(|_| Error::Composition("scope program evaluator task failed".into()))?
    }
}
