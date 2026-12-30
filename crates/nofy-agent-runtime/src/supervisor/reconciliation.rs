use super::*;
mod hook;
use crate::reconciliation::{ReconciliationControl, ReconciliationInput};
mod model;
mod root;
mod targets;
pub use root::{RootRecoveryTarget, RootToolReconciliation};
pub use targets::{ChildRecoveryPage, ChildRecoveryTarget};

use crate::hooks::primitive::{
    self, HookReconciliation, HookRecoveryPage, HookRecoveryTarget, HookRecoveryTicket,
};
use crate::runtime_contract::{
    RecoveryLifecycle, RecoveryRootIdentity, SavedToolEvidence, ToolEvidence,
    tool_evidence_key as key,
};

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
        if serde_json::to_vec(&receipt).map_err(db_error)?.len() > 1024 * 1024 {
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

fn attached_child_in_tx(
    tx: &rusqlite::Transaction<'_>,
    root: &str,
    child: &str,
) -> Result<ChildRunRecord, Error> {
    let payload: Option<String> = tx
        .query_row(
            concat!(
                "SELECT payload FROM agent_runtime_children WHERE key=?1 ",
                "AND root_id=?2 AND mode='attached'",
            ),
            params![child_key(root, child), root],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_error)?;
    let record: ChildRunRecord =
        serde_json::from_str(&payload.ok_or_else(|| {
            Error::Checkpoint("recovery target is not a recorded descendant".into())
        })?)
        .map_err(db_error)?;
    if record.root_run_id != root || record.run_id != child {
        return Err(Error::Checkpoint("recovery child identity changed".into()));
    }
    Ok(record)
}

fn evidence_checkpoint(
    tx: &rusqlite::Transaction<'_>,
    key: &str,
) -> Result<crate::Checkpoint, Error> {
    let row: Option<(u64, String)> = tx
        .query_row(
            "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
            [key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(db_error)?;
    let (revision, payload) =
        row.ok_or_else(|| Error::Checkpoint("missing reconciliation checkpoint".into()))?;
    let cp = crate::durable::decode_checkpoint_payload(tx, key, &payload)?;
    if cp.revision != revision || cp.version != 1 {
        return Err(Error::Checkpoint(
            "reconciliation checkpoint revision changed".into(),
        ));
    }
    Ok(cp)
}

#[async_trait::async_trait]
impl RecoveryLifecycle for SqliteStore {
    async fn settle_cancelled_child_model(
        &self,
        proof: &Lease,
        cancellation: crate::runtime_contract::CancelledChildModel,
    ) -> Result<(), Error> {
        cancellation.receipt.validate()?;
        let proof = proof.clone();
        let clock = self.clock.clone();
        self.transaction_owned(proof.clone(), move |tx| {
            let root = &cancellation.root;
            let child = &cancellation.child;
            let now = clock.now_ms();
            super::storage::check_supervised_root(tx, &proof, &root.run_id, now)?;
            let registered: ExecutionRecord = serde_json::from_str(
                &tx.query_row(
                    "SELECT payload FROM agent_runtime_runs WHERE id=?1",
                    [&root.run_id],
                    |row| row.get::<_, String>(0),
                )
                .map_err(db_error)?,
            )
            .map_err(db_error)?;
            cancellation.verify_registered(
                &registered,
                &jobs::budget_root(tx, &root.run_id, &proof.key)?,
            )?;
            let mut actual: ChildRunRecord = serde_json::from_str(
                &tx.query_row(
                    concat!(
                        "SELECT payload FROM agent_runtime_children WHERE ",
                        "root_id=?1 AND run_id=?2 AND mode='attached'",
                    ),
                    params![root.run_id, child.run_id],
                    |row| row.get::<_, String>(0),
                )
                .map_err(db_error)?,
            )
            .map_err(db_error)?;
            cancellation.verify_child(&actual)?;
            let read_checkpoint = |key: &str| -> Result<Option<crate::Checkpoint>, Error> {
                let stored: Option<(u64, String)> = tx
                    .query_row(
                        "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
                        [key],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(db_error)?;
                stored
                    .map(|(revision, data)| {
                        let cp = crate::durable::decode_checkpoint_payload(tx, key, &data)?;
                        if cp.version != 1 || cp.revision != revision {
                            return Err(Error::Checkpoint(
                                "cancelled model checkpoint changed".into(),
                            ));
                        }
                        Ok(cp)
                    })
                    .transpose()
            };
            let current = read_checkpoint(&cancellation.checkpoint_key())?
                .ok_or_else(|| Error::Checkpoint("cancelled model checkpoint missing".into()))?;
            cancellation.verify_checkpoint(&current)?;
            let evidence = read_checkpoint(&cancellation.evidence_key())?
                .ok_or_else(|| Error::Checkpoint("accepted model evidence missing".into()))?;
            cancellation.verify_evidence(&evidence)?;
            let controller = read_checkpoint(&cancellation.controller_key())?;
            let (group, group_receipt) = cancellation.group(controller.as_ref(), current.state)?;
            crate::governance::sqlite::settle_cancelled_task(
                tx,
                &cancellation.ledger_root,
                &cancellation.receipt,
                &group,
                group_receipt,
                now,
            )?;
            actual.status = "cancelled".into();
            actual.error = None;
            let count = tx
                .execute(
                    concat!(
                        "UPDATE agent_runtime_children SET payload=?1 WHERE ",
                        "root_id=?2 AND run_id=?3 AND mode='attached'",
                    ),
                    params![
                        serde_json::to_string(&actual).map_err(db_error)?,
                        actual.root_run_id,
                        actual.run_id
                    ],
                )
                .map_err(db_error)?;
            if count != 1 {
                return Err(Error::Checkpoint("cancelled model child changed".into()));
            }
            Ok(())
        })
        .await
    }

    async fn recovery_root_key(&self, root: &str) -> Result<String, Error> {
        let id = root.to_owned();
        self.read_transaction(move |tx| {
            tx.query_row(
                "SELECT thread_key FROM agent_runtime_runs WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .map_err(db_error)
        })
        .await
    }
    async fn attached_recovery_child(
        &self,
        root: &str,
        child: &str,
    ) -> Result<ChildRunRecord, Error> {
        let (root, child) = (root.to_owned(), child.to_owned());
        self.read_transaction(move |tx| attached_child_in_tx(tx, &root, &child))
            .await
    }
    async fn validate_recovery_root(
        &self,
        proof: &Lease,
        root: &str,
        require_active: bool,
    ) -> Result<(), Error> {
        let (check, root) = (proof.clone(), root.to_owned());
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            check_lease(tx,&check,clock.now_ms())?;
            jobs::ensure_thread_open(tx,&check.key)?;
            if require_active {
                storage::check_supervised_root(tx,&check,&root,clock.now_ms())?;
            } else {
                let owns:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM agent_runtime_runs WHERE id=?1 AND thread_key=?2)",params![root,check.key],|r|r.get(0)).map_err(db_error)?;
                if !owns { return Err(Error::Checkpoint("recovery lease belongs to another root thread".into())); }
            }
            Ok(())
        }).await
    }
    async fn accept_tool_evidence(
        &self,
        proof: &Lease,
        identity: RecoveryRootIdentity,
        evidence: ToolEvidence,
    ) -> Result<(), Error> {
        if identity.thread_key != proof.key {
            return Err(Error::Checkpoint(
                "reconciliation root lease mismatch".into(),
            ));
        }
        let (receipt, is_root) = evidence.normalize(&identity)?;
        let lease = proof.clone();
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            storage::check_supervised_root(tx, &lease, &identity.root_run_id, clock.now_ms())?;
            jobs::ensure_thread_open(tx, &lease.key)?;
            let root_payload: String = tx
                .query_row(
                    "SELECT payload FROM agent_runtime_runs WHERE id=?1 AND thread_key=?2",
                    params![identity.root_run_id, lease.key],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            let root: ExecutionRecord = serde_json::from_str(&root_payload).map_err(db_error)?;
            if root.run_id != identity.root_run_id
                || root.thread_id != identity.thread_id
                || root.composition != identity.composition
                || serde_json::to_value(&root.snapshot).map_err(db_error)?
                    != serde_json::to_value(&identity.snapshot).map_err(db_error)?
            {
                return Err(Error::Checkpoint(
                    "reconciliation root identity/composition changed".into(),
                ));
            }
            let (thread_id, composition, checkpoint_key) = if is_root {
                (
                    root.thread_id.clone(),
                    root.composition.clone(),
                    lease.key.clone(),
                )
            } else {
                let child = attached_child_in_tx(tx, &root.run_id, &receipt.child_run_id)?;
                if child
                    .kind
                    .as_deref()
                    .is_some_and(|kind| kind != "agent" && kind != "tool_program")
                {
                    return Err(Error::Checkpoint(
                        "reconcile the admitted primitive inside this workflow control node".into(),
                    ));
                }
                let cp_key = crate::state::checkpoint_key(&child.agent_name, &child.thread_id);
                (child.thread_id, child.composition, cp_key)
            };
            let checkpoint = evidence_checkpoint(tx, &checkpoint_key)?;
            let pending =
                SavedToolEvidence::verify_target(&checkpoint, &receipt, &composition, is_root)?;
            let key = key(
                &root.run_id,
                &receipt.child_run_id,
                receipt.model_sequence,
                &receipt.call.id,
            );
            let old: Option<String> = tx
                .query_row(
                    concat!(
                        "SELECT payload FROM agent_runtime_reconciliations WHERE ",
                        "key=?1 AND root_id=?2 AND child_id=?3",
                    ),
                    params![key, root.run_id, receipt.child_run_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_error)?;
            if let Some(old) = old {
                let old: SavedToolEvidence = serde_json::from_str(&old).map_err(db_error)?;
                if !old.matches(&receipt, &thread_id, &composition) {
                    return Err(Error::Checkpoint(
                        "reconciliation receipt cannot be changed".into(),
                    ));
                }
                if !is_root {
                    storage::begin_run_in_tx(tx, &lease, root, true, clock.as_ref())?;
                }
                return Ok(());
            }
            if !pending {
                return Err(Error::Checkpoint(
                    "reconciliation does not match persisted operation".into(),
                ));
            }
            let count: u64 = tx
                .query_row(
                    "SELECT COUNT(*) FROM agent_runtime_reconciliations WHERE root_id=?1",
                    [&root.run_id],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            if count >= 8192 {
                return Err(Error::Checkpoint(
                    "root reconciliation receipt capacity exceeded".into(),
                ));
            }
            let root_id = root.run_id.clone();
            if !is_root {
                storage::begin_run_in_tx(tx, &lease, root, true, clock.as_ref())?;
            }
            let saved = SavedToolEvidence {
                model_sequence: receipt.model_sequence,
                receipt,
                thread_id,
                composition,
            };
            crate::durable::media_stage::guard_reclaimed_reconciliation(tx, &saved)?;
            tx.execute(
                concat!(
                    "INSERT INTO agent_runtime_reconciliations(key,root_id,ch",
                    "ild_id,call_id,payload) VALUES(?1,?2,?3,?4,?5)",
                ),
                params![
                    key,
                    root_id,
                    saved.receipt.child_run_id,
                    saved.receipt.call.id,
                    serde_json::to_string(&saved).map_err(db_error)?
                ],
            )
            .map_err(db_error)?;
            check_lease(tx, &lease, clock.now_ms())?;
            Ok(())
        })
        .await
    }
    async fn read_tool_evidence(
        &self,
        proof: &Lease,
        root: &str,
        key: &str,
    ) -> Result<Option<SavedToolEvidence>, Error> {
        let (lease, root, key) = (proof.clone(), root.to_owned(), key.to_owned());
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            storage::check_supervised_root(tx, &lease, &root, clock.now_ms())?;
            let row: Option<String> = tx
                .query_row(
                    concat!(
                        "SELECT payload FROM agent_runtime_reconciliations WHERE ",
                        "key=?1 AND root_id=?2 AND rejection IS NULL",
                    ),
                    params![key, root],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db_error)?;
            row.map(|payload| serde_json::from_str(&payload).map_err(db_error))
                .transpose()
        })
        .await
    }
    async fn reject_tool_evidence(
        &self,
        proof: &Lease,
        root: &str,
        key: &str,
        reason: &str,
    ) -> Result<(), Error> {
        let (lease, root, key, reason) = (
            proof.clone(),
            root.to_owned(),
            key.to_owned(),
            reason.chars().take(1024).collect::<String>(),
        );
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            storage::check_supervised_root(tx, &lease, &root, clock.now_ms())?;
            let changed = tx
                .execute(
                    concat!(
                        "UPDATE agent_runtime_reconciliations SET rejection=?1 ",
                        "WHERE key=?2 AND root_id=?3",
                    ),
                    params![reason, key, root],
                )
                .map_err(db_error)?;
            if changed != 1 {
                return Err(Error::Checkpoint("reconciliation receipt missing".into()));
            }
            Ok(())
        })
        .await
    }
    async fn validate_pending_cancel(
        &self,
        proof: &Lease,
        address: &crate::mailbox::InputAddress,
        through: u64,
    ) -> Result<(), Error> {
        if self.pending_cancel_matches(proof, address, through).await? {
            Ok(())
        } else {
            Err(Error::Checkpoint(
                "cancel resume cursor is unknown or already acknowledged".into(),
            ))
        }
    }
    async fn pending_cancel_matches(
        &self,
        proof: &Lease,
        address: &crate::mailbox::InputAddress,
        through: u64,
    ) -> Result<bool, Error> {
        let (lease, key, root) = (proof.clone(), address.key()?, address.root_run_id.clone());
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            storage::check_supervised_root(tx, &lease, &root, clock.now_ms())?;
            let exists: bool = tx
                .query_row(
                    concat!(
                        "SELECT EXISTS(SELECT 1 FROM agent_runtime_commands ",
                        "WHERE kind='cancel' AND address=?1 AND sequence=?2 AND ",
                        "acknowledged=0)",
                    ),
                    params![key, through],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            check_lease(tx, &lease, clock.now_ms())?;
            Ok(exists)
        })
        .await
    }
    async fn list_hook_recovery(
        &self,
        root: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<HookRecoveryPage, Error> {
        primitive::targets(self, root, after, limit).await
    }
    async fn hook_recovery_target(
        &self,
        root: &str,
        ticket: &HookRecoveryTicket,
    ) -> Result<HookRecoveryTarget, Error> {
        primitive::target(self, root, ticket).await
    }
    async fn hook_evidence_accepted(
        &self,
        root: &str,
        command: &str,
        receipt: &HookReconciliation,
    ) -> Result<bool, Error> {
        primitive::accepted(self, root, command, receipt).await
    }
    async fn accept_hook_evidence(
        &self,
        proof: &Lease,
        root: &str,
        composition: &str,
        command: &str,
        receipt: HookReconciliation,
    ) -> Result<(), Error> {
        primitive::accept(self, proof, root, composition, command, receipt).await
    }
}
