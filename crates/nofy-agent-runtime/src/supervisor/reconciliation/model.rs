//! Model evidence belongs to the recorded Agent's original recovery journal.
//! The root lease protects admission; the native sampler consumes the receipt.
use super::*;
use crate::governance::{ModelReconciliation, ModelReconciliationTarget, ModelRecovery};
#[cfg(all(test, feature = "sqlite"))]
mod tests;

struct Target {
    context: RunContext,
    composition: String,
    checkpoint_key: String,
}
impl<A: RuntimeAuthority> RunSupervisor<A> {
    /// Read a settled root failure ticket. Unknown attempts remain in the
    /// reconciliation view and cannot acquire retry authority here.
    pub async fn root_model_retry_ticket(
        &self,
        root: &str,
    ) -> Result<Option<crate::governance::ModelRetryTicket>, Error> {
        crate::system::bounded_name(root)?;
        let record = self
            .store
            .execution_record(root)
            .await?
            .ok_or_else(|| Error::Checkpoint("model retry root not found".into()))?;
        let target = self.model_target(&record, root).await?;
        let checkpoint = self
            .store
            .load(&target.checkpoint_key)
            .await?
            .ok_or_else(|| Error::Checkpoint("model retry checkpoint missing".into()))?;
        validate(&checkpoint, &target)?;
        ModelRecovery::new(
            Arc::new(self.store.clone()),
            &target.composition,
            &target.context,
        )
        .failure_ticket()
        .await
    }
    async fn model_target(&self, root: &ExecutionRecord, target: &str) -> Result<Target, Error> {
        if target == root.run_id {
            if !root.snapshot.is_agent() {
                return Err(Error::Checkpoint(
                    "model evidence root must be a sampled Agent".into(),
                ));
            }
            return Ok(Target {
                context: RunContext::new(&root.thread_id, &root.run_id),
                composition: root.composition.clone(),
                checkpoint_key: crate::state::checkpoint_key(root.snapshot.name(), &root.thread_id),
            });
        }
        let child = self
            .store
            .attached_recovery_child(&root.run_id, target)
            .await?;
        if child.kind.as_deref().is_some_and(|kind| kind != "agent") {
            return Err(Error::Checkpoint(
                "model evidence target must be a sampled Agent".into(),
            ));
        }
        Ok(Target {
            context: RunContext::new(&child.thread_id, &child.run_id),
            composition: child.composition,
            checkpoint_key: child.checkpoint_key.unwrap_or_else(|| {
                crate::state::checkpoint_key(&child.agent_name, &child.thread_id)
            }),
        })
    }
    /// Advisory pending intents for one root or recorded Agent descendant.
    /// No uploaded checkpoint address, model or request can create a target.
    pub async fn model_reconciliation_targets(
        &self,
        root: &str,
        target: &str,
    ) -> Result<Vec<ModelReconciliationTarget>, Error> {
        crate::system::bounded_name(root)?;
        if target.is_empty() || target.len() > 4096 {
            return Err(Error::Composition("invalid model recovery target".into()));
        }
        let root = self
            .store
            .execution_record(root)
            .await?
            .ok_or_else(|| Error::Checkpoint("root run not found".into()))?;
        let target = self.model_target(&root, target).await?;
        let cp = self
            .store
            .load(&target.checkpoint_key)
            .await?
            .ok_or_else(|| Error::Checkpoint("model target checkpoint missing".into()))?;
        validate(&cp, &target)?;
        ModelRecovery::new(
            Arc::new(self.store.clone()),
            &target.composition,
            &target.context,
        )
        .model_targets()
        .await
    }
    /// Enumerate accounting debt of a recorded run or child even after its
    /// conversational checkpoint has advanced. Only closed retired physical
    /// attempts belong here; live/unknown semantic attempts keep their
    /// original reconciliation interface.
    pub async fn retired_model_accounting_targets(
        &self,
        root: &str,
        run: &str,
    ) -> Result<Vec<ModelReconciliationTarget>, Error> {
        crate::system::bounded_name(root)?;
        let record = self
            .store
            .execution_record(root)
            .await?
            .ok_or_else(|| Error::Checkpoint("retired accounting root not found".into()))?;
        let target = self.model_target(&record, run).await?;
        let recovery = ModelRecovery::new(
            Arc::new(self.store.clone()),
            &target.composition,
            &target.context,
        );
        let mut retired = Vec::new();
        for pending in recovery.model_targets().await? {
            if recovery
                .physical_journal(pending.ticket.clone())?
                .deferred_proof()
                .await?
                .is_some()
            {
                retired.push(pending);
            }
        }
        Ok(retired)
    }

