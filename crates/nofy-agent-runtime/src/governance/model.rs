use super::*;
use crate::{
    Model, ModelChunk, ModelDelta, ModelRequest, ModelResponse, RunContext,
    model::{ConfirmedFailureUsage, ModelFailure},
};
use futures::StreamExt;
use serde_json::json;
use std::sync::Arc;
use std::{
    future::Future,
    time::{SystemTime, UNIX_EPOCH},
};
mod evidence;
mod retired;
pub use retired::RetiredModelAccounting;
pub use retired::settle_retired_model_accounting;
mod unmetered;

#[derive(Clone)]
struct OperationScope(String);
pub fn operation_context(context: &RunContext, operation: impl Into<String>) -> RunContext {
    let mut context = context.clone();
    context
        .capabilities
        .insert(OperationScope(operation.into()));
    context
}
pub fn operation_scope(context: &RunContext) -> Option<String> {
    context
        .capabilities
        .get::<OperationScope>()
        .map(|scope| scope.0.clone())
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(super) struct PartialFailureUsage {
    known: ConfirmedFailureUsage,
    unknown_requests: u64,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(super) enum CachedModel {
    Completed {
        response: ModelResponse,
    },
    Failed {
        failure: ModelFailure,
        retry_at_ms: u64,
        #[serde(default)]
        accounting: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure_usage: Option<ConfirmedFailureUsage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_usage: Option<PartialFailureUsage>,
    },
    Stopped {
        reason: String,
        #[serde(default)]
        accounting: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure_usage: Option<ConfirmedFailureUsage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial_usage: Option<PartialFailureUsage>,
    },
}
/// The projection is not an accounting authority. It links an already
/// settled, exact local failure receipt to the matching runtime usage event.
async fn project_confirmed_failed_usage(
    failure: &mut ModelFailure,
    accounting: &str,
    usage: Option<ConfirmedFailureUsage>,
    partial: Option<PartialFailureUsage>,
    journal: Option<crate::model::physical::Journal>,
    operation_id: &str,
    attempt: u32,
    generation: u32,
) {
    failure.strip_confirmed_failed_usage();
    let Some(usage) = usage else { return };
    if operation_id.len() > 256
        || partial.is_some()
        || failure.retryable
        || !matches!(
            accounting,
            "confirmed_failed_response" | "confirmed_unmetered_length_discard"
        )
    {
        return;
    }
    let Some(journal) = journal else { return };
    // Failure to obtain optional proof cannot replace the original failure.
    let Ok(Some(receipts)) = journal.settled_local_receipts().await else {
        return;
    };
    if receipts.is_empty()
        || receipts.iter().any(|r| {
            r.authoritative.is_some()
                || !matches!(
                    r.observation,
                    Some(
                        crate::model::physical::PhysicalObservation::Usage { .. }
                            | crate::model::physical::PhysicalObservation::Unsent
                    )
                )
        })
    {
        return;
    }
    let Ok(observed) = crate::model::physical::summarize(&receipts) else {
        return;
    };
    if observed.unknown != 0
        || observed.no_effect != 0
        || observed.known_requests != usage.physical_requests
        || observed.known_input != usage.input_tokens
        || observed.known_output != usage.output_tokens
        || observed.known_requests.saturating_add(observed.unsent) != receipts.len() as u64
        || usage.physical_requests == 0
        || usage
            .input_tokens
            .checked_add(usage.output_tokens)
            .is_none_or(|total| total == 0)
    {
        return;
    }
    if !failure.details.is_object() {
        let previous = std::mem::take(&mut failure.details);
        failure.details = if previous.is_null() {
            json!({})
        } else {
            json!({"provider_details":previous})
        };
    }
    if let Some(details) = failure.details.as_object_mut() {
        details.insert(crate::model::CONFIRMED_FAILED_USAGE_KEY.into(), json!({
            "version":1,"operation_id":operation_id,"attempt":attempt,"generation":generation,
            "input_tokens":usage.input_tokens,"output_tokens":usage.output_tokens,"physical_requests":usage.physical_requests
        }));
    }
}

async fn record_discarded_usage(
    context: &RunContext,
    evidence: (Option<ConfirmedFailureUsage>, Option<PartialFailureUsage>),
    operation_id: &str,
    operation: &str,
    attempt: u32,
    generation: u32,
    reason: &str,
) -> Result<(), Error> {
    let (usage, partial) = evidence;
    if let Some(usage) = usage.or(partial.map(|p| p.known))
        && let Some(sink) = context
            .capabilities
            .get::<crate::events::EventSinkBinding>()
    {
        let mut info = crate::CompletionInfo {
            stop_reason: Some(reason.into()),
            provider: json!({"purpose":"failed_model_response","governance":{
                "attempts":attempt+1,"operation_id":operation_id,"user_retry_generation":generation
            }}),
            ..Default::default()
        };
        if let Some(partial) = partial {
            info.provider
                .as_object_mut()
                .ok_or_else(|| {
                    Error::Checkpoint("invalid physical usage provider metadata".into())
                })?
                .insert(
                    "_nofy_physical_usage".into(),
                    json!({
                        "known_requests":partial.known.physical_requests,
                        "unknown_requests":partial.unknown_requests,
                        "known_input_tokens":partial.known.input_tokens,
                        "known_output_tokens":partial.known.output_tokens,
                        "receipt_coverage_complete":true
                    }),
                );
        }
        sink.0
            .record_once(
                crate::events::EventScope::new("runtime.model", context),
                crate::events::RunEvent::ModelUsage {
                    input_tokens: usage.input_tokens,
                    output_tokens: usage.output_tokens,
                    info,
                },
                &format!("model-failure-usage:{operation}"),
            )
            .await?;
    }
    Ok(())
}
async fn collect_inner<F, Fut>(
    model: &dyn Model,
    request: ModelRequest,
    context: &RunContext,
    emit: &mut F,
) -> Result<ModelResponse, Error>
where
    F: FnMut(ModelDelta) -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
    let mut stream = tokio::select! { biased;
        _ = context.cancel.cancelled() => return Err(runtime::cancellation(context)),
        result = model.stream(request,context) => result?,
    };
    let mut response = None;
    loop {
        let next = tokio::select! { biased;
            _ = context.cancel.cancelled() => return Err(runtime::cancellation(context)),
            result = stream.next() => result,
        };
        let Some(chunk) = next else {
            break;
        };
        match chunk? {
            ModelChunk::Delta(delta) if response.is_none() => {
                // Runtime-owned boundaries are never accepted from adapters.
                // Preserve colliding provider data under a distinct status.
                let delta = match delta {
                    ModelDelta::Status { name, data }
                        if name == ATTEMPT_STATUS
                            || name == crate::events::MODEL_RESPONSE_SUPERSEDED_STATUS =>
                    {
                        ModelDelta::Status {
                            name: "adapter_status".into(),
                            data: json!({"name":name,"data":data}),
                        }
                    }
                    other => other,
                };
                tokio::select! { biased;
                    _ = context.cancel.cancelled() => return Err(runtime::cancellation(context)),
                    result = emit(delta) => result?,
                }
            }
            ModelChunk::Completed(value) if response.is_none() => response = Some(value),
            _ => {
                return Err(Error::Model(
                    "model yielded content after completion".into(),
                ));
            }
        }
    }
    response.ok_or_else(|| Error::Model("model stream ended without completion".into()))
}
async fn collect<F, Fut>(
    model: &dyn Model,
    request: ModelRequest,
    context: &RunContext,
    emit: &mut F,
) -> Result<ModelResponse, Error>
where
    F: FnMut(ModelDelta) -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
    let mut result = collect_inner(model, request, context, emit).await;
    if let Err(Error::ModelFailure(failure)) = &mut result {
        failure.strip_confirmed_failed_usage();
    }
    let flushed = crate::events::flush_event_sink(context).await;
    match (result, flushed) {
        (Ok(response), Ok(())) => Ok(response),
        (Ok(_), Err(error)) => Err(error),
        (Err(error), _) => Err(error),
    }
}
fn ambiguous_retryable_failure(
    result: &Result<ModelResponse, Error>,
    physical: &crate::model::physical::UsageSummary,
    resilient: bool,
) -> bool {
    // V2 does not infer a trustworthy no-effect or no-billing receipt from
    // a retryable HTTP status (including 429). Keep frozen V1 behavior.
    (physical.ambiguous_transport || (resilient && physical.unknown > 0))
        && matches!(result, Err(Error::ModelFailure(failure)) if failure.retryable)
}
const ATTEMPT_STATUS: &str = "nofy_model_attempt_v1";

