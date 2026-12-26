use super::*;
use crate::governance::{ModelReconciliationResult, ModelReconciliationTarget, ModelRecovery};
use std::sync::Arc;
#[cfg(test)]
mod tests;

pub(super) struct AttemptEvidence {
    journal: Option<Arc<ModelRecovery>>,
    target: Option<ModelReconciliationTarget>,
    pub result: Option<ModelReconciliationResult>,
    pub native_settlement: Option<BudgetReceipt>,
    pub deferred: Option<ModelDeferral>,
    pub successor: Option<crate::model::physical::SuccessorPermit>,
    pub orphaned: Option<(
        crate::model::physical::OriginalAdmission,
        Vec<crate::model::physical::PhysicalReceipt>,
    )>,
    pub physical_recovery: Option<(
        Vec<crate::model::physical::PhysicalReceipt>,
        crate::model::physical::UsageSummary,
    )>,
}
impl AttemptEvidence {
    pub async fn new(
        journal: Option<Arc<ModelRecovery>>,
        context: &RunContext,
        operation: &str,
        fingerprint: &str,
        generation: u32,
        attempt: u32,
        reserved: BudgetCost,
        unbounded_tokens: bool,
    ) -> Result<Self, Error> {
        let target = journal
            .as_ref()
            .map(|j| j.evidence_ticket(context, operation, fingerprint, generation, attempt))
            .transpose()?
            .map(|ticket| ModelReconciliationTarget {
                ticket,
                reserved,
                unbounded_tokens,
                evidence_accepted: false,
                unmetered: false,
                physical_receipts: Vec::new(),
            });
        let result = match (&journal, &target) {
            (Some(journal), Some(target)) => journal.model_evidence(&target.ticket).await?,
            _ => None,
        };
        let native_settlement = match (&journal, &target) {
            (Some(journal), Some(target)) => {
                journal
                    .physical_journal(target.ticket.clone())?
                    .settlement()
                    .await?
            }
            _ => None,
        };
        let deferred = match (&journal, &target) {
            (Some(journal), Some(target)) => {
                journal
                    .physical_journal(target.ticket.clone())?
                    .deferred_proof()
                    .await?
            }
            _ => None,
        };
        let successor = match (&journal, &target) {
            (Some(journal), Some(target)) => {
                journal
                    .physical_journal(target.ticket.clone())?
                    .deferred_successor()
                    .await?
            }
            _ => None,
        };
        if native_settlement.is_some() && result.is_some() {
            return Err(Error::Checkpoint(
                "operator evidence conflicts with an already prepared native settlement".into(),
            ));
        }
        let mut orphaned = None;
        let physical_recovery = if native_settlement.is_none() && result.is_none() {
            match (&journal, &target) {
                (Some(journal), Some(target)) => {
                    let physical = journal.physical_journal(target.ticket.clone())?;
                    let source = context
                        .capabilities
                        .get::<crate::model::physical::ReceiptAuthorityBinding>();
                    let receipts = tokio::select! { biased;
                        _ = context.cancel.cancelled() => return Err(runtime::cancellation(context)),
                        receipts = physical.unfinished_receipts(source.as_ref().map(|s| s.0.as_ref())) => receipts?,
                    };
                    let summary = crate::model::physical::summarize(&receipts)?;
                    if !receipts.is_empty() && summary.unknown > 0 && deferred.is_none() {
                        if let Some(admission) = physical.orphaned_admission().await? {
                            let original = journal
                                .pending_model_target(&target.ticket)
                                .await?
                                .ok_or_else(|| {
                                    Error::Checkpoint("orphaned model target missing".into())
                                })?;
                            if original.unmetered != admission.unmetered
                                || original.evidence_accepted
                                || admission.floors.iter().any(|(_, req)| {
                                    req.reserve != original.reserved
                                        || req.unbounded_tokens != original.unbounded_tokens
                                })
                            {
                                return Err(Error::Checkpoint(
                                    "orphaned original model admission/evidence changed".into(),
                                ));
                            }
                            orphaned = Some((admission, receipts));
                            None
                        } else {
                            None
                        }
                    } else {
                        (!receipts.is_empty() && summary.unknown == 0)
                            .then_some((receipts, summary))
                    }
                }
                _ => None,
            }
        } else {
            None
        };
        Ok(Self {
            journal,
            target,
            result,
            native_settlement,
            deferred,
            successor,
            orphaned,
            physical_recovery,
        })
    }
    pub fn original_reservation(&mut self, reserved: BudgetCost, unbounded_tokens: bool) {
        if let Some(target) = &mut self.target {
            target.reserved = reserved;
            target.unbounded_tokens = unbounded_tokens;
        }
    }
    pub fn physical_journal(&self) -> Result<Option<crate::model::physical::Journal>, Error> {
        match (&self.journal, &self.target) {
            (Some(journal), Some(target)) => {
                Ok(Some(journal.physical_journal(target.ticket.clone())?))
            }
            _ => Ok(None),
        }
    }
    pub async fn prepare_settlement(&self, receipt: BudgetReceipt) -> Result<(), Error> {
        if let Some(journal) = self.physical_journal()? {
            journal.prepare_settlement(receipt).await?;
        }
        Ok(())
    }
    pub async fn note(&self) -> Result<(), Error> {
        if let (Some(journal), Some(target)) = (&self.journal, &self.target) {
            journal.note_model_attempt(target.clone()).await?;
        }
        Ok(())
    }
    pub async fn finish(&self) -> Result<(), Error> {
        if let (Some(journal), Some(target)) = (&self.journal, &self.target) {
            journal.finish_model_attempt(&target.ticket).await?;
            // The budget receipt is now authoritative. If cleanup fails,
            // an exact replay remains valid; no physical send is authorized.
            let _ = journal
                .physical_journal(target.ticket.clone())?
                .clear_settlement()
                .await;
        }
        Ok(())
    }
}
