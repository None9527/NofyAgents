//! Fenced execution/settlement commands. Each method is one native authority
//! transaction; no SQL connection or transaction closure crosses this boundary.
use super::{ApprovalMode, ManagedActionRecord};
use crate::{
    Error, RunOutcome,
    agent::RunEvent,
    events::EventScope,
    history::{ChildRunRecord, ExecutionRecord},
    lease::LeaseAuthority,
};

#[derive(Clone, Debug)]
pub struct ActionReceiptIdentity {
    pub root_run_id: String,
    pub command_id: String,
    pub request_digest: String,
}
#[derive(Clone, Debug)]
pub struct ActionClaim {
    pub record: ManagedActionRecord,
    pub job_closed: bool,
}
pub type EventBatch = Vec<(EventScope, RunEvent, u64)>;

/// Execution lifecycle and the dependent job/session/action receipts share
/// the lease authority. This is one transaction per method, not permission to
/// independently implement checkpoint, job, command or mailbox on other DBs.
#[async_trait::async_trait]
pub trait RunLifecycle: LeaseAuthority {
    async fn validate_open_thread(&self, proof: &Self::Proof) -> Result<(), Error>;
    async fn apply_administrative_action(
        &self,
        proof: &Self::Proof,
        command_id: &str,
    ) -> Result<ManagedActionRecord, Error>;
    async fn begin_execution(
        &self,
        proof: &Self::Proof,
        record: ExecutionRecord,
        resume: bool,
    ) -> Result<String, Error>;
    async fn finish_execution(
        &self,
        proof: &Self::Proof,
        record: ExecutionRecord,
    ) -> Result<(), Error>;
    async fn finish_execution_with_action(
        &self,
        proof: &Self::Proof,
        record: ExecutionRecord,
        action: ActionReceiptIdentity,
        outcome: Result<RunOutcome, String>,
    ) -> Result<ManagedActionRecord, Error>;
    async fn claim_managed_action(
        &self,
        proof: &Self::Proof,
        command_id: &str,
    ) -> Result<ActionClaim, Error>;
    async fn settle_managed_action(
        &self,
        proof: &Self::Proof,
        action: ActionReceiptIdentity,
        outcome: Result<RunOutcome, String>,
    ) -> Result<ManagedActionRecord, Error>;
    async fn execution_approval_mode(
        &self,
        proof: &Self::Proof,
        root: &str,
    ) -> Result<Option<ApprovalMode>, Error>;
    async fn begin_attached_child(
        &self,
        proof: &Self::Proof,
        record: ChildRunRecord,
    ) -> Result<(), Error>;
    async fn end_attached_child(
        &self,
        proof: &Self::Proof,
        root: &str,
        child: &str,
        status: String,
        error: Option<String>,
    ) -> Result<(), Error>;
    async fn record_control_node(
        &self,
        proof: &Self::Proof,
        record: ChildRunRecord,
    ) -> Result<(), Error>;
    async fn append_stable_event(
        &self,
        proof: &Self::Proof,
        root: &str,
        scope: EventScope,
        event: RunEvent,
        key: String,
        timestamp_ms: u64,
    ) -> Result<(), Error>;
    async fn append_event_batch(
        &self,
        proof: &Self::Proof,
        root: &str,
        events: EventBatch,
    ) -> Result<Vec<u64>, Error>;
}