/// Observation identity is attempt-local, not provider-controlled and not a
/// second ledger. The final ModelCompleted event still belongs to Agent's
/// validated history checkpoint, not to a successful transport stream.
#[derive(Clone, Copy)]
struct AttemptTrace<'a> {
    operation: &'a str,
    fingerprint: &'a str,
    generation: u32,
    attempt: u32,
}
impl AttemptTrace<'_> {
    async fn status<F, Fut>(
        &self,
        phase: &str,
        context: &RunContext,
        emit: &mut F,
    ) -> Result<(), Error>
    where
        F: FnMut(ModelDelta) -> Fut,
        Fut: Future<Output = Result<(), Error>>,
    {
        emit(ModelDelta::Status {
            name: ATTEMPT_STATUS.into(),
            data: json!({"phase":phase,"operation_id":self.operation,
                "request_fingerprint":self.fingerprint,"generation":self.generation,
                "attempt":self.attempt}),
        })
        .await?;
        crate::events::flush_event_sink(context).await
    }
    async fn collect<F, Fut>(
        &self,
        model: &dyn Model,
        request: ModelRequest,
        context: &RunContext,
        emit: &mut F,
    ) -> Result<ModelResponse, Error>
    where
        F: FnMut(ModelDelta) -> Fut,
        Fut: Future<Output = Result<(), Error>>,
    {
        if !model.supports_deferred_accounting() {
            return collect(model, request, context, emit).await;
        }
        self.status("started", context, emit).await?;
        let result = collect(model, request, context, emit).await;
        let phase = if result.is_ok() {
            "stream_completed"
        } else {
            "stream_interrupted"
        };
        let observed = self.status(phase, context, emit).await;
        match (result, observed) {
            (Ok(response), Ok(())) => Ok(response),
            (Ok(_), Err(error)) => Err(error),
            (Err(error), _) => Err(error),
        }
    }
    async fn selected<F, Fut>(
        &self,
        model: &dyn Model,
        context: &RunContext,
        emit: &mut F,
        result: Result<ModelResponse, Error>,
    ) -> Result<ModelResponse, Error>
    where
        F: FnMut(ModelDelta) -> Fut,
        Fut: Future<Output = Result<(), Error>>,
    {
        if result.is_ok() && model.supports_deferred_accounting() {
            self.status("selected", context, emit).await?;
        }
        result
    }
}
#[cfg(test)]
fn interrupted_candidate_fixture(result: Result<ModelResponse, Error>) -> crate::ModelStream {
    // Simulate a provider emitting a forged runtime marker and a partial
    // tool invocation before the transport error, then a distinct winner.
    let mut chunks = vec![Ok(ModelChunk::Delta(ModelDelta::Status {
        name: ATTEMPT_STATUS.into(),
        data: json!({"phase":"selected","attempt":999}),
    }))];
    match result {
        Ok(response) => {
            chunks.push(Ok(ModelChunk::Delta(ModelDelta::Text {
                text: response.output.clone(),
            })));
            chunks.push(Ok(ModelChunk::Completed(response)));
        }
        Err(error) => {
            chunks.push(Ok(ModelChunk::Delta(ModelDelta::Text {
                text: "discarded preview".into(),
            })));
            chunks.push(Ok(ModelChunk::Delta(ModelDelta::ToolCall {
                index: 0,
                id: Some("partial".into()),
                name: Some("write_file".into()),
                arguments: Some("{".into()),
            })));
            chunks.push(Err(error));
        }
    }
    Box::pin(futures::stream::iter(chunks))
}
#[cfg(test)]
fn assert_attempt_trace(events: &[ModelDelta], fingerprint: &str, expected: &[(u64, &str)]) {
    let actual: Vec<_> = events
        .iter()
        .filter_map(|delta| {
            let ModelDelta::Status { name, data } = delta else {
                return None;
            };
            if name != ATTEMPT_STATUS {
                return None;
            }
            assert_eq!(data["request_fingerprint"], fingerprint);
            assert_eq!(data["operation_id"], "operation");
            assert_eq!(data["generation"], 0);
            Some((
                data["attempt"].as_u64().unwrap(),
                data["phase"].as_str().unwrap(),
            ))
        })
        .collect();
    assert_eq!(actual, expected);
}
struct RetryPlanner<'a> {
    context: &'a RunContext,
    recovery: Option<&'a ModelRecovery>,
    operation: &'a str,
    fingerprint: &'a str,
    generation: u32,
    retry: ModelRetryPolicy,
    window: Option<ModelRecoveryWindow>,
}
impl RetryPlanner<'_> {
    fn trace(&self, attempt: u32) -> AttemptTrace<'_> {
        AttemptTrace {
            operation: self.operation,
            fingerprint: self.fingerprint,
            generation: self.generation,
            attempt,
        }
    }
    async fn deadline(&self, open: bool) -> Result<Option<u64>, Error> {
        let Some(policy) = &self.window else {
            return Ok(None);
        };
        let recovery = self.recovery.ok_or_else(|| {
            Error::Composition("windowed retry requires durable model recovery".into())
        })?;
        recovery
            .window_deadline(
                self.context,
                self.operation,
                self.fingerprint,
                self.generation,
                policy,
                now_ms(),
                open,
            )
            .await
    }
    async fn already_claimed(&self, attempt: u32) -> Result<bool, Error> {
        let Some(recovery) = self.recovery else {
            return Ok(false);
        };
        let ticket = recovery.evidence_ticket(
            self.context,
            self.operation,
            self.fingerprint,
            self.generation,
            attempt,
        )?;
        Ok(!recovery
            .physical_journal(ticket)?
            .receipts()
            .await?
            .is_empty())
    }
    async fn before_attempt(&self, attempt: u32) -> Result<(), Error> {
        if attempt > 0
            && self.window.is_some()
            && !self.already_claimed(attempt).await?
            && let Some(deadline) = self.deadline(false).await?
            && now_ms() >= deadline
        {
            return Err(Error::GovernancePaused(
                json!({"kind":"model_recovery_window_elapsed","deadline_ms":deadline}),
            ));
        }
        Ok(())
    }
    /// Admission may have waited on recyclable capacity after the earlier
    /// check. Recheck immediately before fresh IO. A proven unsent candidate
    /// must settle its own reservation instead of leaving a pending hold.
    async fn before_fresh_dispatch(&self, attempt: u32) -> Result<(), Error> {
        if attempt > 0
            && self.window.is_some()
            && let Some(deadline) = self.deadline(false).await?
            && now_ms() >= deadline
        {
            return Err(Error::ModelFailure(ModelFailure {
                category: "transport".into(),
                message: "model recovery window elapsed before fresh dispatch".into(),
                status: None,
                retryable: false,
                retry_after_ms: None,
                code: Some("recovery_window_elapsed".into()),
                details: json!({"deadline_ms": deadline}),
            }));
        }
        Ok(())
    }
    async fn planned(
        &self,
        failure: &ModelFailure,
        attempt: u32,
    ) -> Result<Option<crate::model::physical::SuccessorPermit>, Error> {
        let Some(next) = attempt.checked_add(1) else {
            return Ok(None);
        };
        if !failure.retryable || next >= self.retry.max_attempts {
            return Ok(None);
        }
        if self.window.is_none()
            && failure
                .retry_after_ms
                .is_some_and(|delay| delay > self.retry.max_delay_ms)
        {
            return Ok(None);
        }
        let deadline = self.deadline(true).await?;
        let backoff = self
            .retry
            .base_delay_ms
            .saturating_mul(1u64.checked_shl(attempt.min(32)).unwrap_or(u64::MAX))
            .min(self.retry.max_delay_ms);
        let computed = if self.window.is_some() {
            // Deterministic per-operation jitter; never extend the declared
            // backoff cap or skip the provider's actual Retry-After.
            let seed = self.fingerprint.bytes().fold(u64::from(attempt), |acc, b| {
                acc.wrapping_mul(31).wrapping_add(u64::from(b))
            });
            backoff
                .saturating_add(seed % (1 + backoff / 4))
                .min(self.retry.max_delay_ms)
        } else {
            backoff
        };
        let delay = failure.retry_after_ms.unwrap_or(computed);
        let retry_at_ms = now_ms().saturating_add(delay);
        if deadline.is_some_and(|deadline| retry_at_ms >= deadline) {
            return Ok(None);
        }
        Ok(Some(crate::model::physical::SuccessorPermit {
            attempt: next,
            retry_at_ms,
            recovery_deadline_ms: deadline,
        }))
    }
    async fn wait<F, Fut>(
        &self,
        permit: crate::model::physical::SuccessorPermit,
        attempt: u32,
        emit: &mut F,
        accounting_deferred: bool,
    ) -> Result<(), Error>
    where
        F: FnMut(ModelDelta) -> Fut,
        Fut: Future<Output = Result<(), Error>>,
    {
        if attempt.checked_add(1) != Some(permit.attempt)
            || permit.attempt >= self.retry.max_attempts
        {
            return Err(Error::Checkpoint(
                "retired model successor no longer matches retry authority".into(),
            ));
        }
        if self.window.is_some() {
            if self.already_claimed(permit.attempt).await? {
                return Ok(());
            }
            let deadline = self
                .deadline(false)
                .await?
                .ok_or_else(|| Error::Checkpoint("model recovery episode missing".into()))?;
            if permit.recovery_deadline_ms != Some(deadline) {
                return Err(Error::Checkpoint("model recovery deadline changed".into()));
            }
            if now_ms() >= deadline || permit.retry_at_ms >= deadline {
                return Err(Error::GovernancePaused(
                    json!({"kind":"model_recovery_window_elapsed","deadline_ms":deadline}),
                ));
            }
        } else if permit.recovery_deadline_ms.is_some() {
            return Err(Error::Checkpoint(
                "windowed successor lost installed recovery authority".into(),
            ));
        }
        let delay = permit.retry_at_ms.saturating_sub(now_ms());
        if self.window.is_none() && delay > self.retry.max_delay_ms {
            return Err(Error::GovernancePaused(
                json!({"kind":"retry_clock_unresolved","retry_at_ms":permit.retry_at_ms}),
            ));
        }
        let maximum = (self.retry.max_attempts != u32::MAX).then_some(self.retry.max_attempts);
        let retry_status = ModelDelta::Status {
            name: "governance_retry".into(),
            data: json!({
                "attempt": permit.attempt + 1,
                "maximum": maximum,
                "delay_ms": delay,
                "accounting_deferred": accounting_deferred,
                "recovery_deadline_ms": permit.recovery_deadline_ms,
                "operation_id": self.operation,
                "request_fingerprint": self.fingerprint,
                "generation": self.generation,
                "previous_attempt": attempt,
                "next_attempt": permit.attempt
            }),
        };
        tokio::select! {biased;
            _=self.context.cancel.cancelled()=>return Err(runtime::cancellation(self.context)),
            result=emit(retry_status)=>result?,
        }
        tokio::select! {biased;
            _=self.context.cancel.cancelled()=>Err(runtime::cancellation(self.context)),
            _= tokio::time::sleep(std::time::Duration::from_millis(delay))=>Ok(()),
        }?;
        self.before_attempt(permit.attempt).await
    }
}
/// Classify a validated semantic outcome independently of unresolved usage.
/// Called only for a closed, completely covered native dispatch. Never
/// convert absent provider usage to the worst-case reservation or a fake zero.
fn sealed_unknown_outcome(
    result: &Result<ModelResponse, Error>,
    physical: crate::model::physical::UsageSummary,
) -> Result<Option<CachedModel>, Error> {
    let partial_usage = (physical.known_requests > 0).then_some(PartialFailureUsage {
        known: ConfirmedFailureUsage {
            input_tokens: physical.known_input,
            output_tokens: physical.known_output,
            physical_requests: physical.known_requests,
        },
        unknown_requests: physical.unknown,
    });
    Ok(Some(match result {
        Ok(response) if response.validate_local_calls().is_err() => {
            let failure = response.validate_local_calls().unwrap_err();
            CachedModel::Failed {
                failure,
                retry_at_ms: 0,
                accounting: "deferred_unknown".into(),
                failure_usage: None,
                partial_usage,
            }
        }
        Ok(response) => {
            let mut response = response.clone();
            if !response.info.provider.is_object() {
                response.info.provider = json!({"native":response.info.provider});
            }
            response.info.provider.as_object_mut().ok_or_else(||Error::Checkpoint("invalid physical usage provider metadata".into()))?
                .insert("_nofy_physical_usage".into(),json!({"known_requests":physical.known_requests,"unknown_requests":physical.unknown,
                   "receipt_coverage_complete":true,"unsent":physical.unsent,"known_input_tokens":physical.known_input,"known_output_tokens":physical.known_output}));
            response.input_tokens = physical.known_input;
            response.output_tokens = physical.known_output;
            CachedModel::Completed { response }
        }
        Err(Error::Cancelled | Error::BudgetExceeded) => CachedModel::Stopped {
            reason: if matches!(result, Err(Error::BudgetExceeded)) {
                "budget_exceeded"
            } else {
                "cancelled"
            }
            .into(),
            accounting: "deferred_unknown".into(),
            failure_usage: None,
            partial_usage,
        },
        Err(Error::Checkpoint(_) | Error::GovernancePaused(_)) => return Ok(None),
        Err(error) => {
            let mut failure = match error {
                Error::ModelFailure(failure) => failure.clone(),
                other => ModelFailure {
                    category: "adapter".into(),
                    message: other.to_string(),
                    status: None,
                    retryable: false,
                    retry_after_ms: None,
                    code: None,
                    details: Value::Null,
                },
            };
            failure.retryable = false;
            CachedModel::Failed {
                failure,
                retry_at_ms: 0,
                accounting: "deferred_unknown".into(),
                failure_usage: None,
                partial_usage,
            }
        }
    }))
}

