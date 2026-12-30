//! Durable reconciliation request and advisory evidence contracts.
#[cfg(feature = "workflow")]
use super::ManagedCommand;
use crate::ToolCall;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildReconciliation {
    pub child_run_id: String,
    pub model_sequence: u64,
    pub call: ToolCall,
    pub result: serde_json::Value,
    pub is_error: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootToolReconciliation {
    pub model_sequence: u64,
    pub call: ToolCall,
    pub result: serde_json::Value,
    pub is_error: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootRecoveryTarget {
    pub run_id: String,
    pub thread_id: String,
    pub checkpoint_revision: u64,
    pub model_sequence: u64,
    pub call: ToolCall,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildRecoveryTarget {
    pub root_run_id: String,
    pub run_id: String,
    pub thread_id: String,
    pub kind: String,
    pub checkpoint_revision: u64,
    pub model_sequence: u64,
    pub call: ToolCall,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChildRecoveryPage {
    pub schema_version: u32,
    pub targets: Vec<ChildRecoveryTarget>,
    pub next: Option<String>,
}

#[cfg(feature = "workflow")]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanRecoveryTarget {
    pub root_run_id: String,
    pub target_run_id: String,
    pub node_id: String,
    pub response_schema: serde_json::Value,
    /// Replace only value, then place this command inside a ManagedAction.
    pub command: ManagedCommand,
}
#[cfg(feature = "workflow")]
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanRecoveryPage {
    pub schema_version: u32,
    pub targets: Vec<HumanRecoveryTarget>,
}

/// Original compiled root identity, verified together with the live lease and
/// durable operation before evidence admission.
#[derive(Clone, Debug)]
pub struct RecoveryRootIdentity {
    pub root_run_id: String,
    pub thread_id: String,
    pub thread_key: String,
    pub composition: String,
    pub snapshot: crate::program::ExecutionSnapshot,
}

#[derive(Clone, Debug)]
pub enum ToolEvidence {
    Root(RootToolReconciliation),
    Attached(ChildReconciliation),
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
impl ToolEvidence {
    pub(crate) fn normalize(
        self,
        identity: &RecoveryRootIdentity,
    ) -> Result<(ChildReconciliation, bool), crate::Error> {
        let (receipt, is_root) = match self {
            Self::Root(receipt) => {
                if !matches!(
                    &identity.snapshot.program,
                    crate::program::ProgramSnapshot::Agent { .. }
                        | crate::program::ProgramSnapshot::Tool { .. }
                ) {
                    return Err(crate::Error::Checkpoint(
                        "reconcile the primitive inside this root controller".into(),
                    ));
                }
                if serde_json::to_vec(&receipt)
                    .map_err(|_| crate::Error::Checkpoint("encode root reconciliation".into()))?
                    .len()
                    > 1024 * 1024
                {
                    return Err(crate::Error::Composition(
                        "root reconciliation exceeds 1 MiB".into(),
                    ));
                }
                (
                    ChildReconciliation {
                        child_run_id: identity.root_run_id.clone(),
                        model_sequence: receipt.model_sequence,
                        call: receipt.call,
                        result: receipt.result,
                        is_error: receipt.is_error,
                    },
                    true,
                )
            }
            Self::Attached(receipt) => {
                if receipt.child_run_id == identity.root_run_id
                    || serde_json::to_vec(&receipt)
                        .map_err(|_| {
                            crate::Error::Checkpoint("encode child reconciliation".into())
                        })?
                        .len()
                        > 1024 * 1024
                {
                    return Err(crate::Error::Composition(
                        "invalid child reconciliation target or size".into(),
                    ));
                }
                (receipt, false)
            }
        };
        crate::tool_program::validate_call(&receipt.call)?;
        Ok((receipt, is_root))
    }
}

/// Exact legacy operator-reconciliation payload.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedToolEvidence {
    pub receipt: ChildReconciliation,
    pub model_sequence: u64,
    pub thread_id: String,
    pub composition: String,
}
pub fn tool_evidence_key(root: &str, child: &str, sequence: u64, call: &str) -> String {
    crate::identity::key_hash(
        "child-reconcile/v1",
        &[root, child, &sequence.to_string(), call],
    )
}
impl SavedToolEvidence {
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn verify_target(
        checkpoint: &crate::Checkpoint,
        receipt: &ChildReconciliation,
        composition: &str,
        is_root: bool,
    ) -> Result<bool, crate::Error> {
        let run = checkpoint.state.execution_run_id.as_deref();
        if checkpoint.version != 1
            || checkpoint.composition != composition
            || is_root && run != Some(&receipt.child_run_id)
            || !is_root && run.is_some_and(|id| id != receipt.child_run_id)
        {
            return Err(crate::Error::Checkpoint(
                "reconciliation checkpoint identity changed".into(),
            ));
        }
        Ok(checkpoint.state.model_sequence == receipt.model_sequence
            && checkpoint.state.in_flight.as_ref() == Some(&receipt.call)
            && checkpoint.state.pending_tools.front() == Some(&receipt.call))
    }

    pub fn matches(
        &self,
        receipt: &ChildReconciliation,
        thread_id: &str,
        composition: &str,
    ) -> bool {
        self.model_sequence == receipt.model_sequence
            && self.receipt.model_sequence == receipt.model_sequence
            && self.receipt.child_run_id == receipt.child_run_id
            && self.receipt.call == receipt.call
            && self.receipt.result == receipt.result
            && self.receipt.is_error == receipt.is_error
            && self.thread_id == thread_id
            && self.composition == composition
    }
}

/// One dormant attached task's exact model evidence and cancellation state.
#[derive(Clone, Debug)]
pub struct CancelledChildModel {
    pub root: crate::history::ExecutionRecord,
    pub child: crate::history::ChildRunRecord,
    pub ledger_root: String,
    pub checkpoint: crate::Checkpoint,
    pub receipt: crate::governance::ModelReconciliation,
    pub group_epoch: u64,
}

// The common proof decisions are purely about already-observed durable
// records. Each backend loads them and commits settlement under its native
// transaction and live lease, never from caller-supplied evidence alone.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
impl CancelledChildModel {
    pub(crate) fn verify_registered(
        &self,
        registered: &crate::history::ExecutionRecord,
        ledger_root: &str,
    ) -> Result<(), crate::Error> {
        use crate::system::content_digest;
        if content_digest(registered)? != content_digest(&self.root)?
            || ledger_root != self.ledger_root
            || self.child.root_run_id != self.root.run_id
            || self.child.kind.as_deref() != Some("agent")
            || self.receipt.ticket.request.run_id != self.child.run_id
            || self.receipt.ticket.request.thread_id != self.child.thread_id
        {
            return Err(crate::Error::Checkpoint(
                "cancelled model root or evidence changed".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn verify_child(
        &self,
        actual: &crate::history::ChildRunRecord,
    ) -> Result<(), crate::Error> {
        use crate::system::content_digest;
        if !matches!(actual.status.as_str(), "running" | "paused" | "cancelled") {
            return Err(crate::Error::Checkpoint(
                "cancelled model child is already terminal".into(),
            ));
        }
        let mut expected = self.child.clone();
        expected.status = actual.status.clone();
        expected.error = actual.error.clone();
        if content_digest(actual)? != content_digest(&expected)? {
            return Err(crate::Error::Checkpoint(
                "cancelled model child identity changed".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn checkpoint_key(&self) -> String {
        self.child.checkpoint_key.clone().unwrap_or_else(|| {
            crate::state::checkpoint_key(&self.child.agent_name, &self.child.thread_id)
        })
    }

    pub(crate) fn verify_checkpoint(
        &self,
        current: &crate::Checkpoint,
    ) -> Result<(), crate::Error> {
        use crate::system::content_digest;
        if current.version != 1
            || content_digest(current)? != content_digest(&self.checkpoint)?
            || current.composition != self.child.composition
            || current
                .state
                .pending_model
                .as_ref()
                .is_none_or(|p| p.operation_id != self.receipt.ticket.request.operation_id)
            || current.state.execution_run_id.as_deref() != Some(&self.child.run_id)
        {
            return Err(crate::Error::Checkpoint(
                "cancelled model checkpoint changed".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn evidence_key(&self) -> String {
        let recovery = crate::identity::key_hash(
            "model-recovery-v1",
            &[
                &self.child.composition,
                &self.child.thread_id,
                &self.child.run_id,
            ],
        );
        crate::identity::key_hash("model-evidence-v1", &[&recovery])
    }

    pub(crate) fn verify_evidence(&self, evidence: &crate::Checkpoint) -> Result<(), crate::Error> {
        let ticket_key = serde_json::to_string(&self.receipt.ticket)
            .map_err(|_| crate::Error::Checkpoint("encode model ticket".into()))?;
        let receipt = serde_json::to_value(&self.receipt)
            .map_err(|_| crate::Error::Checkpoint("encode model evidence".into()))?;
        let data = &evidence.state.data;
        if evidence.version != 1
            || evidence.composition != self.child.composition
            || data.get("receipts").and_then(|v| v.get(&ticket_key)) != Some(&receipt)
            || data
                .get("pending")
                .and_then(|v| v.get(&ticket_key))
                .is_none()
        {
            return Err(crate::Error::Checkpoint(
                "accepted model evidence changed".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn controller_key(&self) -> String {
        crate::identity::key_hash(
            "child-controls-v1",
            &[
                &self.root.composition,
                &self.root.thread_id,
                &self.root.run_id,
            ],
        )
    }

    pub(crate) fn group(
        &self,
        controller: Option<&crate::Checkpoint>,
        state: crate::RunState,
    ) -> Result<(String, crate::composition::ChildGroupReceipt), crate::Error> {
        let epoch = if let Some(controller) = controller {
            if controller.version != 1 || controller.composition != self.root.composition {
                return Err(crate::Error::Checkpoint(
                    "cancelled model controller composition changed".into(),
                ));
            }
            controller
                .state
                .data
                .get("group_epochs")
                .filter(|v| !v.is_null())
                .or_else(|| controller.state.data.get("epochs"))
                .and_then(|v| v.get(&self.child.run_id))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
        } else {
            0
        };
        if epoch != self.group_epoch {
            return Err(crate::Error::Checkpoint(
                "cancelled model group epoch changed".into(),
            ));
        }
        let group =
            crate::identity::key_hash("child-control", &[&self.child.run_id, &epoch.to_string()]);
        let receipt = crate::composition::ChildGroupReceipt::from_result(&Ok(
            crate::RunOutcome::Cancelled { state },
        ))?;
        Ok((group, receipt))
    }
}

#[async_trait::async_trait]
pub trait RecoveryLifecycle: crate::lease::LeaseAuthority {
    async fn settle_cancelled_child_model(
        &self,
        proof: &Self::Proof,
        cancellation: CancelledChildModel,
    ) -> Result<(), crate::Error>;
    async fn recovery_root_key(&self, root: &str) -> Result<String, crate::Error>;
    async fn attached_recovery_child(
        &self,
        root: &str,
        child: &str,
    ) -> Result<crate::history::ChildRunRecord, crate::Error>;
    async fn validate_recovery_root(
        &self,
        proof: &Self::Proof,
        root: &str,
        require_active: bool,
    ) -> Result<(), crate::Error>;
    async fn accept_tool_evidence(
        &self,
        proof: &Self::Proof,
        root: RecoveryRootIdentity,
        evidence: ToolEvidence,
    ) -> Result<(), crate::Error>;
    async fn read_tool_evidence(
        &self,
        proof: &Self::Proof,
        root: &str,
        key: &str,
    ) -> Result<Option<SavedToolEvidence>, crate::Error>;
    async fn reject_tool_evidence(
        &self,
        proof: &Self::Proof,
        root: &str,
        key: &str,
        reason: &str,
    ) -> Result<(), crate::Error>;
    async fn validate_pending_cancel(
        &self,
        proof: &Self::Proof,
        address: &crate::mailbox::InputAddress,
        through: u64,
    ) -> Result<(), crate::Error>;
    /// False is a definitive absence of this exact pending cursor. Storage,
    /// fencing, and decode failures remain errors, not command rejection.
    /// Legacy authorities can prove presence; their untyped failures remain
    /// indeterminate until they implement this method explicitly.
    async fn pending_cancel_matches(
        &self,
        proof: &Self::Proof,
        address: &crate::mailbox::InputAddress,
        through: u64,
    ) -> Result<bool, crate::Error> {
        self.validate_pending_cancel(proof, address, through)
            .await
            .map(|_| true)
    }
    async fn list_hook_recovery(
        &self,
        root: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<crate::hooks::primitive::HookRecoveryPage, crate::Error>;
    async fn hook_recovery_target(
        &self,
        root: &str,
        ticket: &crate::hooks::primitive::HookRecoveryTicket,
    ) -> Result<crate::hooks::primitive::HookRecoveryTarget, crate::Error>;
    async fn hook_evidence_accepted(
        &self,
        root: &str,
        command: &str,
        receipt: &crate::hooks::primitive::HookReconciliation,
    ) -> Result<bool, crate::Error>;
    async fn accept_hook_evidence(
        &self,
        proof: &Self::Proof,
        root: &str,
        composition: &str,
        command: &str,
        receipt: crate::hooks::primitive::HookReconciliation,
    ) -> Result<(), crate::Error>;
}
