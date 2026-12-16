//! Close a dormant attached task under the root lease after cancellation.
//! The checkpoint, original dispatch claim and accepted provider evidence must agree.
use super::*;
use crate::durable::{Lease, SqliteStore, check_lease, db_error};
use crate::governance::{ModelReconciliation, ModelRecovery};
use crate::supervisor::{ChildRunRecord, ExecutionRecord};
use rusqlite::params;

impl SqliteStore {
    pub(crate) async fn settle_cancelled_attached_models(
        &self,
        lease: &Lease,
        root: &ExecutionRecord,
        ledger_root: &str,
        controllers: &crate::controllers::ControllerBinding,
    ) -> Result<(), Error> {
        let children = self.children(&root.run_id).await?;
        let store: Arc<dyn Checkpointer> = Arc::new(self.guarded(lease));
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
            let cp_key = child.checkpoint_key.clone().unwrap_or_else(|| {
                crate::state::checkpoint_key(&child.agent_name, &child.thread_id)
            });
            let Some(cp) = store.load(&cp_key).await? else {
                continue;
            };
            if cp.composition != child.composition
                || !cp
                    .state
                    .pending_model
                    .as_ref()
                    .is_some_and(|p| p.operation_id == target.ticket.request.operation_id)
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
                .map_err(db_error)?;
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
            let group =
                crate::identity::key_hash("child-control", &[&child.run_id, &epoch.to_string()]);
            let group_receipt = crate::composition::ChildGroupReceipt::from_result(&Ok(
                crate::RunOutcome::Cancelled { state: cp.state },
            ))?;
            let lease = lease.clone();
            let clock = self.clock.clone();
            let ledger_root = ledger_root.to_owned();
            let mut record: ChildRunRecord = child.clone();
            record.status = "cancelled".into();
            record.error = None;
            self.transaction(move |tx| {
                let now = clock.now_ms();
                check_lease(tx, &lease, now)?;
                crate::governance::sqlite::settle_cancelled_task(tx, &ledger_root, &receipt, &group, group_receipt, now)?;
                tx.execute("UPDATE agent_runtime_children SET payload=?1 WHERE root_id=?2 AND run_id=?3 AND mode='attached'",
                    params![serde_json::to_string(&record).map_err(db_error)?,record.root_run_id,record.run_id]).map_err(db_error)?;
                Ok(())
            }).await?;
            if !matches!(task.outcome, Some(TaskOutcome::Cancelled)) {
                task.outcome = Some(TaskOutcome::Cancelled);
                tasks.commit().await?;
            }
            // A crash before this final acknowledgement replays the same immutable receipts.
            recovery.finish_model_attempt(&target.ticket).await?;
        }
        Ok(())
    }
}
