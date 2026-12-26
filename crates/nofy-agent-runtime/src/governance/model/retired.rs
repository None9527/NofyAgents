//! Accounting-only reconciliation of an immutable retired physical attempt.
//! Unlike model reconciliation, this never obtains a dispatch permit, starts a
//! sampler, or changes the run/Agent/operation's semantic outcome.
use super::*;
use crate::model::physical::{self, PhysicalReceipt, ReceiptAuthority};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RetiredModelAccounting {
    pub settled: bool,
    pub already_settled: bool,
    pub known_input_tokens: u64,
    pub known_output_tokens: u64,
    pub possible_physical_requests: u64,
    pub unknown_requests: u64,
}

pub(super) fn accounting_receipt(
    receipts: &[PhysicalReceipt],
    summary: physical::UsageSummary,
    intent: &physical::RetiredAccountingIntent,
    reserved: BudgetCost,
) -> Result<BudgetReceipt, Error> {
    let calls = receipts.len() as u64 - summary.unsent;
    let usage = if intent.unmetered {
        (summary.known_requests > 0).then_some(ConfirmedFailureUsage {
            input_tokens: summary.known_input,
            output_tokens: summary.known_output,
            physical_requests: summary.known_requests,
        })
    } else {
        (calls > 0 && (summary.known_input > 0 || summary.known_output > 0)).then_some(
            ConfirmedFailureUsage {
                input_tokens: summary.known_input,
                output_tokens: summary.known_output,
                physical_requests: calls,
            },
        )
    };
    let outcome = CachedModel::Failed {
        failure: ModelFailure {
            category: "transport".into(),
            message: "original physical model requests reconciled; no recoverable native answer"
                .into(),
            status: None,
            retryable: intent.successor.is_some(),
            retry_after_ms: None,
            code: Some("lost_native_response".into()),
            details: Value::Null,
        },
        retry_at_ms: intent.successor.map_or(0, |permit| permit.retry_at_ms),
        accounting: if intent.unmetered {
            "unmetered_reconciled"
        } else if calls == 0 {
            "not_dispatched"
        } else if usage.is_some() {
            "confirmed_failed_response"
        } else if calls == summary.no_effect {
            "reconciled_no_effect"
        } else {
            "confirmed_zero_usage"
        }
        .into(),
        failure_usage: usage,
        partial_usage: None,
    };
    let mut value = match &intent.sealed_outcome {
        Some(sealed) => sealed.clone(),
        None => serde_json::to_value(outcome).map_err(|e| Error::Checkpoint(e.to_string()))?,
    };
    if !intent.unmetered {
        let fields = value
            .as_object_mut()
            .ok_or_else(|| Error::Checkpoint("invalid retired accounting metadata".into()))?;
        fields.insert(
            "physical_receipts".into(),
            serde_json::to_value(receipts).map_err(|e| Error::Checkpoint(e.to_string()))?,
        );
        fields.insert("transport_dispatches".into(), json!(calls));
    }
    Ok(BudgetReceipt {
        used: if intent.unmetered {
            BudgetCost::default()
        } else {
            BudgetCost {
                steps: reserved.steps,
                model_calls: calls,
                input_tokens: summary.known_input,
                output_tokens: summary.known_output,
                ..Default::default()
            }
        },
        value,
    })
}

