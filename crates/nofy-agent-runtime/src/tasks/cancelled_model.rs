//! Close a dormant attached task under the root lease after cancellation.
//! The checkpoint, original dispatch claim and accepted provider evidence must agree.
use super::*;
use crate::governance::{ModelReconciliation, ModelRecovery};
use crate::{
    history::{ExecutionHistoryReader, ExecutionRecord},
    runtime_contract::{CancelledChildModel, RecoveryLifecycle},
};

pub(crate) async fn settle_cancelled_attached_models<
    A: RecoveryLifecycle + ExecutionHistoryReader,
>(
    authority: &A,
    lease: &A::Proof,
    root: &ExecutionRecord,
    ledger_root: &str,
    controllers: &crate::controllers::ControllerBinding,
) -> Result<(), Error> {
    let children = authority.children(&root.run_id).await?;
    let store: Arc<dyn Checkpointer> = Arc::new(authority.fenced_state(lease)?);
    for child in &children {
        if child.kind.as_deref() != Some("agent")
            || !matches!(child.status.as_str(), "running" | "paused" | "cancelled")
        {
            continue;
        }
        let ctx = RunContext::new(&child.thread_id, &child.run_id);
        let recovery = ModelRecovery::new(store.clone(), &child.composition, &ctx);
        let targets = recovery.model_targets().await?;
        let [target] = targets.as_slice() else {
            continue;
        };
        if !target.evidence_accepted || target.unmetered {
            continue;
        }
        let cp_key = child
            .checkpoint_key
            .clone()
            .unwrap_or_else(|| crate::state::checkpoint_key(&child.agent_name, &child.thread_id));
        let Some(cp) = store.load(&cp_key).await? else {
            continue;
        };
        if cp.composition != child.composition
            || cp
                .state
                .pending_model
                .as_ref()
                .is_none_or(|p| p.operation_id != target.ticket.request.operation_id)
        {
            continue;
        }
        let (thread, composition) = if child.parent_run_id == root.run_id {
            (&root.thread_id, &root.composition)
        } else if let Some(parent) = children.iter().find(|p| p.run_id == child.parent_run_id) {
            (&parent.thread_id, &parent.composition)
        } else {
            continue;
        };
        let key = serde_json::to_string(&("agent-tasks/v1", thread, &child.parent_run_id))
            .map_err(|e| Error::Checkpoint(e.to_string()))?;
        let mut tasks =
            Journal::<Ledger>::open(Some(store.clone()), key, composition.clone()).await?;
        let parent = RunContext::new(thread, &child.parent_run_id);
        let Some(task) = tasks.value.tasks.values_mut().find(|task| {
            Some(&task.call_id) == child.node_id.as_ref()
                && crate::identity::child_id(
                    &parent,
                    thread,
                    &child.parent_run_id,
                    Some(task.state.model_sequence),
                    &task.call_id,
                ) == child.run_id
        }) else {
            continue;
        };
        if !matches!(
            task.outcome,
            None | Some(
                TaskOutcome::Paused(_) | TaskOutcome::Checkpoint(_) | TaskOutcome::Cancelled
            )
        ) {
            continue;
        }
        let receipt = ModelReconciliation {
            ticket: target.ticket.clone(),
            result: recovery
                .model_evidence(&target.ticket)
                .await?
                .ok_or_else(|| Error::Checkpoint("accepted model evidence missing".into()))?,
        };
        let epoch = controllers.group_epoch(&child.run_id).await?;
        authority
            .settle_cancelled_child_model(
                lease,
                CancelledChildModel {
                    root: root.clone(),
                    child: child.clone(),
                    ledger_root: ledger_root.into(),
                    checkpoint: cp,
                    receipt,
                    group_epoch: epoch,
                },
            )
            .await?;
        if !matches!(task.outcome, Some(TaskOutcome::Cancelled)) {
            task.outcome = Some(TaskOutcome::Cancelled);
            tasks.commit().await?;
        }
        // A crash before this final acknowledgement replays the same immutable receipts.
        recovery.finish_model_attempt(&target.ticket).await?;
    }
    Ok(())
}
