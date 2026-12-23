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
