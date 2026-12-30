use super::*;
mod hook;
use crate::reconciliation::{ReconciliationControl, ReconciliationInput};
mod model;
mod root;
#[cfg(feature = "sqlite")]
mod sqlite;
#[cfg(feature = "sqlite")]
mod targets;
pub use crate::runtime_contract::{ChildRecoveryPage, ChildRecoveryTarget};
pub use root::{RootRecoveryTarget, RootToolReconciliation};

use crate::runtime_contract::{RecoveryRootIdentity, ToolEvidence, tool_evidence_key as key};

fn identity(compiled: &ExecutionPlan, context: &RunContext) -> RecoveryRootIdentity {
    RecoveryRootIdentity {
        root_run_id: context.run_id.clone(),
        thread_id: context.thread_id.clone(),
        thread_key: compiled.agent.checkpoint_key(&context.thread_id),
        composition: compiled.agent.composition_identity().to_owned(),
        snapshot: compiled.snapshot.clone(),
    }
}
impl<A: RuntimeAuthority> RunSupervisor<A> {
    pub async fn reconcile_program_child(
        &self,
        compiled: &CompiledProgram,
        context: &RunContext,
        receipt: ChildReconciliation,
    ) -> Result<(), Error> {
        self.accept_child_reconciliation(&ExecutionPlan::program(compiled), context, receipt)
            .await
    }
    pub(super) async fn accept_child_reconciliation(
        &self,
        compiled: &ExecutionPlan,
        context: &RunContext,
        receipt: ChildReconciliation,
    ) -> Result<(), Error> {
        if serde_json::to_vec(&receipt).map_err(receipt_error)?.len() > 1024 * 1024 {
            return Err(Error::Composition(
                "child reconciliation exceeds 1 MiB".into(),
            ));
        }
        let lease = self
            .store
            .acquire_lease(
                compiled.agent.checkpoint_key(&context.thread_id),
                nofy_tool::protocol::ToolCallId::new_v7().to_string(),
                self.ttl,
            )
            .await?;
        let result = self
            .accept_child_reconciliation_leased(compiled, context, receipt, &lease)
            .await;
        let released = self.store.release_lease(&lease).await;
        match result {
            Ok(()) => released,
            Err(error) => Err(error),
        }
    }
    pub(in crate::supervisor) async fn accept_child_reconciliation_leased(
        &self,
        compiled: &ExecutionPlan,
        context: &RunContext,
        receipt: ChildReconciliation,
        lease: &Lease,
    ) -> Result<(), Error> {
        self.store
            .accept_tool_evidence(
                lease,
                identity(compiled, context),
                ToolEvidence::Attached(receipt),
            )
            .await
    }
}
struct ReceiptControl<A: RuntimeAuthority> {
    store: A,
    identity: SupervisedIdentity,
    key: String,
}
#[async_trait::async_trait]
impl<A: RuntimeAuthority> ReconciliationControl for ReceiptControl<A> {
    async fn reject(&self, reason: &str) -> Result<(), Error> {
        self.store
            .reject_tool_evidence(
                &self.identity.lease,
                &self.identity.run_id,
                &self.key,
                reason,
            )
            .await
    }
}
impl<A: RuntimeAuthority> TreeObserver<A> {
    pub(super) async fn reconciliation_input(
        &self,
        context: &RunContext,
        agent: &crate::Agent,
    ) -> Result<Option<ReconciliationInput>, Error> {
        let checkpoint = self
            .store
            .fenced_state(&self.identity.lease)?
            .load(&agent.checkpoint_key(&context.thread_id))
            .await?;
        let Some(checkpoint) = checkpoint else {
            if context.run_id == self.identity.run_id {
                return Ok(None);
            }
            return Err(Error::Checkpoint("missing child checkpoint".into()));
        };
        let Some(call) = &checkpoint.state.in_flight else {
            return Ok(None);
        };
        if checkpoint.composition != agent.composition_identity() {
            return Err(Error::Checkpoint(
                "child reconciliation composition changed".into(),
            ));
        }
        let key = key(
            &self.identity.run_id,
            &context.run_id,
            checkpoint.state.model_sequence,
            &call.id,
        );
        let Some(saved) = self
            .store
            .read_tool_evidence(&self.identity.lease, &self.identity.run_id, &key)
            .await?
        else {
            return Ok(None);
        };
        if saved.composition != checkpoint.composition
            || saved.thread_id != context.thread_id
            || saved.receipt.child_run_id != context.run_id
            || saved.receipt.model_sequence != saved.model_sequence
            || saved.receipt.call != *call
            || saved.model_sequence != checkpoint.state.model_sequence
        {
            return Err(Error::Checkpoint("child operator receipt changed".into()));
        }
        Ok(Some(ReconciliationInput {
            thread_id: context.thread_id.clone(),
            run_id: context.run_id.clone(),
            model_sequence: saved.model_sequence,
            call: saved.receipt.call,
            result: saved.receipt.result,
            is_error: saved.receipt.is_error,
            control: Arc::new(ReceiptControl {
                store: self.store.clone(),
                identity: self.identity.clone(),
                key,
            }),
        }))
    }
}