/// Sealed semantic replay cannot yield a fresh retry ticket for the unresolved
/// original effect. Accounting later updates only the original ledger.
async fn deliver_sealed_outcome(
    cached: CachedModel,
    context: &RunContext,
    recovery: Option<&ModelRecovery>,
    operation_id: &str,
    operation: &str,
    fingerprint: &str,
    generation: u32,
    attempt: u32,
    metered: bool,
) -> Result<ModelResponse, Error> {
    match cached {
        CachedModel::Completed { mut response } => {
            response.validate_local_calls()?;
            if let Some(journal) = recovery {
                journal
                    .completed(context, operation_id, fingerprint, generation)
                    .await?;
            }
            if metered {
                if response.info.provider.is_null() {
                    response.info.provider = json!({});
                }
                if let Some(provider) = response.info.provider.as_object_mut() {
                    provider.insert("governance".into(),json!({"attempts":attempt+1,"operation_id":operation_id,"user_retry_generation":generation}));
                }
            }
            Ok(response)
        }
        CachedModel::Stopped {
            reason,
            failure_usage,
            partial_usage,
            ..
        } => {
            record_discarded_usage(
                context,
                (failure_usage, partial_usage),
                operation_id,
                operation,
                attempt,
                generation,
                &reason,
            )
            .await?;
            if reason == "budget_exceeded" {
                Err(Error::BudgetExceeded)
            } else {
                Err(Error::Cancelled)
            }
        }
        CachedModel::Failed {
            mut failure,
            failure_usage,
            partial_usage,
            ..
        } => {
            failure.strip_confirmed_failed_usage();
            record_discarded_usage(
                context,
                (failure_usage, partial_usage),
                operation_id,
                operation,
                attempt,
                generation,
                "failed",
            )
            .await?;
            Err(Error::ModelFailure(failure))
        }
    }
}

/// A fully observed length failure in the original local-tool model attempt.
/// It is not permission to repeat that attempt, and contains no model output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConfirmedModelDiscard {
    pub operation_id: String,
    pub attempt: u32,
    pub generation: u32,
    pub usage: ConfirmedFailureUsage,
    pub progress_signature: String,
}

fn length_failure(failure: &ModelFailure) -> bool {
    failure.category == "protocol"
        && failure.code.as_deref() == Some("completion_length")
        && !failure.retryable
}

