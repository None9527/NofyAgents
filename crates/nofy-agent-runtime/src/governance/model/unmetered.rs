use super::*;
use crate::governance::{ModelReconciliationTarget, recovery::UnmeteredAdmission};
const CONFIRMED_UNMETERED_LENGTH: &str = "confirmed_unmetered_length_discard";
#[cfg(test)]
mod tests;

pub(super) async fn sample<F, Fut>(
    model: &dyn Model,
    request: ModelRequest,
    context: &RunContext,
    operation: &str,
    emit: &mut F,
    observe_discard: bool,
    mut discard: Option<&mut Option<ConfirmedModelDiscard>>,
) -> Result<ModelResponse, Error>
where
    F: FnMut(ModelDelta) -> Fut,
    Fut: Future<Output = Result<(), Error>>,
{
    let journal = context
        .capabilities
        .get::<ModelRecovery>()
        .ok_or_else(|| Error::Composition("model journal requires a checkpointer".into()))?;
    let observe_discard = observe_discard && journal.is_durable();
    let fingerprint = recovery::fingerprint(&request)?;
    let generation = journal.generation(context, operation, &fingerprint).await?;
    // A deployed window is a recovery-only circuit, not a task quota.
    // Existing explicit legacy retry caps keep their original semantics.
    let legacy = context
        .capabilities
        .get::<ModelRetryPolicy>()
        .as_deref()
        .cloned();
    let window = if model.supports_deferred_accounting() && legacy.is_none() {
        Some(
            context
                .capabilities
                .get::<ModelRecoveryWindow>()
                .as_deref()
                .cloned()
                .unwrap_or_default(),
        )
    } else {
        None
    };
    let retry = if let Some(window) = &window {
        window.validate()?;
        ModelRetryPolicy {
            max_attempts: u32::MAX,
            base_delay_ms: window.base_delay_ms,
            max_delay_ms: window.max_delay_ms,
        }
    } else if model.supports_deferred_accounting() {
        legacy.unwrap_or_default()
    } else {
        ModelRetryPolicy::default()
    };
    if window.is_none()
        && (!(1..=5).contains(&retry.max_attempts)
            || retry.base_delay_ms > retry.max_delay_ms
            || retry.max_delay_ms > 60_000)
    {
        return Err(Error::Composition(
            "invalid installed unmetered retry policy".into(),
        ));
    }
    let planner = RetryPlanner {
        context,
        recovery: Some(&journal),
        operation,
        fingerprint: &fingerprint,
        generation,
        retry,
        window,
    };
    for attempt in 0..planner.retry.max_attempts {
        planner.before_attempt(attempt).await?;
        let ticket =
            journal.evidence_ticket(context, operation, &fingerprint, generation, attempt)?;
        let durable = journal.physical_journal(ticket.clone())?;
        let successor = durable.deferred_successor().await?;
        let operation_key = serde_json::to_string(&(operation, attempt, generation))
            .map_err(|e| Error::Checkpoint(e.to_string()))?;
        if let Some(sealed) = durable.sealed_outcome().await? {
            let source = context
                .capabilities
                .get::<crate::model::physical::ReceiptAuthorityBinding>();
            retired::settle_retired_for_recovery(
                &journal,
                &ticket,
                None,
                source.as_ref().map(|s| s.0.as_ref()),
            )
            .await?;
            let cached =
                serde_json::from_value(sealed).map_err(|e| Error::Checkpoint(e.to_string()))?;
            let result = deliver_sealed_outcome(
                cached,
                context,
                Some(&journal),
                operation,
                &operation_key,
                &fingerprint,
                generation,
                attempt,
                false,
            )
            .await;
            return planner
                .trace(attempt)
                .selected(model, context, emit, result)
                .await;
        }
        let target = ModelReconciliationTarget {
            ticket: ticket.clone(),
            reserved: BudgetCost::default(),
            unbounded_tokens: true,
            evidence_accepted: false,
            unmetered: true,
            physical_receipts: Vec::new(),
        };
        let admission = journal.start_unmetered(target.clone()).await?;
        let cached = match admission {
            UnmeteredAdmission::Replay(result) => *result,
            admission => {
                journal.note_model_attempt(target.clone()).await?;
                let evidence = journal.model_evidence(&ticket).await?;
                let physical_journal = durable;
                let prepared = physical_journal.settlement().await?;
                if prepared.is_some() && evidence.is_some() {
                    return Err(Error::Checkpoint(
                        "operator evidence conflicts with prepared native model receipt".into(),
                    ));
                }
                if let Some(prepared) = prepared {
                    let outcome = serde_json::from_value(prepared.value).map_err(|e| {
                        Error::Checkpoint(format!("invalid prepared native model receipt: {e}"))
                    })?;
                    journal.settle_unmetered(&target, outcome).await?
                } else if physical_journal.deferred_proof().await?.is_some() {
                    // Same retired candidate as metered: only original physical accounting
                    // can complete it; no provider call or replacement assistant message.
                    let source = context
                        .capabilities
                        .get::<crate::model::physical::ReceiptAuthorityBinding>();
                    let receipts = physical_journal
                        .unfinished_receipts(source.as_ref().map(|s| s.0.as_ref()))
                        .await?;
                    let usage = crate::model::physical::summarize(&receipts)?;
                    if receipts.is_empty() || usage.unknown != 0 {
                        if let Some(permit) = successor {
                            planner.wait(permit, attempt, emit, true).await?;
                            continue;
                        }
                        return Err(Error::GovernancePaused(
                            json!({"kind":"model_uncertain","ticket":ticket,
                        "unmetered":true,"accounting_deferred":true,
                        "effect_regeneration_proven":physical_journal.regeneration_authorized().await?,"physical_receipts":receipts}),
                        ));
                    }
                    let intent = physical_journal
                        .retired_accounting_intent()
                        .await?
                        .ok_or_else(|| {
                            Error::Checkpoint("retired accounting intent missing".into())
                        })?;
                    let receipt = retired::accounting_receipt(
                        &receipts,
                        usage,
                        &intent,
                        BudgetCost::default(),
                    )?;
                    let outcome: CachedModel = serde_json::from_value(receipt.value.clone())
                        .map_err(|e| Error::Checkpoint(e.to_string()))?;
                    physical_journal.prepare_settlement(receipt).await?;
                    journal.settle_unmetered(&target, outcome).await?
                } else {
                    if model.supports_deferred_accounting()
                        && matches!(&admission, UnmeteredAdmission::Uncertain)
                        && evidence.is_none()
                        && let Some(original) = physical_journal.orphaned_admission().await?
                    {
                        if !original.unmetered {
                            return Err(Error::Checkpoint(
                                "unmetered orphan admission changed".into(),
                            ));
                        }
                        let source = context
                            .capabilities
                            .get::<crate::model::physical::ReceiptAuthorityBinding>();
                        let receipts = physical_journal
                            .unfinished_receipts(source.as_ref().map(|s| s.0.as_ref()))
                            .await?;
                        if crate::model::physical::summarize(&receipts)?.unknown > 0 {
                            let failure = ModelFailure {
                                category: "transport".into(),
                                message: "native model worker lost after possible send".into(),
                                status: None,
                                retryable: true,
                                retry_after_ms: None,
                                code: Some("worker_lost".into()),
                                details: Value::Null,
                            };
                            physical_journal
                                .prepare_orphan_deferral(
                                    &original,
                                    &receipts,
                                    planner.planned(&failure, attempt).await?,
                                )
                                .await?;
                            if let Some(permit) = physical_journal.deferred_successor().await? {
                                planner.wait(permit, attempt, emit, true).await?;
                                continue;
                            }
                            return Err(Error::GovernancePaused(
                                json!({"kind":"model_uncertain","ticket":ticket,"unmetered":true,"accounting_deferred":true,"physical_receipts":receipts}),
                            ));
                        }
                    }
                    let mut attempt_context = context.clone();
                    let dispatch = if model.tracks_dispatch() && evidence.is_none() {
                        let dispatch = Arc::new(
                        crate::model::ModelDispatch::journaled(Some(physical_journal))
                            .with_authority(
                                context
                                    .capabilities
                                    .get::<crate::model::physical::ReceiptAuthorityBinding>(),
                            ).with_effect_authority(context.capabilities.get::<crate::model::physical::GenerationEffectAuthorityBinding>()).with_original_admission(
                                model.supports_deferred_accounting().then(crate::model::physical::OriginalAdmission::unmetered)
                            ),
                    );
                        attempt_context.capabilities.insert_arc(dispatch.clone());
                        Some(dispatch)
                    } else {
                        None
                    };
                    let result = match evidence {
                        Some(ModelReconciliationResult::Completed { response }) => Ok(response),
                        Some(ModelReconciliationResult::Failed { mut failure }) => {
                            failure.strip_runtime_usage_claims();
                            Err(Error::ModelFailure(failure))
                        }
                        None if matches!(admission, UnmeteredAdmission::Uncertain) => {
                            return Err(Error::GovernancePaused(
                                json!({"kind":"model_uncertain","ticket":ticket,"unmetered":true}),
                            ));
                        }
                        None => match planner.before_fresh_dispatch(attempt).await {
                            Ok(()) => {
                                planner
                                    .trace(attempt)
                                    .collect(model, request.clone(), &attempt_context, emit)
                                    .await
                            }
                            Err(error) => Err(error),
                        },
                    };
                    let result = result.and_then(|response| {
                        response.validate_local_calls()?;
                        Ok(response)
                    });
                    let mut confirmed_usage = None;
                    let mut confirmed_length = false;
                    if let Some(dispatch) = &dispatch {
                        let (sent, _) = dispatch.close_attempt()?;
                        if model.supports_deferred_accounting() {
                            let receipts = dispatch.physical_receipts().await?;
                            let physical = crate::model::physical::summarize(&receipts)?;
                            if !receipts.is_empty()
                                && receipts.len() as u64 == sent
                                && ambiguous_retryable_failure(&result, &physical, true)
                            {
                                let retired = journal.physical_journal(ticket.clone())?;
                                let requested = match &result {
                                    Err(Error::ModelFailure(failure)) => {
                                        planner.planned(failure, attempt).await?
                                    }
                                    _ => None,
                                };
                                retired
                                    .prepare_unmetered_deferral(sent, &receipts, requested)
                                    .await?;
                                if let Some(permit) = retired.deferred_successor().await? {
                                    planner.wait(permit, attempt, emit, true).await?;
                                    continue;
                                }
                                return Err(Error::GovernancePaused(
                                    json!({"kind":"model_uncertain","ticket":ticket,
                                "unmetered":true,"accounting_deferred":true,
                                "effect_regeneration_proven":retired.regeneration_authorized().await?,"physical_receipts":receipts}),
                                ));
                            }
                            if sent > 0 && (receipts.len() as u64 != sent || physical.unknown > 0) {
                                if receipts.len() as u64 != sent {
                                    return Err(Error::GovernancePaused(
                                        json!({"kind":"model_uncertain","ticket":ticket,"unmetered":true,"accounting_deferred":false,"physical_receipts":receipts}),
                                    ));
                                }
                                let retired = journal.physical_journal(ticket.clone())?;
                                let semantic = sealed_unknown_outcome(&result, physical)?;
                                let sealed = semantic
                                    .as_ref()
                                    .map(serde_json::to_value)
                                    .transpose()
                                    .map_err(|e| Error::Checkpoint(e.to_string()))?;
                                retired
                                    .prepare_semantic_deferral(&[], sent, &receipts, true, sealed)
                                    .await?;
                                if let Some(cached) = semantic {
                                    let selected = deliver_sealed_outcome(
                                        cached,
                                        context,
                                        Some(&journal),
                                        operation,
                                        &operation_key,
                                        &fingerprint,
                                        generation,
                                        attempt,
                                        false,
                                    )
                                    .await;
                                    return planner
                                        .trace(attempt)
                                        .selected(model, context, emit, selected)
                                        .await;
                                }
                                return result;
                            }
                            if result.is_err()
                                && sent == receipts.len() as u64
                                && physical.unknown == 0
                                && physical.known_requests > 0
                            {
                                confirmed_usage = Some(ConfirmedFailureUsage {
                                    input_tokens: physical.known_input,
                                    output_tokens: physical.known_output,
                                    physical_requests: physical.known_requests,
                                });
                            }
                            if observe_discard && let Err(Error::ModelFailure(failure)) = &result {
                                confirmed_length =
                                    confirmed_local_length_usage(failure, sent, &receipts)?
                                        .is_some();
                            }
                        }
                    }
                    let outcome = match result {
                        Ok(response) => CachedModel::Completed { response },
                        Err(Error::Cancelled) => CachedModel::Stopped {
                            reason: "cancelled".into(),
                            accounting: "unmetered".into(),
                            failure_usage: None,
                            partial_usage: None,
                        },
                        Err(Error::BudgetExceeded) => CachedModel::Stopped {
                            reason: "budget_exceeded".into(),
                            accounting: "unmetered".into(),
                            failure_usage: None,
                            partial_usage: None,
                        },
                        Err(error @ (Error::Checkpoint(_) | Error::GovernancePaused(_))) => {
                            return Err(error);
                        }
                        Err(error) => {
                            let failure = match error {
                                Error::ModelFailure(failure) => failure,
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
                            CachedModel::Failed {
                                failure,
                                retry_at_ms: 0,
                                accounting: if confirmed_length {
                                    CONFIRMED_UNMETERED_LENGTH
                                } else if confirmed_usage.is_some() {
                                    "confirmed_failed_response"
                                } else {
                                    "unmetered"
                                }
                                .into(),
                                failure_usage: confirmed_usage,
                                partial_usage: None,
                            }
                        }
                    };
                    if dispatch.is_some() {
                        journal
                            .physical_journal(ticket.clone())?
                            .prepare_settlement(BudgetReceipt {
                                used: BudgetCost::default(),
                                value: serde_json::to_value(&outcome)
                                    .map_err(|e| Error::Checkpoint(e.to_string()))?,
                            })
                            .await?;
                    }
                    journal.settle_unmetered(&target, outcome).await?
                }
            }
        };
        journal.finish_model_attempt(&ticket).await?;
        let _ = journal
            .physical_journal(ticket.clone())?
            .clear_settlement()
            .await;
        return match cached {
            CachedModel::Completed { response } => {
                response.validate_local_calls()?;
                journal
                    .completed(context, operation, &fingerprint, generation)
                    .await?;
                planner
                    .trace(attempt)
                    .selected(model, context, emit, Ok(response))
                    .await
            }
            CachedModel::Failed {
                mut failure,
                failure_usage,
                partial_usage,
                accounting,
                ..
            } => {
                // The invocation receipt is authoritative. Its marker can only
                // be written at a fresh, exact local transport settlement.
                // Replays corroborate the same retained physical observations.
                let confirmed = if accounting == CONFIRMED_UNMETERED_LENGTH {
                    let receipts = journal.physical_journal(ticket.clone())?
                        .settled_unmetered_receipts().await?
                        .ok_or_else(|| Error::Checkpoint("confirmed unmetered length receipt lost its closed physical evidence".into()))?;
                    let (usage, progress_signature) =
                        confirmed_local_length_usage(&failure, receipts.len() as u64, &receipts)?
                            .filter(|(usage, _)| {
                                Some(*usage) == failure_usage && partial_usage.is_none()
                            })
                            .ok_or_else(|| {
                                Error::Checkpoint(
                                    "confirmed unmetered length receipt changed".into(),
                                )
                            })?;
                    Some(ConfirmedModelDiscard {
                        operation_id: operation.into(),
                        attempt,
                        generation,
                        usage,
                        progress_signature,
                    })
                } else {
                    None
                };
                let attempt_key = serde_json::to_string(&(operation, attempt, generation))
                    .map_err(|e| Error::Checkpoint(e.to_string()))?;
                record_discarded_usage(
                    context,
                    (failure_usage, partial_usage),
                    operation,
                    &attempt_key,
                    attempt,
                    generation,
                    "failed_model_response",
                )
                .await?;
                if let Some(permit) = successor {
                    planner.wait(permit, attempt, emit, true).await?;
                    continue;
                }
                if confirmed.is_some() {
                    journal
                        .completed(context, operation, &fingerprint, generation)
                        .await?;
                } else {
                    journal
                        .failed(context, operation, &fingerprint, generation)
                        .await?;
                }
                if observe_discard && let Some(slot) = discard.as_deref_mut() {
                    *slot = confirmed;
                }
                let proof_journal = if journal.is_durable() {
                    journal.physical_journal(ticket.clone()).ok()
                } else {
                    None
                };
                project_confirmed_failed_usage(
                    &mut failure,
                    &accounting,
                    failure_usage,
                    partial_usage,
                    proof_journal,
                    operation,
                    attempt,
                    generation,
                )
                .await;
                Err(Error::ModelFailure(failure))
            }
            CachedModel::Stopped { reason, .. } if reason == "budget_exceeded" => {
                Err(Error::BudgetExceeded)
            }
            CachedModel::Stopped { .. } => {
                journal
                    .cancelled(context, operation, &fingerprint, generation)
                    .await?;
                Err(Error::Cancelled)
            }
        };
    }
    Err(Error::BudgetExceeded)
}
