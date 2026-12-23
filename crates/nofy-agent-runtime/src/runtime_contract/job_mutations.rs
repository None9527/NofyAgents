//! Queue admission, execution claim and initial input acknowledgement share
//! the runtime authority. Background work admission is part of the job
//! transaction, never a separate durable side effect.
use super::{
    ManagedAction, ManagedActionRecord, ManagedRun, ManagedRunRequest, ProgramJobRecord,
    ProgramSubmission, WorkCommand,
};
use crate::{
    Error, RunOutcome, lease::LeaseAuthority, mailbox::InitialInputProof,
    program::ExecutionSnapshot,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Exact legacy persisted job wrapper: its serialized bytes define the receipt digest.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedJobSubmission {
    pub submission: ProgramSubmission,
}
impl SavedJobSubmission {
    pub fn digest(&self) -> Result<String, Error> {
        let bytes = serde_json::to_vec(self)
            .map_err(|e| Error::Checkpoint(format!("job submission encoding: {e}")))?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }
    pub fn proof(&self) -> Result<InitialInputProof, Error> {
        Ok(InitialInputProof {
            run_id: self.submission.run_id.clone(),
            thread_id: self.submission.thread_id.clone(),
            digest: self.digest()?,
        })
    }
}

#[derive(Clone, Debug)]
pub struct WorkCallerProof<P> {
    pub root_run_id: String,
    pub lease: P,
}
#[derive(Clone, Debug)]
pub struct OwnedWorkAdmission<P> {
    pub work_id: String,
    pub session_id: String,
    pub origin: String,
    pub command_id: String,
    pub kind: String,
    pub caller: Option<WorkCallerProof<P>>,
}
#[derive(Clone, Debug)]
pub struct ManagedAdmission {
    pub run: ManagedRun,
    pub parent_work_id: Option<String>,
}
#[derive(Clone, Debug)]
pub struct ClaimedJob {
    pub saved: SavedJobSubmission,
    pub initialized: bool,
}
#[derive(Clone, Debug)]
pub struct ClosedJobIdentity {
    pub run_id: String,
    pub thread_id: String,
    pub composition: String,
    pub snapshot: ExecutionSnapshot,
}

#[async_trait::async_trait]
pub trait JobLifecycle: LeaseAuthority {
    async fn enqueue_program_job(
        &self,
        submission: ProgramSubmission,
    ) -> Result<ProgramJobRecord, Error>;
    async fn enqueue_managed_job(
        &self,
        request: ManagedRunRequest,
        submission: ProgramSubmission,
        ownership: Option<OwnedWorkAdmission<Self::Proof>>,
    ) -> Result<ManagedAdmission, Error>;
    async fn next_queued_job(&self, thread_key: &str) -> Result<Option<String>, Error>;
    async fn claim_queued_job(
        &self,
        proof: &Self::Proof,
        run_id: &str,
        expected_digest: &str,
        require_runnable: bool,
    ) -> Result<Option<ClaimedJob>, Error>;
    async fn load_fenced_job(
        &self,
        proof: &Self::Proof,
        run_id: &str,
    ) -> Result<Option<ProgramJobRecord>, Error>;
    async fn acknowledge_initial_job_input(
        &self,
        proof: &Self::Proof,
        saved: &SavedJobSubmission,
    ) -> Result<(), Error>;
    async fn closed_job_outcome(
        &self,
        proof: &Self::Proof,
        identity: ClosedJobIdentity,
    ) -> Result<Option<RunOutcome>, Error>;
    async fn cancel_queued_job(&self, run_id: &str) -> Result<(), Error>;
}

/// These commands are authorized by the Host, but an embedded root's proof
/// must additionally be checked inside the same durable transaction.
#[async_trait::async_trait]
pub trait WorkLifecycle: LeaseAuthority {
    async fn apply_work_control(
        &self,
        scope: &str,
        root: &str,
        command: WorkCommand,
        caller: Option<WorkCallerProof<Self::Proof>>,
    ) -> Result<serde_json::Value, Error>;
    async fn enqueue_work_action(
        &self,
        action: ManagedAction,
    ) -> Result<ManagedActionRecord, Error>;
}