/// Trusted SDK accounting entry point. The same installed native authority
/// supplies the checkpoint journal and budget store; the caller cannot mix a
/// historical journal with a different database/accounting authority.
/// No active Agent or run lease is needed because an exact closed deferral is
/// mandatory. Unresolved attempts remain pending; this does not admit IO.
pub async fn settle_retired_model_accounting<A>(
    authority_store: Arc<A>,
    composition: &str,
    ticket: &ModelReconciliationTicket,
    receipt_authority: Option<&dyn ReceiptAuthority>,
) -> Result<RetiredModelAccounting, Error>
where
    A: crate::Checkpointer + BudgetStore + 'static,
{
    ticket.validate()?;
    if composition.is_empty() {
        return Err(Error::Checkpoint(
            "retired accounting composition missing".into(),
        ));
    }
    let context = RunContext::new(&ticket.request.thread_id, &ticket.request.run_id);
    let recovery = ModelRecovery::new(authority_store.clone(), composition, &context);
    settle_retired_for_recovery(
        &recovery,
        ticket,
        Some(authority_store.as_ref()),
        receipt_authority,
    )
    .await
}
pub(super) async fn settle_retired_for_recovery(
    recovery: &ModelRecovery,
    ticket: &ModelReconciliationTicket,
    store: Option<&dyn BudgetStore>,
    authority: Option<&dyn ReceiptAuthority>,
) -> Result<RetiredModelAccounting, Error> {
    let journal = recovery.physical_journal(ticket.clone())?;
    let intent = journal
        .retired_accounting_intent()
        .await?
        .ok_or_else(|| Error::Checkpoint("model attempt is not durably retired".into()))?;
    let target = recovery.pending_model_target(ticket).await?;
    // Resolve the exact immutable request with only its original authority.
    let receipts = journal.unfinished_receipts(authority).await?;
    let summary = physical::summarize(&receipts)?;
    if receipts.is_empty() {
        return Err(Error::Checkpoint(
            "retired accounting receipt evidence missing".into(),
        ));
    }
    let mut result = RetiredModelAccounting {
        settled: false,
        already_settled: false,
        known_input_tokens: summary.known_input,
        known_output_tokens: summary.known_output,
        possible_physical_requests: receipts.len() as u64 - summary.unsent,
        unknown_requests: summary.unknown,
    };
    let Some(target) = target else {
        if summary.unknown != 0 {
            return Err(Error::Checkpoint(
                "unresolved retired accounting target missing".into(),
            ));
        }
        // Pending is removed only after the original durable receipt commits.
        result.settled = true;
        result.already_settled = true;
        return Ok(result);
    };
    if target.ticket != *ticket
        || target.unmetered != intent.unmetered
        || target.evidence_accepted
        || intent.floors.iter().any(|(_, req)| {
            req.reserve != target.reserved || req.unbounded_tokens != target.unbounded_tokens
        })
    {
        return Err(Error::Checkpoint(
            "retired accounting reservation/evidence mismatch".into(),
        ));
    }
    let reservations = intent
        .floors
        .iter()
        .map(|(scope, request)| BudgetReservation {
            scope: scope.clone(),
            request: request.clone(),
        })
        .collect::<Vec<_>>();
    if !intent.unmetered {
        let store = store
            .ok_or_else(|| Error::Composition("original native budget authority missing".into()))?;
        if !store.supports_model_deferral()
            || intent
                .store_identity
                .as_ref()
                .is_some_and(|id| store.storage_identity().as_ref() != Some(id))
        {
            return Err(Error::Composition(
                "retired accounting requires the original native authority".into(),
            ));
        }
        // This is exact replay of the old operation, not admission of a new one.
        store
            .defer_model_group(&reservations, &intent.proof)
            .await?;
    }
    if summary.unknown != 0 {
        return Ok(result);
    }
    let expected = accounting_receipt(&receipts, summary, &intent, target.reserved)?;
    let receipt = match journal.settlement().await? {
        Some(saved) => {
            // The pre-existing write-ahead receipt wins only if its contents
            // match the original physical usage and retired failure semantics.
            if saved != expected {
                return Err(Error::Checkpoint(
                    "prepared retired accounting receipt changed".into(),
                ));
            }
            saved
        }
        None => {
            journal.prepare_settlement(expected.clone()).await?;
            expected
        }
    };
    if intent.unmetered {
        let outcome: CachedModel = serde_json::from_value(receipt.value.clone())
            .map_err(|e| Error::Checkpoint(e.to_string()))?;
        let settled = recovery.settle_unmetered(&target, outcome).await?;
        if serde_json::to_value(settled).map_err(|e| Error::Checkpoint(e.to_string()))?
            != receipt.value
        {
            return Err(Error::Checkpoint(
                "retired unmetered receipt changed".into(),
            ));
        }
    } else {
        let store = store
            .ok_or_else(|| Error::Composition("original native budget authority missing".into()))?;
        let summaries = store.settle_group(&reservations, receipt).await?;
        if summaries.len() != reservations.len()
            || summaries
                .iter()
                .zip(&reservations)
                .any(|(s, r)| &s.spec.scope != r.scope())
        {
            return Err(Error::Checkpoint(
                "retired accounting settlement authority mismatch".into(),
            ));
        }
    }
    recovery.finish_model_attempt(ticket).await?;
    // Exact physical evidence and deferral remain durable even after cleanup.
    let _ = journal.clear_settlement().await;
    result.settled = true;
    Ok(result)
}