    /// Settle only the original retired physical usage, including after the
    /// root/child has finished and its thread has moved on. Unlike model
    /// reconciliation this neither acquires a dispatch lease nor modifies
    /// the current checkpoint, operation result, or job lifecycle.
    pub async fn settle_retired_model_accounting(
        &self,
        root: &str,
        ticket: &crate::governance::ModelReconciliationTicket,
        authority: Option<&dyn crate::model::physical::ReceiptAuthority>,
    ) -> Result<crate::governance::RetiredModelAccounting, Error> {
        crate::system::bounded_name(root)?;
        ticket.validate()?;
        let record = self
            .store
            .execution_record(root)
            .await?
            .ok_or_else(|| Error::Checkpoint("retired accounting root not found".into()))?;
        let target = self.model_target(&record, &ticket.request.run_id).await?;
        if target.context.thread_id != ticket.request.thread_id {
            return Err(Error::Checkpoint(
                "retired accounting target identity changed".into(),
            ));
        }
        // The immutable history record plus exact closed physical journal and
        // original native ledger are the authority. A newer active thread may
        // use the same checkpoint key; it is not consulted or modified here.
        crate::governance::settle_retired_model_accounting(
            Arc::new(self.store.clone()),
            &target.composition,
            ticket,
            authority,
        )
        .await
    }
    pub(in crate::supervisor) async fn accept_model_reconciliation_leased(
        &self,
        compiled: &ExecutionPlan,
        context: &RunContext,
        receipt: ModelReconciliation,
        command_id: &str,
        lease: &Lease,
    ) -> Result<(), Error> {
        receipt.validate()?;
        if lease.key != compiled.agent.checkpoint_key(&context.thread_id) {
            return Err(Error::Checkpoint(
                "model evidence root lease mismatch".into(),
            ));
        }
        let root = self
            .store
            .execution_record(&context.run_id)
            .await?
            .ok_or_else(|| Error::Checkpoint("root run not found".into()))?;
        if root.thread_id != context.thread_id
            || root.composition != compiled.agent.composition_identity()
            || serde_json::to_value(&root.snapshot).map_err(receipt_error)?
                != serde_json::to_value(&compiled.snapshot).map_err(receipt_error)?
        {
            return Err(Error::Checkpoint(
                "model evidence root identity/composition changed".into(),
            ));
        }
        self.store
            .validate_recovery_root(lease, &context.run_id, true)
            .await?;
        let target = self
            .model_target(&root, &receipt.ticket.request.run_id)
            .await?;
        if target.context.thread_id != receipt.ticket.request.thread_id {
            return Err(Error::Checkpoint(
                "model evidence target thread changed".into(),
            ));
        }
        let guarded = Arc::new(self.store.fenced_state(lease)?);
        let cp = guarded
            .load(&target.checkpoint_key)
            .await?
            .ok_or_else(|| Error::Checkpoint("model target checkpoint missing".into()))?;
        validate(&cp, &target)?;
        let job = self
            .store
            .execution_job(&context.run_id)
            .await?
            .ok_or_else(|| Error::Checkpoint("model evidence job missing".into()))?;
        let journal = ModelRecovery::new(guarded, &target.composition, &target.context);
        journal
            .accept_model_command(
                receipt,
                !matches!(job.status, crate::supervisor::jobs::JobStatus::Closed),
                Some(command_id),
            )
            .await
    }
    pub(in crate::supervisor) async fn model_command_accepted(
        &self,
        action: &crate::supervisor::jobs::ManagedAction,
    ) -> Result<bool, Error> {
        let crate::supervisor::jobs::ManagedCommand::ReconcileModel { receipt } = &action.command
        else {
            return Ok(false);
        };
        let root = self
            .store
            .execution_record(&action.run_id)
            .await?
            .ok_or_else(|| Error::Checkpoint("model evidence root missing".into()))?;
        let target = self
            .model_target(&root, &receipt.ticket.request.run_id)
            .await?;
        ModelRecovery::new(
            Arc::new(self.store.clone()),
            &target.composition,
            &target.context,
        )
        .model_command_accepted(&action.command_id, receipt)
        .await
    }
}
fn validate(cp: &crate::Checkpoint, target: &Target) -> Result<(), Error> {
    if cp.version != 1
        || cp.composition != target.composition
        || cp.state.execution_run_id.as_deref() != Some(&target.context.run_id)
    {
        return Err(Error::Checkpoint(
            "model target checkpoint identity changed".into(),
        ));
    }
    Ok(())
}