/// Exact local transport observations, not a provider failure claim or a
/// reservation. Both governed and explicitly unmetered journals use this
/// proof; the governed path additionally checks its settled ledger receipt.
fn confirmed_local_length_usage(
    failure: &ModelFailure,
    transport: u64,
    physical: &[crate::model::physical::PhysicalReceipt],
) -> Result<Option<(ConfirmedFailureUsage, String)>, Error> {
    if !length_failure(failure)
        || physical.is_empty()
        || physical.len() as u64 != transport
        || physical.iter().any(|r| {
            r.authoritative.is_some()
                || !matches!(
                    r.observation,
                    Some(
                        crate::model::physical::PhysicalObservation::Usage { .. }
                            | crate::model::physical::PhysicalObservation::Unsent
                    )
                )
        })
    {
        return Ok(None);
    }
    let observed = crate::model::physical::summarize(physical)?;
    if observed.unknown != 0
        || observed.known_requests == 0
        || observed.known_input.saturating_add(observed.known_output) == 0
    {
        return Ok(None);
    }
    let usage = ConfirmedFailureUsage {
        input_tokens: observed.known_input,
        output_tokens: observed.known_output,
        physical_requests: observed.known_requests,
    };
    let routes = physical
        .iter()
        .filter_map(|r| match r.observation {
            Some(crate::model::physical::PhysicalObservation::Usage { output_tokens, .. }) => {
                Some((&r.request.route, output_tokens))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let progress = crate::system::content_digest(&("confirmed_length_discard/v1", routes))?;
    Ok(Some((usage, progress)))
}

fn confirmed_length_discard(
    receipt: &BudgetReceipt,
    operation_id: &str,
    attempt: u32,
    generation: u32,
) -> Result<Option<ConfirmedModelDiscard>, Error> {
    let value = &receipt.value;
    if value.get("outcome").and_then(Value::as_str) != Some("failed")
        || value.get("accounting").and_then(Value::as_str) != Some("confirmed_failed_response")
        || value.get("partial_usage").is_some_and(|v| !v.is_null())
    {
        return Ok(None);
    }
    let (Some(failure), Some(transport), Some(physical), Some(usage)) = (
        value.get("failure"),
        value.get("transport_dispatches").and_then(Value::as_u64),
        value.get("physical_receipts"),
        value.get("failure_usage"),
    ) else {
        return Ok(None);
    };
    let failure: ModelFailure =
        serde_json::from_value(failure.clone()).map_err(|e| Error::Checkpoint(e.to_string()))?;
    let physical: Vec<crate::model::physical::PhysicalReceipt> =
        serde_json::from_value(physical.clone()).map_err(|e| Error::Checkpoint(e.to_string()))?;
    let usage: ConfirmedFailureUsage =
        serde_json::from_value(usage.clone()).map_err(|e| Error::Checkpoint(e.to_string()))?;
    let Some((observed, progress_signature)) =
        confirmed_local_length_usage(&failure, transport, &physical)?
    else {
        return Ok(None);
    };
    if observed != usage
        || receipt.used.model_calls != usage.physical_requests
        || receipt.used.input_tokens != usage.input_tokens
        || receipt.used.output_tokens != usage.output_tokens
    {
        return Ok(None);
    }
    Ok(Some(ConfirmedModelDiscard {
        operation_id: operation_id.into(),
        attempt,
        generation,
        usage,
        progress_signature,
    }))
}

/// Private observation installed only for one prepared context transaction.
/// A policy cannot manufacture it from a failure message or its own metadata.
#[derive(Default)]
pub(crate) struct ContextDiscardObservation(std::sync::Mutex<Option<ConfirmedModelDiscard>>);
impl ContextDiscardObservation {
    fn record(&self, proof: ConfirmedModelDiscard) -> Result<(), Error> {
        let mut current = self
            .0
            .lock()
            .map_err(|_| Error::Checkpoint("context discard observation poisoned".into()))?;
        if current.is_some() {
            return Err(Error::Checkpoint(
                "multiple context sample discard observations".into(),
            ));
        }
        *current = Some(proof);
        Ok(())
    }
    pub(crate) fn take(&self) -> Result<Option<ConfirmedModelDiscard>, Error> {
        Ok(self
            .0
            .lock()
            .map_err(|_| Error::Checkpoint("context discard observation poisoned".into()))?
            .take())
    }
}

pub enum ContextSampleOutcome {
    Completed(Box<ModelResponse>),
    /// The original native attempt was settled and closed, but no usable
    /// sample exists. Optional context work should retain its source.
    RetainOriginal,
}

/// Optional context sampling observes only a confirmed, durably settled
/// native discard. Unknown receipts, other failures and cancellation stay
/// on their original paths. Outside a prepared runtime context operation this
/// behaves like ordinary sampling, not an authority to suppress errors.
pub async fn sample_context_model<F, Fut>(
    model: &dyn Model,
    request: ModelRequest,
    context: &RunContext,
    operation_id: &str,
    emit: F,
) -> Result<ContextSampleOutcome, Error>
where
    F: FnMut(ModelDelta) -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
    let observer = context.capabilities.get::<ContextDiscardObservation>();
    let mut discard = None;
    let result = sample_model_with_discard(
        model,
        request,
        context,
        operation_id,
        false,
        emit,
        observer.as_ref().map(|_| &mut discard),
    )
    .await;
    match (result, discard, observer) {
        (Ok(response), None, _) => Ok(ContextSampleOutcome::Completed(Box::new(response))),
        (Err(Error::ModelFailure(failure)), Some(proof), Some(observer))
            if length_failure(&failure) =>
        {
            observer.record(proof)?;
            Ok(ContextSampleOutcome::RetainOriginal)
        }
        (Err(error), _, _) => Err(error),
        _ => Err(Error::Checkpoint(
            "context model returned inconsistent discard observation".into(),
        )),
    }
}

/// The shared model operation boundary, also used by compaction. Without an
/// installed governance profile it retains the existing streaming protocol.
pub async fn sample_model<F, Fut>(
    model: &dyn Model,
    request: ModelRequest,
    context: &RunContext,
    operation_id: &str,
    charge_step: bool,
    emit: F,
) -> Result<ModelResponse, Error>
where
    F: FnMut(ModelDelta) -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
    sample_model_with_discard(
        model,
        request,
        context,
        operation_id,
        charge_step,
        emit,
        None,
    )
    .await
}

/// Agent-only observation. Set only after the original native receipt has
/// been durably settled and the logical operation has been closed.
pub(crate) async fn sample_model_with_discard<F, Fut>(
    model: &dyn Model,
    request: ModelRequest,
    context: &RunContext,
    operation_id: &str,
    charge_step: bool,
    mut emit: F,
    mut discard: Option<&mut Option<ConfirmedModelDiscard>>,
) -> Result<ModelResponse, Error>
where
    F: FnMut(ModelDelta) -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
    if let Some(slot) = discard.as_deref_mut() {
        *slot = None;
    }
    let observe_discard = discard.is_some()
        && model.supports_confirmed_length_discard()
        && model.supports_deferred_accounting()
        && !crate::model::has_hosted_tools(&request)
        && request
            .settings
            .get("store")
            .is_none_or(|v| v.is_null() || v == false)
        && crate::model_journal::enabled(context);
    // A typed reference remains logical throughout governance. Only a
    // route with an explicit authorized media contract can reach dispatch.
    if crate::media::has_media_references(&request) {
        model.validate_media_input(&request, context)?;
    }
    let Some(control) = context.capabilities.get::<BudgetControl>() else {
        if crate::model_journal::enabled(context) {
            return unmetered::sample(
                model,
                request,
                context,
                operation_id,
                &mut emit,
                observe_discard,
                discard,
            )
            .await;
        }
        let response = collect(model, request, context, &mut emit).await?;
        response.validate_local_calls()?;
        return Ok(response);
    };
    let bound =
        crate::governance::await_resource(context, model.request_bound(&request, context)).await?;
    if bound.max_calls == 0 {
        return Err(Error::Composition(
            "model request bound must include at least one call".into(),
        ));
    }
    let unbounded_tokens = bound.max_input_tokens.is_none() || bound.max_output_tokens.is_none();
    let fingerprint = recovery::fingerprint(&request)?;
    let recovery = context.capabilities.get::<ModelRecovery>();
    let observe_discard = observe_discard
        && recovery
            .as_ref()
            .is_some_and(|journal| journal.is_durable())
        && !control.entries.is_empty()
        && control.entries.iter().all(|entry| entry.store.is_durable());
    let generation = match &recovery {
        Some(journal) => {
            journal
                .generation(context, operation_id, &fingerprint)
                .await?
        }
        None => 0,
    };
    let window = if model.supports_deferred_accounting() {
        control.recovery_window.clone()
    } else {
        None
    };
    let mut retry = control.retry.clone();
    if window.is_none() {
        retry.max_attempts = retry.max_attempts.min(5);
    }
    let planner = RetryPlanner {
        context,
        recovery: recovery.as_deref(),
        operation: operation_id,
        fingerprint: &fingerprint,
        generation,
        retry,
        window,
    };
    let mut actual_input = 0u64;
    let mut actual_output = 0u64;
    for attempt in 0..planner.retry.max_attempts {
        planner.before_attempt(attempt).await?;
        // Keep generation zero wire-compatible with existing budget receipts.
        let operation = if generation == 0 {
            serde_json::to_string(&(operation_id, attempt))
        } else {
            serde_json::to_string(&(operation_id, attempt, generation))
        }
        .map_err(|e| Error::Composition(e.to_string()))?;
        let reserved = BudgetCost {
            steps: u64::from(charge_step && attempt == 0),
            model_calls: bound.max_calls,
            input_tokens: bound.max_input_tokens.unwrap_or(0),
            output_tokens: bound.max_output_tokens.unwrap_or(0),
            ..Default::default()
        };
        let mut evidence = evidence::AttemptEvidence::new(
            recovery.clone(),
            context,
            operation_id,
            &fingerprint,
            generation,
            attempt,
            reserved,
            unbounded_tokens,
        )
        .await?;
        if let Some(journal) = evidence.physical_journal()?
            && let Some(sealed) = journal.sealed_outcome().await?
        {
            let recovery = recovery
                .as_ref()
                .ok_or_else(|| Error::Checkpoint("sealed model recovery missing".into()))?;
            let store = control.entries.first().ok_or_else(|| {
                Error::Composition("sealed model accounting authority missing".into())
            })?;
            let source = context
                .capabilities
                .get::<crate::model::physical::ReceiptAuthorityBinding>();
            let ticket = journal.ticket();
            retired::settle_retired_for_recovery(
                recovery,
                ticket,
                Some(store.store.as_ref()),
                source.as_ref().map(|s| s.0.as_ref()),
            )
            .await?;
            let cached =
                serde_json::from_value(sealed).map_err(|e| Error::Checkpoint(e.to_string()))?;
            let result = deliver_sealed_outcome(
                cached,
                context,
                Some(recovery),
                operation_id,
                &operation,
                &fingerprint,
                generation,
                attempt,
                true,
            )
            .await;
            return planner
                .trace(attempt)
                .selected(model, context, &mut emit, result)
                .await;
        }
        if model.supports_deferred_accounting()
            && let Some((original, receipts)) = evidence.orphaned.take()
        {
            let journal = evidence
                .physical_journal()?
                .ok_or_else(|| Error::Checkpoint("orphaned physical journal missing".into()))?;
            let failure = ModelFailure {
                category: "transport".into(),
                message: "native model worker lost after possible send".into(),
                status: None,
                retryable: true,
                retry_after_ms: None,
                code: Some("worker_lost".into()),
                details: Value::Null,
            };
            journal
                .prepare_orphan_deferral(
                    &original,
                    &receipts,
                    planner.planned(&failure, attempt).await?,
                )
                .await?;
            let intent = journal
                .retired_accounting_intent()
                .await?
                .ok_or_else(|| Error::Checkpoint("orphaned retirement missing".into()))?;
            runtime::defer_orphaned_accounting(context, &intent).await?;
            if let Some(permit) = intent.successor {
                planner.wait(permit, attempt, &mut emit, true).await?;
                continue;
            }
            return Err(Error::GovernancePaused(
                json!({"kind":"budget_uncertain","operation_id":operation,"accounting_deferred":true,
                "effect_regeneration_proven":journal.regeneration_authorized().await?,"physical_receipts":receipts}),
            ));
        }
        let admission = runtime::reserve(
            context,
            &operation,
            &fingerprint,
            reserved,
            BudgetActivity::Operation,
            unbounded_tokens,
            evidence.result.is_some()
                || evidence.native_settlement.is_some()
                || evidence.physical_recovery.is_some()
                || evidence.deferred.is_some(),
        )
        .await;
        let admission = match admission {
            Err(Error::GovernancePaused(mut reason))
                if reason.get("kind").and_then(serde_json::Value::as_str)
                    == Some("budget_uncertain") =>
            {
                if let (Some(reserved), Some(unbounded)) = (
                    reason.get("original_reservation").filter(|v| !v.is_null()),
                    reason
                        .get("original_unbounded_tokens")
                        .and_then(Value::as_bool),
                ) {
                    let previous: BudgetCost = serde_json::from_value(reserved.clone())
                        .map_err(|e| Error::Checkpoint(e.to_string()))?;
                    evidence.original_reservation(previous, unbounded);
                    evidence.note().await?;
                }
                if let Some(journal) = evidence.physical_journal()? {
                    let receipts = journal.receipts().await?;
                    if !receipts.is_empty() {
                        reason
                            .as_object_mut()
                            .ok_or_else(|| {
                                Error::Checkpoint("invalid governance pause metadata".into())
                            })?
                            .insert(
                                "physical_receipts".into(),
                                serde_json::to_value(receipts)
                                    .map_err(|e| Error::Checkpoint(e.to_string()))?,
                            );
                    }
                }
                return Err(Error::GovernancePaused(reason));
            }
            other => other?,
        };
        let mut confirmed_discard = None;
        let cached = match admission {
            runtime::GroupAdmission::Replay(receipt) => {
                if observe_discard && evidence.deferred.is_none() {
                    confirmed_discard =
                        confirmed_length_discard(&receipt, operation_id, attempt, generation)?;
                }
                evidence.finish().await?;
                serde_json::from_value(receipt.value)
                    .map_err(|e| Error::Checkpoint(format!("invalid model budget receipt: {e}")))?
            }
            runtime::GroupAdmission::Ready(held) => {
                // Existing dispatched attempts can only enter this branch
                // under exact reconciliation evidence. Preserve their original
                // reservation/accounting; never dispatch using an obsolete bound.
                let (original_reserved, original_unbounded) = held
                    .first()
                    .map(|h| {
                        (
                            h.reservation.request().reserve,
                            h.reservation.request().unbounded_tokens,
                        )
                    })
                    .unwrap_or((reserved, unbounded_tokens));
                if held.iter().any(|h| {
                    h.reservation.request().reserve != original_reserved
                        || h.reservation.request().unbounded_tokens != original_unbounded
                }) || (evidence.result.is_none()
                    && evidence.native_settlement.is_none()
                    && evidence.physical_recovery.is_none()
                    && evidence.deferred.is_none()
                    && (original_reserved != reserved || original_unbounded != unbounded_tokens))
                {
                    return Err(Error::Checkpoint(
                        "model budget original reservation changed".into(),
                    ));
                }
                let reserved = original_reserved;
                evidence.original_reservation(reserved, original_unbounded);
                evidence.note().await?;
                if evidence.deferred.is_some()
                    && matches!(
                        evidence.result,
                        Some(ModelReconciliationResult::Completed { .. })
                    )
                {
                    return Err(Error::GovernancePaused(
                        json!({"kind":"retired_model_result","operation_id":operation,"message":"Only original accounting evidence may reconcile a retired attempt"}),
                    ));
                }
                if (evidence.native_settlement.is_some() || evidence.physical_recovery.is_some())
                    && let Some(proof) = &evidence.deferred
                {
                    // A recovery worker may observe exact late usage before
                    // the retiring worker's ledger defer committed.
                    runtime::defer_model_accounting(&held, proof).await?;
                }
                if let Some(receipt) = evidence.native_settlement.take() {
                    let outcome: CachedModel = serde_json::from_value(receipt.value.clone())
                        .map_err(|e| {
                            Error::Checkpoint(format!("invalid prepared native model receipt: {e}"))
                        })?;
                    if observe_discard && evidence.deferred.is_none() {
                        confirmed_discard =
                            confirmed_length_discard(&receipt, operation_id, attempt, generation)?;
                    }
                    let settled = runtime::settle(&held, receipt).await;
                    if settled.is_ok() || matches!(&settled, Err(Error::BudgetExceeded)) {
                        evidence.finish().await?;
                    }
                    if !matches!(&settled, Err(Error::BudgetExceeded))
                        || evidence.successor.is_none()
                    {
                        settled?;
                    }
                    outcome
                } else if let Some((receipts, physical)) = evidence.physical_recovery.take() {
                    // We know what was sent and billed, but never manufacture
                    // a lost model answer. Retry is a *new* admitted physical
                    // attempt; hosted provider effects require separate proof.
                    let receipt = if evidence.deferred.is_some() {
                        let intent = evidence
                            .physical_journal()?
                            .ok_or_else(|| {
                                Error::Checkpoint("retired physical journal missing".into())
                            })?
                            .retired_accounting_intent()
                            .await?
                            .ok_or_else(|| {
                                Error::Checkpoint("retired accounting intent missing".into())
                            })?;
                        retired::accounting_receipt(&receipts, physical, &intent, reserved)?
                    } else {
                        let calls = receipts.len() as u64 - physical.unsent;
                        let failure_usage = (calls > 0
                            && (physical.known_input > 0 || physical.known_output > 0))
                            .then_some(ConfirmedFailureUsage {
                                input_tokens: physical.known_input,
                                output_tokens: physical.known_output,
                                physical_requests: calls,
                            });
                        let legacy_or_certified = if model.supports_deferred_accounting() {
                            match evidence.physical_journal()? {
                                Some(journal) => journal.recovery_regeneration_authorized().await?,
                                None => false,
                            }
                        } else {
                            !crate::model::has_hosted_tools(&request) || calls == physical.no_effect
                        };
                        let failure = ModelFailure {
                            category: "transport".into(),
                        message: "original physical model requests reconciled; no recoverable native answer".into(),
                        status: None,
                        retryable: legacy_or_certified,
                        retry_after_ms: None,
                        code: Some("lost_native_response".into()),
                        details: Value::Null,
                    };
                        let mut failure = failure;
                        let retry_at_ms = if planner.window.is_some() {
                            let permit = planner.planned(&failure, attempt).await?;
                            if permit.is_none() {
                                failure.retryable = false;
                            }
                            permit.map_or_else(now_ms, |permit| permit.retry_at_ms)
                        } else {
                            now_ms()
                        };
                        let outcome = CachedModel::Failed {
                            failure,
                            retry_at_ms,
                            failure_usage,
                            partial_usage: None,
                            accounting: if calls == 0 {
                                "not_dispatched"
                            } else if failure_usage.is_some() {
                                "confirmed_failed_response"
                            } else if calls == physical.no_effect {
                                "reconciled_no_effect"
                            } else {
                                "confirmed_zero_usage"
                            }
                            .into(),
                        };
                        let mut value = serde_json::to_value(&outcome)
                            .map_err(|e| Error::Checkpoint(e.to_string()))?;
                        let fields = value.as_object_mut().ok_or_else(|| {
                            Error::Checkpoint("invalid model outcome metadata".into())
                        })?;
                        fields.insert(
                            "physical_receipts".into(),
                            serde_json::to_value(receipts)
                                .map_err(|e| Error::Checkpoint(e.to_string()))?,
                        );
                        fields.insert("transport_dispatches".into(), json!(calls));
                        BudgetReceipt {
                            used: BudgetCost {
                                steps: reserved.steps,
                                model_calls: calls,
                                input_tokens: physical.known_input,
                                output_tokens: physical.known_output,
                                ..Default::default()
                            },
                            value,
                        }
                    };
                    let outcome: CachedModel = serde_json::from_value(receipt.value.clone())
                        .map_err(|e| Error::Checkpoint(e.to_string()))?;
                    evidence.prepare_settlement(receipt.clone()).await?;
                    let settled = runtime::settle(&held, receipt).await;
                    if settled.is_ok() || matches!(&settled, Err(Error::BudgetExceeded)) {
                        evidence.finish().await?;
                    }
                    if !matches!(&settled, Err(Error::BudgetExceeded))
                        || evidence.successor.is_none()
                    {
                        settled?;
                    }
                    outcome
                } else if let Some(proof) = &evidence.deferred {
                    // A crash after journal close but before the ledger transaction
                    // may finish this exact transition. No old tool/response or
                    // new sampling call is authorized by the accounting proof.
                    runtime::defer_model_accounting(&held, proof).await?;
                    if let Some(permit) = evidence.successor {
                        // The old reservation stays charged/reserved; we release
                        // all local occupancy before waiting or fresh admission.
                        drop(held);
                        planner.wait(permit, attempt, &mut emit, true).await?;
                        continue;
                    }
                    let generation_only = match evidence.physical_journal()? {
                        Some(journal) => journal.regeneration_authorized().await?,
                        None => false,
                    };
                    return Err(Error::GovernancePaused(json!({
                        "kind":"budget_uncertain","operation_id":operation,"accounting_deferred":true,
                        "effect_regeneration_proven":generation_only,
                        "original_reservation":reserved,"original_unbounded_tokens":original_unbounded,
                        "physical_receipts":match evidence.physical_journal()? {
                            Some(journal) => journal.receipts().await?,
                            None => Vec::new()
                        }
                    })));
                } else {
                    let mut attempt_context = context.clone();
                    let timing =
                        (model.tracks_dispatch() && evidence.result.is_none()).then(|| {
                            let timing = Arc::new(crate::model::timing::AttemptTiming::default());
                            attempt_context.capabilities.insert_arc(timing.clone());
                            timing
                        });
                    let dispatch = if model.tracks_dispatch() && evidence.result.is_none() {
                        let dispatch = Arc::new(
                            crate::model::ModelDispatch::journaled(evidence.physical_journal()?)
                                .with_authority(
                                    context
                                        .capabilities
                                        .get::<crate::model::physical::ReceiptAuthorityBinding>(),
                                ).with_effect_authority(context.capabilities.get::<crate::model::physical::GenerationEffectAuthorityBinding>()).with_original_admission(
                                if model.supports_deferred_accounting() && runtime::supports_deferral(&held) {
                                    Some(crate::model::physical::OriginalAdmission::metered(
                                        &held.iter().map(|h|h.reservation.clone()).collect::<Vec<_>>(),
                                        held.first().and_then(|h|h.entry.store.storage_identity()),
                                    ))
                                } else {None}
                            ),
                        );
                        attempt_context.capabilities.insert_arc(dispatch.clone());
                        Some(dispatch)
                    } else {
                        None
                    };
                    let result = match &evidence.result {
                        Some(ModelReconciliationResult::Completed { response }) => {
                            Ok(response.clone())
                        }
                        Some(ModelReconciliationResult::Failed { failure }) => {
                            let mut failure = failure.clone();
                            failure.strip_runtime_usage_claims();
                            Err(Error::ModelFailure(failure))
                        }
                        None => match planner.before_fresh_dispatch(attempt).await {
                            Ok(()) => {
                                planner
                                    .trace(attempt)
                                    .collect(model, request.clone(), &attempt_context, &mut emit)
                                    .await
                            }
                            Err(error) => Err(error),
                        },
                    };
                    // Closing also fences late sends and late usage callbacks on
                    // a canceled attempt. Conservative token reservation and
                    // measured local transport starts are independent dimensions.
                    let transport = dispatch
                        .as_ref()
                        .map(|attempt| attempt.close_attempt())
                        .transpose()?;
                    let physical_receipts = match &dispatch {
                        Some(dispatch) => dispatch.physical_receipts().await?,
                        None => Vec::new(),
                    };
                    let physical = crate::model::physical::summarize(&physical_receipts)?;
                    let coverage_complete = transport.is_some_and(|(sent, _)| {
                        !physical_receipts.is_empty() && sent == physical_receipts.len() as u64
                    });
                    let unknown_requests = physical.unknown
                        + if physical_receipts.is_empty() {
                            0
                        } else {
                            transport.map_or(0, |(sent, _)| {
                                sent.saturating_sub(physical_receipts.len() as u64)
                            })
                        };
                    let exactly_classified = transport.is_some_and(|(sent, _)| {
                        sent > 0 && physical_receipts.len() as u64 == sent && physical.unknown == 0
                    });
                    // Once IO may have happened, a socket timeout/gateway failure is
                    // not automatic permission to send this logical request again.
                    // Keep the existing pending reservation and release live worker
                    // resources. The original reconciliation authority can settle it.
                    if ambiguous_retryable_failure(
                        &result,
                        &physical,
                        model.supports_deferred_accounting(),
                    ) && let Err(Error::ModelFailure(failure)) = &result
                    {
                        let mut accounting_deferred = false;
                        let mut generation_only = false;
                        if coverage_complete
                            && model.supports_deferred_accounting()
                            && runtime::supports_deferral(&held)
                            && let (Some(journal), Some((sent, _))) =
                                (evidence.physical_journal()?, transport)
                        {
                            let reservations = held
                                .iter()
                                .map(|item| item.reservation.clone())
                                .collect::<Vec<_>>();
                            let proof = journal
                                .prepare_deferral(
                                    &reservations,
                                    sent,
                                    &physical_receipts,
                                    planner.planned(failure, attempt).await?,
                                )
                                .await?;
                            runtime::defer_model_accounting(&held, &proof).await?;
                            accounting_deferred = true;
                            generation_only = journal.regeneration_authorized().await?;
                            if let Some(permit) = journal.deferred_successor().await? {
                                drop(held);
                                planner.wait(permit, attempt, &mut emit, true).await?;
                                continue;
                            }
                        }
                        return Err(Error::GovernancePaused(json!({
                            "kind":"budget_uncertain", "operation_id":operation,"accounting_deferred":accounting_deferred,
                            "effect_regeneration_proven":generation_only,
                            "original_reservation":reserved, "original_unbounded_tokens":original_unbounded,
                            "transport_failure":{"category":failure.category,"code":failure.code,"status":failure.status},
                            "physical_receipts":physical_receipts
                        })));
                    }
                    if model.supports_deferred_accounting()
                        && transport.is_some_and(|(sent, _)| {
                            sent > 0 && (!coverage_complete || physical.unknown > 0)
                        })
                    {
                        if !coverage_complete || !runtime::supports_deferral(&held) {
                            return Err(Error::GovernancePaused(
                                json!({"kind":"budget_uncertain","operation_id":operation,
                                "accounting_deferred":false,"physical_receipts":physical_receipts}),
                            ));
                        }
                        let journal = evidence.physical_journal()?.ok_or_else(|| {
                            Error::Checkpoint("native physical journal missing".into())
                        })?;
                        let sent = transport.map(|(sent, _)| sent).unwrap_or(0);
                        let semantic = sealed_unknown_outcome(&result, physical)?;
                        let sealed = semantic
                            .as_ref()
                            .map(serde_json::to_value)
                            .transpose()
                            .map_err(|e| Error::Checkpoint(e.to_string()))?;
                        let reservations = held
                            .iter()
                            .map(|item| item.reservation.clone())
                            .collect::<Vec<_>>();
                        let proof = journal
                            .prepare_semantic_deferral(
                                &reservations,
                                sent,
                                &physical_receipts,
                                false,
                                sealed,
                            )
                            .await?;
                        runtime::defer_model_accounting(&held, &proof).await?;
                        if let Some(cached) = semantic {
                            let selected = deliver_sealed_outcome(
                                cached,
                                context,
                                recovery.as_deref(),
                                operation_id,
                                &operation,
                                &fingerprint,
                                generation,
                                attempt,
                                true,
                            )
                            .await;
                            return planner
                                .trace(attempt)
                                .selected(model, context, &mut emit, selected)
                                .await;
                        }
                        return result;
                    }
                    let unsent = result.is_err()
                        && transport.is_some_and(|(sent, _)| {
                            sent == 0 || (exactly_classified && physical.unsent == sent)
                        });
                    let failure_usage =
                        if result.is_err() && exactly_classified && physical.known_requests > 0 {
                            Some(ConfirmedFailureUsage {
                                input_tokens: physical.known_input,
                                output_tokens: physical.known_output,
                                physical_requests: physical.known_requests,
                            })
                        } else {
                            match &result {
                                Err(Error::Cancelled | Error::BudgetExceeded) => {
                                    transport.and_then(|(_, usage)| usage)
                                }
                                // A transport-owned proof is not a provider
                                // failure claim. It covers all dispatched native requests
                                // even in a non-journaled SDK invocation.
                                Err(Error::ModelFailure(f)) if !f.retryable => {
                                    transport.and_then(|(_, usage)| usage)
                                }
                                _ => None,
                            }
                        };
                    let partial_usage = (result.is_err()
                        && failure_usage.is_none()
                        && physical.known_requests > 0
                        && unknown_requests > 0)
                        .then_some(PartialFailureUsage {
                            known: ConfirmedFailureUsage {
                                input_tokens: physical.known_input,
                                output_tokens: physical.known_output,
                                physical_requests: physical.known_requests,
                            },
                            unknown_requests,
                        });
                    let (failure_accounting, failure_cost) = if let Some(usage) = failure_usage {
                        (
                            if matches!(&result, Err(Error::Cancelled | Error::BudgetExceeded)) {
                                "confirmed_stopped_response"
                            } else {
                                "confirmed_failed_response"
                            },
                            BudgetCost {
                                steps: reserved.steps,
                                model_calls: usage.physical_requests,
                                input_tokens: usage.input_tokens,
                                output_tokens: usage.output_tokens,
                                ..Default::default()
                            },
                        )
                    } else if unsent {
                        (
                            "not_dispatched",
                            BudgetCost {
                                steps: reserved.steps,
                                ..Default::default()
                            },
                        )
                    } else {
                        let mut conservative = reserved;
                        if let Some((sent, _)) = transport {
                            conservative.model_calls = sent.saturating_sub(physical.unsent);
                        }
                        // Preserve every known partial even when the original
                        // token bound was unbounded (zero reserve).
                        conservative.input_tokens =
                            conservative.input_tokens.max(physical.known_input);
                        conservative.output_tokens =
                            conservative.output_tokens.max(physical.known_output);
                        ("reserved_upper_bound", conservative)
                    };
                    let (outcome, used) = match result {
                        Ok(mut response) => {
                            if !physical_receipts.is_empty() {
                                // Runtime-authored receipt classification. An
                                // unknown provider response never becomes a
                                // confirmed usage event merely because another
                                // model completed the task.
                                if !response.info.provider.is_object() {
                                    response.info.provider =
                                        json!({"native":response.info.provider});
                                }
                                response
                                    .info
                                    .provider
                                    .as_object_mut()
                                    .ok_or_else(|| {
                                        Error::Checkpoint(
                                            "invalid physical usage provider metadata".into(),
                                        )
                                    })?
                                    .insert(
                                        "_nofy_physical_usage".into(),
                                        json!({
                                            "known_requests": physical.known_requests,
                                            "unknown_requests": unknown_requests,
                                            "receipt_coverage_complete":coverage_complete,
                                            "unsent": physical.unsent,
                                            "known_input_tokens": physical.known_input,
                                            "known_output_tokens": physical.known_output,
                                        }),
                                    );
                            } else if let Some(provider) = response.info.provider.as_object_mut() {
                                provider.remove("_nofy_physical_usage");
                            }
                            if coverage_complete {
                                response.input_tokens = physical.known_input;
                                response.output_tokens = physical.known_output;
                            }
                            let mut used = BudgetCost {
                                steps: reserved.steps,
                                model_calls: model
                                    .calls_used(&response)
                                    .unwrap_or(bound.max_calls)
                                    .max(1),
                                input_tokens: response.input_tokens,
                                output_tokens: response.output_tokens,
                                ..Default::default()
                            };
                            if let Some((sent, _)) = transport
                                && sent > 0
                            {
                                used.model_calls = sent;
                            }
                            if !physical_receipts.is_empty() {
                                used.model_calls = used.model_calls.saturating_sub(physical.unsent);
                                if unknown_requests > 0 {
                                    used.input_tokens = used
                                        .input_tokens
                                        .max(reserved.input_tokens)
                                        .max(physical.known_input);
                                    used.output_tokens = used
                                        .output_tokens
                                        .max(reserved.output_tokens)
                                        .max(physical.known_output);
                                }
                            }
                            if evidence.result.is_some() {
                                // The accepted response meters both token dimensions. It does not
                                // independently attest the number of physical provider requests.
                                used.model_calls = used.model_calls.max(reserved.model_calls);
                            }
                            match response.validate_local_calls() {
                                Ok(()) => (CachedModel::Completed { response }, used),
                                Err(failure) => {
                                    // Preserve the independently settled model consumption.
                                    // The returned answer is invalid, not an unsent request.
                                    let confirmed = (exactly_classified
                                        && physical.known_requests > 0)
                                        .then_some(ConfirmedFailureUsage {
                                            input_tokens: physical.known_input,
                                            output_tokens: physical.known_output,
                                            physical_requests: physical.known_requests,
                                        });
                                    (
                                        CachedModel::Failed {
                                            failure,
                                            retry_at_ms: 0,
                                            accounting: if confirmed.is_some() {
                                                "confirmed_failed_response"
                                            } else {
                                                "adapter_reported_response"
                                            }
                                            .into(),
                                            failure_usage: confirmed,
                                            partial_usage: None,
                                        },
                                        used,
                                    )
                                }
                            }
                        }
                        Err(Error::Cancelled) => (
                            CachedModel::Stopped {
                                reason: "cancelled".into(),
                                accounting: failure_accounting.into(),
                                failure_usage,
                                partial_usage,
                            },
                            failure_cost,
                        ),
                        Err(Error::BudgetExceeded) => (
                            CachedModel::Stopped {
                                reason: "budget_exceeded".into(),
                                accounting: failure_accounting.into(),
                                failure_usage,
                                partial_usage,
                            },
                            failure_cost,
                        ),
                        Err(Error::Checkpoint(message)) => return Err(Error::Checkpoint(message)),
                        Err(Error::GovernancePaused(reason)) => {
                            return Err(Error::GovernancePaused(reason));
                        }
                        Err(error) => {
                            let failure = match error {
                                Error::ModelFailure(failure) => failure,
                                error => ModelFailure {
                                    category: "adapter".into(),
                                    message: error.to_string(),
                                    status: None,
                                    retryable: false,
                                    retry_after_ms: None,
                                    code: None,
                                    details: Value::Null,
                                },
                            };
                            let mut failure = failure;
                            let retry_at_ms = if planner.window.is_some() {
                                let permit = planner.planned(&failure, attempt).await?;
                                if permit.is_none() {
                                    failure.retryable = false;
                                }
                                permit.map_or_else(now_ms, |permit| permit.retry_at_ms)
                            } else {
                                let backoff = planner.retry.base_delay_ms.saturating_mul(
                                    1u64.checked_shl(attempt.min(32)).unwrap_or(u64::MAX),
                                );
                                now_ms().saturating_add(
                                    failure
                                        .retry_after_ms
                                        .unwrap_or(backoff)
                                        .min(planner.retry.max_delay_ms),
                                )
                            };
                            (
                                CachedModel::Failed {
                                    failure,
                                    retry_at_ms,
                                    accounting: failure_accounting.into(),
                                    failure_usage,
                                    partial_usage,
                                },
                                failure_cost,
                            )
                        }
                    };
                    let mut value = serde_json::to_value(&outcome)
                        .map_err(|e| Error::Checkpoint(e.to_string()))?;
                    if let Some((sent, _)) = transport {
                        value
                            .as_object_mut()
                            .ok_or_else(|| Error::Checkpoint("invalid model receipt".into()))?
                            .insert("transport_dispatches".into(), json!(sent));
                    }
                    if !physical_receipts.is_empty() {
                        let receipt = value
                            .as_object_mut()
                            .ok_or_else(|| Error::Checkpoint("invalid model receipt".into()))?;
                        receipt.insert(
                            "physical_receipts".into(),
                            serde_json::to_value(physical_receipts)
                                .map_err(|e| Error::Checkpoint(e.to_string()))?,
                        );
                        if matches!(&outcome, CachedModel::Completed { .. }) && unknown_requests > 0
                        {
                            receipt.insert("accounting".into(), json!("partial_provider_usage"));
                        }
                    }
                    if let Some(metrics) = timing.and_then(|t| t.snapshot()) {
                        value
                            .as_object_mut()
                            .ok_or_else(|| Error::Checkpoint("invalid model receipt".into()))?
                            .insert("transport_timing".into(), json!(metrics));
                    }
                    let receipt = BudgetReceipt { used, value };
                    if observe_discard {
                        confirmed_discard =
                            confirmed_length_discard(&receipt, operation_id, attempt, generation)?;
                    }
                    if dispatch.is_some() {
                        evidence.prepare_settlement(receipt.clone()).await?;
                    }
                    let settled = runtime::settle(&held, receipt).await;
                    if settled.is_ok() || matches!(&settled, Err(Error::BudgetExceeded)) {
                        evidence.finish().await?;
                    }
                    settled?;
                    outcome
                }
            }
        };
        match cached {
            CachedModel::Completed { mut response } => {
                response.validate_local_calls()?;
                if let Some(journal) = &recovery {
                    journal
                        .completed(context, operation_id, &fingerprint, generation)
                        .await?;
                }
                actual_input = actual_input.saturating_add(response.input_tokens);
                actual_output = actual_output.saturating_add(response.output_tokens);
                response.input_tokens = actual_input;
                response.output_tokens = actual_output;
                if response.info.provider.is_null() {
                    response.info.provider = json!({});
                }
                if let Some(provider) = response.info.provider.as_object_mut() {
                    provider.insert(
                        "governance".into(),
                        json!({"attempts":attempt+1,"operation_id":operation_id,"user_retry_generation":generation}),
                    );
                }
                return planner
                    .trace(attempt)
                    .selected(model, context, &mut emit, Ok(response))
                    .await;
            }
            CachedModel::Stopped {
                reason,
                failure_usage,
                partial_usage,
                ..
            } => {
                record_discarded_usage(
                    context,
                    (failure_usage, partial_usage),
                    operation_id,
                    &operation,
                    attempt,
                    generation,
                    &reason,
                )
                .await?;
                if reason == "budget_exceeded" {
                    return Err(Error::BudgetExceeded);
                }
                if let Some(journal) = &recovery {
                    journal
                        .cancelled(context, operation_id, &fingerprint, generation)
                        .await?;
                }
                return Err(Error::Cancelled);
            }
            CachedModel::Failed {
                mut failure,
                retry_at_ms,
                failure_usage,
                partial_usage,
                accounting,
            } => {
                failure.strip_confirmed_failed_usage();
                record_discarded_usage(
                    context,
                    (failure_usage, partial_usage),
                    operation_id,
                    &operation,
                    attempt,
                    generation,
                    "failed",
                )
                .await?;
                if !failure.retryable
                    || attempt + 1 >= planner.retry.max_attempts
                    || (planner.window.is_none()
                        && failure
                            .retry_after_ms
                            .is_some_and(|delay| delay > planner.retry.max_delay_ms))
                {
                    if let Some(journal) = &recovery {
                        if confirmed_discard.is_some() {
                            // Closing retry eligibility is not a successful
                            // model result. The immutable failed receipt remains.
                            // Exact replay can recover the same discard if the
                            // Agent checkpoint commit was lost.
                            journal
                                .completed(context, operation_id, &fingerprint, generation)
                                .await?;
                        } else {
                            journal
                                .failed(context, operation_id, &fingerprint, generation)
                                .await?;
                        }
                    }
                    if let Some(slot) = discard.as_deref_mut() {
                        *slot = confirmed_discard;
                    }
                    let proof_journal = if recovery.as_ref().is_some_and(|j| j.is_durable())
                        && control.entries.iter().all(|entry| entry.store.is_durable())
                    {
                        evidence.physical_journal().ok().flatten()
                    } else {
                        None
                    };
                    project_confirmed_failed_usage(
                        &mut failure,
                        &accounting,
                        failure_usage,
                        partial_usage,
                        proof_journal,
                        operation_id,
                        attempt,
                        generation,
                    )
                    .await;
                    return Err(Error::ModelFailure(failure));
                }
                if planner.window.is_some() {
                    let deadline = planner.deadline(false).await?.ok_or_else(|| {
                        Error::Checkpoint("model recovery episode missing".into())
                    })?;
                    planner
                        .wait(
                            crate::model::physical::SuccessorPermit {
                                attempt: attempt + 1,
                                retry_at_ms,
                                recovery_deadline_ms: Some(deadline),
                            },
                            attempt,
                            &mut emit,
                            false,
                        )
                        .await?;
                    continue;
                }
                let delay = retry_at_ms
                    .saturating_sub(now_ms())
                    .min(planner.retry.max_delay_ms);
                let retry_cancelled = tokio::select! { biased;
                    _ = context.cancel.cancelled() => true,
                    result = emit(ModelDelta::Status { name: "governance_retry".into(), data: json!({"attempt":attempt+2,"maximum":planner.retry.max_attempts,"delay_ms":delay}) }) => {
                        result?;
                        false
                    }
                };
                if retry_cancelled {
                    let error = runtime::cancellation(context);
                    if matches!(error, Error::Cancelled)
                        && let Some(journal) = &recovery
                    {
                        journal
                            .cancelled(context, operation_id, &fingerprint, generation)
                            .await?;
                    }
                    return Err(error);
                }
                let sleep_cancelled = tokio::select! { biased;
                    _ = context.cancel.cancelled() => true,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(delay)) => false,
                };
                if sleep_cancelled {
                    let error = runtime::cancellation(context);
                    if matches!(error, Error::Cancelled)
                        && let Some(journal) = &recovery
                    {
                        journal
                            .cancelled(context, operation_id, &fingerprint, generation)
                            .await?;
                    }
                    return Err(error);
                }
            }
        }
    }
    Err(Error::BudgetExceeded)
}
